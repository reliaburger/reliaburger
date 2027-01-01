# Waking the placement poll (#3374): design, no code yet

**Protocol.** Yes, one new endpoint, and nothing that exists changes: not the placement answer, a report, a receipt or stored state. A node that asks an older leader gets a 404 and keeps its timer, and an older node never asks. So it can go in on its own, unused, before the behaviour, and it would also work alongside older nodes after 8 February. Whether a new endpoint still gets its own protocol number is the maintainers' call; nothing here needs one.

## The problem

A node asks the leader for its placements every 2 s. An edit on runc waits for that poll three times: to hear of its grant, to get the catalogue that names the replacement, and to confirm that it dropped the old instance. Step 2 makes the leader act at once, but the node still has to ask.

## Recommendation: a separate request that only waits

```
GET /v1/placements/{node}/changed?after=T   ->  200 {"token": T2}
```

The leader answers as soon as its current token for this node *differs* from `T`, or after 20 s. With no `after` it answers at once. The node then does its **ordinary** poll, now. The timer stays.

**The token is opaque**: the leader's term and a counter that the leader raises whenever this node's placement answer may have changed. The node only hands it back, and the leader only asks whether it's the same. Three things follow from that:

- It isn't a Raft index, because part of the answer doesn't come from Raft. Which nodes hold on the old spec is worked out from the reports as well, and it changes when a report arrives or goes stale. A node can be released from its hold with no Raft entry naming it, and a wait on the index would sleep through it.
- "Differs", not "greater". After a new leader, a restart, a restore or a fresh council, a counter can go backwards. A node holding a larger number would then wait out its 20 s every time.
- A new leader never recognises an old token, so its first answer is immediate.

The leader reads the token before the node polls, so the poll sees at least that state, and nothing falls between two waits.

**What raises the counter**: anything the answer is made of. That's this node's assignments with their specs, its rollout holds, volume holds, epochs, moves and standbys, its test-lease retirements, the withdrawals that name it, the endpoint catalogue and the ingress routes. The last two concern every node. A list like this goes out of date, so it isn't what we rely on: a property test is. *If a node's answer changes, its token changes.*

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
- **The leader changes.** The old leader ends its waits when it loses the lead; if it's cut off, the wait times out. The node resolves the leader afresh for each poll, as now. The node drops its wait as soon as it resolves a different leader, and waits on the new one. A deposed leader can at worst cause one early poll, which goes to whoever the node believes leads, and that one proves its lead before it answers.
- **The node lags.** Any number of changes during a poll make one more poll.
- **1,000 nodes waiting.** Two costs.
  - *Held requests:* one connection and one parked task each. The standard profile has no connection limit; a leader on the lite profile closes connections beyond 256, so waits there must leave room for everything else (over a share of it, the leader answers 503 and the node keeps its timer). They must not each wake on every Raft entry and report: one task works out which nodes a change concerns, once, and wakes those.
  - *The herd:* one backend's change concerns everybody, so 1,000 polls would arrive together. They're spread today, about 500 a second. So each node delays a woken poll by a random time up to N x 1 ms, and has step 1's budget (at most 2/s for a node, 200/s for a cluster up to 1,000). At 1,000 nodes that adds up to 40% to the polls, and a wake saves less there. Small clusters get the full gain.

- **Feedback.** A woken poll can itself write to Raft: it sends a receipt, or registers a consumer. If that write raised every node's counter, polls would cause polls. So once a change has settled there are no woken polls at all, and one withdrawal causes a bounded number.
- **Flapping.** One flapping app changes the catalogue each time, and the catalogue concerns everyone. At 100 nodes that's up to 200 extra polls a second, for one broken app. The budget is the bound; the hollow run has to show that it's an acceptable one.
- **Polls counted as time.** Woken polls come closer together than 2 s. The move fence gives a lagging leader "about a minute" and measures it as 30 polls (`STALE_REBIND_AFTER`), which woken polls would use up in seconds. That's already wrong today, because the timer catches up with missed ticks in a burst. It has to be fixed first, as its own issue. A search of the reconciler found no other such count.

## Withdrawal receipts and view leases

Neither rule changes, because neither message does.

- **Receipts.** A woken poll brings the withdrawal sooner. The node still drops the route in its kernel and its proxy first, then sends the receipt, and the leader still waits for every registered consumer's. Only the wait before each node's poll gets shorter. No node is skipped.
- **View lease (node).** Only a placement answer the node published renews it. A wait never does.
- **Contact (leader).** The wait must *not* record one. A node that waits but can't poll has to go silent, or the leader would put off its discharge for ever. This is the rule to test first.
- **Writer lease.** It has its own renewals; a wait touches none of them.

The risk is in the rest of the pass, because the reconciler also starts, stops and retires on each poll.

## Tests first

1. Property: if a node's answer changes, its token changes, whether Raft or a report changed it. That includes a release from a hold with no Raft entry.
2. A change between the poll and the next wait is not lost.
3. A token from another term, a restart, a restore or a fresh council is answered at once, also when its number is the larger one.
4. With every wait failing, the node converges on the timer.
5. A node that only waits is discharged on time, and its view lease runs out on time.
6. A leader that loses the lead ends its waits; a node that resolves another leader drops its wait.
7. A burst of changes makes one poll, and a cluster of 1,000 stays within the budget.
8. Once a change has settled, the cluster makes no woken polls. One withdrawal makes a bounded number.
9. An address is never released before every consumer's receipt, with woken and timed polls mixed (the existing withdrawal model, with early polls added).

## Two parts

1. The endpoint, the leader's side and tests 1, 2, 3, 5 and 6 (the leader's half). Nothing calls it but the tests. Then a hollow run that holds 1,000 waits open and measures the leader's memory. **That number decides between this and a push**, before any of the node's half is written.
2. The node's side, behind the budget, with tests 4, 7, 8 and 9 and the node's half of 6, and a hollow run at 1,000 nodes before and after, once quiet and once with one flapping app.

## Not known yet

What 1,000 held requests cost the leader in memory, and how much of an edit this saves on three nodes, where the drop waits for the slowest. Neither has been measured.
