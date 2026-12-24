# Wyse 3040 lab: an OS rollout that drains each node before its reboot

24 December 2026, 21:11 to 21:34 UTC. The hardware run of
[#661](https://github.com/reliaburger/reliaburger/issues/661)'s run sheet:
a rolling OS update of three Dell Wyse 3040s under load, on a build of the
0.4.1 train. Part of #661.

> **Status: eight of the sheet's nine criteria held, three of them with a
> qualification; the ninth didn't apply.**
> The rollout took the three nodes from OS 2026.52.859 to 2026.52.860 one at
> a time, the leader last, in 628 s. It drained each node before its reboot:
> the six-replica app never had fewer than six ready replicas in any poll,
> every replica that stopped ran its stop hook first, and the volume app
> kept all 1,018 writes it had acknowledged.
>
> **The main caveat:** an OS rollout doesn't move volumes. The rollout named
> the volume app as blocked and rebooted its node with the app on it, so
> the app wrote nothing for 148 s. "Moves once" (criterion 5) wasn't
> tested here. The [cold-move record](2026-12-24-wyse-3040-cold-moves.md)
> covers moves, on the same cluster minutes later.
>
> Five findings, none of them a failed criterion:
> [#3212](https://github.com/reliaburger/reliaburger/issues/3212),
> [#3213](https://github.com/reliaburger/reliaburger/issues/3213) and three
> observations with no issue.

Every number below comes from a file in
[`2026-12-24-wyse-3040-os-rollout-drain/`](2026-12-24-wyse-3040-os-rollout-drain),
and the text names which. Those files are the lab's
`~/wyse-lab/lab-v0.4.1c/results/60-661/`, with MACs, UUIDs, claim keys,
long hex identifiers and the home directory replaced by placeholders. All
times are UTC.

## Setup

- **Software.** `release-0-4-1` at `c674a95b1`: the 0.4.1 train before its
  version bump, so `bun` and `relish` both report `0.4.0 (c674a95)`. The
  appliance image is Appliance image run 51612491776, built from that
  commit. It installs OS 2026.52.859 (N) and carries 2026.52.860 (N+1) as
  the next version, with the same Bun in both, so the rollout changes the
  OS and nothing else. `relish` was built from the same commit on the
  laptop ([`install.txt`](2026-12-24-wyse-3040-os-rollout-drain/install.txt),
  [`00-before.txt`](2026-12-24-wyse-3040-os-rollout-drain/00-before.txt)).
- **Hardware and network.** Three Wyse 3040 thin clients, `wyse-1`,
  `wyse-2` and `wyse-3` at 10.77.0.11 to 10.77.0.13, on an isolated switch.
  A Mac is the DHCP server, the netboot server and the NAT.
- **Install.** A fresh netboot install with a wipe, started at 20:47, and
  a claim that worked at 21:10:59, on its second try (see
  [what happened on the way](#what-happened-on-the-way)). After the claim:
  three nodes alive, `wyse-1` the leader, `relish wtf` 19 OK and nothing
  else.
- **Who was there.** The maintainer was at the bench for the install only:
  starting dnsmasq, the NAT and netboot, confirming the three wipes, and
  power-cycling the units once. The run itself ran from the laptop with
  nobody at the lab.
- **Workloads**
  ([`xt.toml`](2026-12-24-wyse-3040-os-rollout-drain/xt.toml)).
  `xt-web`: six BusyBox `httpd` replicas behind the ingress, each logging
  `start`, `pre_stop` (from its stop hook) and `signal` (when SIGTERM
  arrives). `xt-ledger`: one replica on a 100 MiB managed volume, which
  appends a numbered line each second, syncs, and only then prints
  `ack N`. And `tick`, a job scheduled every minute.
- **Watchers.** Three probes, one per node, request `xt-web` through that
  node's ingress about every 0.57 s (2 s timeout). `ready.log` has both
  apps' ready counts about every 1.3 s. `os-status.log` has `relish os
  status`, `relish nodes`, each node's `relish drain status` and `relish
  apps`, polled every 5 s and written when anything changed.

## What ran

| UTC | Step | File |
|---|---|---|
| 21:11 | Starting state: three nodes on N, `wtf` 19 OK | `00-before.txt` |
| 21:11:58 | `relish apply`: `xt-web` 6/6 and `xt-ledger` 1/1 (on `wyse-1`) ready in 19 s; then `tick` | `01-apply.txt` |
| 21:12:27 | Watchers started; five and a half quiet minutes | `ready.log`, `probe-*.log` |
| 21:18:05 | T0: `relish os upgrade` to 2026.52.860 | `03-upgrade.txt` |
| 21:18:08 to 21:21:03 | `wyse-2`: cordon, drain, update, reboot, `done` | `os-status.log` |
| 21:21:03 to 21:24:48 | `wyse-3`, the same | `os-status.log` |
| 21:24:48 to 21:28:34 | `wyse-1`, the leader, the same; `wyse-3` leads from 21:26:07 | `os-status.log` |
| 21:28:34 | T1: `relish os status` first reads `complete` | `os-status.log`, `09-status-at-complete.txt` |
| 21:28:34 to 21:33:35 | Five more minutes of probes and writes | `ready.log`, `probe-*.log` |
| 21:33 to 21:34 | Collection: nodes, `wtf`, timeline, events, logs, the ledger, each node's journal | `10-after.txt` to `21-hooks.txt` |

T1 minus T0 is 628 s. T0 is the laptop's clock just before the command
(21:18:05.6). T1 is the first `os-status.log` entry that reads `complete`,
and the entry before it is from 21:28:28, so the rollout ended between
those two polls.

### Each node's turn

Read from `os-status.log` (phases, as first seen in a 5 s poll), the
`relish nodes` footnote (when the cordon was set), `14-logs-xt-web.txt`
(the replicas' own `start` and `signal` lines), each node's journal in
`20-node-*.txt` and that node's probe log.

| | `wyse-2` | `wyse-3` | `wyse-1` (leader) |
|---|---|---|---|
| Cordon set | 21:18:08 | 21:21:03 | 21:24:48 |
| `draining` first seen | 21:18:12 | 21:21:08 | 21:24:54 |
| `xt-web` replicas on it | 2 | 3 | 3 |
| Replacements started | 21:18:12 to :13 | 21:21:09 to :14 | 21:24:53 to :58 |
| Its replicas' `signal` lines | 21:18:19 to :22 | 21:21:21 to :27 | 21:25:04 to :08 |
| `updating` first seen | 21:18:34 | 21:21:37 | 21:25:17 |
| Bun: "staged; rebooting into it" | 21:19:14 | 21:22:20 | 21:25:57 |
| Journal's last line before the reboot | 21:19:17 | 21:22:23 | 21:26:02 |
| Last `signal` to that last line | 55 s | 56 s | 54 s |
| Next boot's journal starts | 21:19:52 | 21:23:07 | 21:26:46 |
| Its ingress not answering 200 | 100.1 s | 142.0 s | 144.8 s |
| `done` first seen | 21:21:03 | 21:24:48 | 21:28:34 |

The ingress row is the time between the first and the last failed request
of the one failed stretch in that node's probe log. Each stretch starts
within a second of Bun's "rebooting" line.

## The criteria

The sheet's table, from #661's acceptance list. "Polls" means the samples
described under [Setup](#setup): nothing here was watched continuously.

| # | Criterion | Read from | Result | Numbers |
|---|---|---|---|---|
| 1 | A rolling OS update of three appliance nodes | `10-after.txt`, `os-status.log`, `20-node-*.txt` | **Pass** | Order `wyse-2`, `wyse-3`, `wyse-1`; `wyse-1` led until its own reboot. In all 182 status entries at most one node was `draining` or `updating`, and at most one wasn't alive. The rollout reads `complete` with three nodes `done`, and each node reports `IMAGE_VERSION="2026.52.860"`. |
| 2 | The rollout drains each node before its reboot | `os-status.log`, `20-node-*.txt`, `14-logs-xt-web.txt` | **Pass** | Each node read `draining` before `updating`. Every `xt-web` replica on a node logged `signal` before that node shut down: the last one 55 s, 56 s and 54 s before the journal's last line. |
| 3 | Replicated apps never drop below their budget | `ready.log`, `probe-*.log`, `19-summary.txt` | **Pass, as polled** | `xt-web` ready count over the 463 polls between T0 and T1: lowest 6, highest 9, none below 6, none unreadable. Polls were 1.3 s apart at the median; the longest gap was 6.4 s, at 21:26:01, when the leader went down. Each probe has one failed stretch, on its own node's reboot, and the three don't overlap (21:19:14.9 to 21:20:55.0, 21:22:20.4 to 21:24:42.4, 21:25:57.9 to 21:28:22.7). Outside them every request answered 200: 3,082 requests between T0 and T1, 2,630 of them 200. |
| 4 | A volume app keeps every acknowledged write | `18-ledger-verdict.json`, `16-ledger.txt`, `15-logs-xt-ledger.txt` | **Pass** | The ledger read after the rollout has lines 1 to 1,019, each once and in order. The log has 1,018 `ack` lines, 1 to 1,018, and all are in the ledger. The checker exits 0. |
| 5 | … and moves once | `17-starts.txt`, `os-status.log` | **Didn't apply** | An OS rollout doesn't move volumes. The drain named `xt-ledger` as `blocked … keeps its data in a managed volume on this node`, and the rollout rebooted `wyse-1` with it there. Two starts, both on `wyse-1`: 21:12:13 with 0 lines and 21:28:26 with 733. See [the volume app's ride](#the-volume-apps-ride). |
| 6 | No instance dies without its stop hook | `14-logs-xt-web.txt`, `15-logs-xt-ledger.txt`, `21-hooks.txt` | **Pass** | `xt-web`: eight replicas stopped (2, 3 and 3), with eight `pre_stop` lines and eight `signal` lines, and in each replica's log the `pre_stop` comes first. `xt-ledger` logged `pre_stop` and `signal … at 733` at 21:25:59, 3 s before `wyse-1`'s journal stopped. |
| 7 | Targets already-updated nodes first | `14-logs-xt-web.txt`, `os-status.log` | **Pass, on one drain** | `wyse-2`'s two replacements started on `wyse-3` and `wyse-1`: nothing was on N+1 yet. `wyse-3`'s three all started on `wyse-2`, already on N+1, and none on `wyse-1`, still on N. `wyse-1`'s three all started on `wyse-3`; by then both other nodes were on N+1, so that drain shows nothing. Only the second drain had a choice to make. |
| 8 | Uncordons only after health checks pass | `os-status.log`, `12-timeline.txt`, `10-after.txt` | **Pass, with a gap in the evidence** | No node is cordoned at the end. `wyse-1` was still listed `alive,cordoned` at 21:28:28, back from its reboot; the timeline has both its cordons cleared at 21:28:28, and `done` shows at the next poll. For `wyse-2` and `wyse-3` the order is inferred: see [finding 4](#findings). |
| 9 | Workloads back | `10-after.txt`, `11-wtf.txt`, `12-timeline.txt` | **Pass** | `xt-web` 6/6, `xt-ledger` 1/1, three nodes alive, `relish wtf` 0 critical, 0 warning, 19 OK. `tick`'s runs 14 to 22 succeeded at 21:26 to 21:34, one a minute. |

### The volume app's ride

`xt-ledger` ran on `wyse-1`, the last node. Its drain status listed it as
blocked from the first poll (21:24:54) to the reboot, and the rollout went
on to `updating` at 21:25:17 with the app still there. The app's log has
`pre_stop` and `signal` at 21:25:59, and `start … have 733` at 21:28:26:
147 s between its last line on the old boot and its first on the new.

- The ledger's line 733 is stamped 21:25:58 and line 734 21:28:26: 148 s
  with no write.
- `ready.log` has it not ready in 105 polls in a row, from 21:25:58.6 to
  21:28:24.4. The last ready poll before is 21:25:57.3 and the first after
  21:28:25.8, so it was not ready for between 145.8 s and 148.5 s.

Nothing was lost: 733 lines before, 733 when it started again, and every
acknowledged write in place.

### What `relish wtf` and `relish timeline` said

After the rollout, `relish wtf` was clean. `relish timeline --since 2h`
has 29 entries, and three of them are about the rollout's drains: `wyse-1`
uncordoned, twice (the drain's cordon and the rollout's), and `drain of
wyse-1 … ended with 1 replica blocked`. The audit entries are there
(`os.rollout_started` at 21:18:06 and one `os.staged` per node). Nothing
of the first two drains is. That's the first finding.

Neither command was run during a drain.

## Findings

Two have issues, for 0.4.2.

1. **An OS rollout's events are lost to its reboots**
   ([#3212](https://github.com/reliaburger/reliaburger/issues/3212)).
   Events live in each node's memory and every node reboots. After the
   rollout the timeline kept the audit entries and the last node's last
   three drain and cordon lines, and its oldest event is from 21:21:14.
   The drain statuses in `os-status.log` are this run's only record of
   the first two drains
   ([`12-timeline.txt`](2026-12-24-wyse-3040-os-rollout-drain/12-timeline.txt)).
2. **One 404 through a returning node's ingress**
   ([#3213](https://github.com/reliaburger/reliaburger/issues/3213)).
   `wyse-2`'s ingress answered 404 for `xt-web` once, at 21:20:55.0, the
   last failed request of its stretch; the next request, 0.55 s later,
   answered 200. The node answered before it had the route
   ([`probe-10.77.0.12.log`](2026-12-24-wyse-3040-os-rollout-drain/probe-10.77.0.12.log)).
   The other two nodes went from no answer straight to 200.
3. **Nothing rebalances afterwards.** `xt-web` ends with three replicas
   on `wyse-2` and three on `wyse-3`. `wyse-1`, updated last, has none.
   No issue.
4. **`relish nodes` didn't show the cordon on a node just back.** In the
   one poll where `wyse-2` was back but still `updating` (21:20:57), and
   the same for `wyse-3` (21:24:43), `relish nodes` listed the node as
   `alive` with no `cordoned` and no footnote, while `relish drain status`
   in the same poll still had its drain, "waiting for a fresh report".
   At the next poll the node was `done`. A node that is down reads
   `left`, also without the cordon. So for those two nodes the evidence
   doesn't show the cordon outlasting the reboot. What it does show: no
   replica started on either node before its `done` (the first starts on
   `wyse-2` are from 21:21:09, on `wyse-3` from 21:24:53). No issue;
   whether the cordon was missing or only its label isn't known.
5. **Bun logged "pre_stop could not run" for a replica whose hook had
   run.** On each node, Bun's journal has two lines for the last replica
   its drain stopped (`xt-web-0`, `xt-web-1`, `xt-web-2`):
   `pre_stop could not run: container … state unavailable: runtime exec
   admission is sealed; stopping anyway`, 1 to 3 s after that replica's
   own log has `pre_stop` and then `signal`. The hook ran once, as
   criterion 6 needs. The run doesn't show why Bun tried again. No issue
   ([`20-node-10.77.0.12.txt`](2026-12-24-wyse-3040-os-rollout-drain/20-node-10.77.0.12.txt)).

## What happened on the way

- **The first claim failed.** The lab's dnsmasq config had no address
  reservations, so the freshly installed units came up at pool addresses,
  and the claim at 20:58:29 couldn't reach 10.77.0.11. The reservations
  went in, dnsmasq was restarted, the maintainer power-cycled the units,
  and the claim at 21:10:59 worked. That's why each node was on its second
  boot since the install when the run started (`20-node-*.txt`).

  The cause was the command dnsmasq was started with. The laptop session
  took it from the header comment of `image/lab/mac/dnsmasq.conf`, which
  named `--keep-in-foreground` and no reservations. The lab's README was
  right: it starts dnsmasq with `--no-daemon` and one `--dhcp-host` per
  Wyse, which is presumably how earlier labs got their addresses with
  the reservations still commented out in the file (nothing on the laptop
  records how they were started). `--keep-in-foreground`
  also ignores Ctrl-C, so the restart needed a `kill`. The header comment
  now matches the README (branch `0-4-2/lab-dnsmasq-ctrl-c`), and the
  lab's own copy of the file carries the three reservations.
- **The wait loop misread `complete`.** Once a rollout ends, `relish os
  status` opens with "No OS rollout in progress", and the loop waiting
  for the end didn't match it. T1 comes from the watcher's log instead.
- **Two of the sheet's commands failed and ran again without their
  flags.** `relish timeline --limit` takes at most 500, and `relish
  events` has no `--since`.
- **`19-summary.txt` counts polls, not seconds.** Its "xt-ledger seconds
  not ready: 105" is 105 polls of `ready.log`, which come about 1.3 s
  apart. The time is 146 to 149 s, as [above](#the-volume-apps-ride).
  Its "seconds below 6: 0" is 0 polls, which reads the same either way.
- **BusyBox's `sync FILE` prints "sync: ignoring all arguments"** on each
  write, so the ledger's log has that line 1,018 times. It syncs
  everything, which is more than the workload asked for.

## What was measured, and what wasn't

- **Measured:** phases, cordons and drain statuses at 5 s polls; ready
  counts at about 1.3 s; each ingress at about 0.57 s; the apps' own log
  lines, to the second; each node's journal; the ledger file itself.
- **Inferred:** that `tick` ran every minute through the rollout. The
  events before 21:26 are gone (finding 1), but run 14 completed at
  21:26:06 and the job was applied at 21:12:27, which is one run a minute.
  And criterion 8 for `wyse-2` and `wyse-3`, as finding 4 says.
- **Not measured:** a ready count between polls; what the boot's health
  checks did before `done` (the run read only the phase); when each of
  the first two nodes' cordons cleared.

## What was not tested

- **A volume app that moves during an OS rollout.** Criterion 5.
- **`relish wtf` and `relish timeline` during a drain.** Both ran only
  afterwards.
- **What the sheet lists as not covered:** a move that needs recovery
  pausing the rollout; host-path and over-budget apps blocking by name;
  a stalled drain and `--skip-drain`; `relish test --profile move`; the
  non-appliance loop.
- **A second rollout.** One install gives one rollout.
- **A drain with nowhere to put the replicas.** The load was light on
  purpose: 50 millicores a replica.
- **The #2583 run sheet** wasn't run.

## Files

In [`2026-12-24-wyse-3040-os-rollout-drain/`](2026-12-24-wyse-3040-os-rollout-drain):

| File | What it is |
|---|---|
| `install.txt` | Lines quoted from the install and claim logs |
| `xt.toml` | The workloads |
| `00-before.txt` | Nodes, council, OS status, `wtf` and each node's OS before the run |
| `01-apply.txt` | `relish apply`, and `relish apps` after it |
| `02-os-list.txt`, `03-upgrade.txt` | `relish os list` and `relish os upgrade`, with T0 and T1 |
| `09-status-at-complete.txt` | OS status, drain statuses and `wtf` once the rollout read `complete` |
| `10-after.txt` | Nodes, council, OS status, apps and jobs five minutes later |
| `11-wtf.txt`, `11-wtf.json` | `relish wtf` after |
| `12-timeline.txt`, `12-timeline.json`, `13-events.txt` | `relish timeline --since 2h` and `relish events` after |
| `14-logs-xt-web.txt`, `15-logs-xt-ledger.txt` | The apps' logs |
| `16-ledger.txt`, `17-starts.txt` | The volume's ledger and its list of starts |
| `18-ledger-verdict.json` | The ledger checker's output and exit code |
| `19-summary.txt`, `21-hooks.txt` | The sheet's summary script and hook counts |
| `20-node-10.77.0.1[1-3].txt` | Each node's boots, the last lines before its reboot, and Bun's drain and stop lines |
| `os-status.log` | The status watcher: 182 entries |
| `ready.log` | Ready counts of both apps |
| `probe-10.77.0.1[1-3].log` | One request to `xt-web` through each node's ingress, twice a second |
| `http-server.log` | The laptop's channel server: what each node downloaded, and when |

The lab session's first reading of this evidence isn't here. It agrees
with this record except on the time `xt-ledger` wasn't ready, where it
quotes the summary script's 105.
