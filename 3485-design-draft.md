# #3485: name all seven reasons an app waits for its volume's node

Design only; nothing built. By reading, on `1-0/3488-3485-forced-drain-home` with the #3488 fix in.

## Which answers change

`GET /v1/diagnostics/apps` only. Everything else is a reader of it: `relish apps`, `relish inspect`, `relish apply --wait`, `relish wtf`, `relish agent` (context, why), the TUI and the dashboard's app page (`src/bun/api/ui.rs`, built on the server).

## The wire type

`DesiredAppEvidence` (`src/bun/diagnostics.rs`) has `#[serde(deny_unknown_fields)]`, and so has `UnheardVolumeHome` inside it. So a new field is refused by an old reader: **protocol bump**, no state bump. The Raft log and `DesiredState` aren't touched.

Replace `volume_home_away` and `volume_home_unheard` with one field:

```rust
pub volume_home_problem: VolumeHomeProblem,

#[serde(tag = "status", rename_all = "snake_case")]
pub enum VolumeHomeProblem {
    None,                 // the leader looked, and nothing is wrong
    Unknown,              // no pass yet, or the leader can't be reached
    Problem(HomeProblem),
}

/// The home with a problem whose replica has the lowest ordinal.
pub struct HomeProblem {  // no deny_unknown_fields, see below
    pub replica: u32,     // its ordinal
    pub node: String,
    pub code: HomeProblemCode,
    pub message: String,  // follows "waits for NODE, which holds its volume: "
    pub for_secs: Option<u64>, // labels_unheard only, as today
    pub more: u32,        // further homes of this app with a problem
}

#[serde(rename_all = "snake_case")]
pub enum HomeProblemCode {
    Away, LabelsUnheard, LabelsDiffer, Unreported, NotReady, Cordoned, NoRoom,
    #[serde(other)]
    Other,
}
```

- `Unknown` is its own status, and the field has no `serde(default)`: an answer without it must not read as "no problem".
- `#[serde(other)]` turns an eighth code into `Other`, and the reader prints `message`. `HomeProblem` must not deny unknown fields, or a later addition would still refuse the whole row. This follows #3404/#3411's direction; check the final wording of those rules before building.
- **One problem per app** (decided by the coordinator, 2 January 2027): the one of the lowest replica ordinal, so every leader gives the same answer from the same state. It names the replica and the node. `more` counts the app's other homes with a problem. It sits in `HomeProblem`, the part that may grow, so naming them all later needs no new top-level field. `describe()` ends with `, and N more` when it isn't 0, so nobody thinks that solving the first one is the end of it.
- "Is it waiting?" isn't in the field. A reader sees that from the placements. Since #3488 that isn't "no placement at all" but `scheduled_replicas < desired_replicas`, with one exception below.

## The smallest change

1. `HomeWait` becomes `HomeProblemCode` (it already has the seven variants and their sentences). `VolumeHome::reserve` keeps returning it.
2. `PassPlan` gains `home_problems: BTreeMap<AppId, HomeProblem>`. The pass fills it from the waits `reserve` finds, in place of the line it only logs now, and for placed volume apps whose home is away (the one check the pass doesn't do today: a converged app is skipped). Two things follow from `more` and from the lowest ordinal:
   - `reserve` stops at the first home that waits. It has to judge the rest too, to count them, without reserving anything. Homes are a map by ordinal since #3488, so they already come in order.
   - An app can have both kinds at once: replica 0 placed on a node that's away, replica 1 waiting. Both go into one list ordered by ordinal, and the first wins, whichever kind it is.
3. The leader keeps the last pass's map in memory with the term it was made in: a `tokio::sync::watch` written after each pass, read by the handler. A map from another term reads as `Unknown`. Nothing goes to Raft.
4. `leader_knowledge` (`src/bun/api/node_info.rs`) already carries what only the leader knows into `council_app_evidence`. The map goes in there, and `labels_unheard_secs` goes away as an input of its own (the pass needs the seconds, so it reads the same members).
5. The route already goes to the leader. Where a node answers for itself because it can't reach it, every volume app says `Unknown`. Confirm this path first: that fallback is the case most likely to say "fine" by accident.
6. One `describe()` on `HomeProblem`, used by every reader, so the words are the same everywhere.
7. `wtf`: one finding id per code. Keep `volume-home-away`, `volume-home-unheard` and `volume-home-mislabelled`; add `volume-home-unreported`, `-not-ready`, `-cordoned`, `-full`, each with the step that ends it. `Unknown` gives an UNKNOWN row, never `under-replicated`. `read_mislabelled_homes` stays: it also serves the warning for an app that runs on a node that no longer matches, which isn't a wait, and it names the missing label.

## Tests to write first

- For each of the seven: a pass over an app in that state gives the code and the node (table test beside the `HomeWait` tests), and the same through `council_app_evidence`. Away also while still placed.
- The same seven for an app with one replica running and one home waiting (new since #3488).
- While a forced drain holds the replica stopped and another runs: no problem named, even with the node away. After the uncordon: `away`.
- Two homes with different problems: the lowest ordinal is named, with its replica, and `more` is 1. The same when the lower one is placed and away and the higher one waits. Planned twice from the same state, by two leaders, the answer is the same.
- Each reader prints `describe()` for each code; `wtf` gives its finding and no `under-replicated`.
- New term before the first pass, and no leader: `unknown` in every reader; `apply --wait` doesn't call the app fine.
- JSON with an unknown code and an extra field in `HomeProblem` parses to `Other` and prints the sentence.
- The problem goes when the app is placed on a healthy node, stopped or deleted.
- A pass that only finds a wait commits no Raft entry.
- Contract snapshot of the answer (`src/bun/api/contract_tests.rs`).

## How it fits with #3488

Same series, after it: #3488 needs a state bump, #3485 a protocol bump, so they can share the release's pair.

- #3488 makes this more visible: an app can now wait for one home while its other replicas run, after an uncordon before the node is back. `away` and `labels_unheard` already name that; the other five show as `1/2` with no reason until #3485 lands. For `labels_differ`, `wtf` gives the warning for a running app (`placement-label-mismatch`, "stays on"), which is the wrong wording for the waiting replica. #3485 fixes both by asking the field, not `placed.is_empty()` (`src/relish/wtf/diagnose.rs`, `check_replicas` and `check_mislabelled_homes`).
- The pass reads `awaited_homes`, which already skips homes a forced drain holds. So the field needs no drain rule for waits; the away check for placed apps must reuse `held_beside_others`.
- Suggested commits: (1) the type, `PassPlan::home_problems` and the evidence, with the protocol note; (2) the readers and their shared words; (3) the `wtf` findings; docs in each.

## To decide

- A one-replica app under a forced drain with its node off says `volume-home-away` today, and keeps doing so here. `relish uncordon` is the real next step. Worth changing in `wtf` with this work, but the standby failover advice hangs off the same finding.
