title: Ten years of Kubernetes lessons, in one binary
description: Miko Pawlikowski's keynote at SREday London, 24 September 2026, introducing Reliaburger 0.1.0: ten years of Kubernetes scars, building an orchestrator with Claude and Codex, and a closer look at gossip and service discovery.
footer: reliaburger.com · SREday London · 24 September 2026
template: plain
date: 2026-09-24
kind: keynote
event: SREday London
speaker: Miko Pawlikowski
youtube: https://youtu.be/Xyrp7GnXEWo
---
@layout title
@notes Hi, I'm Miko. For the next half hour I'm going to tell you about a burger. Well, sort of. Reliaburger is a container orchestrator. It's free, it's open source, and version 0.1.0 came out today. But I'll start with the stuff that made me build it.

# Reliaburger

Ten years of Kubernetes lessons, in one binary

![A burger, stacked](assets/burger-still.webp)

:::tags
Miko Pawlikowski
SREday
:::
---
@layout plain
@kicker Before your first container hits production
@gravy curious: Nine things. I counted. Twice.
@notes Hands up if you've ever had to set up Kubernetes for real. Not a tutorial, the real thing that someone's going to page you about. Keep them up if this list looks familiar. A distro, a CNI, an ingress controller, cert-manager, Prometheus, Grafana, Loki, ArgoCD, Harbor. That's nine things. Each has its own upgrade cycle, its own config language and its own ways of breaking. And none of them is your app. You haven't deployed anything yet.

## You install all of this:

:::tags
A distro
A CNI
Ingress
cert-manager
Prometheus
Grafana
Loki
ArgoCD
Harbor
:::

None of them is your app.
---
@layout statement
@dark
@kicker 01

## Who's this guy?

And why should you listen to him
---
@layout plain
@kicker Late 2015
@notes Late 2015. Kubernetes 1.0 is a few months old, and we're evaluating it at work. It's small. It's promising. You can read most of it in a weekend. Nobody really knows what a Pod is yet, including, I suspect, some of the people who wrote it.

## We're evaluating Kubernetes 1.0

Small. Promising.

Nobody knows what a Pod is yet.
---
@layout plain
@kicker March 2016
@gravy look-up: Twenty metres. I could manage that.
@notes Then in March 2016 the first European KubeCon turned up in London. About 20 metres from our office. We literally walked over. 1.2 came out the week after. So I've been on the inside for most of Kubernetes' life. I watched it grow from something you could hold in your head to something nobody can. Remember that bit, because it's kind of the whole talk.

## The first European KubeCon was 20 metres from our office

**20m** office door to KubeCon, London

Kubernetes 1.2 shipped the week after.
---
@layout plain
@kicker The years after
@notes After that I ran platform teams on top of Kubernetes. Upgrades, outages, reviewing other people's YAML. I've been the person in the meeting who says "well, it depends". And for the last few years I've been writing a mini book called Everything Wrong with Kubernetes. It's not a hate letter. Kubernetes works, and millions of containers run on it every day. It's more a list of scars. Here are a few.

## Platform teams, pagers, and a list of scars

:::cards
^ 1
### Ran platform teams
on top of Kubernetes

^ 2
### Upgrades, outages, YAML reviews
I've been the person who says “it depends”

^ 3
### Wrote a mini book
*Everything Wrong with Kubernetes*
:::
---
@layout statement
@dark
@kicker 02

## Everything wrong with Kubernetes

The five-minute version
---
@layout plain
@kicker Scar #1
@gravy sniff: Eleven. And a CRD lurking.
@notes Scar number one: the concepts. Say I want to run a web app. Three copies, a health check, a domain name. Here's what I end up touching: a Deployment, which makes a ReplicaSet, which makes Pods. A Service and its Endpoints. An Ingress. A ConfigMap and a Secret. An HPA if I want it to scale. That's before anyone writes a CRD. And someone always writes a CRD. None of these is hard on its own. The trouble is that you need all of them in your head at once, just to say "run my web app".

## How many objects does it take to run a web app?

:::tags
Deployment
ReplicaSet
Pod
Service
Endpoints
Ingress
ConfigMap
Secret
HPA
PVC
ServiceAccount
:::

…and that's before you've written a CRD.
---
@layout plain
@kicker Scar #2
@notes Scar number two: batteries sold separately. More than half of Kubernetes users run more than eleven separate components. Every one of them has its own release schedule and its own compatibility matrix. So your platform team spends its time on the compatibility matrix rather than on your product. I know, because that was my job. "Just use k3s!" I love k3s, it's a great piece of engineering. But it makes Kubernetes smaller, not simpler. Same API, same YAML, same learning curve. You've shrunk the binary. The concepts are exactly the same size.

## Batteries sold separately

**57%** of Kubernetes users run more than 11 separate components

Spectro Cloud, 2024
---
@layout plain
@kicker Scar #3
@notes Scar number three. We've spent ten years telling people to treat servers like cattle, not pets. Then we built a control plane that's the most pampered pet in the building. If you lose etcd quorum, you're restoring from a backup. At 3am. Hoping somebody tested that backup. Your apps are probably still running, but you can't touch them.

## The control plane is a pet

Lose etcd quorum and you're restoring from backup.

At 3am. Hoping the backup works.
---
@layout plain
@kicker Scar #4
@gravy yawn: Archaeology. Wake me at the iptables.
@notes Scar number four. Someone pings you: "why can't service A talk to service B?" So you go digging. DNS. Endpoints. kube-proxy. iptables rules, thousands of them. CNI logs. NetworkPolicy. Then shrug. It's archaeology. You're brushing dust off layers of other people's decisions.

## “Why can't A talk to B?”

:::tags
DNS
Endpoints
kube-proxy
iptables
CNI logs
NetworkPolicy
A shrug
:::

Debugging is archaeology.
---
@layout statement
@dark
@notes So I kept adding chapters to the book. And at some point you have to stop complaining and build the thing. The problem was that I knew what I wanted, but "a container orchestrator" isn't a weekend project. It's a decade of work for a team. I had evenings. And then AI happened.

## At some point you have to stop writing about it

and build the thing.
---
@layout statement
@dark
@kicker 03

## Then AI happened

What building it with Claude and Codex was actually like
---
@layout plain
@kicker 2026
@notes Here's how it actually went. February: I didn't write any code. I spent the first couple of months on a whitepaper and design docs, with Claude poking holes in the ideas. "What happens when the leader dies halfway through a deploy?" "How does this work at ten thousand nodes?" It's a really good sparring partner for that. April: I started coding. Or vibe coding, if you like. After work, evenings and weekends. Later Codex joined in. Two models, same rules. I'll get to the rules in a minute. And today: v0.1.0.

## How it went

:::cards
^ Feb
### Whitepaper and design docs
Claude pokes holes in my ideas

^ Apr
### Vibe coding after work
Evenings and weekends

^ Summer
### Codex joins
Two models, same rules

^ Today
### v0.1.0
Released this morning
:::
---
@layout plain
@kicker The job changed
@gravy side-eye: Another diff. How surprising.
@gravy-class wide
@notes The biggest surprise wasn't the code. It was what happened to my job. Before, most of my head was in the code. Typing was the slow bit, and the design sort of happened while I typed. Now I barely write code. My job is picking the right ideas, keeping the direction straight, and then reviewing. Lots and lots of reviewing. You'd think that's easier. It isn't. Reviewing is more tiring than writing. At least for me. When you write code yourself, it cements in your brain. You struggled with it, so you remember it. When you review code, you're reading something that never had the time to settle in. And I forget a lot between sessions. I'd sit down on Tuesday evening and the first twenty minutes would be "wait, how does this bit work again?" Code I'd approved on Sunday. Also, it never stops. The machine doesn't get tired. There's always another diff. So if anyone tells you AI makes this effortless: it moves the effort, it doesn't remove it.

## Reviewing is more tiring than writing

:::cards
### The job moved
From writing code to picking ideas, setting direction and reviewing

### It hasn't cemented
I'm reading code I never had time to understand

### I forget between sessions
Every evening starts with “wait, how does this work?”

### It never stops
There's always another diff waiting
:::
---
@layout plain
@kicker As the models got better
@notes How I reviewed changed a lot over those months, mostly because the models kept getting better. The first month I read every single line. Then I was scanning every line. Then I was mostly reading the tests, because the tests are the spec. If the tests say the right thing and they pass, I don't need to read every line of the implementation. These days I mostly test end to end. Does it actually work on a real cluster? That last step only works if you've set things up right. Which brings me to what I learned.

## How I reviewed, month by month

:::cards
^ Month one
### Every line

^ Getting comfortable
### Scanning every line

^ Tests are the spec
### Just the tests

^ Does it actually work?
### Just end to end
:::
---
@layout plain
@kicker Rules 1 and 2
@gravy walk: I iterated. Slowly. Mostly sideways.
@notes Rule one: iterate hard on the right abstraction. That's why I spent two months on design docs before writing any code. Changing an idea in a doc costs you an evening. Changing two hundred thousand lines built on the wrong idea costs you the project. The models will happily build on whatever you give them, good or bad, and they'll do it fast. So a bad abstraction gets you to a dead end faster. Rule two: know what you're talking about. You've all seen the videos: "I built a Kubernetes clone in one prompt". Sure. It's a demo. It runs a container on the happy path. What happens when the leader dies halfway through a rolling deploy? When a node comes back after a partition with stale state? When the disk fills up? That's where all the real work is. And you only know to ask about it if you've been paged for it. Ten years of scars turned out to be the most useful thing I brought.

## Think first. Know your domain.

:::cards
### Iterate hard on the abstraction
Two months of design docs before any code. Changing an idea is cheap. Changing 200k lines built on the wrong idea isn't.

### Know what you're talking about
“Build me Kubernetes” gets you a nice demo. The hard part is the failure modes, and you only spot those if you've lived through them.
:::
---
@layout plain
@kicker Rule 3
@notes Rule three: set up the rules before the code. Tests first, always. The model writes the failing test, I read the test, and then it makes the test pass. If I only have time to read one thing, I read the test. Then CI, so running the tests isn't a matter of trust. "I ran the tests and they all pass" is the model's favourite sentence, and it's not always true. Then an end-to-end test that barely does anything on day one. Start a node, deploy one thing, check it's up. Every week it does a bit more. Here's the SRE lesson. At one point an audit found a bunch of features that had great unit tests, all green, and were never actually wired into the running system. The library worked. Nothing called it. The end-to-end runs are what caught it. Turns out AI makes the same mistakes as my old teams, just faster.

## Set up the rules before the code

:::cards
### Tests first
Always. No exceptions.

### CI
A way to run them that isn't “trust me”

### End-to-end test
Does almost nothing on day one. Grows every week.
:::

Green unit tests lie. The end-to-end run caught what they missed.
---
@layout plain
@kicker Rule 4
@gravy box: A layer, just in case. I kept the box.
@notes Rule four: fight complexity creep. Hard. Every model I used regularly wanted to 10x the codebase. Why use a well-tested crate when you could write your own? Why not add an abstraction layer, just in case? Why fix the bug when you could redesign the subsystem? It's exactly like a brilliant new grad. Very smart, very fast, and no scar tissue. They haven't yet had to maintain the clever thing at 3am. So a big part of my job was saying no. Use the library. Do the simple thing. Delete that.

## Fight complexity creep

- Every model regularly wanted to 10x the codebase.
- Write it from scratch instead of using a library.
- Add a layer “just in case”.

:::note
Just like a hotshot new grad.
:::
---
@layout plain
@kicker Rule 4, in practice
@notes Rule four was fighting complexity creep. Here's the other half of that: most of this system is other people's code, and that's the point. tokio does the async runtime. openraft does Raft, which is the single hardest algorithm in here. rustls and ring do TLS and crypto, and you never, ever write your own crypto. rcgen and x509-parser handle certificates, which are a swamp. redb is the embedded store that holds the Raft log durably. datafusion is my favourite. That's a whole SQL engine, and it's why you can query your metrics with SQL instead of learning another query language. axum and hyper do HTTP. ratatui gives us the terminal UI basically for free. aya loads the eBPF programs from Rust. age encrypts the secrets. serde and clap do config and the command line, and they're boring, which is exactly what you want. 57 direct dependencies, 708 crates once you count everything underneath. All maintained by someone who cares more about that problem than I do. This is where the model and I disagreed most often. It would cheerfully offer to write a TLS handshake, or a little Raft, or its own metrics query language. Every single time, the answer was no. Use the library.

## What I didn't have to write

:::label Dependencies | What I didn't write
| Library | What it is | Why |
|---|---|---|
| tokio | Async runtime | Threads, timers, the lot |
| openraft | Raft consensus | The hardest algorithm here |
| rustls + ring | TLS and crypto | Never write your own |
| rcgen + x509-parser | The PKI | Certificates are a swamp |
| redb | Embedded store | Durable Raft log on disk |
| datafusion | SQL engine | That's how you query metrics |
| axum + hyper | HTTP | API, dashboards, registry |
| ratatui | Terminal UI | The TUI, for free |
| aya | eBPF loader | Kernel plumbing from Rust |
| age | Encryption | Secrets at rest |
| serde + clap | Config and CLI | Boring. Perfect. |
| oci-distribution | Registry client | Speaks Docker Hub |
:::

**57 direct dependencies. 708 crates in the lockfile.** All of it maintained by someone else.
---
@layout plain
@kicker The other side
@notes So what did we actually write? Mustard, the gossip layer, is ours, and that's the one that needed justifying. Rule four says use the library, so what happened? Rust doesn't have an equivalent of HashiCorp's memberlist, the Go library that everyone uses for this. There's a crate called foca, and it's decent. We evaluated it, and the design doc still carries the decision. Three things we needed that didn't fit: messages that stay a fixed size no matter how big the cluster gets, our own piggyback payload riding along on every ping, and HMAC on every datagram. All three are the core of how this scales to ten thousand nodes, and all three mean reaching inside the protocol rather than sitting on top of it. SWIM is also a small protocol. The paper is clear, and the core is about a thousand lines. So we wrote it: about six thousand lines now, with the tests. That's the exception that proves rule four. You write it yourself when the thing you need is the part the library abstracts away. Not because it looks fun. It always looks fun. Meat, the scheduler, is ours, because placement is the one thing nobody can do for you. It's your policy. Onion's eBPF programs are ours: about 390 lines of C, plus the glue that keeps the kernel maps honest. And then the biggest one, which doesn't have a name: the joins. How all of it fits together. Who owns what, what happens when a lease expires, who cleans up after a node dies halfway through something. That's where nearly all the bugs lived, and it's where I spent nearly all of my review time. Write the part that's yours. Borrow the rest. That's not an AI lesson, it's just engineering, but the machines make it much easier to forget.

## So what's actually ours?

:::cards
### Mustard
SWIM gossip. There's a crate for it. We wrote our own anyway, and had to justify it.

### Meat
The scheduler. Placement is the one thing nobody can do for you.

### Onion
The eBPF programs, and the glue that keeps the maps honest.

### The joins
How all of it fits together: leases, ownership, recovery, who cleans up after whom.
:::

Write the part that's yours. Borrow the rest.
---
@layout plain
@kicker The receipt
@gravy burger: Ten pounds for the domain. Worth it.
@notes So what did it cost? About 200 hours of my time. Nine months of Claude at ninety quid a month, that's 810. Three months of Codex, another 270. And ten quid for the domain, which is the only part I'm really proud of. That comes to about a thousand pounds and 200 hours for roughly 220 thousand lines of Rust, in about 1,200 commits. Three years ago that would have been a team of five for two years. I honestly don't know what to make of that yet.

## What did it cost?

:::cards
### 200h
of my time

### £810
Claude, 9 months × £90

### £270
Codex, 3 months × £90

### £10
the domain
:::

**£1,090** and 200 hours, for ~220k lines of Rust.
---
@layout statement
@dark
@kicker 04

## So what did I build?

Every scar, and what Reliaburger does about it
---
@layout plain
@kicker Fixes scar #2
@notes So what did I build? Remember the nine things from the start? Here they are again, compiled into one binary. The agent's called bun and the CLI's called relish. Gossip, scheduler, service discovery, ingress, PKI, a registry, metrics, logs, GitOps and a dashboard, all in the box. Nothing to install next to it, and no compatibility matrix, because every version ships together and gets tested together. And yes, everything is named after a part of a burger. No, I'm not sorry.

## One binary. Batteries included.

:::label Parts | One binary
| Part | What it is |
|---|---|
| Bun | the node agent |
| Relish | the CLI and TUI |
| Mustard | gossip |
| Meat | scheduler |
| Onion | eBPF service discovery |
| Wrapper | ingress |
| Sesame | PKI and mTLS |
| Pickle | image registry |
| Mayo | metrics |
| Ketchup | logs |
| Lettuce | GitOps |
| Brioche | web dashboard |
:::

Yes, everything is named after a burger part. No, I'm not sorry.
---
@layout plain
@kicker Fixes scar #1
@gravy peek: I counted. Then I lay down.
@notes Scar one was concepts. Here's a web app in Reliaburger. That's the whole thing. It's TOML, not YAML. Three replicas, a memory range, a health check, a domain name and autoscaling. In Kubernetes that's a Deployment, a Service, an Ingress, a certificate and an HPA, at a minimum. There are seven resource types in total. If you want something on every node, you say replicas equals star. There's no separate DaemonSet concept to learn. And TLS on the ingress is on by default. You don't have to ask for it.

## Apps, not pods

```code app.web
[app.web]
image    = "myapp:v1.4.2"
replicas = 3
port     = 8080
memory   = "128Mi-512Mi"
[app.web.health]
path = "/healthz"
[app.web.ingress]
host = "myapp.com"
[app.web.autoscale]
min = 2
max = 10
```

That's a Deployment, a Service, an Ingress, a certificate and an HPA.

- 7 resource types in total
- replicas = "*" replaces DaemonSets
- TLS on by default
---
@layout plain
@kicker Fixes scar #3 · Mustard
@notes Right, let's geek out a bit. Two parts of Reliaburger I'm proudest of: how the nodes find each other, and how the packets get where they're going. Scar three was the pet control plane. In Kubernetes, every kubelet talks to the API server, and the API server talks to etcd. etcd is Raft, and Raft is brilliant, but it doesn't scale past single digits of voters. So you build a special, precious control plane around it. Reliaburger splits the problem into three layers, and each one only does the thing it's good at. At the bottom, Mustard. That's gossip, and every node takes part. It answers two questions: who's alive, and who's the leader. It's UDP, a round every 500 milliseconds, and the messages are small and bounded. Gossip scales to tens of thousands of nodes. In the middle, the council: three to seven nodes running Raft. It holds the desired state, meaning what you asked for, and elects the leader. Heartbeats every 150 milliseconds, and elections time out after one to two seconds. On top, reporting: what's actually running where. Every node reports to the leader every five seconds, over mTLS. The key thing: Raft never has to talk to all the nodes. Gossip never has to carry big payloads.

## Three layers, three jobs

:::label Layers | Each does what it's good at
| Layer | Job | Details |
|---|---|---|
| Reporting | What's actually running where | Every node → leader, every 5s, over mTLS |
| Raft council | Desired state. Who's the leader. | 3–7 nodes · 150ms heartbeat · 1–2s election timeout |
| Mustard gossip | Who's alive. Who leads. | All nodes · UDP · 500ms rounds · small, fixed-size messages |
:::

**Why split it?** Raft doesn't scale past single digits. Gossip scales to tens of thousands. So each one only does what it's good at.
---
@layout plain
@kicker SWIM, in one slide
@notes So how do you know a node is dead in a cluster of thousands? You can't have everyone ping everyone. That's N squared, and it melts your network. Reliaburger uses SWIM, a protocol from a 2002 paper out of Cornell. Every 500 milliseconds, each node picks one random peer and pings it. No reply in 200 milliseconds? Maybe the network between us is flaky, so I ask three other nodes to ping it on my behalf. That's the indirect probe. Still nothing? Now it's a suspect, and I tell everyone that. The suspect gets five seconds to object. If it hears the rumour about itself, it bumps its incarnation number and says "I'm alive, and here's proof it's newer than your rumour." That's what stops one packet loss from killing a healthy node. No objection? Dead. The leader reschedules its apps. And here's the bit I love: there are no broadcast messages. All the news, joins, deaths, a new leader, rides along on the pings and acks, up to eight updates per message. Like gossip at an office party, everybody knows everything in a logarithmic number of rounds. In a secure cluster every message is signed with HMAC, keyed from the cluster secret, so you can't just spray fake "node X is dead" packets at the cluster.

## How do you know a node is dead?

:::label SWIM | Failure detection
| Step | What happens |
|---|---|
| PING | Every 500ms, pick a random node |
| No ACK in 200ms? | Ask 3 other nodes to PING it for you |
| Still nothing? | Mark it SUSPECT and gossip that |
| 5 seconds to object | The node can refute: “I'm alive”, with a higher incarnation |
| DEAD | The leader reschedules its apps |
:::

- No broadcasts. News rides along on PINGs and ACKs, up to 8 updates each.
- Everyone hears everything in O(log N) rounds.
- In a secure cluster, every message is signed with HMAC-SHA256.
---
@layout plain
@kicker The council
@dark
@gravy lantern: Elected, apparently. I was not consulted.
@gravy-class wide
@notes Every node runs the same binary. There are no control-plane machines. The council gets elected from ordinary nodes. You have to earn it. If you've labelled your zones, the council spreads across them first, because a council that lives in one rack isn't much of a council. After that, older nodes win, so the box you booted five minutes ago doesn't get handed the keys ahead of one that's been up for a month. When Raft elects a new leader, the news goes out over gossip, so all the other nodes find out without Raft having to talk to them. Then the new leader does something I wish more new managers did: it listens first. It waits until 95% of nodes have reported what they're actually running, or 15 seconds, before it makes any scheduling decisions. So it never acts on half a picture. Lose a majority of the council, and it grows back from healthy nodes. Lose all of it, and you run relish council recover on a survivor, which restores from the last sealed backup. I'll be honest about two things. Full-council recovery needs a human on purpose, because it throws away history, and a person picking which backup to restore is cheaper than an automated tie-break getting it wrong. And today every node reports straight to the leader. The two-level reporting tree for really big clusters is written, but not wired in yet. Through all of it, your apps keep serving traffic. The data plane doesn't care who the leader is.

## The control plane is elected, not installed

:::cards
^ Earned
### Picked from ordinary nodes
New zones first, then the oldest, most stable nodes.

^ Announced
### Raft picks the leader
Gossip tells all the other nodes who won.

^ Humble
### A new leader listens first
Waits for 95% of reports, or 15 seconds.

^ Recoverable
### Lose a majority: it regrows
Lose all of it: relish council recover.
:::

Through all of it, your apps keep serving traffic.
---
@layout plain
@kicker Fixes scar #4 · Onion
@gravy crates: Suspiciously tidy. I will allow it.
@notes Now the networking. Scar four was "why can't A talk to B", and most of that pain comes from the layers. Overlay networks, CNI plugins, kube-proxy and thousands of iptables rules. Reliaburger doesn't have an overlay. Every container gets its own network namespace, and it gets real ports on the host, from a range of fifty thousand per node. No tunnels, no encapsulation, no MTU surprises, no cluster-wide IP space to run out of. If you tcpdump on the host, you see real addresses. So how does the web app find redis, when redis could be on any node, on any port, and move around? With a name, a fake IP address, and about 390 lines of C running inside the kernel.

## No overlay. No CNI. No kube-proxy.

:::cards
### Own network namespace
for every container

### Real host ports
from 10000–60000 on each node

### No tunnels
no MTU surprises, no cluster IP space to run out of
:::

**So how does web find redis?** With a name, a fake IP, and about 390 lines of C running inside the kernel.
---
@layout plain
@kicker One connection, step by step
@notes Let's follow one connection. The web app wants redis in the payments namespace. It calls getaddrinfo on redis.payments.internal, like any app would. Bun runs a small DNS responder, and it answers from the service map with a virtual IP. Every service gets one, from 127.128 slash 16. That's inside the loopback range on purpose: if anything ever goes wrong, those packets physically can't leave the machine. Then the app calls connect() on that virtual IP. This is where the magic happens. There's an eBPF program attached to the cgroup, on the connect hook. It catches the syscall before any packet exists, looks up the virtual IP in a map, picks a healthy backend, and rewrites the destination to the real host and port. Say 10.0.1.5, port 30891. The app gets a plain, direct TCP connection to the backend. It has no idea any of this happened. There's no proxy in the data path. No sidecar, no kube-proxy, no userspace hop per packet. It's a hash lookup at connect time and then the kernel gets out of the way. And because the program lives in the kernel, if Bun crashes, existing connections carry on, and new ones still go to the backends the map already knows about.

## What happens when web calls redis

:::label Connection | web to redis
| Step | Call | What happens |
|---|---|---|
| 1 | getaddrinfo("redis.payments.internal") | Bun's DNS responder answers from the service map |
| 2 | 127.128.0.42 | A virtual IP per service, in the loopback range, so it can't leak onto the network |
| 3 | connect(127.128.0.42, 6379) | An eBPF hook on the cgroup catches the syscall |
| 4 | 10.0.1.5:30891 | The kernel rewrites it to a healthy backend. Direct TCP. |
:::

**No proxy in the data path.** If Bun crashes, connections keep flowing.
---
@layout plain
@kicker Inside the hook
@notes Here's the actual hook, trimmed down. It's C, compiled to eBPF, and Bun loads it from Rust using a library called aya. Not a virtual IP? Then it's regular egress, and we check the egress allowlist if the app has one. Then a fault check. That's Smoker, the chaos engine. It can drop a percentage of connections using the kernel's random number generator, or partition two apps completely. Same hook, a few lines. Then the backend lookup. If the caller is in a different namespace, the firewall map has to say yes, or the app gets EPERM. That's namespace isolation, with no NetworkPolicy and no CNI that may or may not support it. Then round-robin a healthy backend and rewrite the address. So one hook, at one point in the kernel, does service discovery, the firewall and fault injection. In Kubernetes those are three different projects.

## One hook, three jobs

```code connect4.bpf.c
SEC("cgroup/connect4")
if ((dst_ip & VIP_MASK) != VIP_PREFIX)
    return egress_allowed(...);
fault = lookup(&fault_connect_map, ...);
if (fault && roll < fault->probability)
    return 0;          /* EPERM */
val = lookup(&backend_map, &key);
if (src_ns != val->namespace_id &&
    !allowed(&firewall_map, ...))
    return 0;          /* EPERM */
/* round-robin a healthy backend */
ctx->user_ip4  = backend->host_ip;
ctx->user_port = backend->host_port;
```

:::cards
### Discovery
Virtual IP → healthy backend

### Firewall
Namespace isolation, allow_from, egress allowlists

### Chaos
Smoker drops or partitions connections, right here
:::
---
@layout plain
@kicker The one we got wrong
@dark
@notes And here's one we got wrong, because every good war story needs one. The original design did DNS in the kernel as well. Catch the DNS query in a cgroup hook, look the name up in a BPF map and answer straight from the kernel. Beautiful on paper. It's still in the design doc, marked as abandoned. The catch: those cgroup hooks can change where a packet goes, but they can't read what's inside it. So you can't tell which name was asked for, never mind build a reply. We took a detour. A proof of concept one layer down, at TC, actually worked. It could synthesise a DNS answer. It also needed a second DNS parser, checksums, and fallbacks for TCP, IPv6 and fragments. That's a lot of clever code in a place where bugs are really hard to debug. So we made the boring call. A small DNS responder in userspace, and keep the connect() rewrite in the kernel, which is where the speed actually matters. Boring won. Boring usually does. Rule four from earlier, in action.

## The plan: do DNS in the kernel too

:::cards
^ 1
### The design
Catch DNS queries in a cgroup hook and answer them straight from a BPF map.

^ 2
### The catch
Those hooks can rewrite where a packet goes. They can't read what's inside it.

^ 3
### The detour
A proof of concept at the TC layer worked. It also needed a second DNS parser, checksums, TCP and IPv6 fallbacks…

^ 4
### The call
A small DNS responder in userspace. Keep connect() in the kernel, where the speed matters.
:::

Boring won. Boring usually does.
---
@layout plain
@kicker Things you'd normally install separately
@notes Quickly, the rest of the box. A built-in image registry: push to the cluster, and images spread peer to peer. Metrics you can query with SQL, because everyone knows SQL. Logs collected and indexed without deploying anything. A web dashboard and a terminal UI. GitOps: point it at a repo. And Smoker, a built-in fault injector. I wrote a book on chaos engineering, so there was no way this thing was shipping without one. It upgrades itself: rolling binary replacement, and your workloads keep running through it. And it can run plain processes, not just containers. Security's on by default: mTLS between nodes, a SPIFFE identity for every workload, and secrets encrypted so you can keep them in git. And the two commands I've wanted for ten years. relish wtf goes to every node and tells you what's wrong with your cluster. relish path follows the real path from A to B and tells you where it breaks. You'll see wtf in the demo. If you're coming from Kubernetes, relish import turns your YAML into TOML and tells you what it couldn't translate. relish export goes the other way, so it's never a dead end.

## And the rest of the box

:::label The rest of the box | Built in
| Feature | What it does |
|---|---|
| Registry | Push images to the cluster. P2P distribution. |
| Metrics | Built-in time series. Query with SQL. |
| Logs | Collected and indexed. Nothing to deploy. |
| Dashboards | Web UI and a terminal UI. |
| GitOps | Point it at a repo. Done. |
| Chaos | Smoker: fault injection, built in. |
| Self-upgrade | Rolling binary upgrades. Workloads survive. |
| Processes | Run plain binaries, not just containers. |
| Security | mTLS by default. SPIFFE identity. Secrets in git. |
| relish wtf | What's wrong with my cluster? Across every node. |
| relish path | Why can't A talk to B? Follows the real path. |
| K8s import | relish import turns your YAML into TOML, with a report. |
:::
---
@layout statement
@dark
@notes Right, enough slides. Let's see if the demo gods are with us. Have a recording ready as a fallback. This is SREday: everybody in the room will appreciate a demo that fails, but they'll appreciate a backup plan more.

## DEMO

Let's see if the demo gods are with us
---
@layout plain
@kicker Honesty slide
@gravy nudge: Tidy. Nothing extra. I approve.
@notes Now the honest bit. Here's what Reliaburger deliberately doesn't do. No CRDs and no operators. No Helm, because when your config is fifteen lines of TOML you don't need a templating engine for it. No service mesh. No distributed volumes: volumes are local, and for data that must survive a node dying, use a managed database or something that replicates itself. No overlay network. No Windows, and no IPv6 yet. If you need those things, stay on Kubernetes. Seriously. It's very good at them. Reliaburger is for the other teams. The ones with a handful to a few hundred nodes, running web apps and APIs, who want containers in production without a platform team. And it's 0.1.0. It's going to have rough edges. Which brings me to you.

## What it deliberately doesn't do

:::tags
CRDs
Operators
Helm
Service mesh
Distributed volumes
Overlay networks
Windows
IPv6 (yet)
:::

If you need those, stay on Kubernetes. Seriously.
---
@layout plain
@kicker Join us on this journey
@gravy asleep: The window is open. I'm napping beside it.
@gravy-class wide
@notes So here's where I'd like to end up. We're in a weird, unique moment. One person, working evenings, with about a thousand quid, can build a real container orchestrator. That's never been true before. I'm not sure how long it stays true. Either the machines take over and none of us are needed, or it turns out the models were heavily subsidised and the real price is ten times higher. Probably something in between. But right now, the window's open. So I'd like you to join me on this journey. Let's make something good with it while we can.

## This is a weird, unique moment

One person with a thousand quid can build an orchestrator.

That window might not stay open.

Either the machines take over, or it turns out the models were heavily subsidised.

:::note
Let's make something good with it.
:::
---
@layout plain
@kicker What you can do
@notes So what can you do to help? Download it and have a play. It's one curl command, or build it from source. You don't even need a container runtime for the first try. Break it. It's 0.1.0. It will break, and that's the point. You're SREs; breaking things is basically your job description. Then send us GitHub issues. Every bug you find now is one that doesn't page someone later. It's free and Apache 2.0, and it's staying that way. No relicensing, no bait and switch. And the book, both Everything Wrong with Kubernetes and the one on how Reliaburger got built, lives in the repo too.

## Download it. Break it. Tell me.

:::cards
^ 1
### Download and have a play
`curl -fsSL https://reliaburger.com/install.sh | bash`

^ 2
### Break it
It's 0.1.0. It will break. That's the point.

^ 3
### Send us GitHub issues
github.com/reliaburger/reliaburger
:::

Free. Apache 2.0. No relicensing, ever. The book's in the repo too.
---
@layout outro
@notes Thank you! I'm Miko. The repo and the site are on screen. Come and find me afterwards, I'd love to hear what's wrong with it.

## Thank you!

Miko Pawlikowski

:::qrs
![QR code for the Reliaburger repository on GitHub](assets/qr-repo.png)
### github.com/reliaburger/reliaburger
[reliaburger.com](https://reliaburger.com)
:::
