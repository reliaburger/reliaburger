# Spike F1: a writer lease that holds when Bun doesn't

26 December 2026, against `release-0-4-2` at
[`926127630`](https://github.com/reliaburger/reliaburger/tree/926127630).
Part of [#2114](https://github.com/reliaburger/reliaburger/issues/2114).

The [0.4.2 plan](2026-12-11-plan-0.4.2.md) ("0. Two spikes first", F1) makes
this spike the go or no-go for automatic failover, and its questions 2 and 3
hang on it: failover is automatic after `failover_after` only if a writer
lease, enforced by the workload owner, keeps the old home from writing once
the standby takes over. If no lease holds with Bun dead, failover becomes
operator-confirmed only.

## Verdict: go

**Automatic failover is safe with a writer lease, on five conditions the
product code must meet** (below). The model holds them under every fault the
plan lists, and breaks the moment any one of them is taken away.

| Parameter | Value | Why |
|---|---|---|
| Lease | 60 s, from when Bun *sent* the renewal, on the home's boot clock | Onion's `CONSUMER_VIEW_LEASE`; rides out about 40 s without a leader |
| Renewal | every 10 s | six chances per lease |
| Owner's stop budget | 10 s before expiry; SIGKILL if already past | the app is gone *by* expiry, not after it |
| Margin | 20 s, on the leader's clock | Onion's `CONSUMER_DISCHARGE_MARGIN`; covers clocks up to 14% apart |
| Drift the design assumes | at most 1% (10,000 ppm) | real clocks are within 0.05%; the margin covers 14% |
| `failover_after` | 120 s (question 2) | at least lease plus margin, so the lease costs no downtime |

The bound the margin must meet, for clocks within ρ of true time:

```text
margin >= lease × 2ρ / (1 − ρ)
```

The home's lease runs out at most `lease / (1 − ρ)` of true time after it sent
the renewal. The leader served that renewal later, and waits at least
`(lease + margin) / (1 + ρ)`. The second must not be shorter than the first.
For a 60 s lease that's 1.2 s at 1% drift and 13.3 s at 10%; 20 s covers up
to ρ = 1/7. The model shows the bound is tight: with the required margin the
leases never overlap, and with 10 ms less they do
(`the_required_margin_is_tight`, at five drifts from 0.1% to 20%).

So drift isn't what sizes the margin. We keep 20 s because it's Onion's, and
because with `failover_after` at 120 s the leader's wait of 80 s is hidden
inside it anyway.

## The five conditions

1. **The workload owner enforces the lease.** It outlives Bun, so a crashed
   or hung Bun can't leave the app running past its lease. It stops the app
   `stop_budget` before expiry, so the stop has finished by expiry, and kills
   it outright if it finds the lease already past. The budget must cover the
   longest stop plus one late check on a fast clock:
   `stop_budget >= (stop_max + check_interval) × (1 + ρ)`. Without this,
   question 3's option (b), a zombie writes for ever
   (`a_lease_only_bun_enforces_lets_a_zombie_write`).
2. **The lease is anchored to the send, on this boot's clock, and dies with
   the boot.** It runs from when Bun sent the renewal (as `ViewLease::renew`
   does), on `CLOCK_BOOTTIME` (`onion::lease::boot_clock_ns`); a grant never
   shortens it, an older epoch's grant never replaces a newer one, and it's
   never written to disk. Bun never starts a standby-protected app without a
   lease granted since this boot, checkpoint or no checkpoint. A lease read
   back after a reboot is measured against a clock that started again near
   zero, and the old home starts the app beside the standby
   (`a_lease_that_survives_a_reboot_makes_a_second_writer`). A lease that
   ran from the grant's *arrival* lets a late grant restart a home that has
   already been failed over (`a_grant_that_arrives_after_the_failover_restarts_nothing`).
3. **The leader grants only after proving it leads, and only to the
   placement.** A renewal is answered after a leadership proof that started
   after the request arrived, which is what `SharedProof` in
   `src/council/proof.rs` gives every `is_leader()` caller, and only if the
   council places the app on that node at that epoch. A deposed leader cut
   off with the home would otherwise keep it alive for ever
   (`a_deposed_leader_that_skips_the_proof_makes_a_second_writer`).
4. **The leader measures silence on its own clock, from its own takeover.**
   It remembers when it last served each home, in memory, per term; a new
   leader counts from when it took over, as `ConsumerContacts` does. A
   leader that assumed an old silence would fail over too soon (mutant m4
   below). It must also refuse renewals for an app while that app's failover
   is being committed, as `ConsumerContacts::begin_discharge` does.
5. **Failover waits for both clocks:** the home Dead in gossip for
   `failover_after`, and silent for `lease + margin`, with quorum and a
   standby holding a complete cut (`should_fail_over` in the model). Gossip
   is the policy; the lease is the safety.

0.4.0's failover address ([plan](2026-12-06-plan-failover-ingress-address.md),
"The lease, with three fences"; `src/address/`) already makes the same
argument for an address, with a 5 s lease, a 2 s margin, the kernel's address
lifetime as its dead-Bun fence, and its own model
(`src/address/model_tests.rs`, clocks up to 1% apart). F1 differs in what it
fences (a container's writes, through the workload owner), and adds what an
address doesn't need: reboots that read a placement checkpoint, zombies, a
frozen VM, and a margin bound shown to be tight. Group 4 should build the
leader's side on `AddressContacts`' pattern rather than a third copy.

## The model

`src/moves/lease_model_tests.rs`, beside S12's `model_tests.rs`. Three nodes
(the home, the standby and a bystander) and one standby-protected app, in
100 ms steps of true time, with each node's clock running at its own rate.
It interleaves:

- Bun crashes, the container kept running by the workload owner;
- partitions into two islands, with the council's quorum on at most one, and
  a deposed leader on the other that still believes it leads;
- zombies: a node cut off with its Bun dead and its container running
  (Smoker's `node-kill` without `kill_containers`);
- leaders stepping down, and elections that take up to 30 s;
- power cuts, and nodes that power back on with a fresh boot clock and start
  Bun from the placement checkpoint, half the time inside a partition,
  before they've heard any leader;
- messages delayed (8% by up to 20 s, 2% by 20 s to two minutes),
  duplicated and lost;
- clocks within the drift bound of true time, two times in three at either
  extreme, changing rate every 30 s or so.

After every step it checks three invariants:

- **I1, one writer:** at no instant do two nodes run the app.
- **I2, the owner's promise:** no node runs the app at or past its lease's
  expiry, on its own clock.
- **I3, disjoint leases:** when a failover commits, the old home holds no
  lease still valid by its own clock, counting grants still in flight to it.

Then the faults stop, and within 90 s exactly one node, the council's home,
must be running the app, and must have been for 30 s (liveness).

## Evidence

| Test | What it shows |
|---|---|
| `one_writer_with_the_recommended_lease` (proptest, 128 cases) | I1–I3 and liveness with the recommended parameters, clocks 0%, 1% and 10% off true time, `failover_after` of 0, 10 s and 120 s, 200 to 900 s of faults |
| `one_writer_with_any_lease_and_the_required_margin` (proptest, 128 cases) | any lease from 10 to 120 s, drift up to 20%, margin exactly the bound plus two steps: the bound is enough |
| `the_required_margin_is_tight` | the bound plus 3 ms holds; 10 ms less breaks I3, at 0.1%, 1%, 5%, 10% and 20% drift |
| `a_powered_off_home_fails_over_and_comes_back_as_the_standby` | the exit test's shape: served from the standby within the bound, the old home rejoins as standby, the app fails back |
| `a_zombie_home_stops_itself_before_the_standby_starts` | a cut-off home with a dead Bun stops by its own lease first |
| `a_home_that_reboots_into_a_partition_waits_for_a_lease` | a rebooted home that believes it's home from its checkpoint never starts the app |
| `a_grant_that_arrives_after_the_failover_restarts_nothing` | a grant held up 150 s lands on the old home after the failover and changes nothing |
| `a_deposed_leader_that_proves_its_quorum_grants_nothing` | the old leader, cut off with the home, refuses its renewals |
| `random_faults_find_each_missing_piece` | random faults alone, no directed schedule, find each knob switched off within 256 runs |
| `the_model_reaches_every_fault` | across 64 runs, failovers, zombie stops, deposed-leader refusals, old-epoch refusals, checkpoint waits, leader changes and power cuts all happen |

And the model catches a broken design. Each of these mutants of the
product's pieces, switched on one at a time with the rest correct, fails the
tests listed (run on this branch, not committed):

| Mutant | Fails |
|---|---|
| m1: the leader waits only the lease, no margin | `one_writer_with_any_lease_and_the_required_margin`, `the_required_margin_is_tight`, `failover_waits_for_every_condition` |
| m2: the owner stops at expiry, not before it | both proptests and five directed tests |
| m3: the lease runs from the grant's arrival | `one_writer_with_any_lease_and_the_required_margin`, `a_grant_that_arrives_after_the_failover_restarts_nothing` |
| m4: a new leader trusts a silence it didn't see | both proptests, `a_deposed_leader_that_proves_its_quorum_grants_nothing`, `the_model_reaches_every_fault` |
| m5: the leader grants a renewal at any epoch | both proptests, `a_powered_off_home_fails_over_and_comes_back_as_the_standby`, `the_model_reaches_every_fault` |

Two of them are hard for random faults alone. m1 needs the home's clock slow
and the leader's fast in the same partition, which the recommended
parameters' 20 s margin hides until clocks are 14% apart; the proptest that
sets the margin to exactly the bound finds it at once. m3 needs a grant
delayed past the whole silence, landing on a home the instant it's back in
touch, before any new assignment: exactly the kind of case group 4's
`failover-recovery` profile should script.

The first version of the model missed m2 and m3, and so did the first
version of `random_faults_find_each_missing_piece`, for three reasons worth
keeping. A kill that took no time let an owner that stopped at expiry pass;
partitions re-shuffled every 40 s or so, too short to outlast an 80 s wait;
and the seed went in as `seed | 1`, as in S12's model, so seeds 2k and 2k + 1
ran the same case and half of every proptest was a repeat. Now a kill takes a
step, a partition lasts until it heals (two minutes on average), and the
seed goes through splitmix64 first.

Both proptests also pass at 4,096 cases each (`PROPTEST_CASES=4096`, 19 s).

## What the lease rests on

- **A clock that counts while the node is paused.** `CLOCK_BOOTTIME` counts
  through a suspend. Whether a guest's boot clock counts through a
  hypervisor pausing the whole VM isn't something we know: if it doesn't,
  the old home wakes up with time left on its lease and writes beside the
  standby until it runs out
  (`a_vm_whose_clock_stops_while_frozen_breaks_the_lease`). If it does, the
  owner's first check after the thaw kills the app, and the only overlap is
  the kill itself, one step in the model
  (`a_vm_whose_clock_counts_while_frozen_overlaps_only_for_the_kill`); on a
  real machine it's however long the container runs before the owner is
  scheduled. Either way the writes land in the old home's diverged copy,
  which question 8 keeps aside. Group 4 should measure a paused QEMU guest's
  `CLOCK_BOOTTIME`; the plan's Risks already list the frozen VM as a test
  case.
- **A stop that finishes.** The owner's budget assumes a SIGKILL ends the
  container within `stop_max`. A process stuck in uninterruptible sleep on a
  dead disk can outlast it.
- **An owner that lives, or a cgroup.** If the owner itself dies (the OOM
  killer, say), nothing stops its workload before the lease runs out. Group
  4 arms a parent-death signal for a leased host process on Linux, and a
  guardian the owner forks before the workload starts empties the
  workload's cgroup (`cgroup.kill`) the moment the owner's end of their
  pipe closes, which covers a container's processes too (#3269). The
  guardian lives in the root cgroup, so killing the owner's unit cgroup
  misses it, and its owner replaces it if it dies. What's left rests on
  Linux 5.14 with cgroup v2: Bun refuses a leased container on a rootless
  node (no cgroup of its own, #3284) or without `cgroup.kill`; a host
  process on macOS relies on the owner alone; and someone who kills both
  the owner and its guardian on purpose gets what they asked for.
- **For liveness only:** once the faults stop, messages arrive within 1.5 s
  and a leader stays elected. Each new leader counts silence from its own
  takeover, so leaders changing faster than every 80 s delay a failover. They
  never make it unsafe.

## What the lease costs

- **A council without quorum for about 40 s stops every standby-protected
  app.** The home can't tell "I'm cut off" from "nobody can grant", so it
  stops at `lease − stop_budget` after its last grant, 50 s at best and about
  40 s at worst, depending on where the outage falls between renewals. That's
  the price of fencing without hardware, and it's the same trade Onion's view
  lease makes. Raft elections take seconds, so only a real outage hits it.
  It's a line for the manual.
- **A zombie home's writes are lost.** Between being cut off and its lease
  running out, up to 60 s, a home still answers clients that can reach it.
  Those writes are in its diverged copy, not on the standby. The stated
  window (`max_loss`) is about the copy's age; the downtime bound
  `relish inspect` shows (question 4) should add this.
- **Renewals.** One per protected app every 10 s, each behind a leadership
  proof that `SharedProof` shares with every other caller in the same round.

## What the model leaves out

The copy itself (group 3), Raft's own log (the model has one leader per
quorum island and a deposed one on the other side), more than one app, and
the manual path. `relish volumes failover --yes` skips the lease wait on
the operator's word that the node is off; it can't be safer than that word,
so the manual chapter has to say so plainly.

## For the book

The new chapter, "When a Node Dies" (`21-when-a-node-dies.md`, question 16),
starts in this PR with its opening and two draft sections: the writer lease,
and proving it with the model. Its later sections follow group by group.
