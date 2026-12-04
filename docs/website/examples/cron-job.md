<!-- Generated from docs/website/examples/cron-job.html by `make agent-docs`: edit the page, not this file. -->

WORKED EXAMPLE · SCHEDULED WORK

# A cron job.

A job with a `schedule` runs on that schedule, in UTC, as a container that exits when it's done. The cluster keeps the schedule, so it runs whichever node is up.

## The config

**Before you start:** the checks need only `relish`; running it needs a cluster. The laptop quickstart is enough: see [Install](https://reliaburger.com/#install).

FILE cleanup.toml

```toml
# Every five minutes, in UTC. Swap in your own image and command.
[job.cleanup]
image = "public.ecr.aws/docker/library/busybox@sha256:9532d8c39891ca2ecde4d30d7710e01fb739c87a8b9299685c63704296b16028"
command = ["/bin/sh", "-c", "echo cleaning up at $(date -u +%H:%M)"]
schedule = "*/5 * * * *"
cpu = "50m-100m"
memory = "16Mi-32Mi"
max_attempts = 2          # 1 to 10
task_timeout_secs = 300   # without one, a stuck run holds up every later one
```

The schedule uses the dialect of Kubernetes' CronJob: five fields (minute, hour, day of month, month, day of week), or a macro such as `@daily`. This one runs every five minutes so you see it work; `0 3 * * *` is 03:00 UTC every day.

A run that fails gets `max_attempts` tries in all. `task_timeout_secs` stops one that hangs. Give every scheduled job one: by default a run that's still going when the next is due makes that one skip (`overlap = "forbid"`), so without a deadline a stuck run would hold up every later one. A missed run isn't caught up later either. The image is pinned by digest, so every run is the same build.

## Check it

RUN sh

```sh
relish lint cleanup.toml
relish apply cleanup.toml --dry-run
```

OUTPUT relish lint cleanup.toml

```text
config valid: 0 app(s), 1 job(s)
```

OUTPUT relish apply cleanup.toml --dry-run

```text
Relish apply plan:

  + job.cleanup
      image     public.ecr.aws/docker/library/busybox@sha256:9532d8c39891ca2ecde4d30d7710e01fb739c87a8b9299685c63704296b16028
      command   /bin/sh -c echo cleaning up at $(date -u +%H:%M)
      schedule  */5 * * * *
Plan: 1 to create, 0 to update, 0 unchanged.
No live comparison was available; creates are an offline assumption.

(dry run — nothing deployed)
```

## Run it

RUN sh

```sh
relish apply cleanup.toml
relish jobs --definitions
relish jobs
relish logs cleanup
```

`relish jobs --definitions` lists the schedule; `relish jobs` lists its runs with their outcomes, once the first one has come round. `relish logs cleanup` prints what the runs printed, a line like `cleaning up at 03:05` each.

To stop it, `relish stop cleanup` turns off the schedule and cancels the runs it still holds.

## Make it yours

- A job has no volume, so write what it makes somewhere else: an app's API, a database, object storage.
- A job that changes things outside the cluster (sends email, charges a card) keeps the default `replay_unknown = false`: when a node is lost mid-run, the cluster can't tell whether the run finished, so it waits for you rather than run it twice.
- A job that has to run before an app is published, such as a migration, is a hook: see [the Postgres example](https://reliaburger.com/examples/web-app-with-postgres). The [batch jobs chapter](https://github.com/reliaburger/reliaburger/blob/main/docs/manual/14_batch-jobs.md) has every field.

---

The Markdown copy of <https://reliaburger.com/examples/cron-job>.
