# Features review against 0.3.5 (4 December 2026)

The full review of the features page
([#2548](https://github.com/reliaburger/reliaburger/issues/2548), batch 1 of
the [positioning plan](../plans/2026-11-30-plan-positioning.md)). Every
Alpha and Beta row of [`docs/features.toml`](../features.toml) was read
against the status definitions at the top of that file and against
v0.3.5, released on 4 December 2026. Ready means built, documented, tested
**and** exercised by the release gate in [`docs/releasing.md`](../releasing.md),
with no known serious problems. A record from a gated suite run once isn't the
release gate.

The starting point was the row-by-row list in
[the issue's comment](https://github.com/reliaburger/reliaburger/issues/2548),
written against 0.3.4. Each claim in it was checked again in the code and
the records before a row moved.

`reviewed` already read "4 December 2026" before this review: the release
steps had bumped it with `released`. From this review on, `review` in
`features.toml` names this record, so the date points at a real reading of
the rows.

## Rows that moved

| Row | Was | Now | Evidence |
|---|---|---|---|
| Run a command in an instance | Beta | Ready | Each soak reads soak-identity's certificate through `relish exec` into `identity-*.txt` (`scripts/release/qualify-sustained.sh`), and the workload-identity rotation gate in `scripts/release/sustained_check.py` fails the tier when a node shows fewer renewals than expected, so a broken exec fails the release. The other exec reads (the writer's sequence, Redis's lists) end in `\|\| true` or `rm -f` and the checker skips a missing file, so they don't gate it. The 0.3.5 acceptance tier, the 8-hour jobs final, passed that gate with 22 rotations per node against 19 needed ([record](2026-12-03-v0.3.5-jobs-final.md); its one failure, an agent-loop turn, was accepted in the [closure](2026-12-03-v0.3.5-release-closure.md)). The V02 fast tier is the iteration loop, not acceptance. The old evidence, "Not used by the release gate", was wrong. Interactive exec (#710, 0.4.0) is a feature to come, not a defect |
| Cron | Beta | Ready | The jobs soak runs three `* * * * *` jobs, one per executor (`scripts/release/sustained/soak-jobs.toml`); `REQUIRED` in `scripts/release/job_soak.py` needs a successful cron occurrence on each, and a cron with no new occurrence for five minutes outside a fault window fails the run. The 0.3.5 8-hour jobs final covered a successful cron occurrence on each executor (process, runc and shared runc; its evidence's `jobs/state.json` coverage map has `cron: true` for all three and `complete: true`), and the fast and final tiers had no cron failure ([closure](2026-12-03-v0.3.5-release-closure.md)). The flaky catalogue test (#1527) closed in 0.2.8, so that restriction went |
| Agent changes as proposals you can undo | Alpha | Beta | `an_agent_proposes_a_person_approves_and_undo_puts_it_back` (`src/bun/api/proposal_tests.rs`), `a_proposal_applied_before_a_leader_change_is_undone_on_the_new_leader` (`tests/cluster_failover.rs`), and the five-minute tour's propose, approve and undo step (`scripts/demo/tour.sh`), re-recorded on the published 0.3.5. #2116 (0.4.2) is now listed |
| Agent tokens labelled in audit | Alpha | Beta | `an_agent_token_is_never_admin_and_short_lived` (`src/bun/api/proposal_tests.rs`), `query_filters_by_principal_kind_and_proposal` (`src/bun/audit.rs`), manual chapter 16. #1082 stays a known gap |
| Runtime knobs | Alpha | Beta | `runc_sysctl_and_device_knobs_take_effect_inside_the_container` (`src/grill/runc.rs`) under `make test-linux`, which CI's privileged Linux job runs; refusals and the restart re-check in `src/grill/knobs/tests.rs` |
| OS updates | Alpha | Beta | The Wyse lab's cluster OS update finished on 0.3.2 (Phase 3) and on 0.3.5's wave 8a build (Phase 5: 10 minutes, quorum 3 of 3), after #2602's fix ([Wyse record](2026-11-20-wyse-3040.md)); CI updates a QEMU appliance cluster on every image change (#2484); since 0.3.5 `relish os upgrade` refuses an image with other cluster formats (#2566). The gaps stay listed: break-before-make drain (#661, #656, 0.4.1) and the stalled-download retest on the hardware (#2625) |

## Rows considered and left

| Row | Status | What's missing |
|---|---|---|
| Clusters of hundreds of nodes | Alpha | `make test-hollow` passed 3 of 3 on the 0.3.5 train on 30 November ([record](2026-11-30-v0.3.5-pre-hollow-cluster.md)), and #1411, #1412 and #1413 are closed. At 1,000 nodes, the v0.3.5 tag joined in about 37 s with small applies at 15 ms at the median and 40 ms at p99 on 4 December ([record](2026-12-01-v0.3.5-hollow-nodes-1000.md)). These are measurements on hollow nodes, not the release gate. The leader's tail at 1,000 nodes is open (#2633, 0.4.1), and no release is soaked on more than three nodes. The row keeps #2633 and its caveats: simulated nodes only, a slow tail, and no release soaked on more than three nodes |
| Rootless runc | Alpha | `make test-rootless-runc` passed 12 of 12 on the 0.3.5 train on 30 November ([record](2026-11-30-v0.3.5-pre-rootless-runc.md)), and CI runs the whole suite as the `rootless-linux` gate (`tests/contracts/manifest.json`, required in the `train-full` and `full` modes), though the release soaks don't. The manual has no section on running rootless (only mentions in chapters 01, 02, 03 and 10), and normal image workloads still need root mode. #360 is in Later |
| Docker, Podman, skopeo and crane | Beta | `make test-standard-clients` passed 6 of 6 on the 0.3.5 train on 30 November ([record](2026-11-30-v0.3.5-pre-standard-clients.md)). Neither `docs/releasing.md` nor a CI workflow runs the suite, so it isn't the gate |
| Bare metal in an hour | Alpha | S6 is go and #407, #2143, #2245, #2484 and #2150 are closed. The once-a-minute cron job's eMMC writes (#2628, 22 to 88 GB a day) are unexplained. The row's existing `needs_maintainer` now asks Beta or Alpha on that basis |
| Agent-guided setup, Proving a fix, Homebrew install, Task arrays, Audit log, Secrets encrypted to the cluster key, Alerts and webhooks, ACME | as they were | Each already carries a maintainer question; this review didn't change their status |
| Agent gym | Alpha | #2558 (Positioning) reshapes it; no `make test-gym` record since #2468 changed `relish wtf` |
| `relish agent`, `relish mcp`, Wiring up your agent, Incident timeline, Terminal UI, Web dashboard, Manual and source | Beta | No gate step runs them. The 0.3.5 train's agent exit test ([record](2026-11-30-v0.3.5-pre-agent-exit-test.md)) is a one-off record |
| Cluster on Linux machines over SSH, Cluster built by hand | Beta | `qualify-ssh-setup.sh` isn't in the gate and has no record; no gate lane follows `docs/linux-servers.md` |
| Blue-green, Autoscaling, Quotas, Init containers, Sidecars, Stop signals, `allow_from`, Egress, WebSockets, Root CA rotation, Signed images, the three secrets rows, Host paths, Pull-through cache, Parquet and SQL, Events, GitOps, Upgrading in place, Council recovery, Retiring a node, Disk I/O and node faults, Faults on jobs, Templates, Your own controllers, Linux hosts | Beta | Not in the soak or the gate; the issue's comment lists what each would take |

## Restrictions and issues corrected

- **Leader failover and agent restarts:** "None known" missed that after
  60 s without a leader a node routes only to instances on the same node
  (manual 03, "When the council has no leader").
- **macOS on Apple silicon:** #1495 dropped. It's a QEMU abort under Lima's
  user-v2 network on Linux; Lima uses Apple's Virtualization framework on
  macOS, and the preflight check is Linux-only
  (`src/relish/quickstart/preflight.rs`). The laptop cluster row keeps it.
- **Milestones renumbered:** 0.4.0 is now milestone 13 ("The front door")
  and 0.4.1 is milestone 7 ("Planned maintenance"). Cordon and drain, and
  moving volumes, now point at 0.4.1; ACME and interactive exec at 0.4.0;
  OS-update drain (#661) and host task-array isolation (#714) at 0.4.1.
- **Issues with a milestone the file said they lacked:** #1309 (0.4.1),
  #1307, #1312 and #1326 (Later).
- **Bare metal:** #2150 and #2566 closed in 0.3.5; the text said they were
  open.
- Every issue number in an `issues` list was open on 4 December 2026, so no
  list lost an entry; #2116 (proposals) and #656 and #2625 (OS updates) were
  added.

## The maintainer's calls

The issue's comment left seven questions to the maintainer, who answered them
on 4 December 2026:

| Row | Decision | Status now |
|---|---|---|
| Contributor clusters from a checkout | Beta by design: no role in the gate | Beta |
| Host jobs | No isolation is what the mode is for; #714 is a gap, not a defect | Ready |
| Host-path volumes | Fix the symlink race between the check and the mount, then Ready | Beta until the fix lands and a host path is in the soak |
| Bug reports an agent drafts | Pattern-based redaction is enough for Ready: no redaction is bulletproof | Beta until the gate drafts a report |
| Policies | #1312 isn't serious enough to hold it back | Ready |
| `relish bench` | `docs/releasing.md`'s step 4 counts as the gate | Ready |
| Process runtime | No containment is the design, not a flaw to fix | Alpha until the gate runs a node with `--runtime process` |

On 5 December 2026 the maintainer moved five more rows to Beta and answered one more question:

| Row | Decision | Status now |
|---|---|---|
| Agent-guided setup | It works: one recorded run on a laptop passes #2557's checks. No agent has run the SSH or cloud path yet, and the row says so | Beta, and its install tab comes first again (#2551) |
| Bare metal in an hour | The Wyse exit test has its go verdict (#407). The eMMC writes (#2628) stay a known gap in the restrictions | Beta |
| Agent gym | Three runs a scenario measure an agent coarsely, and the row says so | Beta |
| Process runtime | No containment is the design | Beta, Ready once the gate runs a `--runtime process` node (#2646) |
| Proving a fix on a throwaway cluster | The patch try test in CI and the 5/5 check-patch gym record are enough for Beta. No recorded agent session has run `relish agent patch` itself yet | Beta |
| Homebrew install | Beta is the answer | Beta |

These rows stay Alpha: clusters of hundreds of nodes and rootless runc.

Three rows wait for gate work, because Ready means the release gate exercises
the feature: #2644 (close the host-path race and soak a host path), #2645
(the gate drafts a report) and #2646 (the gate runs a node with
`--runtime process`).
