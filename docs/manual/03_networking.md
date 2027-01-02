# Networking and ingress

## Service discovery

Every app with a `port` gets a stable virtual IP (VIP). The eBPF connect hook
in each node's kernel turns a TCP connection to that VIP into a connection to
a healthy backend, wherever it runs. Services are TCP-only. The hook rewrites
`connect()` calls, so UDP sent with `sendto()` to a VIP never reaches a
backend, and published host ports are DNAT'd for TCP alone.

Apps that open IPv6 sockets and reach IPv4 addresses through them (Java and
.NET do by default) work too: the hook also rewrites a VIP written as
`::ffff:127.128.x.y`. Before 0.3.4 it didn't, and those apps needed
`-Djava.net.preferIPv4Stack=true` or `DOTNET_SYSTEM_NET_DISABLEIPV6=1`.

```sh
relish resolve web                    # VIP and healthy backends for an app
relish resolve web --namespace shop   # needed when two namespaces both run a web
```

With rootful runc on Linux you can also enable the `.internal` DNS zone, and
containers dial `web.internal` directly. DNS needs the eBPF data path, since
it answers with the VIP:

```toml
[dns]
enabled = true            # binds the runc gateway address, port 53
# upstream = "10.0.0.2:53"  # optional; default: the host's resolvers

[ebpf]
enabled = true            # VIP -> healthy backend in the connect hook
```

A short name like `redis.internal` resolves in the caller's own namespace;
`redis.shop.internal` names another. Containers also get a Kubernetes-style
search list, so plain `redis:6379` and `redis.shop:6379` work as they would in
a pod. Bun refuses combinations it can't serve truthfully: rootless runc and
ProcessGrill don't get `.internal`.

Names outside `.internal` go to the host's own resolvers: Bun reads the
`nameserver` lines of `/etc/resolv.conf` at start and tries them in order, so
split-horizon and corporate DNS keep working and nothing leaks to a public
resolver. Set `upstream` to send them somewhere else. If DNS is on and there's
no usable resolver (no `nameserver` lines, or only Bun's own address), Bun
refuses to start and names `[dns] upstream`.

Bun forwards at most 64 external lookups at once per node, and one container
(one source address) can hold at most 16 of them; past that it gets SERVFAIL
straight away. A resolver that didn't answer is tried after the others for
10 seconds. Positive answers are cached for their TTL, at most 30 seconds, so
a changed external record can take that long to reach containers.

### When a connection is turned away

A connection to a VIP fails in one of two ways, and the error says which:

- `ECONNREFUSED` (connection refused): the service has no healthy instance
  this node routes to yet. It's what a new service answers a TCP connection
  until its first replica passes its health check and the cluster's routing
  reaches this node, a few seconds later, and what a stopped service
  answers. Retry it, as for a port with nothing listening.
- `EPERM` (operation not permitted): something refused it on purpose. The
  caller is in another namespace without an `allow_from` (see
  [who may connect](#who-may-connect)), a Smoker fault drops or partitions it,
  or this node has lost the leader (below).

Two cases answer `EPERM` although nothing forbids them. A UDP `connect()` to
a service with no instance yet is denied rather than refused: a refused UDP
socket would still connect, and every datagram sent on it would be lost
without an error. And a port of a VIP that no service declares is denied to
every workload, its own namespace's included, because with no service there
nothing says whose it is; refusing it would tell another namespace which
port its service uses.

Before 0.3.5 the first case answered `EPERM` too, so a client started
alongside a new service logged "Operation not permitted" for a few seconds
until the service's first replica was routable. `relish apply --wait` now
returns only once every node routes to every replica of a service it applied
(see [waiting until it runs](01_deploy-an-app.md#waiting-until-it-runs)).

### When the council has no leader

Each node routes to instances on other nodes only while the council leader
keeps answering it. If no leader answers for 60 seconds (the council lost its
quorum, or this node is cut off from it), the node stops routing to other
nodes until one answers again. The reason is safety: once the leader can't
hear from a node, it may let another node reuse an address that node still
routes to, and a call landing on whatever got that address is worse than a
call that fails.

What keeps working:

- calls that an instance on the same node can serve, through the VIP, DNS
  and the ingress;
- connections that were already open.

What stops after 60 seconds:

- a call whose only instances run on other nodes: `connect()` fails with
  `EPERM` (permission denied);
- an ingress route with no instance on the node the request reached: it
  answers 503.

Two things stay stuck for the whole outage. A Bun restarted during it routes
nothing, local instances included, until a leader answers. And an instance
that crashes can't restart, because releasing its old address needs the
leader. Everything comes back on the leader's first answer.

An app with an instance on every node (enough replicas, spread out) rides out
a council outage untouched. `relish wtf` reports the outage as `no-leader` or
`quorum-loss` ([Diagnostics](07_diagnostics.md)).

## Container addresses

On a rootful runc node, each container gets an address from a `/23` of
`10.0.0.0/8` that belongs to that node. Bun picks the `/23` the first time
it starts containers, from a hash of the hostname, passing over any that
overlaps a network the host is on, and keeps it in
`<data_dir>/instances/runc/bundles/.network-leases.json`. Renaming the host later doesn't
move it, so running containers stay under Bun's control. Container
addresses never leave their node: traffic out of it is masqueraded to the
node's own address.

To move a node to another `/23`, stop its workloads first, then delete
`.network-leases.json`; Bun picks again on its next start.

## Who may connect

Apps in the same namespace can reach each other; other namespaces can't. That
holds for every address a workload has, not just its VIP: a backend's
container address (any port), and a published host port on any node, which is
what `relish resolve` prints. Those host ports are for traffic inside the
cluster: on a node running the perimeter, they answer cluster members and the
node's own containers only, so `curl node:port` from a laptop outside the
cluster times out. Reach an app from outside through [ingress](#ingress). Open
a specific cross-namespace path with
`allow_from`, naming apps as `namespace/app`:

```toml
[app.db]
namespace = "storage"
image = "postgres:17"
port = 5432

[app.db.firewall]
allow_from = ["shop/api"]
```

`allow_from` only opens cross-namespace paths; it doesn't restrict callers in
the same namespace. One grant covers the VIP and the real addresses alike.
A source can be a job as well as an app: `allow_from = ["reports/nightly"]`
admits every task of the `nightly` job in `reports`, including tasks that
haven't started yet.

The caller's node enforces `allow_from`, wherever the target runs: the leader
sends every service's list to every node with the service catalogue, which
each node fetches every two seconds. A changed list doesn't take effect
everywhere at once, in either direction. Until it does, a caller you've just
added is still refused and one you've just removed can still connect:

- on nodes that don't run the target, a couple of seconds after
  `relish apply` (1 to 4 s on a three-node Lima cluster);
- on a node that runs the target, a removed caller is refused once the
  catalogue arrives, as on the other nodes, but an added caller waits until
  the rolled-out instance has started and registered: up to about 9 s on
  Lima, and up to about 45 s on a Wyse 3040, where a rollout is slower.

That node holds two copies of the list, the one in the spec it deployed and
the catalogue's, and while they differ it admits only callers both name. A
catalogue that falls behind can't reopen a caller the node's own spec has
removed, and a catalogue that runs ahead can't add one before the rollout
does. So after widening `allow_from`, wait for `relish apps` to show the
rollout finished before you count on the new caller getting through
everywhere.

The eBPF hooks enforce all of this, so isolation needs `[ebpf]`. `relish init`
turns `[ebpf]` and `[dns]` on when it runs as root on Linux with `runc`
installed, and Bun won't start a rootful runc node whose eBPF data path fails
to load. A node that can't enforce isolation (rootless runc, ProcessGrill,
macOS) refuses `allow_from`, and `relish wtf` warns when a cluster with more
than one namespace has such a node.

What isolation covers:

- containers on rootful runc, and their delegated job tasks;
- `exec` and `script` workloads on the owned process runtime as root, which
  start inside their own workload cgroup. They run as root, so a hostile one
  can leave its cgroup: isolation keeps honest host commands honest, it
  doesn't contain hostile ones;
- traffic between containers on one node that never meets a socket hook (raw
  sockets, a host port reached through DNAT), checked again on the forward
  path by the `reliaburger_isolation` nftables table.

What it doesn't cover: processes outside Reliaburger's cgroups, such as host
daemons, SSH sessions or Bun itself. They can reach any workload, as root on
the node always could. It also doesn't stop somebody who picks a job's or a
namespace's name on purpose so that the firewall takes it for another: see the
known issues of this release.

Egress is open unless an app lists what it may reach. Every entry needs a port:

```toml
[app.api]
image = "ghcr.io/example/api:1.4.2"

[app.api.egress]
allow = ["api.stripe.com:443", "10.0.0.0/8:5432", "[2001:db8::1]:443"]
```

An allowlist always lets the workload reach the node's DNS responder on port
53, over UDP and TCP, so it can resolve the names on its list (and
`.internal` names). Without `[dns]` there's no responder to allow: list your
resolver yourself. An egress allowlist only works on rootful runc with eBPF,
and Bun refuses to deploy an app with one anywhere else rather than run it
unguarded. `allow_franchise` (cross-cluster egress) parses, but `relish apply` refuses it.
An app's [sidecars](01_deploy-an-app.md#sidecars) are held to its allowlist
too, each in its own cgroup, from before the sidecar starts.

The allowlist doesn't apply to service VIPs. When the app calls a service by
its `.internal` name or its VIP, namespace isolation and the service's
`allow_from` decide whether it gets through, as they do for an app with no
allowlist, so you don't list the cluster's own services. The same instances at
their container addresses, or at a node address and published host port, are a
different matter: there the connection meets isolation and then the allowlist,
so an app with an allowlist reaches them only if its list names them. Call
services by name. That's the path the service's own policy covers, and it
keeps working when the instances move to new addresses.

Jobs take the same `[job.NAME.egress]` and `[job.NAME.firewall]` tables (see
[Batch jobs](14_batch-jobs.md)).

Two examples show these on a cluster with rootful runc and eBPF (the
quickstart's VMs have both): `examples/phase-1/container-allow-from.toml` opens
one path from `shop` into `storage` and shows a third namespace refused, and
`examples/phase-1/container-egress.toml` is a job that resolves and reaches the
one host its allowlist names and is refused everywhere else.

## Reaching one instance from your machine

Sometimes you want to talk to one instance yourself: poke an admin page,
point `psql` at a database, curl a service nobody published. Host ports
answer cluster members only, and putting a debug page behind ingress for
five minutes is a lot of ceremony. `relish port-forward` tunnels a local
port to a port of one running instance, over the connection `relish`
already has to the API:

```sh
relish port-forward shop/api 8080:80       # localhost:8080 reaches port 80 of an api instance
relish port-forward storage/db:1 5432      # instance 1 of db, the same port on both ends
relish port-forward shop/api :80           # any free local port; it prints which
```

The target is `<namespace>/<app>[:instance]`. Name the instance by its id
(`shop__api-1`), by its id without the namespace (`api-1`), or by its
ordinal (`1`). Leave it out and relish picks a node: the one you're
connected to when it runs an instance of the app, and otherwise the
lowest-named node that does. On that node you get the running instance with
the lowest id, so the same command reaches the same instance every time. It
prints the instance and the node it reached. Leave
the namespace out and relish looks in `--namespace`, which is `default`
unless you set it, so `relish port-forward api 8080:80` doesn't find an app
in `shop`. The ports are
`<local>:<remote>`, `<port>` for the same port on both ends, or `:<remote>`
for any free local one. The local port listens on `127.0.0.1`; `--address`
changes that, and anyone who can reach the address you give it then uses
the instance with your token's authority.

It takes the same right as `relish exec`: a Deployer token with `exec`
permission on the app (see `security`). A read-only token is refused.

It prints where it listens and which instance on which node it reaches,
then runs until you press Ctrl-C:

```text
Forwarding 127.0.0.1:8080 -> shop/api instance shop__api-0 port 80 (node node-01)
Press Ctrl-C to stop.
```

Leave it running and use the port from another terminal. Every connection you make to the local
port gets its own tunnel, so a browser opening six connections at once is
fine. It's TCP only.

The tunnel runs to the node that runs the instance, not to whichever node
`relish` talks to. On a laptop cluster, where only the first node's API is
reachable, it goes through that node's relay, like `relish exec` does (see
the diagnostics chapter). The node then connects to the instance:

- a container on rootful runc has an address of its own, and the tunnel
  reaches any port inside its network namespace, not just its `port`;
- an `exec` or `script` app, or anything else sharing the node's network,
  is reached on loopback and only on its own `port`: any other port there
  belongs to some other process on the node, so the node refuses it, and
  names the port it would take. An app that declares no `port` can't be
  forwarded at all.

Nothing is published and nothing is left behind. The node's half of a
tunnel is one connection to the instance, and it closes when your side
does. Stopping the command closes every tunnel. When the instance stops or
is replaced (a rollout, a reschedule), the open tunnels close, and the
command ends with the reason and exit `1`:

```text
error: the forward has closed: instance shop__api-1 was replaced since the forward started
```

Run it again to reach the new instance.

A forward is an operator's way into an instance, like `relish exec`, so it
needs what exec needs: a Deployer token whose scope covers the app, and the
`exec` action if the token has a `[permission]` block. A read-only token is
refused with `403` before anything is opened. Each tunnelled connection is
audited as `app.port_forward`, with the instance and port.

The connection into the instance comes from Bun on that node, not from a
workload, so namespace isolation and `allow_from` don't apply to it: they
govern what workloads may reach, and Bun is outside them (see above). The
`exec` permission is the gate instead. An app's egress allowlist doesn't
apply either, because the instance doesn't open the connection; it answers
one. If you can exec into an app, you could already reach its ports from
inside it, so a forward gives you nothing exec didn't.

## Ingress

The Wrapper proxy routes external HTTP and HTTPS to apps by host name and path:

```toml
[ingress]
enabled = true            # binds 80 and 443 on this node

[app.web]
image = "nginx:alpine"
port = 80

[app.web.ingress]
host = "web.example.com"
path = "/"                # default
tls = "cluster"           # or "explicit"; omit for plain HTTP
websocket = true          # allow WebSocket upgrades (default false)
rate_limit_rps = 100      # optional, per node, per client IP
rate_limit_burst = 200
idle_timeout = "60s"      # how long your app may send nothing (default 60s)
max_request_body = "10Mi" # largest request body (default and ceiling: the node's)
```

```sh
relish routes             # the live routing table
```

Omitting `tls` makes the route deliberately plain HTTP. With `tls` set, plain
HTTP redirects to HTTPS. `cluster` serves certificates signed by the cluster's
own ingress CA, which renew themselves; your clients need to trust that CA.
`examples/phase-1/container-tls-ingress.toml` serves podinfo this way.
`explicit` uses the `tls_cert` and `tls_key` PEM files from this node's
`[ingress]` section, reloaded when they change; Bun rejects a half-configured
pair. Both kinds of route can share a node: the ingress picks the certificate
by the hostname the client asks for. Routes on one host share a certificate,
and `explicit` wins if they disagree. A node missing what a route's mode needs
(no pair for `explicit`, no cluster CA for `cluster`) serves that host the
self-signed fallback and logs a warning, rather than the other mode's
certificate. A host whose routes are all plain HTTP, reached over HTTPS, gets
the node's `tls_cert` pair if it has one and the self-signed fallback if not;
it never gets a cluster certificate. `relish apply` and `relish lint` refuse
`auto` and any other unknown mode. The listener's self-signed fallback is for
development, not a substitute for either mode.

`tls = "acme"` gets a publicly trusted certificate from Let's Encrypt or
another ACME CA (#1667, from 0.4.0). The cluster's leader orders one
certificate per host, proves the name with an HTTP-01 challenge that every
node answers on port 80, and stores the certificate in council state, so
every node serves it. Until it's issued, and while orders fail, the host is
served the cluster CA's certificate, so clients see a warning, not an outage.
The host must be a DNS name whose address is one of your nodes, with
port 80 reachable from the internet. The ingress listens on IPv4 only, so
give the host no AAAA record, or one that points at your nodes, or a CA
validating over IPv6 fails. CAs that need external account binding
(ZeroSSL, Google) aren't supported yet.

Set it up in the `[ingress]` section of the council nodes' `node.toml`,
before the cluster starts; the leader copies it into the cluster once, and
`relish acme --set` changes it after that:

```toml
[ingress]
enabled = true
acme_contact = "ops@example.com"
# acme_directory = "https://acme-staging-v02.api.letsencrypt.org/directory"
# acme_ca_root = "/etc/reliaburger/test-ca.pem"
```

Setting `acme_contact` agrees to the CA's terms of service for the
cluster's account. `acme_directory` names a CA other than Let's Encrypt
production, and `acme_ca_root` is a PEM file of extra roots to trust for
that CA's directory, such as a test CA's. `relish apply` refuses an `acme`
route until the cluster has a contact.

```sh
relish acme                     # directory, account, each host's dates and last failure
relish acme --set node.toml     # replace the cluster's settings from an [ingress] section
```

The leader renews when the CA suggests, through ACME Renewal Information,
and otherwise two-thirds of the way through a certificate's life; a CA that
says it's rate-limiting is left alone for as long as it asks. `relish wtf`
reports a host with no certificate whose orders fail, and a certificate
that's overdue for renewal or close to expiry. The [ingress design](../design/ingress-wrapper.md)
§5.3 says what works so far and how to try it against Pebble, Let's Encrypt's
test CA.

Several apps can share a host on different paths; the longest matching path
wins. A host belongs to whoever serves it, though: a token scoped with
`--namespaces` or `--apps` can't put a route on a host that an app outside its
scope already serves, at any path, and `relish apply` answers 403. The rule
holds for an app in a manifest with jobs, and for a proposal when it's made,
approved or undone. A proposal a policy approves later is checked again as
its author at that moment, and fails with the reason if the host has been
taken since. An unscoped
token can share a host across namespaces on purpose. Each app on it keeps its
route through later applies, but adding another app to a shared host takes an
unscoped token.

Each node keeps its own rate limiter. Behind an L4 load balancer spreading a
client over N nodes, that client gets up to N times `rate_limit_rps`. A zero
rate or burst is refused at apply, and so is a rate too large to double into
the default burst.

If a route that slipped past those checks reaches the cluster anyway (say, one
written before them), every node skips that one route, logs it with its app and
namespace, and keeps serving discovery and ingress for every other app.

Each ingress node also checks every backend it routes to: every 5 seconds it
sends `GET /` and waits up to 2 seconds. Any HTTP answer counts, a 404 or a
503 included, because the check asks only whether this node can reach the
instance; your app's own health check (`[app.web.health]`) decides whether
it's well. After three checks in a row get no answer (connection refused,
timed out or closed unanswered), the node stops sending that instance
requests and logs
`wrapper: web-1 at 10.0.0.5:30001 is unreachable from this node: ...`. Two
answered checks bring it back, with another log line. The other nodes decide
for themselves. When no instance of a route is left, the route answers 502.
If the council has had no leader for 60 seconds, a node routes only to
instances it runs itself and answers 503 for a route with none ([When the
council has no leader](#when-the-council-has-no-leader)).

A node that has just started, or just joined the cluster, serves ingress
before the cluster's routes reach it, which usually takes a second or two.
Until they do, a host it has no route for gets 503 with `Retry-After: 1`,
not 404: the app may well exist, and this node hasn't heard of it yet. A
client or load balancer that retries, or tries another node, gets through.
Hosts served by apps on the node itself answer as soon as those apps are up.
Once the first routes arrive, a host no app serves gets 404 as usual. A
standalone node (no cluster) has all its routes from the start and never
waits.

The ingress reads up to the first MiB of a request body before it contacts
your app. A body that ends within that MiB is held whole, so the ingress can
retry another instance if the first one can't be reached, and it picks that
instance only once the body has arrived, so a slow small upload doesn't hold up
a rollout. A longer body streams: the ingress sends the first MiB and passes
the rest on as it arrives, so a 50 MiB prompt or image upload costs the node
one MiB, not fifty. A streamed body can't be retried on another instance once
it has started to leave.

Three limits guard request bodies. A body over the route's `max_request_body`
gets 413, whether its `Content-Length` says so up front or it grows past the
limit while streaming. A route without one gets `[ingress]
max_request_body_bytes` (10 MiB), and that node setting is also a ceiling: a
route can lower its limit but not raise it past what the node allows. The
node has the last word because each node sets its own `[ingress]` section and
`relish apply` can't know them all, so a route asking for more is cut down
where it runs. The node logs a warning event naming the route, its limit and
the node's; `relish events --app <app>` shows it. `relish routes` shows the
limit the answering node enforces in its BODY column, followed by
`(asks ...)` when the node cut it down. Nodes can set different caps, so ask
each node that serves the route (`relish --endpoint https://<node>:9117
routes`). A body that sends nothing
for 30 seconds gets 408. And the first MiBs all the requests on a node are
holding share `[ingress] request_body_budget_bytes` (256 MiB): a request whose
body won't fit in what's left gets 503 before any of it is read, so a crowd of
slow uploads can't pin the node's memory.

```toml
[ingress]
enabled = true
max_request_body_bytes = 1048576     # 1 MiB
request_body_budget_bytes = 67108864 # 64 MiB shared by every upload
```

A node holds at most `[ingress] max_open_connections` (32,768) connections
across its two ingress listeners and closes any past that at once.
`max_connections` (10,000) counts requests in flight, not connections. One
client address may have 16 TLS handshakes in progress
(`max_tls_handshakes_per_source`); behind a load balancer that doesn't pass the
client's address through, every client shares the balancer's address, so raise
it there.

Streaming responses pass through chunk by chunk, server-sent events included,
and so do WebSockets on routes that allow them. A response is cut when your app
sends nothing for the route's `idle_timeout` (60 seconds unless you set it),
before its headers (the client gets 504) or in the middle of its body. The
clock restarts at every byte, so a stream that keeps sending has no total
lifetime, and the wait for the headers counts a long upload's chunks as
activity too. A model that thinks for a minute before its first token, or
pauses between tokens, needs a longer one:

```toml
[app.llm]
image = "vllm/vllm-openai:v0.6.4"
port = 8000

[app.llm.ingress]
host = "llm.example.com"
idle_timeout = "10m"       # at most 1h
max_request_body = "256Mi" # long contexts and images
```

The route's 256 MiB only applies on nodes that allow it, so raise the node
setting on the nodes that serve it:

```toml
[ingress]
enabled = true
max_request_body_bytes = 268435456 # 256 MiB; only the first MiB is ever held
```

Keep ordinary apps at the default: a backend that hangs then frees its
request in a minute rather than ten. A client that hangs up stops
its request: the ingress closes its connection to your app at once, before
the first byte or mid-stream, so an abandoned generation stops using the GPU.
A quiet WebSocket is never cut for being idle. If your app refuses a WebSocket upgrade (a 401 for a missing token, say),
the client gets your status, headers and up to 64 KiB of the body, not a 502. A stopping instance drains its connections before it goes. A WebSocket
still open when the drain timeout ends gets a Close frame with code 1001
(Going Away), so a well-behaved client reconnects to another instance rather
than reporting an error. When the instance runs on a different node from the
ingress the client came through, that Close comes as soon as the ingress node
stops routing to the instance, before its drain timeout: the instance's own
node stops it on its own clock. That node keeps the instance running until
every other node has stopped routing to it, for up to five seconds, whether
the instance goes in a rolling deploy, a `relish drain` or a `relish stop`, so
the Close comes before the instance stops.

Your app sees the `Host` the client asked for (`web.example.com`, not the
instance's own address), so absolute links, cookie domains and virtual hosts
work without any proxy setting. The client's address is in `X-Forwarded-For`
and `X-Real-IP`, `X-Forwarded-Proto` says whether the client came over HTTPS,
`X-Forwarded-Host` repeats the client's `Host`, and `X-Forwarded-Port` is the
ingress port it connected to (80 or 443 unless you moved them). The ingress
sets all five itself and drops any a client sent, so your app can trust them.
Each request also carries an `X-Request-ID`: the client's own, or a new random
one, for matching your app's logs to the client's. WebSocket upgrades get the
same headers.

## An address that moves

Every node with `[ingress] enabled = true` serves the same routes, but your
router's port forward names one LAN address, so it names one node. Switch that
node off and the site is down, though two healthy nodes are still serving it.
A failover address fixes that without a load balancer: one LAN address that
the cluster keeps on exactly one ingress node at a time, and moves to another
when that node stops or dies.

Declare it like any other part of the cluster's configuration:

```toml
[address.front]
network = "192.168.1.50/24"   # the address, and its segment's prefix
serves = "ingress"            # the only purpose today
```

```sh
relish apply -f front.toml
relish addresses              # who holds each address, and why if nobody does
```

Then point the router's port forward for 80 and 443 at `192.168.1.50`, and
your DNS name at the router's public address. IPv6 works the same way
(`network = "2001:db8::50/64"`), and a cluster can declare up to eight
addresses; the council spreads them over nodes where it can, so two addresses
in DNS spread the load.

Pick an address outside your router's DHCP pool. If another device already
uses it, the node about to take it hears that device answer its probe, gives
the address back, and `relish wtf` names the device's MAC. The cluster doesn't
fight a device for an address; it tries again every 30 seconds.

A device can also take the address after a node holds it. So every 30
seconds each other ingress node on the segment probes the address, the same
probe the holder ran, and the leader compares the hardware addresses that
answered with the holder's own: any other is an `address-intruder` in
`relish wtf` (for 30 seconds after a move, another cluster node's answer is
the move settling, not an intruder), naming the device and the node that heard it. Each of those
nodes also sends the address a plain HTTP request on the ingress port, and
expects any answer, a 404 included. When none of them gets one, and at
least two checked, `relish wtf` reports `address-unreachable` as critical;
when only some don't, or the one node that checks doesn't, it's a warning: the holder renews with the leader but the address isn't arriving, on a
network that ignores gratuitous ARP, say, or a node whose cluster traffic
takes another network than its clients.

Which nodes can hold it: a Linux node running Bun as root, with `[ingress]`
enabled and an address of its own on the segment (`192.168.1.11/24`, say).
When the interface can't be found that way, name it:

```toml
[ingress]
enabled = true
address_interface = "enp1s0"   # optional; default: the interface on the address's segment
```

If no ingress node has an address on the segment and none names its
interface, `relish apply` still writes the address, since a node on that
segment may join later, but warns that nobody can hold it yet:

```text
warning: address.front: 10.9.0.50/24 is outside every ingress node's network segment, so no node can hold it until a node with an address in 10.9.0.50/24 joins or one sets [ingress] address_interface
```

A typo in the address (`192.186.1.50` for `192.168.1.50`) usually shows up
here first.

What happens when things go wrong:

| Event | What happens | Traffic moves after |
|---|---|---|
| The holder is switched off | The leader waits out its lease, then grants the address to another node, which announces it | about 8 to 10 s |
| The holder was also the leader | A new leader is elected, waits the full lease from its election, then grants it | about 10 s |
| Bun stops, upgrades or reboots | The holder closes kept-alive connections, drains requests in flight (up to 5 s), gives the address up, and the next node takes it without waiting out a lease | 2 to 3 s, after the drain |
| The holder's ingress stops serving: its view of the cluster lapses | As a stop | 2 to 3 s |
| The holder's agent loop is stuck in one turn for 10 s | Its Wrapper still serves, so the leader moves the address only when another node can take it, and offers the stuck node no address for 5 minutes | 2 to 3 s, or it stays |
| Another device takes the address | The other nodes' probes hear it; `relish wtf` goes critical and names its MAC | it doesn't move |

During a graceful handover the holder ends the connections clients keep
open to that address between requests (connections to its other addresses,
and to the node's own, stay): an HTTP/1 answer carries `Connection: close`, and an
HTTP/2 connection gets `GOAWAY`. Clients then open a new connection for their
next request, which reaches the next holder, instead of sending it down one
the old holder is about to let go. Requests already in flight finish.

A graceful handover takes 2 to 3 seconds: the leader grants the address on
at its next pass, the next holder hears of it at its next renewal and probes
before it takes it. A crashed holder takes about 9 seconds to replace, the
lease and its margin, and one that was also the leader about 12, with an
election first.

An address doesn't move back when a node returns: every move breaks
connections, and moving back would break them for nothing. To move one by
hand, say before maintenance:

```sh
relish addresses move front --to wyse-2
relish addresses remove front   # its holder gives it up first
```

Without `--to`, the leader picks the best node other than the one the
address is leaving; it goes back there only if no other node can hold it.

Moving or removing an address is for a person: an agent's token is refused,
whatever its role, and gets the command to hand to you instead. Agent
proposals cover changes to apps; the front door isn't one.

The address answers on the ingress ports and nothing else: the perimeter
drops everything else sent to it, the API and DNS included, from anyone. A
node learns of a newly declared address at its next renewal, and its
firewall follows on the agent's next pass, so for a second or two after
`relish apply` the address isn't yet covered; nothing holds it that soon,
since the holder probes first. A container's published host port reached
through the address meets the forward chain's rule instead, which keeps it
from anyone outside the cluster, as on the node's own address.

A node that is suspended (a laptop lid, a paused VM) keeps its lease and the
kernel's lifetime for the address paused with it, because both clocks stop
while it sleeps. The leader's doesn't: by the time it wakes, the address has
moved, and its first renewal tells it so and it lets go.

Two limits. A client or router that ignores gratuitous ARP keeps sending to
the old node until its ARP cache entry expires, which can be minutes; modern
Linux, macOS and Windows, and most home routers, update at once. And most VPS
networks ignore gratuitous ARP altogether, so on a VPS the address won't
arrive: use a provider's floating IP, or several DNS records, instead.

## Fault injection lives nearby

Once traffic flows through Reliaburger you can bend it on purpose: add latency,
drop connections, return NXDOMAIN. See the `chaos` chapter.
