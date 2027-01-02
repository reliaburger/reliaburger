Title: An agent's token can't inject a fault that reaches a node without a council seat

**What happens.** An agent's token may inject a fault only under a lease. Every node that the fault reaches checks the lease again in its own copy of the council's state. On a node without a council seat that copy is empty, so the fault is refused with "an agent injects faults only while it holds a lease on the app or its namespace", even when the request itself went to a council node. A person's token isn't affected.

It fails closed: nothing is injected that shouldn't be.

**Why #3487's fix doesn't cover it.** Sending the request to the leader first doesn't help, because the target node repeats the check.

**Proposed fix:** the target reads the leases from the leader with the caller's own token, over `GET /v1/leases`, and refuses if the leader can't answer. That route exists, so nothing changes in what nodes send each other.

**Evidence:** by reading `src/bun/api/agent_faults.rs` at 0642854bf; the refusal is listed in #3487 as read, not run. **Not tested.**

Part of #3487.

An agent (Claude) wrote this from reading the code. No human has reviewed it.
