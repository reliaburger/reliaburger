<!-- Generated from docs/website/examples/batch-array.html by `make agent-docs`: edit the page, not this file. -->

WORKED EXAMPLE · BATCH WORK

# A batch array.

A thousand tasks from one template, each with its own index, result and retries. The cluster stores the array as a template and a count, not a record per task, and spreads the tasks over the nodes as CPU and memory allow.

## The manifest

**Before you start:** the checks need only `relish`; running it needs a cluster. The laptop quickstart is enough: see [Install](https://reliaburger.com/#install).

FILE shards.toml

```toml
# 1,000 tasks from one template; {index} becomes each task's number.
name = "shards"
namespace = "default"

[[cohort]]
name = "work"
count = 1000
chunk_size = 100
max_attempts = 3
task_timeout_secs = 60

[cohort.template]
image = "public.ecr.aws/docker/library/busybox@sha256:9532d8c39891ca2ecde4d30d7710e01fb739c87a8b9299685c63704296b16028"
command = ["/bin/sh", "-c", "echo task {index} of $RELIABURGER_TASK_COUNT | md5sum"]
cpu = "100m-250m"
memory = "16Mi-32Mi"
```

A manifest is a `name`, a `namespace` and one or more `[[cohort]]` profiles, each a `count` and a job template. `{index}` in the command becomes the task's number, 0 to 999, and every task also gets `RELIABURGER_TASK_INDEX`, `RELIABURGER_TASK_COUNT`, `RELIABURGER_BATCH_ID` and `RELIABURGER_TASK_ATTEMPT`. The cluster hands nodes the work in chunks of `chunk_size` tasks, and each node starts them as its CPU and memory requests allow, next to the apps already running there.

## Check it

RUN sh

```sh
relish batch submit shards.toml --dry-run
```

OUTPUT relish batch submit shards.toml --dry-run

```text
valid manifest: 1 profiles, 1000 tasks
```

## Run it

RUN sh

```sh
relish batch submit shards.toml
relish batch watch 1
relish batch results 2 --failed --limit 20
relish batch results 2 --index 7
```

`submit` prints the manifest's number, 1 on a fresh cluster, and an idempotency key: if the submission times out, submit again with `--idempotency-key` and you get the same run back rather than a second one. `watch` prints a summary a second (successes, the rate, how long the attempts took, where they ran) and returns when the run finishes. Each profile is an array with a number of its own, which `watch` shows, 2 here: `results` takes that one and pages through failures, or looks up a task by index.

## Make it yours

The same array without a file, from the command line:

RUN sh

```sh
relish run --batch shards --count 1000 --chunk 100 --timeout 60 --image public.ecr.aws/docker/library/busybox@sha256:9532d8c39891ca2ecde4d30d7710e01fb739c87a8b9299685c63704296b16028 --cpu 100m-250m --memory 16Mi-32Mi -- /bin/sh -c "echo task {index} | md5sum"
```

- Tasks that need different resources go in separate `[[cohort]]` profiles of one manifest: they're submitted together and cancelled together.
- For short tasks, `runtime = "shared-runc"` in the template runs each task as a process in a warm container instead of starting a container per task.
- Add `--schedule "0 3 * * *"` to `relish run` to run the array on a cron schedule instead of now. The [batch jobs chapter](https://github.com/reliaburger/reliaburger/blob/main/docs/manual/14_batch-jobs.md) covers limits and retention.

---

The Markdown copy of <https://reliaburger.com/examples/batch-array>.
