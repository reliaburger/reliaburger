# Sizing: nodes without a council seat, and two writers on one volume

Both pieces have to be in the release candidate on 29 January.

**Decided on 2 January 2027 (reviewr):** studio-extra takes #3490 with #3507 in
one pull request, then #3527, and later #3499 and #3487. Studio takes #3517 after
step 2 of the Raft id plan. The list of what to leave out of #3487 is left out
from the start, each with a draft issue, and following a log through such a node
says that it can't show it. `bun cleanup --orphans` refuses and lists, if the
maintainer agrees. If #3527's check doesn't work on a VM, the work on it stops
there and reviewr hears about it.

**Added the same day (reviewr), both small:**

- **No answer that looks complete and isn't.** In 1.0 the metrics and the
  dashboard pages of a node without a seat say what they leave out, and that a
  council node can show it. The pages need one sentence each. The metrics answer
  has a list of warnings already, but none that fits, so `QueryWarning` gets a
  variant, `OnlyThisNode { node_id }`. `relish` reads that list, so it's a change
  of an API answer and has to be in by 24 January. It needs no bump: nodes send
  each other rows only, and the node that was asked adds the warnings. Laptop's
  #3434 makes `relish` survive a warning it doesn't know.
- **A restore and a move use #3527's check,** in the same pull request if each
  needs only a call. By reading, they do: before the restore in
  `src/bun/agent/commands.rs`, and in `source_refusal` and `target_refusal` in
  `src/cluster/move_guard.rs`, which already refuse a move with a reason. A check
  at the move's rename would be too late, because the copy has been made by then.

Written by an AI agent (Claude) on 2 January 2027 by reading the code at
0642854bf (0.4.3, frozen) and the unmerged 1.0 branches. Nothing was built or
run for it. "By reading" means that no test has shown it yet.

## In short

| | Nodes without a seat | Two writers on one volume |
|---|---|---|
| Issues | #3487 (steps 2 and 3), #3490, #3499, #3507, #3517 | #3527, points 1 to 3 |
| One fix for all? | No. Five causes, one shared test cluster | Yes: one check, used in three places |
| Stored format | No change | No change |
| Format between nodes | **One new field, for #3507. Laptop has to know by 12 January** | No change |
| Pull requests | Four | One |
| Waits for | The Raft id branch (#3517) and #3474 (#3499) | Nothing |
| First to leave out | The part of #3487 listed below | Nothing. The three points belong together |

Start #3490 and #3527 first. Neither waits for another branch. #3490 lets
people run commands without a token, and #3527 can damage data.

## Nodes without a council seat

### What each issue needs

**#3490: a node without tokens lets everybody in.** `auth_middleware`
(`src/sesame/auth.rs:766`) takes an empty token list to mean "new cluster". The
new rule, only for an empty list on a node with a council and a service token:

- Let the request through only if the node knows that the cluster has no tokens:
  its own copy has none and has applied the entry that made this node a voter, or
  the leader's view has none.
- **Corrected later on 2 January.** This first said "holds the council's security
  state". That would have locked people out: a cluster with a master key and no
  `bootstrap_path` has no such state until its first token, and nobody could have
  made that token.
- Otherwise answer 503 and say that the node doesn't have the tokens yet.

The registry already refuses in that case (`src/pickle/registry_auth.rs:84`). A
development cluster without a master key has no service token and stays open, as
it does on purpose today. The rule asks the state and not only the list, because
the list follows the state a moment later.

On a plaintext cluster, a node without a seat can never get the tokens, so it
would refuse every person for good. The leader still answers. That is right, but
users will see it, so the text goes to the maintainer.

Saving the leader's view on disk, as the issue suggests, would be a new stored
format. It isn't needed for safety. Leave it out.

**#3507: workload tokens are refused.** Two causes. `node_view`
(`src/sesame/types.rs`) leaves the signing config out, and `bun` builds the
verifier once, at start (`src/bin/bun.rs:4099`). The fix:

- `SecurityView` gets one new field with the issuer and the public keys, active
  and retiring. `SecurityView` refuses unknown fields, so **this changes what
  nodes send each other and needs a `protocol` bump**.
- The verifier always exists, empty until the first refresh.
- `/v1/identity/jwks` reads the same keys.

The field, sent to laptop on 2 January:

```rust
pub struct SecurityView {
    // the fields it has today, and:
    /// What checks a workload's token. Absent when the cluster signs none.
    pub workload_keys: Option<WorkloadKeys>,
}

/// The public half of the cluster's signing config. No private key, wrapped or
/// not.
#[serde(deny_unknown_fields)]
pub struct WorkloadKeys {
    /// The issuer that a token has to name.
    pub issuer: String,
    /// The key that signs new tokens.
    pub active: WorkloadKey,
    /// Replaced keys that still verify until their `not_after`.
    pub retiring: Vec<RetiringWorkloadKey>,
}

#[serde(deny_unknown_fields)]
pub struct WorkloadKey {
    /// The `kid` its tokens declare.
    pub key_id: String,
    /// Ed25519 public key bytes.
    pub public_key_der: Vec<u8>,
}

#[serde(deny_unknown_fields)]
pub struct RetiringWorkloadKey {
    /// The `kid` its tokens declare.
    pub key_id: String,
    /// Ed25519 public key bytes.
    pub public_key_der: Vec<u8>,
    /// Unix seconds after which its tokens are refused.
    pub not_after: u64,
}
```

The retiring keys have a type of their own (laptop's wish), so that a change to
the stored `RetiringOidcKey` doesn't change what nodes send each other.
`SecurityView` is only kept in memory, so the state format doesn't change.
Laptop writes the `protocol` bump on top of this branch, and wants the finished
code by about 20 January.

It could be done without a new field, by sending the existing signing config
with an empty private key. I advise against it: a key that looks present and
isn't would be fixed into the 1.0 format.

**#3499: unsigned images run.** The deploy asks the node's own catalogue
(`src/bun/agent/launch.rs:295`, `:341`, `:373`), and "not found" counts as an
outside image. The fix: when the image isn't found there, ask the leader with
`catalog_snapshot`, and refuse the deploy if the leader can't answer. The pull
already asks the leader the same question, so the request itself isn't new.

- The question mustn't run on the agent loop. `answer_after_cosign` already
  answers a deploy from a task of its own, and this can go the same way.
- The agent has no handle on the registry state today, so one has to be passed in.
- It also fixes the member whose copy is behind.
- By reading, an old entry on a node that lost its seat can't let an unsigned
  image in: the deploy is pinned to the digest that was verified. It can run an
  older signed image. That part belongs to #3498.

**#3517: no way back while the first node is down.** The issue says that a node
without a seat has saved no council members. By reading, it has: `relish join`
writes `council.json` beside the node's certificate, and the node refreshes it
every 30 seconds. Startup uses it only to check who may lead, not to find the
cluster (`src/cluster/runtime.rs:503`). The fix is to add those addresses to the
ones from the config when the node has no Raft data. That's a few lines, and no
new file.

- Studio's branch `1-0/raft-id-per-store` rewrites this code. It uses the saved
  council only for a node without a join address, so it doesn't fix this issue,
  but the fix fits on top of it. It could also be studio's.
- It doesn't help a plaintext cluster, which has no certificate directory, or a
  node that was off while every council address changed.
- `relish setup` can then stay as it is.

**#3487, steps 2 and 3: empty answers.** Step 1 (writes reach the leader) is done
on `1-0/seatless-node-reads`. Steps 2 and 3 are drafted on
`1-0/seatless-reads-wip`, 840 lines that have never been compiled:

- a table in which every `GET` route says what it does on a node
  without a seat;
- one layer that forwards the marked routes with the caller's own credential;
- the dry run that fails when it can't read the policies.

Both branches sit on `1-0/3420-promise-9`, which has to merge first or with them.

### Does one fix cover several?

No. They share a cause in words ("the node's own copy is empty") but not in code.
What they share is the test: `tests/seatless_node.rs` starts three real processes
with `council_size = 1`. Each fix adds its case there.

#3490 and #3507 change the same two files, so they can be one pull request if the
12 January date holds. #3498 (a node that lost its seat) is in studio's Raft id
plan and isn't counted here.

### Who else changes these files

| File | For | Also changed by |
|---|---|---|
| `src/sesame/auth.rs`, `security_view.rs` | #3490, #3507 | Nobody on a pushed branch. Studio's #3498 will change what the view is used for |
| `src/sesame/types.rs` | #3507 | `1-0/3403-raft-cleanup`, `1-0/3404-format-level` and #3474, in other parts |
| `src/bin/bun.rs` | #3490, #3507 | Studio's Raft id, #3474, `0-4-4/wide-identities`, small changes each |
| `src/cluster/runtime.rs` | #3517 | **Studio's Raft id, about 700 new lines, the same function** |
| `src/bun/agent/launch.rs`, `deploy_ops.rs` | #3499 | **#3474 (namespace keys), about 300 new lines** |
| `src/bun/api.rs`, `api/apply.rs`, `relish/commands.rs` | #3487 | Laptop's `1-0/3434-small-items`, studio's #3485 |

Laptop's #3434 also removes and renames routes, so the table in #3487 has to
follow it. A trial merge of both seatless branches with studio's Raft id branch,
and of step 1 with `1-0/3434-small-items`, showed no text conflict. That says
nothing about whether the result compiles.

### Order

1. **#3490.** Waits for nothing.
2. **#3507.** The name and type of the field go to laptop by 12 January, the code
   by 24 January.
3. **#3487.** After `1-0/3420-promise-9` and #3434.
4. **#3499.** After #3474.
5. **#3517.** After step 2 of the Raft id plan, which is due on 12 January.

### What to leave out if it doesn't fit

Leave out of #3487 first. Each stays in the table as a known gap, with its issue:

- the dashboard pages for GitOps, proposals and batches: a browser session
  belongs to one node and can't be passed on;
- metrics and charts that show only this node's instances;
- `POST /v1/build` into another namespace, and a fault by an agent token. Both
  need a design decision first, not just forwarding.

Following a log through such a node shows nothing today and gives no reason. If
it isn't fixed, it should at least say so.

Then #3517, which has a workaround: list several nodes in `join`. I wouldn't
leave out #3490, #3499 or #3507. The first two are security bugs, and #3507's
format can't wait until after 1.0.

## Two writers on one volume (#3527)

### One check

A function that answers: which processes outside this Bun's records have this
volume mounted? For each process below `/sys/fs/cgroup/reliaburger/`:

1. Skip it if its cgroup belongs to an instance this Bun holds.
2. Read `/proc/<pid>/mountinfo` for the mount points in its namespace.
3. Compare the device and inode of `/proc/<pid>/root/<mount point>` with those of
   the volume's directory.

Comparing device and inode avoids matching paths, which differ between a plain
directory, a Btrfs subvolume and a loop mount. **Nobody has tried this. An hour
on a VM comes before any code.** `process_control.rs` already has a function that
lists every process below a cgroup.

If the check itself fails, the start and the delete are refused. "Can't tell"
mustn't read as "nobody".

### Three places

| Point | Where | What happens |
|---|---|---|
| 1. Start | `prepare_storage`, `src/bun/agent/volumes.rs:157`, in the blocking task before the volume is handed out | The deploy is refused. The text names the volume, the process and its cgroup |
| 2. Clean-up | `cleanup_orphaned_pins`, `src/bin/bun.rs:1349`, before anything is removed | It lists the running workloads and refuses |
| 3. Delete | `retire_managed_volume`, `src/grill/volume/retire.rs`, beside `refuse_foreign_mounts` | It refuses. Today's check reads only Bun's own mount table, and a container's mounts aren't in it |

**For the maintainer:** the issue lets `bun cleanup --orphans` stop the workloads
or refuse. I'd refuse. The command removes kernel rules today, and stopping
somebody's database would be a new power behind the same `--yes`. The text then
says how to stop them. `docs/linux-servers.md` already has the command.

### What could go wrong

- **Refusing a healthy deploy.** An instance that Bun has just dropped from its
  records may still be exiting. Init containers and sidecars mount the same
  volume under other names. Both need tests, and the refusal has to allow a retry.
- **Two Buns on one host**, as in our tests: clean-up would see the other's
  workloads. It has to list only those that no running Bun holds, or the tests
  need their own cgroup root.
- **Not covered:** rootless runc, whose cgroups are elsewhere; host processes,
  which mount nothing; a restore or a move that replaces a volume which an unknown
  container still writes to. The last one is worth an issue of its own.

### Who else changes these files

Nobody changes `agent/volumes.rs` or `grill/volume/` on a pushed branch. Studio's
#3485 changes one line in `api/volumes.rs`. In `bin/bun.rs` only the clean-up
function is touched, and the only branch near it is `0-4-4/wide-identities`, which
changes the kernel-rules check at start.

Points 4 and 5 of the issue (the retry under a new name, `relish wtf`) stay out.
Point 5 would meet about 1,300 changed lines in `wtf/diagnose.rs` on studio's
#3485 branch.

The two wrong places in `docs/linux-servers.md` (8.2 and section 10) go into the
same pull request.

## Formats

| What | Stored? | Between nodes? | By |
|---|---|---|---|
| #3507: public signing keys in `SecurityView` | No | **Yes, `protocol`** | Name to laptop by 12 January |
| Everything else here | No | No | |

#3517 reads `council.json`, which studio's branch already gives a schema number.
This work adds nothing to it. New error answers (503, a refused deploy, a refused
delete) use the shapes the API has.

## How long

The figures are for an agent session like mine doing the work on the Studio. The
code is small, so the runs and the waiting decide. Measured on 2 January with six
build jobs: `make ci` takes 19 minutes, and the tests of `make test-linux` in the
VM take 17 minutes plus the build. I haven't measured `make test-cluster`.

| Pull request | Writing (my guess) | Runs, at three rounds | On real machines |
|---|---|---|---|
| #3490 and #3507 | 30 minutes | 1 hour and `test-cluster` | 3 VMs, one without a seat |
| #3487 | 40 minutes | 1 hour and `test-cluster` | The same VMs |
| #3499 | 30 minutes | 1 hour and `test-cluster` | The same VMs, with an unsigned image |
| #3517 | 15 minutes | 1 hour and `test-cluster` | 4 VMs, repeating the run in the issue |
| #3527 | 40 minutes, after the trial | 1 hour and `test-linux` | 1 VM, all five rows of the issue's table |

So the first piece is about a day of work on the machine, and the second about
half a day. **Reviews and waiting for the Mac and the VM come on
top, and I have no measured basis for them.** If each pull request needs two
review rounds and each round takes a day, plan:

- **#3527:** three days. Started on 5 January, it's in review by 8 January.
- **Nodes without a seat:** six to eight days, because #3517 and #3499 wait for
  other branches. Started on 5 January, the last one is ready by about 16 January,
  if the Raft id step is done on 12 January.

Both fit before 24 January with a week to spare, if somebody starts in the week of
5 January. If that slips to after 15 January, leave out the #3487 list above.

One session can do both, one after the other. They don't share files apart from
`src/bin/bun.rs`.

## What I didn't check

- Nothing was run: not the mount check, not #3517's cause, not that the drafts
  compile.
- How many existing tests rely on the open window that #3490 closes. This is the
  likeliest surprise in the first piece.
- What happens in #3527's check to an instance that Bun has a record of but can't
  take over after a restart. Normally Bun takes its old instances over before it
  accepts deploys (`src/bin/bun.rs:2964`), so the check doesn't see them.
