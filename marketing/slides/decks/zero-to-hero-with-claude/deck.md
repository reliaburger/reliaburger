title: Zero to hero with Claude: a Reliaburger workshop
description: A hands-on Reliaburger workshop for the 0.3.6 prototype: what it is, who makes it, how it compares with a Kubernetes shopping list, then a step-by-step tour you run with Claude, and where to send feedback or a pull request.
footer: reliaburger.com · Zero to hero with Claude · 0.3.6 prototype
date: 2026-12-14
kind: workshop
event: New workshop for 0.3.6
speaker: Mark Pawlikowski
---
@layout title
@section Workshop
@kicker Workshop · Rust · Apache 2.0 · 0.3.6 prototype
@notes Welcome. One promise for the next hour: you leave with a three-machine cluster on your own laptop, and Claude did most of the typing. Click anywhere to move on. Every command in this deck copies when you click it.

# Zero to hero with Claude.

From an empty laptop to a cluster you can break, in one sitting.

![A clay burger monster taking a bite of a burger under a reliaburger flag](scrappy/munch.webp)

:::tags
Laptops out
Click a command to copy it
:::
---
@layout plain
@section What it is
@kicker 01 / What is Reliaburger
@scrappy build: Bottom bun first. Always.
@notes Reliaburger runs your apps on a handful of machines and keeps them running. Everything a container platform needs is inside one program. Miko builds it, with Claude and Codex in the kitchen. Mark is the Chief Dietician: he is not an engineer, he brings the ideas and makes sure the burger is easy to digest. If Mark can explain it, anyone can follow it.

## The whole container platform in one binary.

Built for AI agents to install, run, debug and improve. Open source, built in the open.

:::cards
^ Builds it
### Miko, the chef
10+ years of platform teams and pagers. Writes Reliaburger, with Claude and Codex in the kitchen.

^ Gives the ideas
### Mark, the Chief Dietician
Runs SREday, LLMday, PLATFORMday and Conf42. Not an engineer: makes the burger easy to digest.

^ Tastes it
### You
Run it, break it, tell us. Feedback has changed a release the next day.
:::
---
@layout statement
@section Who it is for
@kicker 02 / Not a Kubernetes killer
@dark
@gravy captain: The banquet kitchen down the road is lovely. We do burgers.
@gravy-class captain
@notes Say this plainly: we are not here to conquer Kubernetes, and nobody is asked to switch. Kubernetes is magnificent for banquets. Reliaburger is for the rising stars and the homelabs: small teams, a few machines, no platform team, who still deserve container orchestration that stays up. If you need what only Kubernetes has, stay there. It reads Kubernetes YAML, so you can bring your recipes.

## Not here to conquer Kubernetes.

Nobody has to switch. This is for **rising stars and homelabs**: reliable container orchestration, without a PhD.

:::tags
A few machines
No platform team
Bring your Kubernetes YAML
:::
---
@layout scene
@section Why not your own
@kicker 03 / Should you build your own?
@notes If you know Kubernetes well, you can do this: ten or eleven years of scars, one good prompt, and an AI writes you a container orchestrator this week. It will start containers, and the demo will look great. The question is what happens next. Upgrades, a split network, a full disk, a leaked key, at 3 am, in code nobody has read. Do you have the time? Do you need the complexity? Our opinion: use one that somebody already broke a thousand times. Miko has been on Kubernetes since version 1.0 in 2015, running platforms in fintech. Reliaburger was made and tested with more than 100,000 dollars' worth of AI tokens (the team's own figure). It is still a prototype, and it says so. If you would enjoy building your own, you are exactly who we want in this kitchen.

## You could prompt your own orchestrator. But should you?

With AI and your Kubernetes scars, it takes **one prompt**. Then it's yours: every upgrade, every bug, every 3 am.

![Six mismatched robots in a pile-up, patties, lettuce and mustard flying](assets/robot-chaos.webp)

:::cards
^ Yours
### A hot mess that demos well
It runs. Nobody has tried to break it yet.

^ Ours
### Made by a chef who has been burnt before
On Kubernetes since day one. Fintech SRE. **$100K+ tokens** spent making and testing it.
:::
---
@layout calories
@section Side by side
@kicker 04 / The calorie table
@notes Read the table left to right: what every platform needs, what you would go shopping for on Kubernetes, and the part of the burger that already does it. The food names are the real names of the parts. Hover a row to read it out. On the right: what is left out on purpose, and why a shorter list is the point. Fewer parts means fewer upgrades, fewer 3 am surprises and something one person can actually understand.

## Same meal. A shorter list of ingredients.

:::cols
:::label Ingredients | Serving: one container platform
| You need | Kubernetes shopping list | In the burger | In plain words |
|---|---|---|---|
| A brain | API server, scheduler, controllers, etcd | Council + Meat | Decides what runs where, and remembers it |
| Hands on each machine | kubelet + a container runtime | bun, with Grill | Starts your apps and keeps them alive |
| Apps finding each other | A network plugin + kube-proxy | Onion | An address book, by name |
| A front door | An ingress controller | Wrapper | Lets visitors in, to a healthy copy |
| Keys and badges | cert-manager, a secrets tool | Sesame | Certificates, secrets, who is allowed in |
| A pantry for images | Harbor | Pickle | A registry on every machine |
| Vital signs | Prometheus + Grafana | Mayo | Metrics and charts |
| A diary | Loki | Ketchup | Every app's logs, searchable |
| Deploys from Git | Argo CD or Flux | Lettuce | The cluster follows your repo |
| House rules | Gatekeeper or Kyverno | relish policy | Bad deploys stop at the door |
| Fire drills | Chaos Mesh or Litmus | Smoker | Break it on purpose, safely |
| A window | Lens or a dashboard | Brioche | Web dashboard and terminal UI |
| = To install and keep in step | A dozen projects | One binary | Tested together, shipped together |
:::
+++
:::zero
0 g
### Left out on purpose
- CRDs and operators: templates and house rules instead
- Helm charts: typed templates instead
- Sidecars for mTLS: it's built in
- A boss machine to guard: every machine is equal
- Network storage: a volume stays with its machine
:::
:::zero
### Why less is good
- Fewer things to upgrade, secure and debug at 3 am
- Small enough for one person, or one agent, to understand
- Need the missing parts? Stay on Kubernetes. Honestly.
:::
:::
---
@layout statement
@section Hands on
@kicker 05 / The demo
@dark
@gravy laptop: A laptop. Warm. I approve.
@notes From here on it's hands on. This is the demo Marcos Novelli Harispe ran at LLMday Montevideo, step by step. Each slide has the commands on top and, under them, what they do in plain words. Type them yourself, or paste them to Claude and watch. You need an Apple-silicon Mac, or Linux with KVM, about 8 GiB of free memory and 15 GiB of disk. Close some Chrome tabs.

## Eleven steps. You, Claude and a burger.

Marcos's demo from LLMday Montevideo, one command at a time. **Stuck for five minutes? Watch the screen and rejoin at the next step.**

:::tags
Apple-silicon Mac or Linux with KVM
8 GiB free memory
15 GiB free disk
:::
---
@layout step
@section Hands on
@step 1/11
@notes The zero in zero to hero. Open Claude Code and paste this one line. Claude reads the playbook on the website, asks where you want the cluster, and you answer: this computer. It builds three small Linux machines on your laptop. It spends nothing and changes nothing without asking.

## Ask Claude for a cluster

```paste Paste into Claude Code
Set up a Reliaburger cluster for me. Start at https://reliaburger.com/agents.
```

Claude reads the playbook, asks where, and builds **three small machines on your laptop**. You only make the decisions that are yours.

- Look for: a question first. It asks before it does anything.
- Takes a few minutes, mostly downloads.
---
@layout step
@section Hands on
@step 2/11
@scrappy dance: By hand? I cannot watch.
@gravy-class wide
@notes Prefer to do it by hand, or Claude is busy? This is the same thing without the agent. The first line installs relish and builds the three machines. Verify then checks that every machine runs exactly the published release.

## Or do it by hand

```sh
curl -fsSL https://reliaburger.com/install.sh | sh -s -- --laptop
relish verify
```

One line installs it and builds the cluster. `verify` checks every machine runs the **real, signed release**.

- Optional, if Claude did the job. Look for: three nodes, all verified.
---
@layout step
@section Hands on
@step 3/11
@gravy cart: Three machines. I counted. Twice.
@gravy-class wide
@notes Meet the kitchen. Nodes lists the three machines with their CPU, memory and disk. Council status shows them agreeing on who is in charge. They keep track of each other by gossip, and it works like gossip in an office: one tells its neighbours "I'm alive", they tell theirs, and in a moment everyone knows.

## Meet the kitchen

```sh
relish nodes
relish council status
```

Three machines, all equal. They keep track of each other like **office gossip**: "I'm alive", passed from neighbour to neighbour.

- Look for: three nodes alive, one leader.
---
@layout step
@section Hands on
@step 4/11
@scrappy courier: Order up.
@notes Now we ship an app. We download a tiny demo. Build bakes it into a package inside the cluster, no Docker Desktop needed. Apply means: here is my recipe, cook it. Eight little apps start, one for each layer of the burger.

## Ship the burger

```sh
curl -fsSL https://reliaburger.com/demo/burger.tar.gz | tar xz
relish build burger/burger.toml
relish apply burger/burger.toml
```

`build` bakes your code into a package, inside the cluster. `apply` means **"here's my recipe, cook it"**.

- Look for: `apply` listing eight apps, one per layer.
---
@layout step
@section Hands on
@step 5/11
@gravy burger: They keep a vegetable one for me.
@notes Open the address in a browser and leave it open. Every layer of the burger is its own little app, and each line says which machine served it. It redraws every second, and we are about to mess with it.

## Taste it

```sh
relish status
curl http://burger.localhost:18080
```

Open the address in a browser and **keep it open**. Each layer is its own small app, and says which machine served it.

- Look for: a burger, redrawn every second.
---
@layout step
@section Hands on
@step 6/11
@notes Let's look inside. Path is not a ping: it follows one request from the counter to the patty, stop by stop, with timings. Metrics shows the counter's vital signs. The dashboard shows all of it in a browser: the cluster, the apps, the nodes. All of this came in the one binary.

## Look inside

```sh
relish path counter --to patty
relish metrics counter
relish dashboard
```

`path` is a **parcel tracker** for one request. `metrics` is the vital signs. The dashboard is everything, in a browser.

- Look for: every stop between two apps, with timings.
---
@layout step
@section Hands on
@step 7/11
@gravy lettuce: I didn't take it. It was like this when I got here.
@notes Time to play villain. We cut the lettuce off from the counter. There is a gap in the burger, and nothing else notices. Then the best command name in the industry: one screen with what is wrong and what to do. The fault lifts itself when its time is up.

## Steal the lettuce

```sh
relish fault partition lettuce --from counter --duration 2m --acknowledge
relish wtf
```

A fire drill: **cut one app off from another**. `wtf` is the "what's wrong?" button. The fault lifts itself.

- Look for: a gap where the lettuce was, and `wtf` naming it.
---
@layout step
@section Hands on
@step 8/11
@notes This is the heart of the workshop. An AI agent gets its own key. With it, the agent can ask for a change but never make one. The proposal shows up as pending, in the terminal and in the dashboard. You approve it, the patty goes to two copies, and you can undo it. Every step lands in the audit log.

## An agent asks, you approve

```sh
AGENT=$(relish token create --name burger-agent --agent --role deployer --namespaces default --ttl 1h)
relish agent propose scale patty --replicas 2 --reason "a double is plenty" --token "$AGENT"
relish proposal approve 1 --yes
relish undo 1 --yes
```

The agent's key can **propose, never change**. You approve it. You can undo it.

- Look for: nothing moves until you say yes.
---
@layout step
@section Hands on
@step 9/11
@notes Now a real AI. The first line plugs Reliaburger into Claude Code. Break the lettuce again with the command from step 7, then ask in plain English. Claude talks to relish, relish talks to the cluster, and the key it uses can only read. It finds the fault and tells you what happened.

## Connect a real AI

```sh
claude mcp add reliaburger -- relish mcp
relish fault partition lettuce --from counter --duration 2m --acknowledge
```

```paste Then ask Claude
The burger lost its lettuce. What happened?
```

Claude can **look at everything and change nothing**. It reads the cluster and explains.
---
@layout step
@section Hands on
@step 10/11
@gravy book: A book. In the box. For 3 am.
@notes The whole manual lives inside the tool, for exactly the version you are running, and it works offline. No googling at 3 am.

## The manual is in the box

```sh
relish manual
```

The whole manual, **inside the tool**, for the exact version you're running. Works offline.

- Look for: search. Try "fault".
- Optional: skip it if time is short.
---
@layout step
@section Hands on
@step 11/11
@gravy crumbs-plate:
@gravy-class wide
@notes Clean up the crumbs. Destroy removes the three machines, the second line unplugs Claude, and uninstall removes relish. Your laptop is back where it started.

## Clean up the crumbs

```sh
relish local destroy --yes
claude mcp remove reliaburger
rm -rf burger
relish uninstall
```

Machines gone, Claude unplugged, relish removed. **Your laptop is back where it started.**
---
@layout outro
@step feedback
@section Your turn
@kicker 06 / Your turn
@scrappy plate: Order up.
@gravy-class plate
@notes That's it. Reliaburger is young, and that is the exciting part: right now you can shape where it goes. Scan the left code and tell us what broke, what is missing and what confused you. It takes two minutes and Miko reads every one. Or skip the form: the right code is the repository. Small fixes, docs and tests can go straight to a pull request. Thank you.

## Munch it. Break it. Tell us.

:::qrs
![QR code for reliaburger.com/feedback](assets/qr-feedback.png)
### Feedback
Two minutes. Read by Miko.
[reliaburger.com/feedback](https://reliaburger.com/feedback)

![QR code for the Reliaburger repository on GitHub](assets/qr-repo.png)
### Or send a pull request
Small fixes, docs and tests go straight in.
[github.com/reliaburger/reliaburger](https://github.com/reliaburger/reliaburger)
:::
