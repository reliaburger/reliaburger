Title: Following an app's logs through a node without a council seat needs the leader's placements

**What happens.** `relish logs -f` through a node without a council seat prints nothing and gives no reason, even when the app runs and logs. The node looks for the app's placements in its own copy of the council's state, which is empty (`follow_cluster_logs` in `src/bun/api/logs.rs`).

**In 1.0,** the fix for #3487 makes the follow say that this node can't show it, and to ask a council node.

**Asked for here.** Make it work: take the placements from the leader and read them again at the same interval as today. If the leader can't be reached, keep the streams that are open and say so.

**Evidence:** by reading at 0642854bf. **Not tested.**

Part of #3487.

An agent (Claude) wrote this from reading the code. No human has reviewed it.
