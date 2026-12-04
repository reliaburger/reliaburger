<!-- Generated from docs/website/examples/static-site.html by `make agent-docs`: edit the page, not this file. -->

WORKED EXAMPLE · INGRESS

# A static site behind ingress.

Two nginx replicas serving one page, reached by host name through the ingress built into every node. No load balancer, no ingress controller to install.

## The config

**Before you start:** the checks need only `relish`; running it needs a cluster. The laptop quickstart is enough: see [Install](https://reliaburger.com/#install). On a laptop cluster the ingress answers on port 18080 of your computer, which is where the addresses below point; on servers it's port 80 of every node.

FILE site.toml

```toml
# Two nginx replicas behind the ingress, serving one page.
[app.site]
image = "nginx:1.27-alpine"
port = 80
replicas = 2
cpu = "50m-200m"
memory = "16Mi-64Mi"

[app.site.health]
path = "/"

[app.site.ingress]
host = "site.localhost"

[[app.site.config_file]]
path = "/usr/share/nginx/html/index.html"
content = """
<!doctype html>
<title>Hello from Reliaburger</title>
<h1>Hello from Reliaburger</h1>
"""
```

`[app.site.ingress]` routes requests for `site.localhost` to the app's port; each node's ingress picks a healthy instance. The page itself is a `config_file`: every instance gets its own read-only copy, mounted where nginx looks. The health check asks for `/`, so an instance gets traffic only once nginx answers.

## Check it

RUN sh

```sh
relish lint site.toml
```

OUTPUT relish lint site.toml

```text
config valid: 1 app(s), 0 job(s)
```

## Run it

RUN sh

```sh
relish apply site.toml --wait
relish routes
curl http://site.localhost:18080
```

`relish routes` shows the ingress's routing table, with `site.localhost` in it. Any name under `.localhost` reaches your own computer, so the browser and `curl` find the laptop cluster without a DNS record. Either replica answers with the page:

ON YOUR CLUSTER curl http://site.localhost:18080

```text
<!doctype html>
<title>Hello from Reliaburger</title>
<h1>Hello from Reliaburger</h1>
```

## Make it yours

- A real site is more than one file, so bake it into an image: a Dockerfile of `FROM nginx:1.27-alpine` and `COPY dist/ /usr/share/nginx/html/`, and a `[build.site]` section with `destination = "pickle://site:v1"`. `relish build` builds it on the cluster and pushes it to the cluster's registry, no Docker on your laptop. The [five-minute tour](https://github.com/reliaburger/reliaburger/blob/main/docs/manual/08_five-minute-tour.md) does exactly that.
- HTTPS: `tls = "cluster"` serves a certificate from the cluster's own CA, which renews itself; your clients need to trust that CA. For a public site, put your certificate in each node's `[ingress]` `tls_cert` and `tls_key` and set `tls = "explicit"`. There's no ACME (Let's Encrypt) yet.
- Several apps can share a host on different `path`s; the longest matching path wins. The [networking chapter](https://github.com/reliaburger/reliaburger/blob/main/docs/manual/03_networking.md#ingress) covers rate limits and WebSockets.

---

The Markdown copy of <https://reliaburger.com/examples/static-site>.
