# 0.4.1 gate PR: what it closes

Drafted 19 December 2026, rebuilt 20 December, rebuilt again 23 December 2026
(~11:30 GMT) for the gate PR `release-0-4-1` → `main`. Read-only research:
nothing was posted, merged or closed.

- Train cut at `827c2b50e` (the v0.4.0 tag). `origin/release-0-4-1` at
  `5738fce1b` (#3183): 48 first-parent merges, 548 commits since the cut, 76
  PRs merged into the train in all (the batches' inner PRs count once each).
- Since the 20 Dec rebuild: integration batches **#3144** (1220a, merged
  22 Dec 21:33 UTC) and **#3183** (1223a, merged 23 Dec 10:32 UTC), and the
  single PRs #3147, #3160, #3161, #3163, #3173, #3167, #3172, #3130, #3182,
  #3127, #3155, #3121, #3153, #3111 and #3109 (the last four also ride in
  #3183).
- Sources: `git log --first-parent origin/main..origin/release-0-4-1`, every
  merged PR body (batches and the PRs inside them), the open PRs into the
  train, closing keywords in every commit message on the train, and
  `gh issue list --milestone 0.4.1 --state open` (23 Dec, ~11:20 GMT). Raw
  data from 19 Dec in `~/github/rb-wt/gate-041/data/`.
- Maintainer's decisions of 22 Dec applied: `Fixes #3098`; `Fixes #3102`
  (#3111 and #3115 have both landed); #3039 stays open ("Part of"); #3149
  stays in Later; `relish drain --move-volumes` stays opt-in.
- State words: **merged** (on `release-0-4-1`), **open** (a PR into the
  train, not a draft), **draft**.

## 1. Fixes list for the gate PR

Rule: fully resolved by at least one merged PR and not reopened as partial
by a later one, or on the maintainer's word. Every issue below is open and
in milestone 0.4.1 today.

### 1a. Merged (73)

```
Fixes #925
Fixes #1315
Fixes #1776
Fixes #2106
Fixes #2209
Fixes #2279
Fixes #2353
Fixes #2537
Fixes #2628
Fixes #2656
Fixes #2690
Fixes #2846
Fixes #2951
Fixes #2971
Fixes #2975
Fixes #2980
Fixes #2986
Fixes #3004
Fixes #3019
Fixes #3021
Fixes #3022
Fixes #3023
Fixes #3024
Fixes #3026
Fixes #3028
Fixes #3029
Fixes #3030
Fixes #3032
Fixes #3033
Fixes #3042
Fixes #3046
Fixes #3053
Fixes #3055
Fixes #3062
Fixes #3065
Fixes #3069
Fixes #3070
Fixes #3073
Fixes #3074
Fixes #3076
Fixes #3077
Fixes #3078
Fixes #3079
Fixes #3080
Fixes #3081
Fixes #3082
Fixes #3086
Fixes #3087
Fixes #3089
Fixes #3098
Fixes #3099
Fixes #3101
Fixes #3102
Fixes #3110
Fixes #3114
Fixes #3117
Fixes #3118
Fixes #3119
Fixes #3126
Fixes #3128
Fixes #3135
Fixes #3139
Fixes #3143
Fixes #3145
Fixes #3150
Fixes #3151
Fixes #3159
Fixes #3162
Fixes #3165
Fixes #3166
Fixes #3168
Fixes #3170
Fixes #3177
```

Unchanged since 20 Dec (merged then): #925 (#3136), #1776 (#3063), #2106
(#3059), #2279, #2353, #2537, #2628, #2656, #2986, #3004, #3019, #3023,
#3024, #3030, #3032 (all #3036), #2690 (#3049, flag 3), #2846 (#3048), #2951
(#3083), #2971, #3021, #3022, #3026, #3028, #3029 (all #3037), #2975
(#3040), #2980 (#3052), #3042 (#3050), #3053 (#3061), #3065 (#3068), #3078,
#3079 (#3097), #3080, #3126, #3128 (#3132), #3101 (#3108), #3114 (#3113).

New since 20 Dec:

| Issue | Title (short) | Resolved by |
|---|---|---|
| #1315 | Sidecars: adoption, egress, network during stop, stop settings, visibility | #3109 (in #3183); #3067 had left only the health check |
| #2209 | Job throughput: 0.3.1's recording slower than 0.2.8's | #3160 (the drop is the guest, not the code) |
| #3033 | A stopped Bun leaves its eBPF hooks pinned | #3043 (in #3183) |
| #3046 | Flake: grill::image unpack | #3054 (via #3104, in #3144) |
| #3055 | Kernel-owner records: follow-ups | #3092 (in #3183) |
| #3062 | Flake: soak feature layer cycle-hook | #3064 (via #3104, in #3144) |
| #3069 | logs-search can't read s3:// or gs:// | #3075 (via #3104, in #3144) |
| #3070 | Bun crash-loops when a host workload's owner died | #3085 (via #3104, in #3144) |
| #3073 | Flake: published-ports test's own collision | #3084 (in #3183) |
| #3074 | One-shot exec of a missing program reports exit 1 (macOS) | #3084 (in #3183) |
| #3076 | Rollouts: events lost when a write times out | #3127 |
| #3077 | Rollouts: a summary per ended rollout | #3127 |
| #3081 | Rollouts: a carried step ends on a stale report | #3116 (in #3144) |
| #3082 | Rollouts: a silent node's step holds the budget | #3116 (in #3144) |
| #3086 | Orphaned host workload kill: follow-ups | #3094 (via #3104, in #3144) |
| #3087 | Flake: loop_watchdog | #3091 (via #3104, in #3144) |
| #3089 | Sidecars: follow-ups from #3067's reviews | #3109 (in #3183) |
| #3098 | Drain: follow-ups from #3090's reviews | maintainer's word (22 Dec). #3124 (M1), #3125, #3134 (in #3144) and #3153 (in #3183) all say "Part of"; none says fully resolved |
| #3099 | Cold moves: follow-ups from #3096's reviews | #3130 (remaining model gaps moved to #3129, Later) |
| #3102 | Orphaned workload kill as a cluster event | #3111 (full) + #3115 (partial, the `wtf` finding), both in #3183, which lists #3102 as fully resolved; maintainer's word |
| #3110 | Flake: pickle throughput floor | #3112 (in #3144) |
| #3117 | Lease cleanup races the lease reaper | #3122 (in #3144) |
| #3118 | Flake: test_council_history SoakRecord | #3122 (in #3144) |
| #3119 | relish_exec drops its TempDir before its Bun | #3122 (in #3144) |
| #3135 | Flake: ebpf sidecar restarted alone | #3140 (in #3144) |
| #3139 | Flake: source_bundle under ten megabytes | #3140 (in #3144) |
| #3143 | Audit: every forwarded route recorded twice | #3147 |
| #3145 | cluster_task_arrays writes after teardown | #3155 |
| #3150 | tmp_leaks.py's clean-up follows symlinks | a commit folded into #3144 (its appended bullet; not in #3144's top "Fully resolved" line, flag 6) |
| #3151 | test-linux leaks under the #3039 guard | #3154 (folded into #3144) |
| #3159 | Flake: process-runtime lane exits 123 silently | #3161 |
| #3162 | Process runtime: scale-up replacement leaves its service registered | #3163 |
| #3165 | relish test's testapp ports in the ephemeral range | #3172 |
| #3166 | Flake: age_classic "pq" key prefix | #3167 |
| #3168 | Flake: a_waited_council_stop before a leader | #3167 |
| #3170 | Timeline: same-second events reordered | #3173 |
| #3177 | Flake: healthy-disk upgrade verification | #3182 |

### 1b. Open PRs (3 more if they merge as described)

```
Fixes #3137
Fixes #3138
Fixes #3141
```

| Issue | Title (short) | PR | Notes |
|---|---|---|---|
| #3138 | Cold moves: a trickling import keeps a fenced move alive | #3174 (open, mergeable) | Stacked on #3164, which has merged. Says both "Part of #3138" and "Fully resolved … #3138" (flag 5) |
| #3137 | Flake: soak feature network renewal | #3146 (open, now mergeable; was DIRTY on 20 Dec) | |
| #3141 | Flake: autoscaler wired node s1 Address already in use | #3146 | |

### 1c. Draft

| Issue | PR | Notes |
|---|---|---|
| #656 | #3120 (draft) | Claims #656 fully resolved "together with the exit test in #3107". The maintainer accepted its wording on 22 Dec and it may leave draft. #3169 (open, CONFLICTING) carries #3120's and #3131's commits but its own body says only "Part of #659" (flag 4). Without #3120, #656 stays open. |

### Left out on purpose

- **#2885**: #3036 lists it fully resolved, but it's closed, milestone 0.4.0.
- **#2959, #2960, #3035**: Dependabot pull requests, not issues; #3041
  replaces #2960 and #3035 (close by hand or let Dependabot).
- **#3050** is a PR: the "fix #3050" in #3144's, #3121's and #3130's commit
  bodies does nothing.

## 2. Stay open: "Part of" only

| Issue | Partial in | What's left |
|---|---|---|
| #656 Drain | #3090, #3107, #3133 (#3120 draft would close it) | `relish wtf` for cordons and drains (#3120), the authorisation grant decision, the features rows |
| #657 Cold moves | #3096, #3121, #3148, #3164 (steps 1–4, all merged) | Every step says "Part of". #3164's "Left out": a real journaling app in runc (needs a multi-Bun runc harness), the exit test on loop/Btrfs as a cluster test, image pull during prepare (#3142, Later), drain by app policy (#659), move events (#3169). #3149 (Btrfs send/receive, xattrs/ACLs, cancel after activation) is Later. Plus the Wyse cold-move run the maintainer asked for (22 Dec). Flag 7 |
| #659 Drain that keeps state | #3131 (draft), #3169 (open, CONFLICTING) | the rest of #659 (policy-driven drain, the Redis demo, recovery) |
| #661 OS rollout drains before every reboot | #3106 (in #3183) | the real-Wyse exit test (laptop, later); `relish test --profile move`'s cases and PostgreSQL |
| #2121 Explicit volume retirement | #3060 (via #3104) | its last item, a move's source tombstone cleared once retention allows, looks done by #3148 (a day, through the same `VolumeRemove` path), but #3148 doesn't name #2121 (flag 8) |
| #2583 appliance journal and warm-reboot link | #3056 | the Wyse run (maintainer OK'd a fresh appliance build, 22 Dec) |
| #2621 per-command durable bookkeeping | #3036, #3058, #3136 | each owner's exec and record flushes |
| #2845 Agent game day | #3037, #3048, #3105 | the game day hasn't run live on the lab |
| #2955 Wall-clock sweep | #3036 | the test-apple entries. **Flag 1: a commit message closes it anyway** |
| #2967 Lab signing key | #3045 | the maintainer must create the lab signing secret |
| #3012 Agent-loop stall | #3037 | stays open until a gate soak shows no stall (the gate can close it) |
| #3017 Orphaned test processes | #3036, #3066 | origin unknown; #3066 says "the maintainer may close it as done" |
| #3025 Unknown cron outcome | #3036, #3066 | never reproduced |
| #3039 Tests leak temp directories | #3047, #3104 (full); #3088, #3095, #3105, #3144 (test-s3 and make-owner commits) (partial) | **stays open, maintainer, 22 Dec**. Its last known leaks (#3145, #3150, #3151) are fixed |
| #3051 Slow Python reverse lookup | #3057 (via #3104) | the host still answers slowly |
| #3171 CI root-storage step slower | a CI commit in #3144 ("Part of #3171") | no PR of its own; see section 3 |

## 3. Milestone 0.4.1 issues with no PR

The freeze moves or accepts each of these.

| Issue | Title | Note |
|---|---|---|
| #2109 | An ingress address that fails over between nodes: the Wyse exit test | lab |
| #2979 | ACME: renew against Let's Encrypt staging and on the Wyses | lab |
| #3171 | CI: x86 privileged Linux root-storage step from ~13 to >20 min | only a "Part of" CI commit in #3144 |
| #3175 | Cold moves: a retried import counts from zero while the leader remembers the furthest count, so a late retry is cancelled as stalled | known limit candidate; check whether #3174's first-byte mark changes it |
| #3176 | Cold moves: import progress counts bytes only, so many tiny files can read as stalled | #3174 covers the hashing side (one entry counts as 64 KiB) but says the copy's limit stays (#3176) |
| #3178 | relish move status shows no progress while the source hashes | #3174 adds `Hashing` reports to the leader; check whether `move status` shows them |
| #3179 | Cold moves: after a long hash, the record's imported bytes lag | #3174 starts the copy's clocks at its first byte; check whether it covers this |
| #3181 | Cold moves: no cluster test takes the "still hashing" (202) manifest loop over mTLS | test gap |

#2209, #3138, #3143 and #3145, on this list on 20 Dec, now have PRs (#3160,
#3174, #3147, #3155).

## 4. Flags and inconsistencies

1. **#2955 will close on the gate merge by mistake.** Commit `14197cdb8`
   (#3036's merge into the train) says "Only partly resolved: #2955
   (everything except the test-apple entries)". GitHub reads "resolved: #2955"
   as a closing keyword (the colon form counts) once the commit reaches
   `main`. Either accept #2955 closing (and file the test-apple entries as a
   new issue), or reopen it after the merge. The commit can't be reworded
   without rewriting the train. No other commit on the train closes an
   issue outside the Fixes list: the keywords found are #1315, #2279, #2353,
   #2537, #2656, #2980, #2986, #3004, #3019, #3023, #3024, #3026, #3030,
   #3032 (all in the list) and #3050 (a PR).
2. **20 Dec's flag 1 is resolved.** #3106 landed after #3125 and moved its
   `sync_os_rollout_drains` hook onto `Uncordon` (its body: "`DrainEnd` is
   gone (#3125)"). But #3106's summary still says "`relish uncordon`
   (`DrainEnd`) leaves the drain of a node a running rollout holds" and its
   question 7 says the drain still spends each app's own budget
   (`TODO(#1776)`), which #3124 changed. The code is right: no `TODO(#1776)`
   is left in `src/` on the train. Only the PR text is stale, which matters
   only if the release notes quote it.
3. **#2690 recurrence.** `docs/flakes.md` on the train has an Open row (a
   1.027 s LEAK-FAIL on `relish::agent::untrusted`, 19 Dec) linking #2690 and
   saying "if that issue closes at the gate, this row needs a successor
   issue". File that issue and relink the row before the gate, or drop
   `Fixes #2690`.
4. **#3169 carries #3120 and #3131 but claims only #659.** If #3169 merges in
   place of the drafts, the gate PR still needs #3120's `Fixes #656`. #3169
   is CONFLICTING with the train now (after #3183). #3120's `TODO(#661)`
   (DrainStatus doesn't say who owns a drain) can go: #3106 added `owner`.
5. **#3174's body says both "Part of #3138" and "Fully resolved … #3138".**
   Treated as fully resolved (same pattern as #3113 / #3114 on 20 Dec).
6. **#3144's top "Fully resolved" line leaves out #3150 and #3151**, which
   its appended bullets list as fully resolved (#3150 by a commit folded in,
   #3151 by #3154). Both are in the Fixes list.
7. **#657 has four steps merged and nobody claims it.** #3164 has #657's exit
   test (drain `--move-volumes`, every acknowledged write on the target, on
   plain directories in `test-cluster`, loop and Btrfs in `test-linux`). The
   maintainer asked for a Wyse cold-move run in 0.4.1 (22 Dec). Decide
   whether `Fixes #657` waits for that run, or #657 stays open for #3142 and
   the runc journaling app.
8. **#2121's last item looks done but isn't claimed.** #3148 removes a
   move's tombstone a day after it was set aside, through `VolumeRemove`,
   the same path as `relish volumes delete`, and keeps one whose move waits
   for recovery. #2121's remaining item was "clears a move's source tombstone
   once its retention allows". A `Fixes #2121` on the maintainer's word, or
   it stays open.
9. **Same-time merges.** #3121, #3153, #3111 and #3109 merged into the train
   on their own and are also listed in #3183; GitHub shows #3121 merged at
   03:46 UTC. Nothing to do; don't count them twice.
10. **#3098: "test-linux not run"** for #3124, #3125 and #3134 (20 Dec's
    flag 5). #3183's and #3144's CI ran the heavy jobs; confirm the gate's
    `test-linux` before closing on the maintainer's word.
11. **`docs/releasing.md` is still behind on the train.** The draft #3152
    (Part of #656, #657, #661, #1776) rewrites "Upgrading from 0.4.0" as of
    0.4.1: no node-by-node upgrade, a fresh cluster for train nightlies, the
    drain status JSON. Until it lands, the merged section still describes
    `relish history -o json` as `{"history", "rollouts"}`.
12. **New durable/wire changes since 20 Dec**, all under the existing 65/81
    note, no new bump: #3127 (rollout summaries), #3130 (fence `left`,
    council id), #3148 (`size_bytes`, sized-volume fields, the tombstone
    ledger), #3164 (`moving_cold`, `move_volumes`), #3106 (`DrainStalled`,
    `DrainOwner`), #3173 (`recorder` on events), #3147 (forwarding headers),
    #3109 (sidecar health). #3174 adds `Hashing` and a 202 answer (wire only).
    A train-nightly cluster from before any of them needs a fresh cluster.
13. **#3023**: fixed in code; the lab's declined-wipe check still needs the
    maintainer at the netboot terminal. Kept in Fixes.

## 5. Open PRs into release-0-4-1 (6)

| PR | State | Fully resolved | Partial / Part of | Notes |
|---|---|---|---|---|
| #3174 | open, mergeable | #3138 | (#3138, flag 5) | import and hashing floor, 64 KiB/s |
| #3146 | open, mergeable | #3137, #3141 | – | leases in one directory per user |
| #3169 | open, **CONFLICTING** | – | #659 | carries #3131, #3120 and the extended `qualify-drain.sh`; move events |
| #3120 | draft | #656 (with #3107) | #656 | wording accepted 22 Dec |
| #3131 | draft | – | #659 | wording accepted 22 Dec |
| #3152 | draft | – | #656, #657, #661, #1776 | releasing.md as of 0.4.1 |

Rebuild this list from the PR bodies just before merging the gate PR: more
PRs will land.

## 23 Dec decisions (maintainer: all as recommended)
- **#2955:** closes by mistake (commit 14197cdb8's "Only partly resolved: #2955"). Reopen it right after the gate merges; the gate PR body says so.
- **#657:** `Fixes #657` only if the Wyse cold-move run passes. If it fails: fix, or ship as a known limit and keep #657 open with a note.
- **#2121:** `Fixes #2121`. All 12 items verified on a18ffbdd8; quote the tests (retire.rs::owned_volume_removal_requires_explicit_selection_and_preserves_unrelated_data, move_guard.rs::a_tombstone_goes_a_day_after_its_move_completed_and_never_if_it_didnt, diagnose.rs::a_volume_no_app_claims_is_a_warning_with_its_size_node_and_command) plus the 403 tests from 0-4-1/2121-volume-delete-authz.
- **#2690:** closes at the gate; successor #3186 (0.4.2) carries the 1.027 s recurrence; flakes row relinked in PR #3187.

## Must land before the freeze (24 Dec)
- #3169 (move events + readers; carries #3120 and #3131 whole → close both drafts as superseded on merge). Round 2 review: merge after L-A/L-B/L-D.
- Laptop's L2/T2 PR right after #3169: OS-rollout drains get rollout-aware readers (review M-A: drained hint, wtf cordons/drain-blocked/drain-timed-out, same_drain keyed on owner) + L-C wording (drain-move-stuck measures time since last progress).
