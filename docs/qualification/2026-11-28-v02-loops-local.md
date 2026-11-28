# V02 loop bounds on one Mac Studio, 0d207373 (28 Nov 2026)

Lane D of the V02 qualification
([#287](https://github.com/reliaburger/reliaburger/issues/287), second bullet),
the second local run on the Mac Studio with
[`qualify-v02-loops-local.sh`](../../scripts/release/qualify-v02-loops-local.sh),
on the 0.3.4 train. The [24 Nov record](2026-11-24-v02-loops-local.md) is the
first. It lost its macOS lanes to a busy host and asked for a rerun on a
quiet one.

**Result: PASS, after a clean macOS rerun of the two lanes that failed.**
This time the host was quiet: no agents ran, and the run held the quiet lock.
79 tests across 13 lanes ran 6,197 times. Five runs failed, in three tests,
all on macOS. All five were port collisions with the Lima VM's lanes. Lima's
fallback port-forwarding rule put each port a guest test bound onto the Mac's
`127.0.0.1`, and the Mac's tests lease from the same ports. None of them is a
product bug, and none is a 0.3.4 regression. The VM now keeps those ports to
itself. A clean rerun of the two macOS lanes on the same archive, with no VM
lanes alongside, passed 37 of 37 and 200 of 200. With that, every lane run
here has a bound.

## Environment

| Item | Value |
|---|---|
| Source | `0d2073733` on `release-1-3-4` (0.3.4 wave 4, [#2543](https://github.com/reliaburger/reliaburger/pull/2543)), before the CHANGELOG and profile merges |
| Runner | `scripts/release/qualify-v02-loops-local.sh --parallel --window 11h` (5h30m loops, `count` 200) |
| Host | Mac Studio (M5 Max), macOS 27.2, 18 cores, 128 GiB; rustc 1.99.1, nextest 0.9.151. Quiet: the run held the quiet lock, and no agent built or tested on the Mac |
| VM | Lima 2.2.1, `reliaburger-test`: aarch64, 8 CPUs, 39 GiB, kernel 6.8.0-151-generic; rustc 1.99.1, nextest 0.9.152. No `portForwards` rule during the run |
| Time | 2026-11-28 04:36 GMT to 15:26 GMT (10 h 49 min). Archives built by 04:40 |
| Rerun | 2026-11-28 15:41 GMT to 21:20 GMT, macOS only, the same archive, holding the quiet lock: `test-upgrade-cluster` for 5h30m and `registry-new-leader` ×200 side by side, as the script's upgrade and cluster queues run them |
| Evidence | `/var/tmp/reliaburger-v02-loops-034/` and `/var/tmp/reliaburger-v02-loops-034-macos-rerun/` on the Studio: each lane's `loop.log`, `junit.xml`, `summary.md` and `lane.sh`, `environment.txt` and `schedule.log`. Kept here: the [combined summary](2026-11-28-v02-loops-local/per-test.md), the [rerun's summaries](2026-11-28-v02-loops-local/rerun-per-test.md) and the [Lima log lines](2026-11-28-v02-loops-local/lima-forwards.txt) |

## Results

One row per lane. Every test in a lane ran the same number of times; the
[per-test table](2026-11-28-v02-loops-local/per-test.md) names each one.

| Lane | Platform | Loop | Tests | Runs per test | Failures | 95% bound (rule of three) |
|---|---|---|---|---|---|---|
| `test-upgrade-node` | macOS | 5h12m | 9 | 97 | 0 | < 3.09% |
| | arm64 | 5h19m | 9 | 134 | 0 | < 2.24% |
| `test-upgrade-cluster` | macOS | 5h29m | 11 | 35 | 2, in two tests | nine tests < 8.57%; two failed |
| | macOS, rerun | 5h38m | 11 | 37 | 0 | < 8.11% |
| | arm64 | 5h22m | 11 | 43 | 0 | < 6.98% |
| `council_disaster_recovery` | arm64 | 3h08m | 10 | 106 | 0 | < 2.83% |
| `cluster_failover` | arm64 | 3h11m | 20 | 20 | 0 | < 15.00% |
| `registry-lease-expiry` ×200 | macOS, arm64 | | 1 | 200 | 0 | < 1.50% |
| `registry-new-leader` ×200 | macOS | | 1 | 200 | 3 | failed |
| | macOS, rerun | | 1 | 200 | 0 | < 1.50% |
| | arm64 | | 1 | 200 | 0 | < 1.50% |
| `export-lock-checkpoint` ×200 | macOS, arm64 | | 2 | 200 | 0 | < 1.50% |
| `test-storage-owner-death` ×200, as root on Btrfs | arm64 | | 1 | 200 | 0 | < 1.50% |

The time-boxed loops are shorter than GitHub's 5h30m because `--window 11h`
fitted each host's queues into eleven hours, builds included. The rerun's
`test-upgrade-cluster` loop got the full 5h30m. Its last iteration finished
after the deadline, so the lane took 5h38m. The council lanes run on arm64
here, where the workflow runs them on x86-64.

### The skipped lanes

As on 24 Nov: the Studio has no x86-64 host, so
[`v02-loop-lanes-local.json`](../../scripts/release/v02-loop-lanes-local.json)
skips all eight x86-64 lanes, and the summary lists them as skipped. On
GitHub those run on `ubuntu-latest`. This record bounds nothing on x86-64.

## The failures

All five failures are the same collision.
[`bun_process.rs`](../../tests/support/bun_process.rs) leases every fixture
port from `TEST_PORTS` (27000–29999) with a lock file in `$TMPDIR`. A lease
keeps out only processes that check the same directory. The Mac and the VM
each have their own, and with `--parallel` the VM's lanes run beside the
Mac's on the same ranges. `reliaburger-test` had no `portForwards` rule, so
Lima's built-in fallback forwarded every port a guest process bound on
loopback, TCP and UDP, to the same port on the Mac's `127.0.0.1`. When a
guest test bound a port, Lima's host agent held that port on the Mac until
the guest let it go. No lease covered it.

Each failure lines up with a "Forwarding TCP from 127.0.0.1:PORT" window in
the host agent's log ([lines kept here](2026-11-28-v02-loops-local/lima-forwards.txt)).
All five fell between 06:58 and 07:33 GMT, while the VM ran its
`test-upgrade-cluster` and `registry-new-leader` lanes.

### 1. `self_upgrade_cluster::version_form_rolls_the_nodes_platform_build_countersigned_by_relish`, macOS, 1 of 35

Started 06:58:39 GMT. It failed at `tests/self_upgrade_cluster.rs:707:17`,
"timed out watching the upgrade", after 260 s, with every node on v0.1.0 and
the run `Paused`: "node n1 reverted the upgrade (came back on v0.1.0)".

n1's gossip port was 28014, so its Raft port was 29014 (the harness puts Raft
1000 above gossip). After the upgrade exec, each v0.2.0 boot exited with
`failed to start cluster runtime: Address already in use`. After three boots
the binary reverted. Lima forwarded 29014 from 06:59:13 to 06:59:57, and n1's
`Failed` phase is stamped 06:59:59, the moment the revert's boot could bind
the port again. One more sign of the forward: one node's Raft log has
"dropping oversized frame: 352518912 bytes". 352518912 is `0x15030300`, the header of a
TLS alert. A Mac peer dialling 29014 reached a guest process that speaks TLS,
through Lima's proxy.

### 2. `self_upgrade_cluster::a_registry_outage_at_directive_time_does_not_pause_the_upgrade`, macOS, 1 of 35

Started 07:30:59 GMT. It failed at `tests/self_upgrade_cluster.rs:1814:5`,
"the outage paused the upgrade", `left: "Paused"`, `right: "Completed"`, after
106 s. The registry outage itself went as the test intends: directives were
retried, two nodes upgraded and committed. The last node, on API port 28758,
then failed three boots with `failed to bind Bun API on 127.0.0.1:28758:
Address already in use` and reverted. Lima forwarded 28758 from 07:31:59 to
07:32:42, and the node's revert boot bound 28758 right after the forward
closed.

### 3. `registry_recovery::new_leader_retains_registry_cleanup_until_the_killed_writer_returns`, macOS, 3 of 200

Each failed at `tests/support/bun_process.rs:199:13` after about 44 s, when a
restarted Bun exited at once:

- Started 06:58:43: `reporting bind failed ... failed to bind TCP on
  127.0.0.1:27464`. Lima forwarded 27464 from 06:59:14 to 07:00:06.
- Started 07:01:42: the same on 127.0.0.1:28236. Lima forwarded 28236 from
  07:01:49 to 07:02:36.
- Started 07:30:07: `failed to start cluster runtime: Address already in
  use`, with no port named. The time fits the same pattern, but the record
  can't prove it.

### Why not a regression

The 0.3.4 batch changed the upgrade path these tests use. Boot counting moved
before the config is read
([#2415](https://github.com/reliaburger/reliaburger/issues/2415)), and probes
and directives got bounds
([#2416](https://github.com/reliaburger/reliaburger/issues/2416)). Neither
changes this outcome. A bind fails after startup recovery has counted the
boot, and that was already true in 0.3.3. With the harness's 200 ms respawn,
three boots take about a second, so any port held through a restart reverts
the upgrade in both versions. The VM's lanes ran beside the Mac's on 24 Nov
too. That record's macOS collision with no known holder (28792, in
`paused_upgrade_can_be_aborted_or_replaced_by_a_rollback`) was probably
the same forwarding, and the ones it put down to agents' test runs may have
been too. The host agent's log no longer
reaches back that far to show it.

## The fix

- With `--parallel`, `qualify-v02-loops-local.sh` now asks
  [`lima_forwards.py`](../../scripts/release/lima_forwards.py) whether each VM
  forwards 10000–14999 or 27000–29999. If one does, it refuses, and prints
  the rule to add.
- `reliaburger-test`'s `lima.yaml` now has that rule, and the VM was
  restarted at 15:27 GMT:

  ```yaml
  portForwards:
  - guestIP: "127.0.0.1"
    guestPortRange: [10000, 29999]
    proto: any
    ignore: true
  ```

  The first attempt used `guestIP: "0.0.0.0"`. Lima 2.2 stores that with
  `guestIPMustBeZero: true`, so it covers only processes that bind every
  address, and the Mac still couldn't bind a port a guest held on
  `127.0.0.1`. The checker refused that form. Once the rule above was in
  place, guest listeners on 28123 and 12000 logged "Not forwarding", and the
  Mac bound both ports, over TCP and UDP.
- Restarting the VM truncated `ha.stderr.log`, so the
  [log lines kept here](2026-11-28-v02-loops-local/lima-forwards.txt) are
  transcribed from a reading taken before the restart.

[testing.md](../testing.md#loops-on-one-mac) explains the rule, and
[flakes.md](../flakes.md) records the three tests.

## The clean rerun

The two failing macOS lanes ran again on the same archive (`0d2073733`),
holding the quiet lock, with the VM idle. `test-upgrade-cluster` ran for
5h30m and `registry-new-leader` ×200 ran beside it, in the same queues the
script would use.

| Lane | Runs per test | Failures | 95% bound |
|---|---|---|---|
| `test-upgrade-cluster`, 11 tests | 37 | 0 | < 8.11% |
| `registry-new-leader` | 200 | 0 | < 1.50% |

The two upgrade tests that failed passed all 37 runs, and so did the
`registry_recovery` test that failed 3 of 200, which passed 200.

## What this record supports

- On macOS and arm64, the bounds in the results table, taking the rerun rows
  for `test-upgrade-cluster` and `registry-new-leader` on macOS. The macOS
  upgrade lanes now have bounds on a quiet host, which the 24 Nov record
  couldn't give.
- No new product issue, and no 0.3.4 regression in the upgrade path.
- Nothing on x86-64.

The next local run can use `--parallel` with a VM that passes the new check.
A VM that doesn't pass it is refused before anything is built.
