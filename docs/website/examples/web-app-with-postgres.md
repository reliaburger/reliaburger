<!-- Generated from docs/website/examples/web-app-with-postgres.html by `make agent-docs`: edit the page, not this file. -->

WORKED EXAMPLE · APP AND DATABASE

# A web app with Postgres.

Two replicas of your web app behind the ingress, a migration that has to succeed before each release, and Postgres keeping its data on a volume. Reliaburger has no managed database, so Postgres runs as an ordinary app, the way it would on one server.

## What you'll run

**Before you start:** the checks need only `relish`; running it needs a cluster. The laptop quickstart is enough: see [Install](https://reliaburger.com/#install). On a laptop cluster the ingress answers on port 18080 of your computer, which is where the addresses below point; on servers it's port 80 of every node.

- `db`: the official `postgres:17` image, one replica, its data on a managed volume.
- `web`: your app's image, two replicas, health-checked, behind the ingress at `shop.localhost`.
- `migrate`: a job that runs your migration on every apply of `web.toml`, before `web` gets its new spec.

They find each other by name: `web` reaches the database at `db:5432` through the cluster's own DNS, wherever either runs. Apps in one namespace can reach each other; other namespaces can't.

## Encrypt the password

The password goes into the config encrypted to the cluster's public key, so the files are safe to commit. Make one and encrypt it twice: once on its own for Postgres, once inside the URL your app reads.

RUN sh

```sh
DB_PASSWORD=$(openssl rand -hex 16)
relish secret encrypt --pubkey "$(relish secret pubkey)" "$DB_PASSWORD"
relish secret encrypt --pubkey "$(relish secret pubkey)" "postgres://shop:$DB_PASSWORD@db:5432/shop"
```

Each `encrypt` prints a value that starts `ENC[AGE:`. Paste the first over `ENC[AGE:...]` in `db.toml`, and the second over both in `web.toml`. Encryption happens on your machine; only the node that starts an instance decrypts, into that instance's environment.

The value is on the command line, so while the command runs another user on your machine could see it in the process list. From 0.3.4, `relish secret encrypt` can read it from standard input instead: `printf %s "$DB_PASSWORD" | relish secret encrypt --pubkey "$(relish secret pubkey)"`.

## The database

FILE db.toml

```toml
# Postgres as an ordinary app, its data on a managed volume.
[app.db]
image = "postgres:17"
port = 5432
memory = "256Mi-1Gi"
env.POSTGRES_USER = "shop"
env.POSTGRES_DB = "shop"
env.POSTGRES_PASSWORD = "ENC[AGE:...]"
# A directory inside the volume, as the image's documentation advises
# when the data directory is a mount point.
env.PGDATA = "/var/lib/postgresql/data/pgdata"

[[app.db.volumes]]
path = "/var/lib/postgresql/data"
```

The volume has no `source`, so it's managed: Bun creates it on the node where `db` first starts, and it survives restarts and redeploys. It's local storage, not a network disk, so `db` stays on that node from then on, and waits for it if the node is away. Add `size = "10Gi"` to cap it on a node that runs as root. There's no health check, because Reliaburger's checks are HTTP and Postgres doesn't speak it; `db` counts as ready once it's running.

## The app

FILE web.toml

```toml
# Your web app: two replicas behind the ingress.
[app.web]
image = "ghcr.io/example/shop:1.0"
port = 8080
replicas = 2
cpu = "100m-500m"
memory = "128Mi-256Mi"
env.DATABASE_URL = "ENC[AGE:...]"

[app.web.health]
path = "/healthz"

[app.web.ingress]
host = "shop.localhost"

# The schema migration: it has to succeed before web gets its new spec.
[job.migrate]
image = "ghcr.io/example/shop:1.0"
command = ["/shop", "migrate"]
run_before = ["app.web"]
env.DATABASE_URL = "ENC[AGE:...]"
```

Put your own image where `ghcr.io/example/shop:1.0` is: anything that reads `DATABASE_URL`, answers HTTP on port 8080, and returns 200 on `/healthz` once it's ready. Change `/shop migrate` to your migration command.

`run_before` makes `migrate` a deployment hook: the cluster publishes the apps in this file only once it has succeeded, so a failed migration leaves the running version alone. A hook gets one attempt and a 600-second deadline, so a migration that fails isn't repeated by itself. That's also why the database has a file of its own. A hook holds back every app in its apply, so with `db` in `web.toml` the migration would wait for a database that waits for it.

## Check it before you apply

Neither command needs a cluster. `lint` validates a file the way the cluster will; `apply --dry-run` shows what an apply would create, and when no cluster answers it says the plan is an offline assumption.

RUN sh

```sh
relish lint db.toml
relish lint web.toml
relish apply web.toml --dry-run
```

OUTPUT relish lint db.toml

```text
config valid: 1 app(s), 0 job(s)
```

OUTPUT relish lint web.toml

```text
config valid: 1 app(s), 1 job(s)
```

OUTPUT relish apply web.toml --dry-run

```text
Relish apply plan:

  + app.web
      image     ghcr.io/example/shop:1.0
      replicas  2
      port      8080
      health    /healthz
      memory    134217728-268435456
      cpu       100m-500m

  + job.migrate
      image     ghcr.io/example/shop:1.0
      command   /shop migrate
Plan: 2 to create, 0 to update, 0 unchanged.
No live comparison was available; creates are an offline assumption.

(dry run — nothing deployed)
```

## Run it

RUN sh

```sh
relish apply db.toml --wait
relish apply web.toml --wait
relish apps
relish logs web
```

`--wait` returns once every app in the file runs its replicas and passes its health checks, so the second apply starts with the database up. Postgres takes a few seconds to accept connections after it starts, so have your migration retry its first connection. Then open `http://shop.localhost:18080`. `relish apps` lists both apps with their state, problems first, and `relish logs web` shows what your app printed.

## Make it yours

- A new release of your app is a new `image` tag and `relish apply web.toml`: the migration runs, then the nodes replace `web`'s instances one at a time behind their health checks.
- Back the database up with a cron job running `pg_dump` (see [the cron example](https://reliaburger.com/examples/cron-job)), or with volume snapshots on Btrfs (`relish snapshot`).
- The manual has the rest: [volumes](https://github.com/reliaburger/reliaburger/blob/main/docs/manual/11_images-and-volumes.md#volumes), [secrets](https://github.com/reliaburger/reliaburger/blob/main/docs/manual/10_security.md#secrets) and [deployment hooks](https://github.com/reliaburger/reliaburger/blob/main/docs/manual/14_batch-jobs.md).

---

The Markdown copy of <https://reliaburger.com/examples/web-app-with-postgres>.
