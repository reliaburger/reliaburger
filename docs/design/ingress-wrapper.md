# Wrapper: Built-In Ingress Proxy

**Status:** Partly shipped (see the v1 contract note below).
**Reconciled against:** not reconciled
**Sketches:** ACME renewal and `relish wtf` checks in §5.3 (being built, #1667), the keys marked planned in §6.1, §13

> **Current contract:** Wrapper supports plain HTTP, `tls = "cluster"`
> using the Sesame Ingress CA, and `tls = "explicit"` using the
> certificate/key configured on the node. Omitting `tls` means plain HTTP.
> `tls = "acme"` (#1667) is being built on the 0.4.0 train, in the steps
> §5.3 lists; until it lands, a released binary still refuses it. `auto` and
> unknown values are refused by `relish apply` and `relish lint`, and a route
> rebuild skips any that slip through.

## 1. Overview

Wrapper is Reliaburger's built-in reverse proxy for external traffic. It's compiled into the single `reliaburger` binary and runs on every node by default, consistent with the homogeneous node design. There's no separate install step, no IngressClass resource, no annotations, and no external cert-manager deployment.

Wrapper provides:

- **TLS termination** with cluster-issued or operator-supplied certificates
- **Host-based and path-based routing** to backend apps
- **Health-check-aware load balancing**, only routing to instances that pass health checks
- **Connection draining** during rolling deploys, letting in-flight requests complete before old instances stop
- **WebSocket support** with transparent upgrade handling for `Connection: Upgrade` requests
- **Basic rate limiting** with per-IP and per-route token bucket rate limiting to absorb traffic spikes

Wrapper runs as a set of async tasks inside the Bun agent process (not a separate process). When enabled, it binds to ports 80 and 443 on the host network namespace and proxies incoming requests to backend containers identified by their dynamically allocated host ports. The routing table is derived from the service map. When instances are added, removed, or rescheduled, Wrapper rebuilds its routing table.

Wrapper is disabled by default. Operators enable it on selected nodes with `[ingress] enabled = true` in `node.toml`. On one LAN, a *failover address* (`[address.<name>]`, #2109) gives those nodes one address that the council keeps on exactly one of them and moves when it stops or dies, so a router's port forward needs no load balancer (§3.6). A cloud load balancer or DNS round robin can still sit in front of the nodes instead; BGP anycast isn't built.

---

## 2. Dependencies

| Dependency | Role | Failure Impact |
|---|---|---|
| **Bun agent** | Lifecycle host. Wrapper runs as async tasks within the Bun process. Bun starts Wrapper after the node has joined the cluster and the service map is initialised. | If Bun crashes, Wrapper stops. Bun's watchdog restarts the entire agent within seconds. |
| **Sesame (PKI)** | Provides Ingress CA signing material to the resolver on a council-enabled ingress node for `tls = "cluster"` routes. | Without a usable resolver, Wrapper falls back to its development self-signed listener certificate. That isn't a production substitute for a cluster certificate. |
| **Reporting tree** | Delivers runtime state (which app instances are running, on which nodes, at which host ports, and their health status) from Bun agents through council members to the leader, and back down to each node. Wrapper reads this state to build its routing table. | If the reporting tree stalls, Wrapper keeps routing with the last known good routing table for up to 60 s, the view lease, which only an answer from the council leader renews. Once the lease lapses, Wrapper routes only to backends on its own node and answers 503 for a route with none, until a leader answers again ([discovery-onion.md §7.6](discovery-onion.md#76-a-node-that-is-gone-view-leases)). Unreachable backends within the lease are found by Wrapper's own active probes. |
| **Onion (service map)** | The in-kernel BPF hash map that maps app names to lists of healthy backend `(host_ip, host_port)` entries. Wrapper reads this map to resolve which backends are available for each ingress route. | The service map is maintained by Bun locally on each node. It is always available as long as Bun is running. |

**Startup order within Bun:**

```
1. Bun joins cluster (mTLS handshake via Sesame node certificate)
2. Bun populates the service map from reporting tree state
3. Bun starts Wrapper listener tasks
4. Wrapper loads the operator certificate, if configured, and builds its in-memory Ingress CA resolver, if it can; each serves its own routes
5. Wrapper binds ports 80 and 443
6. Wrapper begins accepting connections
```

If no ingress routes are configured in any app spec, Wrapper still binds its ports and accepts connections, but every request finds no route and gets `404 Not Found` with an empty body (`src/wrapper/proxy.rs`). A cluster node's routing table starts out waiting for the cluster's first view (`RoutingTable::awaiting_cluster_view`): until it lands, or again after the node withdraws its view, a request with no route gets `503 Service Unavailable` with `Retry-After: 1` instead, because the app may exist and this node hasn't heard of it yet (#3213).

---

## 3. Architecture

### 3.1 Listener Architecture

Wrapper binds two TCP listeners on the host network namespace:

- **Port 80 (HTTP)**: Serves plain-HTTP routes and issues HTTP 308 redirects for every path on routes that require TLS. The one exception is an ACME HTTP-01 challenge the leader put in council state (§5.3): `GET /.well-known/acme-challenge/<token>` for that token, under the host it was issued for, before it expires, is answered with its key authorisation. Every other path, including any other token, redirects as before. The redirect keeps the client's host. When the `Host` named a port, the redirect names the HTTPS listener's port instead (left out when it is 443); a `Host` with no port redirects with none, which is right behind a port mapping (#2471).
- **Port 443 (HTTPS)**: The primary listener. Terminates TLS using `rustls`, performs SNI-based certificate selection, and routes the decrypted request to the appropriate backend.

Both ports are configurable via `node.toml`:

```toml
[ingress]
http_port = 80
https_port = 443
```

Each listener spawns a tokio task per accepted connection. Drain coordination doesn't track connections. It counts requests per backend instance: `SharedDrains` (`src/wrapper/draining.rs`) is a drain tracker behind an `Arc<Mutex<_>>`, and each request captures its primary backend's count under the routing table's read lock, so a drain started under the write lock can't miss it. A plain request captures only once its body has arrived, under a second read of the table: a slow upload holds no drain open (#2381). A failover candidate is captured only when the request moves on to it, which releases the one before, so a drain on a candidate the request never tried neither waits for it nor cancels it (#2469). That late capture happens outside the lock; a candidate withdrawn in between refuses the connection and the request moves on.

Every accepted connection gets the deadlines in `sesame::connection::ConnectionTimeouts::PRODUCTION`, shared with Bun's API and registry listeners: a 10 s TLS handshake (`tls_handshake_timeout`), 75 s for the first request byte and for each HTTP/1 request head (which also closes idle keep-alive connections), HTTP/2 pings every 30 s with a 20 s ack deadline, a 300 s write-stall limit for responses and WebSockets nobody reads, and TCP keepalive (60 s idle, 15 s probes). A quiet WebSocket is never closed for being idle; only a stalled write ends it. A proxied HTTP response is different: the proxy gives up on a backend that sends nothing for the route's `idle_timeout` (`PathRoute::idle_timeout`, default `DEFAULT_IDLE_TIMEOUT` = 60 s, at most `MAX_IDLE_TIMEOUT` = 1 h), before the response head (the client gets 504) or between body chunks (the client's body ends with an error). Neither upstream client has a read timeout of its own: `send_within_idle` races the send against the idle clock, restarting it at each streamed request-body chunk, and `guarded_body_stream` times each `next()` on the response (#1215). A response that keeps sending, a server-sent event every few seconds say, has no total lifetime, and each chunk is written to the client as it arrives. The ingress handler adds three limits of its own on request bodies. `read_request_body` holds at most the first `REQUEST_BODY_BUFFER_BYTES` (1 MiB): a body that ends within it is forwarded whole and can be replayed against a failover backend, and a longer one becomes a `StreamingBody` that sends that prefix and then the rest as it arrives. A body over the route's limit gets 413: `PathRoute::body_limit` is the route's `max_request_body`, never more than the node's `max_request_body_bytes` (10 MiB), which is also the limit of a route that sets none. Each node has its own `[ingress]` section, so the leader can't check a route against every node's ceiling at apply; the node clamps, and when the agent rebuilds its routing table, `RoutingTable::take_new_body_clamps` names each route newly clamped and the agent records a `deploy` warning event for it, once per route and limit. `RouteInfo` carries the effective `body_limit` and the route's `max_request_body`, so `relish routes` shows the clamp on the node that answers; seeing every node's at once would need each node to report its cap, which nothing does today. The 413 comes up front from its `Content-Length` or as soon as a streamed body grows past it; a body that sends nothing for `request_body_idle` (30 s) gets 408; and the bytes buffered share `request_body_budget_bytes` (256 MiB, counted in KiB on a semaphore), so a request whose declared body won't fit gets 503 before any of it is read (#2381). A streamed body's 413 or 408 is found inside the upstream request; `BodyProgress` records it so the client gets that status, not a 502. A client that hangs up drops the handler (before the response head) or the response body (after it), and either drop closes the upstream connection, so an abandoned generation stops at the backend. The API and registry listeners set no body deadline: they stream long uploads. TLS connections still retire after one hour. The stream wrappers that enforce the first-byte, write-stall and lifetime limits forward the socket's vectored writes (`is_write_vectored`, `poll_write_vectored`): without them Hyper copies every response body into a per-connection write buffer that it never shrinks, so each idle keep-alive connection kept the capacity of its largest answer (#892).

```
                    ┌─────────────────────────────────────────────┐
                    │                   Node                      │
                    │                                             │
  Port 80 ────────►│  HTTP Listener                              │
                    │    ├─ plain-HTTP routes                     │
                    │    └─ 308 redirect → HTTPS for TLS routes   │
                    │                                             │
  Port 443 ───────►│  HTTPS Listener (rustls)                    │
                    │    ├─ SNI → certificate selection            │
                    │    ├─ Host header → route lookup             │
                    │    ├─ Path matching → backend selection      │
                    │    └─ Proxy to backend (host_ip:host_port)   │
                    │         │                                    │
                    │         ├──► web-1 @ 127.0.0.1:31247        │
                    │         ├──► web-2 @ 10.0.1.7:30112         │
                    │         └──► api-1 @ 127.0.0.1:28934        │
                    └─────────────────────────────────────────────┘
```

### 3.1.1 IPv6

Each listener has a twin on `[::]` with the same port and `IPV6_V6ONLY` set (`bind_v6` in `src/wrapper/proxy.rs`), so an IPv6 failover address reaches the ingress and IPv4 clients keep plain IPv4 peer addresses for `X-Forwarded-For` and the per-source limits. A host without IPv6 logs once and serves IPv4 only. Backends stay IPv4: the cluster's internals are IPv4 (`node_ip: Ipv4Addr` in `src/onion/catalog.rs`), and only the front door changes.

### 3.2 Routing Table Design

The routing table is an in-memory data structure mapping `(host, path_prefix)` pairs to backend pools. Wrapper rebuilds it whenever the service map changes (typically within seconds of an instance being added, removed, or failing a health check).

**Lookup algorithm:**

1. Extract the `Host` header (or SNI hostname from the TLS handshake if `Host` is missing).
2. Look up the host in a `HashMap<String, Vec<PathRoute>>`. This is an exact match (no wildcard host matching in v1).
3. Within the matched host, iterate `PathRoute` entries sorted by path length descending (longest prefix match). The first matching prefix wins.
4. The matched `PathRoute` contains a `BackendPool` with a list of healthy backend addresses.
5. Select a backend using **unweighted round-robin** — the only strategy implemented today (`PathRoute::select_backend`). Weighted round-robin, least-connections, and consistent-hash are planned (see §4). A route keeps its round-robin position through table rebuilds and replacements, matched by host and path prefix, so a quiet route doesn't restart at its first backend each time the table changes (#2454).

**Routing table updates:**

Bun writes service map changes as they arrive from the reporting tree. Wrapper subscribes to a `tokio::sync::watch` channel that Bun publishes to whenever the routing-relevant subset of the service map changes. On each notification, Wrapper rebuilds the affected `BackendPool` entries. The rebuild is O(routes) and takes microseconds for typical clusters (hundreds of routes). The routing table is held behind an `Arc<tokio::sync::RwLock<RoutingTable>>` (`src/wrapper/proxy.rs`), not a lock-free arc-swap: readers take a read lock on the request path and the rebuild takes the write lock to publish the new table.

### 3.3 Backend Health Tracking

Wrapper's health information comes from two sources:

1. **Passive health (from reporting tree):** The service map already excludes instances that have failed their application-level health checks. Wrapper inherits this by reading the service map.

2. **Active health (Wrapper-local) — implemented.** A background probe loop (`run_health_probes`) runs its own lightweight L7 probes against each backend to catch instances that are "healthy" cluster-wide but unreachable from this specific node. A `ProbeTracker` applies hysteresis (three consecutive failures mark a backend locally unhealthy; two successes recover it), flipping `Backend.locally_healthy`, which `select_backend` then honours on top of the passive service-map signal.

   A probe is a `GET /` that asks only whether this node can reach the backend. Any HTTP response, a 5xx included, passes; a refused or reset connection, a connection closed without an answer, or no answer within the 2 s timeout fails. Whether the app is well is the passive signal's job: its own health check, on its own path. Until #2464 a 5xx at `/` failed the probe, so an app with no handler there (a 501 from its framework, say) deployed green and then answered 502 on every path through every ingress node. The probe loop logs a backend's first flip to locally unhealthy, with the reason, and its recovery (`wrapper: web-1 at 10.0.0.5:30001 is unreachable from this node: ...`). Probing the app's declared health path instead would need that path, and its port and protocol, in the endpoint catalogue, a wire and durable-state change, to tell apart what the passive signal already reports.

   A sweep probes up to 32 backends at once (`PROBE_CONCURRENCY`, with `buffer_unordered`), so backends that never answer cost one timeout per 32 of them, not one each (#2448). With thousands of backends a sweep can still take (B / 32) × timeout in the worst case. The loop applies a sweep's verdicts together: it checks under the read lock whether any verdict changes a backend (`RoutingTable::health_differs`), and takes the write lock once per sweep only when one does. A verdict applies only to the same `(instance_id, address)` pair it probed, so a late result can't judge a replaced endpoint.

When all backends in a pool are unhealthy (per either signal), Wrapper returns `502 Bad Gateway`. Upstream **retry/failover of a single request** is now implemented for connect failures: `do_proxy` selects a primary plus up to two distinct candidates and retries on `reqwest::Error::is_connect()` (a connection that never established, so replay is side-effect-free). A 5xx is a completed send and is returned as-is, never replayed. A request sent on a pooled keep-alive connection that the backend had already closed (the send fails with an incomplete message or a reset, before any response head) is retried once on the same backend over a fresh, unpooled connection (`ProxyState::fresh_client`), but only when replay is safe: the method is idempotent (`GET`, `HEAD`, `OPTIONS`, `PUT`, `DELETE`, `TRACE`), or the request has a body that the HTTP client never began reading. The body is passed as a one-chunk stream that sets a flag on first poll, so a `POST` whose body was streamed is never replayed and answers 502. A body over 1 MiB is streamed from the client, so no attempt after the first that read it can send it again: it sits in a shared slot that the first poll empties, and a connect failure fails over or a closed pooled connection retries only while the slot is full (`UpstreamBody::can_fail_over`, `can_resend`, #1215). To make the race rare, the upstream pool drops idle connections after 50 s (`UPSTREAM_POOL_IDLE_TIMEOUT`), under nginx's 60 s and Go's 90 s keep-alive defaults (#322).

### 3.4 TLS Certificate Management

Wrapper manages TLS certificates per ingress route. Each route specifies a TLS mode:

| Mode | Source | Use Case |
|---|---|---|
| `"cluster"` | Ingress CA (Sesame's intermediate CA dedicated to ingress) | Internal services, air-gapped environments, or services where clients trust the cluster root CA |
| `"explicit"` | Certificate and key paths from the node's `[ingress]` configuration | Public services where the operator already has a trusted certificate |
| `"acme"` | A certificate the cluster's leader orders from an ACME CA, Let's Encrypt by default (§5.3) | Public services on a cluster the internet can reach on port 80 |
| omitted, `"none"`, `"off"`, or `"disabled"` | No certificate | Deliberately plain-HTTP routes |

`auto` and unknown values are configuration errors, refused at
`relish apply` and `relish lint`. A route that reaches a node anyway is
skipped rather than guessed at or served in plaintext.

**Choosing per SNI (#2011):** one HTTPS listener serves every route on a node,
so the listener's resolver (`wrapper::tls::RouteCertResolver`) picks the
certificate per handshake from the SNI host's routes:

| SNI host | Node has the source | Certificate served |
|---|---|---|
| `explicit` route | operator pair | the `[ingress]` `tls_cert`/`tls_key` pair |
| `cluster` route | Ingress CA resolver | an Ingress CA leaf for that host |
| `explicit` or `cluster` route | no | the self-signed development certificate, with one warning per host on stderr; never the other mode's certificate |
| plain-HTTP route, unknown host, or no SNI | — | the operator pair if the node has one, else the self-signed certificate |

SNI names a host, not a path, so routes on one host share a certificate. When
they disagree, `explicit` wins over `cluster`, and either wins over plain HTTP
(`RoutingTable::certificate_mode`). The resolver reads each host's mode from
`CertificateModes`, a snapshot every rebuild or `RoutingTable::replace`
publishes, not from the table itself: rustls's callback is synchronous, and a
`try_read` on the fair tokio lock fails whenever a writer holds or waits for
it. A rebuild therefore never changes which certificate a host gets until the
new table is published. The Ingress CA resolver mints only for hosts whose
published mode is `cluster`. Before 0.3.0 the listener made one choice
for every route (disk pair if present, else the Ingress CA), so the mode only
decided the plain-HTTP redirect. A cluster-mode node with no disk pair also
minted an Ingress CA leaf for plain routes' hosts; now only `cluster` hosts get
one, and plain hosts get the self-signed certificate.

**Cluster CA flow (current):**

```
1. Bun reconstructs the Ingress CA signing material from council state
2. Wrapper installs an SNI certificate resolver
3. The first handshake for a hostname that has a configured ingress route
   generates and signs a leaf certificate
4. Wrapper caches that certified key in memory for later handshakes
```

The resolver mints and caches a cluster leaf **only for a hostname that
currently has a `tls = "cluster"` ingress route**. That host allowlist is a security boundary:
without it, an attacker-chosen SNI would drive unbounded Ingress-CA signing and
grow the in-memory cache without limit. An SNI for any other host — and a
handshake with no SNI at all — is served the self-signed development
certificate instead; a client that validates the hostname rejects it, so an
unconfigured host can never obtain a trusted cluster certificate. The cache is
additionally capped at 1,024 hosts (`MAX_SNI_CACHE`) as defence in depth. When
it's full, a new host first evicts every entry whose host no longer has a
`tls = "cluster"` route and every expired leaf, then, if all entries are still
live, the least recently used one. Before #2430 a full cache refused new hosts,
so a cluster that had served 1,024 preview hosts signed a fresh leaf on every
handshake for the 1,025th, on a runtime worker thread.

This currently requires the ingress node to have council state and the
wrapping key material. If it doesn't, `cluster` hosts get the listener's
self-signed development certificate, never the operator pair. Operators must not treat that fallback as a
cluster-issued production certificate.

**Explicit flow (current):**

```
1. The operator sets both `tls_cert` and `tls_key` in `[ingress]`
2. Wrapper reads the PEM files during startup
3. Hosts with a `tls = "explicit"` route are served that pair; a node
   without one serves those hosts the self-signed certificate and warns
```

**Certificate storage:**

Cluster-issued leaf certificates and keys live in the resolver's memory cache.
They are regenerated after process restart. Operator-supplied material remains
in the configured files and follows the operator's file permissions and
rotation process.

**Certificate renewal:**

Both kinds renew without a restart. The cluster resolver
(`IngressCertResolver` in `src/wrapper/tls.rs`) issues a new leaf for a
hostname on the first handshake after the cached leaf passes the midpoint of
its validity. If signing fails, it keeps serving the old leaf, but only until
that leaf expires. Operator files are re-read once a second
(`FileCertResolver::run`): a changed, valid pair replaces the served one on the
next handshake, and a pair that won't load is logged once and ignored, so the
last good pair stays in service until its own expiry. Expiry telemetry is still
missing (§5.4).

### 3.5 Connection Draining During Deploys

During a rolling deploy (Section 13 of the whitepaper), Wrapper coordinates with Bun to drain connections gracefully:

```
Step 1: Bun starts new instance (v2) with a new host port
        Bun waits for health check to pass

Step 2: Wrapper adds v2 to the backend pool for the route
        Wrapper removes v1 from the backend pool (stops sending NEW requests to v1)
        Existing connections to v1 continue to be served

Step 3: Wrapper waits for all in-flight connections to v1 to complete
        (subject to drain_timeout, default 30s)

Step 4: After drain completes (or timeout expires), Bun stops v1
        v1's host port is released
```

Drain coordination is event-driven: Bun publishes a `DrainBackend { app, instance_id, deadline }` event on an internal channel. Wrapper moves the backend from the `active` set to the `draining` set. New requests are never routed to draining backends. When the last in-flight connection to the draining backend closes (or the drain timeout expires), Wrapper publishes a `DrainComplete { app, instance_id }` acknowledgment, and Bun proceeds to stop the old instance.

> **Forced termination on timeout is implemented for HTTP.** Each drain entry
> carries a `terminate` cancellation token. Once a backend is past its deadline
> with connections still open, a new request whose primary backend is
> draining-and-terminating gets an immediate `503`, and an in-flight response
> stream watches the token and stops mid-stream (closing the connection) if the
> deadline fires. A backend still inside its drain window keeps the clean
> count-and-forward behaviour. WebSockets are torn down at the deadline too:
> the splice watches the same token, and when it fires it sends the client a
> Close frame with 1001 Going Away, bounded by one second, then closes both
> sockets (F08, #369). The splice copies bytes, not frames, so a deadline that
> lands mid-frame leaves the client a protocol error instead of a clean close.
>
> **A backend on another node.** The node that runs a backend stops it after
> its own drain (the app's `drain_timeout`) and after every other node's
> withdrawal receipt, which it waits for five seconds at most
> (`PRODUCER_RELEASE_PATIENCE`). An ingress node drains a remote backend for
> `CONSUMER_DRAIN_TIMEOUT` (30 s), and sends its receipt only once that drain
> finishes, so a WebSocket held the receipt back and the backend's node
> stopped the instance under it: a bare EOF, not a Close (#2712). Each drain
> entry therefore has a second token, `websockets`, a child of `terminate`
> that the WebSocket splice watches. When the consumer view drops a backend
> another node runs, the ingress node cancels it (`close_websockets`): its
> WebSockets get Close 1001 at once, its HTTP requests keep the 30 s drain,
> and the receipt follows when they finish. A backend this node runs keeps
> the local rule: 1001 at its `drain_timeout` deadline.

### 3.6 Failover Addresses (#2109)

A failover address is one LAN address that the council keeps on exactly one ingress node. The record lives in council state (`DesiredState::addresses`, `src/address/types.rs`): the address and its segment's prefix, its purpose (only `ingress` in 0.4.0; #662 adds workloads), the holder, and a generation bumped on every grant and release. Grants and releases are `RaftRequest::Address` entries that name the generation they were decided at; the state machine refuses one whose generation has moved on. `relish apply` refuses an address that is a node's own (`node_address_clash`), and warns, without refusing, about one that no ingress node could hold because none has an address of its own on its segment or names an `[ingress] address_interface` (`off_segment_warnings`, judged on the leader from the reports in its renewals; a leader with no reports yet says nothing). A node on that segment may join later.

Renewals are not Raft writes. Every ingress node posts `POST /v1/addresses/renew` to the leader once a second, with a report of whether it could hold an address (ingress ready, Linux, rootful, its own interface addresses). The leader answers only after a leadership proof that started after the renewal arrived (`CouncilNode::is_leader`, shared per round by `SharedProof`), records the time in `AddressContacts`, and lists the addresses the node holds. With no address declared, it answers at once without a proof, and keeps the node's report (`AddressContacts::note_report`; an idle node lists its interfaces every `IDLE_INTERFACES_EVERY`, 30 s) for `relish apply`'s segment warning, without counting it as an answered renewal.

Three fences keep two holders apart: the holder drops the address `LEASE` (5 s) after it *sent* the last answered renewal; the kernel drops it by itself when its `valid_lft` (what's left of the lease, in whole seconds, rounded down) runs out, so a crashed or hung Bun is fenced too; and the leader moves an address only after `LEASE + MARGIN` (7 s) without answering its holder, counting a new term as an answer to everyone. `src/address/model_tests.rs` checks the three with a proptest model of partitions, lost and late messages, crashes, leader changes, 1% clock skew and a late kernel.

The leader's assigner (`src/address/assign.rs`) grants an unheld address to an eligible node, preferring one that isn't the leader, then the one holding fewest addresses, then the lowest id. An address never moves back to a node that returns. The holder (`src/address/holder.rs`, driven by `src/bun/addresses.rs`) probes first (an ARP probe from `0.0.0.0`, or a neighbour solicitation from `::`), adds the address as a `/32` or `/128` with `preferred_lft 0` so it's never a source address, and sends three gratuitous ARPs or unsolicited neighbour advertisements a second apart. Another device answering the probe makes the node give the grant back (`ReleaseReason::Conflict`), and the leader tries again after 30 s. A node whose agent loop has been in one turn for more than `STALLED_LOOP_UNREADY` (10 s, as the stall watchdog's `LoopHeartbeat` shows) keeps what it holds, since its Wrapper still serves, and says so in its renewals (`HolderReport::stalled`); the leader asks it to hand an address over (`RequestMove`) only when another node can take it, and offers it nothing for `STALL_COOLDOWN` (5 min) after its last stall, so nodes that keep stalling don't toss an address between them. A node that is stopping, upgrading or whose ingress is unhealthy (its view lease lapsed) turns on the Wrapper's `ConnectionDrain` (`src/sesame/connection.rs`), drains requests in flight for up to `HANDOVER_DRAIN` (5 s), removes the address and commits a release, and the leader grants it on at its next pass, without waiting out a lease (a handover took about 2 s in the in-process cluster test; the maintainer accepted that on 13 December 2026, with no direct leader-to-holder notification). The drain counts, per address, how many drains have started, and a connection to that address (its socket's `local_addr`) finishes once the count passes the one it started with, so a drain turned on and off at once, with only idle keep-alives open, still reaches them; connections to other addresses aren't touched. Each connection to the address is asked to finish (Hyper's `graceful_shutdown`), and one with a request still going gets at most `TLS_CONNECTION_DRAIN_GRACE` (30 s) more: an idle HTTP/1 connection closes, a busy one closes after its answer with `Connection: close`, and an HTTP/2 connection gets `GOAWAY`. A connection accepted during the drain is served and finishes after its first answer, which carries `Connection: close` on HTTP/1; a `101` upgrade is left alone. The drain turns off once the address is off. Every `OBSERVE_EVERY` (30 s) each ingress node that doesn't hold a declared address observes it on a task of its own: the same probe, listening the whole second for every MAC that answers (`AddressLayer::observe`), and a plain HTTP request to the ingress port (any status counts). It reports the result, and its own interfaces' MACs, in its renewals (`HolderReport::observed`, `macs`); the leader, which alone has everyone's, lists MACs other than the holder's as `intruders` (another cluster node's MAC only once `OBSERVE_EVERY` has passed since the move; an observation is stamped before its probe, and keeps at most `MAX_ANSWERS`, 16, MACs, so forged replies can't inflate a renewal) and each node's HTTP result as `reachability` in `GET /v1/addresses`, and `relish wtf` turns them into `address-intruder` and `address-unreachable` (critical only when at least two observers all fail). Nothing of this goes through Raft.

---

## 4. Data Structures

This section is a design sketch, not the code. The types that exist in `src/wrapper/` are `RoutingTable`, `PathRoute`, `Backend`, `TlsMode`, `RateLimitConfig`, `RateLimiter`, `TokenBucket`, `HealthProbeConfig` and `WrapperConfig`, and their fields differ from the sketch. `BackendPool`, `LoadBalanceStrategy`, `DrainingBackend`, `ConnectionDrainState`, `DrainInfo`, `TrackedConnection`, `IngressRoute`, `HeaderRule` and `TlsVersion` don't exist: routes hold their backends directly, the drain tracker lives in `src/wrapper/draining.rs`, and headers and the TLS minimum aren't configurable.

```rust
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::watch;
use tokio::sync::RwLock;

/// Top-level routing table. Held behind `Arc<RwLock<RoutingTable>>` and
/// replaced under the write lock on rebuild (not a lock-free arc-swap).
pub struct RoutingTable {
    /// Host → list of path routes, sorted by path length descending.
    pub routes: HashMap<String, Vec<PathRoute>>,
    /// Monotonic generation counter. Incremented on every rebuild.
    pub generation: u64,
    /// Timestamp of the last rebuild.
    pub last_updated: Instant,
}

/// A single path-prefix route within a host.
pub struct PathRoute {
    /// Path prefix to match (e.g., "/v1", "/api"). Empty string matches all paths.
    pub path_prefix: String,
    /// The app name this route belongs to (e.g., "web", "api").
    pub app_name: String,
    /// Pool of backends for this route.
    pub backend_pool: BackendPool,
    /// Rate limiting configuration for this route (if any).
    pub rate_limit: Option<RateLimitConfig>,
    /// Whether WebSocket upgrade is permitted on this route.
    pub websocket_enabled: bool,
    /// Headers to add/remove on proxied requests.
    pub header_rules: Vec<HeaderRule>,
}

/// A set of healthy backends for a single route.
pub struct BackendPool {
    /// Active backends that can receive new requests.
    pub active: Vec<Backend>,
    /// Backends in drain state: serving in-flight requests only.
    pub draining: Vec<DrainingBackend>,
    /// Load balancing strategy.
    pub lb_strategy: LoadBalanceStrategy,
    /// Round-robin counter (atomic, wraps around).
    pub rr_counter: std::sync::atomic::AtomicU64,
}

// Design sketch only: the shipped route has no strategy field or enum.
// Both selectors use unweighted round-robin. Weighting, LeastConnections
// and ConsistentHash need implementation before a setting is exposed.
#[derive(Clone, Copy)]
pub enum LoadBalanceStrategy {
    /// Unweighted round-robin. The only strategy actually used.
    RoundRobin,
    /// Planned: route to the backend with the fewest active connections.
    LeastConnections,
    /// Planned: consistent hashing on a request attribute (e.g., client IP).
    ConsistentHash,
}

/// A single backend instance.
pub struct Backend {
    /// Network address of the backend (host_ip:host_port).
    pub addr: SocketAddr,
    /// Unique instance identifier (e.g., "web-3").
    pub instance_id: String,
    /// Node the backend is running on.
    pub node_id: String,
    /// Whether the local active health probe considers this backend healthy.
    pub locally_healthy: bool,
    /// Timestamp of the last successful active health probe.
    pub last_health_probe: Option<Instant>,
    /// Number of currently active connections to this backend.
    pub active_connections: std::sync::atomic::AtomicU32,
    /// Weight for weighted round-robin (planned; not consulted today —
    /// backend selection is unweighted round-robin).
    pub weight: u16,
}

/// A backend that is being drained (no new requests, in-flight only).
pub struct DrainingBackend {
    pub backend: Backend,
    /// When the drain was initiated.
    pub drain_started: Instant,
    /// Hard deadline after which remaining connections are RST'd.
    pub drain_deadline: Instant,
}

/// Connection drain coordination state.
pub struct ConnectionDrainState {
    /// Map of instance_id → drain info for all currently draining backends.
    pub draining: HashMap<String, DrainInfo>,
}

pub struct DrainInfo {
    /// The instance being drained.
    pub instance_id: String,
    /// App name.
    pub app_name: String,
    /// Number of in-flight connections still active.
    pub in_flight: std::sync::atomic::AtomicU32,
    /// When the drain was requested.
    pub started: Instant,
    /// Hard deadline (started + drain_timeout).
    pub deadline: Instant,
    /// Channel to notify Bun when drain completes.
    pub completion_tx: tokio::sync::oneshot::Sender<()>,
}

/// A tracked connection (for drain accounting and metrics).
pub struct TrackedConnection {
    pub id: u64,
    /// Which backend this connection is proxying to.
    pub backend_instance_id: String,
    /// When the connection was accepted.
    pub accepted_at: Instant,
    /// Whether this is a WebSocket connection (long-lived).
    pub is_websocket: bool,
    /// Bytes sent to client.
    pub bytes_tx: u64,
    /// Bytes received from client.
    pub bytes_rx: u64,
}

/// Complete ingress route specification (parsed from app TOML).
pub struct IngressRoute {
    /// The app this route belongs to.
    pub app_name: String,
    /// Hostname to match (e.g., "myapp.com").
    pub host: String,
    /// Optional path prefix (e.g., "/v1"). Defaults to "/".
    pub path: String,
    /// TLS mode for this route.
    pub tls_mode: TlsMode,
    /// Rate limiting config (if specified in app TOML).
    pub rate_limit: Option<RateLimitConfig>,
    /// Whether to enable WebSocket upgrades.
    pub websocket: bool,
}

#[derive(Clone, Copy)]
pub enum TlsMode {
    /// Plain HTTP.
    Disabled,
    /// Cluster Ingress CA — for internal services or air-gapped environments.
    Cluster,
    /// Operator-supplied certificate and key.
    Explicit,
}

/// Per-route rate limiting configuration.
#[derive(Clone)]
pub struct RateLimitConfig {
    /// Maximum requests per second per client IP.
    pub requests_per_second: f64,
    /// Burst capacity (token bucket size).
    pub burst: u32,
    /// Response status code when rate limited (default: 429).
    pub status_code: u16,
    /// Optional custom response body when rate limited.
    pub retry_after_header: bool,
}

// Shipped shape (src/wrapper/rate_limit.rs): no DashMap. A
// ShardedRateLimiter holds 16 RateLimiters, each a plain HashMap behind a
// tokio Mutex, and a request locks only the shard its (route, client IP)
// key hashes to.
/// Per-(route, client IP) rate limiter state (token bucket).
pub struct RateLimiter {
    /// Map of (route, client IP) → token bucket.
    pub buckets: HashMap<BucketKey, TokenBucket>,
    /// Last time expired buckets were garbage-collected.
    pub last_gc: Instant,
}

pub struct TokenBucket {
    pub tokens: f64,
    pub last_refill: Instant,
    /// Garbage collection drops a bucket idle for 5 minutes.
    pub last_used: Instant,
}

/// Header manipulation rule.
#[derive(Clone)]
pub enum HeaderRule {
    /// Add or overwrite a header on the proxied request.
    Set { name: String, value: String },
    /// Remove a header from the proxied request.
    Remove { name: String },
}

/// Active reachability probe configuration. The probe loop ships (§3.3)
/// with fixed defaults: every 5s, 2s timeout, GET "/", 3 failures down,
/// 2 successes up. Any HTTP response passes (#2464), so the shipped struct
/// has no `expected_status`. Making it configurable is planned.
pub struct HealthProbeConfig {
    /// Interval between probes.
    pub interval: Duration,
    /// Timeout for each probe.
    pub timeout: Duration,
    /// Number of consecutive failures before marking unhealthy.
    pub threshold_unhealthy: u32,
    /// Number of consecutive successes before marking healthy again.
    pub threshold_healthy: u32,
    /// HTTP path to probe (default: "/"). Its status doesn't matter.
    pub path: String,
}

/// Global Wrapper configuration (from node.toml [ingress] section).
pub struct WrapperConfig {
    /// Whether Wrapper is enabled on this node.
    pub enabled: bool,
    /// HTTP listener port (default: 80).
    pub http_port: u16,
    /// HTTPS listener port (default: 443).
    pub https_port: u16,
    /// Operator-supplied certificate PEM path.
    pub tls_cert_path: Option<PathBuf>,
    /// Operator-supplied private-key PEM path.
    pub tls_key_path: Option<PathBuf>,
    /// Default drain timeout for rolling deploys.
    pub drain_timeout: Duration,
    /// Global default rate limit (applied to routes without explicit config).
    pub default_rate_limit: Option<RateLimitConfig>,
    /// Active health probe configuration. PLANNED as a config field: the
    /// probe loop runs with `HealthProbeConfig::default()` today.
    pub health_probe: HealthProbeConfig,
    /// PLANNED — not a real config field today. The TLS minimum is rustls's
    /// default (1.2+); there is no `min_tls_version` key.
    pub min_tls_version: TlsVersion,
}

#[derive(Clone, Copy)]
pub enum TlsVersion {
    Tls12,
    Tls13,
}
```

---

## 5. Operations

### 5.1 Request Routing

Every inbound HTTPS request follows this path:

```
1.  TCP accept on port 443
2.  TLS handshake (rustls)
    - SNI hostname extracted
    - A cluster leaf is minted/served only for a configured ingress host;
      an unknown SNI (or none) is served the self-signed default, which a
      hostname-validating client rejects
3.  HTTP/1.1 or HTTP/2 request parsed (via hyper's auto builder). Wrapper's rustls config advertises ALPN `h2, http/1.1`, so browsers and curl negotiate HTTP/2 over TLS. (hyper's auto builder also speaks h2 on cleartext prior-knowledge.)
4.  Host extracted. HTTP/2 uses the `:authority` pseudo-header, which hyper
    puts in the request URI (RFC 9113 §8.3.1); a request whose `Host` header
    names a different host or port is malformed and gets 400. Hosts compare
    case-insensitively, and a missing port means the scheme's default (443
    for https, 80 for http). When the authority is an IP literal (v4 or v6,
    with or without a port) a `Host` header decides instead, so
    `curl -k https://<node-ip>/ -H 'Host: app.example'` routes. HTTP/1.1 uses
    the `Host` header, falling back to the URI's authority. The SNI hostname
    is not used.
5.  Routing table lookup:
    a. Exact match on Host → Vec<PathRoute>
    b. Longest path prefix match → PathRoute
    c. If no match: respond 404 Not Found, or 503 with `Retry-After: 1`
       while a cluster node waits for its first view of the cluster (#3213)
6.  Rate limit check:
    a. Client IP is always the TCP peer address. There is no trusted-proxy
       setting and Wrapper never reads X-Forwarded-For, so behind an HTTP load
       balancer every client shares the balancer's bucket
    b. Check token bucket for (client_ip, route)
    c. If rate limited: respond 429 Too Many Requests with Retry-After header
7.  Backend selection from BackendPool:
    a. Filter to locally_healthy == true
    b. If pool empty: respond 502 Bad Gateway
    c. Select backend by unweighted round-robin (the only strategy implemented; no strategy setting is exposed)
8.  Proxy the request:
    a. Replace the client's `X-Forwarded-For`, `X-Forwarded-Proto`, `X-Forwarded-Host`, `X-Forwarded-Port`, `Forwarded` and `X-Real-IP` with the proxy's own view of the connection, send the client's `Host`, and set `X-Request-ID` to the client's value or a new 128-bit random id. A WebSocket upgrade gets the same headers (F08, #369; §8.4).
    b. Forward the request to backend_addr
    c. Stream the response back to the client
9.  Connection accounting:
    a. Increment active_connections on the selected backend
    b. On response completion: decrement active_connections
    c. If backend is draining and active_connections reaches 0: signal DrainComplete
```

### 5.2 TLS Modes

**Mode: `cluster`**

Used where clients trust the cluster root. On an ingress node with reconstructed
Ingress CA material, the SNI resolver issues and caches a hostname certificate
locally. There is no network CSR round-trip in the current implementation.

**Mode: `explicit`**

Used with `tls_cert` and `tls_key` in the node's `[ingress]` configuration.
This is the public-certificate path in v1. The same pair serves all explicit
routes on that node, so its SANs must cover every advertised host. `cluster`
hosts on the same listener keep their Ingress CA leaves.

**Mode: omitted / `none` / `off` / `disabled`**

The application route is served as plain HTTP. There is deliberately no
implicit TLS default.

### 5.3 ACME Certificates (#1667, being built)

> The plan is [`docs/plans/archive/2026-11-06-plan-f08-acme.md`](../plans/archive/2026-11-06-plan-f08-acme.md). It's built in four steps: (1) the account and the challenge route, with Pebble in CI; (2) issuance and serving on every node; (3) renewal, ARI and the `relish wtf` checks; (4) a run against Let's Encrypt staging on the appliance lab. Steps 1 to 3 are on the `0-4-0/acme` branch; step 4 is a lab run, not code.

**Who does what.** The leader is the cluster's one ACME client (`bun::acme::AcmeLeader`, a loop every node runs and only the leader acts in). It holds one account per cluster, places one order per host at a time, and writes each HTTP-01 challenge into council state. Every node answers the challenge on port 80 from its own replica, so the CA can validate against whichever node the host's DNS points at. HTTP-01 only: every node already listens on 80, and TLS-ALPN-01 or DNS-01 would add code to the TLS hot path or a DNS provider API per provider.

**The settings live in council state** (`DesiredState::acme.settings`), seeded by the first leader whose `[ingress]` names an `acme_contact`, as `[gitops]` seeds GitOps. Every later leader uses the cluster's settings, never its own file, so a leader change never switches CA; a node whose file disagrees logs so once. The settings are the directory URL (Let's Encrypt production unless `acme_directory` says otherwise; it must be `https`), the contact email, and, optionally, extra roots to trust for the TLS connection to the directory (`acme_ca_root`, a PEM file the seeding node reads; a test CA like Pebble serves its directory under its own root). Configuring a contact is agreeing to the CA's terms of service on the cluster's behalf. `relish apply` refuses a `tls = "acme"` route while the cluster has no settings, saying what to set, and refuses an `acme` route whose host isn't a DNS name (no IP addresses, single labels or wildcards).

**The account** is created by the leader the first time a `tls = "acme"` route exists, not before, because Let's Encrypt limits new accounts per address. instant-acme generates a P-256 key; the serialised credentials are sealed with the cluster's wrapping key (HKDF info `reliaburger-acme-account-wrap-v1`) before they reach Raft, and only the account URL is stored in clear. A settings change that names another directory drops the account, and the leader makes a new one; `relish acme --set` warns when that reissues every host, and its audit record carries the old and new directory and contact. A contact change for the same directory updates the account at the CA. A failed creation or opening backs off from 30 seconds, doubling to an hour, and is recorded in council state (`AcmeChange::AccountFailed`), which `relish acme` and `relish wtf` (`acme-no-account`) show; a missing wrapping key counts as one. An account the CA created whose record didn't reach council state is kept in memory and written again, never created twice. The directory URL may not carry a user name or password, and the transport fetches nothing off the directory's https origin, so a CA's answer can't point the leader at an internal address. Unsealed keys are wiped from memory once used (`zeroize`).

**The client** is [instant-acme](https://github.com/djc/instant-acme) 0.8 with `ring`, not its default aws-lc, and without its hyper-rustls transport: `wrapper::acme::client` implements instant-acme's `HttpClient` trait over the crate's shared reqwest builder, so the CA is trusted against the bundled Mozilla roots plus the cluster's `acme_ca_root`, the same way every other outbound call is. Responses are capped at 1 MiB and each request at 30 seconds.

**A challenge** (`AcmeChallenge { host, key_authorization, expires_at_unix }`, keyed by token) is written with `RaftRequest::Acme(AcmeChange::AddChallenge)`. Commit, then act: `CouncilChallengePublisher` waits until every voter's log holds the entry (at most ten seconds; a voter that slow is probably down), then half a second for followers to apply it, before telling the CA the challenge is ready. Each node's state machine publishes the applied ACME state on a `watch` channel, and the ingress reads challenges from it, so a node answers as soon as it applies the entry. The leader withdraws every challenge it published when the order ends, however it ends. One it never withdraws (a leader that died mid-order) stops being answered after ten minutes; adding the next challenge prunes every one expired as of its creation, which every replica reads from the entry, and each leader tick withdraws expired ones too. Council state holds at most 64 challenges, and tokens must be base64url of 22 to 128 characters. Expiry is checked on each node's own clock against the leader's, so clocks a few minutes apart shorten or stretch a challenge's ten minutes by as much. No order URL is kept: a new leader starts a fresh order, and the old one expires at the CA. Before it tells the CA a challenge is ready, and before it sends the CSR, the leader checks it still leads, so a deposed leader stops mid-order.

**One order** (`wrapper::acme::order::order_certificate`) creates the order for one DNS name, skips any authorisation the CA already holds as valid (Pebble reuses half of them, Let's Encrypt some), publishes and readies the HTTP-01 challenge for the rest, polls the order for up to 90 seconds, finalises with a CSR for a fresh P-256 key, and downloads the chain. The returned key never prints through `Debug`.

**Issuance.** Each tick, the leader looks for the first `acme` host that needs an order (`wrapper::acme::schedule::needs_order`): no certificate, a certificate from another directory, or one two-thirds of the way through its life, and no failure backoff still running. It runs one order at a time for the whole cluster. A certificate goes into council state with `AcmeChange::Certificate`: the chain as PEM, and the key sealed under `reliaburger-acme-certificate-key-wrap-v1`. A failure goes in with `AcmeChange::Failed`: the error, how many in a row, and when to try again, from one minute doubling to six hours. The leader logs `acme: ordering a certificate for <host> from <directory>`, then `acme: stored a certificate for <host>, valid until <time>` or `acme: the order for <host> failed (<n> in a row), retrying in <s>s: <error>`.

**Serving.** Each node's ingress follows the same `watch` the challenges come from (`wrapper::acme::serving::AcmeCertificates`). When the stored certificates change, it unseals their keys off the runtime, once, and swaps in a map from host to rustls `CertifiedKey`; a handshake only looks a host up. `RouteCertResolver` gives a `tls = "acme"` host its stored certificate while it's valid, and otherwise the cluster Ingress CA's leaf (the Ingress CA resolver mints for `acme` hosts for this), so a host whose order hasn't worked yet is served with a browser warning rather than not at all. With neither, it gets the self-signed certificate and one warning. Renewal is the same path: the leader orders a fresh certificate at two-thirds, the new one replaces the old in council state, and every node switches on its next handshake.

**Renewal by ARI.** Right after a certificate is stored, and then as often as the CA's `Retry-After` says (clamped to between a minute and a day), the leader asks the CA's ACME Renewal Information endpoint ([RFC 9773](https://www.rfc-editor.org/rfc/rfc9773.html)) for the certificate's suggested renewal window and records it beside the certificate (`AcmeChange::RenewalInfo`). Renewal is then due in the middle of that window, which lets a CA bring renewals forward, ahead of a mass revocation say; RFC 9773 suggests a random point, but a cluster is one client placing one order at a time, so the midpoint is as good and keeps the schedule testable. A CA without ARI is never asked again, and the two-thirds rule applies. A renewal order names the certificate it replaces (`replaces`, RFC 9773 §5) when the CA speaks ARI, so the CA can tell it from a new certificate.

**Rate limits.** instant-acme doesn't return a CA's `Retry-After` with its errors, so our transport records the latest one sent with a 429 or 503 (`client::RetryAfterHint`). Let's Encrypt's limits are per account and per registered domain, so a limit on one host pauses the whole CA: the leader records `AcmeChange::PauseCa` and makes no order, account request or ARI check until it ends; a new leader honours it. Backoff for a host or the account lives in council state and in the leader's memory, and the later of the two wins, so a write that fails or is refused never turns into a CA request every tick. A host's backoff is timed from when its order ended. A renewal never names an expired certificate in `replaces`, and an order the CA refuses because of `replaces` (`alreadyReplaced`, from an order a dead leader left behind) is placed again without it.

**Tidying.** Hosts no route asks for any more lose their failure records at once and their certificates once they expire; a host whose `tls = "explicit"` route outranks its `acme` one is never ordered for. A certificate is stored only over an older one from the same CA, never a newer one, and is served only under a name it carries.

**`relish acme`.** `relish acme` prints the directory, contact, account URL and each `acme` host's dates, renewal point and last failure (`GET /v1/acme`, read-only, no key material). `relish acme --set <node.toml>` replaces the cluster's settings from a file's `[ingress]` section, reading `acme_ca_root` on the operator's machine and sending it as PEM (`POST /v1/acme/settings`, admin; a follower forwards it to the leader). A new directory drops the account and the leader makes one with the new CA.

**`relish wtf`.** The `acme` check reads `GET /v1/acme` from the node it's connected to. A routed host with no certificate whose last order failed is a critical `acme-no-certificate`, with the CA's error. A certificate with seven days or less left, or expired, is a critical `acme-expiring`. One that passed its renewal point a third of its remaining life ago, without a replacement, is an `acme-renewal-overdue` warning: the leader renews at that point, so by then something is stopping it.

**Nodes with no Raft seat (#2751).** A worker past the council's voters holds no replica, so it gets the ACME state the way it gets its API tokens and CRL: in the leader's security view (`/v1/cluster/security-view`), which it fetches every five seconds. The view carries the settings, the pending challenges and the certificates with their sealed keys, but not the account, which only the leader uses. Adopting a view publishes its ACME state on the same `watch` a voter's apply does, so the worker's ingress answers challenges and serves certificates exactly as a voter's. A worker may be a refresh behind, and a fetch can take ten seconds, so once the voters hold a challenge the leader asks every node's plain listener for it, with the real `Host`, until each answers (`bun::acme::IngressProbe`, at most 20 seconds). The nodes come from the gossip directory, at this cluster's ingress port; a node that refuses the connection has no ingress, or is down, and is left out. A worker asks for the view with the ACME generation it holds, and the leader leaves the ACME state out when it's unchanged, so workers don't download every certificate every five seconds.

**Limits.** No external account binding (EAB), which some CAs (ZeroSSL, Google) require: Let's Encrypt doesn't. The ingress listens on IPv4 only, so a host's AAAA record must point at the nodes or be absent, or a CA validating over IPv6 fails. Not done yet: rolling the account key, deactivating the account, and a `wtf` warning for a host routed for long with neither a certificate nor a failure.

#### Testing against Pebble

[Pebble](https://github.com/letsencrypt/pebble) is Let's Encrypt's test CA. `make test-acme` runs `tests/acme_pebble.rs` against it: `scripts/pebble/fetch.sh` downloads the pinned release (v2.10.3) for macOS on Apple silicon or Linux, checks each archive's SHA-256, and caches `pebble` and `pebble-challtestsrv` under `~/.cache/reliaburger/pebble/`. Each test generates a fresh root and serves Pebble's directory under it, runs `pebble-challtestsrv` as Pebble's DNS server so every name resolves to 127.0.0.1, and sets Pebble's `httpPort` to the ingress's plain listener.

To try it by hand on a cluster:

1. Run Pebble somewhere every node can reach, with the nodes' ingress on port 80 (Pebble's `httpPort` is 5002 by default; set it to 80 in its config, or give the nodes `[ingress] http_port = 5002`). Point Pebble's DNS (`-dnsserver`) at a resolver that answers the test host with a node's address; `pebble-challtestsrv -defaultIPv4 <node address>` does. Set `PEBBLE_VA_NOSLEEP=1` to skip its random validation delay.
2. Take the root Pebble's *directory* is served under: the `certificate` in its config was signed by it. With Pebble's own test files, that's `test/certs/pebble.minica.pem` in its repository.
3. In every council node's `node.toml`, before the cluster starts:

   ```toml
   [ingress]
   enabled = true
   acme_directory = "https://pebble.lab.internal:14000/dir"
   acme_contact = "ops@example.com"
   acme_ca_root = "/etc/reliaburger/pebble.minica.pem"
   ```

   The leader seeds the cluster's settings from this on its first tick, and logs `acme: seeded the cluster's ACME settings from this node's [ingress]`. The settings are seeded once; change them later with `relish acme --set node.toml`.
4. Apply an app with an `acme` route:

   ```toml
   [app.shop]
   image = "nginx:alpine"
   port = 80

   [app.shop.ingress]
   host = "shop.example.com"
   tls = "acme"
   ```

5. Look for, on the leader's stderr: `acme: created the cluster's account https://…/my-account/1 with https://…/dir`. A failure logs `acme: creating an account with …: <the CA's problem>; retrying in 30s`. Pebble's own log shows the account, the order, and `Validation … status valid` once the challenge was fetched from a node. Then `acme: ordering a certificate for shop.example.com from https://…/dir` and `acme: stored a certificate for shop.example.com, valid until …`; Pebble's log shows the HTTP-01 validation as valid. `curl --cacert <Pebble's issuing root> --resolve shop.example.com:443:<node address> https://shop.example.com/` then succeeds against every node. Before the certificate is stored, the host is served the cluster Ingress CA's leaf, so that `curl` fails with an unknown issuer. Pebble's issuing root comes from its management port, `GET https://<pebble>:15000/roots/0`, and changes every time Pebble starts.

### 5.4 Certificate Renewal (required follow-up)

Renewal and reload ship (§3.4): the cluster resolver renews a leaf at the
midpoint of its validity, operator files are re-read every second, and both
keep the last valid certificate, never past its expiry, while a refresh fails.
What's still missing is expiry telemetry and a check that fails loudly when a
required certificate can't be refreshed. Today a refused file reload logs one
line on stderr, and a failed cluster renewal logs nothing.

### 5.5 Connection Draining

Connection draining is the mechanism that ensures zero-downtime rolling deploys. The drain protocol between Wrapper and Bun:

```
Bun (deploy coordinator)                  Wrapper
         │                                    │
         │ DrainBackend{instance_id, timeout}  │
         │──────────────────────────────────►  │
         │                                    │  Move backend from active → draining
         │                                    │  Stop routing NEW requests to backend
         │                                    │  Wait for in_flight connections to close
         │                                    │
         │                    (connections close naturally)
         │                                    │
         │  DrainComplete{instance_id}        │
         │◄──────────────────────────────────  │
         │                                    │
         │ (Bun stops the old container)      │
```

**Drain timeout behaviour:**

- Default: 30 seconds (configurable per app via `drain_timeout` in the deploy config).
- The drain timeout is a per-deploy-step timeout, not a global timeout. Each instance being replaced gets its own full drain window.

> **Forced termination on timeout is implemented for HTTP; WebSocket parity is a
> follow-up.** When the deadline expires with connections still open, Wrapper now
> fires the drain entry's `terminate` token. Of the protocol below, HTTP items 2
> and 3 ship (a new request to a terminating backend gets `503`; an in-flight
> response stops mid-stream, closing the connection). Item 1 ships in a
> shorter form: Wrapper sends the Close frame and closes, without waiting for
> the client's half of the close handshake (F08, #369).
>
> 1. WebSocket connections: send a WebSocket Close frame (opcode 0x08) with status 1001 (Going Away), within one second, then close.
> 2. HTTP connections: send a 503 response if the request is mid-stream, then close.
> 3. Idle keep-alive connections: closed once the backend goes away.

**Coordination with rolling deploys:**

The rolling deploy process (Section 13) proceeds one instance at a time (configurable via `max_surge`). Wrapper's drain is step 2 of each instance replacement. The deploy doesn't proceed to the next instance until the current drain is complete (or timed out). This ensures that the app never drops below `replicas - max_surge` healthy instances at any point during the deploy.

### 5.6 WebSocket Upgrade Handling

> **Status: shipped and tested.** WebSocket upgrade proxying is fully implemented in `src/wrapper/websocket.rs` (`handle_websocket_upgrade`), wired into the request path in `src/wrapper/proxy.rs`, and covered end-to-end by `tests/suite/ingress.rs` (`ingress_proxies_websocket_handshake_and_bytes`, which drives a real client through the proxy to a raw WebSocket backend and asserts the `101` / `Sec-WebSocket-Accept` relay and byte echo). The `websocket` route flag gates it.

When Wrapper receives a request with `Connection: Upgrade` and `Upgrade: websocket` headers:

1. Wrapper validates the `Sec-WebSocket-Key` header is present.
2. Wrapper selects a backend from the pool (same algorithm as HTTP).
3. Wrapper forwards the upgrade request to the backend.
4. If the backend responds with `101 Switching Protocols`, Wrapper enters bidirectional byte-level proxying (no HTTP framing). Any other final status (a `401`, `403`, `429`, a redirect) is relayed to the client with its end-to-end headers and up to 64 KiB of its body, read within what is left of the 30 s handshake deadline (#2470). A connect failure, a handshake timeout, an unparsable head or another `1xx` status gets `502`.
5. The connection is tracked as `is_websocket: true` in the connection tracker.
6. WebSocket connections are long-lived. At a drain deadline the splice sends the client a Close 1001 (Going Away) frame, then closes both sockets (§5.5). A WebSocket to a backend on another node gets that Close as soon as this node withdraws the backend, since the other node stops it on its own clock (#2712).

Wrapper doesn't inspect or modify WebSocket frames. It operates as a transparent TCP proxy after the upgrade handshake.

### 5.7 Rate Limiting

Rate limiting uses a per-client-IP token bucket algorithm. Each node keeps its
own buckets, so the limit is per node, per client IP: behind an L4 balancer that
spreads one client over N nodes, that client gets up to N times the rate.

```rust
fn check_rate_limit(
    state: &RateLimiterState,
    client_ip: IpAddr,
    config: &RateLimitConfig,
) -> Result<(), Duration> {
    let mut bucket = state.buckets
        .entry(client_ip)
        .or_insert_with(|| TokenBucket {
            tokens: config.burst as f64,
            last_refill: Instant::now(),
            config: config.clone(),
        });

    let elapsed = bucket.last_refill.elapsed().as_secs_f64();
    bucket.tokens = (bucket.tokens + elapsed * config.requests_per_second)
        .min(config.burst as f64);
    bucket.last_refill = Instant::now();

    if bucket.tokens >= 1.0 {
        bucket.tokens -= 1.0;
        Ok(())
    } else {
        let wait = Duration::from_secs_f64(
            (1.0 - bucket.tokens) / config.requests_per_second
        );
        Err(wait) // Retry-After duration
    }
}
```

Rate limiter state is per-node (not cluster-wide). Each node independently rate-limits based on the traffic it receives. This is simple and avoids distributed state, but means that a client hitting N nodes gets N times the rate limit. For most deployments behind an external load balancer, this is acceptable because the LB pins clients to nodes.

**Garbage collection:** Every 60 seconds, a background task removes token buckets that haven't been accessed in the last 5 minutes, preventing unbounded memory growth from unique client IPs.

Per-route rate limits are configured in the app spec:

```toml
[app.api.ingress]
host = "api.myapp.com"
path = "/v1"
tls = "cluster"
rate_limit_rps = 100
rate_limit_burst = 200
```

If no per-route limit is configured, the global default from `node.toml` applies. If no global default is configured, no rate limiting is applied.

### 5.8 Routing Table Updates from Reporting Tree

The reporting tree delivers state changes through this pipeline:

```
Backend instance starts/stops/fails health check on some node
  → That node's Bun agent reports to its council member
  → Council member aggregates and reports to the leader
  → Leader disseminates updated state back down the tree
  → Each node's Bun agent receives the update
  → Bun updates the local service map (BPF hash map)
  → Bun publishes a notification on the watch channel
  → Wrapper receives the notification
  → Wrapper rebuilds affected BackendPool entries
  → New routing table is swapped in under the RwLock write lock
```

**Publication failure handling:** A rebuild installs every valid route and reports the invalid ones (unsupported TLS mode, a zero rate or burst, a rate whose default burst overflows) with their namespace and app. Every caller treats that report as a warning: the route is skipped and logged, and the rest of the table, along with the catalogue generation it came with, is published. Before 0.2.1 the two cluster publication paths treated it as fatal and refused the whole catalogue generation, so one bad app froze discovery and ingress cluster-wide (#700).

End-to-end latency for a routing table update: typically 1-3 seconds, dominated by the reporting tree aggregation interval. During this window, Wrapper may still route to a backend that has just become unhealthy. The active health probe (5-second interval) provides a secondary safety net.

---

## 6. Configuration

### 6.1 Node-Level Configuration (`node.toml`)

```toml
[ingress]
# Whether Wrapper is enabled on this node. Default: false.
enabled = true

# HTTP listener port. Serves plain routes and HTTPS redirects.
# Default: 80.
http_port = 80

# HTTPS listener port. Primary traffic port.
# Default: 443.
https_port = 443

# Optional operator-supplied PEM files. Configure both or neither.
# Required by routes using tls = "explicit".
tls_cert = "/etc/reliaburger/ingress/fullchain.pem"
tls_key = "/etc/reliaburger/ingress/private-key.pem"

# Requests in flight at once, WebSockets included; past it, 503.
# This counts requests, not connections. Default: 10000.
max_connections = 10000

# Connections both listeners hold open between them; one accepted past
# it is closed at once (#2383). Default: 32768.
max_open_connections = 32768

# TLS handshakes in progress from one client address; past it, that
# client's next connection is dropped (#2383). Default: 16.
max_tls_handshakes_per_source = 16

# Largest request body forwarded on a route that sets no
# `max_request_body`, and the most any route's may be (413 past it), and the bytes the bodies being read may
# hold between them (503 past it); each holds at most its first MiB, and
# the rest streams (#2381, #1215). Defaults: 10 MiB and 256 MiB.
max_request_body_bytes = 10485760
request_body_budget_bytes = 268435456

# ACME for tls = "acme" routes (#1667, §5.3). The leader seeds the cluster's
# settings from these once; acme_directory and acme_ca_root need a contact.
# Default directory: Let's Encrypt production.
acme_contact = "ops@example.com"
acme_directory = "https://acme-v02.api.letsencrypt.org/directory"
# Extra roots to trust for the directory's TLS, e.g. Pebble's. Optional.
# acme_ca_root = "/etc/reliaburger/pebble.minica.pem"

# NOTE: the keys below are PLANNED, not parsed today. The section refuses
# unknown keys, so uncommenting one stops Bun at startup.
#   - `drain_timeout` would set a node-wide default drain timeout. Today
#     each app's `[app.<name>.deploy] drain_timeout` (default 30s) is the
#     only one.
#   - `rate_limit_rps` / `rate_limit_burst` would set a node-wide default
#     rate limit per client IP. Today only routes that set their own are
#     limited.
#   - `min_tls_version` does not exist as a config key. The TLS minimum is
#     not configurable; rustls 0.23's default (TLS 1.2+) applies, so 1.0/1.1
#     are rejected, but there is no key to force 1.3-only.
#   - the `health_probe_*` keys would tune the Wrapper-local active health
#     probe (§3.3). The probe runs today, but only with its built-in
#     defaults (5s interval, 2s timeout, GET "/").
# drain_timeout = "30s"
# rate_limit_rps = 1000
# rate_limit_burst = 2000
# min_tls_version = "1.2"
# health_probe_interval = "5s"
# health_probe_timeout = "2s"
# health_threshold_unhealthy = 3
# health_threshold_healthy = 2
```

### 6.2 App-Level Configuration (app spec TOML)

```toml
[app.web.ingress]
# Hostname to route to this app. Required.
host = "myapp.com"

# Path prefix to match. Default: "/" (match all paths).
path = "/"

# TLS mode. Omit for plain HTTP; use "cluster" or "explicit" for HTTPS.
tls = "explicit"

# Whether to allow WebSocket upgrades on this route. Default: false.
websocket = false

# Per-route rate limit (requests per second per client IP). Default: none.
# rate_limit_rps = 100
# rate_limit_burst = 200

# How long the backend may send nothing, before its response head or
# between body chunks (#1215). Default: 60s, at most 1h. A model route that
# thinks for a minute before its first token sets minutes here.
idle_timeout = "60s"

# Largest request body (413 past it). Default: the node's
# `max_request_body_bytes`, which is also its ceiling: a node clamps a larger
# value and records a warning event. Bodies over 1 MiB stream, so the node
# setting can be large.
# max_request_body = "256Mi"

[app.web.deploy]
# Drain timeout for this app during rolling deploys. Default: 30s.
drain_timeout = "30s"
```

### 6.3 Configuration Validation

Wrapper validates ingress configuration at deploy time:

- **Duplicate host/path:** If two apps declare the same `(host, path)` combination, the deploy is rejected with a clear error message.
- **Unsupported TLS mode:** `relish apply` and `relish lint` refuse `auto` and unknown values (`validate_app` calls `wrapper::routing::validate_ingress`, the same check the rebuild runs). Supported values are `cluster`, `explicit`, `acme`, and the plain-HTTP aliases. An `acme` route's host must be a DNS name, and `relish apply` refuses one while the cluster has no ACME settings (§5.3).
- **Rate limit:** `rate_limit_rps = 0`, `rate_limit_burst = 0`, and a rate too large to double into the default burst are refused the same way.
- **Idle timeout and body limit:** an `idle_timeout` that is zero, over an hour or not a whole number of seconds, minutes or hours, and a `max_request_body` that is zero or not a byte size, are refused the same way.
- **Invalid hostname:** Hostnames are validated against RFC 952 (alphanumeric, hyphens, dots, no wildcards in v1).
- **Path format:** Paths must start with `/` and not contain query strings or fragments.

---

## 7. Failure Modes

| Failure | Detection | Impact | Recovery |
|---|---|---|---|
| **Invalid route** | Refused at apply and lint; a spec that predates the check is caught when a routing-table rebuild parses its TLS mode or rate limit | That one route is skipped and logged with its namespace and app; every other route and the catalogue generation install normally. | Reapply the app with `cluster`, `explicit`, or a plain-HTTP alias and a positive rate. |
| **Backend pool empty** | All backends removed from the service map, or marked locally unhealthy by Wrapper's active probe | Route returns 502 Bad Gateway for all requests. | Automatic: backends re-appear when the service map marks them healthy or new instances are scheduled. Wrapper re-adds them within seconds. |
| **Certificate expiry** | Currently detected by clients, not by Wrapper | Clients reject the connection. | Restart before a cluster-issued leaf expires, or rotate the configured operator files and restart. Automatic detection, telemetry and hot rotation are required follow-up work. |
| **Slow draining** | In-flight connections exceed `drain_timeout` | Deploy step is delayed up to `drain_timeout`. On expiry Wrapper fires the drain's terminate token: new requests to that backend get `503`, in-flight HTTP responses stop mid-stream and close, and WebSockets get a Close 1001 frame, then close (§5.5). | Increase `drain_timeout` if the app has legitimately long-running requests. For WebSocket apps, set a higher timeout or implement reconnection logic in the client. |
| **Ingress CA resolver unavailable at startup** | Bun can't reconstruct the Ingress CA material and logs a warning | The HTTPS listener uses its self-signed development certificate; `cluster` doesn't meet its production trust contract on that node. | Restore council/wrapping material before enabling ingress, or configure an explicit certificate pair. A future capability gate should reject placement on such a node. |
| **Port 80/443 already in use** | `bind()` returns `EADDRINUSE` | Wrapper cannot start. Bun logs the error and retries every 30 seconds. | Operator must free the ports or reconfigure Wrapper to use alternative ports. |
| **rustls handshake failure** | Client sends unsupported TLS version or cipher suite | Connection dropped during handshake | Client-side fix (upgrade TLS version). Wrapper logs the failure at debug level to avoid log flooding. |
| **Upstream connection refused** | Backend process crashed between service-map update and request routing | Wrapper retries the request on up to two other backends, because a connection that never opened is safe to replay (§3.3). It returns 502 only when every candidate refuses. A 5xx from a backend that did answer is returned as-is. | Automatic: the backend is dropped from the pool when the service map marks it unhealthy; subsequent requests pick a healthy backend. Bun's container supervision restarts the crashed process. |
| **Pooled connection closed by the backend** | The backend's keep-alive idle timeout closed a connection just as Wrapper reused it | Idempotent requests, and requests whose body was never sent, are retried once on a fresh connection; a streamed `POST` answers 502 rather than risk running twice. | Automatic. Wrapper's 50 s pool idle timeout sits under common backend keep-alive defaults, so the race is rare. |
| **Failover address holder dies** | The leader stops hearing its renewals | Traffic to the address goes nowhere until another node takes it: about 8 to 10 s, more if a client or router ignores gratuitous ARP. Established connections to the dead node are lost. | Automatic after `LEASE + MARGIN` (7 s); the new holder announces the address |
| **Failover address taken by another device** | The holder's probe hears another MAC | No node holds the address; `relish wtf` names the MAC | Operator moves the device or picks another address; the leader retries every 30 s |
| **Failover address removed from the interface** (systemd-networkd reconfiguring the link) | The holder's once-a-second check | Up to a second of refused connections | Automatic: the holder adds it back with what's left of its lease |

---

## 8. Security Considerations

### 8.1 TLS Configuration

Wrapper uses `rustls` (a memory-safe TLS implementation) with the following defaults:

- **Minimum TLS version:** TLS 1.2. This is rustls 0.23's default, not a configurable setting — there is no `min_tls_version` key today (that is planned). TLS 1.0/1.1 are rejected, but forcing TLS 1.3-only is not currently possible via config.
- **TLS 1.3 cipher suites (preferred):**
  - `TLS_AES_256_GCM_SHA384`
  - `TLS_AES_128_GCM_SHA256`
  - `TLS_CHACHA20_POLY1305_SHA256`
- **TLS 1.2 cipher suites (when TLS 1.2 is enabled):**
  - `TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384`
  - `TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384`
  - `TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256`
  - `TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256`
  - `TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256`
  - `TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256`
- **ECDH groups:** X25519, secp256r1, secp384r1.
- **No support for:** TLS 1.0, TLS 1.1, RC4, 3DES, CBC-mode ciphers, RSA key exchange (non-ECDHE). These are structurally impossible with rustls, which doesn't implement them.

Wrapper doesn't currently fetch or staple OCSP responses. Cluster-issued certificates have no public OCSP responder. Operators using explicit certificates must account for the client behaviour they require.

### 8.2 ACME Account Security

The cluster owns one ACME account. Its key is generated on the leader, sealed
with the cluster's wrapping key before it reaches Raft, and unsealed only by a
leader about to talk to the CA; nodes that answer challenges never need it, since a
key authorisation isn't a secret. Each certificate key is sealed the same way
under its own HKDF info. Key rollover and deactivation (instant-acme supports
both) have no command yet; until they do, an operator who suspects the key
starts a cluster with a fresh account by pointing `acme_directory` at the CA
again in a new cluster.

### 8.3 Rate Limiting Against DDoS

Wrapper's rate limiting is a first line of defense, not a complete DDoS mitigation solution. It protects backends from moderate traffic spikes and prevents a single client IP from monopolizing resources.

Limitations:

- Per-node, not cluster-wide. A distributed attack hitting all nodes bypasses per-node limits.
- IP-based only. Cannot rate limit by API key, user identity, or other application-level attributes.
- Doesn't protect against volumetric attacks that saturate network bandwidth before reaching Wrapper.

Below the rate limiter, the listeners bound what a flood can cost Bun itself (#2383). The two listeners share a cap on open connections (`max_open_connections`, 32,768); a connection accepted past it is closed before it costs a task. `max_connections` (10,000) is a separate cap on requests in flight. The TLS listener allows 512 handshakes in progress, and at most `max_tls_handshakes_per_source` (16) from one client address, so one host opening silent sockets can't keep every slot full. When `accept` fails because the process is out of file descriptors or kernel memory (`EMFILE`, `ENFILE`, `ENOBUFS`, `ENOMEM`), every accept loop in `sesame::connection` and the ingress pauses 100 ms instead of retrying at once: the pending connection stays queued, so an immediate retry fails the same way and spins a core. The API and registry listeners share the back-off but have no connection cap, except a lite node's API, which holds at most 256 connections (`NodeProfile::api_max_connections`, #2561).

For production deployments facing DDoS risk, operators should place a dedicated DDoS mitigation service (Cloudflare, AWS Shield, etc.) in front of the cluster. Wrapper's rate limiting protects against application-layer abuse, not network-layer floods.

### 8.3.1 The Failover Address Answers the Ingress Only

The perimeter (`src/firewall/rules.rs`) drops anything sent to a failover address except TCP to the ingress ports, before the rule that lets cluster members reach every port, so the address published in DNS never answers on the management API, DNS or the cluster ports, whoever asks. ICMP passes, for ping and neighbour discovery.

### 8.4 Header Security

Wrapper sets these on every proxied request and WebSocket upgrade, from its own view of the connection (`forwarded_headers` and `UpstreamRequest::build` in `src/wrapper/proxy.rs`, `build_upgrade_request` in `src/wrapper/websocket.rs`):

- `Host` and `X-Forwarded-Host`: the host the client asked for, as it sent it (its `Host` header, or the HTTP/2 `:authority`), never the backend's address (#2404).
- `X-Forwarded-For`: the TCP peer's address. It replaces anything the client sent; there is no chain.
- `X-Forwarded-Proto`: `http` or `https`, the listener the request arrived on.
- `X-Forwarded-Port`: the port of that listener.
- `X-Real-IP`: the TCP peer's address.
- `X-Request-ID`: the client's own if it sent a non-empty one, otherwise 32 random hex digits (a random `u128`, not a UUID).

Wrapper drops these from client requests (`is_forwarded_header`), so a backend can trust the values above: `X-Forwarded-For`, `X-Forwarded-Proto`, `X-Forwarded-Host`, `X-Forwarded-Port`, `Forwarded` and `X-Real-IP`. It also drops the hop-by-hop set, anything the client's `Connection` header names, and the node dashboard's session cookie.

There is no trusted-proxy setting. Behind another proxy or a load balancer, the backend sees that proxy's address in `X-Forwarded-For` and `X-Real-IP`, and the rate limiter buckets every client behind it together (§5.1 step 6a).

---

## 9. Performance

### 9.1 Request Latency Overhead

Wrapper adds latency at two points:

| Phase | Expected Overhead | Notes |
|---|---|---|
| TLS handshake (full) | 1-3 ms | Dominated by ECDHE key exchange. TLS 1.3 requires one fewer round-trip than TLS 1.2. Amortized to zero for keep-alive connections. |
| TLS handshake (resumption) | 0.1-0.5 ms | Session tickets (TLS 1.3 PSK) are enabled by default. |
| HTTP parsing + routing | 10-50 us | In-memory routing table lookup. Negligible for typical route counts (<1000). |
| Proxy overhead (per request) | 50-200 us | Memory copies between client and backend sockets. hyper's zero-copy streaming minimizes this. |
| Rate limit check | 1-5 us | One shard's lock, a `HashMap` lookup and token bucket arithmetic. |

**Total added latency per request (steady state, keep-alive connection):** 60-250 microseconds. This is well below the typical application response time (1-100 ms) and isn't a practical bottleneck.

### 9.2 Concurrent Connection Capacity

Wrapper uses tokio's async I/O model. Each connection is a lightweight task (~256 bytes of stack), not an OS thread. Expected capacity:

- **10,000 concurrent connections per node** with no special tuning (default tokio runtime).
- **100,000+ concurrent connections per node** with OS-level tuning (`ulimit -n`, `net.core.somaxconn`, `net.ipv4.tcp_max_syn_backlog`).

Connection memory overhead: approximately 8 KB per connection (TLS session state + hyper buffers + tracking metadata). At 100,000 connections, this is ~800 MB of memory.

### 9.3 TLS Handshake Cost

TLS handshakes are CPU-intensive (ECDHE key exchange). Approximate throughput on a modern CPU core:

- **ECDHE-P256 full handshakes:** ~5,000/second per core
- **TLS 1.3 PSK resumption:** ~20,000/second per core
- **X25519 key exchange:** ~8,000/second per core

For most deployments, keep-alive connections amortize the handshake cost. The handshake rate becomes a bottleneck only under connection storms (e.g., CDN cache purge causing thousands of new connections per second). TLS 1.3 session tickets are enabled by default to minimise full handshakes.

### 9.4 Routing Table Rebuild Cost

Routing table rebuilds (triggered by service map changes) are O(n) where n is the number of ingress routes. For a cluster with 500 routes, the rebuild takes ~50 microseconds. The table is swapped under a `tokio::sync::RwLock` write lock; the rebuild is computed off to the side and the lock is held only for the brief pointer swap, so request-path readers are not meaningfully blocked.

---

## 10. Testing Strategy

### 10.1 TLS Termination Testing

| Test Case | Method |
|---|---|
| TLS 1.3 handshake completes successfully | Integration test: connect with rustls client configured for TLS 1.3 only. Verify connection succeeds and negotiated protocol is TLS 1.3. |
| TLS 1.2 handshake completes when permitted | Integration test: connect with TLS 1.2 client. Verify success when `min_tls_version = "1.2"`, failure when `min_tls_version = "1.3"`. |
| TLS 1.0/1.1 rejected | Integration test: connect with TLS 1.0/1.1 client. Verify handshake failure. |
| SNI-based certificate selection | Integration test: configure two routes with different hostnames and certificates. Connect with different SNI values. Verify correct certificate is served. |
| Unconfigured / missing SNI | Connect with an SNI that has no route, and with no SNI. Verify the self-signed default is served (not a minted cluster leaf) and nothing is cached, so an arbitrary SNI can't drive CA signing. |
| Certificate hot-swap | Load a certificate, verify it is served. Replace with a new certificate. Verify new certificate is served without connection drops. |
| ACME HTTP-01 challenge response | Unit tests (`wrapper::acme::state`, `wrapper::proxy`): only a token in council state, under its own host, before it expires, on the plain listener, is answered; every other path redirects. `make test-acme`: Pebble validates the host by fetching the challenge from the ingress. |
| ACME renewal | Unit tests (`wrapper::acme::schedule`, `wrapper::acme::client`, `relish::wtf::diagnose`): the ARI window wins over two-thirds, `Retry-After` is recorded from a 429, and the three `wtf` findings fire at their thresholds. `make test-acme`: with 30-second certificates, the leader records Pebble's ARI window and renews on its own, every node switches to the new certificate, and requests to all three nodes, each on a fresh TLS connection, never fail. CI runs `make test-acme` in the `ACME against Pebble` job. |
| ACME issuance and serving | Unit tests (`wrapper::acme::schedule`, `wrapper::acme::serving`, `wrapper::tls`): when a host is ordered for, that a stored certificate is served only inside its validity, and that an `acme` host gets the cluster leaf until then. `make test-acme`: on a three-node council over TCP Raft, the leader orders on its own, Pebble validates against a follower's ingress, and all three nodes serve the certificate to a client that trusts only Pebble's root. |
| Cluster CA certificate signing | Integration test: submit a CSR to a mock council member. Verify the returned certificate is valid and signed by the Ingress CA. |
| Expired certificate detection | Unit test: load a certificate with `not_after` in the past. Verify renewal is triggered immediately. |
| Certificate cache persistence | Integration test: provision a certificate, restart Wrapper, verify the certificate is loaded from disk without re-provisioning. |

### 10.2 Routing Correctness

| Test Case | Method |
|---|---|
| Exact host match | Request to `Host: myapp.com` routes to the correct backend pool. |
| Host mismatch returns 404 | Request to `Host: unknown.com` returns 404. |
| No 404 before the first view | A cluster node's table answers an unknown host 503 with `Retry-After` until its first cluster view lands, then 404 (`an_unknown_host_answers_503_until_the_first_cluster_view_lands`; in `make test-cluster`, `a_joining_node_answers_503_not_404_until_its_routes_arrive`). |
| Longest path prefix match | Routes `/api` and `/api/v2` both exist. Request to `/api/v2/users` matches `/api/v2`, not `/api`. |
| Root path match | Route with `path = "/"` matches `/anything`. |
| Backend round-robin | Send N requests. Verify backends are selected in round-robin order. |
| Backend least-connections *(planned)* | Once `LeastConnections` is implemented: configure it, send concurrent requests, verify selection by lowest active connection count. Not testable today — only unweighted round-robin exists. |
| Empty backend pool → 502 | Remove all backends from a route. Verify 502 response. |
| Routing table update | Add a new backend to the service map. Verify it starts receiving requests within 5 seconds. |
| Concurrent routing table swap | Send a continuous stream of requests while triggering a routing table rebuild. Verify no requests are dropped or return errors. |

### 10.3 Drain Behaviour Verification

| Test Case | Method |
|---|---|
| Graceful drain completes | Start a slow request (5-second response time). Initiate drain. Verify the slow request completes. Verify DrainComplete is signaled after the response finishes. |
| Drain timeout forces RST | Start a request that never completes (blocked server). Initiate drain with 2-second timeout. Verify the connection is RST after 2 seconds. Verify DrainComplete is signaled. |
| No new requests to draining backend | Initiate drain on a backend. Send 100 new requests. Verify zero requests reach the draining backend. |
| WebSocket drain sends Close frame | `drain_deadline_closes_a_websocket_before_releasing_ownership` checks that the deadline sends a live WebSocket Close 1001, then closes it (F08). `closing_a_draining_backends_websockets_sends_close_1001_at_once` checks that `close_websockets` does the same inside a 30 s drain, and `durable_consumer_waits_for_http_and_websocket_release_then_recovers_receipt_retry` that withdrawing a remote backend closes its WebSockets but not its HTTP requests (#2712). |
| Rolling deploy end-to-end | Deploy a new version of an app with 3 replicas. Send continuous traffic during the deploy. Verify zero failed requests (5xx responses). Verify all instances are eventually replaced. |

### 10.4 Rate Limiting

| Test Case | Method |
|---|---|
| Under limit: all requests pass | Send 50 RPS with a 100 RPS limit. Verify zero 429 responses. |
| Over limit: excess requests rejected | Send 200 RPS with a 100 RPS limit. Verify approximately 50% of requests receive 429. |
| Burst capacity | Send 200 requests simultaneously with burst=200, rps=100. Verify all 200 pass. Immediately send 1 more. Verify 429. |
| Retry-After header | Trigger a 429. Verify `Retry-After` header is present and contains a valid duration. |
| Per-IP isolation | Two clients at different IPs. One exceeds the limit. Verify the other is unaffected. |
| Bucket garbage collection | Send requests from 10,000 unique IPs. Wait 5 minutes. Verify memory is reclaimed. |

### 10.5 Streaming (#1215)

`tests/suite/ingress_streaming.rs` runs each against a real proxy on loopback:

| Test Case | Method |
|---|---|
| Slow first byte | A backend waits 1.5 s before answering. A route with `idle_timeout = "3s"` gets the answer; one with `"1s"` gets 504 in under 1.5 s. (The issue's 90 s against 30 s, scaled down.) |
| Pause between chunks | A 1.5 s pause between two chunks cuts a stream on a 1 s route. |
| Server-sent events | The test hands the backend one event at a time and waits for the client to get it before sending the next, so a buffering proxy deadlocks. |
| Large streamed upload | 50 MiB through a route with a 64 MiB limit on a node that allows 64 MiB, with a 4 MiB node budget; the backend must see 3 MiB before the client sends past its fourth. |
| 413 over the route limit | A declared 3 MiB body and a chunked body that grows past 2 MiB both get 413 on a `2Mi` route. |
| Node cap | A route asking for `64Mi` on a node whose `max_request_body_bytes` is 2 MiB refuses a 3 MiB body with 413. |
| Client disconnect | A raw backend reports whether the proxy closed its connection after the client hung up, before the first byte and mid-stream. |

### 10.6 WebSocket

| Test Case | Method |
|---|---|
| Upgrade handshake success | Send an HTTP Upgrade request. Verify 101 response and bidirectional data flow. |
| Non-WebSocket route rejects upgrade | Send an Upgrade request to a route with `websocket = false`. Verify 400 or routing proceeds without upgrade. |
| Bidirectional data flow | Establish a WebSocket. Send data in both directions. Verify integrity. |
| Large frames | Send 64 KB WebSocket frames. Verify correct delivery. |

---

## 11. Prior Art

### 11.1 nginx

The most widely deployed reverse proxy. Configuration is file-based (declarative but static). TLS certificate management is manual or delegated to external tools (certbot). Reload (`nginx -s reload`) replaces worker processes gracefully but requires external orchestration to trigger. nginx has excellent performance characteristics but requires significant operational overhead for dynamic environments.

**What we learn:** nginx's worker-per-core architecture demonstrates that per-connection threading is unnecessary for high-concurrency proxying. Wrapper uses tokio's async model to achieve similar concurrency with less complexity.

**What we do differently:** Wrapper's routing table is dynamic (updated from the reporting tree in seconds). nginx requires a config file reload. Wrapper handles TLS provisioning natively; nginx delegates to certbot.

### 11.2 Traefik

A cloud-native reverse proxy designed for dynamic service discovery. Traefik watches orchestrator APIs (Kubernetes, Docker, Consul) and updates its routing table automatically. It supports automatic HTTPS via ACME.

- Architecture reference: [Traefik documentation](https://doc.traefik.io/traefik/)

**What we borrow:** Traefik's model of auto-discovering backends from an orchestrator's API and dynamically updating routes. Wrapper does the same, but reads from the reporting tree and service map rather than the Kubernetes API.

**What we do differently:** Traefik is a standalone process that must be deployed, configured, and updated separately. Wrapper is built into the Reliaburger binary. Wrapper's ACME support (§5.3) is cluster-coordinated: one account and one order per host, placed by the leader, with every node answering the challenge from council state, instead of each node running its own client against one hostname.

### 11.3 HAProxy

The gold standard for high-performance load balancing. HAProxy supports advanced load balancing algorithms, connection draining, health checking, and rate limiting. Its configuration is powerful but complex.

**What we learn:** HAProxy's connection draining model (soft-stop) directly inspired Wrapper's drain protocol. HAProxy's active + passive health checking model (agent checks + HTTP checks) is the basis for Wrapper's dual health source design.

**What we do differently:** HAProxy requires manual configuration of backends. Wrapper discovers backends automatically. HAProxy doesn't handle TLS certificate provisioning.

### 11.4 Envoy

A high-performance proxy designed for service mesh architectures. Envoy uses xDS (discovery service) APIs to receive configuration dynamically from a control plane.

- Architecture reference: [Envoy xDS protocol](https://www.envoyproxy.io/docs/envoy/latest/api-docs/xds_protocol)

**What we learn:** Envoy's xDS model demonstrates the value of separating the proxy data plane from the configuration control plane. Wrapper achieves a similar separation: the reporting tree is the control plane that pushes routing state to Wrapper's data plane.

**What we do differently:** Envoy's xDS is a complex gRPC-based protocol with multiple resource types (CDS, EDS, LDS, RDS). Wrapper's configuration source is the service map, a single flat data structure already maintained by Bun. No additional protocol or API is needed.

### 11.5 Caddy

A web server with automatic HTTPS as a first-class feature. Caddy provisions TLS certificates via ACME (HTTP-01, DNS-01, TLS-ALPN-01) automatically for any hostname it serves. No configuration is required beyond specifying the hostname.

- ACME implementation reference: [Caddy's automatic HTTPS](https://caddyserver.com/docs/automatic-https)

**What we may borrow later:** Caddy demonstrates that automatic certificate lifecycle can be a good product default once its issuer, challenges, renewal and failure behaviour are complete. Wrapper doesn't expose that promise in v1.

**What we do differently:** Caddy is a standalone web server. Wrapper is embedded in the orchestrator binary and already has a `tls = "cluster"` mode for clients that trust Reliaburger's root. Its ACME support (§5.3) has the leader place one order per host for the whole cluster, so nodes don't race each other into the CA's rate limits.

---

## 12. Libraries & Dependencies

All dependencies are Rust crates compiled into the single `reliaburger` binary.

| Crate | Version (min) | Purpose | Notes |
|---|---|---|---|
| [`hyper`](https://crates.io/crates/hyper) | 1.x | HTTP/1.1 and HTTP/2 server and client implementation | Used for both the listener (server) and the backend proxy connection (client). Provides streaming body support for efficient proxying. |
| [`rustls`](https://crates.io/crates/rustls) | 0.23.x | TLS implementation | Memory-safe TLS. No OpenSSL dependency. Supports TLS 1.2 and 1.3. SNI-based certificate selection via `ResolvesServerCert`. Session tickets for TLS 1.3 PSK resumption. |
| [`tokio`](https://crates.io/crates/tokio) | 1.x | Async runtime | Multi-threaded runtime with work-stealing scheduler. Provides `TcpListener`, `TcpStream`, timers, channels, and task spawning. Already used throughout the Bun agent. |
| [`instant-acme`](https://crates.io/crates/instant-acme) | 0.8.x | ACME (RFC 8555) client for `tls = "acme"` | Pure Rust on tokio, P-256 account keys, ARI, serialisable credentials. Built with `ring` and without its hyper-rustls transport; `wrapper::acme::client` gives it the crate's reqwest client instead. |
| [`tokio-tungstenite`](https://crates.io/crates/tokio-tungstenite) | 0.24.x | WebSocket protocol implementation | Used by the API/CLI clients (`bun/api`, `relish`). Wrapper itself does *not* use it: it detects upgrades by hand on raw headers (`is_websocket_upgrade`) and, after the handshake, proxies at the raw TCP level. |
| [`rcgen`](https://crates.io/crates/rcgen) | 0.14.x | X.509 certificate generation | Used for the development certificate and cluster-CA leaf certificates. |
| [`webpki`](https://crates.io/crates/webpki) *(candidate, not currently a direct dependency)* | To decide | Deferred certificate validation | Reassess with ACME and explicit-certificate validation work. |
| [`rustls-pemfile`](https://crates.io/crates/rustls-pemfile) | 2.x | PEM file parsing | Used to load certificates from disk cache and from operator-provided manual certificate files. |

---

## 13. Open Questions

### 13.1 HTTP/3 Support (QUIC)

HTTP/3 (over QUIC) provides benefits including 0-RTT connection establishment, multiplexed streams without head-of-line blocking, and connection migration across network changes. Adding HTTP/3 support to Wrapper would require:

- A QUIC implementation crate (e.g., `quinn` or `s2n-quic`).
- UDP listener on port 443 (in addition to the TCP listener).
- `Alt-Svc` response header advertising HTTP/3 availability.
- QUIC-specific connection tracking and drain logic.

**Decision status:** Deferred to a future version. HTTP/3 adoption is growing but HTTP/1.1 + HTTP/2 cover the vast majority of production traffic today. The hyper ecosystem is actively working on HTTP/3 support (`hyper` + `h3` + `quinn`), and we should adopt it once the stack stabilizes.

**Risk of deferral:** Low. No production workload currently requires HTTP/3. Clients that support HTTP/3 gracefully fall back to HTTP/2.

### 13.2 gRPC Proxying

gRPC uses HTTP/2 with specific framing conventions (trailers, streaming, content-type `application/grpc`). Wrapper doesn't proxy gRPC today, not even unary calls. It accepts HTTP/2 from clients, but its upstream client is HTTP/1.1 only (`http_client::builder` sets `http1_only`, and both of the proxy's clients in `bind_proxy_with_tls` start there), and gRPC needs HTTP/2 end to end.

Known concerns:

- gRPC trailers must be forwarded correctly (hyper handles this, but needs verification).
- gRPC client-side load balancing may conflict with Wrapper's backend selection.
- gRPC health checking protocol (`grpc.health.v1.Health`) is different from HTTP health checking.
- Long-lived gRPC streams interact with connection draining (similar to WebSocket, but using HTTP/2 GOAWAY instead of WebSocket Close).

**Decision status:** Not supported. gRPC needs an HTTP/2 upstream client first, then a dedicated test suite (unary and each kind of streaming) before it can be documented as supported.

### 13.3 Custom Middleware / Header Injection

Some users will want to inject custom headers (e.g., `X-Request-ID`, `X-Trace-ID`, custom authentication headers) or run custom logic (e.g., request logging, authentication, request transformation) at the ingress layer.

Options under consideration:

1. **Header rules in app spec:** Simple `add_headers` and `remove_headers` fields in the ingress config. Already partially designed in the `HeaderRule` data structure.
2. **Lua scripting:** Embed a Lua interpreter (e.g., `mlua` or `rlua`) for custom request/response processing. Precedent: nginx's `access_by_lua`, HAProxy's Lua integration.
3. **WASM plugins:** Run user-provided WebAssembly modules for request processing. Precedent: Envoy's WASM filter chain.
4. **No middleware:** Keep Wrapper simple. Custom logic belongs in the application or in a sidecar.

**Decision status:** Option 1 (header rules) is planned for v1. Options 2-4 are deferred. The principle of "do less, but do it well" suggests that Wrapper should remain a focused reverse proxy, not an extensible middleware platform.

### 13.4 Wildcard and Regex Host Matching

The current design supports exact host matching only. Some deployments need:

- Wildcard hosts: `*.myapp.com` matches `a.myapp.com`, `b.myapp.com`, etc.
- Regex paths: `/api/v[0-9]+/users` instead of prefix-only matching.

**Decision status:** Deferred. Wildcard host matching is a likely v2 addition (common use case for multi-tenant SaaS). Regex path matching adds complexity and performance cost (regex evaluation per request) and should be evaluated carefully.

### 13.5 Mutual TLS (Client Certificate Authentication)

Some internal services require clients to present a valid certificate (mTLS at the ingress layer, distinct from Sesame's inter-node mTLS). This requires:

- Configuring a trusted client CA per route.
- Extracting client identity from the certificate and passing it to the backend (e.g., via `X-Client-CN` header).

**Decision status:** Deferred. The infrastructure for this exists in Sesame's PKI hierarchy, but the ingress-layer mTLS configuration and identity extraction haven't been designed.
