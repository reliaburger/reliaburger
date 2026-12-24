# Features review against 0.4.0 (18 December 2026)

The review of the features page after 0.4.0, released on 18 December 2026.
Every Alpha, Beta and Planned row of [`docs/features.toml`](../features.toml)
that 0.4.0 touched was read against the status definitions at the top of that
file and against what 0.4.0's release gate ran. Ready means built,
documented, tested **and** exercised by the release gate in
[`docs/releasing.md`](../releasing.md), with no known serious problems.

The evidence, all on candidate 3 (`a03f68eb`) or the release build
([closure](2026-12-17-v0.4.0-release-closure.md)):

- the gate's V02 fast tier, jobs fast tier and 8-hour jobs final
  ([V02 fast](2026-12-17-v0.4.0-sustained-v02-fast.md),
  [jobs fast](2026-12-17-v0.4.0-jobs-fast.md),
  [final](2026-12-17-v0.4.0-jobs-final.md), each under "Feature coverage
  (gated)"). 0.4.0 adds two soak features, `front_address` (the failover
  ingress address) and `health` (the three-phase health checks);
- the gate's two staged installs
  ([first](2026-12-17-v0.4.0-staged-install-apple-silicon.md),
  [second](2026-12-17-v0.4.0-staged-install-apple-silicon-2.md)) and the
  release build's two
  ([first](2026-12-18-v0.4.0-release-staged-install-apple-silicon.md),
  [second](2026-12-18-v0.4.0-release-staged-install-apple-silicon-2.md)),
  each under "Feature steps";
- the [export/import crossing](2026-12-18-v0.4.0-export-import-crossing.md)
  from the published 0.3.6 to the candidate.

Every gated feature check passed in all three soaks. The gate's only real
failure was one slow agent-loop turn in the V02 fast tier (#3012), which
isn't a feature check. Two probation checks failed in all four installs,
both on the harness side, and the closure classifies them.

## Rows that moved

| Row | From | To | Why |
|---|---|---|---|
| Failover ingress address | Planned (0.4.0) | Beta, since 0.4.0 | Shipped in 0.4.0. The soak's `front_address` checks passed in all three soaks (in the final, 4 moves by hand and 4 after a kill, 0 failed, never two holders). It stays Beta: the staged install's check failed on probation in all four installs because the step never declared an address (a harness gap), and the Wyse exit test (#2109) is still to come |
| Host-path volumes | Beta | Ready | The maintainer decided (4 December 2026) on Ready once the symlink race was fixed and a host path was in the soak. 0.4.0 fixes the race for rootful Bun (#2644), and `kitchen.py`'s host-path check passed in all three soaks (410 reads in the final, 0 wrong) |

## Rows updated, status unchanged

| Row | Status | What changed |
|---|---|---|
| Apps, replicas and health checks | Ready | The evidence quotes the `health` soak feature from the final: 8 withdrawals and returns, 0 restarted, 0 answers from a withdrawn instance; the exec and tcp checks read ready throughout |
| Cluster export and import | Beta | The evidence names the crossing: every app ready within 48 s of the import, secrets, policy, cron job and round trip all checked. It ran once, by hand, on laptop clusters and outside the chain, so it stays Beta |
| Egress allowlists | Beta | Passed in all three 0.4.0 soaks, with no outage. 0.3.6's 66-minute outage is still unexplained and #1315 still blocks Ready |
| Alerts and webhooks | Beta | Passed in all three 0.4.0 soaks (46 of 46 failed runs alerted in the final). It failed on probation in 0.3.6, so it waits for a second clean release, and its own-rules gap (#1773) remains |
| Wiring up your agent | Ready | One probation check failed in all four installs: it looks for a bare `relish` in the `relish mcp` entry, and setup now writes relish's full path. A harness artefact; the other checks passed, so the row stays Ready |

## Rows that stayed

- **ACME certificates** stays Planned in milestone 0.4.1. It shipped in
  0.4.0, but the maintainer decided (15 December 2026) that the row leaves
  Planned only after it renews against Let's Encrypt staging and on the
  Wyses (#2979).
- **Sidecars** stays Beta: its soak check passed in all three soaks, but the
  rest of #1315 leaves a sidecar outside its app's egress allowlist and
  network rules during stop.
- **`relish mcp`**, the terminal UI, the web dashboard and the manual stay
  Beta for the reasons the [0.3.6 review](2026-12-12-features-review.md)
  gives.
- The process runtime was already Ready from the train (#2646).
