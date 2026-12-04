<!-- Generated from docs/website/examples/worker-with-a-queue.html by `make agent-docs`: edit the page, not this file. -->

WORKED EXAMPLE · BACKGROUND WORK

# A worker with a queue.

Redis holds a list of jobs, and three workers take them off one at a time. The workers are ordinary apps without a port: nothing calls them, they just run.

## What you'll run

**Before you start:** the checks need only `relish`; running it needs a cluster. The laptop quickstart is enough: see [Install](https://reliaburger.com/#install).

- `queue`: the official `redis:7-alpine` image with its append-only file on a managed volume, so queued jobs survive a restart.
- `worker`: three replicas. Here each one is a shell loop around `redis-cli BLPOP`, which waits for a job and prints it. Yours is your own image.

## The config

FILE queue.toml

```toml
# The queue: Redis, its append-only file on a managed volume.
[app.queue]
image = "redis:7-alpine"
command = ["redis-server", "--appendonly", "yes", "--dir", "/data"]
port = 6379
memory = "64Mi-256Mi"

[[app.queue.volumes]]
path = "/data"

# The workers: no port, so no address and no route in. Each takes the
# next job off the list, waits while it's empty, and exits on SIGTERM.
[app.worker]
image = "redis:7-alpine"
command = ["/bin/sh", "-c", "trap 'exit 0' TERM; while true; do redis-cli -h queue BLPOP jobs 0 & wait $! || sleep 1; done"]
replicas = 3
cpu = "50m-200m"
memory = "16Mi-64Mi"
```

`command` replaces the image's entrypoint, as Kubernetes' `command` does. The workers reach Redis as `queue`, its app name, through the cluster's DNS. An app without a `port` gets no address, no service name and no route in, which is what a worker wants.

When an instance stops (a deploy, a scale down, a drained node), Bun sends it SIGTERM and waits before it kills it. With the `trap`, and `redis-cli` run in the background for the shell to `wait` on, this one exits at once, even mid-`BLPOP`: it has no job in hand to lose. A worker in the middle of a job should finish it first; set `stop_grace = "2m"` on the app to give it two minutes.

## Check it

RUN sh

```sh
relish lint queue.toml
```

OUTPUT relish lint queue.toml

```text
config valid: 2 app(s), 0 job(s)
```

## Run it

RUN sh

```sh
relish apply queue.toml --wait
relish exec queue -- redis-cli LPUSH jobs resize-photo-42
relish logs worker | grep -v 'Could not'
```

`relish exec` runs one command in a `queue` instance, here pushing a job. Redis answers with the list's new length:

ON YOUR CLUSTER relish exec queue -- redis-cli LPUSH jobs resize-photo-42

```text
1
```

One of the three workers takes it, and `redis-cli` prints the list's name and the job. Every line starts with the instance that printed it; which worker takes the job varies:

ON YOUR CLUSTER relish logs worker | grep -v 'Could not'

```text
[default__worker-0] jobs
[default__worker-0] resize-photo-42
```

Without the `grep`, the log also starts with a few lines like `[default__worker-1] Could not connect to Redis at queue:6379: Operation not permitted`. They're expected: the workers start alongside the queue and retry once a second, and they stop within a few seconds of the apply.

## Make it yours

- More work, more workers: `relish scale worker --replicas 6`. It lasts until you apply the file again, which puts back the file's count.
- `BLPOP` takes a job off the list for good, so a worker that dies mid-job loses it. For at-least-once delivery, move it to a processing list with `BLMOVE` and remove it when done, or run a queue that acknowledges messages (RabbitMQ, NATS) as an app the same way.
- Work that comes in batches rather than as a stream fits [a batch array](https://reliaburger.com/examples/batch-array) better: the cluster tracks every task's result and retries.

---

The Markdown copy of <https://reliaburger.com/examples/worker-with-a-queue>.
