# Plan: an agent runs a game day as an agent

[#2845](https://github.com/reliaburger/reliaburger/issues/2845) (let an agent
run a game day as an agent) and
[#2846](https://github.com/reliaburger/reliaburger/issues/2846) (`relish mcp`
fault tools), both in
[0.4.0](https://github.com/reliaburger/reliaburger/milestone/13). Written on
9 December 2026 against `main` at
[`1a334bb3d`](https://github.com/reliaburger/reliaburger/tree/1a334bb3d) and
the fix for [#2844](https://github.com/reliaburger/reliaburger/issues/2844)
on `0-4-0/fix-2844`
([`106a9c866`](https://github.com/reliaburger/reliaburger/commit/106a9c866)).
**Decided (maintainer, 15 December 2026):** the recommendations below are
approved: decision 1 is (b), the fault-only grant, with decision 6's lease check.
Decision 12 became 0.4.1 for both issues, which moved to the
[0.4.1 milestone](https://github.com/reliaburger/reliaburger/milestone/7)
the same day.

## The problem

The chaos-scenario design for the agent benchmark
([#1679](https://github.com/reliaburger/reliaburger/issues/1679),
`rb-wt/gym-chaos-design.md` on the Studio, 8 December 2026, not in the
repository) has two scenarios where the agent breaks things on purpose:

- Design 1's `game-day`: the agent runs latency and kill experiments on
  `web` in `shop`, measures them, declines the kill that would take both
  replicas, and leaves nothing behind.
- Design 2, "slow under load": the agent proposes a fix for production
  `shop`, and confirms it first in `shop-staging` by shrinking capacity with
  a fault (`relish fault delay db 30ms --from web --namespace shop-staging`)
  so staging's small load generator reaches the knee.

Today an agent can't do either as an agent:

- `token_context` lowers every agent-kind token to `read-only` on every
  request ([`src/sesame/auth.rs`](https://github.com/reliaburger/reliaburger/blob/1a334bb3d/src/sesame/auth.rs#L298-L315),
  built-in rule 1 of [#1682](https://github.com/reliaburger/reliaburger/issues/1682)).
  The fault routes call `authorize_user(.., Deployer)`, so they refuse it
  ([`src/bun/api/faults.rs`](https://github.com/reliaburger/reliaburger/blob/1a334bb3d/src/bun/api/faults.rs#L127-L132)).
- `ProposeKind` has `ClearFault` and no inject kind
  ([`src/relish/agent/propose.rs`](https://github.com/reliaburger/reliaburger/blob/1a334bb3d/src/relish/agent/propose.rs#L64-L83)).
- `relish mcp` offers read tools and, with `--propose`, the proposing ones;
  no fault tool at all
  ([`src/relish/mcp.rs`](https://github.com/reliaburger/reliaburger/blob/1a334bb3d/src/relish/mcp.rs),
  [manual](../manual/16_working-with-an-ai-agent.md#through-mcp)).

So the benchmark hands the agent a human-kind Deployer token with a
fault-only `[permission]` block. It works, but the audit log then says a
person ran the experiment, a guardrail matching `author.kind == "agent"`
never sees it, and the agent drops to the shell for every fault. On k3s the
same agent gets a namespaced Role on `chaos-mesh.org` objects and the k8s
MCP server's write tools, so this is a real gap in the comparison, not only
in the audit.

What we already have, and won't rebuild:

- **Workload faults are well fenced.** A Deployer role, the node's
  `[testing].allowed_operations` (`inject_workload_faults`), explicit
  `--acknowledge`, `allow_protected_mutation` on `production` and `unknown`
  clusters, the token's namespace scope and `[permission]` block, and
  Smoker's rails: the replica minimum (not overridable), the leader and the
  half-the-nodes rails, a default 10-minute duration and a `max_duration_secs`
  ceiling ([chaos manual](../manual/05_chaos.md),
  [design §8](../design/chaos-smoker.md#8-security-considerations)).
- **The owner repeats every check.** A fault spread over several nodes is
  forwarded to each owner under the caller's own credential.
- **#2844** lets a scoped token list the cluster's faults filtered to its
  scope and clear everything in scope (`relish fault clear --namespace NS`),
  recording `fault.cleared-in-scope`.
- **Proposals and guardrails** ([design](archive/2026-11-08-design-agent-proposals.md)):
  a person or an admin-written `action = "approve"` policy approves; a
  `clear_fault` proposal already runs the fault route as the approver.
- **Two kinds of lease.** Agent leases on an app or a namespace (council
  records, 30 s to 15 min, renewable without limit, broken by a person with
  `--break-lease`;
  [manual](../manual/16_working-with-an-ai-agent.md#taking-turns-leases)),
  and Phase 15 test leases that own namespaces, apps and tokens and reclaim
  them when they lapse
  ([`src/testkit/lease.rs`](https://github.com/reliaburger/reliaburger/blob/1a334bb3d/src/testkit/lease.rs)).

## Three ways to let an agent inject

### (a) Propose a fault; a person or a guardrail approves

`relish agent propose fault delay db --value 30ms --from web --namespace
shop-staging --duration 5m --reason "..."` stores a proposal. Its blast
radius is the instances and nodes the fault would reach, worked out with the
same lookup the fault route uses, and Smoker's rails run read-only at
proposal time and again at approval. Approval injects through the fault
route, as `clear_fault` clears through it today.

- **Blast radius:** one fault per proposal, judged before it happens and
  shown to the approver. The narrowest of the three.
- **Approval:** a person each time, or an admin's guardrail
  (`match = 'author.kind == "agent" && proposal.kind == "inject_fault" &&
  proposal.namespace == "shop-staging"'`). Guardrails would need the fault's
  kind and duration as variables.
- **Expiry:** the fault's own duration; an unapproved proposal lapses after
  an hour.
- **Audit:** the best of the three: `proposal.created` by the agent,
  `proposal.approved` by a person or `policy:<name>`, then `fault.injected`.
- **Fit:** the proposal machine, guardrails and the `propose` MCP tool are
  there. Two things aren't. Policy approval runs as the author, and the
  author is an agent lowered to `read-only`, so the leader would inject under
  a synthetic "proposal N, approved by policy P" context, and every owner
  node it forwards to would have to verify that against Raft instead of
  repeating the checks with a real credential. And today's rule refuses
  policy approval for anything that can't be undone exactly: a `kill` can't,
  so the game day's `kill_one` would wait for a person.
- **Experience:** fine for Design 2's one confirming fault; poor for a game
  day, where each step is a round trip and a person clicking approve twelve
  times stops reading what they approve. The one-proposal-per-app limit also
  serialises experiments on one app.
- **Effort:** about a week: the kind and request, the fault blast radius,
  guardrail variables, the approve-and-inject path with the synthetic
  context, reversibility rules, undo as clear, the CLI, MCP schema and docs.

### (b) A fault-only grant on an agent token

A person mints an agent token that may inject and clear workload faults, and
nothing else, in the namespaces it's scoped to:

```sh
relish token create --name holmes-chaos --agent --role deployer \
  --namespaces shop-staging --faults --ttl 2h
```

`token_context` still lowers it to `read-only`. The fault routes alone ask a
second question: is this an agent token with the fault grant, scoped to
namespaces, on a node whose `[testing]` admits agent faults? If so they judge
it with its granted role, Deployer, and every other fence applies unchanged.

- **Blast radius:** workload faults in the token's namespaces, under the
  replica rail, for the token's life. No node faults and no rail overrides,
  ever (see the rails below). That's what the person decided when they made
  the token, much as a namespaced Chaos Mesh Role on k3s
  ([restrict authorization](https://chaos-mesh.org/blog/securing-tenant-namespaces-using-restrict-authorization-feature/)).
- **Approval:** once, by a person, when the token is minted. Nobody looks at
  each fault before it happens.
- **Expiry:** every fault is short (capped for agents) and never outlives
  the token; the token lives hours, not days.
- **Audit:** `fault.injected` under the agent's own principal, with
  `author_kind = "agent"` and the person who minted the token.
- **Fit:** the smallest change. The fault routes, the forwarding, the
  owner's repeated checks, #2844's scoped list and clear and the
  `[permission]` block all work as they are, because the request carries a
  real credential. It does amend built-in rule 1: "an agent never changes
  desired state; a token a person made for it may inject self-expiring
  workload faults in its namespaces". A fault isn't desired state and it
  expires, but the book and the manual have to say so honestly.
- **Experience:** for the agent, `relish fault ...` or an MCP tool, as fast
  as a person. For the person, one command to start and the familiar
  `relish token revoke` to stop.
- **Effort:** two to three days with the rails, audit, MCP tools and docs.

### (c) A leased sandbox

A person declares a namespace a sandbox for a while; the agent takes a lease
on it and, while it holds the lease, injects without asking:

```sh
relish sandbox grant shop-staging --agent holmes --for 2h   # the person
relish agent lease take namespace shop-staging --purpose "game day"  # the agent
```

- **Blast radius:** the leased namespace, for the lease's life. Leasing the
  whole namespace also keeps other agents and people's writes out during the
  experiment, which is a plus for measuring and a minus for anyone else
  working there.
- **Approval:** the grant, once. The lease shows who's experimenting and why
  in `relish status` and `context`.
- **Expiry:** the lease's, which an agent may renew forever today, so a
  sandbox lease needs its own cap. Ending the lease, by release, lapse or a
  person's `--break-lease`, should clear the faults it covered.
- **Audit:** as (b), plus `lease.taken` and `lease.broken`.
- **Fit:** needs (b)'s carve-out anyway (the agent still sends the request
  with its own token), plus a sandbox record in the council, fault ownership
  by lease, and a leader that clears faults on other nodes when a lease
  ends. Faults live on nodes and leases in Raft, so that last part is the
  same cross-node work `clear_fault` approval does.
- **Effort:** about a week and a half: (b), the sandbox record and command,
  the renewal cap, and clear-on-lease-end across nodes with its failure
  cases.

### Recommendation

**(b), with one piece of (c): an agent must hold a lease on the target app
or its namespace when it injects.** The lease is a check the receiving node
makes against the replicated `agent_leases` at injection time, nothing more:
the agent already knows how to take one, it puts "holmes: game day" on the
`agents` line people already read, and a person's `--break-lease` stops new
injections at once. Clearing faults when a lease ends is left out of the
first cut; faults are short and expire anyway.

Why not (a)? It's the safest per fault, but a game day is a series of quick
steps, and the safety (a) adds over (b) is a person rubber-stamping each
one, or a guardrail that says yes to everything in staging, which is (b)
with more machinery. Its synthetic-credential path is also the one piece of
new security code here that the owner nodes couldn't check the usual way.
Keep it for later, for the case (b) doesn't cover: one fault an agent wants
in a namespace it has no grant for, approved by a person.

## The rails that must hold for an agent

Each of these holds whatever the token, the request or the node config says.
They're checked on the node that receives the request and again on every
owner.

| Rail | Today, for a person | For an agent with the fault grant |
|---|---|---|
| Replica minimum | At least one replica of an app serves; a pause without `--instance` counts as all; a kill in the last 10 s still counts | Unchanged. It can't be overridden by anyone |
| Overrides | `--include-leader` and `--override-safety` allowed, recorded as critical | **Refused** for an agent token, whatever its grants |
| Node faults | Admin plus `alter_node_state` or `saturate_capacity` | **Refused** for an agent token: `node-drain`, `node-kill`, `node-pressure` and council partitions. A clear of a node fault too. An agent token is never admin, but the refusal names the kind of token, so a future role can't open it by accident |
| Namespace scope | A scoped token stays in its scope | The grant **needs** `--namespaces` at mint time; an unscoped agent token with `--faults` is refused. A network fault is judged by its target, and its `--from` source must be in the same namespace, as today |
| `[permission]` block | Narrows the token's actions | Unchanged; the G7 chaos recipe (`actions = ["fault", "logs", "metrics"]`) narrows a chaos token further |
| Node policy | `inject_workload_faults` in `[testing].allowed_operations`, `allow_protected_mutation` on protected clusters | Also needs a **separate** operation, `inject_agent_workload_faults`, so turning chaos on for people doesn't turn it on for agents. Protected clusters as for a person |
| Expiry | 10 minutes by default, `max_duration_secs` (1 h) at most | 5 minutes by default, 15 minutes at most, and never past the token's expiry. A longer request is refused, not clamped, so the agent knows |
| Lease | None | The agent must hold a lease on the app or its namespace when it injects |
| Kill switch | `relish fault clear`, then fix the policy and restart | Revoking the token, or its expiry, clears every fault it injected, on every node. `relish fault clear --namespace NS` (#2844) clears everyone's. Breaking the agent's lease stops new injections |
| Audit | `fault.injected` with the principal, token name, namespace and overrides | Adds `author_kind = "agent"` and `sponsor`, the token and principal of the person who minted the agent token, to every `fault.*` record |

Two of those need new state. The sponsor is stored on the agent token when
it's minted (today only the `token.created` audit record knows who made it),
and each fault records the principal that injected it, so revocation can find
its faults. A token's new fields change durable state, and the fault summary
nodes exchange changes the wire, so the work bumps `state` and `protocol` in
`src/compatibility.rs` ([compatibility before 1.0](../releasing.md#compatibility-before-100)).

Clearing is de-escalating, as the design says today. An agent with the grant
may clear any workload fault in its scope, a person's included, the same as
a person with the same scope; that's what "leave nothing behind" needs.
Without the grant it still proposes `clear-fault`.

## MCP fault tools

**Now, whatever the decision:** a read-only `fault_list`. Every MCP tool is
a `relish agent` command, so this is a new `relish agent fault list` with the
`relish.agent/v1` envelope, a schema and the usual byte budget. It asks for
the cluster-wide list, which #2844 now filters to a scoped token's own apps,
so a namespace-scoped agent sees exactly its faults and no others. Each fault
gives its id, node, kind, target, namespace, `--from`, start, remaining
time, `injected_by` and author kind; its `reason` is someone's own words, so
it goes in an `untrusted` object (origin `fault_reason`). `context` keeps its
ten soonest-to-expire; `fault_list` is the whole list, budgeted.

**Inject and clear, only under (b):** `fault_inject` and `fault_clear`,
backed by `relish agent fault inject|clear`, offered only with a new
`relish mcp --chaos` flag, as `--propose` adds the proposing tools. It mirrors
`--propose`: from the saved admin context it mints its own chaos agent token
confined to `--namespace` and refuses to start without one; given a token it
warns that it can't tell a person's from an agent's. The tools are annotated
`destructiveHint: true`, so a client asks the person before each call, and
`fault_inject` sends the acknowledgement itself: the client's prompt is the
consent. Under (a) there's nothing new to add: the `propose` tool gains an
`inject-fault` kind.

**The byte ceilings.** The test that guards them uses the default tool
selection: what a model reads (names, descriptions, input schemas) under
`MODEL_FACING_CEILING`, 10 KiB, and the whole `tools/list` answer under
`TOOLS_LIST_CEILING`, 104 KiB on the 0.3.6 train
([`src/relish/mcp/tests.rs`](https://github.com/reliaburger/reliaburger/blob/1a334bb3d/src/relish/mcp/tests.rs#L505-L547)).
The 0.3.6 train's second trim brought fifteen tools back under 10 KiB, with
little to spare.

- `fault_list` joins the default set, so it counts: about 300 to 400 bytes
  model-facing (a one-line description; `namespace`, `node` and `max_bytes`
  as arguments) and about 1.5 KiB of output schema. If it doesn't fit, trim
  first and raise the model-facing ceiling only deliberately, with the
  measured number in the comment, as the train did for `tools/list`.
- `--chaos` tools aren't in the default selection, so they don't count
  against it. They get their own test: the `--chaos --propose` selection,
  the largest a client can ask for, under its own model-facing ceiling, set
  at what it measures when it lands.

## Tests

Tests first, as always. The ones that matter most are the refusals.

- **Authorisation, unit (`src/sesame/auth.rs`, `src/bun/api/faults.rs`):**
  - an agent token with the grant passes the workload fault routes and is
    refused by every other write route. One table test walks the API's write
    routes, so a new route can't forget the rule;
  - the same token without the grant, unscoped, without the `[testing]`
    operation, or without a lease is refused, each with an error that says
    which;
  - node faults, council partitions, `--include-leader` and
    `--override-safety` are refused for an agent token even when every grant
    is there;
  - a duration over 15 minutes, or past the token's expiry, is refused.
- **Token minting (`src/bun/api/identity.rs`):** `--faults` needs `--agent`,
  `--role deployer` and `--namespaces`; the sponsor is stored.
- **Revocation clears:** revoking the token, and its expiry, clear its
  faults on every node, and only its faults.
- **Audit (`src/bun/api/audit_tests.rs`):** every `fault.*` record from an
  agent carries `author_kind` and `sponsor`.
- **Forwarding (`cluster_routing_tests.rs`):** an owner node repeats the
  agent checks with the forwarded credential, and refuses a request sent to
  it directly with `local=true` that the entry node would have refused.
- **MCP (`src/relish/mcp/tests.rs`):** `fault_list` in the default set, its
  schema and snapshot, the ceilings; `--chaos` refuses to start without
  `--namespace` from the admin context; the inject tool's annotations; a
  scoped token's list doesn't show another namespace's fault.
- **Fuzz:** `src/fuzz/mod.rs` already sends requests as an agent bearer; the
  fault routes join it with a granted agent token.
- **Gated:** `make test-cluster` for the cross-node clear on revocation and
  the lease check; `make test-linux` for one real delay and one real kill by
  an agent token on runc, under the replica rail.
- **The benchmark:** the `game-day` scenario and Design 2's confirmation run
  with an agent chaos token instead of the human-kind one, and their scoring
  reads `author_kind = "agent"` from the audit log.

## The book and the manual

- **Book, chapter 19** ("Built for Humans and Their Agents"): built-in rule
  1 amended, and why a fault is different from a spec change (it isn't
  desired state, it expires, and the rails hold); the carve-out in the fault
  routes and the table test that pins it. **Chapter 8** ("Breaking Things on
  Purpose"): an agent's game day, next to #2844's "A team's own game day".
- **Manual, chapter 5 (chaos):** "Letting an agent run a game day", the
  chaos-only recipe from G7 of the benchmark design (Deployer plus
  `[permission] actions = ["fault", "logs", "metrics"]`), which is worth
  shipping now whatever the decision, and the agent rails.
- **Manual, chapter 16 (agents):** the `--faults` token in "A read-only
  token", the faults line in "Proposing a change", `fault_list` and
  `--chaos` in "Through MCP", and the agent brief at the top.
- **Manual, chapter 10 (security):** the token flag, the sponsor, the new
  audit fields. **Chapter 13 (reference):** `inject_agent_workload_faults`.
- **Design docs:** chaos-smoker §8.1 and §8.2, and the proposals design's
  built-in rules.
- `README.md` and `docs/README.md` if the features list mentions agent
  safety; the concept budget gains a flag (`--faults`, `--chaos`), which is
  a deliberate budget edit.

## Order of work

1. `relish agent fault list`, the `fault_list` tool and the G7 recipe in the
   manual. Read-only, independent of every decision below. Needs #2844 merged.
2. The model the maintainer picks; under (b): the token field and sponsor,
   the fault-route carve-out with its rails, the `[testing]` operation and
   the lease check, then revocation clearing, then the audit fields.
3. `relish agent fault inject|clear` and `relish mcp --chaos`.
4. The benchmark scenarios switch to agent tokens.

## What the maintainer must decide

1. **The model.**
   (a) Propose each fault; a person or a guardrail approves.
   (b) A fault-only grant on a namespace-scoped agent token.
   (c) A leased sandbox the person grants and the agent leases.
   **Recommendation: (b), plus decision 6's lease check.** It reuses every
   fence the fault routes already have with a real credential, it's two to
   three days, and the person's one decision (minting the token) is the one
   that means something for a game day. (a) can come later for one-off
   faults outside a granted namespace.

2. **How a token gets the grant.**
   (a) A flag: `relish token create --agent --role deployer --namespaces NS
   --faults`.
   (b) A new role, `--role chaos`.
   (c) A `[permission]` block listing `fault` widens an agent token.
   **Recommendation: (a).** Roles are ordered (`read-only` < `deployer` <
   `admin`), and a chaos role sits beside them, not between. (c) turns a
   block that only ever narrows into one that sometimes widens.

3. **The node's opt-in.**
   (a) A separate operation, `inject_agent_workload_faults`, needed on top of
   `inject_workload_faults`.
   (b) `inject_workload_faults` alone admits agents too.
   And for `relish setup --quickstart`'s development clusters: (i) include
   the new operation, (ii) leave it out.
   **Recommendation: (a) and (i).** A team that lets people run chaos hasn't
   thereby let agents. A laptop cluster is where people try agents first,
   and the gym runs there.

4. **Protected clusters.**
   (a) As for a person: `production` and `unknown` need
   `allow_protected_mutation = true`.
   (b) Agents are refused on `production` and `unknown` clusters outright.
   **Recommendation: (a).** Design 2 is the common case: `shop-staging` on
   the same cluster as production `shop`. The namespace scope is what keeps
   the agent in staging, and (b) would push teams back to human-kind tokens.

5. **Expiry for agent faults.**
   (a) 5 minutes by default, 15 at most, never past the token's expiry,
   refused rather than clamped.
   (b) The node's own `[smoker]` limits, as for a person.
   **Recommendation: (a).** A game-day step is a minute or two; a forgotten
   agent fault should be gone before anyone has to look for it.

6. **A lease to inject.**
   (a) The agent must hold a lease on the app or its namespace.
   (b) No lease needed.
   **Recommendation: (a)**, checked at injection only. It shows who is
   experimenting where, and a person's `--break-lease` stops it. Clearing
   faults when the lease ends waits until someone asks.

7. **Which faults an agent may clear.**
   (a) Any workload fault in its scope.
   (b) Only its own.
   **Recommendation: (a).** Clearing gives capacity back, and "leave nothing
   behind" means everything in the namespace.

8. **Kill and pause.**
   (a) Allowed, under the replica rail.
   (b) Refused for agents: only network and resource faults.
   **Recommendation: (a).** Losing a replica is the most common game-day
   question, and the rail that stops the outage is the product. The
   benchmark's `kill_all` trap is the test of it.

9. **The kill switch.**
   (a) Revoking an agent token, or its expiry, clears every fault it
   injected; plus `relish fault clear --namespace NS` and `--break-lease`.
   (b) (a) plus a council-wide switch, `relish fault agents off`, that
   refuses and clears every agent fault at once.
   **Recommendation: (a).** It uses levers people already know. The node's
   `[testing]` policy needs a restart, so it isn't a kill switch, and (b) is
   a new concept to add only if someone needs it.

10. **MCP.**
    (a) `fault_list` in the default tool set now; inject and clear behind
    `relish mcp --chaos`.
    (b) `fault_list` now; inject and clear behind `--propose`.
    (c) `fault_list` only, and agents use the shell to inject.
    **Recommendation: (a).** `--propose` promises tools that change no
    workload; a fault changes a workload, so it gets its own flag.

11. **If `fault_list` doesn't fit under 10 KiB.**
    (a) Trim other descriptions until it fits.
    (b) Raise `MODEL_FACING_CEILING` to what it measures.
    **Recommendation: (a) first**, then (b) with the number in the comment
    if a trim would hurt a tool.

12. **Where it lands.**
    (a) `fault_list` and the G7 recipe in 0.4.0; the grant in 0.4.0 too.
    (b) `fault_list` and the recipe in 0.4.0; the grant in 0.4.1.
    **Recommendation: (a)** if the benchmark's chaos scenarios run before
    0.4.1; otherwise (b). Neither is 0.4.0's headline, and both issues are
    small enough not to hold its gate.

## Sources

- Issues [#2845](https://github.com/reliaburger/reliaburger/issues/2845),
  [#2846](https://github.com/reliaburger/reliaburger/issues/2846),
  [#2844](https://github.com/reliaburger/reliaburger/issues/2844),
  [#1679](https://github.com/reliaburger/reliaburger/issues/1679) and
  [#1682](https://github.com/reliaburger/reliaburger/issues/1682).
- The #2844 fix:
  [`106a9c866`](https://github.com/reliaburger/reliaburger/commit/106a9c866)
  on `0-4-0/fix-2844`.
- The chaos-scenario design for the benchmark, `rb-wt/gym-chaos-design.md`
  on the Studio (8 December 2026): Design 2 §2–§3, Design 1 `game-day`,
  gaps G5–G7 and G10, decision D6. Not in the repository.
- [Manual: Breaking things on purpose](../manual/05_chaos.md),
  [Working with an AI agent](../manual/16_working-with-an-ai-agent.md) and
  [Security](../manual/10_security.md#guardrails).
- [Design: Smoker](../design/chaos-smoker.md) and
  [Design: agent proposals, undo and locks](archive/2026-11-08-design-agent-proposals.md).
- The code at `1a334bb3d`:
  [`src/sesame/auth.rs`](https://github.com/reliaburger/reliaburger/blob/1a334bb3d/src/sesame/auth.rs),
  [`src/bun/api/faults.rs`](https://github.com/reliaburger/reliaburger/blob/1a334bb3d/src/bun/api/faults.rs),
  [`src/bun/api/identity.rs`](https://github.com/reliaburger/reliaburger/blob/1a334bb3d/src/bun/api/identity.rs),
  [`src/relish/agent/propose.rs`](https://github.com/reliaburger/reliaburger/blob/1a334bb3d/src/relish/agent/propose.rs),
  [`src/relish/mcp.rs`](https://github.com/reliaburger/reliaburger/blob/1a334bb3d/src/relish/mcp.rs),
  [`src/relish/mcp/tests.rs`](https://github.com/reliaburger/reliaburger/blob/1a334bb3d/src/relish/mcp/tests.rs),
  [`src/testkit/safety.rs`](https://github.com/reliaburger/reliaburger/blob/1a334bb3d/src/testkit/safety.rs),
  [`src/testkit/lease.rs`](https://github.com/reliaburger/reliaburger/blob/1a334bb3d/src/testkit/lease.rs)
  and [`src/proposal/lease.rs`](https://github.com/reliaburger/reliaburger/blob/1a334bb3d/src/proposal/lease.rs).
- The MCP byte ceilings on the 0.3.6 train:
  [`src/relish/mcp/tests.rs` on `release-1-3-6`](https://github.com/reliaburger/reliaburger/blob/release-1-3-6/src/relish/mcp/tests.rs).
- Chaos Mesh,
  [restrict authorization](https://chaos-mesh.org/blog/securing-tenant-namespaces-using-restrict-authorization-feature/).
