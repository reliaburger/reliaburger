title: Kill It and Watch It Come Back: Hands-on with Reliaburger
description: Miko Pawlikowski's Reliaburger workshop at SREday Amsterdam, 2 November 2026: what it does, how it differs from Kubernetes, and a hands-on tour.
footer: reliaburger.com · SREday Amsterdam · 2 November 2026
template: plain
date: 2026-11-02
kind: workshop
event: SREday Amsterdam
speaker: Miko Pawlikowski
youtube: https://youtu.be/VgMly97JUNg
---
@layout title
@section Workshop
@kicker Workshop · 28 October 2026
@notes Hey everyone, thanks for coming! I'm Mark. Quick heads-up before we start: I'm not an engineer. I'm the guy who hands out the burgers. If you ask me something really deep, I'll just ask claude for help. Thankfully, the burger is fully documented in the repo, going as far as writing a book about it as the tool is being built. Plan for the next thirty minutes: what Reliaburger actually does, how it's different from Kubernetes, and then you get to play with it on your own laptop. At the end I want your honest feedback. That's the bit I care about most.

# Reliaburger. One agent, one CLI, nothing to assemble.

What it does, how it's different from Kubernetes, and how to play with it, in plain words.

![A burger, stacked](assets/burger-still.webp)

:::tags
Rust
Apache 2.0
0.2.4 prototype
Miko Pawlikowski
:::
---
@layout plain
@section Who's talking
@gravy curious: Brothers. I've met them. They're fine.
@notes Real quick, who we are. There's two of us, and yes, we're brothers. I'm the dietician. I run tech conferences: SREday, LLMday, PLATFORMday, Conf42. I've never run Kubernetes myself, but I've spent five years listening to SREs and platform folks tell me how complicated it's got. Miko's the chef. Ten plus years on platform teams, pager and all. He writes Reliaburger, with Claude and Codex helping out in the kitchen. Ask him anything and the answer starts with 'it depends'. That's all the history you're getting. Let's get to the burger.

## Two brothers, one

:::cards
^ the dietician
### Mark
Runs SREday, LLMday, PLATFORMday and Conf42. Not an engineer, never ran Kubernetes. Five years of listening to SREs complain about complexity. Here to hand you the burger.

^ the chef
### Miko
10+ years of platform teams and pagers. Writes Reliaburger, with Claude and Codex helping. Answers every question with 'it depends'.
:::

Today: What it does, vs Kubernetes, what's different, play with it, your feedback.
---
@layout plain
@section What it does
@kicker 01 / What it does
@notes Okay, so what's the actual job here? Think of a restaurant chain. Your apps are the recipes, your machines are the kitchens. Somebody has to decide which kitchen cooks what. Notice when one catches fire and move the orders somewhere else. Send customers to a kitchen that's open. And do the cleaning at night. That somebody is called an orchestrator. Kubernetes is the famous one, and it's genuinely brilliant. But it comes like flat-pack furniture: you get the core, and then roughly eight more things to put together yourself before your first app goes live. None of them is your app, and every one of them needs updating.

## The job: run your apps on many machines

:::cards
^ 01
### Start
Put each app on a machine that has room for it

^ 02
### Keep alive
Restart what crashes, move what was on a dead machine

^ 03
### Connect
Send visitors, and other apps, to a healthy copy

^ 04
### Do the chores
One-off tasks, nightly clean-ups, or a million at once
:::

:::note
**Kubernetes does this too.** It just arrives as flat-pack furniture: the core, plus around 8 add-ons for networking, certificates, metrics, logs, dashboards, a registry and GitOps. None of them is your app. All of them need upgrading.
:::
---
@layout plain
@section What it does
@kicker 02 / What it does
@gravy box: Two programs. I'd have named them differently.
@notes Reliaburger does the same job with just two programs. That's the whole trick. bun goes on every machine. And every machine is equal, there's no special boss machine. relish is your remote control. You type commands into it, and there's also a screen view in the terminal and a web dashboard if you prefer clicking. All the stuff from that flat-pack list, networking, certificates, logs and so on, is already inside bun and tested together. You describe your apps in a short config file. And if you've got Kubernetes files lying around, it reads those too.

## The whole burger in two binaries

:::cards
^ The agent
### bun
One on every machine, every machine equal.

^ The remote control
### relish
One command line, a terminal UI and a web dashboard.
:::

Already inside bun, tested together:

:::tags
Scheduling
Networking
Front door
Certificates
Secrets
Image store
Metrics
Logs
GitOps
Jobs
Chaos testing
Dashboard
:::

Config: a few lines of TOML. Got Kubernetes YAML? It reads that too, and tells you what it changed.
---
@layout plain
@section The components
@kicker 03 / The components
@notes Fair warning, every part has a food name. It started as a joke and then it just stuck. Grill is the stove, it actually runs your apps. Meat is the person seating guests, it decides which machine gets which app. Council is a little committee: a few machines vote on decisions and write them down, so nothing's lost if one of them dies. Mustard is the office gossip, machines whispering about who's still alive. Onion is the address book, so apps can find each other by name. Wrapper is the front door. And Sesame hands out the keys and ID badges. You don't install any of these. They're all inside bun already.

## The kitchen crew: what keeps it running

:::label Inside bun | Seven parts
| Part | Like | What it does |
|---|---|---|
| Grill | the stove | Actually runs your apps: containers or plain programs |
| Meat | the seating host | Decides which machine gets which app |
| Council | the committee | A few machines vote on decisions and remember them |
| Mustard | the grapevine | Machines whisper who's alive and who went quiet |
| Onion | the address book | Apps find each other by name, no network add-ons |
| Wrapper | the front door | Lets visitors in, sends them to a healthy copy |
| Sesame | keys and badges | Certificates, secrets and who's allowed in |
:::

All seven live inside bun. Nothing to install separately.
---
@layout plain
@section The components
@kicker 04 / The components
@notes And these are the extras. On Kubernetes you'd usually pick, install and update each of these separately. The little grey line on top of each one is what people normally use instead. Pickle is the pantry where your apps are stored. Mayo checks the vital signs, how busy everything is. Ketchup keeps the diary, that's your logs. Lettuce follows the recipe in your Git repo and keeps everything matching it. Smoker is the fire drill: it breaks stuff on purpose so you can practise. And Brioche is the window you watch it all through. Six things you don't have to go shopping for.

## Built in, not bolted on

:::cards
^ Instead of Harbor
### Pickle, the pantry
Stores your app images, shared between machines

^ Instead of Prometheus + Grafana
### Mayo, vital signs
CPU, memory and your app's own metrics

^ Instead of Loki
### Ketchup, the diary
Every app's logs, from every machine, searchable

^ Instead of Argo CD or Flux
### Lettuce, the recipe
Keeps the cluster matching what's in your Git repo

^ Instead of Chaos Mesh
### Smoker, the fire drill
Breaks things on purpose, safely, then cleans up

^ Instead of Lens
### Brioche, the window
A web dashboard and a terminal UI
:::
---
@layout plain
@section Jobs
@kicker 05 / Jobs
@notes Okay, this is the big news since last time I talked about it. Since version 0.2.0, Reliaburger doesn't just run apps that stay up all day. It also runs chores: things that start, do their thing and finish. Four kinds. Run this once. Run this every night. Run this right before a new version goes live, like updating the database. And huge batches, where you say 'here's one recipe, do it a million times'. To ship 0.2.0 it had to handle a hundred million jobs a day. It did about 4,600 a second for twelve hours straight, with apps running next to it and machines being switched off on purpose. And 0.2.3 is being tested right now for two billion in a single day, on three machines. Being tested, not done yet!

## New in 0.2: chores, not just apps

:::cards
^ Once
### Run it once
Send this month's invoices

^ Cron
### Every night
Clean up old files at 3 am

^ Hook
### Before a deploy
Update the database, then start the new version

^ Array
### Giant batches
Resize a million photos: one recipe and a count
:::

:::cols
^ The 0.2.0 exit test
### 4,600
jobs a second for 12 hours, next to running apps, with machines killed on purpose
+++
^ Being tested for 0.2.3
### 2 billion
small jobs in one real day, on three machines
:::
---
@layout plain
@section Jobs
@kicker 06 / Jobs
@gravy yawn: A few lines. I've read longer menus.
@notes So what does a chore actually look like? Just a few lines. On the left is the real file, on the right is how I'd read it out loud. The migrate one runs before the new version of the API goes live. If it fails, the new version just doesn't go out. The cleanup one runs every night at three. Two things I really like here. Chores share the machines with your apps and wait their turn, so a big batch can't squeeze your website. And if a machine dies halfway through and it's not sure the chore finished, it doesn't guess. It stops and asks you. Way better than, say, charging a customer twice.

## A chore is a few lines

```toml jobs.toml
[job.migrate]
image = "database-tools:v1"
command = ["/migrate"]
run_before = ["app.api"]
[app.api]
image = "api:v2"
[job.cleanup]
image = "database-tools:v1"
command = ["/cleanup"]
schedule = "0 3 * * *"
```

- Before api:v2 goes live, run /migrate. If it fails, the new version isn't published.
- Every night at 03:00 UTC, run /cleanup. Missed nights are skipped, never piled up.
- Chores wait their turn for room. A big batch can't squeeze your website.
- Not sure a chore finished? It holds and asks you, instead of doing it twice.
---
@layout plain
@section Side by side
@kicker 07 / Side by side
@notes This is the one to take a photo of. Same job, very different approach. Kubernetes is a big box of LEGO: you can build anything, but you're the one building it. Reliaburger hands you the burger already put together. Most teams don't actually want to build an orchestrator, they just want their apps running. Every extra piece is one more thing to update, secure and fix at 3am. And to be clear, this isn't a hate letter. Kubernetes is great at what it does. If you need something only Kubernetes has, stay there, honestly.

## Kubernetes vs Reliaburger

:::label Side by side | Kubernetes vs Reliaburger
| | Kubernetes | Reliaburger |
|---|---|---|
| Programs to run | Control plane + ~8 add-ons | 2: bun and relish |
| Machines | Control plane + workers | All equal, leaders are elected |
| Config for one web app | ~10 objects in pages of YAML | One short TOML block |
| Metrics, logs, registry, GitOps, certs | Prometheus, Grafana, Loki, Harbor, Argo CD... | Built in |
| Chores and big batches | Job + CronJob, more tools for huge batches | Built in: [job], relish batch |
| Breaking it on purpose | Chaos Mesh or Litmus | relish fault |
| 'Why is it broken?' | Runbooks, Slack, archaeology | relish wtf, relish path |
| Laptop to cluster | Hours to days | About 5 minutes |
:::
---
@layout plain
@section Side by side
@kicker 08 / Side by side
@gravy look-up: Ten objects. I lost count at four.
@notes Let me make that real. To run one normal website on Kubernetes, you usually end up dealing with around ten different kinds of things, the ones on the left. Each has its own file, its own rules and its own way of breaking. On Reliaburger it's this one little block on the right. The name, which app, how many copies, how to check it's healthy, and the web address. That's it. And if you've already got the Kubernetes files, one command converts them over, and another takes you back. No lock-in.

## One web app: ten objects, or one block

:::cols
### Kubernetes
- Deployment
- ReplicaSet
- Pod
- Service
- Endpoints
- Ingress
- ConfigMap
- Secret
- HorizontalPodAutoscaler
- Certificate

...each with its own file and rules. Before any add-ons.
+++
### Reliaburger

```toml shop.toml
[app.web]
image = "shop:v2"
replicas = 3
port = 8080
[app.web.health]
path = "/healthz"
[app.web.ingress]
host = "shop.example.com"
```
:::
---
@layout plain
@section What's unique
@kicker 09 / What's unique
@notes A few choices make it a bit special. No boss machine. Normal machines get voted onto the committee, and a new leader listens first before it starts giving orders. Even if the leaders are having a really bad day, your apps keep serving visitors. Apps talk to each other directly, no extra network pieces sitting in the middle. Chores live right next to apps, no separate batch setup. And if it isn't sure a chore finished, it asks you. Chaos testing comes with a seatbelt: anything you break fixes itself after a set time, and you have to type 'acknowledge', so you can't do it by accident. And whenever a clever idea got too complicated, Miko picked the boring option. Boring won. Boring usually does.

## Design choices that make it different

:::cards
^ Council
### Elected, not installed
No special master machine. Ordinary machines earn the role.

^ Data plane
### Survives a bad day
Lose the leaders and your apps keep serving visitors.

^ Onion
### No network add-ons
A tiny program in the Linux kernel connects apps directly.

^ Jobs
### Chores next to apps
One queue for room on the machines, no separate batch cluster.

^ Replay
### Never twice by accident
Unsure a chore finished? It waits for your OK.

^ Smoker
### Chaos with a seatbelt
Faults expire on their own, and you must say --acknowledge.
:::

:::note
**Boring won.** Hop on and off any time: it imports and exports Kubernetes YAML. Apache 2.0, no relicensing.
:::
---
@layout step
@section Hands on
@step 1/5
@gravy peek: Laptops out. I'll supervise from here.
@notes Right, your turn! Laptops out. You need a Mac with an M chip, or a Linux machine that can run virtual machines. Around 8 gigs of free memory and 15 gigs of disk. This one line installs relish and builds a real three-machine cluster, in little virtual machines on your laptop. Takes three to five minutes, mostly downloading. Couple of tips: close some Chrome tabs, it needs the memory. If the Wi-Fi's struggling, pair up with your neighbour. And if it asks to add relish to your PATH, just say yes and open a new terminal tab. While that runs, I'll walk you through what's coming.

## Let's play.

```sh Install
curl -fsSL https://reliaburger.com/install.sh | sh -s -- --laptop
```

Three machines on your laptop, in about five minutes.

- Look for: Apple silicon Mac, or Linux with KVM
- 8 GiB free memory
- 15 GiB free disk
- 3-5 min, mostly downloads
---
@layout step
@section Hands on
@step 2/5
@notes Cluster ready? Cool. Let's put a burger on it. These commands grab the demo, build it and start it. No Docker Desktop needed: one of the machines in your cluster builds the app and puts it in the pantry, Pickle. The demo is a literal burger. Every layer, the bun, the lettuce, the cheese, the patty, is its own little app. The counter at the front asks each layer for its bit and stacks up whatever answers. Council status shows the three machines agreeing on who's in charge. Then open that address in your browser. The burger redraws every second, so keep it open, we're about to mess with it.

## Build a burger on the cluster

```sh Terminal
# the cluster's ready? build and serve the demo
curl -fsSL https://reliaburger.com/demo/burger.tar.gz | tar xz
relish build burger/burger.toml
relish images
relish apply burger/burger.toml
relish status
relish council status
curl http://burger.localhost:18080
```

What you'll see:

- A machine builds the app and puts it in Pickle, for Intel and ARM.
- Every layer of the burger is its own little app.
- Three counters, one on each machine.
- Open the address in a browser: the burger redraws every second.
---
@layout step
@section Hands on
@step 3/5
@gravy burger: Ten patties. I'll count them. Slowly.
@notes Now the new bit, chores. This sends off ten of them: eight small patties and two big ones. They spread across your three machines while the burger keeps serving like nothing's happening. Watch the footer of the burger page, it counts the patties as they finish. For the watch command, use whatever number the first command printed. And relish jobs shows you how the run went and how fast. Same machinery that did 4,600 a second in the release test. We're only doing ten, so it's over in seconds.

## Cook some jobs

```sh Terminal
# ten patties, from the same image, next to the apps
relish batch submit burger/jobs.toml
# use the number submit printed
relish batch watch 1
relish jobs
```

What you'll see:

- Ten chores in two sizes: eight small patties and two large ones.
- They spread across the machines while the burger keeps serving.
- The burger's footer counts the patties as they're done.
- relish jobs shows the finished run and how fast it went.
---
@layout step
@section Hands on
@step 4/5
@notes Time to play chef, and then play villain. First we cut the lettuce off from the counter for thirty seconds. You'll see a gap in the burger, then it comes back by itself. Then we swap in blue cheese. Watch it roll out one copy at a time, no downtime. Then we try patty version 3, which is raw. It fails its check and Reliaburger rolls it back on its own. History shows you exactly what happened. Then triple patty! And we kill one on purpose and watch it come back. Events tells you the whole story, from every machine.

## Change the recipe, then break it

```sh Terminal
# cut the lettuce off for 30 seconds: a gap
relish fault partition lettuce --from counter \
    --duration 30s --acknowledge
relish apply burger/cheese-v2.toml
relish apply burger/patty-v3.toml
relish history patty
relish apply burger/triple-patty.toml
relish fault kill patty --acknowledge
relish events --app patty
```

What you'll see:

- A gap where the lettuce was, then it heals by itself.
- Blue cheese rolls out one copy at a time.
- patty-v3 is raw: it fails its health check and gets rolled back.
- Triple patty, then a killed patty comes back.
- events tells the whole story, from every machine.
---
@layout step
@section Hands on
@step 5/5
@notes This is my favourite part. relish path draws every step a request takes from one app to another. On Kubernetes that's usually an afternoon of guessing. Then let's be a bit evil: make the patty 300 milliseconds slower, but only for the counter, and only for two minutes. Open the dashboard and watch. Then switch off a whole machine, node-3. Not node-1 please, that one's your laptop's line into the cluster! Inspect shows three counters again, on the two machines that are left. And then, best command name in the industry: relish wtf. One screen: what's wrong and what to do about it. When you're done, destroy and uninstall. Nothing left behind.

## Ask it what's wrong

```sh Terminal
relish path counter --to patty
relish fault delay patty 300ms --from counter \
    --duration 2m --acknowledge
relish dashboard
# unplug a whole machine
relish local stop node-3
relish inspect counter
relish wtf
# clean up
relish local destroy --yes
relish uninstall
```

What you'll see:

- path draws every hop from the counter to the patty.
- The patty gets slow, only for the counter, only for 2 minutes.
- Lose node-3: three counters again, on the two survivors.
- wtf: one screen of what's wrong and what to do.
- destroy and uninstall leave nothing behind.
---
@layout plain
@section Cheat sheet
@kicker 15 / Cheat sheet
@notes If you remember nothing else, remember these eight. Good one for a photo. Also, relish manual has the whole manual built in. Works offline, and you can search it. And typing just relish on its own opens the screen view in your terminal.

## Eight commands to remember

:::label Cheat sheet | Eight commands
| Command | What it does |
|---|---|
| relish apply | Run what's in this file |
| relish batch submit | Send a batch of chores |
| relish fault | Break it on purpose, safely |
| relish wtf | What's wrong, what to do |
| relish status | What's running, where |
| relish jobs | How the chores went |
| relish path | Follow a request hop by hop |
| relish manual | The whole manual, offline |
:::

relish on its own opens the terminal UI. relish help <command> explains every flag.
---
@layout plain
@section Use cases
@kicker 16 / Use cases
@notes So where could this actually live? These are the places we think it fits, and I'd really love to hear yours. A small product team with a website, an API and some nightly reports on a handful of servers, without a platform team. Shops, branches, factories, with a couple of boxes at each site. Every box is equal, so there's no special one to lose. Number crunching, like resizing a million photos or re-running reports. Your own servers, or a homelab that's outgrown Docker Compose. Practising outages before they happen for real. And learning: there's a whole book on how it's built, right in the repo. Honest bit though: until 1.0, this is for people trying it out, not for production.

## Real-life recipes: where it fits

:::cards
^ Apps + cron
### The small product team
Website, API and nightly reports on a handful of servers. No platform team.

^ Edge
### Shops, branches, factories
A few boxes per site, all equal, nothing special to lose.

^ Task arrays
### Number crunching
Resize a million photos, re-run reports, test every combination.

^ Your servers
### Outgrowing Docker Compose
Your own servers or homelab, moving past one machine.

^ Smoker
### Rehearsing bad days
Practise outages with relish fault before they happen for real.

^ The book
### Learning how it works
The repo is also a book: Building Reliaburger.
:::

:::note
Until 1.0, every cluster is for developers and enthusiasts trying it out, not for production.
:::
---
@layout plain
@section More than Docker Compose, less than Kubernetes
@kicker 17 / Who it's for
@gravy lantern: Goldilocks was a very thorough guest.
@gravy-class wide
@notes Who's it for? More than Docker Compose, less than Kubernetes. Bit of a Goldilocks thing. Teams with a few to a few hundred machines, running websites, APIs, background jobs and big batches, without a full-time platform team. And anyone curious how this stuff works under the hood. Who should stay on Kubernetes? If you need the things on the right, Miko's advice is: stay on Kubernetes, seriously. Some of those are left out on purpose. That said, the next release, 0.2.4, adds ways to plug things in, so one missing feature doesn't have to be a dealbreaker.

## Who it's for

:::cols
### A great fit
- Teams with a few to a few hundred machines
- Web apps, APIs, background jobs and big batches
- No full-time platform team
- People who want to try it, break it and shape it
- Anyone curious how orchestrators work
+++
### Stay on Kubernetes if you need
- Custom resources and operators
- Helm charts as they are, or a service mesh
- Network storage, Windows machines, IPv6
- Production today (it's 0.2.2, pre-1.0)
:::

Some are left out on purpose. 0.2.4 adds extension points, so one missing feature needn't rule it out.
---
@layout plain
@section Roadmap
@kicker 18 / Roadmap
@notes What's cooking next. Each release gets one headline and one test that proves it. 0.2.3, two billion a day, is being tested right now. 0.2.4 lets you add your own house rules and add-ons, without the Kubernetes complexity. 0.3.0 is bare metal in an hour: cheap boxes switch on, boot from the network and turn into a cluster by themselves. 0.4 is about moving running apps between machines, say for maintenance. Then plugging in an AI SRE, an AI helper that can look at your cluster but only acts with your OK. And stronger walls, so an app can run in its own little virtual machine. After that? Honestly, it depends on what people like you need.

## What's cooking next

:::cards
^ 0.2.3
### Two billion a day

^ 0.2.4
### Extension points
House rules and add-ons, no CRDs

^ 0.3.0
### Bare metal in an hour
Cheap boxes boot from the network and join by themselves

^ 0.4.0
### Container migration
Move running apps for maintenance

^ 0.4.2
### Plug in an AI SRE
An AI helper that acts only with your OK

^ 0.4.3+
### Stronger walls
Apps in their own little VMs
:::

After that? It depends on what you need. Help us steer the ship!
---
@layout outro
@section Your turn
@kicker 19 / Your turn
@gravy asleep: I have no feedback. Lovely pub.
@gravy-class wide
@notes And that's it from me! Reliaburger is young, and that's actually the exciting part: right now, you can shape where it goes. Two brothers can't guess what every team needs. You can. Three questions. Shout them out now, or pop them in the form. What would you run on it first? What's missing for your team? What confused you today? Everything lands on a very short list that the person writing the code actually reads. Scan the code, it takes two minutes. Munch it, break it to pieces, and tell us. Thanks so much!

## Munch it. Break to pieces. Tell us.

- What would you run on it first?
- What's missing for your team?
- What confused you today?

:::qrs
![QR code for reliaburger.com/feedback](assets/qr-feedback.png)
### Feedback
Two minutes, read by Miko.
[reliaburger.com/feedback](https://reliaburger.com/feedback)
:::
