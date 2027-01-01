# Cutting a release

0.1.0 went through this procedure and was promoted on 29 September 2026: one
build, staged over HTTPS, qualified, then published unchanged. Its [release
closure record](qualification/2026-09-27-v0.1.0-release-closure.md) lists the
thirteen candidates it took and what each soak run found. The
[0.1.0 plan](plans/archive/2026-09-16-v0.1.0-release-plan.md) defined its acceptance
gates (V01–V04 in the [frozen checklist](plans/archive/progress-to-0.1.0.md#acceptance-and-release-gates),
with the ones still open under [known gaps](roadmap.md#known-gaps)); a
later release keeps them unless a dated plan changes them. A green build alone
doesn't qualify the laptop quickstart or its timing.

The commands below use 0.1.0's names (`v0.1.0`, `staging-v0.1.0-…`) as the
worked example. Substitute the version you're releasing.

## What the workflow builds

`.github/workflows/build.yml` builds the following native artefacts on pull
requests, main and manual candidate builds:

| File | Build host | Use |
| --- | --- | --- |
| `bun-linux-x86_64` | Ubuntu 22.04 x86_64 | Linux agent, embedded eBPF |
| `bun-linux-aarch64` | Ubuntu 22.04 arm64 | Linux agent, embedded eBPF |
| `relish-linux-x86_64` | Ubuntu 22.04 x86_64 | Linux CLI |
| `relish-linux-aarch64` | Ubuntu 22.04 arm64 | Linux CLI |
| `relish-macos-aarch64` | macOS 15 Apple silicon | Laptop CLI |
| `reliaburger-guest-ubuntu-26.04-…-aarch64.qcow2` | Ubuntu 24.04 arm64 | Quickstart VM image (Ubuntu 26.04) |
| `reliaburger-guest-ubuntu-26.04-…-x86_64.qcow2` | Ubuntu 24.04 x86_64 | Quickstart VM image (Ubuntu 26.04) |

Pull requests build the guest images only when `build_guest_image.sh`,
`guest-images.json` or the workflow changes.

One more artefact is never shipped: `profiling-build-COMMIT-ATTEMPT` holds
`bun-linux-aarch64` and `relish-linux-aarch64` built again from the same
commit with frame pointers and line tables
(`RUSTFLAGS="-C force-frame-pointers=yes"`,
`CARGO_PROFILE_RELEASE_DEBUG=line-tables-only`, not stripped). The release
profile step uses it to name Bun's frames ([step 9](#staging-a-candidate)),
so the profile never compiles on the bench host. Pushes and manual runs
build it, and pull requests only when the workflow changes. Its name matches
neither the candidate job's `binaries-*` nor `candidate-*`, so it never
reaches `candidate.json`, staging or promotion.

The appliance OS images are built separately, by
`.github/workflows/appliance.yml`. A publishing run releases them as
`os-<version>-<arch>` with a signed `os-channel.json`, which is what `relish
image download` and `relish os` read. Two kinds of run publish: a manual
dispatch on `main` with `publish` set, and the weekly scheduled run (Monday
04:00 UTC, `cron: "0 4 * * 1"`), which GitHub starts only on `main`. The
plan job treats both as publishing runs, both take `bun` and `relish` from
the newest published `v*` release, and a build whose packages match the last
release publishes nothing, so a quiet week costs a build and releases
nothing. The schedule was off from 7 October 2026 until v0.3.0 was promoted,
and came back in 0.3.5.

There's no Intel macOS build. 0.2.1 was the last release with
`relish-macos-x86_64` (maintainer decision, 17 October 2026,
[#1018](https://github.com/reliaburger/reliaburger/issues/1018)): nothing ever
qualified it, Intel macOS runners are the scarcest on Actions, and the macOS
CLI only drives Linux VMs anyway. The installer refuses an Intel Mac and
points at a Linux host or at 0.2.1. The x86_64 guest image stays, because
Linux x86_64 hosts use it.

Native runners avoid depending on tools installed outside a cross-build
container. Runner labels follow GitHub's
[hosted runner reference](https://docs.github.com/en/actions/reference/runners/github-hosted-runners).
The initial Linux build baseline is Ubuntu 22.04. Compatibility with older
systems is not promised. From 0.2.7 a candidate's macOS `relish` is
Developer ID signed and notarised once the maintainer has added the Apple
secrets ([macOS notarisation](#macos-notarisation)); until then it isn't, and
either way an Actions build is no substitute for clean-host acceptance.

## Merge trains and their CI

Each release collects its changes on a merge-train branch named after the
version (`release-0-2-1`), and one gate PR takes the train into `main`. CI
treats the three kinds of run differently ([which jobs run](testing.md#which-jobs-a-pull-request-runs)):

- **A PR into the train** gets the light set: lint and format, minimum Rust,
  portable Linux with the coverage floor, CI policy (with the dependency
  audit and the demo app), the source bundle build and the optimised
  contract boundaries, in about 30 minutes of running. A
  `full-ci` label adds everything except portable macOS: privileged
  Linux (on Ubuntu 24.04 and 26.04), cluster, acceptance,
  upgrades and benchmarks. Portable macOS runs on the PR only when it
  carries a `macos` label, macOS-specific code or not, as in the merge
  queue: GitHub's hosted macOS runners went unavailable for days in December
  2026 ("not acquired by Runner of type hosted even after multiple
  attempts"), and the job held every train PR's required check. The release
  gate records a macOS run instead ([code freeze](#code-freeze), step 4). It builds no
  appliance image: that's the push's job (below).
- **The merge queue** runs every job but portable macOS, the heavy suites
  included, on the batch merged onto the train, before any of it lands. The
  queue requires the single check `ignored-test evidence`, which waits for
  every other job and demands every evidence owner but macOS's. Portable
  macOS runs on the newest train every night instead
  ([`macos-nightly.yml`](../.github/workflows/macos-nightly.yml), maintainer
  decision of 24 November 2026). A group that changes
  only documentation (plans, talks, research notes, the changelog; not the
  book, the manual or anything else a test or relish reads,
  [which jobs run](testing.md#which-jobs-a-pull-request-runs)) runs no code
  job: its code is its base's. When the
  queue drops a group, `queue-sweep.yml` cancels its run
  ([what a merge costs](testing.md#what-a-merge-costs-in-runners)).
- **The push to the train** runs nothing but CI policy when the queue's run
  on that exact commit passed every job at its first attempt, and everything
  when it didn't (a direct push, say). When the train's dependencies differ
  from `main`'s it still runs portable Linux, to save the cache its PRs
  restore. When it changes a file on `appliance.yml`'s path list (nearly
  every code change), the push also builds both appliance images and runs
  their QEMU tests. A newer push to the same train cancels that run, so at
  most one appliance build per train is going and only the latest train
  state finishes; a push run never cancels a pull request's run or a
  publish. PRs into a train built the image themselves until 27 December
  2026, when the maintainer moved it to the push: each run holds a runner
  for 60 to 90 minutes, and one per train PR had starved the merge queue
  for hours that day. A break still shows up within one merge, and the
  gate PR still blocks on its own run.
- **The gate PR** into `main` gets the light set on each push, because the
  merge queue has just run everything on the same code
  ([#1443](https://github.com/reliaburger/reliaburger/issues/1443)). At code
  freeze, label it `release-gate`: from then on it runs everything, and the
  evidence gate refuses it without every owner, macOS included. Merging it
  pushes to `main`, which runs everything again, and that run is the one the
  candidate build reuses. The gate PR is opened as a draft, and once it's
  ready for review the evidence gate refuses it until it carries the
  label, so it can't merge on the light set
  ([#2483](https://github.com/reliaburger/reliaburger/issues/2483)).
  It's a pull request into `main`, so `appliance.yml` builds the image
  for it too. Once it's ready, and when it changes a file `appliance.yml`'s path list
  names (any of `src/`, `ebpf/`, `build.rs`, `image/`, `Cargo.toml` or
  `Cargo.lock` among them, so in practice every gate PR), it also waits
  for the appliance's QEMU tests: `ci.yml`'s
  `appliance` job polls `appliance.yml`'s run on the PR's head commit for up
  to 160 minutes and fails unless it passed, and the evidence gate needs
  that job ([#2484](https://github.com/reliaburger/reliaburger/issues/2484)).
  If the appliance run goes red and a re-run turns it green, re-run the gate
  PR's failed CI jobs too.

So nothing reaches a train without every Linux job having passed on that
exact commit, and nothing reaches `main` without the full set. What enforces
each half:

- **The train**: ruleset 25015244 ("release trains merge queue") requires the
  merge queue and the `ignored-test evidence` check on every named train.
- **`main`**: `ignored-test evidence` is red on a ready gate PR without the
  `release-gate` label, and on any run missing an owner its selection needs.
  It blocks the merge only where a ruleset requires it: ruleset 13556416
  ("protect main") must list `pull_request` and `required_status_checks`
  for that check. Changing a ruleset is the maintainer's; until it lists
  both, merging a red gate PR is possible and the rule above is a
  convention, with `ci_reuse.py` as the backstop (a candidate never rests on
  a run that skipped a job). Check what `main` enforces with:

  ```
  gh api repos/reliaburger/reliaburger/rules/branches/main --jq '[.[].type]'
  ``` macOS runs on
the push to `main` and on `main`'s nightly, on the newest train every night,
on the release gate PR and on the candidate build, but not on ordinary pull
requests, on pull requests into a train or in the merge queue: the organisation's plan runs at most five
macOS jobs at once, each full run takes one
([portable macOS in one job](testing.md#portable-macos-in-one-job)), and in
the queue it set every group's length.

How the release still gets macOS:

- **The gate PR labelled `release-gate`** runs portable macOS, and its
  evidence gate refuses it without the `portable-darwin` owner.
- **The push to `main`** when the gate PR merges runs everything, macOS
  included.
- **The candidate build** reuses a `ci.yml` run only from a push or the
  nightly schedule, and only when `portable macOS` passed in it
  ([`ci_reuse.py`](../scripts/release/ci_reuse.py)); a merge-queue run never
  counts. Otherwise `validate-release` runs all of `ci.yml`, macOS included.
  A train's nightly build therefore runs it too.
- **The nightly on the newest train** shows a macOS break within a day, long
  before code freeze. A red one gets an issue the same day, like a flake.
- **The gate records a macOS run** on the candidate's train at freeze
  ([code freeze](#code-freeze), step 4), so a release never rests on hosted
  macOS runners being there.

The qualification scripts install staged builds on the hosts in the matrix
and never read a merge-queue run, so nothing there relied on the queue's
macOS job.

**A schedule-only workflow lives on `main`.** GitHub runs a `schedule`
trigger, and offers `workflow_dispatch`, from the default branch's copy of
the workflow only. `macos-nightly.yml`, `fuzz.yml` and `mutants.yml` pick
the newest train themselves once they run, but a change to one of them takes
effect only when it's on `main`: `macos-nightly.yml` sat on the 0.3.3 train
for days, never ran, and couldn't be dispatched
([#2481](https://github.com/reliaburger/reliaburger/issues/2481)). So a new
or changed schedule-only workflow goes to `main` in its own small PR, not
with the train, and the train carries the same copy so the gate PR doesn't
undo it. `open_train.py` refuses to open a train while the local tree has a
schedule-only workflow `main` lacks.

Drafts, and pull requests from a `0-4-0/` branch, run only select jobs, CI
policy and lint until they're marked ready for review
([which jobs run](testing.md#which-jobs-a-pull-request-runs)).
That job builds and tests `relish` and the macOS-only code; Bun's tests run
on Linux only ([what runs on macOS](testing.md#what-runs-on-macos-and-what-runs-on-linux)).
Dependabot's PRs never get macOS unless labelled; the nightly on `main`
covers them.

### Opening a train

A train opens with one command, run by a repository admin, because step 2
edits a ruleset and only an admin can
([#1053](https://github.com/reliaburger/reliaburger/issues/1053)):

```
python3 scripts/release/open_train.py release-X-Y-Z --milestone X.Y.Z --dry-run
python3 scripts/release/open_train.py release-X-Y-Z --milestone X.Y.Z [--from release-X-Y-W]
```

The dry run reads what it needs and prints every write it would make,
including the ruleset's new body, and makes none. Without `--dry-run`, the
script does the four steps in order and skips any that's already done, so
running it again finishes what a failed run started. Before step 1 it lists
`main`'s workflows and stops if a schedule-only one in the local tree (only
`schedule` or `workflow_dispatch` starts it) isn't there, naming it; the dry
run names it and goes on
([a schedule-only workflow lives on `main`](#merge-trains-and-their-ci)):

1. **Create the branch** `release-X-Y-Z` from `--from`: the previous
   train's frozen tip, or `main` (the default) once the previous release is
   out.
2. **Add the branch to the merge-queue ruleset** (25015244) by its exact
   name, and set the queue's `grouping_strategy` to `HEADGREEN` and
   `max_entries_to_build` to 5 where they differ
   ([settings](#merging-through-the-queue)), then check that `rules/branches/release-X-Y-Z` lists
   `merge_queue` and `required_status_checks`. The script stops if it
   doesn't, because a train without them has no queue
   ([merging through the queue](#merging-through-the-queue)). A pattern such
   as `refs/heads/release-*` would make this step unnecessary, but GitHub
   refuses it in a ruleset with a merge queue: "Wildcard ref names are not
   supported when merge queue is enabled" (HTTP 422). So every train is
   named, and the list keeps the old trains, which is harmless.
3. **Create the milestone** `X.Y.Z`.
4. **Open the gate PR** from the train into `main`, with an empty list of
   `Fixes` lines that grows as PRs merge
   ([every issue closes itself](#every-issue-closes-itself)). GitHub won't
   open a PR with no commits, so on a fresh branch the script prints the
   `gh pr create` command instead. Run it, or the script again, once the
   first PR has merged.

The first PR into the train **bumps the version**: it sets the version in
`Cargo.toml` (and its lockfile entries), so everything built from the train
says which release it's heading for.

Without the script, step 2 by hand is:

```
gh api repos/reliaburger/reliaburger/rulesets/25015244 > ruleset.json
# add "refs/heads/release-X-Y-Z" to .conditions.ref_name.include, and in the
# merge_queue rule set "grouping_strategy": "HEADGREEN" and
# "max_entries_to_build": 5, then
gh api -X PUT repos/reliaburger/reliaburger/rulesets/25015244 --input ruleset.json
gh api repos/reliaburger/reliaburger/rules/branches/release-X-Y-Z
```

and the last command must list `merge_queue` and `required_status_checks`.

### Every issue closes itself

Every issue a release resolves closes automatically when its fix reaches
`main`, never by hand (maintainer decision of 6 November 2026). GitHub only
acts on a closing keyword such as `Fixes #1234` when the PR merges into the
default branch, so the keyword in a PR into a train does nothing. Four rules
make up for that:

- **The train's commits say it too.** A PR into a train carries `Fixes #N`
  in its body and in its commit messages, one line per issue. The commits
  reach `main` with the gate PR, and GitHub closes the issue then. That
  cuts both ways: "close", "closes", "fix", "fixes", "resolve" or
  "resolves" before `#N` closes the issue wherever it stands in the
  message, even after "doesn't", so write "`#N` stays open" instead.
- **The gate PR names every issue.** The gate PR is the only PR into the
  default branch, so its body is where GitHub reads the keywords. It lists
  `Fixes #N` for every issue that any PR merged into the train fixes, and
  the line goes in as each PR merges, not in a sweep at the end. Then every
  fixed issue closes the moment the gate PR merges. An issue that closes by
  hand after a manual record, such as a hardware exit test, is named in the
  body as well, without the keyword, with the record it waits for. Before
  the gate PR merges into `main`, check the body against the train: list the
  train's merged PRs and commits, collect their lines, check each issue on
  GitHub, and keep the list in
  `docs/qualification/DATE-vX.Y.Z-freeze-fixes.txt` with the issues that
  stay open and why
  ([0.2.8's](qualification/2026-11-09-v0.2.8-freeze-fixes.txt)).
- **Unfinished issues move at freeze.** An issue the train only partly
  resolves is split, the done part closed by the train and the rest filed
  for the next release, or moved to the next milestone whole, with the
  decision recorded on it. `Part of #N` is for an issue that stays open on
  purpose.
- **The milestone is empty after the release.** Once the gate PR has merged
  and the post-release docs PR with it, the release's milestone holds no open
  issue. One still open is either a missing `Fixes` line, which you add in
  the next PR to `main`, or an issue that should have moved at freeze.

### Merging through the queue

Every train merges through GitHub's merge queue (maintainer decision of 6
November 2026). The repository ruleset "release trains merge queue" holds the
queue and its one required check, `ignored-test evidence`, and it names each
train branch exactly: GitHub doesn't allow a wildcard such as `release-*` in a
ruleset with a merge-queue rule; retargeting it to one fails with "Wildcard
ref names are not supported when merge queue is enabled" (#1053). So when a
train opens, an admin adds its branch (`refs/heads/release-0-2-8`, say) to
that ruleset by name, in the same sitting as creating the branch
([opening a train](#opening-a-train)). A train missing from the ruleset has
no queue, and its PRs merge on the light set alone; that's how 0.2.2 to 0.2.6
merged, because the ruleset still named only `release-0-2-1`.

Merge a reviewed PR whose checks have passed into a train with
`gh pr merge --merge`, or the "Merge when ready" button, which adds it to
the queue. Don't use `--auto` (maintainer decision of 17 November 2026): a
PR queues only once a person has seen it green. GitHub can drop a PR from
the queue without saying so, so afterwards check that `isInMergeQueue` is
true, and again after any queue event. The queue
builds each PR alone on a temporary branch, `gh-readonly-queue/<train>/pr-<N>-<base>`,
whose base is the entry ahead of it (or the train), and `ci.yml`'s
`merge_group` trigger runs every job but portable macOS on it. The queue
groups by `HEADGREEN`: a PR lands once `ignored-test evidence` passes on its
own entry or on an entry behind it, whose commit contains it. Up to
`max_entries_to_build` entries build at once, and up to
`max_entries_to_merge` that have passed land in one push; neither puts two
PRs in one build. An entry that fails, with nothing behind it green, drops
out, and every entry behind it is rebuilt without it.

**Check for a conflict with the queue first.** Run `python3
scripts/ci/queue_conflicts.py <PR>` before queueing. A PR that conflicts with
an entry ahead of it is never built: the queue marks it `UNMERGEABLE`, builds
the entries behind it past it, and drops it for `merge_conflict` only when it
reaches the head, an hour or two later, while the PR page still says it's
queued. On 24 November 2026 four 0.3.3 PRs waited 1.6 to 2.6 hours like that,
and all four merged cleanly onto the train: each conflicted with a PR still in
the queue that edited the same rows of `docs/flakes.md` or `CHANGELOG.md`. The
script merges the PR onto the last built entry, names the entry that brings in
the conflict, and exits 1. Wait for that entry to land, merge the train in,
and queue again. `merge=union` isn't the answer for those two files: it
keeps a stale flake row beside its fixed copy and files changelog bullets
under the wrong heading
([the measurements](qualification/2026-11-24-merge-queue-experiments.md)).

**Settings.** The same record measured the queue's runners: with eight
groups building at once, a group's jobs waited more than twice as long for a
runner as they ran, and the slowest group took the whole 240-minute timeout.
Build concurrency doesn't change the runner-minutes the queue uses, since each
entry is built once, but 1 would land under one PR an hour against the 2.25
an hour that week. The recommendation for the maintainer was
`max_entries_to_build` 3 and `check_response_timeout_minutes` 360, keeping
"only merge non-failing pull requests" (`ALLGREEN`). Since 27 December 2026
the ruleset builds 5 at once and groups by `HEADGREEN`, so a green entry
lands the ones ahead of it without each needing its own green build, and
`open_train.py` sets both on every train it opens.

Why bother, when the push to the train runs everything anyway? Because the
push runs after the merge. Without the queue, a PR that passed the light set
could break the heavy suites, and the train would carry the break
until someone noticed the push run. Merges also landed faster than the push
runs finished: each merge cancelled the previous push run, so in early
November four of six pushes to `release-0-2-7` were cancelled 31 to 52
minutes in, and those commits never had a finished full run. With the queue,
every commit on a train has passed every Linux job before it got there.
macOS is the one exception: the nightly on the newest train finds a macOS
break within a day, and the release gate PR and the push to `main` run it
before anything ships.

## Refreshing dependencies

The first PR on every minor release's train refreshes the dependencies, so
the whole soak gate runs against the new set rather than a lockfile nobody
has looked at since the last advisory
([#1026](https://github.com/reliaburger/reliaburger/issues/1026)). 0.2.1's
gate found why this matters: the soak bricked a Raft store with a redb crash
that redb 4.2.0 had already fixed, while we still locked 2.6.3
([#1024](https://github.com/reliaburger/reliaburger/issues/1024)).

1. Run `make outdated` and save its output for the PR. It lists what `cargo
   update` would move and every crate a major version behind.
2. Run `cargo update`. It stays within the ranges in `Cargo.toml`, so it
   never crosses a major version. Check that `Cargo.lock` has no `git`
   sources.
3. If `time` or `thiserror` moved, copy their new versions into the `=` pins in
   `tests/contracts/cron/Cargo.toml` and run `cargo update --manifest-path
   tests/contracts/cron/Cargo.toml`. CI's optimised cron contract fails
   when the two graphs differ.
4. Run `make audit`, `make ci` and every gated target, and add the `full-ci`
   label to the PR.
5. If one crate's update breaks something, pin it back with `cargo update -p
   <crate> --precise <old version>`, name it in the PR, and open an issue.
6. Pick the majors worth taking this release from the `make outdated` list
   and bump them one crate per PR, security-relevant crates first. A bump
   that changes a wire or durable format bumps `protocol` or `state` in
   `CURRENT` (`src/compatibility.rs`).
7. Check the appliance's runc. The image builds runc from the upstream
   release `RUNC_VERSION` and `RUNC_SHA256` pin in `image/mkosi.conf`
   ([#2909](https://github.com/reliaburger/reliaburger/issues/2909)), so no
   Ubuntu update moves it. This fails when a newer patch release of the
   pinned series is out, and names any newer series:

   ```sh
   python3 image/tests/runc_pin.py newer image \
     $(gh release list -R opencontainers/runc --limit 50 --exclude-pre-releases --json tagName --jq '.[].tagName')
   ```

   A bump is one PR: the version, and the SHA-256 of the release's
   `runc.tar.xz`, which `gh release view v<version> -R opencontainers/runc
   --json assets` lists as its `digest` and the release's signed
   `runc.sha256sum` lists too. The image job's next build, and its seeded
   pair, check what it built. Read the release notes for security fixes
   between trains too: the weekly OS build ships a bump on its own, without
   a Reliaburger release.

Between releases, [Dependabot](../.github/dependabot.yml) opens one grouped
PR a week per ecosystem. Its Cargo PR is lockfile-only, the same `cargo
update` as step 2; it never proposes a major version, which stays a
deliberate PR of its own. It leaves the `dtolnay/rust-toolchain` tags alone,
because those are the compiler pins below. The weekly
[`security.yml`](../.github/workflows/security.yml) run prints `make
outdated` in its job summary.

## Compiler baseline

The source minimum is Rust 1.97 (`Cargo.toml`); CI checks the locked dependency
graph and runs both feature configurations on 1.97.0. Native release jobs pin
Rust 1.98.0 and build with `--locked`. The power-cut and reboot lanes of the
[release gate](#the-release-gate)'s step 5 build the candidate in their VM
with that same compiler:
[`guest-rust-toolchain.sh`](../scripts/release/guest-rust-toolchain.sh) names
it, and [`power-cut-vm.yaml`](../scripts/release/power-cut-vm.yaml) installs
it ([#3201](https://github.com/reliaburger/reliaburger/issues/3201)). To
change this policy, update the manifest, workflow pins, those two files and
the installation docs together, then rerun minimum-compiler, native-build and
upgrade qualification. `GuestBuildToolchainTests` in
`scripts/release/test_power_cut_reboot.py` fails while the guest's compiler
differs from the one `build.yml`'s `build-binaries` job pins. A compiler
change produces a new
candidate and new checksums; never replace an existing release's binaries.
The compiler pin does not promise identical bytes across different linkers or
host operating systems.

### Third-party actions are pinned to a commit

Every action outside `actions/*` is referenced by a full commit SHA with its
tag in a trailing comment, `uses: Swatinem/rust-cache@<40 hex> # v2.9.3`
(#2405). A tag is a pointer its owner can move, and `build-binaries` runs
`rust-cache` and the toolchain action before it compiles what `candidate`
signs and attests: a moved tag would give a truthfully signed release that
isn't what the source says. `ActionPinTests` in
`scripts/ci/test_ci_workflow.py` refuses an unpinned `uses:`.

Dependabot's weekly "Actions" PR moves a pin and its comment together. The one
exception is `dtolnay/rust-toolchain`, which Dependabot ignores: its commit is
pinned the same way, and each step names the compiler in its `toolchain:`
input (1.97.0 for the minimum-Rust job, 1.98.0 everywhere else). Move that
commit by hand, with the compiler, under the policy above. First-party
`actions/*` stay on tags.

## Release profile and binary size

`[profile.release]` sets `strip = true` and `codegen-units = 1`. Release builds
never carried debug info (Cargo drops it by default); the 0.1.0 candidate's
binaries were big because of the symbol table and because sixteen codegen units
per crate each kept their own copies of generic code. The two settings halve
every binary:

| Asset | Staged candidate | Now |
| --- | ---: | ---: |
| `relish-macos-aarch64` | 177.8 MB | 90.5 MB |
| `relish-linux-aarch64` | 201.8 MB | 94.6 MB |
| `bun-linux-aarch64` | 230.4 MB | 104.9 MB |

A cold quickstart on Apple silicon downloads 320 MB less (961 MB instead of
1,281 MB, most of what's left being the guest image). The price is a
rebuild of the `reliaburger` crate that's two to three times slower, because
that crate no longer compiles in parallel pieces; expect the "Build locked
release binaries" step to grow from 5–11 minutes to roughly 12–30, which is
still off the candidate workflow's critical path. Fat LTO saved only 3 MB more
and took 23 minutes even warm, and thin LTO made the code bigger, so neither
is on.

Panics still print their message and `file:line`, but `RUST_BACKTRACE=1`
shows no function names in a released binary. Ask for the panic line in bug
reports; for function names, build from source with
`CARGO_PROFILE_RELEASE_STRIP=none`. Nothing reads symbols at runtime. The
measurements, including build times and the backtrace check, are in
[qualification/2026-09-24-binary-size.md](qualification/2026-09-24-binary-size.md).

### The source bundle

From 0.2.7 every release `relish` carries the build, test and read set it was
built from, as one zstd tarball of about 4.7 MB
([#1570](https://github.com/reliaburger/reliaburger/issues/1570)). `build.rs`
packs it at level 19, which adds about 10 seconds to the release build. The
build job sets `RELIABURGER_REQUIRE_CLEAN_SOURCE=1`, so `build.rs` fails the
build when git lists any change in the embedded paths: a release bundle is
exactly its commit.

Bun decodes zstd image layers with the same `zstd` crate
([#2465](https://github.com/reliaburger/reliaburger/issues/2465)), so the
release targets must keep building it with `default-features = false`.

From 0.2.8 `candidate.json` names the bundle too, as `source_digest`
([#1694](https://github.com/reliaburger/reliaburger/issues/1694)). Each build
job runs `relish agent source version --offline` on the `relish` it built and
pipes it to `candidate.py bundle-digest`, which refuses an answer whose
`relish.dirty` isn't `false`, and uploads the digest as the
`source-digest-<platform>` artefact. The candidate job's `candidate.py
agreed-source-digest` requires one digest from every `relish` platform, all
equal, and the record and check steps pass it with `--source-digest`. Staging
and promotion take it from the record, which the qualified SHA-256 pins, and
refuse a record without one. To check that a binary carries the released
source, compare its envelope's `relish.source_digest` with the release's:

```sh
relish agent version | jq -r .relish.source_digest
gh release download v0.2.8 --repo reliaburger/reliaburger --pattern candidate.json -O - | jq -r .source_digest
```

`relish.dirty` comes from `build.rs`, which asks git at build time; a
running binary has no checkout to compare with.

## Cluster compatibility

0.1.0 requires fresh clusters. Preserve pre-release development data separately;
startup and recovery refuse it rather than attempting an implicit migration.
Do not copy a format stamp onto old data to bypass this check. Bun also refuses
legacy workload-ID aliases and inconsistent ownership records without touching
their runtimes or deleting their records. Canonical identity must agree with the
recorded app, namespace and replica; startup does not rename surviving owners.

Run `bun --compatibility` to read the binary's current `protocol` and `state`
generations as JSON without starting a node. `GET /v1/version` includes the same
contract. Different product versions may
roll or roll back only when both generations match exactly. The agent verifies
the signed executable and checks this contract before staging it. Joins and
cluster transports also enforce compatibility; absent evidence is a refusal.

Every refusal leads with the formats it found and the ones this binary needs,
names the binary's version (and commit, when the build recorded one), and
links back here, because `journalctl` cuts long lines at the terminal's width:

```text
incompatible state format: found 63; this binary (reliaburger v0.2.0 (465fdeb)) needs 68. Pre-1.0 builds don't migrate state: …
incompatible cluster formats: found protocol 46, state 63; this binary (reliaburger v0.2.0 (465fdeb)) needs protocol 51, state 68. …
```

Before 1.0 nothing migrates between generations, so there are two ways
forward: run the release that wrote the data (or that the rest of the cluster
runs), or move the data directory aside and recreate the cluster. Both leave
the refused data untouched.

### Compatibility before 1.0.0

Until 1.0.0 every release is a development release, and we don't keep
backwards compatibility (maintainer decision, 28 September 2026). There are no
migrations, no mixed-version clusters across a format change and no feature
gates. Any incompatible wire or durable-state change bumps `protocol` or
`state` in `src/compatibility.rs`; nodes then refuse old peers and old state,
so an upgrade across that bump means starting a fresh cluster. So
`relish upgrade` works only between builds of the same format (maintainer
decision D31 in [#674](https://github.com/reliaburger/reliaburger/issues/674),
10 October 2026). Every release from 0.1.0 to 0.2.2 bumped a format. 0.2.3
is the first to keep its predecessor's pair, so a 0.2.2 cluster could roll
onto it in place
([upgrading from 0.2.2](#upgrading-from-022)). That walk, the first between
two published releases, ran on 29 October 2026
([record](qualification/2026-10-29-rolling-walk-0.2.2-to-0.2.3.md)). 0.2.4
bumps both again (protocol 55, state format 72), so a 0.2.3 cluster moves to
it as a fresh cluster ([upgrading from 0.2.3](#upgrading-from-023)).
Qualifying a release's walk from its predecessor is a goal, not a release
gate.

A fresh cluster doesn't have to mean re-applying everything by hand. From
0.3.6, `relish cluster export DIR --seal-to KEY` writes the old cluster's
apps, scheduled jobs, namespaces, quotas, permissions, policies and sealed
secrets as `relish apply` TOML, and `relish cluster import DIR --key FILE`
applies them to the new cluster
([#2108](https://github.com/reliaburger/reliaburger/issues/2108); the manual's
[Upgrades chapter](manual/12_operations.md#carrying-your-configuration-to-a-fresh-cluster)).
It's a logical export, not a migration: its `manifest.toml` carries the
export's own `format = 1`, which a `protocol` or `state` bump doesn't change,
and it lists what it left out (tokens, history, volume data and the rest). It
has to exist on the cluster you leave, so the first crossing it helps is
0.3.6 to the next format bump. That crossing is also the first that can test
it across a real bump: from 0.4.0's gate, export a cluster on the previous
release, import it into the candidate and check every app comes up healthy
([plan](plans/archive/2026-12-06-plan-config-export.md)). The pre-1.0 rule for known harness artefacts in
the V02 soak (step 4 of [staging a candidate](#staging-a-candidate))
stays as it is.

From 1.0.0 this section no longer applies: the
[plan for upgrades across a format change](plans/2026-12-31-plan-upgrades-across-formats.md)
says what replaces it.

Leader-last upgrade ordering does not make an unknown Raft request safe during
elections. Qualify the actual old/new binary pair before advertising it as
supported.

### Versions on main

Once main changes a format after a release, its `Cargo.toml` moves to the next
version with a `-dev` suffix (after 0.1.6's formats changed, main became
`0.2.0-dev` until the 0.2.0 release dropped the suffix; the first format
change after 0.2.0 moves it to the next `-dev`, such as `0.2.1-dev`). A build
from main then can't pass for the release before it: its refusals name the
`-dev` version, its binaries don't collide with the real `bun-v0.2.0` in a
binary store, and `relish setup --quickstart` refuses to download nodes for
it, because no `-dev` release exists and the last published one speaks older
formats. Pass `--development-binaries` (see the
[quickstart](quickstart.md#development-qualification)) to run one.
Drop the suffix in the change that prepares the release, before
`build.yml` builds the candidate, since the build reads the tag from
`Cargo.toml`.

### Upgrading from 0.1.0

0.1.1 can't roll onto a 0.1.0 cluster. The protocol is still 27, but the
state format moved from 44 to 46 (the snapshot layout and the log store's
ingest checkpoint changed), so 0.1.0 → 0.1.1 needs a fresh cluster. Move the
data directories aside (or `relish local destroy --yes` a laptop cluster),
install 0.1.1 and recreate the cluster, then re-apply your apps.

If you try anyway, nothing moves. A 0.1.0 node asks every candidate for
`bun --compatibility` after checking its signatures and before staging it, and
refuses 0.1.1's `{"protocol":27,"state":46}` with a 409. A single node's
`relish upgrade start v0.1.1` fails with that message. In a 0.1.0 or 0.1.1
cluster, `start` records the run, the first node it directs refuses, and the
run pauses with `directive to NODE refused: incompatible binary: …` while
every node keeps running the old release. `relish upgrade abort` ends the
paused run, because no node moved.

From 0.1.2 the leader refuses before it records anything. It fetches the
candidate, checks its signatures and runs `bun --compatibility` on it, and
`start` fails with both format pairs. A 0.1.6 cluster refuses 0.2.0 like this:
`refusing to upgrade to v0.2.0: incompatible binary: found protocol 51, state 68; this cluster (reliaburger v0.1.6 (…)) needs protocol 46, state 63`.
A cluster `relish upgrade rollback vX` is checked the same way: the leader
asks every node which versions its binary store holds (`installed_versions`
in `GET /v1/version`) and refuses a version any node lacks, naming those
nodes, instead of pausing on the first node's
`version vX is not installed in the binary store`.

A laptop cluster refuses the other way. Rerunning setup with a newer
installer finds a saved record that names the older release, so it names
both versions and tells you to run `relish local destroy --yes` (with
`--name` for a cluster not called `laptop`) and set it up again. Before 0.1.2
the message only said the existing cluster's parameters differ.

### Upgrading from 0.1.1

0.1.2 can't roll onto a 0.1.1 cluster either. Pickle's catalogue now records
each image index entry's platform, and image listings carry it, so the
protocol moved from 27 to 28 and the state format from 46 to 47. Recreate the
cluster the same way as above. A 0.1.1 cluster behaves as a 0.1.0 one does
when you try: the first node refuses 0.1.2's `{"protocol":28,"state":47}` and
the run pauses until `relish upgrade abort`.

### Upgrading from 0.1.2

0.1.3 can't roll onto a 0.1.2 cluster. The scheduler now records the apps a
namespace quota keeps unplaced, the volume home a managed-volume app waits
for, and a cluster-wide ordinal for every placement; the cluster-wide views
ask each peer for its own deploy history, events and jobs and stream logs as
`LogFrame` JSON (F07); and gossip, leader hints and Raft carry the recovery
fence's epoch. So the protocol moved from 28 to 33 and the state format from
47 to 49.
Recreate the cluster the same way as [from 0.1.0](#upgrading-from-010): move
the data directories aside (or `relish local destroy --yes` a laptop
cluster), install 0.1.3 and re-apply your apps.

This is the first release where trying anyway is refused up front. 0.1.2's
leader checks the candidate before it records a run (#350), so
`relish upgrade start v0.1.3` on a 0.1.2 cluster fails straight away with
`found protocol 33, state 49; this cluster (reliaburger v0.1.2 (…)) needs protocol 28, state 47`,
and no node moves. There's no paused run to abort.

A council of exactly two voters (a two-node cluster, or a bigger one whose
council hasn't grown past two yet) can't roll an upgrade at all. Each voter
goes down for its swap in turn, and the one left behind is short of the two a
quorum needs. Up to 0.1.2, `start` accepted such a run anyway, and the leader
held it in `UpgradingCouncil` for good: `relish upgrade status` gave no
reason, and `relish upgrade abort` refused because the run wasn't paused. A
run stuck like that carries on once a third node joins and the council
promotes it, since three voters can spare one.

From 0.1.3, `start` and a cluster `relish upgrade rollback` refuse a
two-voter council before recording anything, with
`a council of 2 voters can't upgrade one voter at a time: … Add a node so the council has at least three voters, then start again`.
A run that loses a voter after it started still waits in the council phase,
and the leader now logs `cluster upgrade ID waiting: N of M voters alive` once
when the wait begins.

### Upgrading from 0.1.3

0.1.4 can't roll onto a 0.1.3 cluster. A peer's `/v1/events` answer can now
carry the `token`, `secret` and `identity` audit kinds, which 0.1.3 can't
read, and each node offers its own live events as a feed the others follow.
So the protocol moved from 33 to 34; the state format stays at 49. Recreate
the cluster the same way as [from 0.1.0](#upgrading-from-010): move the data
directories aside (or `relish local destroy --yes` a laptop cluster), install
0.1.4 and re-apply your apps. 0.1.3's leader refuses the upgrade before it
records a run, with
`found protocol 34, state 49; this cluster (reliaburger v0.1.3 (…)) needs protocol 33, state 49`.

### Upgrading from 0.1.4

0.1.5 can't roll onto a 0.1.4 cluster. The leader sweeps expired API tokens
through a new Raft entry, and each peer answers the token list for itself
with scope and last use (F05 I2). The codebase-audit fixes add more to the
council's log and to what nodes exchange: per-blob upload receipts in
Pickle, owned metrics and log archive prefixes, batch attempt identities
and whole-pass admission, run-before migration fences, webhook trigger
receipts, and complete spec fingerprints for `apply --dry-run`. So the
protocol moved from 34 to 40 and the state format from 49 to 58. Recreate
the cluster the same way as [from 0.1.0](#upgrading-from-010): move the data
directories aside (or `relish local destroy --yes` a laptop cluster), install
0.1.5 and re-apply your apps. 0.1.4's leader refuses the upgrade before it records a run, with
`found protocol 40, state 58; this cluster (reliaburger v0.1.4 (…)) needs protocol 34, state 49`.

### Upgrading from 0.1.5

0.1.6 can't roll onto a 0.1.5 cluster. Most of what it adds lives in the
council's state or crosses the wire between nodes:

- apps and jobs store their image bound to a digest
  (`nginx:1.27@sha256:…`), in their specs, deploy history and the
  pull-through cache (F03a);
- a council holds several CAs per role, with a record of every node's leaf,
  and sends the trusted set in joins, signing answers and node snapshots
  (F04 R1, R2);
- rotating an intermediate adds Raft entries for the pending CSR and for each
  node's trust acknowledgement, and a call a node makes to the leader
  (F04 R4);
- a rotated API token keeps its old secret beside the new one for the grace
  period (F05 I3);
- a namespace can have its own secret key, a new field on every namespace
  (F05 I4).

So the protocol moved from 40 to 46 and the state format from 58 to 63.
Recreate the cluster the same way as [from 0.1.0](#upgrading-from-010): move
the data directories aside (or `relish local destroy --yes` a laptop
cluster), install 0.1.6 and re-apply your apps. 0.1.5's leader refuses the
upgrade before it records a run, with
`found protocol 46, state 63; this cluster (reliaburger v0.1.5 (…)) needs protocol 40, state 58`.

Four things behave differently once you're on 0.1.6:

- **Images bind to a digest at apply.** `relish apply` resolves each tag and
  stores `name:tag@sha256:…`, so every node and every restart runs the same
  bytes. Applying again is how you pick up a tag that has moved. An apply
  fails if the registry doesn't answer and the pull-through cache doesn't
  hold the tag
  ([images and volumes](manual/11_images-and-volumes.md)).
- **`deployer` and `read-only` tokens expire after 90 days** unless you pass
  `--ttl-days` or `--no-expiry` to `relish token create`, or change
  `[security.tokens] default_ttl`. Admin tokens still get no default expiry.
  Tokens you re-create after the upgrade pick up the default, so check what
  your CI holds ([security](manual/10_security.md)).
- **Back up the root CA yourself.** Run `relish ca backup` on the node where
  `relish init` ran, as soon as the new cluster is up, and store the file off
  the cluster. `relish ca rotate` asks for it to sign a new intermediate, and
  the root's key never enters the council
  ([security](manual/10_security.md)).
- **Namespace secret keys are opt-in.** Every namespace keeps sharing the
  cluster key until you set `secret_key = true` in its `[namespace.X]`
  section, so values encrypted to the cluster key keep working. Opting in
  re-seals the namespace's apps; re-encrypt the values in your own config
  with `relish secret pubkey --namespace X`, or the next apply puts the
  cluster-sealed ones back.

### Upgrading from 0.1.6

0.2.0 can't roll onto a 0.1.6 cluster. Its jobs live in the council:

- task arrays replicate through Raft, with node ledgers on disk, recovery and
  grant fences, ownership ranges and indexed result pages;
- reusable job definitions, immutable run provenance and schedule
  occurrence claims share one execution store;
- every job names its runtime explicitly instead of having it inferred;
- grant lookahead learns from a recent-duration histogram that travels in
  Raft snapshots.

So the protocol moved from 46 to 51 and the state format from 63 to 68. A
0.1.6 leader refuses `relish upgrade start v0.2.0` before it records a run,
with `found protocol 51, state 68; this cluster (reliaburger v0.1.6 (…)) needs protocol 46, state 63`.
And a sealed council backup from 0.1.6 can't seed a 0.2.0 cluster:
`relish council recover --from` refuses state of another generation. So the
move is a fresh cluster, and nothing the old council held comes across:

- **Secrets.** The new cluster has new keys, so values sealed to the old
  cluster key or a namespace key don't decrypt. Re-encrypt each one with the
  new cluster's `relish secret pubkey` (`--namespace X` for a namespace
  with its own key) before re-applying.
- **API and join tokens.** Create them again with `relish token create` and
  update whatever holds them, such as CI secrets and GitOps webhooks.
- **The CA.** `relish init` makes a new root and intermediates. Clients and
  anything else that trusts the old root must trust the new one, and the new
  root needs its own `relish ca backup`.
- **Job history.** Runs, task arrays, schedules and their results lived in
  Raft. Export anything you need (`relish jobs`, `relish batch results`)
  before you stop the old cluster.
- **Volumes.** Snapshot them with `relish snapshot` and restore them into the
  new cluster; the data directories you move aside still hold them too.

The steps:

1. Export what you want to keep: secrets in your config are already there;
   job results, token holders and volume snapshots are not.
2. Stop bun on every node and move each data directory aside (or run
   `relish local destroy --yes` for a laptop cluster).
3. Install 0.2.0 on every node and create the cluster as you did the first
   time (`relish init`, then join the other nodes).
4. Re-create tokens, re-encrypt secrets to the new keys, restore volume
   snapshots and re-apply your apps and jobs.
5. Back up the new root CA with `relish ca backup`.

`relish upgrade check` from 0.2.0 on reads each release's pair from the
metadata and says when a release needs this instead of a rolling upgrade.

### Upgrading from 0.2.0

0.2.1 can't roll onto a 0.2.0 cluster either. Its fixes change what the
council and the nodes store and send: GitOps ownership and configuration in
Raft, recovery ids on every Raft message, durable registry tags, node-by-node
rollouts, partial placement, gossip replay protection, compacted task results,
new fence files, SHA-256 token hashes and redb 4's file format for the Raft
store (the full list is in `src/compatibility.rs`). So the protocol moved from
51 to 52 and the state format from 68 to 69, and a 0.2.0 leader refuses
`relish upgrade start v0.2.1` before it records a run.

The move is a fresh cluster, as [from 0.1.6](#upgrading-from-016), with the
same steps and the same losses: secrets re-encrypted to the new keys, tokens
created again, a new CA, job history exported first and volumes restored from
snapshots. Tokens have to be reissued anyway, because 0.2.1 stores their
hashes differently.

### Upgrading from 0.2.1

0.2.2 can't roll onto a 0.2.1 cluster either. Gossip, reporting frames and
the Raft log's vote, log ids and encrypted-entry envelope are postcard now,
not bincode. Exec answers carry the command's exit code, jobs carry a
per-command process limit, and faults can name a job's task (the full list is
in `src/compatibility.rs`). So the protocol moved from 52 to 53 and the state
format from 69 to 70, and a 0.2.1 leader refuses `relish upgrade start v0.2.2`
before it records a run.

The move is a fresh cluster, as [from 0.2.0](#upgrading-from-020), with the
same steps and the same losses.

### Upgrading from 0.2.2

0.2.3 keeps 0.2.2's formats: protocol 53 and state format 70. It's the first
release that doesn't bump one, so a 0.2.2 cluster's nodes accept 0.2.3's
binary, and `relish upgrade start v0.2.3` rolls it in place. We walked a
three-node laptop cluster from the published 0.2.2 to the published 0.2.3 on
29 October 2026 ([record](qualification/2026-10-29-rolling-walk-0.2.2-to-0.2.3.md)): every node moved, leader last, in
2 min 20 s, with the council, cron jobs and `relish wtf` healthy throughout.
One thing didn't hold: each node's app replicas were replaced rather than
kept, because a restarting node reported itself not ready and the leader
moved its replicas
([#1449](https://github.com/reliaburger/reliaburger/issues/1449)). Both
releases do it on any Bun restart; 0.2.4 fixes it. Expect your apps to
restart, and sometimes move, once per node during this walk.

### Upgrading from 0.2.3

0.2.4 can't roll onto a 0.2.3 cluster. Policies, templates, sidecars, stop
hooks, secret provider references, runtime knobs and resource owners all
live in Raft desired state and node syncs, and nodes report the secret
providers, runtime knobs and shared networks they support (the full list is
in `src/compatibility.rs`). So the protocol moved from 53 to 55 and the state
format from 70 to 72, and a 0.2.3 leader refuses `relish upgrade start v0.2.4`
before it records a run.

The move is a fresh cluster, as [from 0.2.0](#upgrading-from-020), with the
same steps and the same losses.

### Upgrading from 0.2.4

0.2.5 can't roll onto a 0.2.4 cluster. An init container's `env` is a new
field in Raft desired state and node syncs, and `InitContainerSpec` refuses
unknown fields, so a 0.2.4 node couldn't decode an app that sets it
([#1498](https://github.com/reliaburger/reliaburger/issues/1498)). So the
protocol moved from 55 to 56 and the state format from 72 to 73, and a 0.2.4
leader refuses `relish upgrade start v0.2.5` before it records a run.

The move is a fresh cluster, as [from 0.2.0](#upgrading-from-020), with the
same steps and the same losses. The next release that keeps 0.2.5's pair can
roll from it, and it won't move a restarting node's replicas
([#1449](https://github.com/reliaburger/reliaburger/issues/1449)).

### Upgrading from 0.2.5

0.2.6 can't roll onto a 0.2.5 cluster. A node with no Raft seat now asks the
leader for its view of the security state over a new route between nodes,
`GET /v1/cluster/security-view`
([#1548](https://github.com/reliaburger/reliaburger/pull/1548)), which a
0.2.5 leader doesn't serve. So the protocol moved from 56 to 57; the state
format stays at 73. A 0.2.5 leader refuses `relish upgrade start v0.2.6`
before it records a run.

The move is a fresh cluster, as [from 0.2.0](#upgrading-from-020), with the
same steps and the same losses.

### Upgrading from 0.2.6

0.2.7 keeps 0.2.6's formats, protocol 57 and state format 73: `CURRENT` in
`src/compatibility.rs` is the same at both tags. So a 0.2.6 cluster's nodes
accept 0.2.7's binary, and `relish upgrade start v0.2.7` rolls it in place,
workers first and the leader last. It's the first pair of releases that can
roll since 0.2.2 and 0.2.3, and the first since 0.2.4 stopped moving a
restarting node's replicas
([#1449](https://github.com/reliaburger/reliaburger/issues/1449)).

No one has yet walked a cluster from the published 0.2.6 to the published
0.2.7. The gate's upgrade walks went from the candidate to a soak build of
the same commit and back
([8-hour final](qualification/2026-11-07-v0.2.7-job-qualification.md)), which
proves the walk itself but not the two releases together. If a walk fails, a
fresh cluster, as [from 0.2.0](#upgrading-from-020), still works.

### Upgrading from 0.2.7

0.2.8 can't roll onto a 0.2.7 cluster. Agent leases and proposals are new
Raft requests and new fields in desired state
([#1682](https://github.com/reliaburger/reliaburger/issues/1682),
[#1686](https://github.com/reliaburger/reliaburger/issues/1686)), every audit
record names the kind of principal that acted, and the new cluster summary
behind `relish status` adds fields to node reports
([#1788](https://github.com/reliaburger/reliaburger/pull/1788)). So the
protocol moved from 57 to 58 and the state format from 73 to 74, once for the
whole release, and a 0.2.7 leader refuses `relish upgrade start v0.2.8`
before it records a run.

The move is a fresh cluster, as [from 0.2.0](#upgrading-from-020), with the
same steps and the same losses. A script that read `relish status -o json`
as a list of instances should read `relish apps --instances -o json` instead.

### Upgrading from 0.2.8

0.3.0 can't roll onto a 0.2.8 cluster. The appliance OS rollout and the
cluster-wide council size are new Raft requests and new fields in council
state, and OIDC signing-key rotation adds two more requests and a field in
the security state
([#709](https://github.com/reliaburger/reliaburger/issues/709)); the full
list is in `src/compatibility.rs`. So the protocol moved from 58 to 60 and
the state format from 74 to 76, and a 0.2.8 leader refuses
`relish upgrade start v0.3.0` before it records a run. The train bumped
twice: once at its first format change (59/75) and once at its end, so a
pre-release build made between the two is refused like any other format.

The move is a fresh cluster, as [from 0.2.0](#upgrading-from-020), with the
same steps and the same losses, and one change to how you start it: the root
CA is now offline
([#709](https://github.com/reliaburger/reliaburger/issues/709)). `relish
init` writes the root's private key only into the backup you name with
`--root-backup`, and without a terminal it needs `--passphrase-file` or
`--recipient` too. The setups that run on your machine write it there,
sealed to a fresh age identity, and print both paths. `relish ca backup` now
only re-seals such a backup (`--from`). Keep that backup somewhere safe and
off the cluster: it's the only copy of the root's key.

### Upgrading from 0.3.1

0.3.2 can't roll onto a 0.3.0 or 0.3.1 cluster, which both speak protocol 60
and state format 76. The apply stream's `Error` event carries the HTTP status
of the failure it reports, so `relish apply` on a cluster names an image
nobody built as `404` instead of `500`
([#2157](https://github.com/reliaburger/reliaburger/issues/2157)); the full
list is in `src/compatibility.rs`. So the protocol moved from 60 to 61; the
state format stays at 76. A 0.3.1 leader refuses `relish upgrade start v0.3.2`
before it records a run.

The move is a fresh cluster, as [from 0.2.0](#upgrading-from-020), with the
same steps and the same losses.

### Upgrading from 0.3.2

0.3.3 keeps 0.3.2's formats, protocol 61 and state format 76: `CURRENT` in
`src/compatibility.rs` doesn't change on the 0.3.3 train. So a 0.3.2
cluster's nodes accept 0.3.3's binary, and `relish upgrade start v0.3.3`
rolls it in place, workers first and the leader last. Until every node runs
0.3.3, `relish apply --wait` through a 0.3.2 leader counts only instances
running the applied image, and says so on stderr
([#2302](https://github.com/reliaburger/reliaburger/issues/2302)).

If a walk fails, a fresh cluster, as [from 0.2.0](#upgrading-from-020),
still works.

### Upgrading from 0.3.3

0.3.4 can't roll onto a 0.3.2 or 0.3.3 cluster, which both speak protocol 61
and state format 76. The council's snapshot chunks travel as base64 instead
of a JSON array of numbers
([#2367](https://github.com/reliaburger/reliaburger/issues/2367)), so nodes
on either side of the change can't hand each other a snapshot; the full list
is in `src/compatibility.rs`. The release makes one bump for all its audit
fixes, at its first wire or state change: the protocol moved from 61 to 62
and the state format from 76 to 77. Nodes refuse 61/76 peers and data
directories, and a 0.3.3 leader refuses `relish upgrade start v0.3.4` before
it records a run.

The move is a fresh cluster, as [from 0.2.0](#upgrading-from-020), with the
same steps and the same losses.

Seven things to check before you start the fresh cluster:

- **Appliance clusters.** Each OS image carries its own bun, so an image
  built with 0.3.4's bun crosses the same format change. Don't move a
  0.3.3 appliance cluster to it with `relish os upgrade`: the first node
  updated would refuse its own state and its peers. Reinstall the machines
  with `relish netboot` and `relish machines claim` instead. 0.3.4's relish
  and bun don't check this; from 0.3.5 both refuse such a rollout, and
  any OS release that doesn't list its bun's formats
  ([#2566](https://github.com/reliaburger/reliaburger/issues/2566)).

- **Node names.** `[node] name` must be one DNS label: 1 to 63 lowercase
  letters, digits and `-`. Bun refuses to start otherwise, and
  `relish join-token create` and `relish join` refuse such a name
  ([#2394](https://github.com/reliaburger/reliaburger/issues/2394)). Rename
  any node that breaks the rule.
- **Joining.** `relish join` needs `--ca-fingerprint` (or
  `--insecure-trust-first-ca`, which prints the offered fingerprint), and
  writes `council.json` beside the node's identity. Keep the identity
  directory whole when you move it: a node with no council seat takes Raft
  replication only from the council that file names
  ([#2397](https://github.com/reliaburger/reliaburger/issues/2397),
  [#2410](https://github.com/reliaburger/reliaburger/issues/2410)).
- **Self-upgrade.** `bun --compatibility` now prints the binary's version
  too, which a 0.3.3 Bun can't read, so a 0.3.3 node can't stage a 0.3.4
  binary with `relish upgrade` even apart from the format bump
  ([#2403](https://github.com/reliaburger/reliaburger/issues/2403)).
- **Process limits.** An image app's container and each sidecar now get a
  limit of 4,096 processes and threads unless they set `pids` (up to
  32,768). Set `pids` on any app or sidecar that runs more before you apply
  it to the new cluster
  ([#2386](https://github.com/reliaburger/reliaburger/issues/2386)).
- **Set-uid binaries.** Rootful runc containers run with no-new-privileges
  under Docker's default seccomp filter, so an image that starts as a
  non-root user and relies on `sudo` or another set-uid binary must start as
  root instead
  ([#2402](https://github.com/reliaburger/reliaburger/issues/2402)).
- **Council backups.** A backup's ciphertext is now stored as base64, and
  `relish council recover --from` skips a backup written before 0.3.4.
  Don't plan to carry state over through an old backup; take new ones once
  the 0.3.4 cluster runs
  ([#2452](https://github.com/reliaburger/reliaburger/issues/2452)).

### Upgrading from 0.3.4

0.3.5 can't roll onto a 0.3.4 cluster, which speaks protocol 62 and state
format 77. Council state and the Raft request that records why an app can't
be placed carry a new reason, `host_port_taken`
([#2611](https://github.com/reliaburger/reliaburger/issues/2611)), which a
0.3.4 node can't read; the full list is in `src/compatibility.rs`. The
release makes one bump for all its changes, at its first wire or state
change: the protocol moved from 62 to 63 and the state format from 77 to 78.
Nodes refuse 62/77 peers and data directories, and a 0.3.4 leader refuses
`relish upgrade start v0.3.5` before it records a run.

The move is a fresh cluster, as [from 0.2.0](#upgrading-from-020), with the
same steps and the same losses.

Three things to check before you start the fresh cluster:

- **One-node clusters.** They're reinstalled too. From 0.3.5 a one-node
  cluster can upgrade itself
  ([#2607](https://github.com/reliaburger/reliaburger/issues/2607)), but
  only onto a later release with the same formats; a 0.3.4 one couldn't
  have anyway, because 0.3.4's upgrade marker doesn't note that the node is
  the only member.
- **Appliance clusters.** Reinstall the machines on the 0.3.5 OS image with
  `relish netboot` and `relish machines claim`. Don't run `relish os
  upgrade` from a 0.3.4 image: 0.3.5's `relish` refuses the rollout because
  the image's Bun speaks other formats, but 0.3.4's `relish` and Bun don't
  check
  ([#2566](https://github.com/reliaburger/reliaburger/issues/2566)).
- **Host apps on a fixed port.** Placement now puts at most one instance of
  a host app (`exec` or `script`) with a `port` on each node, and never two
  host apps on one port there
  ([#2611](https://github.com/reliaburger/reliaburger/issues/2611)). A host
  app that asked for more replicas than it has nodes places one per node;
  the rest wait with `host_port_taken`. Lower `replicas`, or give each app
  its own port, before you apply it to the new cluster.

### Upgrading from 0.3.5

0.3.6 can't roll onto a 0.3.5 cluster, which keeps state format 78. The
release makes one bump for all its changes: the state format moves from 78
to 79, and the protocol stays at 63. Among other things, a deployment record
now carries the order deployments began in
([#2637](https://github.com/reliaburger/reliaburger/issues/2637)), the
egress ownership checkpoint records each sidecar's cgroups
([#2693](https://github.com/reliaburger/reliaburger/issues/2693)), and the
council stores a `set_env` proposal kind and a placement `strategy`; the full
list is in `src/compatibility.rs`. Nodes refuse 63/78 peers and data
directories, and a 0.3.5 leader refuses `relish upgrade start v0.3.6`
before it records a run.

The move is a fresh cluster, as [from 0.2.0](#upgrading-from-020), with the
same steps and the same losses. `relish cluster export` is new in 0.3.6, so
a 0.3.5 cluster can't export itself: keep your manifests, as before. From
0.3.6 on, export before the next format bump and import into the new
cluster ([compatibility before 1.0.0](#compatibility-before-100)).

Three things to check before you start the fresh cluster:

- **Appliance clusters.** Reinstall the machines on the 0.3.6 OS image with
  `relish netboot` and `relish machines claim`. 0.3.5's `relish os upgrade`
  refuses an image whose Bun speaks other formats than the cluster
  ([#2566](https://github.com/reliaburger/reliaburger/issues/2566)), so
  it refuses 0.3.6's.
- **Placement spreads by default.** An app with no `[placement] strategy`
  now goes to the emptiest node that fits, where 0.3.5 packed it onto the
  fullest, and an app with no CPU or memory request counts as 100m and
  200 MiB when nodes are ranked
  ([#2859](https://github.com/reliaburger/reliaburger/issues/2859)). Set
  `strategy = "pack"` on an app that relied on packing.
- **Memory alerts and small nodes.** `memory_high` now fires above 85% and
  `oom_risk` above 95% (were 70% and 85%), and Bun locks its code pages,
  about 100 MB, by default. On a 2 GB node, `[node] lock_code_in_memory =
  false` gives that back at the cost of slower turns under memory pressure,
  and `[alerts.thresholds]` sets the four built-in rules per node
  ([#2757](https://github.com/reliaburger/reliaburger/issues/2757)).

### Upgrading from 0.3.6

0.4.0 can't roll onto a 0.3.6 cluster, which speaks protocol 63 and state
format 79. The release makes one bump for all its changes: the protocol
moves from 63 to 64 and the state format from 79 to 80. Among other things,
council state now holds the cluster's ACME account and certificates
([#1667](https://github.com/reliaburger/reliaburger/issues/1667)) and its
failover addresses
([#2109](https://github.com/reliaburger/reliaburger/issues/2109)), a health
check can have no `path` and a `tcp` or `exec` protocol
([#634](https://github.com/reliaburger/reliaburger/issues/634)), and each
worker keeps one reporting connection open to the leader
([#2605](https://github.com/reliaburger/reliaburger/issues/2605)); the full
list is in `src/compatibility.rs`. Nodes refuse 63/79 peers and data
directories, and a 0.3.6 leader refuses `relish upgrade start v0.4.0`
before it records a run.

The move is a fresh cluster, as [from 0.2.0](#upgrading-from-020), with the
same losses, but it's the first that doesn't need your manifests: 0.3.6 has
`relish cluster export`
([#2108](https://github.com/reliaburger/reliaburger/issues/2108)). Export
from the 0.3.6 cluster, start the 0.4.0 one, and import, as the manual's
[Upgrades chapter](manual/12_operations.md#carrying-your-configuration-to-a-fresh-cluster)
shows; the export's `manifest.toml` lists what it left out (tokens, history,
volume data and the rest). We ran this crossing for 0.4.0 on a laptop
cluster: four apps, a cron job, namespaces, a quota, policies and two
secrets came across, and every app was ready 48 s after the import
([record](qualification/2026-12-18-v0.4.0-export-import-crossing.md)).
Tokens and the one-shot job don't cross, and an SSH-built or appliance
cluster wasn't tried, so still check every app comes up healthy before you
throw the old cluster's data directories away.

Four things to check before you start the fresh cluster:

- **Appliance clusters.** Reinstall the machines on the 0.4.0 OS image with
  `relish netboot` and `relish machines claim`. 0.3.6's `relish os upgrade`
  refuses an image whose Bun speaks other formats than the cluster
  ([#2566](https://github.com/reliaburger/reliaburger/issues/2566)), so
  it refuses 0.4.0's.
- **Apps with a `port` and no `[health]`.** They now get a TCP check on
  that port, and take traffic only once it accepts. An app that declares a
  `port` it never listens on never becomes ready, and is given up after
  five minutes as `never-ready`: fix the `port`, or remove it
  ([#634](https://github.com/reliaburger/reliaburger/issues/634)).
- **Health restarts.** A failing check withdraws an instance from traffic
  at once and restarts it only after `restart_after` seconds (60 by
  default) still failing; 0.3.6 restarted it after `threshold_unhealthy`
  failures. Set `restart_after` lower for an app that should restart
  sooner, or `restart = false` for one that never should. Scripts that read
  instance states see `starting`, `ready` and `not-ready` where they saw
  `health-wait`, `running` and `unhealthy`.
- **Agents.** The envelope is `relish.agent/v2`
  ([#2829](https://github.com/reliaburger/reliaburger/issues/2829)): an
  agent that parses the old one's `untrusted` objects, or expects `null`
  fields, needs updating. `relish agent guide` prints a core with an index,
  and `--section NAME` fetches the rest
  ([#2819](https://github.com/reliaburger/reliaburger/issues/2819)).

### Upgrading from 0.4.0

0.4.1 can't roll onto a 0.4.0 cluster, which speaks protocol 64 and state
format 80. The release makes one bump for all its changes: the protocol
moves from 64 to 65 and the state format from 80 to 81. Among other things,
council state now holds one cordon record per node
([#2106](https://github.com/reliaburger/reliaburger/issues/2106)), each
drain ([#656](https://github.com/reliaburger/reliaburger/issues/656)), each
move ([#657](https://github.com/reliaburger/reliaburger/issues/657)) and
each app's rollouts under one cluster-wide budget
([#1776](https://github.com/reliaburger/reliaburger/issues/1776)), an agent
token can carry a fault grant
([#2845](https://github.com/reliaburger/reliaburger/issues/2845)), and every
fault summary nodes exchange names its type
([#2353](https://github.com/reliaburger/reliaburger/issues/2353)); the full
list is in `src/compatibility.rs`. Nodes refuse 64/80 peers and data
directories, and a 0.4.0 leader refuses `relish upgrade start v0.4.1`
before it records a run. Don't try it node by node either: a 0.4.1 leader
can't read a task sync answer from a node without 0.4.1's running-chunk
counts, so every node has to change at once.

The move is a fresh cluster, as [from 0.3.6](#upgrading-from-036): export
from the 0.4.0 cluster with `relish cluster export DIR --seal-to KEY`, start
the 0.4.1 one, and `relish cluster import DIR --key FILE`. The export format
hasn't changed (`format = 1`), and 0.4.1's import reads what 0.4.0's
`relish` writes. What the export leaves out is the same list as before:
tokens (so an agent token's fault grant too), deploy history, volume data,
job runs and the rest, which `manifest.toml` names. Cordons, drains and
moves don't cross either. They belong to the old cluster's nodes, and the
new cluster's nodes start uncordoned. A cluster on a `release-0-4-1` nightly
(a soak, the lab, staging) needs a fresh cluster too: records from earlier
nightlies don't decode.

Things to check before you start the fresh cluster:

- **Appliance clusters.** Reinstall the machines on the 0.4.1 OS image with
  `relish netboot` and `relish machines claim`. 0.4.0's `relish os upgrade`
  refuses an image whose Bun speaks other formats than the cluster
  ([#2566](https://github.com/reliaburger/reliaburger/issues/2566)), so
  it refuses 0.4.1's. `relish netboot --wipe` no longer wipes a disk that
  holds a node's data (labelled `reliaburger-node`) without asking at the
  terminal, and refuses to with no terminal, so a reinstall over old nodes
  needs someone to say yes
  ([#3023](https://github.com/reliaburger/reliaburger/issues/3023)).
- **OS rollouts drain each node first, and can pause.** 0.4.0 cleared a
  node's readiness and rebooted it five minutes later. 0.4.1 drains it
  first, so every movable replica's replacement serves before the old one
  stops, and reboots once nothing that moves is left; volume and host-path
  apps ride the reboot as before. A drain unfinished after 30 minutes
  pauses the rollout with the node still cordoned. `relish os resume` gives
  it another 30 minutes, and `relish os resume --skip-drain NODE` reboots
  that node without waiting. The rollout's drain is the rollout's: `relish
  uncordon` ends your own drain on that node and leaves the rollout's in
  place, `relish os abort` ends it, and `relish drain status` and `relish
  wtf` say which of the two you're looking at
  ([#661](https://github.com/reliaburger/reliaburger/issues/661)).
- **A Bun upgrade no longer drains.** Its cordon keeps new work off the
  node and leaves running work alone, where 0.4.0 moved replicas away
  first. If you want the node empty before an upgrade, run `relish drain`
  first, and `relish uncordon` after
  ([#2106](https://github.com/reliaburger/reliaburger/issues/2106),
  [#656](https://github.com/reliaburger/reliaburger/issues/656)).
- **`max_surge` and `max_unavailable` count across the whole app.** In
  0.4.0 each node spent its own `[deploy]` budget, so a three-node app with
  `max_unavailable = 1` could lose a replica on every node at once. Now the
  leader holds one budget per app for the whole cluster, and a drain of
  the app spends the same one. With the defaults (1 and 0) a
  one-replica-per-node app still rolls one node at a time; a larger number
  now rolls that many nodes at once, so check any app that sets one
  ([#1776](https://github.com/reliaburger/reliaburger/issues/1776)).
- **A drain moves volumes only when asked.** `relish drain` leaves an app
  with a managed volume where it is and lists it as blocked. `relish drain
  --move-volumes` moves it cold: the replica is stopped for the length of
  its copy. OS rollouts never move volumes
  ([#657](https://github.com/reliaburger/reliaburger/issues/657)).
- **Moving a volume needs node certificates.** `relish move` carries a
  volume (a plain directory, loop-ext4 or Btrfs) with its replica only over
  node certificates: on a
  cluster without them the council refuses the move, and a source answers
  403 to a target with no peer certificate. On a development cluster,
  `[security] allow_insecure_volume_transfer = true` on every node lets
  volumes travel without TLS. It's off by default; never set it on a
  network you don't trust. A move carries file contents, checked by
  SHA-256, and modes without their setuid and setgid bits; it doesn't carry
  extended attributes, ACLs or modification times. A copy slower than
  64 KiB a second is cancelled before the target takes over, and the source
  runs the replica again
  ([#657](https://github.com/reliaburger/reliaburger/issues/657),
  [#3138](https://github.com/reliaburger/reliaburger/issues/3138)).
- **The perimeter fails closed.** If a node's firewall perimeter never
  loads, a launch that publishes a host port inside `port_range` waits
  30 seconds for it and then fails, where 0.4.0 ran it with a warning. The
  perimeter now drops only the ports Reliaburger published inside the
  range, so another service listening inside it answers outsiders again
  ([#2537](https://github.com/reliaburger/reliaburger/issues/2537)).
- **Servers you set up yourself.** Set `vm.compact_unevictable_allowed =
  0` in `/etc/sysctl.d/`, as the appliance and the quickstart guest now do;
  Bun warns at start on a host that leaves it at 1, where memory compaction
  can unmap Bun's locked code and stall an agent-loop turn
  ([#3012](https://github.com/reliaburger/reliaburger/issues/3012)).

Scripts that read `relish history -o json` get an object where 0.4.0
printed a list: `history` (every node's deploys, as before), `rollouts`
(each app's last ten ended rollouts, one summary each: id, version, kind,
budget, start, end, outcome, and how many steps on how many nodes),
`in_flight` (the rollout in flight, with every step) and `waiting_on` (the
nodes it waits on: one out of the cluster holding a step, or one a drain is
emptying of the app). The last two are left out when empty.
`GET /v1/deploys/history` carries the same as `rollouts`,
`rollout_in_flight` and `rollout_waiting_on`, each left out when empty
([#1776](https://github.com/reliaburger/reliaburger/issues/1776),
[#3077](https://github.com/reliaburger/reliaburger/issues/3077),
[#3082](https://github.com/reliaburger/reliaburger/issues/3082)).

`relish drain status -o json` (and `GET /v1/nodes/{node}/drain`) is new.
`owner` says whose drain it is (`{"kind": "operator"}` or `{"kind":
"os_rollout", "rollout_id": "..."}`), and a rollout's drain carries
`rollout_hold` while the rollout holds the node. `moving_cold` lists the
replicas a move carries off the node, and a replica stays there until its
move completes; `released` lists moves released after they activated,
which don't hold the drain.
Wait for its `phase` to read `drained`, not for its lists to empty:
`job_chunks_running` lists each run whose chunks the node still runs
(`batch_id`, `job`, `chunks`), and while the leader can't vouch for the
node's report or its count, `awaiting_report` is `true` and that list is
empty. Unknown is never zero
([#3098](https://github.com/reliaburger/reliaburger/issues/3098)).

Controllers that read `GET /v1/events` see four new kinds: `cordon`,
`drain`, `move` and `orphaned-workload`. An event may carry a `recorder`,
the node that recorded it, left out when empty
([#659](https://github.com/reliaburger/reliaburger/issues/659),
[#3102](https://github.com/reliaburger/reliaburger/issues/3102)).

#### The crossing in the gate

Since 0.4.0, a release that bumps a format runs this crossing in its gate:
a three-node laptop cluster on the published previous release, carrying a
workload that touches every kind the export writes, is exported with
`--seal-to`, destroyed, and imported into a fresh three-node cluster on the
candidate, and every app has to come up running and ready
([compatibility before 1.0.0](#compatibility-before-100)). 0.4.0's run,
from published 0.3.6, is the template: its
[record](https://github.com/reliaburger/reliaburger/blob/main/docs/qualification/2026-12-18-v0.4.0-export-import-crossing.md)
lists every command, and its `workloads/` directory holds the cluster file
and the apps template. 0.4.2's run, from published 0.4.1, has its own
[record](https://github.com/reliaburger/reliaburger/blob/main/docs/qualification/2026-12-31-v0.4.2-export-import-crossing.md).
There's no script for it yet; it takes about
40 minutes by hand, most of it the two quickstarts.

For 0.4.0 to 0.4.1, run the same steps with `RELIABURGER_VERSION=v0.4.0`
for the old cluster and the candidate's staging URL for the new one, each
in an isolated `RELIABURGER_HOME` under `/tmp`, as
[`qualify-staged-install.sh`](../scripts/release/qualify-staged-install.sh)
does. The same workload applies unchanged to 0.4.0. 0.4.0 has no
operator cordon or drain, so nothing new goes into the export; what's new
is on the candidate's side, and the record should show it:

- `relish nodes` lists no cordoned node after the import.
- The import's deploys run under the leader's rollout budget:
  `relish history` shows each imported app's rollout completed, and the
  second import, which rolls the two apps with secrets again, completes
  too.
- `relish cordon`, `relish drain` and `relish uncordon` on one node of the
  imported cluster move its restartable replicas to the other two and put
  the node back, with every app still ready afterwards.

Name the record `docs/qualification/DATE-vX.Y.Z-export-import-crossing.md`,
with its workload files beside it, and link it from this section.

### Upgrading from 0.4.1

0.4.2 can't roll onto a 0.4.1 cluster. Its first wire change moves the
protocol from 65 to 66 and its first state change moves the state format
from 81 to 82, so a 0.4.2 node refuses a 0.4.1 peer and a 0.4.1 data
directory: start a fresh cluster, and carry your configuration over as
[above](#carrying-your-configuration-to-a-fresh-cluster). Each later 0.4.2
change that needs the bump is listed under the 0.4.2 note in
`src/compatibility.rs`.

`relish drain status -o json` (and `GET /v1/nodes/{node}/drain`) gains
`waiting`: the replicas the drain would move that no other node can take,
each with its `app`, `ordinal`, the scheduler's `reason` (`no_label_match`,
`no_room`, `every_node_cordoned` and the rest) and, when the labels are the
reason, the app's `required` labels. Such a replica used to be listed in
`moving`. It keeps running, and the drain's `phase` stays `draining` while
the list has anything in it
([#3218](https://github.com/reliaburger/reliaburger/issues/3218)).

### Upgrading to the release after 0.4.3

<!-- Renumber when the release is named: this heading, "the release after
0.4.3" below, and the protocol and state numbers (#3409). -->

The release after 0.4.3 can't roll onto an older cluster. Every namespace now
has its own secret key ([#3409](https://github.com/reliaburger/reliaburger/issues/3409)),
which changes the wire protocol and the state format (the numbers are in
`CURRENT` in `src/compatibility.rs`, and are set when the release is
numbered): start a fresh cluster, and carry your configuration over as
[above](#carrying-your-configuration-to-a-fresh-cluster).

If you keep your config in a GitOps repository, every value in it that was
sealed with the cluster's key must be sealed again, for the key of the
namespace its app or job runs in. Nothing decrypts with the cluster's key any
more, so an old value still syncs, and then its app refuses to start and says
why. For each value, on the new cluster:

```sh
relish secret encrypt --pubkey "$(relish secret pubkey --namespace team-a)" --value-file db-password.txt
```

Commit the new `ENC[AGE:...]` values before you point the new cluster at the
repository. A namespace has its key once something has named it, so apply its
`[namespace.team-a]` section first (an empty one will do) if it isn't there
yet.

- **`relish cluster import --key` does this for what it carries.** It seals
  each value to its namespace's key. Anything you apply yourself has to be
  encrypted again the same way ([security](manual/10_security.md#secrets)).
- **`secret_key` is gone.** A config with `secret_key = true` (or `false`) in
  a `[namespace.X]` section no longer parses: delete the line. An export
  that 0.4.3 or earlier wrote has it in every namespace, and the import
  leaves it out.
- **`relish secret pubkey` and `relish secret rotate` mean the `default`
  namespace** when you don't pass `--namespace`. They used to mean the
  cluster's key, which no workload's values use any more.
- **The import may declare a namespace.** If the export has secrets in a
  namespace that no `[namespace.X]` section declared, the import adds an
  empty one, with no quota, so that the namespace has a key to seal to.

## Signing identity

Configure `RELIABURGER_RELEASE_KEY` as a secret of the `release` GitHub
Environment, whose deployment branch rule allows only `main`. It holds the
base64 encoding of the existing Ed25519 PKCS#8 DER private key whose public key
is listed in `src/upgrade/keys.rs`, for example
`base64 < release-key.der | gh secret set RELIABURGER_RELEASE_KEY --env release`.
Never make it a repository secret: every branch can read those, because the
`if:` lines that guard the signing steps live in the dispatched branch's own
copy of `build.yml`. The packaging
script also accepts the base64 of a PEM private key or of the bare 32-byte seed,
and converts either to DER; anything else fails with a message saying what it
found, never the key itself. It then checks the derived public key against
`src/upgrade/keys.rs`, so a wrong key fails before anything is signed. Never commit that private key. This workflow does not
rotate the project's identity or generate a replacement when the secret is
missing.

The 0.1.0 signing identity was established on 17 September 2026 because the
pre-release development private key was unavailable. Fresh 0.1.0 installations
trust the new public key in `src/upgrade/keys.rs`; old development binaries are
not an upgrade source. Keep an encrypted offline backup of the private key.
Replacing a key after a supported release requires an overlap release trusting
both identities, not an unannounced replacement.

The packaging script derives the public key and checks it against the compiled
trust list before signing. A missing key, wrong key, incomplete matrix or failed
signing operation stops publication. Unit tests use fresh temporary keys and
verify that a modified binary no longer passes signature verification.

Each binary, and each `relish-<platform>.mcpb` bundle, gets a schema-1 `.sig`
envelope compatible with the existing upgrade verifier. `SHA256SUMS` supports download checks; it doesn't replace
signature verification. Public release signatures establish project provenance.
Operators using the dual-signature upgrade policy still need to approve binaries
with their configured external key.

### Nightly signing key

A release train's nightly build ([below](#nightly-qualification-on-the-train-tip))
is unreleased code, so the release key never signs it. It has a key of its
own (maintainer decision, 27 October 2026,
[#1363](https://github.com/reliaburger/reliaburger/issues/1363)):

- The private key is `RELIABURGER_NIGHTLY_KEY`, a secret of the `nightly`
  GitHub Environment, whose branch rule allows only `release-*`, in the same
  format as the release key's secret. `build.yml` uses it in one step, which
  runs only on a `release-*` branch; the release key's step runs only on
  `main`, and the candidate job picks its environment the same way. A test in
  `test_build_workflow.py` holds all three. Anyone who can push a `release-*`
  branch can reach this key, which is why only nightly builds trust it.
- The public key is `NIGHTLY_SIGNING_KEYS` in `src/upgrade/keys.rs`, next to
  the release keys. Only a binary built with the `nightly-signing` Cargo
  feature trusts it, and that binary trusts no release key. `build.yml`
  turns the feature on for a train's build and never for `main`'s. So a
  released relish refuses a nightly bun or guest image, a released bun never
  upgrades to a nightly, and a nightly cluster never takes a release-signed
  binary for its own.
- `package.py --channel nightly` signs with it. It refuses a key that's in
  the release list, refuses to run at all while `RELIABURGER_RELEASE_KEY` is
  in its environment, and checks the key against the nightly list before
  signing anything, exactly as the release channel does.

The maintainer sets it up once, on a machine with `gh` signed in and a
`relish` binary (any build), keeping the private key off the repository:

```sh
relish dev keygen --out ~/reliaburger-nightly-key
base64 < ~/reliaburger-nightly-key/release.key | gh secret set RELIABURGER_NIGHTLY_KEY --env nightly
cat ~/reliaburger-nightly-key/release.pub
```

`relish dev keygen` names its files `release.key` and `release.pub` whatever
they're for. Its key is a PKCS#8 v2 document, with the public key after the
seed, which the runners' OpenSSL 3.0 can't read, so every train build failed
at signing until `package.py` learnt to turn it into the v1 document of the
same key, after checking the public key it carries matches the seed
([#1950](https://github.com/reliaburger/reliaburger/issues/1950)). The `ed25519:…` line it printed goes into
`NIGHTLY_SIGNING_KEYS`. With an empty list, a train's build fails at signing
with "signing key is not trusted by the binaries it signs". The maintainers
created the key on 27 October 2026, and the 0.2.4 train carries its public
half. Keep an offline backup of the private key
with the release key's. Losing it costs nothing that matters: generate a
new pair, replace the secret and the line, and the next night uses it.

### Lab OS signing key

The appliance workflow's lab builds (every `appliance.yml` run that doesn't
publish) sign their OS images with a lab key of their own, so a Wyse lab
installed from one run takes the next run's OS update
([#2967](https://github.com/reliaburger/reliaburger/issues/2967)). Before it,
each run made a throwaway key, and a unit refused every other run's update.

- The private key is `RELIABURGER_LAB_OS_KEY`, a **repository** secret (not an
  environment's: pull request and train push runs read it, and the image job has no
  environment), in the same format as the release key's secret. One step of
  `appliance.yml`, "Lab signing key", reads it, and only when the run doesn't
  publish. Anyone who can push a branch can reach it, which is why only lab
  images trust it.
- Its public half isn't committed anywhere. `os_release.py lab-key` derives it
  from the secret in each run and writes it into the lab image and installer
  as `os-signing-key.pub.pem`; every run's artefacts carry it as
  `spike-signing-key.pub.pem` and `next/lab-signing-key.pub.pem`. A published
  image keeps the committed release public key, and bun's compiled key lists
  never hold the lab key, so released images and binaries refuse a lab build.
- `os_release.py lab-key` refuses a secret whose key `src/upgrade/keys.rs`
  lists as a release or nightly key, and refuses to run where
  `RELIABURGER_RELEASE_KEY` or `RELIABURGER_NIGHTLY_KEY` is set.
- Where the secret doesn't reach (a fork's pull request, Dependabot), the run
  falls back to a throwaway key and its job summary says "Signed with the
  throwaway key". That run's own CI update test still passes; only the lab's
  cross-run update needs the lab key.

The maintainer sets it up once, on a machine with `gh` signed in and a
`relish` binary (any build), keeping the private key off the repository:

```sh
relish dev keygen --out ~/reliaburger-lab-os-key
base64 < ~/reliaburger-lab-os-key/release.key | gh secret set RELIABURGER_LAB_OS_KEY --repo reliaburger/reliaburger
```

Then start a lab run (Actions → Appliance image → Run workflow, `publish`
off) and check its summary says "Signed with the stable lab key". Units
installed from earlier runs still trust their own run's throwaway key, so
the lab reinstalls once, over the network, from a run signed with the lab
key; after that, OS updates work across runs. Losing the key costs the same:
generate a new pair, replace the secret, and reinstall the lab once.

## Checks a stranger can run

The release key proves a binary to `relish` and `bun`, which carry its public
half. Someone deciding whether to install Reliaburger at all, an agent among
them, has neither, so from 0.2.7 a release carries two checks that need
nothing from us, and a third way in
([#1583](https://github.com/reliaburger/reliaburger/issues/1583)).

### Build provenance attestations

The candidate job of a manual build of `main` runs
[`actions/attest-build-provenance`](https://github.com/actions/attest-build-provenance)
over every file in `dist/` once `candidate.json` is recorded: each binary,
`.sig`, PDF, guest image, `.mcpb` bundle, `SHA256SUMS`, `install.sh`, both
metadata files and `candidate.json` itself. Each gets a Sigstore-signed
[SLSA provenance](https://slsa.dev/spec/v1.0/provenance) statement naming
the file's SHA-256, the repository, `build.yml`, the commit and the run. Anyone
can check one with the GitHub CLI, no account needed beyond `gh`'s own
sign-in:

```sh
gh attestation verify relish-macos-aarch64 --repo reliaburger/reliaburger \
  --signer-workflow reliaburger/reliaburger/.github/workflows/build.yml \
  --source-ref refs/heads/main
```

`--signer-workflow` and `--source-ref` matter: without them, any workflow in
the repository, on any branch, could have made the attestation. The
installer's `--help` prints the same command for an installed
`~/.reliaburger/bin/relish`.

The attestation doesn't change what promotion publishes. It's stored in
GitHub's attestation store (and, the repository being public, in Sigstore's
public transparency log), keyed by each file's digest, never written into
`dist/`. So `candidate.json` and the digest the gate records are what they'd
have been without it, and the step after it, `candidate.py verify`, proves it
on every build: an extra file or a changed byte fails the candidate there,
before anything is uploaded. Promotion publishes the same bytes, so the
attestations made at build time describe the published files exactly.

A train's nightly build isn't attested: it's never a release, and
`--source-ref refs/heads/main` would refuse it anyway.

`promote.yml` runs the stranger's check itself before it creates the draft:
every file of the downloaded candidate must verify with those flags. A
candidate built before 0.2.7, or by anything but `main`'s `build.yml`, stops
there, with no draft to clean up. The job reads attestations
(`attestations: read`) and publishes nothing new.

### macOS notarisation

The `notarise-macos` job takes `relish-macos-aarch64` from the build, signs it
with a Developer ID Application certificate (hardened runtime, secure
timestamp, identifier `com.reliaburger.relish`), submits it to Apple's notary
service, waits for `Accepted`, checks it still runs, and replaces the
`binaries-macos-aarch64` artefact with the signed file. The candidate job
waits for it, so everything that hashes or signs the binary sees the notarised
bytes. [`notarise_macos.sh`](../scripts/release/notarise_macos.sh) does the
work, in a throwaway keychain it deletes afterwards. A bare Mach-O file can't
carry a stapled ticket, so Gatekeeper checks the notarisation online the first
time it runs.

It needs five secrets of the `release` environment, the same one that guards
the release key:

| Secret | What it holds |
| --- | --- |
| `APPLE_DEVELOPER_ID_P12` | base64 of a `.p12` holding the Developer ID Application certificate and its private key |
| `APPLE_DEVELOPER_ID_P12_PASSWORD` | the password that `.p12` was exported with |
| `APPLE_NOTARY_KEY` | base64 of an App Store Connect API key (`AuthKey_….p8`) with the Developer role |
| `APPLE_NOTARY_KEY_ID` | that key's ID |
| `APPLE_NOTARY_ISSUER_ID` | the issuer ID shown above the team's API keys |

The maintainer sets them up once, from an Apple Developer Program membership:

```sh
base64 < developer-id.p12 | gh secret set APPLE_DEVELOPER_ID_P12 --env release
gh secret set APPLE_DEVELOPER_ID_P12_PASSWORD --env release
base64 < AuthKey_KEYID.p8 | gh secret set APPLE_NOTARY_KEY --env release
gh secret set APPLE_NOTARY_KEY_ID --env release
gh secret set APPLE_NOTARY_ISSUER_ID --env release
```

With none of them, the job logs a notice ("relish-macos-aarch64 is NOT
notarised"), says so in the run summary and succeeds, leaving the binary as
built; that's also every train's nightly build, since the `nightly`
environment has no Apple secrets. With only some, it fails and names the
missing ones. A rejected submission fails the build and prints Apple's log.

### The Homebrew tap

`brew install reliaburger/tap/relish` needs a repository named
`reliaburger/homebrew-tap` holding `Formula/relish.rb`. This repository holds
the formula's template, [`relish.rb.in`](../scripts/release/relish.rb.in),
and its generator, [`homebrew.py`](../scripts/release/homebrew.py). The
formula installs only the CLI, from the release's own `relish-*` assets at
the digests `candidate.json` records, and says that `relish upgrade` still
upgrades the cluster.

`promote.yml`'s `homebrew-tap` job runs after publication, in a job of its own
so a tap that fails to update never touches the release. It downloads the
published `candidate.json`, refuses it unless its SHA-256 is the qualified
digest, and downloads the `relish-*` binaries. `homebrew.py bottles` checks
each binary against the record and packs it, unchanged, as a Homebrew bottle:
a tarball in the keg layout (`relish/0.2.7/bin/relish` and an install receipt),
one per bottle tag (`arm64_golden_gate`, `arm64_tahoe`, `arm64_sequoia` and
`arm64_sonoma` share the one macOS binary; `arm64_linux`; `x86_64_linux`). The
formula's `bottle do` block names each one's SHA-256. `publish --bottles`
attaches the bottles to a release of the tap's own, named for the tag, then
pushes the formula as one commit, `relish 0.2.7`. The reliaburger release
never changes after promotion.

Without a bottle, Homebrew treats `bin.install` as a build from source and
refuses to start until the Command Line Tools are current, though nothing
compiles. 0.2.7's formula had none, and `brew install` failed on a Mac with
older tools ([#1712](https://github.com/reliaburger/reliaburger/issues/1712)).

A dry run needs no secrets. It builds the bottles from the published assets
and points `root_url` at them; Homebrew 7 installs only from a tap, so it uses
a throwaway local one:

```sh
gh release download v0.2.7 --repo reliaburger/reliaburger \
  --pattern candidate.json --pattern 'relish-*' --dir published
python3 scripts/release/homebrew.py bottles --record published/candidate.json \
  --binaries published --output bottles
brew tap-new --no-git dryrun/bottle
python3 scripts/release/homebrew.py formula --record published/candidate.json \
  --bottles bottles/bottles.json --root-url "file://$PWD/bottles" \
  --output "$(brew --repository dryrun/bottle)/Formula/relish.rb"
brew install dryrun/bottle/relish   # "Pouring relish-0.2.7.arm64_tahoe.bottle.tar.gz"
brew uninstall relish && brew untap dryrun/bottle
```

The maintainer does this once before the first release that should reach
Homebrew:

1. Create the public repository `reliaburger/homebrew-tap`, with a README so
   it has a `main` branch.
2. Create a fine-grained personal access token whose only repository is
   `reliaburger/homebrew-tap`, with Contents read and write, and store it as
   `HOMEBREW_TAP_TOKEN` in the `release` environment:
   `gh secret set HOMEBREW_TAP_TOKEN --env release`.
3. After the next promotion, check the commit in the tap, then
   `brew install reliaburger/tap/relish` on a Mac and `relish --version`.

Without the token, the job logs that the tap wasn't updated and succeeds.

### The MCP Registry entry

`package.py` also writes one [MCP Bundle](https://github.com/modelcontextprotocol/mcpb)
per relish platform, `relish-<platform>.mcpb`
([#1695](https://github.com/reliaburger/reliaburger/issues/1695)): a zip of
[`mcpb-manifest.json`](../scripts/release/mcpb-manifest.json) (written by
`make agent-docs`, with the release's version and that platform's operating
system filled in) and that platform's signed `relish` at `server/relish`. The
zip entries have a fixed timestamp, so the same binary always makes the same
bundle. The bundles are candidate assets like any other: each gets a
`relish-<platform>.mcpb.sig` from the release key, the same envelope as a
binary's, and `SHA256SUMS`, `candidate.json` and the build attestation cover
it.

MCP clients still show the bundles as unsigned. `mcpb verify` and clients such
as Claude Desktop only recognise a PKCS#7 signature made with an X.509
code-signing certificate the operating system trusts, appended inside the
`.mcpb` by `mcpb sign`. The release key is a bare Ed25519 key with no
certificate, so the `.sig` beside the bundle is for people and scripts that
check releases against the release key; clients don't read it. Signing that
clients recognise (`mcpb sign` with the Apple Developer ID certificate) waits
until Apple notarisation is set up.

The [MCP Registry](https://registry.modelcontextprotocol.io) needs each
bundle's SHA-256 as the package's `fileSha256`, which the committed
`server.json` can't know. `promote.yml`'s `mcp-registry-entry` job runs after
publication. It reads the tag's `server.json` and the published
`candidate.json` (refused unless its SHA-256 is the qualified digest), adds one
`mcpb` package per platform with
[`mcp_registry.py`](../scripts/release/mcp_registry.py), prints the entry in
the run summary and keeps it as the `mcp-registry-server-json` artefact.
That job publishes nothing and needs no secrets, so a dry run is the same:

```sh
gh release download v0.2.8 --repo reliaburger/reliaburger --pattern candidate.json
git show v0.2.8:server.json > tagged-server.json
python3 scripts/release/mcp_registry.py --record candidate.json --server tagged-server.json
```

Publishing is automatic: `promote.yml`'s `mcp-registry-publish` job runs
after it, and there's no release-time step for the maintainer
([#1695](https://github.com/reliaburger/reliaburger/issues/1695)). The
registry gives the `io.github.reliaburger/` namespace only to an owner of
the organisation, and `mcp-publisher login github`'s device sign-in can't
read organisation roles, so it gets 403. A GitHub Actions OIDC token, which
names the repository's owner, can
([authentication](https://modelcontextprotocol.io/registry/authentication),
[publishing from GitHub Actions](https://modelcontextprotocol.io/registry/github-actions)).
The job has `id-token: write` and no other write permission or secret. It
downloads the entry, installs a pinned `mcp-publisher` release whose
SHA-256 it checks, and runs
[`mcp_registry_publish.py`](../scripts/release/mcp_registry_publish.py)
`--entry registry/server.json --login github-oidc`. The script checks the
entry before anything is sent: its name is `io.github.reliaburger/relish`,
its version is the tag's, and it has exactly one `mcpb` package per relish
platform, each pointing at the tag's `relish-<platform>.mcpb` with the
SHA-256 GitHub stores for that published asset. The release must be public,
not a draft or pre-release. Then it runs `mcp-publisher login github-oidc`
and `mcp-publisher publish`. Any failed check publishes nothing. Its tests
fake `gh` and `mcp-publisher` on `PATH`. To move to a newer
`mcp-publisher`, change `MCP_PUBLISHER_VERSION` and `MCP_PUBLISHER_SHA256`
together, taking the digest from that release's
`registry_<version>_checksums.txt`.

If the job fails, re-run it. To publish a promoted tag by hand instead (as
the maintainer did for v0.3.4), an owner of the organisation logs in with a
token that can read organisation roles (a classic token with `read:org`, or
a fine-grained one with Members read-only), then runs the same checks
against the tag's Promote run:

```sh
mcp-publisher login github --token "$TOKEN"
make mcp-registry-publish TAG=v0.3.4
```

The command finds the successful `promote.yml` run for the tag (runs are
named `Promote <tag>`; pass `--run <id>` to the script for one that isn't),
downloads its artefact into a temporary directory, checks it as above and
publishes it with the saved login. It needs `gh` signed in and
`mcp-publisher` on `PATH` (`brew install mcp-publisher`).

After publishing, check it:
`curl "https://registry.modelcontextprotocol.io/v0.1/servers?search=io.github.reliaburger/relish"`.

The registry is in preview and may reset its data; publishing again is safe.

## Metadata and publication

Candidate building and release publication are separate manual operations.
Run:

```sh
gh workflow run build.yml --ref main
```

This builds the native matrix and PDFs at one main commit, and makes sure
that commit passed the whole of source CI. Usually it already has, on the push
to `main`, so the build reuses that run instead of running the suite again
([#1363](https://github.com/reliaburger/reliaburger/issues/1363)): its
`find passing CI` job runs
[`ci_reuse.py`](../scripts/release/ci_reuse.py), which asks the GitHub API
for a `ci.yml` run on exactly this commit, from a push or the nightly
schedule (a pull request's run tests a merge commit and may skip jobs, and the
merge queue's skips portable macOS). The run counts only if it succeeded on its first attempt and every
job in it succeeded, `ignored-test evidence` included. A run that went green
only when someone re-ran it doesn't count: a failure that passes on a re-run
is a flake, retries are 0, and the candidate runs its own suite instead
([#1436](https://github.com/reliaburger/reliaburger/issues/1436)); the script's list of required jobs is kept
equal to `ci.yml`'s own by a test, so a new CI job can't be skipped silently.
Anything else (no such run, a re-run, a failed, cancelled or skipped job,
another commit, an API error) runs the full suite in `validate-release`, as every
build did before 0.2.4. Reusing the run takes the candidate from about 2 hours
to about 50 minutes, the macOS `relish` build's time; most of the hour saved
was spent waiting for hosted macOS runners.

You don't have to wait for `main`'s CI before dispatching the build. If a
push or nightly run on the commit is still queued or running,
`find passing CI` waits for it, asking again every minute for up to two hours,
and then applies the same rules
([#1722](https://github.com/reliaburger/reliaburger/issues/1722)). Until 0.2.8
it only looked at finished runs, so 0.2.6's and 0.2.7's candidates, each
dispatched seconds after the gate PR merged, ran the whole suite again: 89
minutes for 0.2.6 instead of about 53, plus three macOS jobs queued behind
the push's own. The build jobs don't depend on the search and run meanwhile,
so the wait costs nothing until it outlasts them. If the run fails, skips a
job or is still going after two hours, the suite runs here. If no run exists
yet (a build dispatched the moment a merge lands can ask before GitHub has
created one), it keeps asking for three minutes first. Runs from a pull
request are never waited for, because they could never be reused.

The job summary's *Source CI* line names, and links, the run and attempt the
candidate rests on, and how long the build waited for it. `candidate.json`
records the same run as `source_ci` (`run_id` and `run_attempt`): the reused
`ci.yml` run, or the build's own run when it ran the suite itself. Cite it in
the qualification record.

Only after those checks pass does it collect the two built guest images, sign
all six binaries and both images' digests, and upload `candidate-<commit>-<attempt>` as an Actions artefact.
It creates no Git tag or GitHub release. PR and ordinary main builds never use
the release signing secret, and a manual build of a `release-*` train signs
with the [nightly key](#nightly-signing-key) instead, as a `nightly-*`
artefact.

Download that artefact for qualification. Preserve its run ID, attempt, source
commit and the `candidate.json` SHA-256 alongside the qualification results.
The build prints that digest in the job summary and in the `candidate` job's
log, and uploads `candidate.json` on its own as
`candidate-manifest-<commit>-<attempt>` (kept for one day), so reading the
digest never needs the whole candidate; see
[Staging a candidate](#staging-a-candidate). The record covers every binary, signature, metadata
file, installer, PDF and guest image. Artefacts expire after 90 days; archive the
qualified files, and don't expect promotion to rebuild an expired candidate.
Rerunning the candidate run requires recording and qualifying its new attempt.

Once all release gates pass, an operator creates the version tag at that exact
candidate commit. The tag must equal `v` plus `Cargo.toml`'s version. Pushing a
tag does not rebuild or publish anything. Promotion is explicit:

```sh
gh workflow run promote.yml --ref main \
  -f tag=v0.1.0 -f candidate_run=RUN_ID -f qualified_digest=RECORDED_SHA256
```

The promotion workflow runs `main`'s own scripts and reads the tag only as data
(its `Cargo.toml` version and commit), so nothing in the tagged tree executes
with the release token. It checks the tagged source, successful manual main build,
repository, version and recorded manifest digest. It downloads the preserved
candidate and requires an exact file inventory and matching lengths/hashes.
It then uploads those unchanged files to a new draft, checks GitHub's stored
asset digests and publishes. It neither compiles nor signs. An existing release
refuses replacement; a failed upload/check leaves a draft for investigation,
not an automatically repaired or overwritten release. Before the draft, it
checks every file's [build provenance attestation](#build-provenance-attestations);
after publication, a separate job updates the [Homebrew tap](#the-homebrew-tap).

The digest input must come from the qualification record. Copying a fresh digest
from unqualified downloads defeats the gate. Workflow verification establishes
identity and byte preservation; it cannot establish that somebody actually ran
the cold-install and recovery tests. Those remain operator acceptance criteria.
Downloading an Actions artefact alone does not qualify the public quickstart;
the candidate has to be delivered over HTTPS first (see
[Staging a candidate](#staging-a-candidate)).

GitHub documents the [default-branch requirement for manual workflows](https://docs.github.com/en/actions/how-tos/manage-workflow-runs/manually-run-a-workflow)
and the [release asset digest fields](https://docs.github.com/en/rest/releases/releases).

- `metadata.json` selects **Bun** by platform, preserving the existing schema
  and upgrade reader. From 0.2.0 each release entry also carries
  `compatibility`, the `protocol` and `state` pair `package.py` reads from
  `CURRENT` in `src/compatibility.rs`, so `relish upgrade check` and `start`
  can tell a release that needs a fresh cluster from one that can roll.
  From 0.2.7 it also carries `notes`, one line pointing at the release page,
  which `relish agent upgrade-check` passes on inside an untrusted envelope.
  `external_signature` is always `null` in published metadata: only the
  operator holds that key, so `relish upgrade start <version>` takes
  `--external-key` (or a countersigned `--sig`) and adds it.
- `cli-metadata.json` uses the same schema to select **Relish**. Keeping the
  documents separate prevents an older agent from interpreting a CLI as an
  upgrade candidate.
- URLs inside each document point to that exact version's GitHub release.
- Bun's default metadata URL is
  `https://github.com/reliaburger/reliaburger/releases/latest/download/metadata.json`.

The website and installer are separate static assets under `docs/website`,
published by `static.yml`. GitHub Pages cannot select a different response for
curl and a browser at `/`; the shell endpoint is `/install.sh`. The bootstrap
installs the version in its `RELIABURGER_VERSION` default (`v0.4.2` today), so
bump that default in the same change that announces a newer release. Both
scripts need a mode, `--laptop` or `--install-only`; with none they explain the
choices and exit 2. For a release from before 0.2.2 the bootstrap drops
`--laptop`, which that release's installer doesn't know.

Before tagging a release, complete the managed-cluster and clean-install
gates. Record timing from an empty cache, the actual artefact digests, host and
guest versions, memory use, and the successful sample workload. Don't publish a
five-minute claim from a source build or a warmed VM.

## The release gate

0.2.3's gate took most of a week from code freeze to ready-to-tag, and only
about two days of that was the gate itself. The rest had three causes: every
benchmark, soak and day run needs a quiet host, so they queued one after
another on one Mac; every failure meant a new candidate, about a day each
time; and the performance records blocked the tag. From 0.2.4 the gate changes
in three ways, besides the candidate build's reuse of a passing CI run
([above](#metadata-and-publication)) (maintainer decision, 26 October 2026,
[#1363](https://github.com/reliaburger/reliaburger/issues/1363)).

### Nightly qualification on the train tip

A nightly runs the long tiers on the tip of the release's train, one after
another on the quiet host: the power-cut and reboot runs, the V02 and jobs
fast soaks, the gate lanes on probation and, for a release that needs the
full gate (below), the job final. The lanes on probation are 0.4.1's
operations, by-hand and SSH setup lanes
([below](#a-gate-scaled-to-the-release)), each against the night's staged
build on Lima VMs of its own: their records sit beside the soaks', and the
README marks their rows `(probation)`, but they never make a night red or
stop the job final. Proving a fix (`qualify-agent-patch.sh`) isn't a nightly
lane: its full Rust build needs a quiet host. It runs only when a release is close: the evening before a planned
freeze, when the train should be nearly frozen, so that
[`freeze-check`](#code-freeze) can use its evidence and the gate gets
shorter. The rest of the time the Studio is busy with agents and long runs
such as the power-cut endurance test, so nothing runs every night
(maintainer decision, 20 November 2026,
[#1721](https://github.com/reliaburger/reliaburger/issues/1721)). One command
arms it for that one night ([below](#arming-a-nightly)).

```sh
scripts/release/nightly-qualify.sh --train release-0-2-4 \
  --base-url https://github.com/reliaburger/reliaburger/releases/download/nightly-v0.2.4-RUN_ID-ATTEMPT \
  --qualified-digest ITS_DIGEST [--soak-bun /path/to/bun-v0.2.4-soak.1]
```

By hand, with a staged build already in place, a night looks like the
command above. It reads the tip with `git ls-remote`, fetches it, works out the gate the
release needs ([below](#a-gate-scaled-to-the-release)), and runs every tier
from a
detached checkout of that commit, so the tip's own harness runs. Power-cut
and reboot runs build the commit inside their disposable VM; the soaks
install a staged build through `curl | sh`, and the script refuses one whose
`candidate.json` doesn't hash to the digest or names other code. Without a
staged build only the power-cut runs happen and the night isn't green. Every
fast tier runs even after another one fails, so one night shows every
problem; the job final is skipped after any failure. It refuses to start while
`rustc` or `cargo` run, or while
[`power_cut/quiet.py`](../scripts/release/power_cut/quiet.py) says a release
gate holds the host. While its tiers run it holds the quiet lock
(`~/.reliaburger/quiet.lock`), so the power-cut endurance run pauses between
cuts until the night is over. It records the host's load around each tier, and writes
`~/reliaburger-nightly/DATE-TRAIN-SHORTSHA/` (`--records` moves it): each
tier's own record, `nightly.json` and a README naming the exact commit and
the verdict. `--plan` (or `--dry-run`) resolves the tip and prints the tiers,
touching nothing.

The staged build is the train's **nightly build**: the tip built by
`build.yml` and signed with the [nightly key](#nightly-signing-key), never the
release key, because a release-signed build of unreleased code is as
dangerous as the soak build [below](#soaking-a-candidate-in-ci) (maintainer
decision, 27 October 2026). An armed night dispatches both workflows itself;
by hand, after the last merge to the train:

```sh
gh workflow run build.yml --ref release-0-2-4
# when it finishes, from its summary or log (as in step 1 of staging):
gh workflow run stage.yml --ref main \
  -f channel=nightly -f candidate_run=RUN_ID -f qualified_digest=ITS_DIGEST
```

On a `release-*` branch the build compiles every binary with the
`nightly-signing` feature, so they trust the nightly key and no release key,
signs with `RELIABURGER_NIGHTLY_KEY`, writes `"channel": "nightly"` into
`candidate.json` and uploads it as `nightly-<commit>-<attempt>` (kept for 7
days) instead of `candidate-…`. It reuses the train's CI run exactly as a
candidate build reuses main's. `stage.yml` with `channel=nightly` accepts only
a successful manual build of a `release-X-Y-Z` branch whose record says
nightly, and publishes it as the pre-release `nightly-v0.2.4-RUN_ID-ATTEMPT`,
never marked latest. It checks the guest images against the
`guest-images.json` of the build's own commit, read through the GitHub API as
data, because a train can pin other images than `main` until its gate PR
merges: 0.3.0's moved to Ubuntu 26.04, and main's pins refused its nightly
([#1952](https://github.com/reliaburger/reliaburger/issues/1952)). A release
candidate is built on `main`, so it keeps `main`'s pins.

A nightly's tag points at the `main` commit `stage.yml` ran on, not at the
train's. GitHub refuses a workflow's `GITHUB_TOKEN` a release on a commit
whose `.github/workflows/` differ from the default branch's: that needs the
`workflow` scope, which no workflow token can have. 0.3.0's candidate 4
was the first train build whose `ci.yml` differed from `main`'s, and
`stage.yml` failed on it with HTTP 403, so the maintainer's own login staged
it ([closure record](qualification/2026-11-20-v0.3.0-release-closure.md)).
Nothing reads the code from the tag: `candidate.json`, pinned by its digest,
names the commit, and the nightly checks it against the tip. A release
candidate's staging tag still points at its own commit, which is on `main`.
Nothing can mistake a nightly for a release:

- promotion refuses any tag containing `nightly`, and `candidate.py`
  refuses a nightly record, run or artefact for a release;
- `docs/website/install.sh` refuses a mirror whose last path segment starts
  with `nightly-` unless `RELIABURGER_ACCEPT_NIGHTLY=1`, and
  `nightly-qualify.sh` sets that for its soaks and nothing else does;
- on a fresh install that variable is the only guard. Set by hand, it lets
  the bootstrap run the nightly's own `install.sh`, which installs the
  nightly's own `relish`, and that one trusts the nightly key. What the keys
  guarantee is the other direction: a released `relish` or `bun` already on a
  machine refuses the nightly's signatures, so nothing released installs or
  upgrades to a nightly.

The nightly's binaries aren't the candidate's bytes, either. They're built
from the same commit, but with the `nightly-signing` feature, which changes
the keys `src/upgrade/keys.rs` trusts and nothing else. A green night says
the candidate's *code* passed the long tiers; the staged installs at freeze
still run on the candidate's own signed build. The portable Linux CI job runs
the nightly build's key test (`cargo test --features nightly-signing
upgrade::keys::`), so the one difference is tested on every run
([#1442](https://github.com/reliaburger/reliaburger/issues/1442)).

Before any tier, `nightly-qualify.sh` checks the staged build's
`candidate.json` against the digest and the tip, and checks its guest images'
signatures against the key its channel names, so a nightly signed with
anything but the nightly key stops the night before a soak starts. Relish then
checks every bun and guest image it installs against the nightly key compiled
into it. For the full gate's job final, the soak bun is built from the tip
with `--features ebpf,nightly-signing` and signed with the nightly key
(`relish dev sign-binary --key ~/reliaburger-nightly-key/release.key bun-v0.2.4-soak.1`),
because a nightly cluster upgrades only to binaries the nightly key signed.

**Cleanup.** Every nightly staging run of `stage.yml` ends by deleting all but the newest
seven `nightly-*` pre-releases, with their tags (`candidate.py
prune-nightly --keep 7`); a night that staged its build locally leaves that
to the next `stage.yml` run. It never touches a release, a draft release of a
version or a `staging-*` candidate. A night that has no staged build of its
tip is red, and the freeze falls back to running the soaks on the
candidate (step 4).

#### Arming a nightly

The evening before a planned freeze, from a clean checkout of `main` on the
quiet host:

```sh
scripts/release/nightly-qualify.sh --once --train release-0-3-2
```

That arms one night. It writes a launchd job,
`~/Library/LaunchAgents/com.reliaburger.nightly-qualify.DATE.plist`, and
loads it with `launchctl bootstrap`. The job fires once, at the evening
cut-off (`--at`, default 18:00) today, or on `--date YYYY-MM-DD` to arm a
later evening ahead. `--dry-run` prints the job and loads nothing. The other
options (`--gate full`, `--previous`, `--soak-bun`, `--records`) pass
through to the night. For a full-gate release, build and sign the nightly
soak bun ([above](#nightly-qualification-on-the-train-tip)) before the
cut-off and pass `--soak-bun`, or the job final doesn't run and the night is
green only for the patch gate. The job runs this checkout's `nightly.py`;
the tiers themselves run the tip's own harness.

At the cut-off the night:

1. removes its own job file first, and unloads the job when it ends, whatever
   the result, a crash included. It runs only on the date it was armed for:
   launchd's calendar entry has no year, and launchd runs a job it missed
   while the Mac slept when it wakes, so a late start disarms and stops;
2. refuses to start while `rustc` or `cargo` run, or while
   `power_cut/quiet.py` says a release gate holds the host;
3. dispatches `build.yml` on the train, waits for it (up to 5 hours: the
   build waits up to two for the train's CI run), and takes the digest from
   the build's own `nightly-manifest-COMMIT-ATTEMPT` artefact;
4. dispatches `stage.yml` with `channel=nightly`, and waits for it. If the
   staging run fails, the night stages the build itself, saying so in the
   log: `candidate.py stage-fetch` and `candidate.py stage`, with the host's
   `gh` login and the tag on `main`, as `stage.yml` would. If the build
   fails, the night runs only the power-cut runs, and isn't green;
5. runs the tiers on the commit that was built, holding the quiet lock, and
   writes the night's record.

The log goes to `~/reliaburger-nightly/launchd.log`. A patch gate's night
takes about an hour of build and 3 hours of tiers; a full gate's about 15
hours in all, so a night armed for 18:00 ends around 09:00.

`scripts/release/nightly-qualify.sh --disarm` removes every armed night that
hasn't started yet. A night that's already running has removed its own job
file, so disarming leaves it alone; stop that one with
`launchctl bootout gui/$(id -u)/com.reliaburger.nightly-qualify.DATE`. To
start a night now rather than at a cut-off, run
`scripts/release/nightly-qualify.sh --dispatch --train release-0-3-2`, the
same night without launchd.

To stage a nightly build by hand, as the night's fallback does:

```sh
python3 scripts/release/candidate.py stage-fetch --directory /tmp/nightly-dist \
  --repository reliaburger/reliaburger --run-id RUN_ID --qualified-digest ITS_DIGEST --channel nightly
python3 scripts/release/candidate.py stage --directory /tmp/nightly-dist \
  --repository reliaburger/reliaburger --run-id RUN_ID --qualified-digest ITS_DIGEST --channel nightly \
  --main-commit "$(git ls-remote origin refs/heads/main | cut -f1)"
```

A failed night is triaged that day, like a failed CI run: a product bug gets
an issue and a fix on the train, and anything that passes on a re-run goes in
the [flakes register](flakes.md).

### A gate scaled to the release

Every release runs the **patch gate**: the staged installs (step 3), the V02
and jobs fast tiers (step 4) and the power-cut and reboot runs (step 5). The
**full gate** adds the job final, `qualify-jobs-sustained.sh --tier final`,
8 hours of faults and the quiet tail. A release needs the full gate when it's

- a minor or major release (`vX.Y.0`);
- a release whose `CURRENT` in `src/compatibility.rs` differs from the
  previous release's, so durable state or the wire changed; or
- a release that touches the agent loop (`src/bun/agent.rs` or
  `src/bun/agent/`), whose turn budget and ordering the final's eight hours
  of faults exercise.

[`release_tier.py`](../scripts/release/release_tier.py) applies the rule to
a tag range and prints `patch` or `full` with its reasons:

```sh
scripts/release/release_tier.py --previous v0.2.3 --release v0.2.4 --commit origin/release-0-2-4
```

Neither gate runs `make test-s3` by hand any more: CI runs it against a local
SeaweedFS on every change to log export, council backups or the S3 client,
and nightly ([S3 in CI](testing.md#s3-in-ci)). What CI can't show is that AWS
itself accepts our requests, so a release that changes how the client builds,
signs or addresses them (`src/object_storage.rs`, or the `object_store`
crate's version) also runs it once against a real bucket, with
`RELIABURGER_TEST_S3_URL`, and records the run in `qualification/`.

`nightly-qualify.sh` and `nightly.py freeze-check` apply the same rule
themselves, so neither takes the gate on trust: the release is the version in
the commit's `Cargo.toml`, the previous release the nearest `v*` tag behind
it (`--previous` names another), and the run prints the reasons. `--gate`
can only raise the gate: asking for the patch gate on a release that needs
the full one is refused, so a change that tips a patch release into the full
gate moves its nightlies and its freeze check with it
([#1428](https://github.com/reliaburger/reliaburger/issues/1428)). 0.2.4
needs the full gate: it moves `CURRENT` and the agent loop.

### The hardware lane

Every minor release (`vX.Y.0`) also runs the hardware lane,
[`image/lab/run-lab.sh`](../image/lab/run-lab.sh), on real machines: the
Wyse lab's three Dell Wyse 3040s today. It reinstalls them over netboot from
a lab build of the candidate (or of the train tip it came from), claims
them, and runs what QEMU can't show: the chaos suite after a cold boot, the
OS fallback cases, a cable pull, an OS update with a stalled download, ten
warm reboots, the drills, a power pull, a network cut, the #2109 failover
address, and the start of a soak whose sampler measures eMMC writes
([#2628](https://github.com/reliaburger/reliaburger/issues/2628)). Its
last step writes `docs/qualification/DATE-vX.Y.Z-hardware.md`, and a lane
with a passed record counts as the gate, like a CI lane (maintainer
decision, 5 December 2026,
[#2655](https://github.com/reliaburger/reliaburger/issues/2655)).

The lab's machines, router and smart plugs are named in `image/lab/lab.toml`,
which is never committed; [`image/lab/README.md`](../image/lab/README.md#9-the-hardware-lane)
has the schema and a run. With plugs and a Mac that routes the lab, the
power pull, the cable pull and the network cut run by themselves. Starting
and stopping netboot, confirming the wipe, and the optional console check
still need a person, so the lane is an afternoon with someone nearby, not a
night. It doesn't need the quiet Studio: the machines are its own, and only
the laptop that routes them is busy.

For 0.4.2 the lane also runs the release's exit test by hand
([#2114](https://github.com/reliaburger/reliaburger/issues/2114)): a power
cut to the home of a PostgreSQL with a standby, the failover, the old home's
return as the standby, a running home cut off from the cluster, and a
restore and a rehearsal from an archive.
[`image/lab/hardware/exit-test-0.4.2.md`](../image/lab/hardware/exit-test-0.4.2.md)
is its run sheet, rehearsed on the QEMU lab first. The plan's question 15
makes the Wyse run the one that gates the tag.

### Code freeze

The release checklist around a freeze:

1. **The evening before a planned freeze, arm the nightly**
   ([how](#arming-a-nightly)), once the day's last merge is on the train:
   `scripts/release/nightly-qualify.sh --once --train release-X-Y-Z`, with
   `--soak-bun` for a full-gate release. From then on the train takes no
   more merges unless the night finds something.
2. **The next morning, read the night's README** in
   `~/reliaburger-nightly/`. A red night is triaged that day: fix it on the
   train, then arm the next evening again or run the long tiers on the
   candidate.
3. **At freeze, run `freeze-check`** on the candidate, as below. When it
   passes, the gate shrinks to the staged installs.
4. **Record a macOS run of the candidate's train.** Pull requests into a
   train and the merge queue skip portable macOS, so the gate record names
   one of these, newest first:
   - `macos-nightly.yml`'s latest green run on the train, on the train's tip
     or on a commit with the same tree:
     `gh run list --workflow macos-nightly.yml --branch release-X-Y-Z --status success --limit 1`;
   - or, when hosted macOS runners aren't there, a local `make ci` on the
     Studio's macOS at that commit, its log saved as
     `docs/qualification/DATE-vX.Y.Z-macos-make-ci.log`.

   The qualification record links the run or the log. The gate PR labelled
   `release-gate`, and the push to `main`, still run portable macOS when
   runners are there; this step means the release doesn't wait for them.

At freeze the candidate is built on `main` from the gate PR's merge. If the
latest nightly that's green for the release's gate ran the candidate's code,
the soaks and power-cut runs don't run again. That's what the night before
buys: if nothing merges into the train after the night's tip, the gate PR's
merge has the tip's tree, `freeze-check` passes, and the gate is only the
staged installs. The patch gate's 3 hours of long tiers, or the full gate's
14, ran overnight instead of after the freeze:

```sh
git fetch origin main
scripts/release/nightly.py freeze-check --commit CANDIDATE_SHA
```

Same code means the same commit, or a commit with the same tree: the gate
PR's merge has a new commit, but with nothing else on `main` its tree is the
train tip's. `freeze-check` fails if the latest green nightly ran other code,
if no nightly is green for that gate, or if a later night on the same code was
red: triage that night, and a newer green night on the code clears it. When
it passes, the gate is the staged
installs (step 3) on the candidate, and the matching nightly's directory is
copied into `docs/qualification/` as the soak and power-cut records. When it
fails, run steps 4 and 5 on the candidate as before: a fix merged after the
night changes the tree, so its candidate needs its own long tiers (or
another armed night on the new tip).

Freeze is also when the release notes are drafted
(`docs/qualification/DATE-vX.Y.Z-release-notes.md`). Alongside the draft,
bring the release's section in [`CHANGELOG.md`](../CHANGELOG.md) up to date
under `## [Unreleased] - X.Y.Z`: Upgrading first, then what it adds, changes,
fixes and removes, one line each. `scripts/ci/test_changelog.py` fails while
the version in `Cargo.toml` has no section.

### Performance records after the tag

Benchmarks, the profile (#1358) and the day run (#1032) don't decide whether a
release works, and they need the quiet host for hours. They're published
after the tag ([step 9](#staging-a-candidate)) instead of blocking it, and a
regression they find goes into the next patch release.

## Staging a candidate

The qualification scripts and `make test-ci-scripts` need Python 3.11 or later for `tomllib`, and macOS's `/usr/bin/python3` is 3.9. Each checks first and says what to install; put a newer `python3` first on `PATH` ([`require_python.py`](../scripts/release/require_python.py)).

The process-runtime lane also checks that its `python3` names 127.0.0.1 and ::1 within a second ([`require_fast_lookup.py`](../scripts/release/require_fast_lookup.py)), and stops with the cause when it doesn't. After a macOS upgrade, Homebrew's Python 3.13 on the Studio took 35 seconds over each such lookup, and Python's `http.server` makes one before it listens (#3051). The repository's own servers no longer do ([testing.md](testing.md#python-http-servers)), but run the check yourself before a gate on a Mac that was just upgraded: `python3 scripts/release/require_fast_lookup.py`.

Before promoting a release, publish the exact signed candidate to HTTPS and run
the real `curl … | sh` install against it on every host we advertise.

1. **Build the candidate on main.**

   ```sh
   gh workflow run build.yml --ref main
   ```

   When it finishes, note three things: the run ID (from the URL), the
   candidate commit and the *Qualification manifest SHA-256*. That digest is
   `QUALIFIED_DIGEST` from here on. The run's summary shows all three, and
   from a terminal the log has the digest:

   ```sh
   gh run view RUN_ID --log | grep 'Qualification manifest SHA-256'
   ```

   Or fetch just the manifest (a few kilobytes, not the ~2 GB candidate) and
   hash it; within a day of the build, while its artefact lasts:

   ```sh
   gh run download RUN_ID -n candidate-manifest-COMMIT-ATTEMPT -D manifest
   shasum -a 256 manifest/candidate.json
   ```

   All three come from the build run itself, so they agree. Keep the digest
   with the qualification records; never copy it from a later download or a
   different run. None of this replaces verification: staging and promotion
   still download the full candidate and check every byte against the digest.

2. **Stage it.**

   ```sh
   gh workflow run stage.yml --ref main \
     -f candidate_run=RUN_ID -f qualified_digest=QUALIFIED_DIGEST
   ```

   `stage.yml` runs `main`'s own `candidate.py`: it requires the run to be a
   successful manual build of `main`, downloads `candidate-<commit>-<attempt>`,
   and checks the exact inventory and every byte against the digest, the same
   code promotion runs. Then it uploads the unchanged files as a draft
   pre-release, checks GitHub's stored digests for every asset, publishes it as
   a pre-release (never `--latest`) and checks the tag points at the candidate
   commit (a train's nightly build is tagged on `main` instead,
   [above](#nightly-qualification-on-the-train-tip)). The job summary prints the staged base URL:

   ```
   https://github.com/reliaburger/reliaburger/releases/download/staging-v0.1.0-RUN_ID-ATTEMPT
   ```

   Re-running it for the same candidate is safe: a published staging
   pre-release is only re-verified, an unfinished draft is deleted and staged
   again, and one whose bytes differ stops the run without changing anything.
   A rebuilt candidate (a new attempt) gets its own tag.

3. **Qualify the staged install on Apple silicon**, twice. Before
   promotion this is the only host the staged install runs on; it covers
   `relish-macos-aarch64` and, inside the quickstart's VMs,
   `bun-linux-aarch64`. The x86-64 pair is run by the candidate's own
   `build.yml`: before uploading them, `build-binaries` starts each Linux
   target's release `bun` with its `relish` and runs one app
   ([`smoke-release-bun.sh`](../scripts/release/smoke-release-bun.sh),
   [#2486](https://github.com/reliaburger/reliaburger/issues/2486)), so a
   green build run is that check. The Linux cold installs come after
   promotion (below). From a checkout of the same `main`:

   ```sh
   scripts/release/qualify-staged-install.sh \
     --base-url https://github.com/reliaburger/reliaburger/releases/download/staging-v0.1.0-RUN_ID-ATTEMPT \
     --qualified-digest QUALIFIED_DIGEST
   ```

   It creates a fresh, short `RELIABURGER_HOME` under `/tmp` and runs
   `curl -fsSL https://reliaburger.com/install.sh | RELIABURGER_RELEASE_BASE_URL=… sh -s -- --laptop --timings`,
   exactly as a user would. Use `--bootstrap docs/website/install.sh` if the
   website doesn't serve the current bootstrap yet (the record notes which one
   ran). It checks `candidate.json` against the digest, `SHA256SUMS` against
   `candidate.json`, that setup used the mirror, and that the installed CLI,
   both Linux binaries and the guest image are candidate assets. Then it
   applies the podinfo tour, runs `status`, `path` and `metrics`, requires
   `relish wtf` to check GitOps on every node, not leave it UNKNOWN (#1286), builds and
   applies the burger demo and requires a whole burger through the ingress, destroys the
   cluster, uninstalls, and writes a Markdown record with the timings. It never
   uses `~/.reliaburger` and fails if that directory's top level or
   `~/.local/bin/relish` changed. Pass `setup --quickstart` options after
   `--`, for example `-- --api-port 29117 --ingress-port 28080 --registry-port 25050`
   when another cluster holds the default ports (the registry forward, 15050,
   clashes too), and `--keep` to leave a failed run for
   debugging (then `relish local destroy --yes` and `relish uninstall --yes`
   with the same `RELIABURGER_HOME`).

   After the burger step it sources each `scripts/release/staged/NN-NAME.sh`
   in name order: the feature steps (the soak coverage plan,
   [#2646](https://github.com/reliaburger/reliaburger/issues/2646)). A step runs its commands
   with `step`, each a row in the Tour table, and reports what it proved with
   `feature_check FEATURE CHECK PASS|FAIL`, a row in the record's Feature
   steps table. A FAIL fails the staged install, unless the step file sets
   `probation=true` for a check's first gate, when it's recorded as
   `FAIL (probation)` and the install goes on. `--agent` runs none of them.
   `staged/10-ca-backup.sh` (chunk G, on probation) runs `relish ca verify`
   on the root CA backup the installer printed, with the age identity it
   printed and the fingerprint of the cluster's own `root-ca.crt`, and
   checks that a wrong fingerprint is refused.

   `staged/20-agent.sh` (chunk H1, on probation for 0.4.0) is the agent
   steps: agent tokens (a read-only and a deployer agent token, each refused
   a direct `apply`, the refusals audited as an agent's), `relish agent`
   (`context`, `diagnose`, `logs`, `manual search` and `source grep` answer
   `ok` inside 24 KiB with no `source_mismatch:`), `relish mcp` (driven by
   [`staged_mcp_client.py`](../scripts/release/staged_mcp_client.py): its
   tools, none that writes, `diagnose` under the token it made for itself,
   and a `propose` call with the read-only token refused), `relish agent
   report` against `gate-leaky`'s planted secrets, `relish agent setup` in a
   throwaway `HOME`, a proposal to scale `frontend` approved and undone, the
   timeline after a `relish fault kill`, and `relish gym run --solver
   baseline` on one scenario (`AGENT_GYM_SCENARIOS` names others). It calls
   no model, adds several minutes, and leaves the cluster as the tour did.
   [`staged_agent_check.py`](../scripts/release/staged_agent_check.py) turns
   what each step saved into its verdicts.

   `30-ui.sh` drives the interactive features the way a person does:
   - `relish tui` in a 40 by 160 pseudo-terminal, which must show
     `frontend` and every node and quit on `q`;
   - `relish dashboard --no-open`, whose printed link must open once (303,
     then 403), with the page and `/v1/apps` answering through it;
   - `relish manual`, searched for "rollback";
   - `relish agent source version` and `grep`, whose commit and source digest
     must be the candidate's, on every node.

   `scripts/release/staged_ui.py` holds its checks.

   `40-front-address.sh` (#2109, on probation for 0.4.0) declares
   `staged-front`, a failover address 200 hosts into the VMs' own segment,
   and checks that a node takes it and answers a `curl` from another VM
   within 90 s, that `relish addresses move` hands it to another node that
   answers within 30 s, and that `relish addresses remove` takes it away, so
   a soak bootstrapped from the install starts without it. The VMs' segment
   is Lima's `user-v2` network, which carries ARP between guests but not to
   the host, so every request comes from a guest.

   Run it at least twice for V04: once with nothing cached (the script
   always starts empty) and again for repeatability.

   The Linux rows of V04 measure the published release on a clean host,
   after promotion, for every minor release; the closure record says whether
   they ran, or why not, and names the build run whose release-bun step
   passed. `scripts/release/qualify-cold-install.sh --prepare` installs
   QEMU and opens `/dev/kvm`, pipes `https://reliaburger.com/install.sh` to
   `bash -s -- --laptop --timings` in the real home, checks the cluster,
   destroys it, uninstalls, and diffs the host against how it started. Run it
   once per fresh host. For x86_64, dispatch the `Cold install` workflow
   (`cold-install.yml`), which runs it on three fresh GitHub-hosted runners
   and keeps each run's evidence as an artefact. For arm64, run it in three
   fresh Lima VMs on Apple silicon with `nestedVirtualization: true`, so the
   quickstart's own VMs get KVM. The first record is
   [2026-11-12-v04-cold-installs-linux.md](qualification/2026-11-12-v04-cold-installs-linux.md).

   The process runtime has a lane of its own (#2646), since every soak
   node runs runc. Dispatch the `Process runtime` workflow
   (`process-runtime.yml`) with the staging pre-release's download URL as
   `base_url` and the qualified digest. On a fresh GitHub-hosted runner for
   each of x86_64 and arm64, with no VM,
   `scripts/release/qualify-process-runtime.sh`:
   - checks the candidate's `bun` and `relish` against `candidate.json`;
   - makes a one-node cluster with `relish init`;
   - starts `bun --cluster --runtime process` with an `allowed_binaries`
     list;
   - runs an `exec` app (`no_lookup_http.py`, Python's HTTP server
     without its reverse lookup, #3051) through a kill and restart and a
     roll to a new command, and checks that an image app is refused (#914);
   - runs `relish test --profile process-grill --timeout 300s`.

   Each architecture runs it twice, with `--nodes 1` and `--nodes 3`. One
   node can't run the profile's eight multi-node cases (scheduling across
   nodes, a placement label, service discovery, a rolling deploy and
   cluster membership), so that run lists them as not run. With
   `--nodes 3` the lane makes three network namespaces on one bridge
   (10.88.0.1 to .3) and starts a `bun --cluster` as the user in each.
   Node 1 comes from `relish init` and carries a node label. Nodes 2 and 3
   enrol with join tokens against the pinned root CA. Then it runs the
   profile, and a required case that's skipped fails the run. The process
   runtime's row is Ready because the three-node run passes (maintainer
   decision, 5 December 2026, #2646; first passed on v0.3.6,
   [2026-12-12-v0.3.6-process-runtime.md](qualification/2026-12-12-v0.3.6-process-runtime.md)).
   If a candidate's lane fails, the row goes back to Beta until it passes.

   The per-case timeout is longer than the default because a probe that
   hangs from the start takes about three minutes to give up on. Each
   architecture's `record.md` and logs come back as an artefact, with each
   node's workload output from its log store (`workload-logs-N.json`), the
   only place a workload that exited as it started leaves its reason
   (#3165). Copy them
   into a `DATE-vX.Y.Z-process-runtime.md` record. A pull request that
   changes the lane runs it against the latest published release.

   From 0.4.1 four more lanes run against the staging pre-release, each
   on Lima VMs of its own, so they need no quiet host and the laptop will
   do (the soak coverage plan's chunks I, K and Q). Each writes its own
   record, and a lane that fails keeps its rows at Beta:

   ```sh
   BASE=https://github.com/reliaburger/reliaburger/releases/download/staging-v0.4.1-RUN_ID-ATTEMPT
   scripts/release/qualify-operations.sh --base-url "$BASE" --qualified-digest QUALIFIED_DIGEST \
     --record docs/qualification/DATE-v0.4.1-operations.md
   scripts/release/qualify-by-hand.sh --base-url "$BASE" --qualified-digest QUALIFIED_DIGEST \
     --record docs/qualification/DATE-v0.4.1-by-hand.md
   scripts/release/qualify-ssh-setup.sh --base-url "$BASE" --qualified-digest QUALIFIED_DIGEST \
     --agent-cloud-init --record docs/qualification/DATE-v0.4.1-ssh-setup.md
   ```

   - **Cluster built by hand** (`qualify-by-hand.sh`): three Ubuntu VMs,
     and [`docs/linux-servers.md`](linux-servers.md) typed into them in
     order. [`by_hand.py`](../scripts/release/by_hand.py) reads each command
     and config file out of the guide, so the gate runs the guide as it
     stands, and a guide that has lost a step the lane needs fails `make
     test-ci-scripts` by section. §2.1 installs the candidate (`VERSION`
     and `BASE_URL` set to it), §3 and §4 build the cluster with `relish
     init`, join tokens and `relish join`, and §6 and §7 run from node 1:
     the hello app answers through every node's ingress. Then three voters,
     `relish wtf` with nothing critical, and one catalogue pulse. The
     record lists what the lane does that the guide doesn't (the
     deviations) and a transcript of every command.
   - **Recovering a lost council, Retiring a dead node and the CRL fence**
     (`qualify-operations.sh`): a cluster built the same way, with sealed
     council backups to `file://`. It stops every node and runs `relish
     council recover --from` on node 1, brings the old leader back unwiped
     (it must fence itself), re-enrols the old voters, and checks three
     voters, the app applied before the backup and `relish wtf`. Then the
     same from node 1's own Raft data. Then it cuts node 3 off from the others and
     kills its Bun (Lima loses a VM on its shared network that is stopped
     and started again, so that stands in for a power-off), retires it with
     `relish decommission-node --workloads-stopped` (its catalogue receipts
     released, one retired identity, a new app ready), reboots it and
     checks that nodes 1 and 2 refuse its certificate in an
     mTLS handshake that admitted it before, and enrols the machine afresh
     as `node-04`. About 10 minutes.
   - **Cluster over SSH** (`qualify-ssh-setup.sh --agent-cloud-init`): the
     agent playbook's `relish setup --ssh` path. With `--base-url` it
     fetches the candidate's `relish` for this host, checks it and
     `candidate.json` against the digest, and passes `--release-mirror` to
     setup, so the nodes install the candidate too.

   The by-hand, operations and SSH lanes were first run against the published
   v0.4.0 on 19 December 2026, from the 0.4.1 train's scripts and guide:
   [by hand](qualification/2026-12-19-v0.4.0-by-hand-lane-trial.md),
   [operations](qualification/2026-12-19-v0.4.0-operations-lane-trial.md)
   and [SSH](qualification/2026-12-19-v0.4.0-ssh-setup-lane-trial.md),
   with `--base-url`, all PASS.

   From 0.4.2 a fifth lane rehearses losing every machine (#2115, the 0.4.2
   plan's group 7). It needs Lima and an Apple-silicon Mac, but no quiet
   host: its VMs are three quickstart nodes, about 2 GiB each.

   ```sh
   scripts/release/qualify-clean-restore.sh --base-url "$BASE" --qualified-digest QUALIFIED_DIGEST \
     --record docs/qualification/DATE-v0.4.2-clean-restore.md
   ```

   - **Clean-machine restore** (`qualify-clean-restore.sh`): a three-node
     quickstart cluster of the candidate, with sealed council backups and
     volume archives every five minutes to a SeaweedFS bucket on the Mac.
     It writes known data into a PostgreSQL, a Redis, a BusyBox tree of
     files (a hardlink, symlinks, a sparse file, odd modes, an owner and an
     old time) and a small app on node 1, waits for a backup and an archive
     taken after the writes, writes once more, and powers off and deletes
     all three VMs. On three new VMs it installs only what an operator
     keeps (the release, the master key, the configuration and node 1's
     identity from the bootstrap directory), runs `relish council recover
     --from`, enrols nodes 2 and 3 under new names, restores each app with
     `relish snapshot restore` (`--node-is-off` for the homes that are
     gone), and checks the files byte for byte, the rows and keys by
     checksum, and that the late writes and an app applied after the backup
     are gone. The record times each step (list, download, restore, start,
     first good read) and gives each volume's recovery point. About 20
     minutes. A failure keeps the restore rows at Beta.

   A sixth lane breaks a failover on purpose (#2114, the 0.4.2 plan's
   `failover-recovery` profile), and runs once per platform: on the Mac,
   and on a Linux host with `/dev/kvm` (the quickstart there runs its VMs
   under QEMU). Each run writes its own record, naming its platform. It
   needs no quiet host: three quickstart nodes, about 2 GiB each.

   ```sh
   # On the Mac, and again on the Linux host:
   scripts/release/qualify-failover-recovery.sh --base-url "$BASE" --qualified-digest QUALIFIED_DIGEST \
     --record docs/qualification/DATE-v0.4.2-failover-recovery-PLATFORM.md
   ```

   - **Failover recovery** (`qualify-failover-recovery.sh`): a three-node
     quickstart cluster of the candidate with nodes 1 and 3 on Btrfs
     volumes, and `failover-ledger`, a standby-protected app that writes a
     ledger line a second (`node_loss.py`'s ledger). Twelve scenarios, each
     from wherever the last one left the app
     ([`failover_recovery.py`](../scripts/release/failover_recovery.py)
     says what each proves): the home powered off; the standby's Bun
     killed while the leader waits and the moment the failover commits;
     the leader's Bun killed just before it decides (the next leader must
     count `failover_after` again from its takeover) and the moment it
     commits; the new home's Bun killed once it serves; the old home's
     Bun killed while it rejoins; the home back before `failover_after`
     (nothing fails over) and back the moment the failover commits (it
     never runs the app again); the zombie home, cut off by nftables with
     its Bun running and with its Bun hung (`SIGSTOP`), which must stop
     writing by its writer lease; and spike F1's m3, a home whose Bun
     freezes with a renewal in flight (its renewals held back 1.5 s by
     netem) and thaws only once the failover is committed. Each scenario
     reads every copy of the volume on both labelled nodes and judges, from
     the ledger: no two writers' runs overlapping, nothing in a copy set
     aside after the decision, a loss within `max_loss` and within the failover record's
     window, the app on exactly one node, one failover per loss, and the
     old home the standby again. A fault that missed its phase fails the
     scenario. About 40 minutes. A failure keeps the "Standby copies of a
     volume" row where it is.

   **Proving a fix** (`qualify-agent-patch.sh`) is the one of these that
   needs a quiet host, because `relish agent patch build` is a full Rust
   build: run it in the quiet window beside the soaks' set-up, never during
   a soak.

   ```sh
   scripts/release/qualify-agent-patch.sh --quiet-host --base-url "$BASE" \
     --qualified-digest QUALIFIED_DIGEST --record docs/qualification/DATE-v0.4.1-agent-patch.md
   ```

   With the candidate's `relish` it runs the manual's seven commands with
   `-o json`: `init`, `apply` of a one-line change that makes Bun log a
   marker unique to the run, `test` with one filter (`data.ok` true),
   `build`, `try` (ready, and the throwaway node's journal has the
   marker), `diff` and `destroy` (the cluster's home and VMs gone). On
   macOS `patch build` makes a Lima build VM named `reliaburger-test`, the
   shared development VM's name, so the lane gives it a `LIMA_HOME` of its
   own and deletes it afterwards. `--stop-after apply` tries the lane out
   without the build.

4. **Soak it (V02)** on Apple silicon, in two tiers
   ([plan](plans/2026-09-25-v02-sustained.md), D3). When
   [`freeze-check`](#code-freeze) passes, the matching nightly has already
   run this step's tiers on the candidate's code: copy its records and go to
   step 6. A patch release runs the fast tiers; the job final is for the
   [full gate](#a-gate-scaled-to-the-release). Build and sign the soak
   bun first (D2). After each round of fixes, run the fast tier: every fault
   kind and every special on the compressed schedule, in about an hour.

   ```sh
   scripts/release/qualify-sustained.sh --tier fast \
     --base-url https://github.com/reliaburger/reliaburger/releases/download/staging-v0.1.0-RUN_ID-ATTEMPT \
     --qualified-digest QUALIFIED_DIGEST --soak-bun /path/to/bun-v0.1.0-soak.1
   ```

   The final tier is 8 hours of faults on the full schedule, then a quiet
   tail of 2 hours 15 minutes (about 10½ hours in all), which catches slow
   accumulation. The
   release gate runs it once, as the job final below
   (`qualify-jobs-sustained.sh --tier final`): that's the same soak with the
   job campaign and a node fault added to each cycle, so it checks
   everything the V02 final does, plus the jobs. All the final soaks fit in
   one slot of about 10 hours that way (maintainer decision, 17 October 2026,
   [#991](https://github.com/reliaburger/reliaburger/issues/991)).
   `qualify-sustained.sh --tier final` still runs the V02 final on its own,
   for example to separate a job problem from a cluster one, but it isn't a
   release step.

   The record's second paragraph states the verdict. A fast run can only say
   "fast tier: clean", and a run without a tier is a diagnostic that says
   nothing about either gate. Only a clean, complete final-tier run, 8 hours
   of faults on the full schedule and its quiet tail, says a gate passes: "the V02 soak gate passes" for
   `qualify-sustained.sh --tier final`, "the release gate's final soak
   passes" only for the job final, whose job controller ran the target load
   and whose node faults all completed. Complete means the record's execution
   inventory has nothing missing
   ([#1061](https://github.com/reliaburger/reliaburger/issues/1061)): every
   upgrade walk the schedule owes (to the soak build, back and settled), every
   fault kind and node fault injected and settled, every special (quorum loss
   with quorum back), every catalogue pulse (one that left a `relish test`
   report counts, passed or failed: a failed pulse is a failure, shown
   beside the count, not missing coverage,
   [#2889](https://github.com/reliaburger/reliaburger/issues/2889)) and offline export, the app
   workloads settled at the baseline, the quiet tail with nothing injected,
   walked or stopped in it, the job campaign drained after it, and the `candidate.json` bytes this run downloaded hashing to
   `--qualified-digest`. The checker counts these from the run's events and
   kept bytes against the 8-hour full schedule, whatever the metadata says, so
   relabelling a shorter run can't promote it. A final tier refuses to start
   without `--soak-bun` or `--qualified-digest`, or with `--home`, since it
   could only end incomplete. Fast and custom runs show their inventory too,
   recorded but not gated.

   Every fault and node choice (which node, how long, after how many
   seconds) comes from one seed, and each is logged as a `choice` event
   ([#1062](https://github.com/reliaburger/reliaburger/issues/1062)). The
   record names the seed; `--seed N` repeats a run's choices in the same
   order, and `--resume` carries on with the run's own seed. The record also
   lists what each fault was seen to do (Bun's pid before and after a kill,
   Lima's status after a power-off, the netem qdisc, free bytes or I/O limits
   a node fault left), and how long each leak checker (`leak-rss`,
   `leak-fd`) could judge each node: a restart, kill or upgrade exec starts
   its warm-up again, and the fault schedule restarts every node's Bun more
   often than `leak-rss`'s hour-long warm-up. So a final ends with a quiet
   tail: 2 hours 15 minutes after the last cycle with no faults, walks or
   specials, while the apps and jobs keep running and the checks carry on.
   That's an hour to arm `leak-rss`, an hour of comparison samples, and 15
   minutes for the sampling: the last cycle's graceful stop comes after its
   heavy sample, so a new Bun is first seen up to five minutes into the tail,
   and each heavy observe delays the next by its own run time. A final fails
   unless both checkers were armed for at least 60 minutes on every node,
   with one unbroken window of at least 30 (maintainer decision, 20 October
   2026, [#1062](https://github.com/reliaburger/reliaburger/issues/1062)).
   Fast and custom runs record their exposure without gating on it. Before
   the tail starts, the harness spreads the apps back out
   ([#3223](https://github.com/reliaburger/reliaburger/issues/3223)).
   Nothing moves a replica back when a node returns, so the faults can leave
   most apps on one node: the 0.4.1 rehearsal's whole-cluster stop and start
   left 33, 13 and 15 replicas on nodes 1 to 3, and node 1's 2 GiB VM held
   the 85% memory alert for the whole tail. `soak_rebalance.py` plans moves
   from the council's placements that bring every node down to
   ceil(movable / 3) plus the replicas it holds that can't move: apps with a
   managed volume, apps with a replica on every node (daemons among them)
   and apps the scheduler is busy with. The harness runs them with `relish
   move`, one at a time, each waited for, in a fault window, then settles
   the cluster. A refused or failed move is logged as a
   `quiet-rebalance:move` event and skipped, the whole step stops after 20
   minutes, and the tail's checks judge whatever spread it reached. A move
   that ends `recovery-required` is logged and left for a person to resolve
   with `relish move resolve`; the harness never resolves or retries it. If
   the cluster doesn't settle within 10 minutes of the moves, that's a
   finding on probation, not a settle failure: a failure of class
   `probation`, a `quiet-rebalance:settle` event and a clause in the record's
   line, and the tail starts anyway (maintainer decision, 25 December 2026).
   The record's leak-checker section says what moved, what was left for a
   person and whether the cluster settled
   (`quiet-rebalance/` in the evidence keeps each round's plan). Each
   heavy check also reports Bun's anonymous and file-backed RSS
   (`rss_anon_kb`, `rss_file_kb` in the record's resource trends), so heap
   growth isn't mistaken for mapped files
   ([#1417](https://github.com/reliaburger/reliaburger/issues/1417)). It
   also breaks Bun's memory down by kind with one `awk` pass over
   `/proc/PID/smaps` (`sustained/bun-memory.awk`): smaps_rollup's RSS,
   anonymous, private dirty and swap figures, the thread count, the main
   heap, glibc thread arenas (RSS and how many 64 MiB arena heaps), thread
   stacks, other anonymous memory, file-backed memory and the five
   anonymous mappings with the most RSS. An arena heap is a read-write
   anonymous mapping that starts on a 64 MiB boundary and is either 64 MiB
   long or followed directly by a `---p` reserve ending on the next
   boundary, since 64-bit glibc reserves each arena heap as 64 MiB aligned
   to 64 MiB. The part in use may come as several contiguous read-write
   mappings (the 26.04 guests' kernel 7.0 splits off the first 2 MiB), and
   such a run counts as one arena heap under the same rule
   ([#2890](https://github.com/reliaburger/reliaburger/issues/2890)). A thread stack is `[stack]`, or a read-write anonymous mapping
   directly after a `---p` guard of 64 KiB or less that doesn't end on a
   64 MiB boundary. Each sample is a line per node in `memory.jsonl` in the
   evidence directory, and the record's "Bun memory by kind" section tables
   each node hourly and says which kind grew most after the first hour.
   It's evidence only: `leak-rss` still judges VmRSS. Each node's line
   there also gives its RSS slope over the last six hours (least squares,
   MiB an hour), recorded but not gated. Outside a final, `leak-rss` takes
   its warm sample at the first heavy check where the node's log and
   metrics stores are each 90% of the soak's 8 MiB `max_storage_mb`, never
   before the hour and at six hours at the latest, because Bun's malloc
   grows with those stores and a slowly filled store made the hour too early
   a baseline (the 0.2.7 memory run). A final keeps the hour, so the quiet
   tail still arms it. The record's exposure section says when each node's
   warm sample was taken
   ([#1417](https://github.com/reliaburger/reliaburger/issues/1417)). The
   nodes export logs and metrics to `soak-export` on their own disks; once a
   metrics export's source has been gone for 30 minutes, and the checker has
   seen it at the destination, the harness deletes it
   (`soak_export_retention.py`). Without that the export grew by about
   600 MiB a node in a day run
   ([#1418](https://github.com/reliaburger/reliaburger/issues/1418)). A product fix
   found during the final run means a new candidate, a fresh fast run and
   then a fresh final run. `--resume --evidence DIR` continues an interrupted
   run with its original tier. The [0.1.0 release closure
   record](qualification/2026-09-27-v0.1.0-release-closure.md) shows what these
   runs found for 0.1.0, candidate by candidate, and the PR that fixed each
   failure.

   The [job-soak extension plan](plans/archive/2026-10-10-plan-release-job-soak.md)
   runs fresh-container, shared-container and native host work alongside these
   apps and faults. Accounting, independent effects, heartbeat/progress, exact
   owner inventory, fault coverage and positive cleanup affect the verdict.
   A six-run campaign uses a 2/3/3 per-node command budget, with separate finite
   cron/hooks/publication fixtures. It opts the disposable nodes into mixed
   runtime and allowlists a host BusyBox copy from the pinned container image.
   The verifier binds each private VM address on TCP 8189 with a separate token.
   Drain begins once the last cycle, its special and any quiet tail are over
   (#1338); tier and recovery budgets stay unchanged. Missing support or incomplete coverage fails instead of skipping
   a mode. Each mode needs a run active on the node as each gated kind of
   fault strikes it, so the harness holds every power-off, Bun kill and node
   fault for up to 90 seconds (`OVERLAP_WAIT_SECS` in `job_soak.py`) until a
   run of every mode is active on that node. Whether one is running at the
   instant of the fault is chance, and 0.3.0 candidate 4's fast tier failed
   on it with nothing wrong in the product
   ([#2105](https://github.com/reliaburger/reliaburger/issues/2105)). A wait
   that runs out is a `job-overlap` event, and the fault goes ahead. The day
   tier deploys once, so it applies the job fixtures again every hour, at the
   workloads' unchanged generations: no app rolls, and every deploy hook and
   `after` job runs again while the controller watches
   ([#1935](https://github.com/reliaburger/reliaburger/issues/1935)).
   A local smoke check is not staged fast/final acceptance, and global
   storage bounds remain #668.

   **The 0.2.0 job gate (decision D18-C).** A release that claims sustained
   job throughput also needs the job qualification: #668's list on at least
   three nodes, at 1,158 accepted successes a second or more (the rate of
   100 million a day) plus headroom, with concurrent apps, several resource
   profiles, worker and leader loss, delayed messages and disk faults. The
   final tier runs 8 hours of faults and a 2¼-hour quiet tail on the 3-node
   quickstart cluster, with every fault
   and at the default 1,390 a second, and it is the release gate's only final
   soak ([#991](https://github.com/reliaburger/reliaburger/issues/991),
   above). `qualify-jobs-sustained.sh` runs it through the same soak,
   with the job campaign at the target load and a node-level fault in every
   cycle (inter-node delay, a full disk, slow fsync). Faults stayed node-level in
   0.2.0 (D19-B): nothing targeted an individual job until 0.4.0's job faults
   (above). While slow fsync caps a
   node's writes at 20 IOPS, that node's agent-loop turns over the 1 s budget
   are recorded as info, not failures: a turn that journals there is slow by
   construction (#972). Every other node's turns, and that node's once the
   window closes, still fail the tier. Once the throttle is lifted, and
   before the settle's checks judge that node's RSS, the harness sends its
   Bun `SIGUSR2`: Bun prints `malloc_stats()` to its journal and calls
   `malloc_trim(0)`, so `leak-rss` reads the memory Bun holds, not the
   pages glibc kept from the queues that filled behind the stalled disk
   ([#2946](https://github.com/reliaburger/reliaburger/issues/2946)). The
   report goes in `malloc/after-node-slow-fsync-N/` and a `malloc.jsonl`
   row, which the record tables beside any day-tier points, and the
   record's deviations say the harness trims after each hold. Nothing stops,
   so no failure is excused, and a Bun that doesn't catch `SIGUSR2` (its
   `SigCgt` mask says) isn't sent it. A point that fails any other way is a
   `harness-error` event, since `leak-rss` then judged an untrimmed node.
   The soak VMs use Lima's default gRPC port forwarder, the one quickstart
   users run; the harness unsets `LIMA_SSH_PORT_FORWARDER` so a caller's
   shell can't switch it. 0.2.0's soaks forwarded over SSH instead, because
   Lima 2.1's gRPC forwarder leaked a guest-agent socket per forwarded
   connection ([lima-vm/lima#5210](https://github.com/lima-vm/lima/issues/5210))
   and at the job tier's API rate the API node's guest agent grew to 1 GiB in
   six hours, until the kernel killed Bun
   ([#982](https://github.com/reliaburger/reliaburger/issues/982)). The
   quickstart pins Lima 2.2.1, which fixes the leak
   ([#983](https://github.com/reliaburger/reliaburger/issues/983)).

   ```sh
   # About an hour, compressed: every fault kind, every node, every special.
   scripts/release/qualify-jobs-sustained.sh --tier fast \
     --base-url https://github.com/reliaburger/reliaburger/releases/download/staging-v0.2.0-RUN_ID-ATTEMPT \
     --qualified-digest QUALIFIED_DIGEST
   # 8 hours of faults on the full schedule, then a 2¼-hour quiet tail, on the
   # final candidate: the one final soak.
   scripts/release/qualify-jobs-sustained.sh --tier final \
     --base-url https://github.com/reliaburger/reliaburger/releases/download/staging-v0.2.0-RUN_ID-ATTEMPT \
     --qualified-digest QUALIFIED_DIGEST --soak-bun /path/to/bun-v0.2.0-soak.1 \
     --record docs/qualification/DATE-job-qualification.md
   ```

   0.2.3 adds a day tier for its headline record
   ([#1032](https://github.com/reliaburger/reliaburger/issues/1032)), outside
   the gate. From 0.2.4 it runs after the tag, with the other performance
   records (step 9, [#1363](https://github.com/reliaburger/reliaburger/issues/1363));
   the command is here because it shares this step's flags: 24 hours of host jobs with no faults, walks or specials, then the
   drain. It needs the bench host to itself for the whole day and about half
   an hour more for setup, the baseline and the drain. Before configuring the
   nodes it resizes each quickstart VM, one at a time, from 2 vCPU / 2 GiB to
   4 vCPU / 6 GiB, the size the 0.2.3 scale-out record measured. Host jobs
   run that record's binary too, Ubuntu's `busybox-static`, downloaded from
   Ubuntu's archive and checked against pinned SHA-256s, instead of the
   image's BusyBox, which costs twice as much per process. The record lists
   both as deviations.

   It also carries two diagnostics for Bun's memory
   ([#1417](https://github.com/reliaburger/reliaburger/issues/1417)), listed
   as deviations too. At hours 6, 12, 18 and 24 it installs gdb in each
   guest and, one node at a time, attaches it to Bun to call glibc's
   `malloc_stats()` and `malloc_trim(0)`, with Bun's RSS and heap and arena
   split read just before and about 5 s after
   (`sustained/malloc-point.sh`, `malloc.jsonl`). Each point waits for every
   node's `leak-rss` warm sample, for at most 30 minutes, so a trim never
   lowers a baseline. The attach stops Bun's threads briefly, so the record
   puts a failure first seen inside an attach window, or up to 180 s after
   it, down to the attach and doesn't count it; the checks themselves don't
   change. And it runs a log-store A/B: `soak-quiet`
   (`sustained/soak-workloads-day.toml`) logs about 8 lines a second on
   node 3 and nothing queries it, while node 2's writer is tailed at every
   check. `relish logs` fans out to every node, so the day tier tails the
   writer and the Redis client (pinned to node 1 by a `soak-logs` label)
   through `/v1/logs/entries` on the node that holds their lines. The
   record tables each node's log store size and Parquet file count beside
   its RSS.

   Every tier disables Ubuntu's `apt-daily` and `apt-daily-upgrade` timers
   and `unattended-upgrades` in the guests before it configures them, and
   refuses to start unless each guest shows them inactive: in the first
   0.2.8 memory run the daily unattended upgrade restarted Bun on all three
   nodes at hour 16.7. It only asks the services to stop
   (`systemctl stop --no-block`), because stopping `unattended-upgrades`
   waits for an upgrade in progress, and never kills one. It then waits up
   to 30 minutes for every unit to be inactive, failed or unknown (an
   `activating` oneshot is an upgrade still running) twice: straight after
   the stop, before any VM restart or apt of its own, and again before the
   baseline. It judges only the units' own lines, records how long it
   waited, and fails at the deadline.

   ```sh
   scripts/release/qualify-jobs-sustained.sh --tier day \
     --base-url https://github.com/reliaburger/reliaburger/releases/download/staging-v0.2.3-RUN_ID-ATTEMPT \
     --qualified-digest QUALIFIED_DIGEST \
     --record docs/qualification/DATE-day-run.md
   ```

   Its `--target-rate` is host-job successes a second: 23,149 (2 billion a
   day) by default, and no lower than 11,575 (a billion). The record fails if
   host jobs average less, if a node takes more than 20% over its fair share,
   if the last full hour runs more than 10% slower than the first, or on any
   soak check; it lists every node's total and every hour's rate.

   `--target-rate` raises the rate above the default 1,390 a second (the
   floor plus 20%); `--plan` prints the schedule without touching anything,
   including the job controller's `job-runs` line: how many runs it expects,
   the most it holds at once and its limit of 256. The controller holds a run
   from admission until an hour after it drains (the candidate's retention),
   and a soak whose load wouldn't fit refuses to start
   ([#989](https://github.com/reliaburger/reliaburger/issues/989)).
   The record fails if any job runtime misses a fault kind, loses or
   double-counts an accepted outcome, or averages less than the target rate.
   Beside it, `DATE-job-qualification.jobs.json` holds the accepted rates,
   per-runtime retry causes and the September plan's measurements: wall time
   of a 1,048,576-task array, p99 start lag, Raft entries a second and run
   state, Bun memory and CPU, executor overhead, task-array storage per
   million tasks and retained logs. Those are recorded in every run and never
   gate it. A soak compares three of them with restated targets
   (maintainer decision, 15 October 2026,
   [#668](https://github.com/reliaburger/reliaburger/issues/668)), since the
   plan's were for one batch on a quiet cluster: task-array storage at most
   64 MiB per million accepted tasks; each Bun process's steady-state RSS
   (the median of its samples once it has been seen for 10 minutes, a process
   being its boot, pid and image) at most 512 MiB on node 1, which serves the
   API, and 384 MiB on the others, with the peak beside it; and Raft entries a
   second for all cluster writes, recorded without a target because the batch
   target counts only task-array writes. The gated memory checks are
   unchanged. Commit both files. Bounded job storage
   ([#678](https://github.com/reliaburger/reliaburger/issues/678)) has to
   pass before the final run: until it does, a full disk stops a worker
   taking grants and fails the run.

   After the tag ([step 9](#staging-a-candidate)), re-record the published
   throughput table on the release with `relish bench --scenario … --report FILE` on the same rig, and
   compare it with the committed reports
   (`relish bench --scenario jobs-host-processes --compare docs/qualification/…/r1-jobs-host-processes.json`);
   `--compare` fails on a drop larger than `--tolerance` (10% by default).

   Soak features bring their own workloads, hooks and checks without
   changing the soak's core files (soak coverage plan,
   [#2646](https://github.com/reliaburger/reliaburger/issues/2646), chunk 0). A feature NAME is
   any of `scripts/release/sustained/features/NAME.toml` (apps, namespaces
   and policies, applied after `soak-workloads.toml` at every generation),
   `NAME.sh` beside it (hooks for node configuration, the setup's expected
   instances, a slot at the end of each cycle, each settle and heavy check,
   and the end of the run; [`feature-layer.sh`](../scripts/release/sustained/feature-layer.sh)
   lists them) and `scripts/release/soak_features/NAME.py` (findings at each
   check, execution inventory items, and rows for the record's "Feature
   coverage (gated)" section). Every tier but the day runs them, `--plan`
   names them and their cycle slots, and the metadata lists them
   (`features`). A feature's failing finding or FAIL row fails the tier like
   any other check, and its inventory items gate the final. In 0.4.0's gate
   a new check can be on probation (`PROBATION = True` in its module,
   maintainer decision, 5 December 2026): its failures are recorded and the
   feature stays Beta, but the release doesn't fail. That holds at setup
   too. A feature on probation whose `configure`, `want` or `applied` hook
   fails is dropped, not fatal: the harness records a failure of class
   `probation` (`feature-NAME`), lists the feature in the metadata's
   `dropped_features` with the stage and the reason, and runs none of its
   hooks again. The core's applies leave its TOML out. Once the cluster
   runs, its `finish` hook runs and then `feature_NAME_teardown`, which
   deletes the apps and jobs it applied, so a half-deployed app doesn't fail
   the soak's own checks. The record gives the feature one row, "feature
   dropped at setup: REASON", as FAIL (probation); its inventory items show
   as `MISSING (probation)`, and its findings aren't evaluated. A feature
   that isn't on probation still stops the setup.
   `--skip-features NAME[,NAME...]` (or `SOAK_SKIP_FEATURES`; the option
   wins, and `qualify-jobs-sustained.sh` passes it through) leaves features
   out of a run before anything else happens: none of their hooks,
   manifests or plan lines run, and `--plan` prints `plan: skipped features
   NAME (by request)`. Use it only when a known product bug would wreck the
   run, as [#2693](https://github.com/reliaburger/reliaburger/issues/2693)
   does to the kitchen feature on 0.3.5. The metadata lists them in
   `skipped_features`, the record's feature section names them, and the
   execution inventory shows each as `feature:NAME` `MISSING (skipped)`: a
   fast tier records it, a final tier fails on it. A resumed run skips what
   it skipped when it started. Each feature's cycle slot has a budget:
   180 s on the compressed schedule and 600 s on the full one, unless its
   hooks define `feature_NAME_budget INDEX` (capacity's autoscaling cycle
   takes 600 s, kitchen's roll 360 s). Hooks bound their waits by it and
   record when they gave up; the harness writes a `slot:feature-NAME` event
   with the slot's length, and the record's "Faults and slots" table counts
   one past its budget, plus a minute's grace, as `overrun`.
   `scripts/release/test_soak_admission_budget.py` keeps every soak app's
   memory request, a rolling surge of all of them and the job campaign's
   target-load executors inside a 2 GiB quickstart node's 1,438 MiB
   admission budget: a rolling replacement that doesn't fit rolls back
   rather than making job work yield, as the 6 December 2026 fast tier
   found. A new feature app that breaks the sum needs a smaller request (a
   range like `4Mi-16Mi` admits the lower number) or a smaller job load.
   The leak checker counts a sidecar's runc
   container (`INSTANCE__sidecar-NAME`) as its live instance's. The record's Data
   section also gives each node's lowest `MemAvailable` outside fault
   windows, recorded and not gated; if a fast tier shows less than 384 MiB
   on any node, cut or merge feature workloads before the final, since the
   gate tests the VM size users get.

   The `kitchen` feature (chunk A1) runs `soak-kitchen` and `soak-pantry`,
   one of each per node, from one template. Each node's `node.toml` allows
   the host path `/srv/soak-kitchen` and the knobs `CAP_IPC_OWNER`,
   `net.core.somaxconn` and `/dev/fuse`. At the end of every cycle,
   outside fault windows, the kitchen rolls a generation of its own
   (inventory item `feature:kitchen:roll`, owed once a cycle). At each heavy
   check it reads every instance through its node's own `/v1/exec`
   (`relish exec` would run every read on one node, #2682) and each
   node's journals on the host path. Its rows, on probation in 0.4.0: Sidecars
   (helper beside every instance, never restarted while its app runs, and
   Bun restarts spanned), Stop signals and pre-stop (every rolled instance
   logged `PRESTOP`, `SIGNAL USR1` and `EXIT` within its 10 s grace),
   Runtime knobs (all three in every read, at least one read after a
   restart), Templates (every apply succeeded and every instance runs its
   generation), Init containers and Host-path volumes. The last two stay
   Beta until #2293 and #2644 land.

   The `health` feature (#634, on probation in 0.4.0) runs three small
   apps on every node: `soak-health-cache` (Redis with a `tcp` check),
   `soak-health-db` (a slow starter that listens 20 s after it starts, with
   an `exec` check and `startup_timeout = 120`) and `soak-health-flip` (an
   HTTP check on a file). Each cycle's slot, outside fault windows, removes
   the file in one node's `soak-health-flip` through that node's
   `/v1/exec`, waits for it to go `unhealthy` and for every node's
   `/v1/resolve` to stop routing to it, puts the file back and waits for it
   to return; its restart count must not move (inventory item
   `feature:health:flip`, owed every other cycle). Settle and heavy checks
   fail on a `soak-health-db` given up or still starting past its window,
   and on more than one probe process in it (a leaked exec probe). Rows:
   Health lifecycle (withdrawn and restored without a restart, no route to
   a not-ready instance), Exec health checks and TCP health checks.

   The `front_address` feature (#2109, on probation in 0.4.0) declares
   `soak-front` at setup on the VMs' own segment and waits for a holder
   that answers. Each cycle's slot moves it: on even cycles with `relish
   addresses move`, on odd ones by a SIGKILL of the holder's Bun inside a
   fault window the soak settles (inventory items
   `feature:front_address:move` and `feature:front_address:kill`, each owed
   on half the cycles that try it). A guest that doesn't hold the address
   sends it a plain HTTP request every 250 ms for 40 s throughout, and the
   longest gap between answers must be at most 10 s after a move by hand
   and 15 s after a kill, with one node holding it after. Settle and heavy
   checks fail on no holder or another device answering outside fault
   windows, and on two nodes with the address on an interface at any time
   (the three nodes are read at once, and two holders are read again 2 s
   later before they count). The product's own `relish wtf` findings about
   `address.soak-front` are taken out of the report the soak gates on and
   judged by the lane (`WTF_RESOURCES`), so on probation they're warnings,
   and the kill's settle times out on probation too. Rows: Failover ingress
   address (moves; one holder, never two).

   The `capacity` feature (namespace quotas and autoscaling, on probation
   in 0.4.0) runs two probes in each cycle's slot. The quota probe applies
   `soak-quota-over`, three replicas into `soak-quota`'s room for two, and
   expects it accepted, blocked and never placed, with `soak-quota-fits`
   running, then deletes it (a blocked app left in place would fail the
   tier through `relish wtf`'s `quota-blocked` warning). The autoscale
   episode, every cycle of a full schedule and every other one of a
   compressed one, has `soak-autoscale` spin for 240 s and expects it at
   two replicas within 300 s of the spin's start, back at one within 900 s
   of its end, within 1–3 and without a rise after a fall. Every settle and
   heavy check also fails on an over-quota instance, the in-quota app not
   running, or the autoscaled app above one with no load (the last two only
   outside fault windows). A final owes four of each probe; fast tiers
   owe one episode and two quota probes. An episode takes about seven
   minutes of the slot.

   The `observe` feature (chunk F, on probation in 0.4.0) checks what the
   soak already does rather than adding workloads. At every heavy check
   each live node's `/v1/images` must list every digest-pinned upstream
   image the soak applies under `cache/<registry>/…`, with `linux/amd64`
   and `linux/arm64`. At up to six settle and heavy checks after each fault
   slot, `relish events -o json` must hold the event that slot left: a
   chaos fault's `fault` event for its app and fault type, a deploy-kill's
   `deploy` event for `soak-identity`, and, since nothing names a Bun kill
   or a power-off, every member answering. Every node's `[alerts]
   destinations` posts HMAC-signed to `soak_alert_receiver.py`, a systemd
   unit on each guest's private address (TCP 8190, the node's own first),
   and the job `soak-observe-fail` fails every 15 minutes: every delivery
   must verify, every failed run must reach a receiver as `job_run_failed`
   within 300 s of its end (a run that ended within 2 minutes of a fault
   window is excused, since a new leader doesn't announce older runs), and
   every firing metric alert must have its resolve by the end. The last
   heavy check waits up to 5 minutes for those resolves once the drain has
   stopped the load, and the job campaign disables the fixture with its own
   cron fixtures (`FEATURE_FIXTURES` in `job_soak.py`).

   The secrets feature (`features/secrets.*`, `soak_features/secrets.py`)
   runs `soak-secret` on every node, with an `ENC[AGE:...]` value and a
   `PROVIDER[soak:value]` reference that a provider script on each node
   answers, and `soak-secret-ns` in a namespace with its own key. Every
   heavy check reads the digest of each instance's values through that
   node's own `/v1/exec`; each cycle slot gives the values new plaintexts
   and rolls the apps, which must show them within 300 s; one slot a tier
   (cycle 1 compressed, 3 on the full schedule) rotates both keys,
   finalises too early, re-seals and finalises; and one (cycle 0 or 2)
   checks that neither namespace decrypts the other's value and that a
   read-only token, or a deployer token for another namespace, can't exec.
   The catalogue pulse runs the `secrets-config` group too. The plaintexts
   stay in the isolated home, and at the end the harness looks for each one
   in every evidence file and each node's Bun journal. The record's Feature
   coverage rows give the reads, the updates, the isolation checks, the
   rotations and the provider reads after a reboot; all are on probation in
   0.4.0.

   The `ingress` feature (chunk D) adds `soak-ws` (podinfo, a WebSocket
   route) and `soak-bluegreen` (busybox, blue-green, both replicas on node
   3 by the node label `soak-bluegreen`), applied from their own manifests
   so the soak's applies never roll them. `soak_ingress_probe.py` runs on
   the host from the setup to the end, through the ingress forward: a
   WebSocket echo every second, a blue-green poll every second (every
   200 ms during a switch) and podinfo's `/chunked/5` every two minutes,
   with its files in `ingress/` in the evidence. Each cycle slot rolls
   `soak-ws` and switches `soak-bluegreen` (forward on even cycles,
   `relish rollback` on odd ones, a green that fails its health check on
   cycle 2). Outside fault windows the record wants every echo right, every
   close during a roll a 1001 with a reconnect within 10 s, no other drop,
   every stream whole and unbuffered, no failed request and no old version
   after a switch, and the bad green never answering; a final owes 4 rolls
   and 4 switches, a fast tier 1. A probe whose harness was killed stops
   itself within a second of the harness's PID going.

   The `network` feature (chunk B, on probation) runs probes that log a
   line every 5 s, read at each heavy check: a caller `allow_from` lets
   into another namespace and one it doesn't, on every node; an egress
   probe that dials its own listed and unlisted ports and an outside
   address; and an mTLS pair, `soak-mtls-a` and `soak-mtls-b`, that use
   only their workload identity files. The record's Feature coverage rows
   fail on an allowed path down for more than 60 s outside fault windows,
   on any refused path that connects (faults included), on the allowed
   caller missing a node, on too few refusals or exchanges (one every 20 s
   of the run) and on fewer certificate renewals under live mTLS than one
   an hour. The catalogue pulse runs the `firewall` group of `relish test`
   too.

   From 0.4.0 every tier with cycles also runs one of Smoker's node and
   disk faults a cycle, after the chaos slot and in turn: `relish fault
   disk-io` on `soak-writer` at 1 Mbit/s, `node-pressure` (40% of the CPUs,
   memory use up to 70%), `node-drain` and `node-kill`, each on a follower,
   held for the schedule's fault hold, cleared by id and settled like any
   other fault. The compressed schedule's four cycles and the final's eight
   reach all four (`fault:smoker-*` in the inventory). Each records what it
   did as an `effect:` event: the throttled `io.max`, the pressure helper's
   cgroup, the killed node seen as anything but `alive`, and no new instance
   placed on the drained node. The jobs tiers add a job fault after each
   node fault, a kill of two running attempts of a long work run and a
   30-second pause in turn (`fault:job-*`). A run that has finished its
   commands by the time the fault lands (Bun answers `no running
   instances`) is passed over for another, up to three tries; any other
   refusal fails the fault. The controller then reads every
   result of the run it hit and checks each task finished exactly once, from
   one grant, and that a kill was followed by a retry. The record's Jobs
   section counts the job faults and the retries after them. The node gets
   `saturate_capacity` and the pressure limits in `node.toml`, a deviation
   the record lists. In 0.4.0's gate all of this is on probation
   (`NEW_FAULTS_ON_PROBATION` in `sustained_check.py`): a missing item, an
   effect not seen or a job-fault accounting problem is recorded, a failure
   of class `probation`, and fails nothing. The settle after each fault and
   the soak's own data checks are not on probation.

   The `rotation` feature (chunk G, on probation) adds no workloads. Once a
   tier it rotates the workload JWT signing key (cycle 0), the Workload CA
   and the Node CA (cycles 1 and 2 compressed, 2 and 1 on the full
   schedule), each on the council leader with the root CA backup and
   identity the quickstart printed. It polls the Node CA's finalise in the
   slot (60 s compressed, 180 s full) and then at each heavy check outside
   a window; a final finalises the Workload CA once its hour is up (cycle 3
   or the first heavy check after) and sees the old JWT key retired 75
   minutes after its rotation. Each heavy check reads every node's served
   API certificate and the Node CA beside it, each `soak-mtls` instance's
   certificate, `ca.pem` and tokens (verified against that node's JWKS with
   OpenSSL), every node's JWKS, and presents an API token from before the
   JWT rotation to every node; everything lands in
   `rotation/observations.log`, and the tokens stay in the isolated home.
   The rows fail when the Node CA isn't finalised within 20 minutes with
   all three nodes on one new CA, when a leaf issued after a rotation (its
   `notBefore` plus the five-minute backdate) comes from the retiring CA,
   when anything names the retiring CA after a finalise, on any TLS failure
   or a mTLS outage over 60 s outside windows during a rotation, when the
   audit log lacks a step, when the JWKS doesn't serve both keys in the
   overlap or still serves the old one after it, when a token doesn't verify
   or a new one carries the old key, and when the old token is refused
   while valid or accepted after the retirement. A final owes all six
   inventory items (`rotate-jwt`, `rotate-node`, `finalise-node`,
   `rotate-workload`, `finalise-workload`, `retire-jwt`); a fast tier the
   first four.

   0.4.1's gate adds three features (soak coverage plan chunks M, N and O),
   all on probation in their first gate (question 11 of the
   [0.4.1 plan](plans/archive/2026-12-06-plan-0.4.1.md)). Two of them run a server
   on the Mac that the guests reach as `host.lima.internal`, Lima's name for
   the host. Each runs under
   [`soak_host_service.py`](../scripts/release/soak_host_service.py), which
   stops it (SIGTERM to its process group, SIGKILL after 10 s) when the
   feature's finish hook asks, when the harness's PID goes, or after the
   run's length plus six hours, so a killed harness can't leave one behind.
   Both listen on loopback ports only, chosen once and kept in the metadata
   so a resumed run serves the same address.

   The `gitops` feature (chunk M) runs `git daemon` with one repository in
   `gitops/` in the evidence, and points the cluster at
   `git://host.lima.internal:PORT/soak.git` with `relish gitops set`,
   polling every 15 s. The repository declares the namespace `soak-gitops`
   and two busybox apps. Each cycle slot commits the next step (a changed
   env on `soak-git-a`), cycles 2, 5 … delete `soak-git-b` and the next
   puts it back, and cycles 1, 4, 7 commit an app with a `script` and no
   signature, which the cluster must refuse while it keeps running the
   commit before, then revert it. Every commit must be running (applied,
   the spec at its step, ready instances, the deleted app gone from every
   node) within 120 s of the push. A final owes 4 commits, 2 deletions and
   2 refusals (inventory items `feature:gitops:commit`, `delete`,
   `unsigned`); a fast tier one of each.

   The `s3` feature (chunk N) runs SeaweedFS (`weed mini`, the pinned build
   `make test-s3` uses; `scripts/test-s3.sh --fetch-weed` fetches it) with
   one bucket, `soak-export`, and keys made for the run. Node 1 exports its
   logs to `s3://soak-export/logs` instead of the soak's directory, its Bun
   given the server's address and keys by a systemd drop-in, and a marker
   (`/var/lib/reliaburger/soak-export/logs.elsewhere`) takes node 1's logs
   out of the core's export check, which this feature then makes against
   the bucket: every Parquet file that leaves node 1's store must be in the
   bucket, byte for byte, read back and hashed. Each cycle slot runs
   `relish logs-search` over the bucket from the Mac (`feature:s3:search`,
   4 in a final, 1 in a fast tier). The server's data stays in `s3/data`
   in the evidence until the finish removes it.

   The `controller` feature (chunk O) runs
   `soak-controller`, a host `script` app
   ([`soak_controller.py`](../scripts/release/soak_controller.py), so each
   node's allowlist gains `/bin/sh`) with a deployer token scoped to
   `soak-ctl`. It follows the event stream and keeps `soak-owned`, which it
   applies with `owner = "soak-controller"`, at the count the harness
   writes to every node each cycle (2, 1, 2 …); the cluster must run that
   count, owned by the controller, within 120 s. Cycles 0, 3 and 6 apply
   `soak-owned` without its owner, which the cluster must skip, and the
   controller's event stream must be open again within 120 s of every
   leader kill (read from its own log, pulled from every node at each
   check). A final owes 4 counts and 2 skipped applies
   (`feature:controller:scale`, `owner`).

   0.4.2's gate adds four features for "When a node dies" (the
   [0.4.2 plan](https://github.com/reliaburger/reliaburger/blob/main/docs/plans/2026-12-11-plan-0.4.2.md)'s group 8 and "What 0.4.2
   adds to the gate"), all on probation in their first gate. Each checks
   that the candidate has its feature and, if it doesn't, is dropped at
   setup on probation with the reason (`the candidate has no standby
   copies (0.4.2 group 3)` and so on), so the lanes run on any candidate
   and judge only what it has. Their shared pieces are
   [`sustained/node-loss.sh`](../scripts/release/sustained/node-loss.sh)
   and [`node_loss.py`](../scripts/release/node_loss.py). Standby copies and
   snapshots need Btrfs, and the quickstart's guests keep volumes on ext4,
   so nodes 1 and 3 get a 4 GiB Btrfs loop file mounted before Bun starts
   and `[storage] volumes` on it (a deviation the record lists); node 2
   keeps ext4 for `soak-writer`. Their apps are applied from the lanes' own
   manifests once the cluster runs, not from `features/NAME.toml`, so the
   core's applies never meet syntax an older candidate refuses.

   The `standby` feature (#2114) runs `soak-standby` on a node labelled
   `soak-standby` (1 or 3), a busybox writer that appends a ledger line a
   second to its volume, `SEQ BOOT RUN EPOCH`: the node's boot id, a nonce
   drawn at each start, and the time, with `max_loss = "2m"`. Every settle
   and heavy check samples its `standby` in `/v1/diagnostics/apps` and
   `standby_stale` in the home's `/v1/alerts`. Outside fault windows the
   copy may not stay past its window for more than 420 s, the alert must
   fire once the copy has been past its window for 150 s, and must not
   stay firing 150 s after it's back. Every fourth cycle from cycle 0 the
   slot cuts the standby's TCP to the home's API port (an nftables table
   on the standby) for 270 s, wants the alert to fire, heals it and wants
   the alert to clear within 240 s (`feature:standby:probe`, 2 in a final,
   1 in a fast tier). The product's `relish wtf` entries about
   `soak-standby` are the lane's, held to the core's limits.

   The `failover` feature (#2114) is the "Standby failover" fault kind. On
   odd cycles (cycles 1, 5, … on the compressed schedule, whose ten-minute
   cycles can't take a slot of up to half an hour every other time) its
   slot reads the ledger's last line on `soak-standby`'s
   home, powers the home off in a fault window, waits up to 360 s for the
   app on another node, sums up the new home's ledger, finds the
   failover's record in `relish move status`, powers the old home on and
   waits up to 480 s for it to be the standby again with a current copy.
   The checker wants the app serving within 300 s of the cut, the loss
   (the last line the old home wrote that the new home holds, against the
   cut) within `max_loss` and within the age the failover record gives its
   cut, every line written before the cut was taken present, the old home
   the standby within 420 s, and never two writers: no ledger run writes
   after another started, runs never overlap in time, and no copy the old
   home kept aside (`*.move-tombstone-m*`) holds a line written after its
   failover was decided. Every check also counts the failovers the
   cluster recorded, the core's own power-offs' too. A final owes 4
   (`feature:failover:failover`), a fast tier 1.

   The `rehearsal` feature (#632) runs `soak-vault`, a sequence file on a
   managed volume pinned to node 1, whose snapshots node 1 uploads to the
   `soak-volumes` bucket on the s3 feature's SeaweedFS (so it needs that
   feature; every node's Bun gets the server's address from a systemd
   drop-in). Every fourth cycle from cycle 2 the slot runs `relish snapshot
   rehearse soak-vault --from s3://soak-volumes/volumes --validate ...` from
   the Mac; the validation checks the sequence file is whole. The checker
   wants the outcome passed, cleanup confirmed, the copy in an `rbtest-*`
   namespace, a recovery point at most two snapshot intervals and five
   minutes old (540 s compressed, 2,100 s full), production's instance
   unchanged and its file not shorter, and no rehearsal in `GET
   /v1/rehearsals` running past its lease. A final owes 2
   (`feature:rehearsal:rehearse`), a fast tier 1. The harness runs it, not
   a cron job: the manual's cron example needs a relish image and a
   deployer token in a job, and makes the same API call.

   The `resilience` feature (#631) compares `GET /v1/resilience`, taken
   just before a node loss while every node is up, with what the loss did:
   every five seconds until the node is back, each app's serving instances
   on the other nodes and whether there's a leader. The losses are the
   failover lane's, or, without it, the lane's own power-off of a node the
   seed picks, for 210 s on the same cycles. An optimistic answer fails (an app
   predicted to keep serving that had no instance in two reads in a row, a
   replacement predicted that hadn't come after 180 s, quorum predicted and
   no leader); a pessimistic one is recorded, since the assessment doesn't
   know standby copies yet and calls `soak-standby` stopped every time. It
   also applies `soak-spread` (two replicas, `survive_node_loss = true`).
   A final owes 4 losses (`feature:resilience:loss`), a fast tier 1.

   Either tier also fails on a slow agent loop. Every settle and heavy check
   reads each node's `bun_agent_loop_turn_seconds` histogram from
   `/v1/metrics`, and the checker fails the tier (`agent-loop-turn`) on any
   turn longer than 1 s since the last check (a Bun restart counts the new
   process from zero, and never counts the old one's turns twice), naming
   the node, the branch
   (`command`, `deploy_op`, `health_tick`, …) and how long the worst one
   took. A turn that long holds every caller on the node, the way the stalls
   behind 0.1.0's soak failures did; the budget comes from the [agent-loop
   review](plans/archive/2026-09-30-agent-loop-review.md#decision) (#351). The
   record's Data section lists the turns over budget per node. A failure
   here is a product bug: Bun's log names the turn's command or deploy op
   (`agent loop turn took … ms in …`), and the fix moves that work off the
   loop.

   Until 1.0, a final-tier run whose only failures are known harness
   artefacts counts as passed (maintainer decision, 28 September 2026), if
   each failure matches a documented artefact signature with evidence, the
   run's snapshots are re-checked by replaying the fixed
   `scripts/release/sustained_check.py`, nothing lost data or failed in the
   product, and the record names each failure classified this way and why.
   For a `leak-*` failure the replay is `scripts/release/sustained_check.py
   replay-leaks EVIDENCE`: it prints each recorded leak failure beside what
   the checker finds in that snapshot now, writes nothing, and exits 1 while
   one is still a failure
   ([#3210](https://github.com/reliaburger/reliaburger/issues/3210)).
   The known artefacts are `leak-rss` after a self-upgrade exec reused the pid
   (fixed by #271: same pid, a sharp RSS drop at an upgrade walk just before
   the warm sample, fds bounded) and a log-order swap when an instance moved
   nodes under the same name (fixed by #272: one adjacent swap in an
   unlabelled tail, the instance on different nodes in the status snapshots
   either side). For 0.2.0 only, a node cut off from the host by Lima's SSH
   port forwarder was a third (gone with the forwarder, fixed by
   [#983](https://github.com/reliaburger/reliaburger/issues/983)). The job
   controller running out of its 256-run budget in 0.2.0's 12-hour job final
   was a fourth for 0.2.0 only; it's fixed by
   [#989](https://github.com/reliaburger/reliaburger/issues/989) and excuses
   nothing after it. The [plan](plans/2026-09-25-v02-sustained.md#4-pass-and-fail)
   keeps the list. Anything else still needs a new candidate, and from 1.0 on
   only a clean final-tier run passes.

5. **Pull the plug.** Killing a process isn't a power cut: page-cache writes
   survive one and not the other. Run the power-cut and reboot qualifications
   ([what they prove](testing.md#pulling-the-plug)) on the candidate's commit,
   from the host. Every release runs them; a passing
   [`freeze-check`](#code-freeze) means the matching nightly already has:

   ```sh
   scripts/release/qualify-power-cut-reboot.sh --commit CANDIDATE_SHA --iterations 10 \
     --record-dir docs/qualification/DATE-power-cut-reboot
   ```

   Run it from an up-to-date checkout; the lanes themselves run from the
   candidate's. It makes a clean detached checkout of the commit, creates a disposable
   Lima VM `rb-pcut-<short sha>` from
   [`power-cut-vm.yaml`](../scripts/release/power-cut-vm.yaml) (4 vCPUs,
   6 GiB of memory, 6 GiB of swap, and only that
   checkout mounted, read-only), and checks all of that from inside the guest
   before any lane runs. Each lane builds its test binary in the guest with
   the compiler release builds pin (the [compiler baseline](#compiler-baseline),
   which [`guest-rust-toolchain.sh`](../scripts/release/guest-rust-toolchain.sh)
   selects and installs if the VM lacks it), never with rustup's `stable` of
   the day, and prints `rustc --version` and `cargo --version` into its build
   log ([#3201](https://github.com/reliaburger/reliaburger/issues/3201)). It
   links it with rustup's rust-lld
   ([`guest-rust-lld.sh`](../scripts/release/guest-rust-lld.sh)): GNU ld
   needs more memory to link `bun` than this guest has, swap included
   ([#3198](https://github.com/reliaburger/reliaburger/issues/3198)). Then it runs the three storage fixtures
   (`qualify-storage-power-cut.sh --fixture exporter|leases|backups`) and
   the OCI and discovery reboot lanes (`qualify-oci-reboot.sh`,
   `qualify-discovery-reboot.sh`) `N` times each, in that order, and stops at
   the first failure. It writes each lane's record into the record directory
   and a summary with each lane's runs and rule-of-three bound next to it, in
   `docs/qualification/DATE-power-cut-reboot.md`, the shape of the
   [16 October record](qualification/2026-10-16-power-cut-reboot.md). Fill in
   anything the summary can't know (other load on the host, why this many
   runs) before committing it. Afterwards it deletes the VM and the checkout;
   `--keep` keeps both, and so does a failure, so the guest evidence survives.
   It never touches the development VM: it refuses `--vm reliaburger-test`,
   a VM that already exists and a dirty or wrong-commit `--worktree`. Ten
   runs per lane take about half an hour on an M-series Mac, plus the first
   boot's provisioning.

   Every iteration must pass. A row marked `PASS (VM start retried)` is the
   known Lima start failure straight after a forced stop, not a product
   failure; any other failure is a release blocker. Ten clean runs only rule out failure rates above 30%, so this catches a
   regression, not a rare race; a release that changes storage, locking or
   ownership (as #613 did) runs 25.

6. **Record it.** Copy each host's record into
   `docs/qualification/DATE-staged-install-HOST.md`, alongside the run ID,
   attempt, commit and digest, and link them from the release's milestone or
   gate issue (V04 is [#288](https://github.com/reliaburger/reliaburger/issues/288)).
   When `freeze-check` passed, copy the matching nightly's directory too and
   name its commit in the release closure record.

7. **Clean up the staging pre-releases.** Delete them before promotion so the
   release page and the release notes' "previous tag" don't pick them up:

   ```sh
   gh release delete staging-v0.1.0-RUN_ID-ATTEMPT --cleanup-tag --yes
   ```

8. **Promote** as described above, with the same run ID and digest. The
   staging tag can't be promoted: it doesn't match `v1.2.3`, `candidate.py`
   refuses it as a version, and `promote.yml` refuses any tag containing
   `staging`. `promote.yml` publishes the release with GitHub's generated
   list of PRs. Put the release notes, drafted at freeze in
   `docs/qualification/DATE-vX.Y.Z-release-notes.md`, above that list:
   `gh release edit vX.Y.Z --notes-file NOTES` with the draft followed by
   the generated list ([0.2.8's draft](qualification/2026-11-09-v0.2.8-release-notes.md)).
   In [`CHANGELOG.md`](../CHANGELOG.md), turn `## [Unreleased] - X.Y.Z` into
   the dated `## [X.Y.Z] - YYYY-MM-DD`, add the known issues it ships with,
   and point its link at the release page.

   **Then publish the appliance OS**, from v0.3.0 on. `promote.yml` publishes
   only `bun` and `relish`; the OS images that `relish image download` and
   `relish os` read are published by `appliance.yml`, and only from `main`:

   ```sh
   gh workflow run appliance.yml --ref main -f publish=true
   ```

   With no `bun_release`, the image takes `bun` and `relish` from the newest
   published `v*` release, the one you just promoted. The `sign` job runs in
   the `release` environment, the only place `RELIABURGER_RELEASE_KEY`
   lives, signs both architectures and the channel, and `publish` releases
   them as `os-<version>-<arch>` and updates `os-channel.json` on the
   `os-channel` release. A build whose packages match the last release
   publishes nothing, so a patch release that changes no package is a no-op.

   Between releases the weekly scheduled run publishes on its own, every
   Monday at 04:00 UTC ([what the workflow builds](#what-the-workflow-builds)),
   so dispatching after a promotion only saves waiting for Monday.

9. **Publish the performance records**, after the tag
   ([why](#performance-records-after-the-tag)). They don't block the release;
   a regression they find is a bug for the next patch release. Run them on the
   quiet host, one at a time, never beside a nightly.

   **The profile**, from 0.2.4 on (maintainer decision, 26 October 2026,
   [#1358](https://github.com/reliaburger/reliaburger/issues/1358)). The
   soaks check that things work and don't leak; nothing in them checks
   whether a release got slower, or why. The [0.2.3 host-job
   profile](qualification/2026-10-20-host-job-profile/README.md) found a
   GitOps loop burning a core and grants running in lockstep that no test or
   soak had noticed. This step runs that profile and compares it with the
   last profiled release.

   It runs on every minor release (`X.Y.0`), and on a patch release that
   changes the job path or follows a throughput regression. The step said
   "every release" until November 2026, and with releases two to four days
   apart six of the eight releases after 0.2.4 went without one, so #2209
   (0.3.1's jobs 22 to 28% slower than 0.2.8's) had no profile to answer it
   until [0.3.3's](qualification/2026-11-28-v0.3.3-profile/README.md)
   ([#2488](https://github.com/reliaburger/reliaburger/issues/2488)). The
   closure record says which: the profile's record, or why there is none.
   `the_newest_minor_release_has_a_profile_record` in
   `tests/suite/website.rs` fails while the newest minor series in the
   [release log](release-log.md) has no `-vX.Y.*-profile` record. The
   staging pre-release is gone by now, so point it at the published release:

   ```sh
   scripts/release/qualify-profile.sh \
     --candidate https://github.com/reliaburger/reliaburger/releases/download/v0.2.4 \
     --qualified-digest QUALIFIED_DIGEST
   ```

   It creates a disposable Lima VM `rb-profile-<random>` with the profile
   record's shape (VZ, 4 vCPUs, 8 GiB, 60 GiB, `template:ubuntu-24.04`),
   and installs two versions in it: the candidate, and the previous release
   (by default the patch number one lower; name the last profiled release
   with `--previous vX.Y.Z`, which a `.0` release must). Every
   binary is checked against its `candidate.json`. Rates come from those
   release binaries, unchanged. Attribution comes from each version's
   profiling build: `build.yml` builds `bun` and `relish` for Linux arm64
   again with frame pointers and line tables, as the
   `profiling-build-COMMIT-ATTEMPT` artefact. It's never shipped: the
   candidate job, staging and promotion don't collect it. A version with no
   profiling build (0.2.3 and older) is profiled from its stripped release
   build, which names the kernel, helper and task frames but none of Bun's.

   The scenarios are fixed in the script: raw VM processes (the rig's
   calibration), host jobs at the default cap, shared containers, and an idle
   cluster for 60 s. Fresh containers (`--scenarios …,fresh`) belong to
   the nightly run and the control plane (`control`: `relish bench --quick`
   and API round trips) comes later, so neither runs by default. Rounds
   alternate, A/B then B/A, each on a fresh boot of the VM, three pairs of
   60 s windows. Then one profiling session per version records `perf` on
   host jobs and on the idle cluster. The rig changes between releases (the
   0.2.0 record ran on an M2 Max, the profile on an M1 Max), so the
   comparison never uses a number measured on another day: it measures the
   previous release beside the candidate. The script prints its estimate up
   front, about 70 minutes; if a session would take it past 2 hours it drops
   rounds, never scenarios, and the record says so.

   It needs a quiet host: never run it beside a soak or a build. It refuses
   to start while `rustc` or `cargo` run, and records the host's load and
   compilers every 10 s. It doesn't throw a round away for load, because on a
   Mac every round would go; the alternation takes the noise instead.
   `--plan` prints the sessions and the estimate without touching anything,
   and `--smoke` runs one round of 30 s windows into a scratch directory, to
   check the step itself works.

   The record is `docs/qualification/DATE-vX.Y.Z-profile/`: a generated
   README with each version's rates (the median and range of three rounds,
   plus the steady rate between 15 and 58 s, because accepted counts move
   in whole grant cycles), CPU busy, Bun's
   CPU, start lag, the idle cluster's CPU, wake-ups and RSS, category tables
   from [`profile_categories.py`](../scripts/release/profiling/profile_categories.py),
   flamegraphs (on-CPU, off-CPU and a differential one), `perf sched
   latency`, the grant-cycle probe and the host's load. Its "Compared with
   vPREV" section, from
   [`compare_profile.py`](../scripts/release/profiling/compare_profile.py),
   shows the ratio of medians with a 95% bootstrap interval, each rate
   relative to the same version's raw rate, and category shifts in points.
   Its rules are evidence, not a gate yet: each reports what it *would
   flag*:

   | Would fail | Explain |
   | --- | --- |
   | A scenario more than 10% slower, the interval excluding no change | A category moving more than 5 points |
   | Bun above 2% of one core in the idle cluster | A scenario more than 10% faster: why, and is it a measuring error? |
   | A Bun category above 5% of Bun's CPU that was under 1% | |

   More than 5% of Bun's samples uncategorised asks for new rules in the
   category map instead. Before committing the record, write its answer
   (where the time goes in this release, and what changed) and a sentence
   for every flagged line. A later release turns the rules into a gate, once
   a few records show how noisy the rig is.

   **The benchmarks.** Re-record the published throughput table on the
   release (`relish bench --compare`, [step 4](#staging-a-candidate)), and
   link the release commit's `task-array benchmarks` run from the gate
   issue. That job runs nightly on `main` and fails only on a regression of
   more than 2x against main's last baseline, allowing for the runner's own
   speed ([how](testing.md#benchmarks-in-ci)); its `criterion-task-arrays`
   artefact is the cost evidence for bounded-cost claims such as 0.2.0's
   (#668).

   **The day run**, when the release makes a sustained-rate claim (0.2.3's
   two billion a day, [#1032](https://github.com/reliaburger/reliaburger/issues/1032)):
   24 hours of host jobs on the bench host to itself.

   Commit the records, link them from the release closure record and the
   release log, and open an issue for anything that regressed, on the next
   patch release's milestone.

10. **Update the docs** once the release is public: the release date in the
    [roadmap](roadmap.md) (tick the release) and the homepage
    (`docs/website/index.html`), and the bootstrap's default version if it
    changed. Grep for the previous version to find the other "current
    release" lines (the READMEs, the quickstart, the tour chapter, the
    `VERSION=` lines in [linux-servers.md](linux-servers.md)), and leave
    history alone. Update the five-minute tour to show off the release's new
    features (the homepage's `data-tour` commands, the manual's
    `08_five-minute-tour.md` and `scripts/demo/tour.sh` together), then
    re-record `docs/website/assets/tour.cast` against the published install
    with `scripts/demo/tour.sh --record … --install vX.Y.Z`
    ([how](website/README.md#re-recording-the-tour)), and move the poster time
    in `index.html` if its moment moved. The recording's title and the caption
    under it name the installed version, and `tests/suite/website.rs` fails
    until they match the bootstrap's default. Regenerate the released-CLI
    snapshot with `scripts/release/released_cli.py vX.Y.Z >
    scripts/release/released-cli.tsv` and run `make reference-commands`: commands
    labelled "X.Y.Z, not in" the old release lose their labels, and the same test
    flags any label the docs no longer need
    ([how](website/README.md#commands-the-installed-release-doesnt-have)). The
    website deploys from `main`, and publishes `/demo/*` from the tag the
    bootstrap installs, so merge that change after promotion, not before.

    Re-record every other website recording (`docs/website/assets/*.cast`)
    whose commands or output the release changed, and the job-throughput
    recording every release, as the tour is
    (maintainer decision, 21 November 2026). The job demo runs on the
    published release on the quiet host
    ([how](website/README.md#re-recording-the-job-demo)); the netboot demo
    needs Linux x86_64 with KVM, so CI records it
    ([how](website/README.md#recording-the-netboot-demo)); the agent
    sessions have their own steps
    ([how](website/README.md#recording-the-agent-sessions)). The
    post-release docs PR says which recordings it re-recorded, and why any
    other the release changed wasn't.

    Refresh the homepage's
    [How a release is tested](https://reliaburger.com/#release-testing)
    section (`#release-testing` in `index.html`) to the new release: its
    latest-release paragraph, its headline numbers with links to this
    release's records, and the soak charts beside them. The charts are copies
    of the app soak's (the V02 fast tier, now that the gate has no V02 final)
    and the job soak's `-charts/` directories (the final's, or the fast
    tier's for a patch release, which runs no final) in
    `docs/website/assets/soak/`, which holds only this release's
    ([how](website/README.md#soak-charts)). `tests/suite/website.rs`
    fails while the section names a version older than the installer's
    default, the release log's newest entry isn't this release, or a chart
    isn't a byte-for-byte copy of this release's record.

    Update [`features.toml`](features.toml) to the release: its `release`
    and `released` lines, the status of every row the release moved, the
    `since` version of each new feature, and the known issues it ships with
    (from the release closure record). Planned rows that shipped get a
    status and a `since`. Then run `make features-page` and
    `make agent-docs` for the page and its Markdown copy, and
    `python3 scripts/ci/features_page.py check-issues` to find rows that
    still link a closed issue; the nightly
    [`features.yml`](../.github/workflows/features.yml) fails until they're
    fixed.

    `reviewed` and `review` change only with a real review: someone re-reads
    every row against the release, fixes what's wrong, and writes the
    review's record in `docs/qualification/`, named for its date
    (`2026-12-04-features-review.md`). `reviewed` is that date and `review`
    the record's path. Never move them along with `released`: that's how
    the page came to promise a review nobody did
    ([#2552](https://github.com/reliaburger/reliaburger/issues/2552)).
    `python3 scripts/ci/features_page.py check` (run by
    `make test-ci-scripts`) fails when `release` isn't the bootstrap's
    default, when `reviewed` is earlier than `released`, when `review` is
    missing or names no file, and when the record's date isn't `reviewed`.
    So once `release` moves, this PR fails until the review is done: do it
    here, in the post-release docs PR, not later. The rows are mostly read
    already, from the code-freeze pass below; the review confirms them
    against the release and records it.

    Check the [comparison pages](website/compare/) and the
    [whitepaper](whitepaper.md). Each comparison page says at the top
    which release it was last checked against ("Checked against Reliaburger
    0.2.2"), and its links to our tags and its `RELIABURGER_VERSION` pins
    name that release. A page may fall one minor version behind the
    installer's default, no more (maintainer decision, 28 November 2026:
    re-checking every page at every release costs too much): when this
    release is a minor one, re-check each page that would otherwise fall
    two behind, against this release, and move its line and its links
    together. Only a page whose Reliaburger claims were actually re-read
    gets the new release. The whitepaper's `**Version X.Y.Z, Month YYYY**`
    line names this release. `tests/suite/website.rs` fails on a page more
    than one minor behind, on a tag link or pin that isn't the page's
    release, and on a whitepaper version that isn't the installer's
    default.

    Don't leave those rows for after the release. At code freeze, run
    `python3 scripts/ci/features_page.py check-issues` and
    `python3 scripts/ci/features_page.py check-closing N...` with the gate
    PR's `Fixes` numbers, and update every row that links an issue the gate
    closes on the train before the gate PR merges: `features.yml`'s
    `closing` job refuses the gate PR otherwise. Run
    `python3 scripts/ci/flakes_register.py check-closing N...` with the same
    numbers for the flakes register's Open rows, which the same job checks. A row fix after the release
    goes to main directly, not to the next train
    ([#2492](https://github.com/reliaburger/reliaburger/issues/2492)).

    Add the release's paragraph to the top of the
    [release log](release-log.md): the promotion date, how long qualifying it
    took and how many candidates, what each soak found and what fixed it, and
    any known issue it ships with, linking the records from step 6. When the
    profile from step 9 is in, add one line from its answer.

    For a minor release, revisit the coverage floor: read the line coverage
    of the release commit's last green `portable Linux` run (the `coverage`
    artefact's `lcov.info`; [how](design/test-harness.md#benchmarks-and-coverage)), and when
    it sits more than about a point above `COVERAGE_MIN_LINES`, raise the floor
    to the figure minus one point. Never lower it.
    `scripts/ci/test_changelog.py` fails while a release in the log has no
    dated section in [`CHANGELOG.md`](../CHANGELOG.md) (step 8).

## Soaking a candidate in CI

The V02 sustained soak ([plan](plans/2026-09-25-v02-sustained.md)) also runs
on a hosted Linux runner. Once a candidate is staged:

```sh
gh workflow run soak.yml --ref main \
  -f staging_tag=staging-v0.1.0-RUN_ID-ATTEMPT \
  -f qualified_digest=QUALIFIED_DIGEST \
  -f duration=60m -f schedule=compressed
```

`staging_tag` also takes the staged base URL. The job runs on `ubuntu-24.04`
(x86_64, 4 vCPUs, 16 GiB), opens `/dev/kvm` to the runner user with the udev
rule GitHub documents for the Android emulator, installs QEMU (the Linux
quickstart leaves QEMU to the user) and runs `qualify-sustained.sh` with the
inputs. The harness bootstraps the three-node quickstart cluster with
`curl | sh` from the staging pre-release, soaks it and tears it down. The
cluster's three VMs (2 vCPUs and 2 GiB each) overcommit the runner's four
cores but fit in memory, so no VM sizing changes. It isn't slow: in the
first run `curl | sh` to a ready cluster took 84 s, the whole setup to the
first fault under 4 minutes, and faults settled in 20–90 s.

The record lands in the job summary. The artefacts, kept for 30 days, are
`soak-record-*` (the Markdown record), `soak-evidence-*` (the whole evidence
directory, less the cluster token and the soak CA's keys) and, when the job
fails, `soak-failures-*` (the failure bundles, the bootstrap log and any Lima
logs). A record that says FAIL fails the job; that's the soak doing its job,
not the workflow breaking. Triage the failure rows as the plan describes.

What it covers, and what it doesn't:

- **Hosted jobs stop at 6 hours.** The workflow refuses a duration that
  wouldn't fit next to about 45 minutes of setup, one cycle that starts just
  before the end and teardown: up to 285 minutes compressed, 235 minutes on
  the full schedule. That covers the compressed (fast) tier and full-schedule
  runs of about four hours. The final tier (about 10½ hours), and the 12-hour lane A run,
  still need a long-running host or a self-hosted runner.
- **No upgrade walks, so it's a diagnostic.** They need a private soak build
  (`0.1.0-soak.1`) signed with the release key (D2), and nothing in CI signs
  with it, so the harness skips the upgrade slots and the record says so.
  Without them no run can complete a tier's execution inventory, so the
  workflow passes `--tier custom` and the record calls the run a diagnostic
  that says nothing about either gate
  ([#1061](https://github.com/reliaburger/reliaburger/issues/1061)). Run the
  tiers on a host that holds the key.
- **One platform.** Linux x86_64 with Lima's QEMU driver. The macOS VZ path is
  lane A's host.

**Follow-up: a signed soak build in CI.** Upgrade slots on Actions would need
a job that builds bun at the candidate commit with version `0.1.0-soak.1` and
signs it with `relish dev sign-binary --key`. That means the release signing
key as an Actions secret, reachable from a workflow anyone with write access
can dispatch, on a runner that also runs third-party actions. A binary signed
that way is a genuine release-signed bun below 0.1.0: if it leaked from an
artefact or a cache, any cluster that trusts the release key would accept it
as a downgrade target. Doing it safely needs its own environment with
required reviewers, the key used in one step and never written to disk,
signing inside the soak job so the build never leaves the runner or becomes
an artefact, and ideally a separate soak key that only soak clusters trust. None of that is in place, so CI doesn't try.
The [nightly signing key](#nightly-signing-key) is that separate key for a
train's nightly build, though not for a release candidate's soak, whose
binaries trust only the release key.

## Qualifying a candidate from another host

`stage.yml` is the usual way to get the candidate onto HTTPS. Any other HTTPS
directory works the same way. Download the candidate artefact and verify it
against the separately recorded source/run identity and manifest digest before
staging it:

```sh
python3 scripts/release/candidate.py verify --directory candidate \
  --version v0.1.0 --repository reliaburger/reliaburger \
  --commit FULL_COMMIT_SHA --run-id RUN_ID --run-attempt ATTEMPT \
  --qualified-digest RECORDED_SHA256
```

Serve those unchanged files from one HTTPS directory. The directory must contain
the entire inventory, including both guest images and both metadata documents.
Do not rewrite URLs inside the metadata or regenerate the installer. To exercise
the candidate installer from empty caches:

```sh
curl --fail --location --proto '=https' --proto-redir '=https' \
  https://YOUR_HOST/candidate/install.sh -o /tmp/reliaburger-candidate-install.sh
RELIABURGER_RELEASE_BASE_URL=https://YOUR_HOST/candidate \
  sh /tmp/reliaburger-candidate-install.sh --laptop
```

The static bootstrap accepts the same environment variable and fetches the
candidate's installer first. The generated installer pins the CLI's checksum
and passes `--release-mirror` to managed setup. If you installed the candidate
CLI separately, run `relish setup --quickstart --release-mirror https://YOUR_HOST/candidate`.
Repeat the same command to resume an interrupted setup.

Only that version's Reliaburger release URLs are redirected to the directory.
The pinned Lima tooling URLs stay unchanged. HTTPS, bounded requests, guest-image
signatures and embedded binary signatures remain enforced. Credentials in URLs,
query strings and fragments are refused. This cannot be combined with
`--development-binaries`. As with the default bootstrap, HTTPS authenticates the
selected installer host; the independently retained candidate digest establishes
which complete file set is under qualification.

Record the mirror URL and all downloaded hashes with the cold-run measurements.
A staged run qualifies those signed bytes; final public URL/Pages checks still
need their own evidence after publication.

## Guest images and bootstrap installer

Each quickstart VM boots from a guest image the release builds itself: the
dated Ubuntu 26.04 cloud image named in `scripts/release/guest-images.json`
with that file's `packages` (runc, uidmap, btrfs-progs, nftables, iptables,
iproute2, buildah) already installed. Without them baked in, every VM spent 15–40 s of
its first boot in `apt-get update` and `install`, against Ubuntu's live mirrors
([measurements](qualification/2026-09-24-guest-image.md)).

The guest runs the same Ubuntu release as the appliance OS (`image/mkosi.conf`),
and its packages are the appliance's node packages plus Buildah, which only the
guest needs. `scripts/release/test_guest_images.py` reads both files and fails
when the two lists drift, so a package added to one is added to the other.

Buildah is there so the five-minute tour can `relish build` on the cluster.
With what it pulls in that the stock image lacks (`containers-common`, the CNI
plugins and netavark, `fuse-overlayfs`), it adds about 75 MiB installed,
going by Ubuntu 24.04's package sizes: 47 MiB of that is
`containernetworking-plugins`. On Ubuntu 26.04 the packages need about
270 MiB, and the aarch64 image built on 7 October 2026 was 1009 MiB, 107 MiB
more than the stock cloud image.

`scripts/release/build_guest_image.sh` builds one image, for the host's own
architecture:

```sh
sudo apt-get install -y qemu-utils cloud-guest-utils
sudo scripts/release/build_guest_image.sh --output guest > guest-record.json
```

It downloads the upstream image (or takes `--source FILE`) and refuses it unless
its SHA-256 matches the pin. It converts it to a sparse raw file and adds 1 GiB
to it, because Ubuntu 26.04's 2.5 GiB root filesystem has only about 160 MiB
free. It grows the root partition and filesystem into that space
(`growpart`, `resize2fs`), loop-mounts the root and boot partitions, and runs `apt-get install` in a chroot, with
package indexes and downloads on a tmpfs so they never reach the image and with
service starts blocked. It disables chrony, Ubuntu 26.04's time daemon, because
Lima's guest agent owns the guest clock (#608). It masks `apt-daily.timer`,
`apt-daily-upgrade.timer` and `unattended-upgrades.service`, fails unless the
masks are in the image, and sets needrestart, if present, to list only, failing
unless an installed needrestart got that setting (26.04's image has it), so
nothing upgrades the guest or restarts Bun behind a tester's back (#2274);
updates arrive with releases. It adds a systemd `.link` file
naming the virtio NIC `eth0`: 26.04's initrd brings the NIC up as `enp0s1`,
cloud-init can't rename an interface that's up, and without the file each new
VM waited two minutes for an `eth0` that never appeared. Then it seals the image: an empty `/etc/machine-id`,
`cloud-init clean`, no SSH host keys, random seed, logs or temporary files, so
every VM still generates its own identity at first boot. `fstrim` returns freed
blocks to the sparse file, and `qemu-img convert -c` writes a zlib-compressed
qcow2. The installed package versions go into `/usr/share/reliaburger/guest-image.json`
inside the image and into the JSON record the script prints.

Why these choices:

- **Native builds, chroot, no emulation.** The package scripts run in the
  chroot, so the build host's CPU must match. GitHub's `ubuntu-24.04-arm`
  runner builds aarch64 and `ubuntu-24.04` builds x86_64, at native speed and
  without `/dev/kvm`, which libguestfs (`virt-customize`) would want, and
  without the `qemu-user-static` a cross-architecture chroot would need.
- **qcow2 with zlib, not zstd or raw.** Lima (2.1.0 to 2.2.1) converts qcow2
  itself, but registers no zstd decompressor for qcow2 clusters, and it
  decompresses a `.zst` or `.xz` file by running the `zstd` or `xz` command,
  which macOS doesn't ship. zlib qcow2 is what Ubuntu itself publishes, so the quickstart
  treats the built image exactly like the stock one.
- **Live archive, not a snapshot.** `snapshot.ubuntu.com` doesn't serve
  `ubuntu-ports` (arm64) anonymously, so the build installs the current
  packages and records their versions.

A rebuild never produces the same bytes: file times and the ext4 journal
differ. So the CLI can't have the image's digest compiled in, the way it had
the upstream image's. Instead `package.py` signs a statement per architecture
(version, architecture, asset name, image SHA-256 and upstream SHA-256) with
the release key and publishes `guest-image-metadata.json`. The CLI downloads
that, requires a valid signature from an embedded release key, the pinned asset
name and the pinned upstream digest, and only then downloads the image and
checks its SHA-256. `candidate.py` checks that the metadata names both images
with their actual digests and the pinned source, and records every byte in
`candidate.json` as usual.

Update `guest-images.json` deliberately when changing the guest baseline (new
upstream image date or package list); don't introduce an unpinned `current`
fallback. Development runs (`--development-binaries`) have no release to take a
built image from, so they boot the pinned upstream image and install the
packages at first boot. The stock image has no `.link` file, so its first boot
loses the NIC rename and setup restarts the VM once; later boots are fine. The VM's provisioning script skips `apt` whenever every
package is already present, so both paths use the same script. To try a
changed `build_guest_image.sh` end to end before a release, a development run
boots the built image from `RELIABURGER_DEV_GUEST_IMAGE`, checked against
`RELIABURGER_DEV_GUEST_IMAGE_SHA256` ([quickstart.md](quickstart.md#development-qualification)).
That's integration evidence for the image, not qualification of a signed one.

Packaging generates `install.sh` with the exact native CLI checksums. The
static `docs/website/install.sh` fetches that versioned installer over HTTPS.
The CLI then verifies the project signatures on its Linux binaries. HTTPS is
the initial bootstrap trust boundary; the shell script doesn't claim to verify
its own signature. Both scripts finish downloads before executing them and
leave an existing CLI untouched on a checksum failure.

See [quickstart.md](quickstart.md) for the managed workflow. Before publishing,
run it from the signed candidate with empty caches, including three-node and
single-node runs, interruption/resume, stop/start and destroy. A run using
`--development-binaries` is useful integration evidence but doesn't replace
this gate. Don't advertise a timing this gate hasn't measured.
