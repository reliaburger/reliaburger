# Features review against 0.3.6 (12 December 2026)

The review of the features page after 0.3.6, released on 12 December 2026.
Every Alpha and Beta row of [`docs/features.toml`](../features.toml) was read
against the status definitions at the top of that file and against what
0.3.6's release gate ran. Ready means built, documented, tested **and**
exercised by the release gate in [`docs/releasing.md`](../releasing.md), with
no known serious problems.

0.3.6 is the first release whose gate checks features by name. The soaks run
the [soak coverage plan](../plans/2026-12-05-plan-soak-coverage.md)'s
features (`scripts/release/soak_features/`), and the staged installs run its
agent and UI steps (`scripts/release/staged/`). A failed check fails the run,
unless the check is on probation: then it's recorded, the run doesn't fail,
and the feature stays Beta. So the question for each row was whether its
checks passed in every run that had them:

- the gate's V02 fast tier, jobs fast tier and 8-hour jobs final on candidate
  `06aaf460` ([V02 fast](2026-12-11-v0.3.6-sustained-v02-fast.md),
  [jobs fast](2026-12-11-v0.3.6-jobs-fast.md),
  [final](2026-12-11-v0.3.6-jobs-final.md), each under "Feature coverage
  (gated)"), and the earlier final on `0f2d947a8`, whose feature checks all
  passed ([closure](2026-12-11-v0.3.6-release-closure.md#the-earlier-final));
- the gate's two staged installs
  ([first](2026-12-11-v0.3.6-staged-install-apple-silicon.md),
  [second](2026-12-11-v0.3.6-staged-install-apple-silicon-2.md)) and the
  release build's two
  ([first](2026-12-12-v0.3.6-release-staged-install-apple-silicon.md),
  [second](2026-12-12-v0.3.6-release-staged-install-apple-silicon-2.md)),
  each under "Feature steps".

The gate's failures (three slow agent-loop turns, a stale log tail and two
harness artefacts) aren't feature checks, and the
[closure](2026-12-11-v0.3.6-release-closure.md) classifies each one.

## Rows that moved

Each of these went from Beta to Ready. Each row's evidence now names the soak
feature or staged step that checks it and quotes the 8-hour final or the
installs; each row's old restriction, "Not exercised by the release gate", is
gone.

| Row | Checked by | In the 8-hour final, or the four installs |
|---|---|---|
| Autoscaling | `capacity.py` | 8 up (slowest 173 s), 8 down (slowest 229 s), 0 failed; 0 violations in 341 checks |
| Namespace quotas | `capacity.py` | 8 of 8 over-quota probes held; 0 violations in 341 checks |
| WebSockets and streaming | `ingress.py` | 39,994 echoes, 0 wrong; 8 of 8 rolls drained with Close 1001; 319 whole streams |
| Blue-green deploys | `ingress.py` | 7 of 7 switches with 0 failed requests; the bad green refused |
| Stop signals, grace and pre-stop commands | `kitchen.py` | 24 stops, 0 missing |
| Runtime knobs | `kitchen.py` | 401 reads, 34 after a restart, 0 missing |
| Templates | `kitchen.py` | 10 applies, 0 failed, 0 stale |
| Init containers | `kitchen.py` | 27 starts, 0 without; 45 of 45 restarts ran it again |
| Namespace isolation and `allow_from` | `network.py` | listed caller reached 23,205 times from 3 nodes; unlisted refused 23,524 times, 0 connected |
| Pull-through cache | `observe.py` | 4 of 4 images on 3 nodes; 0 of 136 checks short |
| Events | `observe.py` | 35 of 35 |
| Root CA backup and intermediate rotation | `rotation.py`, `10-ca-backup.sh` | 5 of 5 rotation checks; 3 of 3 backup checks in each install |
| Secrets encrypted to the cluster key | `secrets.py` | 536 reads, 0 leaks in 29,195 files; 7 updates; 4 of 4 cross-namespace reads refused |
| Secret key rotation and a key per namespace | `secrets.py` | 2 of 2 |
| Secrets from an exec provider | `secrets.py` | 401 reads, 0 mismatches, 3 of 3 nodes after a reboot |
| Agent tokens labelled in audit | `20-agent.sh` | 8 of 8 in each install |
| `relish agent` | `20-agent.sh` | 5 of 5 in each install |
| Wiring up your agent | `20-agent.sh` | 4 of 4 in each install |
| Incident timeline and decision provenance | `20-agent.sh` | 1 of 1 in each install |
| Agent gym | `20-agent.sh` | 3 of 3 in each install |

Open issues against these rows stay as restrictions, not blockers: #1309
(Bun's own shutdown and an image's STOPSIGNAL don't use stop settings), #1326
(template polish), #362 (root rotation), #1654 (master key rotation), #1307
(jobs can't use exec providers), #1082 (agent token rate limit and session
id) and #1084 (the machine-readable timeline). Each limits what the feature
does, not whether what it does works. The Secrets row's `needs_maintainer`
("Add one to the soak and it's Ready") is answered and gone.

## New rows

0.3.6's new features each get a row, all Beta: none of them is checked by the
gate yet.

| Row | Group | Issues |
|---|---|---|
| Port-forward to an instance | Running apps | #2111 |
| Changing env without a manifest | Running apps | #2858 |
| Spread or pack placement | Running apps | #2859 |
| Docker Compose import | Running apps | #2110 |
| Cluster export and import | Upgrades | #2108 |
| CPU throttling | Observability | #2847, #2880 |
| Fault listings and scoped clears | Chaos engineering | #2841 to #2844, #2876, #2877 |
| `relish agent spec` | Agents and AI | #2792 |

Interactive `relish exec` (#710) needs no row of its own: "Run a command in
an instance" was already Ready, and its summary says what 0.3.6 added. Its
evidence now quotes 0.3.6's final (29 workload identity rotations per node
against 22 needed).

## Rows considered and left

| Row | Status | Why it stays |
|---|---|---|
| Egress allowlists | Beta | Its check is on probation and failed in the 8-hour final: the listed port was unreachable for 3,952 s (66 minutes) outside fault windows. The cause isn't known yet; it's to triage in 0.4.0 |
| Alerts and webhooks | Beta | On probation, and 1 of 45 failed runs of `soak-observe-fail` was never alerted in the final. #1773 (your own rules) and the README question stay too |
| Sidecars | Beta | Its check passed everywhere (401 reads across 13 Bun restarts in the final), but #1315 leaves a sidecar outside its app's egress allowlist and network rules during stop: a gap in isolation, not only in scope |
| Host-path volumes | Beta | Its check passed everywhere. The maintainer's 4 December decision was "fix the race, then Ready once a host path is in the soak"; the soak half is done, the symlink race (#2644) isn't |
| Agent changes as proposals you can undo | Beta | 11 of 11 checks in each install, but the row's own bar is the agent-mutation exit test (#2116, 0.4.0) |
| Terminal UI, Web dashboard, Manual and source inside the binary | Beta | Their checks ran only in the release build's two installs, where they passed: the gate's installs stopped at the TUI check's harness artefact (#2921). Two installs on the release build are a thin record; the next gate will run them on its candidate |
| `relish mcp` | Beta | Two checks on probation failed in all four installs (#2923, 0.4.0) |
| Process runtime | Beta | The gate still runs no `--runtime process` node (#2646, 0.4.0) |

Bug reports an agent drafts became Ready before this review, with the gate
that closed #2645; its evidence now names the release build's installs too,
and the path of the first gate install's record is fixed (it had a `-1` that
the file doesn't have).

The other Alpha and Beta rows had no new evidence in 0.3.6's gate, so their
status and their reasons are as the
[4 December review](2026-12-04-features-review.md) left them.
