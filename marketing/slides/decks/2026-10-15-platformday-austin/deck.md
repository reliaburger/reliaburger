title: Kill It and Watch It Come Back: Hands-on with Reliaburger
description: Mark Pawlikowski's Reliaburger workshop at PLATFORMday Austin, 15 October 2026: who builds it, what is inside, Kubernetes side by side, a live demo and what comes next.
footer: reliaburger.com · PLATFORMday Austin · 15 October 2026
template: plain
date: 2026-10-15
kind: workshop
event: PLATFORMday Austin
speaker: Mark Pawlikowski
youtube: https://youtu.be/4zbfI4lgkgE
---
@layout title
@section Part 1 · Us & funny times
@kicker Rust · Apache 2.0 · 0.1.6 prototype
@notes Normally I'm the guy at the back of the room with the clicker and the timer, telling speakers they have five minutes left. Today the tables have turned. Please be kind, I know where you all sit.

# Mark Pawlikowski

Chief Dietician

![A burger, stacked](assets/burger-still.webp)

:::tags
Rust
Apache 2.0
0.1.6 prototype
:::
---
@layout plain
@section Part 1 · Us & funny times
@gravy walk: Nervous speaker. I've seen worse. Not often.
@notes Normally I'm the guy at the back of the room with the clicker and the timer, telling speakers they have five minutes left. Today the tables have turned. Please be kind, I know where you all sit.

## Who am I?

**Mark Pawlikowski**

- I run tech conferences - SREday, LLMday, PLATFORMday, Conf42 - since 2019
- I've watched more Kubernetes talks than I can count
- I still feel like reliaburger is a fun name
- Today, for once, I'm the one sweating on stage
---
@layout plain
@section Part 1 · Us & funny times
@notes This is my brother Miko. He was evaluating Kubernetes back in 2015, version 1.0, when nobody knew what a Pod was yet. The first European KubeCon in 2016 happened twenty metres from his office door. Since then: platform teams, upgrades, outages, YAML reviews, pagers at 3 am. He's the person who answers every question with 'it depends'. He calls it his list of scars, and he's been writing them down for years. Reliaburger is what happens when someone with those scars asks: what if it were simpler? He writes the code. I write the tweets.

## Meet Miko, the one who actually builds it

**Miko Pawlikowski**

- My brother
- 2015: Kubernetes 1.0 enjoyer
- 2016: the first European KubeCon was 20 metres from his office door
- 2021: chaos engineering book
- 10+ years of platform teams, pagers and 'it depends'
- Wrote ~2,600 of Reliaburger's ~3,000 commits
---
@layout plain
@section Part 1 · Us & funny times
@gravy side-eye: Learn to code. Now ask nicely instead.
@gravy-class wide
@notes We live in funny times. Ten years ago everyone told us to learn to code. Today you can describe what you want to an AI and it writes the code. That doesn't make you an engineer, but it does make you a pseudo-coder. And I'm living proof. Miko puts it nicely: this is a weird, unique moment. One person with a thousand quid can build an orchestrator. That window might not stay open: either the machines take over, or it turns out the models were heavily subsidised. So let's make something good with it.

## We live in funny times

2015: 'Learn to code!'

2026: 'Prompt it, then get someone to fix your spaghetti code.'

Everyone can be a vibe coder now…

**Starter pack:**

- Not that old laptop
- AI subscription
- Baseless confidence
- A brother who fixes the code afterwards
---
@layout plain
@section Part 1 · Us & funny times
@notes The surprising part: Miko didn't write a single line of code for the first couple of months. He wrote a whitepaper and design docs, and used Claude to poke holes in them. 'What happens when the leader dies halfway through a deploy?' 'Does this work with ten thousand machines?' It's a great sparring partner for that.

## How reliaburger started: no code at all

:::cards
^ February 2026
### No code
Just a white paper and design docs.

^ AI as a sparring partner
### 'What if the leader dies halfway through a deploy?'
The white paper and the book chapters live in the public repo.
:::
---
@layout plain
@section Part 1 · Us & funny times
@gravy lantern: Evenings. Weekends. Always another change waiting.
@gravy-class wide
@notes In April the coding started. Vibe coding, if you like, after work, in the evenings and at weekends. Later a second AI joined, Codex next to Claude. Two models, same rules: write the test first, and nothing goes in until it passes. And the job changed. Miko says reviewing is more tiring than writing. In month one he read every line. As the models got better he only checked the tests, and now mostly: does the whole thing actually work? Every evening starts with 'wait, how does this work again?' And there's always another change waiting to be reviewed.

## How it's going: vibe coding after hours

From April 2026: evenings and weekends

Then Open AI’s Codex joins Claude. Two models, same rules.

Recently: 2 laptops clauding simultaneously

**How Miko evaluates AI's work:**

- April: read every line
- Then: read just the tests
- Now: just check if it actually works end to end
---
@layout plain
@section Part 1 · Us & funny times
@notes Here's the receipt. Nine months of Claude at ninety pounds a month, 810. Three months of Codex, 270. Ten pounds for the domain, which Miko says is the only part he's really proud of. Plus about 200 hours of his evenings. £1,090 in total. At the first release in September that was about 220 thousand lines of Rust; today it's about 360 thousand and three thousand commits.

## The receipt

:::label The receipt | Total spend
| Item | Cost |
|---|---|
| Claude, 9 months × £90 | £810 |
| Codex, 3 months × £90 | £270 |
| The domain | £10 |
| Miko's evenings - 200h | priceless |
| = TOTAL | £1,090 |
:::

~360,000 lines of Rust · ~3,000 commits
---
@layout statement
@section Part 1 · Us & funny times
@dark
@gravy look-up: It does like a dead end. Very quick.
@notes Here's the serious bit, and then I promise we go back to jokes. 'Build me Kubernetes' gets you a nice demo. The hard part is what happens when things fail, and you only know to ask about that if you've lived through it. Miko had. That's why two months of design came before any code: changing an idea is cheap, changing 200 thousand lines built on the wrong idea isn't. And the models behave like a hotshot new grad: they keep wanting to rewrite things from scratch and add a layer 'just in case'. Half the job was saying no. At some point you stop complaining about Kubernetes and build the thing.

## The catch: AI builds bad ideas faster

AI will happily build on any idea, good or bad. It just gets you to the dead end quicker. And it always wants to 10x the code, like a hotshot new grad. **The scars are the secret ingredient.**
---
@layout statement
@section Part 2 · What is Reliaburger
@dark
@notes And why burgers? Every part of the system has a food name. It started as a joke and stuck, because 'bun start' is easier to remember than 'reliaburger-agent-daemon start'. And yes, when it breaks we say the burger fell apart.

## Don’t kill the messenger

Miko asked me to say something about how it’s built and its components… but I haven’t touched K8s in my life, just heard people complaining about its complexity at our conferences. Let’s give it a shot!
---
@layout plain
@section Part 2 · What is Reliaburger
@notes Kubernetes works, and this isn't a hate letter. It's Miko's list of scars. One: to run a simple web app you touch nine or ten different kinds of objects, before anyone writes a custom one. Two: batteries sold separately. Before your first app goes live you usually install a shopping list of about eight extra systems, each with its own updates and ways to break; more than half of Kubernetes users run eleven or more components. None of them is your app. Three: the control plane is a pet; lose its database and you're restoring from backup at 3 am, hoping the backup works. Four: 'why can't app A talk to app B?' You dig through DNS, endpoints, firewall rules and plugin logs. Debugging is archaeology.

## Miko's tough love with Kubernetes

:::cards
^ #1
### One web app, ten objects
Deployment, ReplicaSet, Pod, Service, Endpoints, Ingress, ConfigMap, Secret, HPA…

^ #2
### Batteries sold separately
Networking, ingress, certificates, Prometheus, Grafana, Loki, Argo CD, Harbor. None of them is your app.

^ #3
### The control plane is a pet
Lose its database and you restore from backup at 3 am, hoping the backup works.

^ #4
### Communication bottlenecks
DNS, endpoints, kube-proxy, iptables, plugin logs… hard to debug, unless you’re into archeology.
:::
---
@layout plain
@section Part 2 · What is Reliaburger
@notes And why burgers? Every part of the system has a food name. It started as a joke and stuck, because 'bun start' is easier to remember than 'reliaburger-agent-daemon start'. And yes, when it breaks we say the burger fell apart.

## Why burgers? Every part has a food name

:::label Food names | Every part has one
| Name | What it is |
|---|---|
| bun | agent on every machine |
| relish | command line |
| mustard | gossip: who's alive |
| pickle | image registry |
| ketchup | logs |
| mayo | metrics |
| smoker | chaos testing |
| wrapper | the front door (ingress) |
| onion | apps finding each other |
:::
---
@layout plain
@section Part 2 · What is Reliaburger
@gravy box: Two programs. I can count to two.
@notes Okay, what is it actually? Reliaburger runs your apps in containers across several machines, keeps them healthy and sends traffic to them. Same job as Kubernetes. The difference: it's two programs. One agent on every machine, called bun, and one command line, called relish. Everything else is already inside.

## Reliaburger: orchestration in two programs

:::cards
^ bun
### One agent on every machine
Scheduling, networking, registry, metrics, logs and more are already inside.

^ relish
### One command line
To drive the whole cluster, plus a terminal UI and a web dashboard.
:::

Same job as Kubernetes: run your apps, keep them healthy, send traffic to them.
---
@layout plain
@section Part 2 · What is Reliaburger
@notes This is the slide to take a photo of. Same job, different philosophy. Kubernetes gives you a box of LEGO and lets you build anything. Reliaburger gives you the burger, already assembled. Why? Because most teams don't want to build an orchestrator, they want to run their apps. Every extra component is something to upgrade, secure and debug at 3 am. So instead of plugging nine things together, it's all in one agent that was tested together. And it still reads your Kubernetes YAML, so you're not starting from zero.

## Kubernetes vs Reliaburger: less is more

:::label Side by side | Less is more
| | Kubernetes | Reliaburger | Why |
|---|---|---|---|
| Programs to run | Many + 8 add-ons | 2 (bun + relish) | Fewer moving parts |
| Machines | Control plane + workers | Every node equal | No special box to lose |
| Config | Pages of YAML | Lines of TOML | Readable by humans |
| Metrics, logs, dashboards | Install Prometheus, Grafana, Loki | Built in | Works on day one |
| Registry, GitOps, ingress, TLS | Separate tools | Built in | Nothing to keep compatible |
| 'Why is it broken?' | Runbooks, Slack, prayer | relish wtf | One screen of answers |
| Breaking it on purpose | Chaos Mesh / Litmus | relish fault | Practise bad days safely |
| Laptop to cluster | Hours to days | ~3-5 minutes | Try it in a coffee break |
:::
---
@layout plain
@section Part 2 · What is Reliaburger
@gravy sniff: Boring. My favourite flavour.
@notes A few decisions make it special. The control plane is elected, not installed: there's no special master machine, ordinary nodes earn the role, and a new leader listens first before it acts. Lose the leaders and your apps keep serving traffic. Apps find each other with a name and a fake address, and a tiny program inside the Linux kernel sends each connection straight to a healthy copy. No proxy in the middle, so even if the agent crashes, connections keep flowing. And when a clever idea got too complicated, they picked the boring option. Boring won. Boring usually does.

## The design decisions that make it different

- The control plane is elected, not installed
- Your apps keep serving even if the 'brain' has a bad day
- No network add-ons: apps find each other with a name, a fake IP and ~390 lines of code in the kernel
- Batteries included, not sold separately
- Boring won. We want it to be boring.
---
@layout plain
@section Part 2 · What is Reliaburger
@notes My favourite part, and yes, there really is a command called wtf. It looks at the whole cluster and gives you one screen of what's wrong and what to do next. relish path shows you every step a request takes between two apps. And relish fault lets you break things on purpose, with safety checks so you can't take out everything at once.

## When things go wrong, relish tells you why

:::cards
^ relish wtf
### What's broken and what to do
^ relish path
### Follows a request hop by hop
^ relish fault
### Break things on purpose, safely
^ relish manual
### The full manual, offline, in the tool
:::
---
@layout plain
@section Part 2 · What is Reliaburger
@gravy curious: Not too big. Not too small. Pub-sized.
@notes Who's it for? Teams that outgrew Docker Compose on one server but don't want to hire a platform team to run Kubernetes. Think a few to a couple of hundred machines, running web apps, APIs and jobs. And learners: the repo is also a book, 'Building Reliaburger', that teaches how it's built, chapter by chapter.

## Who is it for?

**More than Docker Compose, less than Kubernetes**

- Teams with 2-200 machines
- Web apps, APIs, background jobs
- No full-time platform team
- Anyone curious how orchestrators work (it comes with a book)

Our aim: handle 80% of what teams use Kubernetes for, at a fraction of the complexity.
---
@layout plain
@section Part 2 · What is Reliaburger
@notes It's honest about what it isn't. It's young, version 0.1.6, and upgrades between versions still mean a fresh cluster. It leaves out some Kubernetes features on purpose, and if you need those, Miko's advice is: stay on Kubernetes, seriously. But you can bring your Kubernetes YAML in, and take it back out if you change your mind. And it's open source, with a promise of no bait-and-switch licence changes.

## Honest about the limits

- Real clusters need Linux (Mac runs it in small VMs)
- Still young: version 0.1.6
- No CRDs, operators, Helm, service mesh, network storage, Windows, IPv6 (yet). On purpose. Need those? Better stick with Kubernetes.
- Hop on and off: imports and exports Kubernetes YAML
- Open source, Apache 2.0. No relicensing.
---
@layout plain
@section Part 2 · What is Reliaburger
@notes And setting it up? One line. It downloads the signed tool, creates three small Linux machines on your laptop and builds a real cluster from them. On Apple-silicon Macs we measured about three to five minutes from the first command to a working cluster. Which brings me to the demo.

## Setting it up takes one line and a few minutes

```sh
curl -fsSL https://reliaburger.com/install.sh | sh
```

:::tags
3-5 min to a three-machine cluster on an Apple-silicon Mac
8 GB of free memory
15 GB of free disk
:::
---
@layout statement
@section Part 3 · Live demo
@dark
@gravy yawn: Borrowed laptop. Borrowed courage.
@gravy-class wide
@notes My laptop down there is recording this, so I hijacked my wife's laptop for this presentation. A MacBook Air, M3, 24 gigabytes of memory. Nothing installed. Let's see if she can launch burger on it. If this goes wrong, it's her laptop's fault.

## My laptop is busy recording this talk…

…so I borrowed my wife's macbook air. Can it run reliaburger?
---
@layout step
@section Part 3 · Live demo
@step 1/7
@notes Run the installer. While it works, explain what's happening: it downloads the signed relish tool, then creates three little Linux virtual machines on this Mac and joins them into a cluster. It prints each step and how long it took. This is the slowest part, so fill the gap: tell the burger-names story or ask the audience who has ever installed Kubernetes by hand.

## Step 1: install and build a cluster

One line, three machines

```sh Terminal
curl -fsSL https://reliaburger.com/install.sh | sh
relish nodes
```

Installs relish, starts 3 Linux VMs (node-1, node-2, node-3), builds the cluster and checks a sample app.

- Look for: `relish nodes` listing the three machines as alive.
- Expect ~3-5 min, mostly downloads.
---
@layout step
@section Part 3 · Live demo
@step 2/7
@notes Now we deploy podinfo, a well-known demo app made for Kubernetes: a website, a backend and a Redis database. We give Reliaburger the Kubernetes file as it is, no changes. Then status shows three copies of the website, one on each machine. Council status shows the three machines agreeing on who's in charge.

## Step 2: run a real Kubernetes app

Kubernetes YAML in, burger out

```sh Terminal
relish apply -f \
    https://reliaburger.com/demo/podinfo.yaml
relish status
relish council status
```

`apply` converts the Kubernetes YAML and tells you what it changed.

- Look for: `status` showing frontend-0, -1 and -2, one per node.
- `council status` shows every node's view of the leader election (Raft).
---
@layout step
@section Part 3 · Live demo
@step 3/7
@gravy peek: A squid. On a website. Sure.
@notes Open the app in the browser. That traffic goes through the built-in front door, the ingress, which in Kubernetes you'd install separately. Then open the dashboard to show what's running, live.

## Step 3: open it in the browser

A real website, served by the cluster

```sh Terminal
open http://podinfo.localhost:18080
relish dashboard
```

The browser opens podinfo's page through the built-in ingress. `relish dashboard` opens a live, read-only web dashboard.

- Look for: the cute squid logo.
- Press Ctrl-C in the terminal to close the dashboard (the cluster keeps running).
---
@layout step
@section Part 3 · Live demo
@step 4/7
@notes Now we build a tiny app called burger, straight on the cluster, with no Docker Desktop. It gets stored in the cluster's own image registry, Pickle, for both Intel and ARM machines. Then we run it and order a burger: it calls the podinfo backend by name. The first build takes a minute, then it's fast.

## Step 4: build our own burger app

From source code to running app, inside the cluster

```sh Terminal
curl -fsSL \
    https://reliaburger.com/demo/burger.tar.gz \
    | tar xz
relish build burger/burger.toml
relish images
relish apply burger/burger.toml
curl http://burger.localhost:18080/order
```

Downloads a small Go app, builds it on a node into the Pickle registry (signed), deploys it.

- Look for: `burger:v1` for amd64 and arm64.
- The curl returns an order that came from podinfo's backend.
---
@layout step
@section Part 3 · Live demo
@step 5/7
@notes relish path draws every step a request takes from the website to Redis: name lookup, virtual address, kernel map, firewall, connection. In Kubernetes this is an afternoon of guesswork. Then let's be evil: make Redis 300 milliseconds slower, but only for the website, and only for two minutes. Measure the path again and you can see the delay. It cleans itself up afterwards. The --acknowledge flag is the 'yes, I really mean it' button.

## Step 5: follow a request, then make it slow

Every hop from website to database. Then: chaos, with a seatbelt.

```sh Terminal
relish path frontend --to redis
relish fault delay redis 300ms --from frontend \
    --duration 2m --acknowledge
relish path frontend --to redis --count 3
```

The fault adds 300 ms to connections from frontend to redis for 2 minutes, then removes itself.

- Look for: the first path printed hop by hop, each hop observed or inferred.
- The second path's measurements show the extra delay.
---
@layout step
@section Part 3 · Live demo
@step 6/7
@notes Now the scary part. Kill one copy of the website. Then switch off a whole machine, node 3. Inspect shows three website copies again, now on the two survivors. And then the best command name in the industry: relish wtf, which tells us what's wrong and what to do.

## Step 6: break it and watch it heal

Kill an app. Unplug a machine. Ask what's wrong.

```sh Terminal
relish fault kill frontend --count 1 --acknowledge
relish local stop node-3
relish inspect frontend
relish wtf
```

One frontend is killed and comes back. node-3 is stopped (the other two keep the cluster running).

- Look for: `inspect` showing three frontends on node-1 and node-2.
- `wtf` lists the problem (node-3 down) and suggested next steps.
---
@layout step
@section Part 3 · Live demo
@step 7/7
@gravy bath: Clean laptop. Happy marriage. Good.
@notes And finally, the most important command of the evening, because I'd like to stay married. Destroy the cluster and uninstall Reliaburger. No leftover services, no mystery files.

## Step 7: give my wife her laptop back

Delete everything. Leave no trace.

```sh Terminal
relish local destroy --yes
relish uninstall
```

`destroy` deletes the three VMs and the cluster.

- Look for: `uninstall` removing relish, its PATH link, the Lima tools and the image cache.
---
@layout plain
@section Part 4 · Future
@notes So where is it today? The first release came out on the 29th of September. The one you just saw, 0.1.6, came out on the 7th of October: seven releases in nine days. It's signed, it installs with one line, and it's honest: it's a prototype, and the documentation lists what it doesn't do yet. And here's why your feedback matters so much. The command we used to check the website after unplugging a machine, relish inspect, exists because one of the very first testers ran it on their own servers, found that a restarted machine couldn't recover, and opened an issue. That bug report turned into a whole batch of fixes in the next release. One person, one bug report, and the product changed.

## Where it is today: 7 releases in 9 days

:::cards
^ 29 Sep
### 0.1.0, the first release

^ 7 Oct
### 0.1.6, the version you just saw

^ 7 in 9 days
### Releases, signed for Linux and macOS
:::

:::note
**Feedback already changed it.** An early tester restarted a machine, found it couldn't recover, and opened an issue. The next release fixed it and added relish inspect, the command from the demo. It's a prototype: the docs list what it doesn't do yet.
:::
---
@layout plain
@section Part 4 · Future
@gravy back: Steering is a lot. I'll supervise.
@notes Here's the plan. Each release gets one headline and one test that proves it. Next is 0.2.0, 'a million jobs': running huge numbers of small tasks, one-off, scheduled or in giant batches, side by side with your apps. It's being built and tested right now. Then 0.3.0, 'bare metal in an hour': plug in cheap machines, they boot from the network and join a cluster by themselves. The final exam is a pile of old Dell Wyse thin clients going from power-on to a cluster. Then 0.4.0: moving running apps from one machine to another without losing them. And after that? That's the honest part: it depends on what people like you actually need.

## What's next: one headline per release

:::cards
^ 0.1.6 · Today
### Operations security
The prototype you install today, signed, with a one-line installer.

^ 0.2.0 · In development
### A million jobs
Huge batches of small tasks running next to your apps.

^ 0.3.0 · Planned
### Bare metal in an hour
Cheap boxes boot over the network and become a cluster. Exit test: Dell Wyse thin clients.

^ 0.4.0 · Planned
### Full container migration
Move running apps between machines, memory and all.
:::

What should come after that? Steer the ship with us!
---
@layout outro
@section Part 4 · Future
@gravy asleep: Calm capybara, calm cluster.
@gravy-class wide
@notes That's it. Reliaburger is young, and that's the exciting part: right now you can shape where it goes. Two brothers can't guess what every team needs. Every piece of feedback lands on a very short list, read by the person who writes the code, and as you saw with relish inspect, it can change the product within days. In a big project your issue is one of thousands. Here, you're one of the first. We're looking for testers and honest feedback. Tell us what would make it useful for your work, what's missing, what annoyed you. Download it, break it, it's young, it will break, that's the point, and tell us. Scan the code, it takes two minutes. It's free, Apache 2.0, and there's a whole book in the repo if you're curious how it's built. Thank you!

## Download it. Break it. Tell us.

We're looking for testers and feedback. Two brothers can't guess what every team needs. You can. Help us shape what Reliaburger becomes. Questions?

:::qrs
![QR code for reliaburger.com/feedback](assets/qr-feedback.png)
### Feedback
We're looking for testers and feedback.
[reliaburger.com/feedback](https://reliaburger.com/feedback)

![QR code for the Reliaburger repository on GitHub](assets/qr-repo.png)
### The repository
Free, Apache 2.0, with a whole book in it.
[github.com/reliaburger/reliaburger](https://github.com/reliaburger/reliaburger)
:::
