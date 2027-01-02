Title: An app's metrics through a node without a council seat cover only that node's instances

**What happens.** `GET /v1/metrics/app/{app}/{namespace}`, its chart and `/v1/metrics/cluster` look up in the council's state which nodes to ask. A node without a council seat has an empty copy, so it asks only itself. The answer looks complete and isn't.

**Asked for.** Take the placements from the leader. If it can't be reached, say that only this node's instances are included.

**Workaround:** ask a council node with `--endpoint`.

**Evidence:** by reading `src/bun/api/metrics.rs` (`resolve_council_urls` and the lookup of placements) at 0642854bf. **Not tested.**

Part of #3487.

An agent (Claude) wrote this from reading the code. No human has reviewed it.
