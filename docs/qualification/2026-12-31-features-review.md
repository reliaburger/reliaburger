# Features review against 0.4.2 (31 December 2026)

The review of the features page after 0.4.2, released on 31 December 2026.
Every row of [`docs/features.toml`](../features.toml) that 0.4.2 touched,
every row a 0.4.2 soak feature checks, and every row that named 0.4.2 as
future work was read against the status definitions at the top of that file
and against what 0.4.2's release gate ran. Ready means built, documented,
tested **and** exercised by the release gate in
[`docs/releasing.md`](../releasing.md), with no known serious problems.

The evidence ([closure](2026-12-31-v0.4.2-release-closure.md)):

- the nightly's soaks on `a2eb9b673`, whose code is the candidate's: the V02
  fast tier, the jobs fast tier and the 8-hour jobs final
  ([V02 fast](2026-12-30-v0.4.2-sustained-v02-fast.md),
  [jobs fast](2026-12-30-v0.4.2-jobs-fast.md),
  [final](2026-12-30-v0.4.2-jobs-final.md), each under "Feature coverage
  (gated)"). 0.4.2 adds the `standby`, `failover`, `rehearsal` and
  `resilience` soak features, all on probation;
- the two fast-tier reruns with #3366's harness, which gave the
  `resilience` lane its first run
  ([V02 fast](2026-12-31-v0.4.2-sustained-v02-fast-rerun.md),
  [jobs fast](2026-12-31-v0.4.2-sustained-jobs-fast-rerun.md));
- the release build's two staged installs
  ([first](2026-12-31-v0.4.2-staged-install-apple-silicon.md),
  [second](2026-12-31-v0.4.2-staged-install-apple-silicon-2.md)), the
  failover-recovery profile on the Mac and on Linux
  ([Mac](2026-12-31-v0.4.2-failover-recovery-mac.md),
  [Linux](2026-12-31-v0.4.2-failover-recovery-linux.md)), the clean-machine
  restore ([record](2026-12-31-v0.4.2-clean-restore.md)) and the export/import
  crossing from 0.4.1
  ([record](2026-12-31-v0.4.2-export-import-crossing.md));
- the exit test on three Wyse 3040s, on the frozen train `b19c6b325`
  ([record](2026-12-30-v0.4.2-exit-test.md));
- the [release notes](2026-12-30-v0.4.2-release-notes.md)' known issues.

Every gated feature check passed in all three nightly soaks and both
reruns, and both installs passed every check. On probation, the standby
failover in the V02 fast tier served again after 301 s against its 300 s
bound, the `resilience` lane was dropped at setup in the nightly (#3366, a
harness fixture) and in the V02 fast rerun flagged 12 judgements as
optimistic, all daemon sets the checker misread (#3388, fixed in the
harness; 0 on replay), and the Node CA rotation didn't finalise before any fast tier ended,
which a fast tier's compressed schedule doesn't reach. 0.4.1's probation
failures are gone: no drain failed (#3218), the controllers' event stream
was back after every leader kill (#3220), and no WebSocket dropped
unexplained (#3221).

## Rows that moved

| Row | From | To | Why |
|---|---|---|---|
| Standby copies of a volume | Planned (0.4.2) | Beta, since 0.4.2 | Shipped in 0.4.2 (#2114): the failover-recovery profile 12 of 12 on the release build on both platforms, the Wyse exit test passed (159 s to serve again, about 135 s of writes lost against 5 minutes), and six soak failovers with never a second writer. Beta: new, its soak lanes are on probation, one failover was 1 s over its bound, and four known issues ship with it (#3359, #3362, #3363, #3364) |
| What losing a node does to each app | Planned (0.4.2) | Beta, since 0.4.2 | Shipped in 0.4.2 (#631). Beta: new, and the `resilience` lane is on probation and ran only in the reruns; its one finding there was the checker's (#3388) |
| ACME certificates | Planned (0.4.2) | Planned (0.4.3) | #2979, the condition for leaving Planned, is in milestone 0.4.3 |
| OpenTelemetry export | Planned (0.4.2) | Planned (0.4.7) | #1091 is in milestone 0.4.7, plugging into what you have, in the new release order |
| Remote MCP endpoint in bun | Planned (0.4.2) | Planned (0.4.7) | #1092 is in milestone 0.4.7 |

## Rows updated, status unchanged

| Row | Status | What changed |
|---|---|---|
| WebSockets and streaming | Ready | No unexplained drop and every roll clean in all three nightly soaks and both reruns (43,853 echoes in the final). #3221 leaves the row, and with it the restriction about the drops; the maintainer's 0.4.1 question about Beta is answered by the evidence |
| Snapshots and scheduled backups | Ready | The rehearsal lane passed in every soak (1, 1 and 2 rehearsals); the clean-machine restore and the Wyse restore and rehearsal passed. Lists #3367, the release's main known issue: shortly after a failover a restore can pick a cut-off home's stale archive |
| Recovering a lost council | Beta | The gate's clean-machine restore now runs `relish council recover --from` on new VMs, and passed; the 80 s writer-lease hold after a recovery is a restriction. The soak itself still never runs it, so it stays Beta |
| Cordon, drain and moving workloads | Beta | #3218's fix: the drain lane failed none (4, 4 and 8 drains, slowest 55 s), and the restriction now says a replica with nowhere to go waits and is listed as waiting. Stays Beta while the lane is on probation |
| Your own controllers | Beta | #3220's fix: the event stream was back within 120 s after every leader kill in every soak. Stays Beta: the lane is on probation |
| Alerts and webhooks, Incident timeline, Agent tokens labelled in audit | unchanged | Their pointers to #1773, #1084 and #1082 say 0.4.7, where the issues are now |
| Agent changes as proposals you can undo | Beta | #2116, the agent mutations exit test, is in Later, not 0.4.2 |

## For the maintainer

- **Cordon, drain and moving workloads** passed every drain in every 0.4.2
  soak. It stays Beta while its lane is on probation; taking the lane off
  probation would make it a candidate for Ready at the next review.
- **WebSockets and streaming** loses #3221 on the strength of five clean
  soaks; the records PR documents the counts.
