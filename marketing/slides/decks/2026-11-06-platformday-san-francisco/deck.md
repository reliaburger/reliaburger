title: Kill It and Watch It Come Back: Hands-on with Reliaburger
description: Mark Pawlikowski's Reliaburger workshop at PLATFORMday San Francisco, 6 November 2026: who builds it, what is inside, Kubernetes side by side, the commands that matter and the roadmap.
footer: reliaburger.com · PLATFORMday San Francisco · 6 November 2026
template: plain
date: 2026-11-06
kind: workshop
event: PLATFORMday San Francisco
speaker: Mark Pawlikowski
---
@layout title
@kicker 0.2.5 · Prototype · Rust · Apache 2.0
@notes Hi, I'm Mark. On this project my title is Chief Dietician: I'm not the one who writes the code, I'm the one who makes sure the burger is easy to digest. If I can explain it, anyone can follow it. Reliaburger is open source, written in Rust, Apache 2.0, and the version we'll use today is 0.2.5, released on 3 November.

# Kill It and Watch It Come Back

Mark Pawlikowski, Chief Dietician

![A burger, stacked](assets/burger-still.webp)

:::tags
0.2.5 prototype
Rust
Apache 2.0
:::
---
@layout plain
@section Part 1 · Us & funny times
@gravy curious: The tables have turned. Mind the clipboard.
@notes Since 2019 I've been running tech conferences: SREday, LLMday, PLATFORMday and Conf42. That means I've sat through more Kubernetes talks than I can count, and I've heard every complaint about it from the people in the seats. I'm not an engineer. My brother is, and he's on the next slide. My role on Reliaburger is Chief Dietician: I take what he builds and make it easy to digest. So if I lose you at any point, that's on me. Shout, and I'll try again.

## Who am I?

**Mark Pawlikowski**

- I run tech conferences (SREday, LLMday, PLATFORMday, Conf42) since 2019
- I've heard every Kubernetes complaint there is, from the audience
- I'm not an engineer, my brother is
- My job: Chief Dietician, making the tech easy to digest
---
@layout plain
@section Part 1 · Us & funny times
@notes This is my brother Miko. He was running Kubernetes back in 2015, version 1.0, when nobody knew what a Pod was yet. The first European KubeCon, in 2016, happened twenty metres from his office door. In 2021 he wrote a book on chaos engineering, which is the art of breaking things on purpose so they don't break by surprise. Since then: more than ten years of platform teams, upgrades, outages and pagers at 3 am. He answers every question with 'it depends'. He calls all of that his list of scars. Reliaburger is what happens when someone with those scars asks: what if it were simpler? He writes the code. I write the tweets.

## Meet Miko, the one who actually builds it

**Miko Pawlikowski**

- My brother, and the one who writes the code
- 2015: running Kubernetes 1.0, before it was cool
- 2016: the first European KubeCon was 20 metres from his office door
- 2021: wrote a book on chaos engineering
- 10+ years of platform teams, pagers and 'it depends'
- Wrote 85% of Reliaburger's commits
---
@layout plain
@section Part 1 · Us & funny times
@gravy yawn: Learn to code. Now, prompt. Sure.
@notes We live in funny times. Ten years ago everyone told us to learn to code. Today you can describe what you want to an AI and it writes the code. That doesn't make you an engineer, but it does make you a pseudo-coder. And I'm living proof. Miko puts it nicely: this is a weird, unique moment. One person with a thousand quid can build an orchestrator. That window might not stay open: either the machines take over, or it turns out the models were heavily subsidised. So let's make something good with it.

## We live in fun times

2015: 'Learn to code!'

2026: 'Prompt it, then get someone to fix your spaghetti code.'

Everyone can be a vibe coder now…

**Starter pack:**

- Not that old laptop
- AI subscription
- Test & break attitude
- A brother who fixes the code afterwards
---
@layout plain
@section Part 1 · Us & funny times
@notes How did it get built? Three bites. February 2026: no code at all. Miko wrote a white paper and design documents first, and used Claude as a sparring partner to poke holes in them. 'What happens if the leader dies halfway through a deploy?' 'Does this still work with ten thousand machines?' Changing an idea on paper is cheap; changing two hundred thousand lines of code built on the wrong idea isn't. From April: the coding started, in the evenings and at weekends. Vibe coding, if you like. Later a second AI joined, OpenAI's Codex, next to Claude. Two AIs, same rules: write the test first, and nothing goes in until it passes. And Miko's job changed. In month one he read every line. As the models got better he only checked the tests. Now he mostly checks one thing: does the whole thing actually work, end to end? And the receipt. Nine months of Claude at ninety pounds a month, 810. Three months of Codex, 270. Ten pounds for the domain, which Miko says is the only part he's really proud of. Plus about 200 of his evenings. £1,090 in total. That bought about 436 thousand lines of Rust and more than four thousand commits.

## How it was built: design first, then two AIs after hours

:::cards
^ February 2026
### No code at all
Just a white paper and design docs. AI as a sparring partner: 'What if the leader dies halfway through a deploy?' Changing an idea on paper is cheap. Changing 200,000 lines built on it isn't.

^ From April 2026
### Vibe coding after hours
Evenings and weekends. Then OpenAI's Codex joins Claude: two AIs, same rules. Miko checks the AI's work: first every line, then just the tests, now does it work end to end?
:::

:::label The receipt | Cheaper than a decent laptop
| Item | Cost |
|---|---|
| Claude, 9 months × £90 | £810 |
| Codex, 3 months × £90 | £270 |
| The domain | £10 |
| Miko - 200 h | priceless |
| = TOTAL | £1,270 |
:::

~436,000 lines of Rust, ~4,200 commits
---
@layout statement
@section Part 1 → Part 2
@dark
@gravy side-eye: Faster to the dead end. Efficient.
@gravy-class wide
@notes Here's the serious bit, and then I promise we go back to jokes. Ask an AI to 'build me Kubernetes' and you get a nice demo. The hard part is what happens when things fail, and you only know to ask about that if you've lived through it. Miko had. That's why two months of design came before any code. And the models behave like a hotshot new grad: they keep wanting to rewrite things from scratch and add a layer 'just in case'. Half the job was saying no. The scars are the secret ingredient. Now a disclaimer before Part 2. Miko asked me to explain how Reliaburger is built and what's inside. I have never touched Kubernetes in my life. I've just heard people complain about it at our conferences for years. So I'll explain it the way he explained it to me, in plain English. Let's give it a shot!

## The catch, and a disclaimer

**AI builds bad ideas faster.** It just gets you to the dead end quicker. The scars are the secret ingredient.

**Don't kill the messenger.** I've never touched Kubernetes in my life. I'll explain it the way it was explained to me. Let's give it a shot!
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
DNS, endpoints, kube-proxy, iptables, plugin logs… hard to debug, unless you’re into archeology ¯\_(ツ)_/¯
:::
---
@layout plain
@section Part 2 · What is Reliaburger
@notes And why burgers? Every part of the system has a food name. It started as a joke and stuck, because 'bun start' is easier to remember than 'reliaburger-agent-daemon start'. And yes, when it breaks we say the burger fell apart. In plain English: bun is the helper that lives on every machine. relish is the remote control you type into. mustard is how the machines gossip to keep track of who's alive. pickle is the cupboard where your app packages are kept. ketchup keeps the diary of what every app said (logs). mayo keeps the health charts (metrics). smoker breaks things on purpose so you can practise. wrapper is the front door where visitors come in. onion is the phone book apps use to find each other.

## Why burgers? Every part has a food name

:::label Food names | The parts of the burger
| Name | What it is |
|---|---|
| bun | agent on every machine |
| relish | command line |
| mustard | gossip |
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
@notes This is the slide to take a photo of. Same job, different philosophy. Kubernetes gives you a box of LEGO and lets you build anything. Reliaburger gives you the burger, already assembled. Row by row, in plain English: Kubernetes needs lots of programs plus about eight add-ons before your first app runs. Reliaburger is two programs: bun on every machine, relish to drive it. Who's in charge: Kubernetes has special 'boss' machines you must protect. In Reliaburger, ordinary machines elect up to seven bosses among themselves, and everyone else just gossips. Config: a few readable lines instead of pages of YAML. Metrics, logs, dashboards, the image registry, deploying from Git, the front door and certificates: all built in, tested together. New since the summer: batch jobs. Huge piles of small tasks run next to your apps. In one real day on a laptop it ran 1.8 billion of them. House rules (new in 0.2.4): the platform team writes rules like 'only images from our own registry', and the cluster refuses deploys that break them. When it breaks: relish wtf. When you want to practise breaking it: relish fault. From nothing to a working cluster: under five minutes. The release tests measured about two and a quarter. Most teams don't want to build an orchestrator, they want to run their apps. And it still reads your Kubernetes YAML, so you're not starting from zero.

## Kubernetes vs Reliaburger: less is more

:::label Kubernetes vs Reliaburger | Less is more
| | Kubernetes | Reliaburger | Why it matters |
|---|---|---|---|
| Programs to run | Many, plus ~8 add-ons | 2 (bun + relish) | Fewer moving parts |
| Who's in charge | Special control-plane machines | Ordinary machines, up to 7 elected | No special box to lose |
| Config | Pages of YAML | A few lines of TOML | Humans can read it |
| Metrics, logs, dashboards | Install Prometheus, Grafana, Loki | Built in | Works on day one |
| Registry, GitOps, ingress, TLS | Separate tools | Built in | Nothing to keep in step |
| Batch jobs | Jobs, plus a queue add-on | Built in, a million at a time | Apps and jobs share one cluster |
| House rules | Gatekeeper or Kyverno | relish policy | Stop bad deploys at the door |
| 'Why is it broken?' | Runbooks, Slack, prayer | relish wtf | One screen of answers |
| Breaking it on purpose | Chaos Mesh / Litmus | relish fault | Practise bad days safely |
| Laptop to cluster | Hours to days | Under 5 minutes | Try it in a coffee break |
:::
---
@layout plain
@section Part 2 · Chaos engineering
@notes Now the chaos engineering part, Miko's favourite topic: he literally wrote the book on it. Chaos engineering is a fire drill for software. You break things on purpose, safely, while everyone's awake, so that when something breaks for real at 3 am it's boring, because you've practised. In Kubernetes you'd install separate tools for this. In Reliaburger it's built in. relish fault is the fire drill. You can kill a copy of an app, make one app slow for another, cut two apps off from each other, or squeeze memory or disk. Every fault has a timer and switches itself off. And there's a seatbelt: the cluster refuses a fault that would take out every copy of an app or the cluster's brain. relish path is the parcel tracker. It follows one request from app A to app B, every stop along the way, and tells you where it got slow or stuck. relish wtf, yes, that's really its name, is the 'what's wrong?' button. One screen with what's broken and what to do next. relish manual is the instruction book that comes in the box. Works offline.

## Chaos engineering: fire drills for software

Break things on purpose, safely, so the real bad day is boring. Four tools, all built in:

:::cards
^ The fire drill
### relish fault
Kills an app, slows a connection down, cuts two apps off from each other, or fills up memory or disk. Every fault switches itself off after a set time.

^ The parcel tracker
### relish path
Follows one request from app A to app B, stop by stop, and shows where it got slow or stuck.

^ The 'what's wrong?' button
### relish wtf
Looks at the whole cluster and gives you one screen: what's broken, and what to do next.

^ The instruction book in the box
### relish manual
The full manual lives inside the tool and works offline. No googling at 3 am.
:::
---
@layout plain
@section Part 2 · What is Reliaburger
@gravy lantern: Boring won. I respect that.
@gravy-class wide
@notes A few decisions make it different. In plain English: The boss is elected, not installed. In Kubernetes you set up special 'boss' machines and guard them. Here, ordinary machines vote for up to seven leaders among themselves, and a new leader listens first before it acts. Your apps keep serving even if the brain has a bad day: lose the leaders and the apps keep answering. No network add-ons. Each app gets a name and a pretend address, and a tiny program inside Linux itself sends each connection straight to a healthy copy. Nothing in the middle that can break. Batteries included: jobs, logs, metrics, the image registry, all in the one agent. And when a clever idea got too complicated, they picked the boring option. Boring won. Boring usually does. Who's it for? Teams that outgrew Docker Compose on one server, but don't want to hire a platform team to run Kubernetes. Think a few to a couple of hundred machines, running websites, APIs and background jobs. And learners: the repo is also a book, 'Building Reliaburger', that teaches how it's built, chapter by chapter. The aim: handle 80% of what teams use Kubernetes for, at a fraction of the complexity.

## What makes it different, and who it's for

:::cards
^ What makes it different
### The boss is elected, not installed
Ordinary machines pick up to 7 leaders. Apps keep serving even if the 'brain' is offline.

^ What makes it different
### Batteries included
No network add-ons: apps find each other by name, inside Linux itself. Jobs, logs, metrics, registry, all in one agent. Boring won.

^ Who is it for?
### More than Docker Compose, less than Kubernetes
Teams with 2–200 machines. Web apps, APIs and background jobs. No full-time platform team. Anyone curious how it works inside (it comes with a book).
:::

Our aim: handle 80% of what teams use Kubernetes for, at a fraction of the complexity.
---
@layout plain
@section Part 2 · What is Reliaburger
@notes It's honest about what it isn't. It's young: version 0.2.5, with 1.0 expected in January 2027. Until then, upgrading to a new version can mean starting a fresh cluster. Fine for home labs and test clusters; not for production yet. It leaves out some Kubernetes features on purpose: no custom resource types (CRDs), no Helm charts, no service mesh, no network storage, no Windows, no IPv6, at least for now. Since 0.2.4 there are simpler ways to extend it: templates and house rules. But if you really need those things, Miko's advice is: stay on Kubernetes, seriously. You can bring your Kubernetes YAML in, and take it back out if you change your mind. And it's open source, Apache 2.0, with a promise of no bait-and-switch licence changes.

## Honest about the limits

- Real clusters need Linux (a Mac runs it in small VMs)
- Still young: version 0.2.5, 1.0 expected January 2027
- No CRDs, Helm, service mesh, network storage, Windows or IPv6 (yet). On purpose. Need those? Better stick with Kubernetes.
- Hop on and off: imports and exports Kubernetes YAML
- Open source, Apache 2.0. No relicensing.
---
@layout step
@section Part 2 · What is Reliaburger
@notes And setting it up? One line. It downloads the tool, checks every download against the release's signature, creates three small Linux machines on your laptop and builds a real cluster from them. It works on an Apple-silicon Mac, or on Linux. You need about 8 GB of free memory and 15 GB of free disk. No programming tools, nothing else to install. In the 0.2.5 release tests it took about two and a quarter minutes; on conference Wi-Fi, give it five. Got Linux machines already? Swap --laptop for --install-only and follow the Linux servers guide on the website.

## Setting it up takes one line and a few minutes

```sh
curl -fsSL https://reliaburger.com/install.sh | sh -s -- --laptop
```

**2–5 min** to a three-machine cluster on an Apple-silicon Mac or Linux.

- **8 GB** of free memory
- **15 GB** of free disk
---
@layout statement
@section Part 3 · Live demo
@dark
@gravy box: Borrowed laptop. Not my box.
@notes My laptop down there is recording this, so I hijacked my wife's laptop for this presentation. A MacBook Air, M3, 24 gigabytes of memory. Nothing installed. Let's see if she can launch burger on it. If this goes wrong, it's her laptop's fault.

## Can my Macbook M1 burger?
---
@layout plain
@section Part 3 · Try it yourself
@notes You don't need to remember any of this. Scan the code: the website has the whole tour, step by step, with a recording of every command and what to look for. The short version, in plain English: The curl line installs Reliaburger and builds a three-machine cluster on your laptop. It's the only step that takes minutes. build turns your code into a package and keeps it in the cluster's own cupboard, the registry. No Docker Desktop needed. apply means 'here's my recipe, cook it'. status asks 'how's everyone doing?' batch submit hands the kitchen a pile of small jobs to get through, next to your apps. fault is the fire drill: kill a patty and watch the cluster bring it back. path is the parcel tracker between two apps. dashboard shows live charts. local stop pulls the plug on a whole machine; the other two take over its work. wtf is the 'what's wrong?' button. And destroy plus uninstall clean up the crumbs, so nothing is left on your laptop. The tour builds a burger out of eight little apps (bun, lettuce, tomato, cheese, patty...) and you can watch it in the browser at burger.localhost:18080 while you break it.

## The commands that matter

```sh
curl -fsSL https://reliaburger.com/install.sh | sh -s -- --laptop
```

Installs it and builds a 3-vm cluster on your laptop. The full tour, step by step: reliaburger.com/#tour

:::label Commands | What they do
| Command | What it does |
|---|---|
| `relish build burger/burger.toml` | Bakes your code into a package, kept in the cluster's own cupboard |
| `relish apply burger/burger.toml` | Starts or updates your apps |
| `relish status` | What runs where, and is it healthy |
| `relish batch submit burger/jobs.toml` | Hands the kitchen a pile of small jobs to do |
| `relish fault kill patty --acknowledge` | Break something on purpose, watch it heal |
| `relish path counter --to patty` | Parcel tracker for a request between two apps |
| `relish dashboard` | Live charts in your browser |
| `relish local stop node-3` | Pull the plug on one machine; the others take over |
| `relish wtf` | The 'what's wrong?' button: problems and next steps |
| `relish local destroy --yes` `relish uninstall` | Clean up the crumbs: nothing left behind |
:::
---
@layout plain
@section Part 4 · Future
@notes So where is it today? The first release came out on the 29th of September. The one you'll install today, 0.2.5, came out on the 3rd of November. That's thirteen releases in five weeks, each one signed and tested for hours before it ships. And your feedback really changes it. One of the very first testers ran it on their own servers, found that a restarted machine couldn't recover, and opened an issue. The next day's release fixed it and added relish inspect. Last week an outside team evaluated Reliaburger, and every bug they found became release 0.2.5. One bug report, and the product changes. The plan: each release gets one headline and one test that proves it. 0.2.0, 'a million jobs', is done: huge piles of small tasks next to your apps. In one real day on a laptop it ran 1.8 billion of them. Being built now: setting up on Linux machines you already have, and then 'built for humans and their AI helpers': tools like Claude can look at a cluster, read-only, and help work out what's wrong. Next, 0.3.0, 'bare metal in an hour': plug in cheap machines, they boot from the network and join a cluster by themselves. The final exam is ten old Dell Wyse thin clients going from power-on to a cluster. Then 0.4.0: moving running apps from one machine to another without losing them. Later: GPUs and AI models, from a model name to a working endpoint. Version 1.0 is expected in January 2027. And after that? That's the honest part: it depends on what people like you actually need.

## Where it is today, and what's next

**29 Sep:** 0.1.0, the first release. **3 Nov:** 0.2.5, the version you'll install today. **13 in 5 weeks:** releases, signed for Linux and macOS.

Feedback already changed it. An early tester's bug report became relish inspect the next day, and the bugs an outside evaluation found became all of 0.2.5.

:::cards
^ 0.2.0 · Shipped
### A million jobs
Huge piles of small tasks next to your apps. 1.8 billion in one real day.

^ 0.2.6–0.2.7 · In progress
### Built for humans and their AI helpers
Set up on your own Linux machines; AI assistants can read the cluster and help find bugs.

^ 0.3.0 · Next
### Bare metal in an hour
Cheap boxes boot over the network and become a cluster. Exit test: ten Dell Wyse thin clients.

^ 0.4.0 · Planned
### Full container migration
Move running apps between machines, memory and all.

^ 0.6–0.7 · Later
### GPUs and LLMs
From a model name to a working AI endpoint.
:::

1.0 expected January 2027. What should come after that? Help us bake the buns!
---
@layout outro
@section Part 4 · Future
@gravy asleep: Calm capybara. Tell them.
@gravy-class wide
@notes That's it. Reliaburger is young, and that's the exciting part: right now you can shape where it goes. Two brothers can't guess what every team needs. Every piece of feedback lands on a very short list, read by the person who writes the code, and as you saw with relish inspect, it can change the product within days. In a big project your issue is one of thousands. Here, you're one of the first. We're looking for testers and honest feedback. Tell us what would make it useful for your work, what's missing, what annoyed you. Download it, break it, it's young, it will break, that's the point, and tell us. Scan the code, it takes two minutes. It's free, Apache 2.0, and there's a whole book in the repo if you're curious how it's built. Thank you!

## Download it. Break it. Tell us.

We're looking for testers and feedback. Two brothers can't guess what every team needs. You can. Help us shape what Reliaburger becomes. Questions?

:::qrs
![QR code for reliaburger.com/feedback](assets/qr-feedback.png)
### Feedback
[reliaburger.com/feedback](https://reliaburger.com/feedback)
:::
