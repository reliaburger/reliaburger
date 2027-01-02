Title: The dashboard of a node without a council seat shows no GitOps, proposals or batches

**What happens.** On a node without a council seat, the dashboard's GitOps, proposals and batches pages are empty, and its node table counts no apps and marks no council members. They read the node's own copy of the council's state, which is empty there. The pages look right and say nothing about it.

**Why #3487's fix doesn't cover it.** That fix sends the request to the leader with the caller's own token. A browser has a session instead, and a session belongs to the node that issued it.

**Asked for, either one:**
1. The node asks the leader with its own token and filters the answer for the session's scope, as other dashboard pages already do.
2. Until then, the page says that this node can't show it, and links to a council node.

**Workaround:** open the dashboard of a council node. `relish council` lists them.

**Evidence:** by reading `src/bun/api/ui.rs` and `ui_proposals.rs` at 0642854bf. **Not tested** in a browser.

Part of #3487.

An agent (Claude) wrote this from reading the code. No human has reviewed it.
