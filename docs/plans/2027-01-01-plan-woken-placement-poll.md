# Waking the placement poll (#3374): design, no code yet

**Protocol.** Yes, one new endpoint, and nothing that exists changes: not the placement answer, a report, a receipt or stored state. A node that asks an older leader gets a 404 and keeps its timer, and an older node never asks. So it can go in on its own, unused, before the behaviour, and it would also work alongside older nodes after 8 February. Whether a new endpoint still gets its own protocol number is the maintainers' call; nothing here needs one.

## The problem

A node asks the leader for its placements every 2 s. An edit on runc waits for that poll three times: to hear of its grant, to get the catalogue that names the replacement, and to confirm that it dropped the old instance. Step 2 makes the leader act at once, but the node still has to ask.

## Recommendation: a separate request that only waits

```
GET /v1/placements/{node}/changed?after=T   ->  200 {"token": T2}
```

The leader answers when something this node's placement answer depends on has changed since `T`, or after 20 s. With no `after` it answers at once. The node then does its **ordinary** poll, now. The timer stays.

`T` is the Raft log index of the last applied entry that mattered to this node. The leader reads `T2` before the node polls, so the poll sees at least that state, and nothing falls between two waits. Indexes keep growing across leaders.

"Mattered" means: this node's assignments, epochs, moves, standbys or retirements changed; a withdrawal now names it; or the catalogue changed. The last one concerns every node.

## Why not the other two

| | Hold the placement poll itself open | Leader pushes to nodes | Separate wait (chosen) |
|---|---|---|---|
| View lease | Runs from when the request was *sent*: a 20 s hold spends 20 of its 60 s | untouched | untouched |
| Who may answer | Leadership, TLS identity, retirement and consumer registration are checked before the wait, and would all have to be checked again after it | n/a | The ordinary poll checks them, after the wait |
| The node's loop | Blocked while it waits, or split in two | free | free |
| 1,000 nodes | 1,000 held requests | No held requests; on a change, up to 1,000 calls out, and a list of who failed | 1,000 held requests |
| New trust | none | Nodes accept a call that makes them work | none: same node credentials |

A push is the better fit if held requests turn out to be too dear. Its message would be the same hint, so the node's half could stay.

## What can go wrong

- **A lost wake-up.** The request fails, times out or is never answered: the 2 s timer polls. The node retries the wait only after its next good poll, so a broken leader sees no retry storm.
- **The leader changes.** The old leader ends its waits when it loses the lead; if it's cut off, the wait times out. The node resolves the leader afresh for each poll, as now. A deposed leader can at worst cause one early poll, which goes to whoever the node believes leads, and that one proves its lead before it answers.
- **The node lags.** Any number of changes during a poll make one more poll.
- **1,000 nodes waiting.** Two costs.
  - *Held requests:* one connection and one parked task each. The standard profile has no connection limit; a leader on the lite profile closes connections beyond 256, so waits there must leave room for everything else (over a share of it, the leader answers 503 and the node keeps its timer). They must not each wake on every Raft entry: one task works out which nodes an entry concerns, once, and wakes those.
  - *The herd:* one backend's change concerns everybody, so 1,000 polls would arrive together. They're spread today, about 500 a second. So each node delays a woken poll by a random time up to N x 1 ms, and has step 1's budget (at most 2/s for a node, 200/s for a cluster up to 1,000). At 1,000 nodes that adds up to 40% to the polls, and a wake saves less there. Small clusters get the full gain.

## Withdrawal receipts and view leases

Neither rule changes, because neither message does.

- **Receipts.** A woken poll brings the withdrawal sooner. The node still drops the route in its kernel and its proxy first, then sends the receipt, and the leader still waits for every registered consumer's. Only the wait before each node's poll gets shorter. No node is skipped.
- **View lease (node).** Only a placement answer the node published renews it. A wait never does.
- **Contact (leader).** The wait must *not* record one. A node that waits but can't poll has to go silent, or the leader would put off its discharge for ever. This is the rule to test first.
- **Writer lease.** It has its own renewals; a wait touches none of them.

The risk is in the rest of the pass. The reconciler also starts, stops and retires on each poll, and may contain counts of polls that stand for time, as the carried rollout step counted reports in step 1. That audit comes before the code.

## Tests first

1. A change between the poll and the next wait is not lost.
2. With every wait failing, the node converges on the timer.
3. A node that only waits is discharged on time, and its view lease runs out on time.
4. A leader that loses the lead ends its waits, and the node follows the new one.
5. A burst of entries makes one poll; a cluster of 1,000 stays within the budget.
6. An address is never released before every consumer's receipt, with woken and timed polls mixed (the existing withdrawal model, with early polls added).

## Two parts

1. The endpoint, the leader's side and tests 1, 3 and 4. Nothing calls it.
2. The node's side, behind the budget, with the audit, tests 2, 5 and 6, and a hollow run at 1,000 nodes before and after.

## Not known yet

What 1,000 held requests cost the leader in memory; and how much of an edit this saves on three nodes, where the drop waits for the slowest. I have measured none of these.
