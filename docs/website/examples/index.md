<!-- Generated from docs/website/examples/index.html by `make agent-docs`: edit the page, not this file. -->

WORKED EXAMPLES

# Real apps, whole configs.

Each example is a common shape with its full config, the commands to check and run it, and what they print. Copy one, change the image, and you're most of the way there.

## The examples

APP AND DATABASE

### [A web app with Postgres](https://reliaburger.com/examples/web-app-with-postgres)

Two replicas behind the ingress, a migration hook, Postgres on a managed volume and an encrypted password.

BACKGROUND WORK

### [A worker with a queue](https://reliaburger.com/examples/worker-with-a-queue)

Redis as a queue on a volume and three workers taking jobs off it, with a clean stop.

SCHEDULED WORK

### [A cron job](https://reliaburger.com/examples/cron-job)

A job on a cron schedule, with retries, a deadline and what happens to a run that overlaps the next.

INGRESS

### [A static site behind ingress](https://reliaburger.com/examples/static-site)

nginx serving a page by host name through the ingress built into every node.

COMING FROM KUBERNETES

### [An app from Kubernetes YAML](https://reliaburger.com/examples/from-kubernetes)

A Deployment, Service, Ingress and ConfigMap imported into one app, and what the import approximates.

BATCH WORK

### [A batch array](https://reliaburger.com/examples/batch-array)

A thousand indexed tasks from one template, with per-task results and retries.

## How they're checked

Every example is part of Reliaburger's test suite (`tests/suite/gallery.rs`), so an example can't quietly drift from the code. Each config passes `relish lint`; each `relish` command parses with the real CLI and exists in the release the installer installs; and every block headed **OUTPUT** is what the command prints, because the test runs it and compares. Output headed **ON YOUR CLUSTER** needs a running cluster, so the test can't run it.

Every page has a Markdown copy beside it (add `.md` to the address), and [llms.txt](https://reliaburger.com/llms.txt) lists them, so your agent can read the same examples you do.

## Before you start

You need a cluster for everything but the checks. The laptop quickstart builds one in Linux VMs on a Mac with Apple silicon or a Linux machine: see [Install](https://reliaburger.com/#install). On it, the ingress answers on port 18080 of your computer. The [manual](https://github.com/reliaburger/reliaburger/tree/main/docs/manual) covers every field the examples use, and `relish manual` prints it.

---

The Markdown copy of <https://reliaburger.com/examples/>.
