# Plan: hardware labs an agent can run, and anyone can repeat

On 1 December 2026 the maintainer asked for two things. First, structure the
hardware labs so an agent can do the bulk of a lab by itself. Second, publish
the lab's instructions, so anyone with spare machines can do the same.

Today a Wyse lab takes the maintainer about an hour in front of the units:
- netboot under `sudo`;
- F12 on each unit;
- comparing claim keys on screen;
- the cord test;
- ticking an HTML checklist.

The agent runs the rest from the Mac. 1 December showed how much of that hour
can move to the agent. The units boot from the network first
([#2239](https://github.com/reliaburger/reliaburger/issues/2239)), so the
agent rebooted them over SSH with no F12. The jobs run, the drills and the
measurements then ran for a day with nobody there.

The goal: **the maintainer approves a lab, starts it with one command,
and reads the record.** Everything in between is the agent's job, except
cabling and a unit's first BIOS setup.

## What still needs a person, and the fix for each

| Needs a person because | Fix | Section |
|---|---|---|
| `relish netboot` refuses to run without root (`NetbootError::NeedsRoot`), so only the maintainer can start or stop it | Check whether it needs root on macOS at all. If it does, a narrow sudoers rule, or the maintainer starts it as today | [1](#1-netboot-the-agent-can-start-and-stop) |
| A unit installed with the disk first in its boot order (the installer's default) can't be reinstalled without F12 | `efibootmgr --bootnext` to the network entry over SSH, before the reboot (used on 1 December) | [1](#1-netboot-the-agent-can-start-and-stop) |
| Comparing each claim key with the unit's console | `--trust-lan` on the isolated lab network, where only the Mac and the units are on the switch | [2](#2-claiming-without-the-console) |
| A hung unit (#2163), cold boots, the power cord | A smart plug per unit, with a local HTTP API | [3](#3-power-the-agent-can-switch) |
| Reading the console (the dashboard checks, boot errors before the network is up) | Optional: a USB HDMI capture stick, moved between units | [3](#3-power-the-agent-can-switch) |
| The run sheet is an HTML checklist for a person | A run script that runs each step, checks it and drafts the record | [4](#4-the-run-sheet-as-a-script) |
| Only we know how to run the lab | A manual section and an issue form for anyone with hardware | [5](#5-for-anyone-with-spare-machines) |

## 1. Netboot the agent can start and stop

**Root.** `relish netboot` binds UDP 67 (proxy mode aside), 69 and 4011, and
asks for root. On macOS since 10.14, an unprivileged process may bind ports
below 1024 on any address, so on the Mac the refusal may be a Linux habit.

Step one is to try it. Build relish with the refusal skipped, run
`relish netboot --mode-dhcp-proxy` as the normal user against the QEMU lab
(`image/lab/`), and see whether PXE, TFTP and HTTP all work.
- **If they work:** relish stops refusing on macOS, and the error message
  says so only on Linux.
- **If they don't:** the fallback is a sudoers rule that lets the agent's
  user run `/usr/local/bin/relish netboot *` (the exact installed path)
  without a password. That's the maintainer's call, because it lets the
  agent wipe any machine that network-boots on the lab's interface.

Without either, the maintainer keeps starting netboot as on 1 December, which
works but isn't hands-off.

**Reinstalling without F12.** `--reinstall` already reinstalls each
machine once per run (`src/relish/netboot/installed.rs`). After that the
machine gets "installed already" and boots its disk, so reboot tests can
run while netboot serves. What still needs a person is the boot order. The
installer puts its own entry first, so a unit only network-boots if someone
moved the network first in its firmware (one unit in Phase 4) or presses F12.

On 1 December, wyse-1 and wyse-3 booted their disks and ignored the
netboot, until the agent set `efibootmgr --bootnext` to their IP4 entry
over SSH and rebooted them. `run.sh`'s install step does that for every
unit that answers SSH, and powers off and on, through the plug, any unit
that doesn't.

## 2. Claiming without the console

The claim key on the console protects a claim against another machine
answering for the unit's MAC address. In the isolated lab setup (the
manual's "Isolated, with the Mac as the router"), the switch connects only
the Mac and the lab's units, and the Mac hands out every address. There,
`relish machines claim --trust-lan` gives up little.

The run script uses `--trust-lan` only when `lab.toml` says the network is
isolated. Otherwise the claim waits for the person, as today, unless a
capture stick shows the agent the key.

## 3. Power the agent can switch

One smart plug per unit, with a local HTTP API and no cloud dependency.
Shelly Gen2+ plugs and Tasmota-flashed plugs are the candidates, as in the
[power-cut plan](2026-11-18-plan-power-cut-endurance.md)'s hardware tier
(step 7a, decided on 17 November 2026). The same plugs serve both plans. A
plug lets the agent:
- recover a hung unit;
- cold-boot (#2242's check);
- pull the power cord for real;
- run the power-cut endurance tier.

The network cord can already be pulled from the Mac, which is the router:
its `pf` drops one unit's traffic.

`image/lab/power.sh <unit> on|off|cycle|state` reads the plug's address from
`lab.toml`. Its tests run against a fake plug, a tiny HTTP server in the test.

A USB HDMI capture stick (UVC, about £15) on one unit at a time lets the
agent read the console with `ffmpeg` and an image. It's optional: the console
dashboard checks are the only steps that need it.

## 4. The run sheet as a script

`image/lab/hardware/` holds three things.

**`lab.toml`** describes the lab:
- the network: isolated or home, the Mac's interface, the subnet;
- the units: name, MAC address, expected address, plug, BIOS notes;
- the artefacts directory;
- which steps to run.

The Wyse lab's file is checked in as the example.

**`run.sh <step>|all`** runs the steps in order. Each step:
- is safe to repeat;
- writes `results/NN-<step>.log`, timestamped and with every command shown;
- writes a JSON verdict `results/NN-<step>.json` (`pass`, `fail` or
  `skipped`, with the reason and the numbers);
- stops the run on a failure that makes later steps meaningless (no
  cluster), and goes on otherwise.

The steps are the ones the labs have run so far:

| Step | What it checks | Needs |
|---|---|---|
| preflight | Artefacts against their signed sums, the Mac's router and DHCP, the units answer or are off | — |
| install | Reboot or power on each unit, install with streamed boot logs, time power-on to claim key | netboot ([1](#1-netboot-the-agent-can-start-and-stop)) |
| claim | `relish machines claim --create`, nodes, council, `wtf`, SSH on every node, hostnames (#2604) | [2](#2-claiming-without-the-console) |
| pressure-after-cold-boot | #2242 | plugs, or an SSH reboot as a warm stand-in |
| console | The dashboard's checks | capture stick, else skipped |
| workload-and-cords | Replicas move off a node whose network is cut (`pf`) and whose power is cut (plug), and come back | plugs for power |
| drills | Bun restarts on the leader and a follower, a reboot, filling the cluster (1 December's drills) | — |
| chaos | `relish test --chaos` with the `[testing]` policy it needs | — |
| boot-logs | `relish os boot-logs` on running nodes | — |
| warm-reboots | Ten in a row, each node comes back | — |
| fallback | A broken update falls back; a link that never comes up falls back; the same version stages again (#2602) | plugs for the link-down case |
| os-update | The cluster OS update to the next version | — |
| boot-order | Network-first boot reaches the disk with netboot serving (#2603) | — |
| measurements | Memory, Bun RSS, eMMC writes per file, idle and under load (#2587) | — |
| jobs | `relish bench`'s scenarios for N hours, with the per-minute sampler (1 December's run) | optional, hours |
| soak | The per-minute sampler left running for days | optional, days |

**`record.py`** drafts the dated record in `docs/qualification/` from the
verdicts and logs: the results table, the timings, and the charts (with
`scripts/release/soak_charts.py`'s `draw`, as the
[1 December jobs record](../qualification/2026-12-01-wyse-3040-jobs-throughput/README.md)
does). The agent then writes the prose and files the issues.

The person's view of a lab becomes the same steps rendered for reading:
- the manual section in [5](#5-for-anyone-with-spare-machines) for anyone;
- a status page for the maintainer that shows the verdicts as they land.

The HTML checklist retires.

Tests: `run.sh`'s step logic runs in `image/tests/` against fakes (a fake
`ssh`, a fake plug, a fake `relish`), so each verdict's rules are tested
without hardware. The steps that touch hardware get their evidence from the
labs themselves.

## 5. For anyone with spare machines

**A manual section: "Test it on your own hardware".** It goes in the
appliance chapter (`docs/manual/17_appliance.md`), so `relish manual`, the
site and `relish agent guide` all carry it. It covers:
- what machines work: x86_64 UEFI with network boot and 2 GB of RAM or more,
  and the Wyse 3040 as the tested example;
- the two network setups the chapter already describes, and which one allows
  `--trust-lan`;
- writing `lab.toml` and running `run.sh`, by hand or by an agent;
- what each step's verdict means;
- what to send back.

The [agents page's](https://reliaburger.com/agents) setup playbook gains a
line: an agent can run the lab for its person, after an explicit yes,
because the install erases the machines' disks.

**A "hardware report" issue form**
(`.github/ISSUE_TEMPLATE/hardware-report.yml`). It asks for:
- machine, firmware version and network card;
- image and relish versions;
- the network setup;
- each step's verdict;
- the verdict JSON attached.

`run.sh` writes the form's body for the person to paste, and posts nothing
itself.

**Credit and evidence.** The features page could list the machines a
report has passed on, with links. That's a question below.

## Decisions

The maintainer took every default on 2 December 2026:

1. **Root for netboot:** no sudoers rule. The maintainer starts `relish
   netboot`, and the run script waits for it.
2. **Plugs:** yes, three local-API plugs, shared with the power-cut plan's
   hardware tier, and a capture stick. The choice, from Amazon UK:
   - **Shelly Plus Plug UK** (SNPL-00112UK), about £22 each. It has Shelly's
     Gen2 RPC over plain HTTP with no cloud
     (`/rpc/Switch.Set?id=0&on=false`, and `/rpc/Switch.GetStatus?id=0`
     for the state and watts), a built-in power meter, and setup through
     its own access point and web page, with no app
     ([API](https://shelly-api-docs.shelly.cloud/gen2/ComponentsAndServices/Switch),
     [device](https://kb.shelly.cloud/knowledge-base/shelly-plus-plug-uk)).
   - The runner-up is LocalBytes' UK plug pre-flashed with Tasmota, about
     £15 each, with `/cm?cmnd=Power%20Off`
     ([commands](https://tasmota.github.io/docs/Commands/)).
   - TP-Link's Tapo and Kasa, Meross, Tuya and Matter plugs all need a
     cloud account or a controller for local control, so they're out.
   - Both plugs are 2.4 GHz Wi-Fi only. They join the Mac's home Wi-Fi,
     not the wired lab switch, and the Mac reaches them there.
   - The capture stick is a UGREEN HDMI to USB-C UVC capture card, about
     £15, read with `ffmpeg -f avfoundation`.
3. **`--trust-lan` in the isolated lab:** yes, as the run script's default
   there.
4. **Outside hardware reports:** a "Tested on" list on the features page's
   appliance row, each entry linking its report.

## Order

- **The train after 0.3.5:**
  - the netboot root check and its fix;
  - `run.sh` with the steps the labs have already run, and `record.py`;
  - `power.sh` once plugs arrive.
  
  The next Wyse lab is the first run of the script, with the HTML checklist
  as the fallback.
- **Positioning ([milestone](https://github.com/reliaburger/reliaburger/milestone/38)):**
  the manual section and the issue form, once `run.sh` exists, so the
  instructions point at a tool that works. They sit beside the three-VPS
  walkthrough ([#2553](https://github.com/reliaburger/reliaburger/issues/2553)).
- **The power-cut hardware tier** follows the plugs.

There are no dates, as for the releases.

## Done when

- One Wyse lab runs from netboot to a drafted record, and the maintainer's
  part is approving it, starting netboot (which decision 1 keeps)
  and reading the record.
- Someone outside the project has run the script on their own machines and
  sent a hardware report.
- The manual section, the issue form and the script's fake-hardware tests
  are in.
