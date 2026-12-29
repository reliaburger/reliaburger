# The failover-recovery profile: its first records, Mac and Linux

29 December 2026. The 0.4.2 plan's gate row "`failover-recovery` profile:
Bun crashes at each phase, a leader change, the zombie home, the home
returning mid-failover; quickstart and Linux, record per platform", and
spike F1's m3 (a grant that lands after the failover), as
`scripts/release/qualify-failover-recovery.sh`. Part of
[#2114](https://github.com/reliaburger/reliaburger/issues/2114).

**Verdict: PASS on both platforms, 12 of 12 scenarios each**, after the
profile's first runs found a product bug, fixed in the same change
([#3341](https://github.com/reliaburger/reliaburger/issues/3341)), and a
harness bug the soak's lanes shared (below).

These are development runs, not a candidate's: they qualify the profile and
the train's failover, and a release gate runs the same script against the
staged candidate (`--base-url`), once on a Mac and once on a Linux host.

## What ran

- **The build.** `release-0-4-2` at `992b0235a` with this branch's fix for
  #3341 (`5a2826e2a`). Linux `bun` and `relish` built `--profile hollow
  --features ebpf` in a throwaway Ubuntu 26.04 Lima VM; the Mac's `relish`
  a debug build of the same tree. The quickstart's guest image is the
  signed 0.3.5 one (`RELIABURGER_DEV_GUEST_IMAGE`, SHA-256 `8101dc6e…`).
- **The script.** `qualify-failover-recovery.sh` and
  `failover_recovery.py` as committed on this branch, run from a copy so
  edits couldn't reach a running script.
- **Mac.** macOS 27.3 on the Mac Studio (M5 Max), three quickstart VMs
  under Lima's VZ driver, 19:52 to 20:30 UTC.
- **Linux.** Ubuntu 26.04 (kernel 7.0) in a 6-CPU, 16 GiB Lima VM on the
  same Mac with nested virtualisation, three quickstart VMs under QEMU with
  KVM, 19:52 to 20:33 UTC. Both ran at once.

## Results

| Scenario | Served again, Mac / Linux | The check it's there for |
|---|---|---|
| `power-off` | 134 s / 133 s | baseline: 6 s lost by the ledger both times |
| `standby-crash-waiting` | 211 s / 213 s | one failover; the lost quorum restarts the leader's count |
| `standby-crash-activating` | 157 s / 160 s | crash in `activation-authorised`; app started, on the cut |
| `leader-crash-waiting` | 252 s / 251 s | decided 147 s / 145 s after the leader died (≥ 120 s) |
| `leader-crash-committing` | 160 s / 158 s | crash in `activation-authorised`; one failover record |
| `new-home-crash-serving` | 134 s / 133 s | crash in `completed`; one writer throughout |
| `old-home-crash-rejoining` | 131 s / 129 s | crash while `seeding`; current again after |
| `home-returns-waiting` | 39 s / 51 s | no failover; the home serves again |
| `home-returns-committing` | 129 s / 133 s | the old home's new boot never wrote |
| `zombie-partitioned` | 134 s / 133 s | last write 47 s / 49 s after the cut (lease: ≤ 60 s) |
| `zombie-hung-bun` | 131 s / 132 s | last write 43 s / 40 s after the cut |
| `late-grant` | 134 s / 136 s | last write 49 s / 45 s; a request caught in flight |

The leader decided 125 to 130 seconds after each loss (gossip's suspicion,
then `failover_after`'s 120 s), except where the scenario's fault restarted
its count. Every failover record calls its cut older than `max_loss`
(it counts the minutes the home lay dead), and every ledger lost 6 to 43
seconds: the soak's lane already records that gap.

## Findings

1. **#3341, an app failed over onto the same node a second time never
   started.** The scenarios chain on one cluster, so the third failover
   (node 1 → 3, 3 → 1, 1 → 3) went back to a node that had been a failover
   target before. The node heard of the first failover again, failed to
   make its long-gone copy live, left the replica out of that pass, and
   made the third failover's copy live with no size; every deploy then
   refused it ("volume /data already exists with size none"), and ten
   minutes later the failover was held for recovery. It happened on both
   platforms. The crash `standby-crash-activating` aimed at that moment
   wasn't needed: the Linux node's log shows the first error from the Bun
   about to be killed. Fixed in `5a2826e2a`: a target hears only of a
   replica's latest move, and a failover's copy waits for a pass that
   carries the app's spec.
2. **A loop-mounted Btrfs came back read-only after a power cut.** The
   `/etc/fstab` entry the soak's node-loss lanes and this profile write was
   mounted before systemd remounted the root read-write, so the loop device
   was read-only, and Bun refused to start (`cannot retire artifacts …:
   Read-only file system`). A harness bug, shared with the soak's
   `standby` and `failover` lanes: both entries now say
   `x-systemd.after=systemd-remount-fs.service`, and a test holds them to
   it.
3. **A standby's Bun crash while the home is dead costs the quorum.** On a
   three-node cluster, the home off and the standby's Bun restarting leave
   one voter: the leader steps down, and the next one counts
   `failover_after` from its own takeover, as spike F1 requires. The app
   served after about 210 s instead of 135 s. By design, within the bound.
4. **The profile's own timing.** On Linux, `relish local start` returned
   after the old home was already the standby again, so the first Linux run
   missed `old-home-crash-rejoining`'s phase (and failed it, as a missed
   phase should). The scenario now starts the VM with `limactl start` and
   crashes Bun as soon as the guest shows the copy it set aside.

The `late-grant` scenario can't show that the answer Bun read on thawing
was a renewal: `ss` sees only that a request to the leader's API awaited
its answer, and tokio may poll the request's 2 s timeout first. The
deterministic half is the unit test
`a_grant_that_lands_after_the_whole_silence_starts_nothing`.

## The records

### Mac


Started 2026-12-29T19:52:11Z, finished 2026-12-29T20:30:32Z. Verdict: **PASS** (0 failed).

- Platform: macOS 27.3 on arm64, quickstart VMs under Lima (VZ)
- relish: `target/debug/relish` (relish 0.4.2 (5a2826e))
- Node binaries: Linux `bun` and `relish`, `--profile hollow --features ebpf`
- Setup arguments: `none`
- Scenarios: power-off standby-crash-waiting standby-crash-activating leader-crash-waiting leader-crash-committing new-home-crash-serving old-home-crash-rejoining home-returns-waiting home-returns-committing zombie-partitioned zombie-hung-bun late-grant
- Evidence: kept on the Studio, not in the repository (`scenarios.jsonl` holds what each scenario saw)

| Check | Result | Detail |
|---|---|---|
| cluster | PASS | rb-f930740e8d4f-1, rb-f930740e8d4f-2, rb-f930740e8d4f-3 at 192.168.104.4, 192.168.104.1, 192.168.104.3, in 52 s |
| Btrfs volumes | PASS | rb-f930740e8d4f-1 and rb-f930740e8d4f-3 keep volumes on Btrfs at /var/lib/reliaburger-btrfs/volumes, labelled failover-recovery=yes |
| app | PASS | failover-ledger serves on rb-f930740e8d4f-1 with a current standby on rb-f930740e8d4f-3 |
| power-off | PASS | power-off on rb-f930740e8d4f-1; served again after 134 s, old home the standby again after 5 s. the failover record calls its cut older than max_loss (it counts the minutes the home lay dead); the ledger judges the loss |
| standby-crash-waiting | PASS | bun-kill on rb-f930740e8d4f-1; served again after 211 s, old home the standby again after 5 s. the failover record calls its cut older than max_loss (it counts the minutes the home lay dead); the ledger judges the loss |
| standby-crash-activating | PASS | bun-kill on rb-f930740e8d4f-3 (phase activation-authorised); served again after 157 s, old home the standby again after 5 s. the failover record calls its cut older than max_loss (it counts the minutes the home lay dead); the ledger judges the loss |
| leader-crash-waiting | PASS | bun-kill on rb-f930740e8d4f-2; served again after 252 s, old home the standby again after 5 s. the failover record calls its cut older than max_loss (it counts the minutes the home lay dead); the ledger judges the loss |
| leader-crash-committing | PASS | bun-kill on rb-f930740e8d4f-2 (phase activation-authorised); served again after 160 s, old home the standby again after 5 s. the failover record calls its cut older than max_loss (it counts the minutes the home lay dead); the ledger judges the loss |
| new-home-crash-serving | PASS | bun-kill on rb-f930740e8d4f-1 (phase completed); served again after 134 s, old home the standby again after 5 s. the failover record calls its cut older than max_loss (it counts the minutes the home lay dead); the ledger judges the loss |
| old-home-crash-rejoining | PASS | bun-kill on rb-f930740e8d4f-1 (phase seeding); served again after 131 s, old home the standby again after 5 s. the failover record calls its cut older than max_loss (it counts the minutes the home lay dead); the ledger judges the loss |
| home-returns-waiting | PASS | power-on on rb-f930740e8d4f-3; served again after 39 s, old home the standby again after - s. every check held |
| home-returns-committing | PASS | power-on on rb-f930740e8d4f-3 (phase activation-authorised); served again after 129 s, old home the standby again after 5 s. the failover record calls its cut older than max_loss (it counts the minutes the home lay dead); the ledger judges the loss |
| zombie-partitioned | PASS | partition on rb-f930740e8d4f-1; served again after 134 s, old home the standby again after 10 s. the failover record calls its cut older than max_loss (it counts the minutes the home lay dead); the ledger judges the loss |
| zombie-hung-bun | PASS | partition on rb-f930740e8d4f-3; served again after 131 s, old home the standby again after 5 s. the failover record calls its cut older than max_loss (it counts the minutes the home lay dead); the ledger judges the loss |
| late-grant | PASS | freeze on rb-f930740e8d4f-1; served again after 134 s, old home the standby again after 31 s. a request to the leader was in flight when Bun froze (`ss` can't tell a renewal from another call); its answer waited in the socket until Bun thawed; the failover record calls its cut older than max_loss (it counts the minutes the home lay dead); the ledger judges the loss |
| the cluster at the end | INFO | leader rb-f930740e8d4f-2; failover-ledger writing on rb-f930740e8d4f-3; standby {"node": "rb-f930740e8d4f-1", "state": "current", "max_loss_secs": 120, "copy_age_secs": 14, "reason": "default/failover-ledger failed over from rb-f930740e8d4f-1 to rb-f930740e8d4f-3; rb-f930740e8d4f-1 becomes its standby once it's back", "fits": true} |

#### What each scenario proves

- **power-off**: The baseline: the home loses power, the leader fails the app over to its standby once gossip has called the home dead for failover_after and the lease and its margin have passed, the app serves from the standby within its window, and the old home comes back as the standby.
- **standby-crash-waiting**: The standby's Bun crashes while the leader is still waiting out the home's silence. Its copy and its record survive the restart, and the failover still happens, once.
- **standby-crash-activating**: The standby's Bun crashes the moment the failover is committed, while it makes the cut the live volume and starts the app. The restarted Bun finishes the activation from its receipt, never on an empty volume, and the app starts once.
- **leader-crash-waiting**: A leader change mid-failover: the leader's Bun crashes just before it would decide. The next leader trusts no silence it didn't see: it counts failover_after again from its own takeover (spike F1's m4), then fails over once.
- **leader-crash-committing**: The leader's Bun crashes the moment its failover entry is committed, before it learns the outcome. The next leader reads the entry, writes no second one, and the app serves from the standby.
- **new-home-crash-serving**: The new home's Bun crashes once the app serves there, before the old home is back. The app keeps its one home and its epoch, and the old home still rejoins as the standby.
- **old-home-crash-rejoining**: The old home's Bun crashes while it's being made the standby again (its copy kept aside, an incremental send under way). It never starts the app, and becomes a current standby.
- **home-returns-waiting**: The home comes back before failover_after: nothing fails over, the home takes a fresh lease and runs the app again, and the standby stays the standby.
- **home-returns-committing**: The home comes back the moment the failover is committed, mid-failover. Its placement checkpoint still names it, but it never starts the app without a lease granted since this boot, and the leader refuses it one: it rejoins as the standby.
- **zombie-partitioned**: The zombie home: cut off from both peers with its Bun and its container running. Its workload owner stops the app by its writer lease, before the leader's wait for the lease and its margin ends, so there's never a second writer; healed, it rejoins as the standby.
- **zombie-hung-bun**: The zombie home with a hung Bun (SIGSTOP) as well as cut off: the workload owner outlives Bun and stops the app by the lease on its own.
- **late-grant**: Spike F1's m3: the home's Bun freezes with a renewal in flight and resumes only after the failover is committed, so the grant lands the instant it's back in touch, before it hears of the new placement. The lease runs from when the renewal was sent, so the late grant has already run out: nothing restarts on the old home.

### Linux


Started 2026-12-29T19:52:11Z, finished 2026-12-29T20:33:23Z. Verdict: **PASS** (0 failed).

- Platform: Linux 7.0.0-34-generic on aarch64, quickstart VMs under Lima (QEMU)
- relish: the Linux `relish` (relish 0.4.2), `--profile hollow --features ebpf`
- Node binaries: Linux `bun` and `relish`, `--profile hollow --features ebpf`
- Setup arguments: `none`
- Scenarios: power-off standby-crash-waiting standby-crash-activating leader-crash-waiting leader-crash-committing new-home-crash-serving old-home-crash-rejoining home-returns-waiting home-returns-committing zombie-partitioned zombie-hung-bun late-grant
- Evidence: kept on the Studio, not in the repository (`scenarios.jsonl` holds what each scenario saw)

| Check | Result | Detail |
|---|---|---|
| cluster | PASS | rb-cb2c02e8ca07-1, rb-cb2c02e8ca07-2, rb-cb2c02e8ca07-3 at 192.168.104.3, 192.168.104.4, 192.168.104.1, in 68 s |
| Btrfs volumes | PASS | rb-cb2c02e8ca07-1 and rb-cb2c02e8ca07-3 keep volumes on Btrfs at /var/lib/reliaburger-btrfs/volumes, labelled failover-recovery=yes |
| app | PASS | failover-ledger serves on rb-cb2c02e8ca07-1 with a current standby on rb-cb2c02e8ca07-3 |
| power-off | PASS | power-off on rb-cb2c02e8ca07-1; served again after 133 s, old home the standby again after 0 s. the failover record calls its cut older than max_loss (it counts the minutes the home lay dead); the ledger judges the loss |
| standby-crash-waiting | PASS | bun-kill on rb-cb2c02e8ca07-1; served again after 213 s, old home the standby again after 1 s. the failover record calls its cut older than max_loss (it counts the minutes the home lay dead); the ledger judges the loss |
| standby-crash-activating | PASS | bun-kill on rb-cb2c02e8ca07-3 (phase activation-authorised); served again after 160 s, old home the standby again after 5 s. the failover record calls its cut older than max_loss (it counts the minutes the home lay dead); the ledger judges the loss |
| leader-crash-waiting | PASS | bun-kill on rb-cb2c02e8ca07-1; served again after 251 s, old home the standby again after 0 s. the failover record calls its cut older than max_loss (it counts the minutes the home lay dead); the ledger judges the loss |
| leader-crash-committing | PASS | bun-kill on rb-cb2c02e8ca07-2 (phase activation-authorised); served again after 158 s, old home the standby again after 0 s. the failover record calls its cut older than max_loss (it counts the minutes the home lay dead); the ledger judges the loss |
| new-home-crash-serving | PASS | bun-kill on rb-cb2c02e8ca07-1 (phase completed); served again after 133 s, old home the standby again after 5 s. the failover record calls its cut older than max_loss (it counts the minutes the home lay dead); the ledger judges the loss |
| old-home-crash-rejoining | PASS | bun-kill on rb-cb2c02e8ca07-1 (phase seeding); served again after 129 s, old home the standby again after 72 s. the failover record calls its cut older than max_loss (it counts the minutes the home lay dead); the ledger judges the loss |
| home-returns-waiting | PASS | power-on on rb-cb2c02e8ca07-3; served again after 51 s, old home the standby again after - s. every check held |
| home-returns-committing | PASS | power-on on rb-cb2c02e8ca07-3 (phase activation-authorised); served again after 133 s, old home the standby again after 0 s. the failover record calls its cut older than max_loss (it counts the minutes the home lay dead); the ledger judges the loss |
| zombie-partitioned | PASS | partition on rb-cb2c02e8ca07-1; served again after 133 s, old home the standby again after 5 s. the failover record calls its cut older than max_loss (it counts the minutes the home lay dead); the ledger judges the loss |
| zombie-hung-bun | PASS | partition on rb-cb2c02e8ca07-3; served again after 132 s, old home the standby again after 10 s. the failover record calls its cut older than max_loss (it counts the minutes the home lay dead); the ledger judges the loss |
| late-grant | PASS | freeze on rb-cb2c02e8ca07-1; served again after 136 s, old home the standby again after 31 s. a request to the leader was in flight when Bun froze (`ss` can't tell a renewal from another call); its answer waited in the socket until Bun thawed; the failover record calls its cut older than max_loss (it counts the minutes the home lay dead); the ledger judges the loss |
| the cluster at the end | INFO | leader rb-cb2c02e8ca07-2; failover-ledger writing on rb-cb2c02e8ca07-3; standby {"node": "rb-cb2c02e8ca07-1", "state": "current", "max_loss_secs": 120, "copy_age_secs": 13, "reason": "default/failover-ledger failed over from rb-cb2c02e8ca07-1 to rb-cb2c02e8ca07-3; rb-cb2c02e8ca07-1 becomes its standby once it's back", "fits": true} |

#### What each scenario proves

- **power-off**: The baseline: the home loses power, the leader fails the app over to its standby once gossip has called the home dead for failover_after and the lease and its margin have passed, the app serves from the standby within its window, and the old home comes back as the standby.
- **standby-crash-waiting**: The standby's Bun crashes while the leader is still waiting out the home's silence. Its copy and its record survive the restart, and the failover still happens, once.
- **standby-crash-activating**: The standby's Bun crashes the moment the failover is committed, while it makes the cut the live volume and starts the app. The restarted Bun finishes the activation from its receipt, never on an empty volume, and the app starts once.
- **leader-crash-waiting**: A leader change mid-failover: the leader's Bun crashes just before it would decide. The next leader trusts no silence it didn't see: it counts failover_after again from its own takeover (spike F1's m4), then fails over once.
- **leader-crash-committing**: The leader's Bun crashes the moment its failover entry is committed, before it learns the outcome. The next leader reads the entry, writes no second one, and the app serves from the standby.
- **new-home-crash-serving**: The new home's Bun crashes once the app serves there, before the old home is back. The app keeps its one home and its epoch, and the old home still rejoins as the standby.
- **old-home-crash-rejoining**: The old home's Bun crashes while it's being made the standby again (its copy kept aside, an incremental send under way). It never starts the app, and becomes a current standby.
- **home-returns-waiting**: The home comes back before failover_after: nothing fails over, the home takes a fresh lease and runs the app again, and the standby stays the standby.
- **home-returns-committing**: The home comes back the moment the failover is committed, mid-failover. Its placement checkpoint still names it, but it never starts the app without a lease granted since this boot, and the leader refuses it one: it rejoins as the standby.
- **zombie-partitioned**: The zombie home: cut off from both peers with its Bun and its container running. Its workload owner stops the app by its writer lease, before the leader's wait for the lease and its margin ends, so there's never a second writer; healed, it rejoins as the standby.
- **zombie-hung-bun**: The zombie home with a hung Bun (SIGSTOP) as well as cut off: the workload owner outlives Bun and stops the app by the lease on its own.
- **late-grant**: Spike F1's m3: the home's Bun freezes with a renewal in flight and resumes only after the failover is committed, so the grant lands the instant it's back in touch, before it hears of the new placement. The lease runs from when the renewal was sent, so the late grant has already run out: nothing restarts on the old home.

## After the review: Linux again, 21:41 to 22:23 UTC

An independent review of the PR found that a source still acted on every
move away that had ended
([#3345](https://github.com/reliaburger/reliaburger/issues/3345): a replica
that came back to a node could have its live copy set aside as the old
move's tombstone, which affects cold moves since 0.4.1), and asked for
stronger checks. The fix and the checks are in `93000a824`:

- every scenario now reads the copies of the volume on both labelled nodes,
  not just the old home, and fails if any two writers' runs overlap in time
  across them; by the last scenario each node held six copies, and none
  overlapped;
- `home-returns-committing` fails, rather than passing, if it can't read
  the old home's new boot id;
- the fstab entry replaces an older one rather than keeping it.

The whole profile ran again on the Linux host with binaries built from
`93000a824`: **PASS, 12 of 12**, with the same numbers as before (served
again after 133 s for a plain loss, 213 s with the standby's Bun killed,
250 s with the leader's, 52 s when the home came back in time). The Mac
wasn't run again.


Started 2026-12-29T21:41:48Z, finished 2026-12-29T22:23:00Z. Verdict: **PASS** (0 failed).

- Platform: Linux 7.0.0-34-generic on aarch64, quickstart VMs under Lima (QEMU)
- relish: `the Linux `relish`` (relish 0.4.2)
- Node binaries: Linux `bun` and `relish`, `--profile hollow --features ebpf`
- Setup arguments: `none`
- Scenarios: power-off standby-crash-waiting standby-crash-activating leader-crash-waiting leader-crash-committing new-home-crash-serving old-home-crash-rejoining home-returns-waiting home-returns-committing zombie-partitioned zombie-hung-bun late-grant
- Evidence: kept on the Studio, not in the repository (`scenarios.jsonl` holds what each scenario saw)

| Check | Result | Detail |
|---|---|---|
| cluster | PASS | rb-8b4911481736-1, rb-8b4911481736-2, rb-8b4911481736-3 at 192.168.104.1, 192.168.104.3, 192.168.104.4, in 73 s |
| Btrfs volumes | PASS | rb-8b4911481736-1 and rb-8b4911481736-3 keep volumes on Btrfs at /var/lib/reliaburger-btrfs/volumes, labelled failover-recovery=yes |
| app | PASS | failover-ledger serves on rb-8b4911481736-1 with a current standby on rb-8b4911481736-3 |
| power-off | PASS | power-off on rb-8b4911481736-1; served again after 133 s, old home the standby again after 0 s. the failover record calls its cut older than max_loss (it counts the minutes the home lay dead); the ledger judges the loss |
| standby-crash-waiting | PASS | bun-kill on rb-8b4911481736-1; served again after 213 s, old home the standby again after 0 s. the failover record calls its cut older than max_loss (it counts the minutes the home lay dead); the ledger judges the loss |
| standby-crash-activating | PASS | bun-kill on rb-8b4911481736-3 (phase activation-authorised); served again after 157 s, old home the standby again after 0 s. the failover record calls its cut older than max_loss (it counts the minutes the home lay dead); the ledger judges the loss |
| leader-crash-waiting | PASS | bun-kill on rb-8b4911481736-1; served again after 250 s, old home the standby again after 1 s. the failover record calls its cut older than max_loss (it counts the minutes the home lay dead); the ledger judges the loss |
| leader-crash-committing | PASS | bun-kill on rb-8b4911481736-2 (phase activation-authorised); served again after 157 s, old home the standby again after 0 s. the failover record calls its cut older than max_loss (it counts the minutes the home lay dead); the ledger judges the loss |
| new-home-crash-serving | PASS | bun-kill on rb-8b4911481736-1 (phase completed); served again after 132 s, old home the standby again after 0 s. the failover record calls its cut older than max_loss (it counts the minutes the home lay dead); the ledger judges the loss |
| old-home-crash-rejoining | PASS | bun-kill on rb-8b4911481736-1 (phase seeding); served again after 133 s, old home the standby again after 71 s. the failover record calls its cut older than max_loss (it counts the minutes the home lay dead); the ledger judges the loss |
| home-returns-waiting | PASS | power-on on rb-8b4911481736-3; served again after 52 s, old home the standby again after - s. every check held |
| home-returns-committing | PASS | power-on on rb-8b4911481736-3 (phase activation-authorised); served again after 134 s, old home the standby again after 0 s. the failover record calls its cut older than max_loss (it counts the minutes the home lay dead); the ledger judges the loss |
| zombie-partitioned | PASS | partition on rb-8b4911481736-1; served again after 133 s, old home the standby again after 10 s. the failover record calls its cut older than max_loss (it counts the minutes the home lay dead); the ledger judges the loss |
| zombie-hung-bun | PASS | partition on rb-8b4911481736-3; served again after 133 s, old home the standby again after 10 s. the failover record calls its cut older than max_loss (it counts the minutes the home lay dead); the ledger judges the loss |
| late-grant | PASS | freeze on rb-8b4911481736-1; served again after 133 s, old home the standby again after 31 s. a request to the leader was in flight when Bun froze (`ss` can't tell a renewal from another call); its answer waited in the socket until Bun thawed; the failover record calls its cut older than max_loss (it counts the minutes the home lay dead); the ledger judges the loss |
| the cluster at the end | INFO | leader rb-8b4911481736-2; failover-ledger writing on rb-8b4911481736-3; standby {"node": "rb-8b4911481736-1", "state": "current", "max_loss_secs": 120, "copy_age_secs": 14, "reason": "default/failover-ledger failed over from rb-8b4911481736-1 to rb-8b4911481736-3; rb-8b4911481736-1 becomes its standby once it's back", "fits": true} |

#### What each scenario proves

- **power-off**: The baseline: the home loses power, the leader fails the app over to its standby once gossip has called the home dead for failover_after and the lease and its margin have passed, the app serves from the standby within its window, and the old home comes back as the standby.
- **standby-crash-waiting**: The standby's Bun crashes while the leader is still waiting out the home's silence. Its copy and its record survive the restart, and the failover still happens, once.
- **standby-crash-activating**: The standby's Bun crashes the moment the failover is committed, while it makes the cut the live volume and starts the app. The restarted Bun finishes the activation from its receipt, never on an empty volume, and the app starts once.
- **leader-crash-waiting**: A leader change mid-failover: the leader's Bun crashes just before it would decide. The next leader trusts no silence it didn't see: it counts failover_after again from its own takeover (spike F1's m4), then fails over once.
- **leader-crash-committing**: The leader's Bun crashes the moment its failover entry is committed, before it learns the outcome. The next leader reads the entry, writes no second one, and the app serves from the standby.
- **new-home-crash-serving**: The new home's Bun crashes once the app serves there, before the old home is back. The app keeps its one home and its epoch, and the old home still rejoins as the standby.
- **old-home-crash-rejoining**: The old home's Bun crashes while it's being made the standby again (its copy kept aside, an incremental send under way). It never starts the app, and becomes a current standby.
- **home-returns-waiting**: The home comes back before failover_after: nothing fails over, the home takes a fresh lease and runs the app again, and the standby stays the standby.
- **home-returns-committing**: The home comes back the moment the failover is committed, mid-failover. Its placement checkpoint still names it, but it never starts the app without a lease granted since this boot, and the leader refuses it one: it rejoins as the standby.
- **zombie-partitioned**: The zombie home: cut off from both peers with its Bun and its container running. Its workload owner stops the app by its writer lease, before the leader's wait for the lease and its margin ends, so there's never a second writer; healed, it rejoins as the standby.
- **zombie-hung-bun**: The zombie home with a hung Bun (SIGSTOP) as well as cut off: the workload owner outlives Bun and stops the app by the lease on its own.
- **late-grant**: Spike F1's m3: the home's Bun freezes with a renewal in flight and resumes only after the failover is committed, so the grant lands the instant it's back in touch, before it hears of the new placement. The lease runs from when the renewal was sent, so the late grant has already run out: nothing restarts on the old home.
