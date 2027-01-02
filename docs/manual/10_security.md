# Security and access

A generated cluster requires mTLS between nodes, and every API call carries a
bearer token. This chapter covers the parts you handle yourself: how the CLI
finds and proves itself to the cluster, API tokens, encrypted secrets,
workload identity and signed images.

## How relish connects

`relish` picks its endpoint in this order:

1. `--endpoint URL`
2. `RELIABURGER_ENDPOINT`
3. the laptop cluster's saved context, `~/.reliaburger/context.json`
4. `http://127.0.0.1:9117`, or `https://` when a CA certificate is set

The token comes from `--token` or `RELIABURGER_TOKEN`, and the cluster CA from
`--ca-cert` or `RELIABURGER_CA_CERT`. A flag beats its variable, and either
beats the saved context, which carries its own token and CA. Plain `http://` is
allowed only to a loopback address, so a bearer token never crosses the network
in the clear.

### Variables and the saved context

The variables override the context one setting at a time, and the context's
token only ever goes to the context's own nodes:

| You set | relish uses |
|---------|-------------|
| nothing | the context's nodes, token and CA |
| `RELIABURGER_TOKEN` | the context's nodes and CA, with your token |
| `RELIABURGER_CA_CERT` | the context's nodes and token, trusting your CA |
| `RELIABURGER_ENDPOINT`, one of the context's nodes | that node only, with the context's token and CA unless you set those too |
| `RELIABURGER_ENDPOINT`, any other node | that node, your token and CA, and no token if you set none |

The last row sends no token rather than a token issued by another cluster.
A cluster still in its bootstrap window answers that, and any other answers
401, which relish explains:

```text
error: API error (status 401): missing authorization header
RELIABURGER_ENDPOINT is set but no token is: set RELIABURGER_TOKEN or unset RELIABURGER_ENDPOINT
```

Exported variables outlive the cluster they named. When `relish machines
claim`, `relish cluster create --bare-metal`, `relish setup --quickstart` or
`relish setup --ssh` saves a context that variables override, it warns on
stderr (and in `warnings` with `-o json`), naming each one:

```text
warning: RELIABURGER_ENDPOINT, RELIABURGER_TOKEN and RELIABURGER_CA_CERT are set in this shell and relish uses them in place of the context it just saved; run `unset RELIABURGER_ENDPOINT RELIABURGER_TOKEN RELIABURGER_CA_CERT` to use the new cluster
```

A 401 while variables override the context names them as the likely cause,
in the error and in `relish agent`'s hint, and `relish wtf` reports them as
an `environment-overrides-context` warning. A variable that names what the
context already holds (one of its nodes, its token, its CA file) overrides
nothing and isn't mentioned. An empty variable counts as unset.

Over `https://`, `relish` accepts the server only if its certificate chains to
that CA *and* is a cluster node's: it carries a node identity
(`spiffe://reliaburger/node/<id>`), which only the Node CA issues. Workload and
ingress certificates chain to the same root, so a workload that answers on
the API port is refused before your token is sent. `relish` doesn't check the
node's name against the address you gave it, and it has no revocation list: a
removed node's certificate passes until it expires
([#362](https://github.com/reliaburger/reliaburger/issues/362)).

### Reaching a node from another machine

A clustered Linux node runs its own nftables perimeter firewall. Out of the box
it admits only cluster members, the `bootstrap_peers` you listed, and loopback
to the API port. To use `relish` from your laptop, list your address or network
in the node's config and restart Bun:

```toml
[security]
operator_cidrs = ["192.168.0.0/24", "10.1.2.3/32", "2001:db8:1::/48"]
```

The Bun API also has to listen on a routable address (`bun --listen
0.0.0.0:9117`), which it allows only once an API token exists.

- It opens the API port (`--listen`, default 9117) and nothing else: gossip,
  Raft and reporting stay members-only.
- It changes the packet filter only. Every call still needs a token, and TLS
  still verifies against the cluster CA.
- IPv4 and IPv6 both work; a bare address means that one host.
- Bun refuses to start on a malformed entry, a `/0` (`0.0.0.0/0`, `::/0`: list
  the networks you actually use), or a CIDR with host bits set
  (`192.168.0.17/24`; the error names `192.168.0.0/24`).
- It's read at startup; there's no live reload.

The host ports Bun publishes for workloads (drawn from `[network]
port_range`, 10000-32767 by default) answer only cluster members and the node
itself. That holds for ports published to containers too, which the node's
own containers can also reach. Clients outside the cluster reach apps through
Wrapper's ingress ports instead.

The perimeter closes only the ports Bun has published, not the whole range.
Bun adds a port to the perimeter before its workload starts and takes it out
once the workload has gone, so a published port is never open to outsiders.
If it can't add the port (`nft` fails, or the perimeter isn't loaded within 30
seconds of Bun starting), that launch fails rather than start the workload
unprotected: a deploy reports it, and a restart retries with its usual
backoff.

That changed in 0.4.1. Before it, a node whose perimeter never loaded ran its
workloads anyway and printed only a warning. Now, if Bun's first load of the
perimeter never succeeds (`nft` isn't installed, or the kernel rejects a rule,
say on a kernel built without nftables sets), every workload with a host port
inside `port_range` fails to start on that node, each after waiting 30
seconds. Workloads with no published port, and host apps whose `port` is
outside the range, still start. You see it three ways:

- The deploy fails with `container default__web-0 failed to start: the
  perimeter firewall wasn't in place within 30s to close host port 21007`.
- Bun's log repeats `warning: firewall reconciliation failed:` with `nft`'s
  own error, every few seconds, as it retries:

  ```sh
  journalctl -u bun | grep 'firewall reconciliation failed'
  ```

- `relish wtf` has no perimeter check of its own: it shows the app short of
  replicas on that node, and the reason is in the two places above.

Fix what `nft` complains about: install the `nftables` package so `nft` is on
Bun's `PATH`, or, for a rejected rule, load the missing kernel modules
(`sudo modprobe nf_tables`) or move to a kernel with nftables sets. Check with
`sudo nft list tables`. Bun retries every tick, so no restart is needed: the
next load that succeeds lets the waiting launches through, and the restart
backoff starts the ones that already failed.
Another service on the node that listens inside the range (a monitoring agent
on 10050, memcached on 11211) keeps answering everyone, and Bun never hands
out a port something already listens on. A host app (`exec` or `script`)
listens on its own `port`: inside the range, the perimeter closes it like any
other published port; outside it (8080, say), the perimeter leaves it alone,
and clients outside the cluster can reach it there. To see the ports closed
right now:

```sh
sudo nft list set ip reliaburger_fw published
```

After a crash, the restarted Bun rebuilds that list from the workloads it
adopted before it publishes any new port.

A graceful stop (`systemctl stop`) that stops every workload also removes the
perimeter's nftables tables. After a crash, or a stop that left something
running, they stay, guarding the workloads' ports. To remove them by hand
once nothing of Reliaburger's runs:

```sh
sudo nft delete table ip reliaburger_fw
sudo nft delete table ip6 reliaburger_fw
```

Bun never publishes a workload on one of its own ports, so its own ports keep
their usual policy inside the range. Put the API port there
(`--listen 0.0.0.0:29117`, say) and `operator_cidrs` still reach it; put
ingress there (`http_port = 28080`) and it answers everyone, as it would on 80.

Rootless Bun and macOS don't run the perimeter, so the setting has no effect
there. The laptop quickstart doesn't need it either: it reaches each node's API
through a port forward that arrives on the node's loopback.

### Letting new nodes in

A node that hasn't joined yet isn't a member, so the perimeter drops it unless
it's in `bootstrap_peers`. List the nodes you know about, or the network that
nodes you add later will join from:

```toml
[security]
bootstrap_peers = ["192.168.0.101", "192.168.0.102", "192.168.0.0/24"]
```

- It opens the API and cluster ports (9117, 9443-9445) to them, not container
  host ports. Joining still needs a join token, and every cluster port is mTLS.
- Entries follow the `operator_cidrs` rules: bare addresses or CIDRs, IPv4 or
  IPv6, no `/0` and no host bits set.
- Releases up to 0.1.2 take bare addresses only.

## API tokens

```sh
relish token create --name ci-deploy --role deployer --namespaces shop
relish token list      # name, role, times (UTC), last use, scope and fault grant
relish token rotate ci-deploy
relish token revoke ci-deploy
```

| Role | May |
|------|-----|
| `admin` | everything, including tokens, join tokens, secret rotation and node faults |
| `deployer` | apply, deploy, stop and roll back workloads, inject workload faults |
| `read-only` | status, logs, metrics and diagnostics (the default role) |

Secret values are never shown, by name or by shape, whatever the role;
plain configuration is. The app's spec (`/v1/apps/{app}/{namespace}/spec`),
the specs in its deploy history (`relish history`,
`/v1/deploys/history/{app}`), the dashboard's env page and a proposal's diff
all use one rule. An env value reads `[redacted]` when it's:

- encrypted (`ENC[AGE:...]`);
- under a name that names a secret: one containing `pass`, `secret`,
  `credential`, `auth`, `dsn`, `webhook`, `salt`, `pepper`, `signature`,
  `cookie`, `session`, `private` or a connection string, or with a word
  `pw`, `pwd`, `sig`, `token` or one ending in `key` (`APP_KEY`, `apiKey`),
  unless `id`, `file` or `path` follows it (`AWS_ACCESS_KEY_ID`);
- shaped like a credential: a vendor token (`ghp_`, `glpat-`, `xoxb-`,
  `sk_live_`, `AIza`, `npm_`, `AKIA`), a JWT, a private key, a URL password,
  a Slack or Discord webhook, `Pwd=`, `AccountKey=`, `sig=`,
  `X-Amz-Signature=`, or one long random-looking token.

Inline config file content always reads `[redacted]`. Plain config, such as
`WORKERS = "4"`, is shown, because that's what you need to diagnose an
app. The rule leans towards hiding: `SESSION_TIMEOUT` is hidden too. The
answer's `reasons` says why each field went. A secret kept as plain text
under a bland name, in no shape the rules know, gets through: encrypt it,
take it from a provider, or set

```toml
[security]
spec_redaction = "all"   # default "secrets"
```

to hide every env value. A proposal's diff shows the two specs as the spec
read would, so a secret in a sidecar, an init container or a config file
reads `(secret)` or `[redacted]` there too; it and the dashboard use the
setting of the node that builds or serves them. Elsewhere the strictest
setting wins: a node in `"all"`
hides plain values in any answer it passes on (a follower forwarding the
leader's spec, a node merging every node's history), and the leader's
setting applies to every spec read. Set it on every node to make it hold
cluster-wide. A `PROVIDER[...]` reference stays, because it names where the
secret lives, not the secret. Only the nodes themselves read history whole,
for a rollback.

`--apps` and `--namespaces` narrow a token to those apps and namespaces. In the
image registry that means repositories named `<namespace>/<app>` inside the
scope; a scoped token can't push or pull a bare name like `api` at all (see
`images-and-volumes`). Some
operations need cluster-wide authority, so only an *unscoped* admin can manage
tokens and join tokens, rotate secrets, sign images, decommission nodes, clear
every fault, inject a node fault, copy or export a node's logs
(`relish logs-export`), or apply `[namespace]` and `[permission]`
declarations. A
`deployer` scoped to one namespace is what a controller runs with
(`writing-a-controller`). It can't take an ingress host that another
namespace's app serves (see `networking`), and it clears faults by naming a
service and a namespace in its scope.

A scoped token's reads are narrowed the same way. Routes that name an app
refuse it outside its scope, and the listings that name none show its own
share:

- `relish move status` lists the moves of its own apps. A restore shows as
  one, with its nodes, volumes and phase; the list leaves out its object
  store, archive keys and recorded reason. The app's own events
  (`relish events`, `relish timeline`) still name the store
  ([#3475](https://github.com/reliaburger/reliaburger/issues/3475)).

- `relish wtf` reads CPU throttling and latency for its own apps'
  instances, so its `cpu-throttling` and `latency-knee` rows speak for those
  apps and no others.

- `relish gitops status -o json` gives it how the sync is going (phase,
  times, failures in a row, change counts) and the apps and namespaces
  GitOps owns in its scope. The repository, the other resources GitOps
  owns, and the sync's commits, errors, warnings and history are for
  unscoped tokens: they come from one repository that holds every tenant's
  files. The dashboard's GitOps page shows it the phase, the coordinator
  and the failure count, and `relish status` says its GitOps section needs
  an unscoped token. `relish gitops status` without `-o json` prints "GitOps
  is on; its configuration is not visible to a scoped token", and `relish
  wtf` gives `gitops` an UNKNOWN row. Both tell from the answering node
  having compared its own `[gitops]` with the cluster's; on a node that
  hasn't yet, a scoped token reads "GitOps is off for this cluster" and gets
  no `gitops` row.

- `relish acme -o json` gives it the hosts its own apps route with `tls =
  "acme"`, each with its certificate dates and last failure. The account
  (its contact email and URL, and why it can't be created), the CA's
  rate-limit pause and hosts no app routes any more are for unscoped
  tokens. `relish acme` prints "settings:   not visible to a scoped token"
  above its hosts, and `relish wtf` judges those hosts and gives `acme` an
  UNKNOWN row in place of its OK, since it can't see whether the account is
  well. A scoped token whose apps have no `acme` route reads "ACME is not
  set up", whether or not the cluster has set it up.

`create` prints the plaintext token once, on stdout, and the cluster keeps
only a hash, so `TOKEN="$(relish token create ...)"` captures it. Its expiry
goes to stderr. `revoke` refuses to remove the only admin token, and the
last admin token that is unexpired and unscoped; create its replacement first.
An expired admin token can't let anyone in, and a scoped one can't create or
revoke tokens, so neither counts as a replacement. Revoking a token, or letting it expire, also ends every
dashboard session that was logged in with it.

`create`, `rotate`, `revoke` and `join-token create` work against any node: a
follower forwards them to the leader, with your credential. A new token works
at once on the node you asked and on the leader, and on the others within about
five seconds, so point a script at one node until then.

`revoke` is the same the other way round: the token stops at once on the node
you asked and on the leader, and on the others within about five seconds. If
the node you asked is more than two seconds behind the leader, the message says
so, and that node may accept the token until it catches up.

**One case breaks that promise.** In a cluster with more nodes than council
seats (eight or more by default), a council member that was down for 30 seconds
or more can come back without its seat. It then keeps accepting tokens, and
trusting nodes, that were revoked after it lost the seat
([#3498](https://github.com/reliaburger/reliaburger/issues/3498)).
[How to recognise and repair it](12_operations.md#a-node-that-lost-its-seat-while-it-was-down).

A stream that is already open ends too. A followed log (`relish logs -f`), the
event stream (`/v1/events?follow=true`), their WebSocket versions, the
dashboard's live panes and the progress of `relish apply`, `relish rollback` or
`relish scale` re-check the token that opened them every 15 seconds. Once it's revoked or
expired, the stream ends with a warning, `the token that opened this stream was
revoked or has expired`, and a WebSocket closes with code 1008 (policy). A
deploy whose progress stream ended this way carries on; follow it with
`relish status`. A token rotated with a grace period keeps its streams open
until the grace ends.

If the leader doesn't answer within 20 seconds you get a `504`, and the write
may have happened anyway. Repeating a `revoke` is safe, and a lost join token
expires by itself. Check `relish token list` before repeating a `create` or a
`rotate`, because a secret may be lost (see Rotation below).

### Lifetimes

Deployer and read-only tokens live **90 days** unless you say otherwise:

- `--ttl-days 30` gives a token 30 days instead;
- `--no-expiry` gives it none, which you have to ask for by name;
- admin tokens get no default expiry, because a cluster whose every admin
  token had expired would have nobody left to create the next one.

The default comes from the leader's config, whichever node you asked:

```toml
[security.tokens]
default_ttl = "90d"   # or "12h", or "none" for no default
```

`relish token list` warns on stderr about every token that has expired or
expires within 14 days, with the `rotate` command to run. `relish wtf` raises
the same warning, and also warns about an admin token whose secret is more
than 90 days old. Neither warns about a `relish-mcp-` token: `relish mcp`
makes those for a day and renews them itself, so revoke one rather than
rotate it ([why](16_working-with-an-ai-agent.md#through-mcp)).

### Rotation

```sh
relish token rotate ci-deploy                  # old secret works for 24 hours
relish token rotate ci-deploy --grace-hours 2
relish token rotate ci-deploy --grace-hours 0  # a leaked secret: stop it now
```

`rotate` gives the token a new secret under the same name and prints it once,
on stdout. The new secret works at once on the node you asked, and on the
others within five seconds. The old one keeps working until the end of the
grace period (stderr says when), so you can roll the new secret out to every
client before the old one stops. After that, the old secret gets
`401 token rotated`. With `--grace-hours 0` the old secret stops at once on the
node you asked and on the leader, and on the others within five seconds.

If `rotate` answers `504`, the rotation may have happened with its new secret
lost. Look at the token's `CREATED` time in `relish token list` before you run
it again: a rotation moves that time, and a second rotation ends the old secret
at once, whatever the grace, because only one previous secret is kept.

What stays with the name: the role, the scope, any `[permission]` spec, and
the lifetime (a 90-day token gets a fresh 90 days). What doesn't: dashboard
sessions logged in with the old secret end when it does, and audit events and
last use name each secret by its own `principal`. You can rotate the last
admin token; the cluster keeps the same admin, with a new secret. Rotating
twice in a row ends the first secret at the second rotation, so at most two
secrets ever work. Each rotation leaves a `token.rotated` event with the
caller and the end of the grace period.

`relish token list` shows, for each token, its role, when it was created, when
it expires (`never`, `(in 30d)` or `(expired)`), when it was **last used** and
its **scope** (`all`, or `apps=… namespaces=…`). The `FAULTS` column says
`granted by <name>` for an agent token made with `--faults`, naming the person
who made it, and `-` for every other token. New columns are added on the
right, so a script that cuts the older ones out keeps working;
`relish -o json token list` gives the same fields (`scope`, `expires_at`, `last_used` in Unix seconds, `null` for
never; `fault_grant` with its `sponsor` and `sponsor_principal`, `null` without
the grant) plus a `principal` id that matches the `principal` of that token's
audit events.

Last use is kept in memory on each node, not in the cluster's replicated state,
so it's cheap. The node you ask collects every node's answer and shows the
latest. Two things follow:

- a node that doesn't answer leaves a gap, and `token list` names it on stderr
  (`warning: last use incomplete: node-3 timed out`);
- a node forgets what it saw when it restarts, so a token can look *less*
  recently used than it was, never more. `never` means no node that's up has
  seen it since starting.

### Expired tokens

An expired token is refused at once (`401 token expired`). A day later (the
24-hour grace, so `token list` still shows why a client started failing) the
council leader removes it from the store. The sweep runs hourly and records a
`token.expired_swept` event per token, with principal `system`, in
`relish events`.

The sweep never removes the last admin token, and never empties the store. An
empty store is the bootstrap window: the API lets everyone in so the first
token can be created. If every admin token has expired, the one that expired
most recently stays: still refused, but present, so the API stays closed.
Expiry alone can lock you out of token management, sweep or no sweep, so keep
one admin token without an expiry (the default for admins), or mint the next
admin token before the current one lapses. With no admin token at all, the most recently expired
token stays. A store whose every token has expired is
not empty, so it keeps refusing anonymous requests.

### Permissions

Roles and scopes are coarse. A `[permission.<token-name>]` block narrows one
token further, to named actions on named apps:

```toml
[namespace.shop]

[permission.ci-deploy]
actions = ["deploy", "logs"]
apps = ["web"]
namespaces = ["shop"]   # omit for every namespace
```

A permission can only take away: the token still needs the role and scope for
anything it does. A token with no block is governed by its role and scope
alone, so permissions are opt-in per token. Once a token has a block, it may
do only what the block lists, on every node. A node with no Raft seat gets the
blocks from the council leader along with the tokens, so a new or changed
block reaches it within one security refresh (five seconds):

| Action | What it covers |
|--------|----------------|
| `deploy` | apply, delete and roll back the listed apps, cancel their deploys, create, restore and delete their volume snapshots, and push images to their repositories, with `relish build` or any registry client (see `images-and-volumes`) |
| `scale` | stop the listed apps |
| `exec` | `relish exec` (one-shot, or a session with `-i` and `-t`) and `relish port-forward` into the listed apps |
| `host-exec` | jobs and process workloads that run host commands, apps with a host-path `source` on a volume or `config_file` (each node also needs an allowlist entry, and mounts the resolved path it checked; see `images-and-volumes`), and apps with `[runtime]` knobs (each node also lists each knob; see "Runtime knobs" below); changing what such an app runs (its env, a rollback, approving or undoing a proposal) needs it too |
| `fault` | `relish fault` inject and clear on the listed apps; node faults and clearing every fault need it with `apps = ["*"]` and no `namespaces` |
| `logs` | the listed apps' logs: `relish logs`, follow, WebSocket stream, entries |
| `metrics` | the listed apps' metrics and charts, and their rows in `relish top` |
| `secret-write` | `relish secret rotate`, for the cluster or one namespace (needs `apps = ["*"]` and no `namespaces`) |
| `admin` | every action above, plus tokens, join tokens, upgrades, elections, node decommissioning, image signing, log export, test leases (`relish test`) and `[permission]`/`[namespace]` declarations |
| `secret-read` | nothing yet: no API route returns a decrypted secret |

Some reads span every app: `/v1/logs/sql`, the raw metric store, the cluster
metric rollups and alerts. They need the action granted with `apps = ["*"]` and
no `namespaces` list. So do the admin routes, test leases among them. A build
whose destination names no namespace (`pickle://web:v1`) could belong to
anyone, so it needs `deploy` granted the same way, and a build that sets
`namespace` can't use one at all (see `images-and-volumes`). A block that grants `metrics` on
one app still shows that app's charts on its dashboard page, but the dashboard
leaves out the alert panel, and `relish top` shows only that app's rows.

A browser session keeps its token's permissions and scope, and it's
read-only: a cookie can read the dashboard but never change anything. A
session made from a scoped token sees only its apps and namespaces on every
dashboard page, the overview, the apps table and each node's page included,
as `/v1/status` shows it. The alert panel, like `/v1/alerts`, shows it only
alerts on its own apps; an alert on a node's own metrics names no namespace,
so only an unscoped token sees it. The Proposals page
lets a person approve, reject or undo an agent's proposal, but the cookie
can't do that on its own. These are the browser path's defences:

- **Your token, every time.** Each decision form asks you to paste your API
  token. It must be the token you logged in with, still valid, and the
  decision acts as that token: the same checks, and the same audit record
  under its name, as `relish proposal approve`. Someone holding only your
  session cookie can read, never decide.
- **Forms only for those who may decide.** The forms appear only when your
  token may make that decision (a person's token, deployer or above,
  covering every app the proposal touches, and not its author), and the
  server checks again when one is posted.
- **No forged or framed posts.** Each form carries an anti-forgery token
  tied to the session. The server refuses a post the browser marks as
  cross-site, as sent from inside a frame (`Sec-Fetch-Dest`), or whose
  `Origin` is another host. Every dashboard page also refuses to be framed
  (`X-Frame-Options: DENY` and `Content-Security-Policy: frame-ancestors
  'none'`), and the session cookie is `SameSite=Strict`.
- **The cookie stays on the node.** A browser sends cookies by host, not
  port, so a request to an app served through this node's ingress could
  carry the dashboard's `rb_session` cookie. The ingress takes it out
  before the request reaches the app.
- **The leader decides.** Only the council leader can apply a decision, so
  on another node the page says so and shows the command instead.
  `relish dashboard`'s proxy forwards no writes at all, so it shows the
  commands too.

A refused decision is audited as the token that was pasted, with the
reason the API gave.

A session opened with the cluster's service token reads everything and
decides nothing. It isn't a node either, so the node-to-node routes refuse
it. Nodes talking to each other
use the cluster's internal identity, which no block can restrict, so
`relish logs` and `relish top` still gather every node's answer; the
node you asked filters it. `relish wtf` reads health, membership and
diagnostics, none of which a permission block gates. Its token check reads
`token list`, which needs an unscoped admin; with any other credential `wtf`
reports token lifetimes as unknown.

A block belongs to a token *name*, so it outlives the token. Revoke `ci-deploy`
and create a new `ci-deploy`, and the new token would quietly pick up the old
block. `relish token create` refuses that:

```text
a [permission.ci-deploy] spec exists, and a token named "ci-deploy" would
inherit it; pass --inherit-permissions to accept that, or remove or re-apply
the spec first
```

Pass `--inherit-permissions` when the new token should have that block.
`relish token rotate` doesn't ask: rotating keeps the same token, so its block
stays.

Take care putting a block on an admin token. Leave out `admin` and that token
loses token management and upgrades. Keep at least one admin token with no
block.

A new cluster starts with no tokens, and until the first one exists the API is
open. Bun only allows that on a loopback listener, so mint the first admin
token on the node itself before exposing the API (see `cluster-basics`).

Node-to-node calls carry the service token, which every node derives from the
master key. A plaintext cluster started with no master key and no tokens has
no credential anywhere, and there the leader takes two node calls without one:
a node's poll for its placements and its report that a rollout failed (see
`deploy-an-app`). The report is taken only for a node the app is placed on,
which is less than an anonymous caller can already do in that window. The
moment the cluster has a master key or a first token, both need the service
token again.

That same cluster refuses its first token. Once a token exists the API
answers every call without a credential with 401, so the nodes, which have
no service token, would be shut out. `relish token create` answers 409:

```text
error: API error (status 409): refusing to create the first API token: this plaintext cluster has no master key, so its nodes have no service token, and once a token exists the API answers their calls (placement polls, rollout reports) with 401. Set [security] master_key_path to the same key on every node, restart them, then create the token
```

Give every node the same master key first, as the message says, then make
the token.

## Agent tokens and proposals

An AI agent should have its own token, never yours. Make one with `--agent`:

```sh
relish token create --name holmes --agent --role deployer --namespaces shop --ttl 8h
```

An agent token is `read-only` unless you say `--role deployer`, can't be
`admin`, and lives 8 hours unless `--ttl` says otherwise (at most 168h). The
cluster treats it as read-only on every route but two: a deployer agent token
may **propose** a change, and take a lease (see `working-with-an-ai-agent`).
It can't apply, stop, delete or roll back anything itself. That's the
boundary the cluster enforces: an agent using your admin token is you, as far
as the cluster can tell.

One exception, which you grant by name: `--faults` lets a deployer agent
token scoped to `--namespaces` inject and clear workload faults there, for
a game day, and nothing else:

```sh
relish token create --name holmes-chaos --agent --role deployer \
  --namespaces shop-staging --faults --ttl 2h
```

You're its **sponsor**: the token records who made it, and every `fault.*`
audit record from it carries `author_kind = "agent"` and `sponsor`, your
token's name (and `sponsor_principal`, its credential id). The faults are
held to rails no flag overrides: workload faults only, no safety-rail
overrides, the node's `inject_agent_workload_faults` operation, a lease on
the app or namespace, and at most 15 minutes, never past the token's
expiry. Revoking the token clears every fault it injected, on every node
(`fault.cleared-on-revoke`). `relish token list` shows the grant and its
sponsor in its `FAULTS` column. `chaos` has the whole list.

A proposal is a question for a person. The cluster writes everything you read
about it from its own state, not the agent's words: a plain-language summary,
the field diff, the blast radius (apps, nodes, instances replaced, started
and stopped, ingress routes and service names), and the one command that
undoes it. For instances it starts, the blast radius has the scheduler's
forecast: the nodes a dry run of its placement would use, against the
capacity the nodes last reported, and how many it couldn't place, and why
("the scheduler can't place 2"). It's a forecast; the scheduler places them
when the change applies. The agent's reason comes last, labelled as its own
words.

An agent may propose `apply`, `scale`, `rollback`, `stop` and `delete`, and
three more:

- **`restart`** replaces every instance of one app, node by node through
  its health checks, by stamping the spec's `restarted_at`. It can't be
  undone, and says so. Applying the same file afterwards keeps the stamp,
  so it doesn't restart the app again.
- **`cancel_deploy`** cancels a rollout in progress: the app goes back to
  the newest spec that finished rolling out everywhere, and nodes already on
  the new one roll back. `relish undo` puts the new spec back, and its
  rollout starts again.
- **`clear_fault`** clears one Smoker fault on an app (`relish fault list`
  gives its id). Approving it clears the fault on its node as you, with the
  checks `relish fault clear` makes, so you need the fault permission and
  the cluster's reversal grant; the proposal is recorded `failed` with what
  the node said if it isn't cleared. It can't be undone. A node fault isn't
  an agent's to clear: a person runs `relish fault clear`.

```sh
relish proposal list            # newest first; BY shows who decided
relish proposal show 17
relish proposal approve 17      # applies it at once; asks first
relish proposal reject 17 --reason "not during the sale"
relish undo 17                  # puts it back, if nothing changed since
```

`approve` asks before it applies, and for a change that's lossy to undo (a
delete of an app with managed volumes) asks you to type the app's name. `-o
json` asks nothing, so it needs `--yes`. Approving and applying are one step
in the council: a leader change can't leave a proposal approved but not run,
or run it twice. To approve, you need a human token with the deployer role or
above whose scope and `[permission]` spec cover every app the proposal
touches, and you can't approve a proposal made under your own token's name.

A proposal **fails**, and changes nothing, if any app it touches has changed
since it was made, if someone other than its author holds a lease on one, or
if its blast radius grew: approving computes it again, and a node it didn't
touch before means you'd approve more than you were shown. `approve` then
answers with why (`stale` or `lease_held`) and exits non-zero,
and the agent proposes again. An agent's `relish agent undo` is refused
straight away when the app has changed since the proposal applied.
`relish undo` refuses in the same way when
something changed the app after the proposal applied, because undoing would
overwrite that change; use `relish rollback` or an apply, which show their
own diff. Undo works for 24 hours and the newest 64 applied proposals; after
that, use `relish rollback`. A proposal nobody decides expires after an hour
(the agent may ask for 5 minutes to 24 hours). At most 64 wait at once, 8
per author and one per app.

An agent may hold a short **lease** on an app or a namespace while it
works (`relish lease list` shows them). Someone else's lease stops your own
`relish apply`, `deploy`, `stop`, `delete`, `rollback` or `release` of that
app, naming the holder and for how long (`relish lease list` shows why;
the reason is the holder's own words, so the refusal doesn't quote it):

```text
app:shop/web is held by holmes for 87s more; repeat with --break-lease to take it over
```

Repeat the command with `--break-lease` and the cluster ends the lease,
records `lease.broken` with your name, and makes the change. People win
over agents; the audit log shows when they did. Your own lease never stops
you, and the cluster's own work (scheduling, rollouts, the autoscaler) and
GitOps aren't held back by any.

You can take a lease too, to keep agents out while you work on something by
hand:

```sh
relish lease take app web --namespace shop --for 10m --purpose "tuning the cache"
relish lease renew app web --namespace shop
relish lease release app web --namespace shop
relish lease break namespace shop
```

`take` holds an app, or with `namespace` every app in a namespace, for 30
seconds to 15 minutes (2 minutes when you leave `--for` out), and renews a
lease you already hold. `break` ends someone else's lease without making a
change, and needs deployer rights or more over the target; the audit log
records it as `lease.broken`.

Proposals are judged by your policies like any apply: the `after` specs go
through every app policy with `source = "proposal"`, a deny refuses the
proposal (the agent sees `guardrail`), and warnings are shown first to
whoever approves. Approving judges it again under the policies in force then.

### Guardrails

A **guardrail** is a policy that judges the proposed change itself rather
than an app. Give it `applies_to = "proposals"`. It sees `proposal` and
`author`, plus `caller` (the author when it's made, the person who approves
it, or the author again when a policy approves it) and `source`, which is
`proposal`:

| Variable | Fields |
|----------|--------|
| `proposal` | `kind` (`apply`, `scale`, `rollback`, `stop`, `delete`, `restart`, `cancel_deploy`, `set_env`, `clear_fault`, `undo`), `namespace`, `apps` (names), `nodes`, `instances` (replaced, started and stopped), `replicas_from` and `replicas_to` (a scale's, else 0), `reversibility` (`exact`, `lossy`, `none`), `fields` (the changed field paths), `images` (in the new specs) and `host_access` (true when it changes what an app on the host runs) |
| `author` | `name`, `kind` (`agent` or `human`) and `role` |

The agent's reason isn't a variable: a guardrail that read it could be
talked round by it. There's no clock either, so "only in office hours"
can't be said. `examples/agents/guardrails.toml` has five:

```toml
[policy.agents-never-delete]
applies_to = "proposals"
match = 'author.kind == "agent"'
deny = 'proposal.kind == "delete"'
message = "agents may scale and roll back, never delete"

[policy.agents-scale-shop]
applies_to = "proposals"
action = "approve"
match = 'author.kind == "agent" && proposal.kind == "scale" && proposal.namespace == "shop" && proposal.replicas_to <= 10'
```

A `deny`, `warn` or `audit` guardrail works as it does for an app. `action =
"approve"` is for guardrails only, and has a `match` and nothing else: the
first approve policy, by name, whose `match` is true approves the proposal
with no person, as soon as it's made, or within a second for one already
waiting. The cluster never lets a policy approve a change it can't undo
exactly (a delete of an app with managed volumes, a cleared fault), one a
`warn` policy flagged, one whose blast radius it couldn't fully see, or one
that starts instances the scheduler forecasts it can't place, or one that
changes what an app on the host runs (`proposal.host_access`: an `exec` or
`script` app, a host path or a runtime knob at another version, which needs
`host-exec`); those wait for a person, and the `proposal.created` record
says why. A `restart` is the
one exception to the first rule: it changes nothing but the restart stamp,
so a policy may approve it. Only an admin writes
policies, so only an admin grants approval. A new cluster has none: every
proposal waits for a person.

"Keep out of this namespace" is better said with the token's scope
(`--namespaces shop`) when it fits: a scoped token can't even read
elsewhere. Test a guardrail on a real proposal before you trust it:

```sh
relish proposal show 17 -o json > proposal.json
relish policy test -f examples/agents/guardrails.toml --proposal proposal.json
```

It prints what the guardrails say and whether one would approve it, and
exits non-zero when one would refuse it. It runs only the guardrails; the
cluster also runs your app policies on the new specs.

Each step is in the audit log: `proposal.created`, `.refused`, `.applied`,
`.failed`, `.rejected`, `.withdrawn`, `.expired` and `.undone`, with the
author, `author_kind` (`human` or `agent`), the reason and who approved: a
token's name, or `policy:<name>` with `principal_kind` `policy`. Each app an
applied or undone proposal changed also gets its own `app.*` record naming
the proposal, its author and the reason (see "Audit log" below), and
`relish audit --proposal 17` lists them all.

## Policies

A policy is a rule every app applied to the cluster must pass, such as "apps
in `prod` need a memory limit". You write it in TOML, next to your apps, and
apply it like anything else:

```toml
[policy.prod-needs-limits]
match = "app.namespace == 'prod'"
deny = "!has(app.memory)"
message = "apps in prod need a memory limit"

[policy.no-latest]
deny = "app.image.endsWith(':latest')"
action = "warn"
```

`match` and `deny` are [CEL](https://github.com/google/cel-spec)
expressions, the language Kubernetes uses for ValidatingAdmissionPolicy. When
`match` is true (or absent) and `deny` is true, the apply is refused with
`message`. With `action = "warn"` it goes ahead, and `relish apply` prints the
warning. With `action = "audit"` it goes ahead without a word to the caller,
and the finding is recorded in the audit log as `policy.audited`. Without a
`message`, the refusal says which policy it broke.

An expression sees three things and nothing else:

| Name | What it holds |
|------|---------------|
| `app` | The app's spec as you wrote it, every `[app.*]` field, plus `app.name` and `app.namespace` (`default` when the app names none). A field you didn't set is absent: test it with `has(app.memory)` |
| `job` | The same for a job, every `[job.*]` field plus `job.name` and `job.namespace`, in a policy that applies to jobs |
| `workload` | The app or job, with only the fields both have: `name`, `namespace`, `image`, `command`, `exec`, `script`, `memory`, `cpu`, `pids`, `env`, `firewall` and `egress` |
| `caller` | `caller.name`, the token's name, and `caller.role`: `admin`, `deployer`, `read-only`, or `system` for a GitOps sync |
| `source` | `apply` or `gitops` |

A policy judges apps unless it says otherwise. `applies_to` chooses:

```toml
[policy.pinned-jobs]
applies_to = "jobs"            # apps (the default), jobs or both
deny = "job.image.endsWith(':latest')"

[policy.no-latest-anywhere]
applies_to = "both"
deny = "workload.image.endsWith(':latest')"
```

An apps policy sees `app` and `workload`, a jobs policy `job` and `workload`,
and a policy for both only `workload`. Policies never judge other policies,
permissions or namespaces. They judge a workload when it's applied: a new
policy doesn't touch apps or jobs already running. `relish policy audit`
shows which of them it would refuse.

A job is judged however it arrives: `relish apply`, `relish run --batch`,
`relish batch FILE`, `relish batch submit` (a task manifest) or `POST
/v1/jobs/runs`. Each answers 422 when a deny policy refuses the job and
prints a `warning:` line for each warn policy. `source` is `apply` on all of
them.

The cluster checks a policy when you apply it, and refuses one that:

- has a name that isn't a lowercase DNS label;
- has an empty `deny` or `match`, or one over 1024 bytes, or a `message` over
  512 bytes;
- isn't valid CEL, which includes a chain of more than 96 operators such as
  `1 + 1 + 1 + …`;
- nests brackets and `? :` conditionals more than 32 deep;
- nests `all`, `exists`, `exists_one`, `map` or `filter` more than two deep
  (`app.args.all(a, app.args.exists_one(b, a == b))` is as deep as it goes),
  because each level multiplies what the policy costs to run;
- names anything other than `app`, `caller` and `source`, such as `policy`,
  `permission` or `namespaces` (a guardrail sees `proposal` and `author`
  instead of `app`);
- reads a field `app` or `caller` doesn't have (`app.memroy`);
- has neither a `deny` nor a `default`;
- reads a workload variable its `applies_to` doesn't give it (`job` in an
  apps policy, `app` in a policy for both), or a `workload` field apps and
  jobs don't share;
- has a `default` but doesn't apply to apps only;
- has `action = "approve"` but doesn't apply to proposals, has no `match`,
  or has a `deny`, `message` or `default` beside it;
- has a `default` that's empty or over 4096 bytes, names a field an app
  doesn't have (`memroy`, `deploy.max_unavaliable`) or one a default can't
  fill (`namespace`, `replicas`, `sidecar`, `owner`, and the fields your
  token's permissions gate: `exec`, `script`, `volumes`, `config_file`,
  `init` and `runtime`), or gives a field a value of the wrong type
  (`port = "eighty"`).

An expression that fails while it runs, such as `app.memory == '1Gi'` on an
app with no memory set, or a `deny` that isn't true or false, counts as
broken: a deny policy refuses the app and says why, and a warn policy warns.
So does a workload with a list or map of more than 1,024 entries (`env`,
`command`, …): it's too big for a policy to judge cheaply, so every policy
that applies to it fails closed, naming the field.

Only an unscoped Admin token can apply or delete a policy, and every policy
write is audited. A refused apply answers with every policy it broke, writes
nothing, and is recorded as `policy.denied`:

```console
$ relish apply -f web.toml
error: the cluster's policies refuse this apply:
  policy no-latest denies app default/web: pin a version
```

`relish apply --dry-run` lists the denials and warnings the cluster's
policies, together with any in the file, would give. GitOps applies the same
policies: an app a policy refuses is named in the sync's partial result, and
the rest of the commit still applies.

```sh
relish policy list                       # every policy, its action, what it applies to and who wrote it
relish policy audit                      # committed apps and jobs the policies would now refuse
relish policy delete no-latest           # admin only; always works
relish policy test -f policies.toml -f apps.toml
relish policy test -f policies.toml -f apps.toml --source gitops
```

`relish policy test` judges the apps and jobs in the files by the policies in
the files, offline, with the same code the cluster runs, and exits non-zero
when an apply would be refused. Run it in CI. `--caller` and `--role` set what
`caller` holds.

For a starting set, `examples/policies/platform.toml` has the four rules
platform teams ask for most: a memory limit for every app in `prod`, no
`:latest` (or untagged) images, images only from listed registries, and a
`TEAM` variable every app gets by default. Change the namespace, registries
and team to your own, then try them against your apps:

```sh
relish policy test -f examples/policies/platform.toml -f my-apps.toml
```

### Auditing running work

A policy judges apps and jobs as they're applied, so a new one never stops
anything already running. `relish policy audit` answers what it leaves open:
which committed apps and jobs would the policies in force refuse, warn about
or record, if they were applied again now?

```console
$ relish policy audit
Checked 2 app(s) and 1 job(s) against 3 policy(ies) at generation 7.

  DENY   app default/web      no-latest     pin a version
  DENY   job default/nightly  no-latest     pin a version
  AUDIT  app default/web      limits        breaks policy limits

2 denial(s), 0 warning(s), 1 audit finding(s). Nothing was changed: each runs as it is until it's next applied.
```

It changes nothing and exits zero whatever it finds. Each app is judged as
its next apply would be: the spec you declared, with the defaults filled in.
An app a controller owns is judged as the controller's token, with that
token's role, from `apply`, since only that token writes it (see
`writing-a-controller`). An app GitOps owns is judged as a GitOps sync, and
everything else as the cluster's own caller `audit`, role `system`, from
`apply`; so is a controller-owned app whose token is gone. Jobs are judged from
the definitions the cluster keeps, with their schedules put back: scheduled
jobs, deployment hooks, and one-off jobs while a run refers to them. Once a
one-off job's last run is pruned its definition goes, and so does the job
from the audit: it won't run again, and the next submission is judged when
it arrives. A job is judged by the image it declared, as an app is: the
cluster keeps that beside the digest it bound the tag to. So `report:latest`
is judged as `report:latest` though it runs a digest, and a job pinned by tag
and digest (`report:v1@sha256:…`) is judged by both, the way you wrote it.
`relish wtf` shows the same denials and audit findings as warnings.

Any token can run it, but a token limited to some apps or namespaces sees
only those: the counts and findings leave out everything else, so a
controller's token can't list another team's workloads or why they'd be
refused.

`action = "audit"` is the way to roll out a strict policy: commit it as
`audit`, watch `relish policy audit` until nothing breaks it, then change it to
`deny`.

A policy never judges a policy, so `relish policy delete` works even when a
broken policy refuses every app. A policy GitOps wrote comes back on the next
sync unless you remove it from the repository too.

### Defaults

A policy can also fill in fields an app leaves out, with a `default` table
shaped like an `[app.*]` table:

```toml
[policy.team-label]
match = "app.namespace == 'payments'"

[policy.team-label.default]
env.TEAM = "payments"
deploy.max_unavailable = 1
```

A default only fills gaps. It never overwrites a value you wrote: an app
with its own `env.TEAM` keeps it, and an app with other `env` variables
keeps them all and gains `TEAM`. To forbid a value, write a `deny`, not a
default. A policy can have a `default`, a `deny`, or both.

The cluster judges each app in a fixed order. It fills in every matching
policy's default, in policy name order, so when two defaults fill the same
field the one whose name sorts first wins. Each `match` sees the app as the
policies before it left it. Then the app is validated as usual, and then
every `deny` runs, on the filled-in app. A default that would leave the app
invalid (`port = 0`, say) refuses the apply, naming the policy.

A field counts as left out when the app doesn't set it at all. `replicas`
always has a value, 1 when you leave it out, so a default can't fill it.

`relish apply` and `relish apply --dry-run` show each field a default fills
and the policy that fills it:

```console
$ relish apply --dry-run -f web.toml
...
Policies:
  FILL  policy team-label fills deploy.max_unavailable = 1 on app payments/web
  FILL  policy team-label fills env.TEAM = "payments" on app payments/web
```

`relish policy test` lists them too. The cluster stores the app as you
declared it beside the filled-in spec it runs. GitOps compares the
repository with the declared spec, so a filled-in field never looks like a
change and a sync doesn't re-apply the app. A new or changed default
reaches an app the next time the app itself is applied.

## What a container can reach

On a rootful runc node every container (an app, its init containers and
sidecars, a fresh job container and a shared-runc executor) gets these,
with no configuration:

- **Its own user namespace.** Container ids 0 to 65,535 map onto host ids
  from 2,000,000,000, so root in the container is an unprivileged user on
  the node (see `images-and-volumes`). Every container on a node shares
  that range, so its files, set-uid binaries included, are what a local
  user must not reach: the unpacked image store, the bundle directory and
  the volumes directory are `0710`, root's with group 2,000,000,000, so
  only root and container root pass through, and sized volumes are mounted
  `nosuid,nodev` on the node. That only matters on a node with
  unprivileged local accounts; the appliance has none.
- **Managed volumes mounted `nosuid,nodev` in the container.** A managed
  volume holds whatever the app wrote, a restored archive or a moved copy
  carried, so a set-uid binary in it runs as the user who starts it, and a
  device node in it can't be opened, even one the device cgroup allows.
  There's no opt-out: an app that needs a device asks for it with the
  `devices` runtime knob below.
- **Host-path volumes mounted `nosuid,nodev` too.** An allowlisted prefix
  often covers more than you looked at, and whatever writes to it from the
  node decides what the container could open. A host-path volume whose
  directory really holds device nodes says `holds_devices = true`, which mounts
  it without both flags; a managed volume can't. A host-path `config_file` is
  always mounted `nosuid,nodev`.
- **Docker's default capability set**, which acts only on what the
  container's own namespaces own. The next section has the details.
- **Docker's default seccomp filter.** About 370 system calls are allowed
  and the rest fail with "operation not permitted": `keyctl`, `bpf`,
  `userfaultfd`, `kexec_load`, module loading and, without
  `CAP_SYS_ADMIN`, `mount`, `unshare` and `setns`. It's Moby's
  `seccomp/v0.3.0` profile, unchanged, so an image that runs under Docker
  runs here. A capability added with a runtime knob brings the calls it
  guards, as `docker run --cap-add` does.
- **No new privileges.** A set-uid binary or file capability can't raise
  a process's privileges. An image that starts as root and drops to a
  service user (Redis, nginx) doesn't notice; one that starts as
  a non-root user and runs `sudo` or `su` fails, and needs to start as
  root instead.
- **Masked and read-only `/proc` and `/sys`.** `/proc/kcore`,
  `/proc/keys`, `/proc/timer_list`, `/sys/firmware`,
  `/sys/kernel/security`, `/sys/fs/bpf` and the rest of Docker's list read
  as empty, and `/proc/sys`, `/proc/sysrq-trigger`, `/proc/bus`,
  `/proc/fs` and `/proc/irq` are read-only.
- **Its own cgroup.** `/sys/fs/cgroup` shows the container's own cgroup
  as its root, never the node's tree or another app's statistics. A
  shared-runc executor's `/sys/fs/cgroup` is empty.
- **A process limit** (`pids.max`) of 4,096 processes and threads unless
  the app sets `pids` (see `reference`).

A host workload (`exec` or `script`) gets none of this. It runs on the
node as an ordinary process, which is why it needs the node's allowlist.

## Runtime knobs

Some apps need a little more from the kernel than a container gets by
default. A load balancer wants a bigger `net.core.somaxconn`, a FUSE
filesystem wants `CAP_SYS_ADMIN` and `/dev/fuse`. An app asks for these in
its `[runtime]` table:

```toml
[app.files]
image = "ghcr.io/example/files:2.0"

[app.files.runtime]
capabilities = ["SYS_ADMIN"]
sysctls = { "net.core.somaxconn" = "4096" }
devices = [{ path = "/dev/fuse", permissions = "rw" }]
```

Each use needs two keys, the same two a host-path `source` needs:

- **The node** must list it under `[runtime]` in its `node.toml`. Every list
  is empty by default, so a node allows nothing until you say so.
- **The token** must carry `host-exec` when it has a `[permission]` block.

```toml
[runtime]
allowed_capabilities = ["SYS_ADMIN"]
allowed_sysctls = ["net.core.*"]
allowed_devices = ["/dev/fuse"]
```

`apply` checks the token. A deploy-only token is refused before anything is
written, with a reason that names the knob:

```text
app.files: runtime.capabilities CAP_SYS_ADMIN refused by the token gate: a runtime knob needs the host-exec permission, and this token's permission doesn't grant it
```

The node checks its own list. Each node advertises what it allows, and the
scheduler places the app only on a node that allows every knob it asks for.
If none does, the app stays unplaced and `relish wtf` says no node can run
it. A node that's asked anyway (on a standalone node, or after you've
shortened its list) refuses the deploy and names the key it's missing:

```text
runtime.devices /dev/fuse refused by the node gate: this node's [runtime] allowed_devices in node.toml doesn't list it
```

The refusal names every knob the node doesn't allow, each with its key, so
you can fix them all in one go.

The node asks again each time an instance restarts, because a restart builds
the container from what was approved at deploy. So if you take a knob out of
`node.toml` and restart Bun, a container that's still running keeps the knob
until it next exits. Then its restart is refused, the instance is `Failed`,
and `relish apps` and `relish wtf` show the refusal. The node doesn't retry
it, so redeploy once the app and the node agree. A volume or config-file
`source` that `[storage] allowed_host_paths` no longer covers is refused the
same way, and the reason says the restart was refused because the path
isn't allowed on this node any more. Each restart asks about the paths that instance mounts, so during a
rollout an old instance is judged by the old version's paths. A sidecar that
crashes on its own mounts its app's paths and is asked too. If it's refused,
the sidecar isn't started again, and `relish apps` lists it as `refused`
with the reason, which the events and `relish wtf` show too. The app keeps
running, with its mount, until it next restarts, and that restart is
refused the same way.

The check resolves symlinks, which can hang on an NFS or autofs source that
isn't answering. It waits at most `[runtime] stop_confirmation_timeout_secs`
(10 seconds by default). Running out of time isn't a refusal: the restart
counts as a failed attempt and is tried again after its backoff. While an
earlier check of a path is still stuck, a retry doesn't start another; it
fails the same way until the path answers.

An instance adopted after an in-place upgrade from 0.3.2 has no record of
the host paths it mounts, so its restarts aren't checked until it's next
deployed.

Only rootful runc applies knobs. A node on the process runtime, Apple
Container or rootless runc advertises none, whatever its `[runtime]` says,
and refuses an app that has them rather than running it without them. An
`exec` or `script` app runs on the host, so it can't have knobs at all. The
knobs are the app container's alone: its sidecars get none, though they share
its network namespace and so see its `net.*` sysctls.

What each kind accepts:

- **`capabilities`**: Linux capability names, with or without `CAP_`
  (`SYS_ADMIN` and `CAP_SYS_ADMIN` are the same). They're added to the
  container's default set; nothing is dropped. There's no wildcard: `ALL`
  is refused on both sides. The node names each capability, and the ones
  that amount to root inside the container (`CAP_SYS_ADMIN`,
  `CAP_SYS_PTRACE` and `CAP_SYS_BOOT`) are allowed only when listed by name.
  Bun warns at startup for each one it finds. A container's root is still
  an unprivileged user on the host (see `images-and-volumes`), so these act
  on the container's own namespaces. An added capability also lets through
  the system calls the seccomp filter keeps for it: `CAP_SYS_ADMIN` brings
  `mount` and `unshare`, `CAP_SYS_PTRACE` brings `process_vm_readv`. As in Docker and Kubernetes, a
  capability reaches a process that runs as root in the container; a
  non-root user needs file capabilities on its binary.

  That's also the limit of what a capability can do here. A container runs
  in a user namespace of its own, and the kernel checks each capability
  against a user namespace: for most, the one that owns the thing being
  changed; for the rest, the host's own. The container's processes, files,
  mounts and IPC belong to its namespace, so `CAP_SYS_ADMIN` (mounts,
  hostname), `CAP_SYS_PTRACE`, `CAP_SYS_BOOT` (which can only end the
  container), `CAP_CHECKPOINT_RESTORE` and `CAP_IPC_OWNER` work on them,
  as do the defaults (`CAP_CHOWN`, `CAP_SETUID` and the rest of Docker's
  set). Nothing else does, so everything else is refused on both sides:

  - The network capabilities, `CAP_NET_ADMIN`, `CAP_NET_RAW`,
    `CAP_NET_BIND_SERVICE` and `CAP_NET_BROADCAST`. Bun creates the
    container's network namespace before the container exists, so the
    node's user namespace owns it, and `ip link`, a TUN device or a raw
    socket would still fail with "operation not permitted". Ask for `net.*`
    sysctls instead, which the node writes into the namespace for the app,
    and note that every port, low ones included, is already bindable.
  - The ones the kernel checks against the host whatever namespace asks:
    `CAP_SYS_TIME` (the clock), `CAP_SYS_NICE` (negative nice values and
    realtime scheduling), `CAP_IPC_LOCK` (locking memory beyond
    `RLIMIT_MEMLOCK`), `CAP_SYS_RESOURCE` (raising hard limits),
    `CAP_SYS_MODULE`, `CAP_SYS_RAWIO`, `CAP_SYS_PACCT`, `CAP_SYS_TTY_CONFIG`,
    `CAP_SYSLOG`, `CAP_LINUX_IMMUTABLE`, `CAP_LEASE`, `CAP_WAKE_ALARM`,
    `CAP_BLOCK_SUSPEND`, `CAP_BPF`, `CAP_PERFMON`, `CAP_MAC_ADMIN`,
    `CAP_MAC_OVERRIDE`, the three `CAP_AUDIT_*` and `CAP_MKNOD`.
    `CAP_DAC_READ_SEARCH` is refused too: its one call of its own,
    opening a file by handle, is checked against the host, and reading
    past file permissions is `CAP_DAC_OVERRIDE`, which every container
    already has.

  The error names the capability and what the kernel checks it for:

  ```text
  CAP_SYS_TIME can't be granted: the kernel checks it against the node's own user namespace, not the container's, for setting the clock, so the container would still get "operation not permitted"
  ```

- **`sysctls`**: only the ones the kernel keeps per container: `net.*`,
  `kernel.shm*`, `kernel.msg*`, `kernel.sem` and `fs.mqueue.*`. Anything
  else, `kernel.panic` or `vm.overcommit_memory` say, would change the whole
  node, so it's refused at `lint` and `apply`, and a node can't list it
  either. A node may list exact names or a `net.` or `fs.mqueue.` prefix
  ending in `.*`.
- **`devices`**: an absolute path under `/dev` and its `permissions`, `r`,
  `w` or `rw` (the default). The device appears at the same path in the
  container, and the cgroup lets the container use it with those
  permissions. A node that lists a device lets an app read and write it.
  There's no `m` (mknod): the kernel lets only the host's own user namespace
  make device nodes, so the permission would grant nothing, and it's
  refused. The file's own mode still applies to the container's mapped
  user, so a device that only root or a group can open needs a mode or a
  udev rule that lets the container in. `/dev/fuse` is `0666` on most
  distributions.

## Audit log

Every node keeps a log of who changed what on it, on disk, so you can answer
that after an incident:

```sh
relish audit                                   # the newest 100 records on this node
relish audit --cluster --since 2h              # every node, the last two hours
relish audit --cluster --action 'fault.*'      # every fault injected, cleared or expired
relish audit --app web --since 7d              # everything that touched one app or job
relish audit --principal ci-deploy --namespace payments --output json
relish audit --cluster --principal-kind agent  # everything agents did
relish audit --cluster --proposal 17           # one proposal, and every app it changed
```

Each record has the time, the node that recorded it, the action, the
credential (its `principal` id, and the token's name as `token_name`), what
kind of principal that is (`principal_kind`, below), the app and namespace it
touched, the address the request came from, and the
action's own facts (a fault's id and override flags, the node being
decommissioned, the version an upgrade targets). A record never carries a
secret: the log scrubs anything shaped like a token before writing it.

An apply makes one record, however many apps and jobs its manifest declares.
With more than one there's no single `app`, so the record lists them under
`workloads` and its namespaces under `namespaces`. The table's `TARGET` column
reads the list, and `--app` and `--namespace` search it, so
`relish audit --app frontend` finds the apply below:

```text
TIME (UTC)            NODE          WHO               KIND      ACTION                      TARGET                    SOURCE
2026-10-31 09:12:04   node-2        alice             human     app.applied                 backend, frontend @default  10.0.0.9:51000
```

A change you send to a node that isn't the leader goes on to the leader, which
records it: one record, on the leader, under your token, with your address as
`SOURCE`. It names the node you asked as `forwarded_from` and the leader as
`forwarded_to`, and the table prints `forwarded by node-2 to node-1` under it.
The leader believes a node forwarded the call only when that node's TLS
certificate proves it, so a client can't hide a call by claiming it was
forwarded. In a plaintext development cluster nothing proves it, and both nodes
record the call. Each node keeps its own log, so a forwarded call's record is
only on the node that was leader at the time: while that node is down,
`relish audit --cluster` can't show it. Its `SOURCE` and `forwarded_from` are
what the forwarding node said, while the principal and token name come from the
token the leader checked itself.

When the apps span namespaces, each name keeps its own: `api@payments,
web@team-a`. The table shows eight names and then a count (`+17 more`), and
`--output json` shows up to twenty. A record never holds more than twenty, so a
manifest that big shows up under every `--app` search: it might have touched
the one you're after, and a search that hides a possible match is no use after
an incident.

What's recorded:

| Area | Actions |
|------|---------|
| Workloads | `app.applied`, `app.stopped`, `app.deleted`, `app.exec`, `app.exec_session_started`, `app.exec_session_ended`, `app.port_forward` (one per tunnelled connection, with its instance and port), `deploy.rolled_back`, `deploy.cancelled`, `snapshot.created`, `snapshot.restored`, `snapshot.deleted` |
| Jobs and builds | `job.submitted`, `job.replayed`, `job.schedule_disabled`, `batch.submitted`, `array.submitted`, `batch.cancelled`, `build.submitted` |
| The cluster | `upgrade.started`, `upgrade.aborted` (and `applied`, `resumed`, `rolled_back`, `cluster_rolled_back`), `node.decommissioned`, `node.cordoned`, `node.uncordoned`, `node.drain_started`, `council.elect`, `os.staged`, `os.rollout_started` (and `rollout_resumed`, `rollout_aborted`), `os.boot_logs_set`, `perimeter.admitted`, `logs.exported`, `standby.volume_sent`, `test_lease.created`, `test_lease.released`, `test_lease.retired` |
| Policies | `policy.denied`, `policy.deleted`; an apply that writes a policy is `app.applied` with the policy names under `policies` |
| Trust | `token.created`, `token.revoked`, `token.rotated`, `token.expired_swept`, `join_token.created`, `join_token.revoked`, `secret.rotated`, `secret.rotation_finalised`, `secret.namespace_key_created`, `ca.rotation_prepared`, `ca.rotation_begun`, `ca.rotation_finalised`, `identity.signed` |
| Chaos | `fault.injected`, `fault.cleared`, `fault.cleared-by-service`, `fault.cleared-all-workload`, `fault.cleared-in-scope`, `fault.expired` |

The cluster's own actions (a fault expiring, an expired token being swept)
are recorded as `system`.

A one-shot `relish exec -o json` is one `app.exec` record. A session (`relish
exec` at a terminal) is two, written by the node the command runs on:
`app.exec_session_started` when the command starts and
`app.exec_session_ended` when it's over. Both name the `instance`, the
`command` (as a JSON list) and whether it had a terminal (`tty`); the end adds
the `outcome` (`exited with code 0`, `client disconnected`, `idle for 30
minutes`, `token revoked or expired`), the `exit_code` and how long it lasted
(`duration_seconds`). What went through the session, typed or printed, is never
recorded.

Every record's `principal_kind` says what kind of principal acted, and the
table's `KIND` column shows it:

| Kind | Who |
|------|-----|
| `human` | a person's token, a browser session, or the first caller before any token exists |
| `agent` | an agent's token (`relish token create --agent`) |
| `workload` | a workload's identity token |
| `system` | the nodes' own service principal, and the cluster's background work: expiry, sweeps and the lease and proposal reapers |
| `policy` | a guardrail policy that approved a proposal |
| `unknown` | a refused request with no valid token, and a summary of refusals from many sources |

It comes from the credential the node checked, never from a token's name,
which anyone can choose. Like an agent token's own label, it tells you who
acted, not what they were allowed to do. `--principal-kind agent` lists
everything agents did.

A proposal's apply writes the same records as the direct command would:
`app.applied`, `app.stopped` or `app.deleted` for each app it changed, named
by what happened to the app. They're attributed to whoever approved it (a
person, or `policy:<name>` as `policy`), and they also carry the proposal's
facts: `proposal`, `kind`, `author`, `author_kind`, `reason` and
`approved_by`. An undo writes them too, with `undo` set. An approved
`clear_fault` proposal writes `fault.cleared` with the same facts. So "which
agent made this change, and why" has its answer in the change's own record, and
`--proposal 17` finds the proposal's records and every app record it wrote.
The table shows it on a line of its own, with the reason marked as the
author's words, which nothing has checked:

```text
TIME (UTC)            NODE          WHO               KIND      ACTION                      TARGET                    SOURCE
2026-11-09 14:02:11   node-1        bob               human     app.applied                 web@shop                  10.0.0.9:51000
    proposal 17 by holmes (agent). Its reason (its own words, unverified): p99 over the SLO
```

Refused requests are recorded too, as `api.refused`, for every route in the
table above: a missing or unknown token, a role or `[permission]` block that
doesn't allow the call, or a scoped token reaching another namespace. The
record names the principal (or `anonymous` when there was no valid token),
the source address, the route, the app and namespace when they're known, and
a `reason`: `unauthenticated`, `forbidden` or `scope`. It never holds the
token or the request body.

```sh
relish audit --cluster --action api.refused --since 1h
```

A refused request costs the caller nothing, so a script with a wrong token
could make thousands a second and push every real record out of the bounded
log. To stop that, a node records at most five refusals a minute from one
address and principal, and at most 100 a minute in all. It counts the rest,
and when the minute is over it writes one `api.refusals_suppressed` record
saying how many it suppressed and from whom. A node tracks at most 256
sources at once; refusals from further sources are counted together, as
`*` from "other sources".

The log lives in `audit/` under `[storage] data`, as JSON Lines, one record
per line. A node writes and syncs the record before it answers the request,
so a record you saw acknowledged survives a crash or restart. If the write
fails (a full or broken disk), the node logs it on stderr, counts it, and
still carries out your action: an operator must be able to stop the app
that's filling the disk. `relish audit` then warns that the node has lost
records since it started.

The log is bounded: 64 MiB per node by default, set with
`[storage] audit_max_bytes` (at least 64 KiB). It's kept in eight segments,
and when it reaches the bound the oldest segment is deleted, so you keep the
most recent history. At a few hundred bytes a record, 64 MiB holds a couple
of hundred thousand actions. The log counts toward the node's disk pressure
alongside job data (see [Operations](12_operations.md)).

Each node logs the requests it served. A request that a node forwards to the
leader (an apply on a follower, say) appears twice: on the node you asked,
with your address, and on the leader, with the forwarding node's address as
the source. `--cluster` asks every live node under your own token and merges
the answers by time; a node that doesn't answer is named on stderr, and its
records are missing until it does. There's no central copy yet, so a node you
decommission takes its log with it: read it first if you need it.

Reading the log needs an Admin token that isn't scoped to some apps or
namespaces, and that a `[permission]` block, if it has one, grants `admin`
with `apps = ["*"]` and no `namespaces`. The cluster's internal service token
can't read it. `relish events` still shows audit records as they happen,
alongside deploys and health, but its memory holds only the newest 1024
events, so use `relish audit` to look back.

## Secrets

Secrets live in your config, encrypted to the cluster's age public key. Only
`env` values take them, in apps and jobs:

```toml
[app.api]
image = "ghcr.io/example/api:1.4.2"
env = { DB_PASSWORD = "ENC[AGE:YWdlLWVuY3J5cHRpb24...]" }
```

Encrypt a value with the cluster's public key. `relish secret pubkey` asks the
cluster for its current key, using the same endpoint, token and CA as every
other command, so it works straight after `relish setup --quickstart`. Give it
the directory `relish init` wrote to read the key from disk instead, with no
cluster running:

```sh
relish secret pubkey                  # ask the cluster
relish secret pubkey cluster          # offline, from `relish init` output
relish secret encrypt --pubkey "$(relish secret pubkey)" --value-file db-password.txt
printf %s "$DB_PASSWORD" | relish secret encrypt --pubkey "$(relish secret pubkey)"
```

`secret encrypt` reads the value from `--value-file`, or from standard input
when you give it neither a file nor a value. At a terminal it asks for the
value without echoing it. One trailing newline is dropped, so a file written
by an editor or `echo` works. A value can also go on the command line
(`relish secret encrypt --pubkey KEY VALUE`), but other users on the
machine can see it in the process list while the command runs, and your shell
history keeps it, so keep that form for values that aren't secret.

`examples/phase-1/container-secrets.toml` is a job that reads an encrypted
value and prints its length, never the value; its header has the commands.

Encryption is local: `secret encrypt` never contacts the cluster. The node
that starts the instance decrypts the value into its environment. If it can't
decrypt, it refuses to start the instance rather than pass the ciphertext
through. On the node, the plaintext goes only into files that root (or, for
rootless runc, the user running Bun) alone can read, and the container spec
that carries it is deleted when the instance stops. The runtime's record of a
stopped instance keeps the names of its environment variables, never their
values.

A sidecar inherits its app's whole `env`, so every sidecar sees the app's
decrypted secrets, and each `PROVIDER[...]` reference in it is fetched again
for each sidecar as it starts. A third-party proxy image you run as a
sidecar can read the app's database password. Sidecars get the app's
mounts too, so a file is no hiding place either. If a sidecar shouldn't
hold a secret, run it as an app of its own.

To rotate the key: `relish secret rotate` makes a new keypair and prints its
public key, while the old one keeps decrypting. Re-encrypt your values with the
new key, re-apply, then run `relish secret rotate --finalize`. It refuses, and
names the offenders, while any stored secret still needs the old key. Plain
`secret pubkey` follows the rotation; the offline form reads the file from
`init`, which still holds the original key. Either step works through any
node: a node that isn't the council leader passes it on to the leader, which
checks your token again and makes the change.

Finalising retires every old key. Nothing else is sealed to them: the root CA
backup is sealed to you, not to a cluster key (see "The root CA backup").

A fresh cluster has fresh keys, so its nodes can't open the old cluster's
values. `relish cluster export --seal-to` carries them across sealed to a key
you make with `relish secret keygen`, and `relish cluster import --key` seals
each one to the new cluster's key (see "Carrying your configuration to a
fresh cluster" in `operations`).

### A key per namespace

By default every namespace shares the cluster key, so a value encrypted for
one namespace decrypts in any other: anyone who can deploy to namespace B and
has a copy of namespace A's ciphertext can read it. Give a namespace its own
key to stop that:

```toml
[namespace.team-a]
secret_key = true
```

After you apply it, the leader creates team-a's key within a few seconds and
re-seals every encrypted value team-a's apps already have, in the same step,
so they keep starting. Each of those apps rolls once, because its stored
spec changed. From then on:

- team-a's values decrypt only with team-a's key. A value encrypted to the
  cluster key, or to another namespace's key, no longer decrypts in team-a,
  and the instance refuses to start.
- other namespaces can't decrypt team-a's values.

Re-encrypt the values in your own config (or GitOps repo) with the new key,
or the next apply puts the old cluster-sealed values back and those apps stop
starting:

```sh
relish secret pubkey --namespace team-a
relish secret encrypt --pubkey "$(relish secret pubkey --namespace team-a)" --value-file db-password.txt
```

The leader creates the namespace's key within a few seconds of the
namespace's commit. Until it has, `relish secret pubkey --namespace team-a`
waits for it, whichever node it asks and through a leader election, for up
to 15 seconds, and then fails with "namespace team-a's
secret key isn't ready yet; retry" and a non-zero exit, so a script never
gets an empty key. `relish secret encrypt` refuses an empty or malformed
`--pubkey` too. In a script, stop on the first failure (`set -e`), so a
value never gets sealed to nothing.

The re-seal covers apps only. Encrypt a job's values in an opted-in
namespace with the namespace key from the start.

Rotate and finalise a namespace's key the same way as the cluster key, with
`--namespace`. It doesn't touch the cluster key or any other namespace's:

```sh
relish secret rotate --namespace team-a
relish secret rotate --finalize --namespace team-a
```

Only an Admin token with no scope can rotate a namespace's key, even one
scoped to that namespace can't. Rotating a namespace that hasn't set
`secret_key = true` fails; opt in first. Turning `secret_key` off again
doesn't remove the key, and its values keep needing it.

What this doesn't do:

- **It doesn't protect against a compromised node.** Until the master key is
  split (F03b), every node holds the master key, and the master key unwraps
  every namespace's key. The boundary is between tenants' tokens and
  workloads, not between a tenant and someone with root on a node.
- **It doesn't recall old copies.** A value encrypted to the cluster key still
  decrypts in every namespace that hasn't opted in. If team-a's ciphertext
  might have leaked, change the secret itself, or rotate and finalise the
  cluster key.

The leader records `secret.namespace_key_created` (with how many values it
re-sealed, never the values), and every rotation or finalise records
`secret.rotated` or `secret.rotation_finalised` with the namespace in its
details. See them with `relish events`.

### Secrets from a provider

If your secrets already live in Vault, AWS Secrets Manager or something of
your own, you don't have to copy them into your config. An app's env value
can name a provider and a path instead, and the node asks the provider for
the secret each time an instance launches:

```toml
[app.api]
image = "ghcr.io/example/api:1.4.2"
env = { DB_PASSWORD = "PROVIDER[vault:secret/db#password]" }
```

`vault` is the provider's name, and everything after the first `:` is the path
it's asked for. What the path means is up to the provider. A value that starts
with `PROVIDER[` but doesn't parse is refused at apply. Jobs can't use
providers yet: a job with one is refused at apply too.

Only a reference written in the config is one. An encrypted secret whose
value happens to start with `PROVIDER[` reaches the workload as it is, and no
provider is asked for it: the node can't read an encrypted value when you
apply it, so it never treats one as a reference.

A provider is a binary on the node, named in `node.toml`. Nothing else runs:
the table is the allowlist.

```toml
[secret_providers.vault]
binary = "/usr/local/bin/reliaburger-vault"
timeout_secs = 5
max_output_bytes = 65536
env = { VAULT_ADDR = "https://vault.internal:8200" }
```

`binary` must be an absolute path. `timeout_secs` (default 5, at most 60) and
`max_output_bytes` (default 64 KiB, at most 1 MiB) bound each call. The
provider runs as Bun's user, in `/`, in its own process group, with only a
default `PATH` and the `env` you give it. Bun's own environment isn't passed
on.

The protocol is the one git and Docker credential helpers use. Bun writes one
JSON object to the provider's stdin, on one line ending in a newline, and
closes it. Read up to the newline rather than waiting for end-of-file:

```json
{"version":1,"provider":"vault","path":"secret/db#password","namespace":"default","app":"api","instance":"default__api-0","variable":"DB_PASSWORD"}
```

The provider writes one object to stdout and exits 0:

```json
{"version":1,"value":"the secret"}
```

or, when it won't give the secret, an `error` instead of the `value`, with any
exit status:

```json
{"version":1,"error":"permission denied for default/api"}
```

The namespace and app are there so the provider can decide who may read what.
Bun ignores the provider's stderr, and never logs a value. The answer is
complete when the provider exits: Bun reads for at most a tenth of a second
after that, so don't leave a child behind that writes later.

A node advertises the providers it runs, and the scheduler only places an app
that names a provider on a node that has it. If no node does, the app stays
unplaced, and `relish wtf` says no node can run it.

It fails closed. When the provider is missing, slow, killed, writes too much,
exits unsuccessfully or answers with anything but the protocol, the instance
doesn't start, and `relish apps NAME` and `relish wtf` give the reason:

```text
cannot resolve secret DB_PASSWORD: secret provider "vault" did not answer within 5s and was killed
```

A timeout kills the provider's whole process group. Only the apps that name
that provider are affected; everything else on the node keeps starting.

A provider that's down only briefly doesn't fail the launch. When it can't be
run, times out or exits without an answer, the node asks it twice more, a
quarter of a second and then half a second later, before it gives up. That
covers a restart as well as a deploy. A provider that answers with an `error`
has said no, so it isn't asked again. In a cluster, the node then tries a
failed deploy again with its usual backoff (5 seconds, doubling up to 5
minutes), so a provider that comes back is picked up. A restart that still
fails leaves that instance failed, with the reason, rather than spending its
restart budget on the same failure.

The node keeps only the reference. The secret goes into the container's
environment, the same way a decrypted `ENC[AGE:...]` value does, and every
restart asks the provider again, so a secret you rotate at the source reaches
the next restart without a redeploy.

A Bun restart or self-upgrade isn't an instance restart. Bun adopts an app
that uses a provider, and its sidecars, like any other running workload: they
keep running with the values they started with, and the provider isn't asked.
(Up to 0.3.2, Bun killed and restarted them instead, #2334.)

## The root CA backup

The root CA is offline. Its private key exists in one place: a backup that
`relish init` writes for you, sealed to a passphrase or to your own age key.
No node keeps it, the council never sees it, and nothing on the cluster can
open it. You need it only to rotate an intermediate CA (below), and to bring
back a cluster that lost every machine: `relish council recovery-identity`
signs, on your own machine, the one-off identity that lets the first new
machine recover the council (`operations`, "Restoring onto a clean
machine").

`relish init` won't finish without somewhere to put it:

```sh
relish init /etc/reliaburger --cluster-name prod \
    --root-backup /media/usb/prod-root-backup.age
```

At a terminal it asks for a passphrase twice (at least 12 characters), and if
you leave out `--root-backup` it asks where the backup goes. Without a
terminal, as in a script or cloud-init, it refuses unless you pass
`--root-backup` and either `--passphrase-file PATH` (the first line of the
file) or `--recipient age1...` (your age public key). It never picks a file
for you, because the default would be on the node.

The backup holds the root's private key and certificate, with the cluster,
trust domain, fingerprint and expiry, in an ASCII-armoured age file. It's
created owner-only and never overwrites a file. `relish init` opens it again
with the passphrase before it reports success; a backup sealed to a recipient
it can't open, so it checks that the file is an age file sealed to one. If the
backup can't be written, init writes nothing else: there's no cluster without
its root. Move the backup off the node, and keep the passphrase or identity
that opens it somewhere else.

The setups that run on your own machine never ask anything, so an agent or a
script can run them. `relish setup --ssh`, `relish cluster create --bare-metal`
and the laptop quickstart (`relish setup --quickstart`, which `install.sh
--laptop` runs) write the backup on that machine, sealed to a fresh age
identity saved in a separate directory, `~/.reliaburger/root-backup-keys/`.
They print both paths: move both offline, apart from each other. No node and
no RBSEED stick ever gets either. On a laptop cluster the root is offline only
in name, because your laptop is both you and the cluster's nodes; that's fine
for a development cluster, and it's why the output says so. `relish local
destroy` removes a laptop cluster's identity along with the cluster.

To change what a backup is sealed to, re-seal it. `relish ca backup` reads
only the backup you give it:

```sh
relish ca backup --from prod-root-backup.age --out prod-root-backup-2.age
relish ca backup --from root-ca-backup.age --identity root-0123.age-identity \
    --out prod-root-backup.age --recipient age1...
```

It asks for the old passphrase (or takes `--passphrase-file` or `--identity`),
then a new passphrase twice (or `--new-passphrase-file`, or `--recipient`),
checks the new copy opens, and never overwrites a file.

Check a backup at any time, with no cluster running:

```sh
relish ca verify prod-root-backup.age --fingerprint sha256:...
relish ca verify prod-root-backup.age --fingerprint sha256:... --identity ~/.age/operator.key
```

`--fingerprint` is the root CA fingerprint `relish init` printed and every
joiner pinned. `verify` refuses a backup whose key doesn't match its
certificate, whose root has expired, whose recorded fingerprint isn't its
certificate's, or that belongs to another cluster. A wrong passphrase or
identity doesn't open it at all. Since the file is a standard age file, the
`age` tool opens it too, and inside is JSON with the certificate and key in
PEM.

## Rotating an intermediate CA

The root signs three intermediates: the Node CA (node-to-node mTLS), the
Workload CA (workload identities) and the Ingress CA (`tls = "cluster"`
routes). Replace one with:

```sh
relish ca rotate --role node --root-backup prod-root-backup.age
relish ca rotate --role workload --root-backup prod-root-backup.age --identity ~/.age/operator.key
```

The cluster makes the new key and sends a certificate signing request.
`relish` opens your backup on your machine (asking for its passphrase, or
using `--passphrase-file` or `--identity`), checks it's the root your cluster
trusts, signs the request and sends back only the certificate. The root's key
never leaves your machine, and the new CA's key never leaves the cluster. Run
it against the council leader, with an Admin token that isn't scoped to a
namespace; a follower answers with the leader's name.

From then on both CAs are trusted and new certificates come from the new one:

- **Node:** every node installs the new trust set within seconds and tells the
  leader. Once all have, the nodes renew onto the new CA one at a time, in
  node-name order, without restarting anything. A node that doesn't move holds
  the next one up for a minute at most.
- **Workload:** workloads renew their identity every half hour, so they move
  within the hour.
- **Ingress:** each node re-mints its routes' certificates from the new CA
  within a few seconds.

When the old CA has nothing left to do, retire it:

```sh
relish ca rotate --role node --finalize
```

For the Node CA that's refused until every node has acknowledged the new
trust set and has shown the leader its certificate from the new CA, and the
refusal names the nodes still waiting. A node does both on its own within
seconds of renewing. Decommission a node that's gone for good, or it holds the
rotation up. For the Workload and Ingress CAs, finalise waits until every
certificate the old CA could have signed has expired: an hour for workloads,
90 days for ingress. One rotation per CA at a time: finalise before starting
another. Running `rotate` again before it begins (say, after a typo in the
passphrase) is fine; the cluster replaces the earlier request. Each step is
an audit event (`ca.rotation_prepared`, `ca.rotation_begun`,
`ca.rotation_finalised`) in `relish audit` (see Audit log, above).

Rotating the root itself isn't supported yet.

## Workload identity

Every app instance on a cluster gets a SPIFFE identity,
`spiffe://CLUSTER/ns/NAMESPACE/app/NAME`, and its credentials appear read-only in
`/run/reliaburger/identity/`: `cert.pem`, `key.pem`, `ca.pem`, `bundle.pem`,
`token`, an OIDC JWT, and `api-token`, a second JWT for the Reliaburger API
alone. Use the certificate for mTLS between your services. Job tasks don't
get an identity yet, and a standalone node issues none.
`ca.pem` is a bundle: every Workload CA the cluster trusts, then the root.
Usually that's one of each, but while a Workload CA rotation is in progress it
holds the old CA and the new one, so verify peers against the whole file, not
just its first certificate.
`token` carries the audience `spiffe://CLUSTER`, and it's the one to hand to
your services and to cloud workload identity federation. The API refuses it.
`api-token` carries the audience `reliaburger-api:CLUSTER`, and it works as a
bearer token against the Reliaburger API, as a read-only credential confined
to the workload's own app and namespace. Keep it inside the workload: a party
you hand `token` to can't log in to the API with it. With `api-token`
a workload can read its own status, logs, metrics, snapshots, batches and
builds. The cluster-wide lists filter themselves to that app: `/v1/resolve`
shows only its own service, `/v1/routes` only its own ingress routes, and
`/v1/fault` only the faults on it. The routes that span every tenant refuse it
outright: events, `/v1/logs/sql`, the raw metric store and
`/v1/fault?cluster=true`, which also lists node faults.

### Rotating the workload signing key

One Ed25519 key signs every workload's JWT. Anything outside the cluster
that checks those tokens, such as a cloud provider's workload identity
federation, fetches the public key from `/v1/identity/jwks`. To replace the
key, say on a schedule or after a node was compromised:

```sh
relish identity rotate-signing-key
```

```
Workload identity tokens are now signed with key 3f9a12bc77de0a41.
Key 8c21e0f4a9b35d07 keeps verifying until 2026-11-06 14:15:00 UTC; workloads pick up new tokens on their next refresh.
```

From then on, new tokens carry the new key's `kid`. Tokens signed with the old
key keep verifying for 75 minutes: their one-hour lifetime, five minutes of
clock skew and ten minutes for a workload whose refresh runs late. During
that window `/v1/identity/jwks` lists both keys, so an outside verifier that
caches the JWKS sees the new key before any token needs it. Nothing restarts.
Each node picks up the rotation within five seconds, and workloads get new
tokens on their usual refresh. Once the window ends, the leader's hourly
sweep retires the old key, and its tokens are refused everywhere.

It needs an Admin token with no scope and the cluster-wide `admin`
permission, and it runs on the council leader. A follower answers 421 and
changes nothing. The rotation is audited as `identity.signing_key_rotated`
(with both key ids), and the retirement as `identity.signing_key_retired`.

Rotating the signing key doesn't help if the master key leaked too: the
master key unwraps the new key just as it unwrapped the old one. See "If the
master key leaks" below.

## Signed images

Trust policy is node config. With it on, the scheduler refuses unsigned images
from the cluster's own registry, and a node that can't read the cluster's
trust state refuses the deploy rather than guess:

```toml
[images.trust_policy]
require_signatures = true
keys = []                 # extra trusted ECDSA P-256 public keys, base64
```

**A node without a council seat doesn't keep to this yet**, and nor does one that
is behind: it can run an unsigned image from the cluster's registry. Until it's
fixed, set `upstream_default.allow = false` on every node, with rules that don't
match your own images. Every outside image then needs a rule too, and nodes
without a seat refuse your own images
([#3499](https://github.com/reliaburger/reliaburger/issues/3499)).

Images that `relish build` pushes are signed by the cluster's build signer,
which the policy trusts without a key. Signatures on images from external
registries and the pull-through cache aren't checked yet, but every apply binds
their tags to digests
([Tags bind to digests at apply](11_images-and-volumes.md#tags-bind-to-digests-at-apply)),
so what you applied is what runs on every node.

For images you build elsewhere and push to the registry, sign them with your
own key. Make one, and put the public key it prints in every node's `keys`:

```bash
relish sign keygen --out ci-signing.pem   # private key, mode 0600; keep it secret
```

Then sign each image you push, by tag, pinned reference or digest:

```bash
relish sign myapp:v1 --key ci-signing.pem
```

`relish sign` looks the tag up in the registry and signs the manifest digest it
points at, on your machine; only the signature and public key reach the
cluster, and signing needs an unscoped Admin token. Re-pushing the tag with new
content leaves the new digest unsigned, so sign again after every push. The
agent warns if its own `keys` doesn't list your key yet, since deploys there
will refuse the image until it does.

Already have key tooling? Any unencrypted PKCS#8 P-256 key works, and this
prints its public key in the form `keys` wants:

```bash
openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -out ci-signing.pem
openssl pkey -in ci-signing.pem -pubout -outform DER | tail -c 65 | base64
```

### Images from other registries

Images from outside the cluster's registry (Docker Hub, GHCR, your own
registry) follow `[[images.trust_policy.upstream]]` rules, also in each node's
`node.toml`:

```toml
[[images.trust_policy.upstream]]
match = "docker.io/library/*"      # Docker Hub's official images

[[images.trust_policy.upstream]]
match = "ghcr.io/acme/*"

[images.trust_policy.upstream_default]
allow = false                      # refuse anything no rule matches
```

`match` names a repository with its registry, `docker.io/library/nginx`, or a
prefix ending in `*`. Write Docker Hub shorthand out in full: `nginx` is
`docker.io/library/nginx`, and `acme/web` is `docker.io/acme/web`. When several
rules match, the most specific wins: an exact name beats any prefix, and a
longer prefix beats a shorter one. Tags and digests don't take part, so
`nginx:1.27` and `nginx@sha256:…` both match `docker.io/library/*`.

With no rules, or with `upstream_default.allow = true` (the default), every
upstream image is allowed, as before. With `allow = false` the rules are an
allow-list: an image that matches none is refused, by name, when you apply it
(HTTP 403, or an error in the apply's stream on a cluster) and again by Bun
before every deploy. The cluster's own images, and anything else Pickle holds,
answer to `require_signatures` instead. Pinning an image by digest doesn't
exempt it.

A rule can also require a cosign signature (see "Cosign signatures" below).
Keep the rules the same on every node. A node with stricter rules refuses to
deploy what the leader admitted, and the rules only apply where the runtime
pulls images (not under the process runtime). On a single node without a
cluster, the apply is the check.

### Cosign signatures

`relish sign` signatures aren't cosign signatures. They sign the digest
string, not cosign's payload, and they live in the cluster's registry
catalogue rather than in a `.sig` tag, so `cosign verify` can't check them and
Reliaburger doesn't read them as cosign.

For images outside the cluster's registry, Reliaburger reads key-based cosign
signatures in cosign's classic layout: the `sha256-<hex>.sig` tag beside the
image, made by `cosign sign --key` with an ECDSA P-256 key (cosign's default).
A signature counts when it verifies under a trusted `cosign.pub` and names the
exact digest being deployed. With the pull-through cache on, the `.sig` image
is cached beside the image, so each signature is fetched from upstream once.

cosign 3 writes the newer Sigstore bundle by default, which Reliaburger doesn't
read yet. Ask for the classic layout when you sign:

```bash
cosign sign --key cosign.key --new-bundle-format=false ghcr.io/acme/web@sha256:…
```

Keyless signatures (a Fulcio certificate, as Chainguard and distroless images
carry) aren't checked: there's no key to trust.

Turn the check on per upstream rule, with the public keys you trust (the
contents of `cosign.pub`; the key below is an example, so use your own):

```toml
[[images.trust_policy.upstream]]
match = "ghcr.io/acme/*"
require_signatures = true
cosign_keys = ["""
-----BEGIN PUBLIC KEY-----
MFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAEM2FSvMifnaVs8ixlQa4A/6G/czA9
mQg4Lf8nqtraD+h85AjbewyGb4rteSrJkIgw1nYFr5kFzOYXzD8zUz4LBg==
-----END PUBLIC KEY-----
"""]
```

Bun checks the signature before every deploy of an image that rule matches,
over the digest the apply bound it to, and refuses the deploy, naming the
image, when no signature verifies under one of `cosign_keys`, when the `.sig`
tag is missing, or when the image isn't bound to a digest. A rule with
`require_signatures` and no keys, or keys without `require_signatures`, stops
the node at startup. The check needs the runtime to pull images, like the rest
of the upstream rules, and allows 60 seconds to fetch and verify a signature.

## Between nodes

`relish init` generates the root, node, workload and ingress CAs. Node
certificates last a year and cluster-issued ingress certificates 90 days. Nodes
renew their certificates at the midpoint of their validity without restarting
(a development cluster can shorten both lifetimes for soak testing, see
`[security] leaf_lifetime_override_secs` in the reference). A node's API and
registry listeners close a connection, after letting in-flight requests finish,
before the certificate its client presented expires, so a peer reconnects with
its renewed certificate even over a connection that never goes idle. A
new node joins with a single-use token and a certificate signing request, so
its private key never leaves it. Every node needs the cluster's master key
(`*-master.key` from `init`): it unwraps the CA keys and the secret keys, and
seals council backups and volume archives. Keep it safe and backed up.

### If the master key leaks

There's no way to change the master key yet, nor the cluster's own service
token, which is derived from it, nor the key that signs workload identity
tokens. Whoever has a copy can sign gossip every node accepts, call node APIs
as the cluster, and unwrap the CA and secret keys, for as long as the cluster
runs. So if a node's disk, a copy of a node, or root on any node may have
exposed `master.key`, build a new cluster rather than rotating what you can:

1. Create it: `relish init` on fresh or reinstalled machines, or
   `relish machines claim --create` for appliances. It gets its own master
   key and CAs.
2. Encrypt your secrets again with `relish secret encrypt`, using the new
   cluster's key from `relish secret pubkey`. The old ciphertexts still open
   with the leaked key.
3. Apply your configs to the new cluster and move traffic to it.
4. Shut down every node of the old cluster and wipe its disks.

The plan for rotating the master key in place is in the security design doc
([`docs/design/security-sesame.md` §5.12](https://github.com/reliaburger/reliaburger/blob/main/docs/design/security-sesame.md),
[#709](https://github.com/reliaburger/reliaburger/issues/709)).

### Cluster build signing authority

Cluster build signers receive code-signing certificates valid for at most five
years, bounded by the Workload CA's expiry. The build runner renews cached
signers before expiry. Workload mTLS certificates continue to last one hour.

An image signature is checked against its certificate chain at deployment time.
The leaf, every intermediate and the trusted root must be currently valid; expiry
or revocation of an authority can shorten the signature's usable lifetime.
Renewing a signer does not extend signatures already attached to images. Re-sign
retained images before their chain expires, and after retiring or revoking their
signing authority. Images signed under the previous one-hour certificate policy
also need re-signing. The signature timestamp does not extend certificate validity.
