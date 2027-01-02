# Repairing a node that lost its council seat

2 January 2027. We tried the manual's
[steps](../manual/12_operations.md#a-node-that-lost-its-seat-while-it-was-down)
for [#3498](https://github.com/reliaburger/reliaburger/issues/3498) on four Lima
VMs (Ubuntu 24.04, runc) with `council_size = 3`. Bun always restarted from its
own disk.

**What goes wrong.** The node was down for more than 30 seconds, so the spare
took its seat. We revoked a token and started the node again. It still accepted
that token, also after another restart of Bun in the two trials where we tried
that. The other three nodes refused it.

**The repair worked every time.**

| Which node lost its seat | Who led afterwards | Build | The node refused the token after |
|---|---|---|---|
| A follower | The same leader as before | `9b481a14f` | 7 s |
| The leader, also the cluster's first node, with no `join` | The node that took the seat | `9b481a14f` | 7 s |
| The leader | One of the old voters | `15c86979a` | 6 s |

A fourth run, of the steps alone and without a token, also ended with a healthy
cluster. The last trial and that one used the manual's commands exactly as
printed, with the copy of the old state in step 3.

A leader that loses its seat comes back still calling itself leader, and
`relish status` says `SPLIT`. It refused the one write we sent it.

**Not tried:**

- a council in which none of the old voters is left
- a revoked node certificate; we only revoked tokens
- reinstalling a machine that runs Reliaburger OS
