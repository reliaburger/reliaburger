# Features review against 0.4.1 (25 December 2026)

The review of the features page after 0.4.1, released on 25 December 2026.
Every row of [`docs/features.toml`](../features.toml) that 0.4.1 touched,
every row a 0.4.1 soak feature checks, and every row that named 0.4.1 as
future work was read against the status definitions at the top of that file
and against what 0.4.1's release gate ran. Ready means built, documented,
tested **and** exercised by the release gate in
[`docs/releasing.md`](../releasing.md), with no known serious problems.

The evidence ([closure](2026-12-25-v0.4.1-release-closure.md)):

- rehearsal 2's soaks on `c674a95b1`, whose `src/` is the release's: the
  V02 fast tier, the jobs fast tier and the 8-hour jobs final
  ([V02 fast](2026-12-24-v0.4.1-sustained-v02-fast.md),
  [jobs fast](2026-12-24-v0.4.1-jobs-fast.md),
  [final](2026-12-25-v0.4.1-jobs-final.md), each under "Feature coverage
  (gated)"). 0.4.1 adds the `drain` soak feature and runs the `controller`,
  `gitops` and `s3` features in a gate for the first time;
- the candidate's own fast tiers, on the freeze tip's tree
  ([V02 fast](2026-12-25-v0.4.1-sustained-v02-fast.md),
  [jobs fast](2026-12-25-v0.4.1-jobs-fast.md));
- rehearsal 2's two staged installs
  ([first](2026-12-24-v0.4.1-staged-install-apple-silicon.md),
  [second](2026-12-24-v0.4.1-staged-install-apple-silicon-2.md)) and the
  release build's two
  ([first](2026-12-25-v0.4.1-release-staged-install-apple-silicon.md),
  [second](2026-12-25-v0.4.1-release-staged-install-apple-silicon-2.md)),
  each under "Feature steps";
- the Wyse lab's [OS rollout](2026-12-24-wyse-3040-os-rollout-drain.md) and
  [cold moves](2026-12-24-wyse-3040-cold-moves.md), on the train's
  `c674a95b1`;
- the [release notes](2026-12-25-v0.4.1-release-notes.md)' known issues.

Every gated feature check passed in all five soaks. The final's one failure
was a `memory_high` alert the maintainer accepted as a harness artefact
(#3223), which isn't a feature check. Four features failed on probation:
the drain (#3218) and the controller's event stream (#3220) in every fast
tier, WebSocket echoes in every soak (#3221), and the Workload CA's
after-finalise read in the candidate's jobs fast tier, which had no read to
judge. All four installs passed every check, the two probation checks that
failed in 0.4.0's installs included.

No 0.4.0-to-0.4.1 export/import crossing ran, so the Cluster export and
import row keeps 0.4.0's evidence.

## Rows that moved

| Row | From | To | Why |
|---|---|---|---|
| Cordon, drain and moving workloads | Planned (0.4.1) | Beta, since 0.4.1 | Shipped in 0.4.1 (#2106, #656, #657), with the drain exit test, the Wyse rollout and cold moves. Beta: the soak's drain lane is on probation and failed one drain in three in every fast tier and two in six in the final, each "work still moving after 600 s", which is #3218, the release's known issue |
| Moving volumes between nodes | Planned (0.4.1) | Beta, since 0.4.1 | Shipped in 0.4.1 (#657): exit tests in `make test-cluster` and `make test-linux`, three cold moves on the Wyses with every acknowledged write kept. Beta: small volumes only on hardware, and no gate lane moves a volume |
| ACME certificates | Planned (0.4.1) | Planned (0.4.2) | #2979, the condition for leaving Planned, moved to 0.4.2 |

## Rows updated, status unchanged

| Row | Status | What changed |
|---|---|---|
| Your own controllers | Beta | First gate: the count and skip checks passed in every soak; the event stream check passed in the final, 16 of 16 leader kills, and failed on probation in all four fast tiers (#3220, now listed) |
| Sync from a Git repository | Beta | First gate, on probation: passed in every soak (8 of 8 commits, 2 of 2 deletions and 3 of 3 refused unsigned commits in the final). Still `git://` only |
| Parquet export and SQL search | Beta | First gate for the S3 lane, on probation: passed in every soak (757 objects with none lost, 8 of 8 searches in the final) |
| Failover ingress address | Beta | The staged install's check passes now, in all four installs, and the soak's in all five soaks. Stays Beta for the Wyse exit test (#2109) |
| WebSockets and streaming | Ready | The echo check ran on probation and failed in all five soaks: no wrong echo, but 1 to 3 unexplained drops in each (#3221, now listed and named in the restrictions). Rolls and streams passed. Stays Ready pending the maintainer's call ([below](#for-the-maintainer)) |
| Root CA backup and intermediate rotation | Ready | Every check passed in the final. The after-finalise check failed on probation once, in the candidate's jobs fast tier, because the finalise came a minute before the tier ended and nothing read a certificate after it; none named the retiring CA |
| Egress allowlists | Beta | Passed in every 0.4.1 soak with no outage; 0.3.6's unexplained outage still keeps it Beta |
| Sidecars | Beta | Passed in every 0.4.1 soak (420 reads across 17 Bun restarts in the final). 0.4.1's allowlist and network fixes are covered by eBPF and runc tests only, so it stays Beta |
| Wiring up your agent | Ready | 0.4.0's probation failure is gone: every check passed in all four installs |
| OS updates | Beta | Lists the release's known issues: a rollout's events lost to its reboots (#3212), a node shown uncordoned for a few seconds (#3215), `--skip-drain` outliving its drain (#3197) |
| Host-based HTTP and HTTPS routing | Ready | Lists #3213: a returning node can answer 404 before it has its routes, seen once on the Wyses |
| Host jobs | Ready | #714 is in Later now, not 0.4.1 |

The drain and volume-move rows also list the release notes' other known
issues: #3206 for the drain, #3142, #3181 and #3214 for moves.

## For the maintainer

- **WebSockets and streaming.** The row is Ready, and its echo check failed
  on probation in every 0.4.1 soak. The drops are few and no echo was wrong,
  but nothing explains them yet (#3221). Moving it to Beta until #3221 is
  understood is the stricter reading of "no known serious problems"; this
  review leaves it Ready and says so in the row.
- **#3194 closed at the gate PR's merge** (25 December, 15:24 GMT, no
  closing PR), while `TODO(#3194)` is still in `src/cluster/orchestrate.rs`
  and the release notes list it as a known issue. The drain row can't link a
  closed issue, so it no longer names it; if the close was a mistake,
  reopening it puts it back.
