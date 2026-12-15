title: Kill It and Watch It Come Back: Hands-on with Reliaburger
description: The hands-on Reliaburger workshop at SREday Warsaw, 22 October 2026, by Anna Andriushchenko and Petras Bazdaras: install it, meet the chef, the list of scars, and go break stuff.
footer: reliaburger.com · SREday Warsaw · 22 October 2026
template: plain
date: 2026-10-22
kind: workshop
event: SREday Warsaw
speaker: Anna Andriushchenko & Petras Bazdaras
---
@layout title
@section Workshop
@kicker Rust · Apache 2.0 · 0.2.0 prototype

# Kill It and Watch It Come Back: Hands-on with Reliaburger

![A burger, stacked](assets/burger-still.webp)

:::tags
Anna Andriushchenko · Cheese Melter
Petras Bazdaras · Pickle Chopper
Rust · Apache 2.0 · 0.2.0 prototype
:::
---
@layout plain
@section Hands-on workshop
@kicker 02 / Hello

## Hi, we're Petras and Anna.

Miko built this and says hi from London. His co-founder Mark is stuck in Texas. So you get us. We're not Kubernetes experts. You probably are. That's the point.

:::cards
^ 01
### Install it
Right now
^ 02
### We yap
About 12 minutes
^ 03
### You break it
About 15 minutes
^ 04
### Lettuce know
Where your tomatoes are
:::
---
@layout step
@section Install
@kicker 03 / Do this first
@gravy sniff: Grilling. I can wait.

## Start installing now. We'll yap while it grills.

```sh
curl -fsSL https://reliaburger.com/install.sh | sh
```

About 4 minutes to a local 3-node cluster.

- macOS or Linux + KVM
- 8 GiB RAM free
- 15 GiB disk
- On Windows? Make friends with a Mac user.
- Asked about PATH? Say yes, then open a new terminal tab.
---
@layout plain
@section The chef
@kicker 04 / The chef

## Meet Miko.

10+ years of platform teams, pagers and "it depends".

:::cards
^ 2015
### Kubernetes 1.0
Bets on Kubernetes 1.0 for a new platform at Bloomberg.
^ 2016
### KubeCon
The first European KubeCon is 20 metres from his office.
^ 2017-18
### Chaos tools
Creates PowerfulSeal and Goldpinger, open-source chaos and network tools for Kubernetes.
^ 2021
### The book
Writes the book on it: Chaos Engineering (Manning).
^ 2026
### Reliaburger
Stops complaining. Builds Reliaburger.
:::

And Mark? His brother and co-founder. Runs SREday, LLMday and PLATFORMday, and has spent 6 years hearing people complain about Kubernetes.
---
@layout plain
@section Kubernetes lore
@kicker 05 / Kubernetes lore
@gravy side-eye: Ten years. Still on call, I hear.
@gravy-class wide

## Kubernetes is older than Windows 10.

And Windows 10 has already been retired.

:::cards
^ 2014
### Google open-sources it
Inspired by Borg, Google's in-house system.
^ 2015
### Google gives it to the CNCF
So no single company owns it.
^ TODAY
### The standard way to run apps on lots of machines
Someone here is probably on call for it right now.
:::
---
@layout plain
@section Why he built it
@kicker 06 / Why he built it

## Miko's list of scars.

Kubernetes works. This isn't a hate letter. It's what ten years on call taught him.

:::cards
^ #1
### One web app, ten objects
Deployment, ReplicaSet, Pod, Service, Ingress, ConfigMap, Secret, HPA…
^ #2
### Batteries sold separately
Networking, certificates, metrics, logs, dashboards, GitOps. None of it is your app.
^ #3
### The control plane is a pet
Lose its database and you're restoring from backup at 3 am.
^ #4
### Debugging is archaeology
Why can't app A talk to app B? DNS, kube-proxy, iptables, plugin logs…
:::
---
@layout plain
@section Scar #2
@kicker 07 / Scar #2, itemised

## Kubernetes: some assembly required.

It kept its core small on purpose, so everyone built around it. You wanted to run one app. Now you run nine.

:::label Your Kubernetes order | Core sold separately. Sides not optional.
| Part | What it does |
|---|---|
| CNI plugin | networking |
| Ingress controller | front door |
| cert-manager | certificates |
| Prometheus | metrics |
| Grafana | dashboards |
| Loki | logs |
| Argo CD | deploys from Git |
| Harbor | image registry |
| = Total | 9 things to upgrade |
| Paid with | your weekends |
:::

None of it is your app. Thank you, come again.
---
@layout plain
@section How it started
@kicker 08 / How it started
@gravy lantern: Evenings and weekends. Sensible hours.
@gravy-class wide

## Two months of design. Zero code.

:::cards
^ FEB 2026
### A whitepaper and design docs, no code
AI as a sparring partner: "what if the leader dies halfway through a deploy?"
^ APR 2026
### Coding starts, evenings and weekends
Claude, then Codex too. Same rules: tests first, nothing goes in until they pass.
^ 29 SEP
### 0.1.0, the first release
Then 7 releases in 9 days.
^ 16 OCT
### 0.2.0, the current release
Adds batch jobs that run next to your apps.
:::

AI builds bad ideas faster. The scars are the secret ingredient.
---
@layout plain
@section The other receipt
@kicker 09 / The other receipt

## The whole thing cost £1,090.

Plus about 200 of Miko's evenings, mostly reviewing what the AI wrote. He says reviewing is harder than writing.

:::label Miko's receipt | Reliaburger · Feb to Oct 2026
| Item | Cost |
|---|---|
| Claude, 9 months × £90 | £810 |
| Codex, 3 months × £90 | £270 |
| The domain | £10 |
| Miko's evenings, ~200 h | priceless |
| = Total | £1,090 |
:::

- ~360,000 lines of Rust
- 2,000+ commits
- Proudest purchase: the domain
---
@layout statement
@section So Miko cooked
@kicker 10 / So Miko cooked
@dark
@gravy curious: One binary. Fewer things to lose.

## Container orchestration in one binary.

Everything on that first receipt, built in. Free, open source, yours to break.

:::tags
bun runs on every machine
relish is what you type
Rust
Apache 2.0
0.2.0 prototype
:::
---
@layout plain
@section What's different
@kicker 11 / What's different

## Same job as Kubernetes. Fewer moving parts.

:::cards
^ 01
### It reads your Kubernetes YAML
`relish apply` converts it. Or write a few lines of TOML.
^ 02
### Every machine is equal
No special control plane to babysit. The brain gets elected.
^ 03
### Debugging is built in
`relish path`, `relish fault`, `relish wtf` (yes, really)
:::
---
@layout statement
@section Know before you order
@kicker 12 / Know before you order
@gravy box: Not on the menu. I checked.

## It's a burger, not a buffet.

Built for the 80%: 2 to 200 machines, web apps and APIs, no platform team.

:::tags
Windows
Helm
CRDs and operators
Service mesh
Network storage
IPv6
:::

Not on the menu (yet). Need those? Stay on Kubernetes. Miko said so.
---
@layout step
@section Your turn
@kicker 13 / Your turn

## Go break stuff.

```sh
# 01 Feed it real Kubernetes YAML
relish apply -f https://reliaburger.com/demo/podinfo.yaml
# 02 Open it, say hi to the squid
http://podinfo.localhost:18080
# 03 Follow a request, hop by hop
relish path frontend --to redis
# 04 Make Redis slow. For science.
relish fault delay redis 300ms --from frontend --duration 2m --acknowledge
# 05 Kill a whole machine
relish local stop node-3
relish inspect frontend
# 06 Say wtf (it's a real command)
relish wtf
```

It's a prototype. It will break. That's the point. Any node except node-1. This is fine.

- Then: want the full tour? `relish manual tour`
- Stuck? `relish wtf`, then wave at us
---
@layout plain
@section Homework
@kicker 14 / Homework (optional)

## Homework (optional)

:::cards
^ PDF
### Whitepaper
Why and how. The design in one read. reliaburger.com → Whitepaper
^ PDF
### The book
Building Reliaburger: learn Rust and distributed systems by building it. reliaburger.com → Book
^ DOCS
### Install guide
Quickstart, the five-minute tour and cleanup. github.com/reliaburger/reliaburger
:::
---
@layout outro
@section Feedback
@kicker 15 / Feedback

## Lettuce know where your tomatoes are.

Roast it. What broke, what's missing, what would make you actually use it?

:::qrs
![QR code for reliaburger.com/feedback](assets/qr-feedback.png)
### Feedback
Every answer goes straight to Miko. One tester's bug report changed the very next release. Yours could be next.
[reliaburger.com/feedback](https://reliaburger.com/feedback)

![QR code for the Reliaburger repository on GitHub](assets/qr-repo.png)
### Repository
[github.com/reliaburger/reliaburger](https://github.com/reliaburger/reliaburger)
:::

Done for the day? `relish local destroy --yes` then `relish uninstall`
