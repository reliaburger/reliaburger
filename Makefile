.PHONY: build test test-wiped-voter-probes warm-executables test-cargo test-doc test-slow test-images test-linux linux-root test-rootless-runc test-cluster test-failover-bridge test-acme test-hollow test-upgrade test-upgrade-node test-upgrade-cluster test-apple test-standard-clients test-gym test-gym-user test-gpu test-s3 test-ci-scripts check-planted check-ignored coverage check fmt lint lint-macos audit outdated clean pdf loc help bench bench-large ci ci-bench rollout-demo gitops-demo observability-demo kubernetes-demo toml-demo reference-commands agent-docs bench-task-arrays fuzz-tools fuzz-build fuzz-smoke fuzz-corpus-check fuzz-corpus-seed coverage-html test-macos mcp-registry-publish features-page

CARGO = cargo
NEXTEST_PROFILE ?= default
NEXTEST = $(CARGO) nextest run --profile $(NEXTEST_PROFILE) --no-tests=fail
# The portable suites run with their own $TMPDIR, and fail when a test leaves
# anything in it (#3039, docs/testing.md). macOS never cleans $TMPDIR, and
# leaked test directories once reached 45 GB on the Studio.
TMP_GUARD = python3 scripts/ci/tmp_leaks.py --
COVERAGE_MIN_LINES ?= 87.60
# Crash-recovery tests SIGKILL instrumented Bun, owner and workload processes
# on purpose; one killed while it writes its profile at exit leaves a
# truncated .profraw. Skip unreadable profiles with a warning instead of
# failing the report: they only drop that process's partial counts, which can
# lower coverage but never inflate it. A run where no profile is readable
# still fails.
COVERAGE_REPORT = $(CARGO) llvm-cov report --failure-mode all
# Extra nextest filter for test-linux, e.g. to skip suites a job already ran.
LINUX_EXCLUDE ?=
# Pinned public images for the Linux suites, fetched once and served on loopback.
TEST_IMAGE_CACHE ?= $(HOME)/.cache/reliaburger/test-images
TEST_IMAGE_MIRROR ?= 127.0.0.1:5099
WITH_TEST_IMAGES = python3 scripts/test-images/mirror.py run --cache "$(TEST_IMAGE_CACHE)" --listen $(TEST_IMAGE_MIRROR) --
# Cargo's target directory, where the builds below put their binaries. Parallel
# agents point CARGO_TARGET_DIR outside the checkout, and a path into target/
# then named nothing (#1859).
TARGET_DIR = $(or $(CARGO_TARGET_DIR),$(CURDIR)/target)
# nextest builds every test binary unless told which, and a filter only picks
# what runs, so a gated target that runs one binary names it: $(call
# only_test,NAME) is `--test NAME`. Building all of them for the six standard
# client tests ran a 12 GiB, 60 GiB VM out of memory and disk (0.3.5). A run
# that reuses a built archive (CI's archived gates, the V02 loops) sets
# NEXTEST_REUSES_BUILD=1: nextest refuses --test beside --archive-file or
# --binaries-metadata, and the archive already holds the binary.
NEXTEST_REUSES_BUILD ?=
only_test = $(if $(NEXTEST_REUSES_BUILD),,--test $(1))
# On arm64 Linux the lib test binary's code outgrew the 128 MiB a direct
# branch reaches, and GNU ld can't link it ("relocation truncated to fit:
# R_AARCH64_CALL26"). rustup's rust-lld inserts the range-extension thunks
# GNU ld doesn't here, so the Linux test targets link with it on arm64 Linux
# when the toolchain has it (#2928). x86-64, where CI runs them, is left
# alone, and so is a RUSTFLAGS or target RUSTFLAGS already set in the
# environment: cargo reads RUSTFLAGS first.
ifeq ($(shell uname -s)/$(shell uname -m),Linux/aarch64)
RUST_GCC_LD := $(shell rustc --print sysroot 2>/dev/null)/lib/rustlib/aarch64-unknown-linux-gnu/bin/gcc-ld
ifneq ($(wildcard $(RUST_GCC_LD)/ld.lld),)
ifndef CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS
test-linux test-rootless-runc: export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS = -Clink-arg=-B$(RUST_GCC_LD) -Clink-arg=-fuse-ld=lld
endif
endif
endif

# --- Rust targets ---

build: ## Compile all crates (debug)
	$(CARGO) build

release: ## Compile all crates (optimised release)
	$(CARGO) build --release

# A process a test started that outlives the run, such as a detached process
# owner whose test was killed before its fixture's `Drop`, holds ports, files
# and CPU for days (#3017). Nextest's leak check sees only a test's own
# stdout and stderr. The suite runs with a TMPDIR of its own, which every
# test's temporary directory, and so every Bun config, data directory and
# owner it starts, sits under; it's short, so an owner's socket path stays
# within the platform's limit. After the suite, leftover_processes.py names
# and stops any process from this target directory that started during the
# run and names that TMPDIR, and fails the target if there was one. Any
# other process from this target directory (a hand-started
# `target/debug/bun`, a `make test-cluster` beside the run) is only reported.
# The directory's path goes through a file, since each recipe line runs in a
# shell of its own. Each target has files of its own ($@): `make test` and
# `make test-cluster` side by side in one checkout keep apart.
# Every such suite, `make test` and the gated ones alike, runs under the
# leak guard (TMP_GUARD_RUN, as TMP_GUARD above), which makes the directory,
# writes its path to the file, removes the directory by the time the check
# runs, and fails the run if a test left anything in it (#3039). Environment
# assignments go before the guard, which runs its arguments as a command.
# The directory is sticky and world-writable like /tmp itself, so a root-run
# suite's containers, running as another user, reach what it holds as they
# would under /tmp.
# RUN_TMP_PARENT moves it. Ubuntu 26.04 mounts /tmp as tmpfs, where the
# disk-io fault test finds no block device, so `make test-linux` puts it in
# /var/tmp. Keep it short on macOS, for the sockets.
#
# `make test-linux` also builds its tests with no debug info
# (CARGO_PROFILE_TEST_DEBUG=0): with it, the lib tests' rustc took about
# 15.5 GiB and was OOM-killed in a 16 GiB VM. It's exported, so the --no-run
# prebuild and nextest build the same thing and nothing compiles twice.
# `make test-rootless-runc` builds the same tests, and CI's 24.04 privileged
# job runs it first on the same target directory, so it gets the same
# setting: with debug info in one and not the other, test-linux compiled
# everything again, about 17 minutes of its 20-minute step (#3171).
# Either can be overridden from the command line or the environment.
ifneq ($(filter test-linux test-rootless-runc,$(MAKECMDGOALS)),)
CARGO_PROFILE_TEST_DEBUG ?= 0
export CARGO_PROFILE_TEST_DEBUG
endif
ifneq ($(filter test-linux,$(MAKECMDGOALS)),)
RUN_TMP_PARENT ?= /var/tmp
endif
RUN_TMP_PARENT ?= /tmp
RUN_STARTED = mkdir -p "$(TARGET_DIR)" && date +%s > "$(TARGET_DIR)/test-run-$@-started"
# A running Lima VM made without the ignore rule in docs/testing.md forwards
# its guests' test ports onto this Mac's loopback, where the leases don't
# reach: a node restarting on a leased port can find it taken (#3080). A
# warning, not a refusal: the VM may be another session's.
LIMA_FORWARDS_CHECK = if command -v limactl >/dev/null 2>&1; then limactl list --json 2>/dev/null | python3 scripts/release/lima_forwards.py check-running || true; fi
LEFTOVER_CHECK = python3 scripts/ci/leftover_processes.py --since-file "$(TARGET_DIR)/test-run-$@-started" --under "$(TARGET_DIR)" --run-tmpdir-file "$(TARGET_DIR)/test-run-$@-tmpdir"
TMP_GUARD_RUN = python3 scripts/ci/tmp_leaks.py --parent "$(RUN_TMP_PARENT)" --root-file "$(TARGET_DIR)/test-run-$@-tmpdir" --sticky --
test: warm-executables ## Run the portable suite with nextest (ignored suites are separate), then check that it left no temporary files and no test process outlived it
	$(LIMA_FORWARDS_CHECK)
	$(RUN_STARTED)
	$(TMP_GUARD_RUN) $(NEXTEST) || { $(LEFTOVER_CHECK); exit 1; }
	$(LEFTOVER_CHECK)

# `cargo test --no-run` builds the binaries exactly as the suite does. A plain
# `cargo build --bins` leaves out the dev-dependencies' features, so nextest
# then compiled the library and every binary again and replaced the warm ones.
warm-executables: ## Build the suite and its binaries, then run each binary once, so macOS assesses them before any test is timed
	$(CARGO) test --no-run
	python3 scripts/ci/warm_executables.py

# The macOS CI job (#1720). Bun ships for Linux only, so on macOS CI tests
# relish (its binary, `relish::` in the library and the suite's `relish_*`
# modules) and the tests only macOS compiles: the Apple runtime, the
# non-Linux process start times, the macOS home directories and runtime
# selection. Bun, grill, cluster and eBPF tests run on Linux. Cargo still
# links `bun` and `testapp`, because it builds every binary for an integration
# test, but none of their tests run. scripts/ci/test_macos_selection.py pins
# this filterset, and scripts/ci/macos_selection.py keeps the evidence
# manifest's portable-darwin cases inside it. The lib tests build alone
# first, as test-linux's do, so their 10 to 12 GB rustc never runs beside
# the lib's on the 7 GB macos-15 runner, where one build took 21 to 93
# minutes from the same cache (#1723).
test-macos: ## Run relish's tests and the macOS-only tests (the macOS CI job; `test` runs everything)
	$(CARGO) test --no-run --lib
	$(CARGO) test --no-run --lib --bin relish --test suite --test runtime_selection
	python3 scripts/ci/warm_executables.py
	$(TMP_GUARD) $(NEXTEST) --lib --bin relish --test suite --test runtime_selection -E 'binary_id(reliaburger::bin/relish) | (binary_id(reliaburger) & (test(/^relish::/) | test(/^grill::apple::/) | test(/^grill::records::tests::absolute_start_time/))) | (binary_id(reliaburger::suite) & (test(/^relish_/) | test(/^user_directories::macos_/))) | binary_id(reliaburger::runtime_selection)'

test-cargo: ## Run the portable suite with Cargo's built-in runner
	$(CARGO) test

test-doc: ## Run doctests (nextest does not run them)
	$(TMP_GUARD) $(CARGO) test --doc

test-slow: ## Run required wall-clock acceptance tests
	$(RUN_STARTED)
	$(TMP_GUARD_RUN) $(NEXTEST) $(call only_test,integration) --run-ignored=only -E 'binary(integration)' || { $(LEFTOVER_CHECK); exit 1; }
	$(LEFTOVER_CHECK)

test-images: ## Fetch the pinned test images (with retries) into the local mirror cache
	python3 scripts/test-images/mirror.py warm --cache "$(TEST_IMAGE_CACHE)"

# Build bun, which RELIABURGER_BUN_BINARY names, the way nextest builds it, so
# nextest compiles nothing again and leaves that file alone (#904). The lib
# tests (10 to 12 GB of rustc) build first, on their own, so they never
# compile beside the lib (about 7 GB): together they paged a 16 GB CI runner
# into a stall (#1943).
# The same-node container test in binary(ebpf) is owned by #2617 and fails
# until that's fixed, so the gate leaves it out.
# The cgroup, runc and network tests need root: as a plain user six cgroup
# tests failed with EACCES after the whole build (#2928). CI runs it as root
# in a delegated scope through scripts/ci/as-root, which keeps PATH and
# cargo's variables where sudo would drop them. LINUX_AS_USER=1 runs it as
# you anyway, for a subset that doesn't need root.
LINUX_AS_USER ?=
test-linux: linux-root ## Run provisioned Linux runtime, network, eBPF, Btrfs and Buildah tests
	$(CARGO) test --no-run --features ebpf --lib
	$(CARGO) test --no-run --features ebpf
	$(RUN_STARTED)
	RELIABURGER_RUNC_TESTS=1 RELIABURGER_NETNS_TESTS=1 RELIABURGER_EBPF_TESTS=1 RELIABURGER_BTRFS_TESTS=1 RELIABURGER_BUILDAH_TESTS=1 RELIABURGER_CGROUP_TESTS=1 RELIABURGER_NODE_PRESSURE_TESTS=1 RELIABURGER_BUN_BINARY="$(TARGET_DIR)/debug/bun" $(TMP_GUARD_RUN) $(WITH_TEST_IMAGES) $(NEXTEST) --features ebpf --run-ignored=only -E '(binary(ebpf) | binary(build) | binary(node_pressure) | binary(test_storage) | binary(owned_network) | binary(owned_runc) | binary(kubernetes_demo) | test(/^grill::(volume|image)::(retire::)?tests::/) | test(/(runc_|netns|btrfs_|cgroup_|identity_dir_is_tmpfs|pinned_images_serve|resident_code::|drain_exit_on_)/)) & not binary(oci_crash) & !test(/^actual_(host_reboot|bun_kernel_discovery_host_reboot)/) & !test(=a_container_reaches_a_same_node_host_app_through_its_vip) $(LINUX_EXCLUDE)' || { $(LEFTOVER_CHECK); exit 1; }
	$(LEFTOVER_CHECK)

linux-root:
	@if [ "$$(id -u)" != 0 ] && [ -z "$(LINUX_AS_USER)" ]; then \
		echo "make test-linux needs root for its cgroup, runc and network tests; run it as CI does:" >&2; \
		echo "  scripts/ci/as-root systemd-run --scope --quiet -p Delegate=yes make test-linux" >&2; \
		echo "or set LINUX_AS_USER=1 to run it as $$(id -un) anyway" >&2; \
		exit 1; \
	fi

# The same split build as test-linux: in CI this is the 24.04 privileged
# job's first, cold build, and a parallel build of the lib beside its lib
# tests lost that job's runner (#1943).
test-rootless-runc: ## Prove rootless runc networking and port adoption as a non-root user
	$(CARGO) test --no-run --features ebpf --lib
	$(CARGO) test --no-run --features ebpf
	$(RUN_STARTED)
	RELIABURGER_ROOTLESS_RUNC_TESTS=1 $(TMP_GUARD_RUN) $(NEXTEST) --features ebpf --run-ignored=only -E 'binary(owned_rootless) | test(normal_rootless_bun)' || { $(LEFTOVER_CHECK); exit 1; }
	$(LEFTOVER_CHECK)

# The four wiped-voter tests in binary(council_disaster_recovery) belong to
# `make test-wiped-voter-probes`, which CI doesn't run: one fails on purpose
# until a voter that returns with an empty data directory is handled, and the
# others go into this gate together with that fix. So it leaves them out by name.
test-cluster: ## Run all real multi-node cluster acceptance suites and the scripted feature demos
	$(LIMA_FORWARDS_CHECK)
	$(RUN_STARTED)
	RELIABURGER_CLUSTER_TESTS=1 $(TMP_GUARD_RUN) $(NEXTEST) $(call only_test,cluster_failover) $(call only_test,cluster_gossip) $(call only_test,council_self_healing) $(call only_test,council_disaster_recovery) $(call only_test,placement) $(call only_test,cluster_task_arrays) $(call only_test,registry_durability) $(call only_test,demos) --run-ignored=only -E '(binary(cluster_failover) | binary(cluster_gossip) | binary(council_self_healing) | binary(council_disaster_recovery) | binary(placement) | binary(cluster_task_arrays) | binary(registry_durability) | binary(demos)) & !test(/^(drain_exit_on_a_loop_volume|btrfs_drain_exit)_/) & !test(=a_voter_that_returns_with_an_empty_data_directory_cannot_lose_an_accepted_change) & !test(=a_leader_keeps_serving_when_a_voter_returns_with_an_empty_data_directory) & !test(=a_wiped_voter_enrolled_under_a_new_name_takes_the_dead_seat_and_nothing_is_lost) & !test(=a_wiped_voter_enrolled_under_a_new_name_and_address_takes_the_dead_seat_and_nothing_is_lost)' || { $(LEFTOVER_CHECK); exit 1; }
	$(LEFTOVER_CHECK)

test-wiped-voter-probes: ## Run the four tests for a council voter that returns with an empty data directory; one fails on purpose until that is fixed, and CI doesn't run them
	$(RUN_STARTED)
	RELIABURGER_CLUSTER_TESTS=1 $(TMP_GUARD_RUN) $(NEXTEST) $(call only_test,council_disaster_recovery) --run-ignored=only --no-fail-fast -E 'test(=a_voter_that_returns_with_an_empty_data_directory_cannot_lose_an_accepted_change) | test(=a_leader_keeps_serving_when_a_voter_returns_with_an_empty_data_directory) | test(=a_wiped_voter_enrolled_under_a_new_name_takes_the_dead_seat_and_nothing_is_lost) | test(=a_wiped_voter_enrolled_under_a_new_name_and_address_takes_the_dead_seat_and_nothing_is_lost)' || { $(LEFTOVER_CHECK); exit 1; }
	$(LEFTOVER_CHECK)

test-failover-bridge: ## Run the failover address test on a real bridge (#2109): root, creates network namespaces and interfaces, so only in a throwaway VM
	$(RUN_STARTED)
	RELIABURGER_BRIDGE_TESTS=1 $(TMP_GUARD_RUN) $(NEXTEST) --test failover_address --run-ignored=only || { $(LEFTOVER_CHECK); exit 1; }
	$(LEFTOVER_CHECK)

test-acme: ## Run the ACME certificate tests against Pebble, Let's Encrypt's test CA (#1667); fetches the pinned Pebble binaries first
	$(RUN_STARTED)
	RELIABURGER_PEBBLE_DIR="$$(scripts/pebble/fetch.sh)" $(TMP_GUARD_RUN) $(NEXTEST) $(call only_test,acme_pebble) --run-ignored=only -E 'binary(acme_pebble)' || { $(LEFTOVER_CHECK); exit 1; }
	$(LEFTOVER_CHECK)

test-hollow: ## Run the 20-node hollow-node harness check (#1401), the 100-node, 1,000-app summary budget and the 500-worker report storm (#1411); measured fleets run through scripts/release/qualify-hollow-nodes.sh
	$(RUN_STARTED)
	$(TMP_GUARD_RUN) $(NEXTEST) $(call only_test,hollow_nodes) $(call only_test,reporting_tcp) --run-ignored=only -E '(binary(hollow_nodes) & (test(twenty_hollow_nodes) | test(a_hundred_hollow_nodes))) | (binary(reporting_tcp) & test(five_hundred_workers))' || { $(LEFTOVER_CHECK); exit 1; }
	$(LEFTOVER_CHECK)

test-upgrade: ## Run all real-binary self-upgrade acceptance tests
	$(LIMA_FORWARDS_CHECK)
	$(RUN_STARTED)
	RELIABURGER_UPGRADE_TESTS=1 $(TMP_GUARD_RUN) $(NEXTEST) $(call only_test,self_upgrade) $(call only_test,self_upgrade_cluster) --run-ignored=only -E 'binary(self_upgrade) | binary(self_upgrade_cluster)' || { $(LEFTOVER_CHECK); exit 1; }
	$(LEFTOVER_CHECK)

test-upgrade-node: ## Run only the single-node self-upgrade tests
	$(LIMA_FORWARDS_CHECK)
	$(RUN_STARTED)
	RELIABURGER_UPGRADE_TESTS=1 $(TMP_GUARD_RUN) $(NEXTEST) $(call only_test,self_upgrade) --run-ignored=only -E 'binary(self_upgrade)' || { $(LEFTOVER_CHECK); exit 1; }
	$(LEFTOVER_CHECK)

test-upgrade-cluster: ## Run only the cluster self-upgrade tests
	$(LIMA_FORWARDS_CHECK)
	$(RUN_STARTED)
	RELIABURGER_UPGRADE_TESTS=1 $(TMP_GUARD_RUN) $(NEXTEST) $(call only_test,self_upgrade_cluster) --run-ignored=only -E 'binary(self_upgrade_cluster)' || { $(LEFTOVER_CHECK); exit 1; }
	$(LEFTOVER_CHECK)

test-apple: ## Run deferred Apple adapter development tests on Apple silicon
	RELIABURGER_APPLE_CONTAINER_TESTS=1 $(TMP_GUARD) $(NEXTEST) --lib --run-ignored=only -E 'test(/^grill::apple::tests::/)'

test-standard-clients: ## Push and pull through Pickle's TLS listener with docker, podman, skopeo and crane (Linux; prepare with scripts/standard-clients-host.sh)
	scripts/standard-clients-host.sh
	$(RUN_STARTED)
	$(TMP_GUARD_RUN) $(NEXTEST) $(call only_test,suite) --run-ignored=only -E 'binary(suite) & test(/^registry_standard_clients::/)' || { $(LEFTOVER_CHECK); exit 1; }
	$(LEFTOVER_CHECK)

# The agent gym (#1086): every scenario on fresh local clusters, scored against
# ground truth. The default solver is the scripted baseline, which costs
# nothing; GYM_SOLVER=command:PROGRAM plugs in an agent, which costs API spend,
# so no CI job runs this. Results and the Markdown record land in GYM_OUT.
GYM_SOLVER ?= scripted
GYM_RUNS ?= 1
GYM_PORT_BASE ?= 29400
GYM_OUT ?= target/gym/$(shell date -u +%Y%m%dT%H%M%SZ)
test-gym: ## Run the agent gym's scenarios on throwaway local clusters (#1086); GYM_SOLVER=command:PROGRAM runs an agent instead of the baseline
	python3 scripts/release/require_python.py
	$(CARGO) build --locked --bin relish --bin bun --bin testapp
	python3 scripts/gym/gym.py run --solver '$(GYM_SOLVER)' --runs $(GYM_RUNS) --port-base $(GYM_PORT_BASE) --out '$(GYM_OUT)'

# `relish gym run` (#1683), tested by the gym: the baseline over every
# scenario on a fresh local cluster, then a Ctrl-C mid-run, each followed by a
# check that no fault, gym app or solver token is left. No API spend.
test-gym-user: ## Test `relish gym run` on a throwaway local cluster (#1683): the baseline, then Ctrl-C mid-run, checking cleanup
	python3 scripts/release/require_python.py
	$(CARGO) build --locked --bin relish --bin bun --bin testapp
	python3 scripts/gym/gym.py user --port-base $(GYM_PORT_BASE) --out '$(GYM_OUT)/user'

test-gpu: ## Detect a real NVIDIA GPU (needs the GPU and nvidia-smi)
	RELIABURGER_GPU_TESTS=1 $(TMP_GUARD) $(NEXTEST) --lib --run-ignored=only -E 'test(=bun::gpu::tests::nvidia_detector_finds_hardware)'

test-s3: ## Export and search logs, round-trip a council backup, interrupt a volume-snapshot upload and restore a volume through a throwaway local S3 server, or a real bucket with RELIABURGER_TEST_S3_URL=s3://bucket/prefix and AWS credentials
	$(TMP_GUARD) scripts/test-s3.sh $(NEXTEST) --lib --run-ignored=only -E 'test(=ketchup::export::tests::export_to_real_s3_manual) | test(=ketchup::remote_query::tests::logs_search_reads_an_s3_archive) | test(=council::backup::tests::council_backup_round_trips_through_real_s3) | test(=bun::snapshot_worker::tests::an_interrupted_s3_upload_restarts_cleanly) | test(=cluster::move_guard::tests::a_restore_round_trips_through_real_s3)'

check: ## Type-check without producing binaries (fast)
	$(CARGO) check

fmt: ## Format all Rust source with rustfmt
	$(CARGO) fmt

fmt-check: ## Check formatting without modifying files
	$(CARGO) fmt -- --check

lint: ## Run clippy for every target, with all features and with none, warnings as errors
	$(CARGO) clippy --all-targets --all-features -- -D warnings
	$(CARGO) clippy --all-targets --no-default-features -- -D warnings

# One Clippy pass for the macOS CI job. The `lint` job on Linux runs both
# passes over every target. What only macOS compiles is `cfg(target_os =
# "macos")` code and the `not(all(feature = "ebpf", target_os = "linux"))`
# fallbacks, and every feature leaves both in, so the all-features pass
# covers them. The code that only the no-features pass reaches is gated on a
# feature alone, and that compiles the same on Linux. It lints the library
# and the two binaries, not every target: Linux lints the test code, and
# every target means compiling every Linux-only test binary on a Mac too.
# Test code that only macOS compiles (the Apple runtime's tests, say) is
# built by `test-macos` but linted only by `make lint` on a Mac. Linting
# `bun` is its compile check on macOS; its tests run on Linux (#1720).
lint-macos: ## Run clippy once on the library, relish and bun, with all features (the macOS CI job; `lint` runs both passes on every target)
	$(CARGO) clippy --lib --bin relish --bin bun --all-features -- -D warnings

# The review date for every exception in .cargo/audit.toml (YYYY-MM-DD). Its
# "Next review:" line must name the same date; tests/suite/dependency_audit.rs
# checks. The latest review is docs/qualification/2026-12-07-dependency-exceptions-review.md.
AUDIT_REVIEW_DUE := 2027-02-10

audit: ## Fail on new RustSec findings or an expired advisory exception
	@today=$$(date -u +%Y%m%d); expiry=$(subst -,,$(AUDIT_REVIEW_DUE)); \
	if [ "$$today" -gt "$$expiry" ]; then \
		echo "dependency advisory exceptions expired on $(AUDIT_REVIEW_DUE); review .cargo/audit.toml" >&2; \
		exit 1; \
	fi
	$(CARGO) audit

# Reports, never fails: the lag is information for the release's refresh
# step (docs/releasing.md), not a gate. `--dry-run` leaves Cargo.lock alone.
outdated: ## Report crates that cargo update would move and those a major version behind (never fails)
	-$(CARGO) update --dry-run --verbose

bench: ## Run reproducible transport and 5-250 node gossip benchmarks, the 1k and 10k node scheduling pass, policy evaluation for 10-1,000 policies and the ingress drain tracker
	$(CARGO) bench --bench gossip
	$(CARGO) bench --bench scheduler
	$(CARGO) bench --bench policy
	$(CARGO) bench --bench wrapper_drains

bench-large: ## Run reproducible 500 and 1000 node gossip benchmarks
	$(CARGO) bench --bench gossip_large

bench-task-arrays: ## Run in-process task-array benchmarks (leader cost, pool overhead, fork/exec floor)
	$(CARGO) bench --bench task_arrays

# The instrumented lib tests (10 to 12 GB of rustc) build first, on their
# own, at full parallelism; the run then builds the rest, the lib (about
# 7 GB) first, since every other target links it. Built together they paged
# a 16 GB CI runner into a stall (#1943), and one build job instead took
# about 13 minutes (#1723). cargo-llvm-cov keeps --no-run for itself, so the
# build lists the lib tests instead of running them, and the profile the
# listing leaves is deleted before the run. One report call writes the lcov
# file and then checks the floor: each call merges every profile and reads
# every binary's coverage map again, about two minutes on CI (plan
# 2026-11-06, F3). The run takes eight test threads, twice a hosted runner's
# four vCPUs: most tests wait on timers, sockets and child processes, and at
# four the runner's load stayed at 2 to 5 (#1723). Heavy tests keep their
# nextest test groups. scripts/ci/coverage_owner.py pins this recipe, so CI's
# evidence owner runs exactly these stages.
coverage: ## Run the portable suite once under line coverage, write the lcov report and enforce the floor
	$(CARGO) llvm-cov clean --workspace
	$(CARGO) llvm-cov --no-report test --lib -- --list
	$(CARGO) llvm-cov clean --profraw-only
	$(CARGO) llvm-cov --no-report nextest --profile $(NEXTEST_PROFILE) --no-tests=fail --test-threads=8
	mkdir -p target/coverage
	$(COVERAGE_REPORT) --lcov --output-path target/coverage/lcov.info --fail-under-lines $(COVERAGE_MIN_LINES)

# CI writes the HTML on pushes to main and the nightly only (D5).
coverage-html: ## Write the HTML coverage report from the last make coverage run
	$(COVERAGE_REPORT) --html --output-dir target/coverage/html

rollout-demo: ## Roll an app forward, roll it back, and watch a bad version roll back by itself
	scripts/demo/rollout.sh

gitops-demo: ## Sync a one-node cluster from a file:// Git repository
	scripts/demo/gitops.sh

observability-demo: build ## Start bun, collect metrics, query them, show dashboard
	./scripts/observability-demo.sh

kubernetes-demo: build ## Demo Kubernetes YAML import/export round-trip
	./scripts/kubernetes-yamls-demo.sh

toml-demo: build ## Demo config tooling (lint, fmt, compile, diff)
	./scripts/relish-toml-demo.sh

test-ci-scripts: ## Test the CI scripts: job selection, ignored-test owners, filter test names and JUnit keeping, the agent gym's scorer and runner, the website's agent recordings, the appliance image's scripts, the test-image mirror and the planted bugs
	python3 scripts/release/require_python.py
	$(TMP_GUARD) python3 -m unittest discover -s scripts/ci -p 'test_*.py'
	python3 scripts/ci/filter_names.py
	$(TMP_GUARD) python3 -m unittest discover -s scripts/release -p 'test_*.py'
	$(TMP_GUARD) python3 -m unittest discover -s scripts/gym -p 'test_*.py'
	$(TMP_GUARD) python3 -m unittest discover -s scripts/record -p 'test_*.py'
	$(TMP_GUARD) python3 -m unittest discover -s image/tests -p 'test_*.py'
	$(TMP_GUARD) python3 -m unittest discover -s scripts/test-images -p 'test_*.py'
	$(TMP_GUARD) python3 -m unittest discover -s scripts/torture -p 'test_*.py'

# Builds in a worktree beside this checkout, never in it. A Makefile override
# such as PLANTED_FLAGS='--cargo "cargo +1.98.0"' reaches the script.
check-planted: ## Check that every planted bug in scripts/torture/planted still compiles (several cargo checks)
	python3 scripts/torture/planted.py compile $(PLANTED_FLAGS)

check-ignored: ## Fail when an #[ignore] reason names no gate, script, fixture parent or issue
	python3 scripts/ci/ignored_owners.py reasons

# The checks that take seconds come first, so a format slip or an unowned
# #[ignore] fails before Clippy and the suite compile anything (#1724). Make
# runs prerequisites in the order listed unless you pass -j.
ci: fmt-check check-ignored test-ci-scripts lint test test-doc ## Run the portable CI checks, quickest first

ci-bench: ci bench ## Run the portable CI checks, then the 5-250 node gossip benchmarks (no privileged, cluster or upgrade suites)

reference-commands: ## Regenerate the relish command list in docs/manual/13_reference.md from the CLI definition
	RELIABURGER_UPDATE_REFERENCE=1 $(CARGO) test --bin relish reference_command_list_matches_the_cli

features-page: ## Regenerate the website's feature status page (docs/website/features.html) from docs/features.toml
	python3 scripts/ci/features_page.py write

mcp-registry-publish: ## Check a promoted release's MCP Registry entry and publish it (maintainer only): make mcp-registry-publish TAG=v0.3.4
	$(if $(TAG),,$(error usage: make mcp-registry-publish TAG=v0.3.4))
	python3 scripts/release/mcp_registry_publish.py --tag "$(TAG)"

agent-docs: features-page ## Regenerate the agent-facing files from the manual's agent chapter, and every website page's Markdown copy
	RELIABURGER_UPDATE_AGENT_DOCS=1 $(CARGO) test --test suite -- --exact \
		agent_docs::every_agent_facing_file_matches_the_chapter \
		website_markdown::every_page_has_a_current_markdown_copy

# --- Fuzzing (#1398) ---
#
# One cargo-fuzz target per decoder that reads bytes from another machine;
# the bodies are in src/fuzz/. Fuzzing needs nightly Rust and cargo-fuzz.
# The corpus checks run the same bodies on stable and are part of `make test`.
# New inputs libFuzzer finds go to fuzz/target/corpus/, never into the
# checked-in seeds; crashes go to fuzz/artifacts/<target>/.
# fuzz.yml pins a dated nightly here so its build cache stays valid.
FUZZ_TOOLCHAIN ?= nightly
# Coverage instrumentation only on reliaburger and the parsers the decoders
# run through (#1953): the whole dependency tree was 15.3 million counters,
# which libFuzzer scans after every input. Narrowed, each target runs about
# 3.5 times as many inputs a second. fuzz/rustc-coverage.sh holds the list.
# Empty instruments everything.
FUZZ_RUSTC_WRAPPER ?= $(CURDIR)/fuzz/rustc-coverage.sh
# Cargo doesn't fingerprint a RUSTC_WRAPPER, so a changed list (or a build
# from before the wrapper) would reuse crates instrumented the old way. A
# cfg named after the wrapper's checksum puts it in every crate's RUSTFLAGS,
# which Cargo does fingerprint; nothing reads the cfg.
FUZZ_COVERAGE_ID = $(if $(FUZZ_RUSTC_WRAPPER),$(shell cksum < $(FUZZ_RUSTC_WRAPPER) | cut -d' ' -f1),all)
FUZZ_COVERAGE_CFG = fuzz_coverage_$(FUZZ_COVERAGE_ID)
FUZZ = RUSTC_WRAPPER=$(FUZZ_RUSTC_WRAPPER) \
	RUSTFLAGS="$$RUSTFLAGS --cfg=$(FUZZ_COVERAGE_CFG) --check-cfg=cfg($(FUZZ_COVERAGE_CFG))" \
	$(CARGO) +$(FUZZ_TOOLCHAIN) fuzz
FUZZ_SECONDS ?= 10
# cargo-fuzz defaults --target to the triple it was built for; a prebuilt
# musl cargo-fuzz then asks for a static CRT that AddressSanitizer refuses.
# Name the nightly toolchain's own host instead.
FUZZ_TARGET ?= $(shell $(CARGO) +$(FUZZ_TOOLCHAIN) -vV 2>/dev/null | sed -n 's/^host: //p')
# cargo-fuzz compiles each crate as one codegen unit unless told otherwise.
# As one sanitized LLVM module, reliaburger took 31 GB in a single rustc,
# and the 16 GB hosted runner was reclaimed mid-build (#1839). With 64 units
# and four jobs the build peaked at 12.3 GB (16 units: 16.1 GB), at some cost
# in executions per second. `run` must pass the same value, or its RUSTFLAGS
# differ and it rebuilds everything.
FUZZ_CODEGEN_UNITS ?= 64
FUZZ_TARGETS = $(sort $(basename $(notdir $(wildcard fuzz/fuzz_targets/*.rs))))

fuzz-tools: ## Check that nightly Rust and cargo-fuzz are installed, and say how to get them
	@$(CARGO) +$(FUZZ_TOOLCHAIN) --version >/dev/null 2>&1 || { \
		echo "fuzzing needs Rust $(FUZZ_TOOLCHAIN): rustup toolchain install $(FUZZ_TOOLCHAIN) --profile minimal" >&2; exit 1; }
	@$(FUZZ) --version >/dev/null 2>&1 || { \
		echo "fuzzing needs cargo-fuzz: cargo install cargo-fuzz --locked" >&2; exit 1; }

fuzz-build: fuzz-tools ## Build every fuzz target (nightly, cargo-fuzz)
	$(FUZZ) build --target $(FUZZ_TARGET) --codegen-units $(FUZZ_CODEGEN_UNITS)

fuzz-smoke: fuzz-build ## Run every fuzz target for FUZZ_SECONDS (default 10) each; fails if any crashes
	@failed=""; for target in $(FUZZ_TARGETS); do \
		mkdir -p fuzz/target/corpus/$$target fuzz/target/logs; \
		echo "fuzz: $$target for $(FUZZ_SECONDS)s (log: fuzz/target/logs/$$target.log)"; \
		$(FUZZ) run --target $(FUZZ_TARGET) --codegen-units $(FUZZ_CODEGEN_UNITS) $$target fuzz/target/corpus/$$target fuzz/corpus/$$target -- \
			-max_total_time=$(FUZZ_SECONDS) -print_final_stats=1 \
			>fuzz/target/logs/$$target.log 2>&1 || failed="$$failed $$target"; \
		grep -E '^#[0-9]+.*(DONE|cov:)' fuzz/target/logs/$$target.log | tail -n 1; \
	done; \
	if [ -n "$$failed" ]; then echo "fuzz: crashed:$$failed (inputs in fuzz/artifacts/)" >&2; exit 1; fi

fuzz-corpus-check: ## Run every fuzz target body over its seeds and checked-in corpus on stable
	$(NEXTEST) --lib -E 'test(/^fuzz::/)'

fuzz-corpus-seed: ## Write the fixture seeds into fuzz/corpus/ (after a format change)
	RELIABURGER_UPDATE_FUZZ_CORPUS=1 $(NEXTEST) --lib -E 'test(=fuzz::tests::fixture_seeds_are_in_the_checked_in_corpus)'

# --- Documentation targets ---

QUARTO = quarto render docs/_quarto --to pdf

pdf: ## Build all PDFs
	$(QUARTO) --profile book
	$(QUARTO) --profile design
	$(QUARTO) --profile whitepaper
	$(QUARTO) --profile roadmap

# --- Stats ---

loc: ## Count lines of tracked .rs, .md, and .toml files
	@scripts/loc.sh

# --- Housekeeping ---

clean: ## Remove build artefacts and generated files
	$(CARGO) clean
	rm -rf docs/_book docs/_quarto/.quarto

help: ## Show this help
	@grep -E '^[a-zA-Z_-]+:.*?## .*$$' $(MAKEFILE_LIST) | \
		awk 'BEGIN {FS = ":.*?## "}; {printf "  make %-12s %s\n", $$1, $$2}'

.PHONY: test-contract-boundaries
test-contract-boundaries: ## Run the actual-source optimized cron boundary contract
	$(NEXTEST) --manifest-path tests/contracts/cron/Cargo.toml --config-file tests/contracts/cron/nextest.toml --release --locked
