# The thirteen promises

| | Promise |
|---|---|
| 1 | An accepted change stays accepted, through crashes and power cuts, while most council nodes keep their disks. |
| 2 | The cluster never splits in two: the smaller side of a network split can't accept changes. |
| 3 | What an app has flushed to disk survives crashes, power cuts and upgrades, unless that disk dies. |
| 4 | An app with a standby never has two writers. While the nodes' clocks agree within about 3 s, an automatic failover loses no more than its `max_loss`. |
| 5 | A bad deploy doesn't take down a working app. |
| 6 | Upgrading Reliaburger doesn't restart your apps, and a node whose new version won't start goes back by itself. |
| 7 | The cluster recovers by itself once a fault ends and most of the council is back, within a published time. |
| 8 | A one-off job never silently runs twice. If its outcome is unknown, it waits for you. |
| 9 | Nothing changes without a valid token, and nothing an agent proposes happens until a person, or a policy a person wrote, approves it. |
| 10 | A backup restores onto new machines. You lose only what came after it. |
| 11 | When Reliaburger says it worked, it worked. If it can't tell, it says so. |
| 12 | What works on 1.0 works on every 1.x: config files, API calls, JSON output and the cluster itself. |
| 13 | One team's secrets stay with that team. |

## What we don't promise

- **An ordinary app can run twice** while a network split lasts. Only an app
  with a standby holds a lease that stops the old copy.
- **Losing most of the council for good** needs a person to recover it.
- **During a council outage** of more than a minute, calls between nodes
  fail, and an app that crashes can't restart. An app with a standby stops
  after about 40 seconds, because it can't tell an outage from being cut off.
- **Pausing a virtual machine** can stop its clock, and then two copies of an
  app with a standby can write for a short time.
- **Tasks in a bulk array** run at least once, so they can repeat.
- **Someone with root on a council node** can read the cluster's secrets.
- **Anything bigger than the size we've measured.**
