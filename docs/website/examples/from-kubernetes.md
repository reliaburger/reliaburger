<!-- Generated from docs/website/examples/from-kubernetes.html by `make agent-docs`: edit the page, not this file. -->

WORKED EXAMPLE · COMING FROM KUBERNETES

# An app from Kubernetes YAML.

A Deployment, its Service, an Ingress and a ConfigMap: four Kubernetes objects that become one Reliaburger app. `relish import` converts them and tells you what it had to approximate.

## The Kubernetes YAML

**Before you start:** the checks need only `relish`; running it needs a cluster. The laptop quickstart is enough: see [Install](https://reliaburger.com/#install). On a laptop cluster the ingress answers on port 18080 of your computer, which is where the addresses below point; on servers it's port 80 of every node.

FILE hello.yaml

```yaml
apiVersion: v1
kind: ConfigMap
metadata:
  name: hello-config
data:
  GREETING: hello
  LOG_LEVEL: info
---
apiVersion: apps/v1
kind: Deployment
metadata:
  name: hello
spec:
  replicas: 2
  selector:
    matchLabels:
      app: hello
  template:
    metadata:
      labels:
        app: hello
    spec:
      containers:
        - name: hello
          image: nginx:1.27-alpine
          ports:
            - containerPort: 80
          envFrom:
            - configMapRef:
                name: hello-config
          resources:
            requests:
              cpu: 50m
              memory: 16Mi
            limits:
              cpu: 200m
              memory: 64Mi
          readinessProbe:
            httpGet:
              path: /
              port: 80
---
apiVersion: v1
kind: Service
metadata:
  name: hello
spec:
  selector:
    app: hello
  ports:
    - port: 80
      targetPort: 80
---
apiVersion: networking.k8s.io/v1
kind: Ingress
metadata:
  name: hello
spec:
  rules:
    - host: hello.localhost
      http:
        paths:
          - path: /
            pathType: Prefix
            backend:
              service:
                name: hello
                port:
                  number: 80
```

## Import it

RUN sh

```sh
relish import -f hello.yaml > hello.toml
relish lint hello.toml
```

The TOML goes to standard output and the report to standard error, so the redirect leaves the report on your screen:

OUTPUT relish import -f hello.yaml > hello.toml

```text
Converted:
  + Deployment/hello → [app.hello]

Approximated (review recommended):
  ~ Deployment/hello — envFrom ConfigMap/hello-config flattened into 2 env value(s); later changes to the ConfigMap won't reach it
```

The Service and the Ingress don't get apps of their own. The Service belongs to the Deployment its `selector` picks, so its port becomes the app's `port`, and the Ingress becomes the app's `ingress`. The ConfigMap's values are copied into `env`, which is the approximation the report flags: change the ConfigMap later and the app won't see it. Here's what the import wrote:

FILE hello.toml

```toml
[app.hello]
image = "nginx:1.27-alpine"
replicas = 2
port = 80
memory = "16777216-67108864"
cpu = "50m-200m"

[app.hello.health]
path = "/"
protocol = "http"
restart = false

[app.hello.env]
GREETING = "hello"
LOG_LEVEL = "info"

[app.hello.ingress]
host = "hello.localhost"
path = "/"
```

The readiness probe became the health check, with `restart = false`: Kubernetes never restarts a pod for failing readiness alone, so neither does the import. Memory comes out in bytes; `"16Mi-64Mi"` means the same, if you'd rather keep the file tidy.

OUTPUT relish lint hello.toml

```text
config valid: 1 app(s), 0 job(s)
```

## Run it

RUN sh

```sh
relish apply hello.toml --wait
curl http://hello.localhost:18080
```

That's nginx's welcome page, through the ingress, from either replica. You don't have to keep the TOML: `relish apply -f hello.yaml` converts the YAML in memory and applies it, printing the same report first.

## What doesn't convert

Eleven kinds convert: Deployment, StatefulSet, DaemonSet, Service, Ingress, ConfigMap, Secret, Job, CronJob, HorizontalPodAutoscaler and Namespace. Anything else (NetworkPolicy, PersistentVolumeClaim, custom resources) lands in the report's Dropped list and isn't applied. In CI, `relish import --strict` fails on any approximation or dropped resource, so this example would fail it on the ConfigMap. The [Kubernetes chapter](https://github.com/reliaburger/reliaburger/blob/main/docs/manual/09_kubernetes.md) lists every field, and [the comparison](https://reliaburger.com/compare/kubernetes) what changes day to day.

---

The Markdown copy of <https://reliaburger.com/examples/from-kubernetes>.
