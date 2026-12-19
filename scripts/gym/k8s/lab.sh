#!/usr/bin/env bash
# The k3s lab for the Kubernetes side of the agent comparison (#1679).
#
# Three Lima VMs (gymk8s-1, -2, -3) on one user-v2 network, with k3s pinned
# in versions.env. gymk8s-1 is the server; the others are agents. Node names
# are gym-1, gym-2 and gym-3, as on the gym's Reliaburger clusters. The
# solver reaches the API server at https://127.0.0.1:16443 with a read-only
# service account (rbac.yaml); the admin kubeconfig never leaves gymk8s-1.
# GYM_INSTANCE (1 to 9) gives several benchmark passes a lab each on one
# host: instance N runs gymk8s-N-1 to -3 with its API server on 16443 + N - 1
# (instance 1, or none, is the lab above), as scripts/gym/instance.py derives.
# GYM_LAB_PREFIX renames the VMs (bench-gymk8s gives bench-gymk8s-1 to -3);
# k8s_cluster.py reads the same variables.
#
#   lab.sh tools              download and check kubectl, the Kubernetes MCP
#                             server, k3s and its images into $GYM_K8S_HOME
#                             (no VMs)
#   lab.sh create             create and start the three VMs, and import the
#                             images every node needs
#   lab.sh reset --nodes N [--chaos-mesh] [--prometheus]
#                             a fresh k3s on the first N VMs (1 to 3): what
#                             the gym runs before every run, as the
#                             Reliaburger side starts a fresh cluster. Each
#                             flag installs that add-on offline (below)
#   lab.sh status             the VMs, the k3s nodes and the add-ons
#   lab.sh versions           what the lab runs, for the record
#   lab.sh delete             delete the three VMs
#
# The add-ons are design 2 of the chaos scenarios' headline k3s lab (#1679):
# Chaos Mesh and Prometheus, pinned in versions.env, each installed from its
# Helm chart through k3s's own HelmChart support (no `helm` binary), with
# images `create` pulled once. Chaos Mesh injects only into namespaces
# annotated chaos-mesh.org/inject=enabled. Prometheus scrapes annotated pods
# and each kubelet's cAdvisor, and its read-only HTTP API is forwarded to
# http://127.0.0.1:19090 (19090 + N - 1 for instance N). A lab created
# before the add-ons existed needs `delete` and `create` for that port.
#
# GYM_LAB_DRY_RUN=1 prints each command instead of running it, which is how
# the portable tests check the steps without a VM. Nothing here touches a VM
# whose name doesn't start with the prefix and a dash.
set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=/dev/null
. "$here/versions.env"

GYM_K8S_HOME=${GYM_K8S_HOME:-$HOME/github/rb-wt/gym-k8s}
LIMACTL=${GYM_LIMACTL:-limactl}
DRY_RUN=${GYM_LAB_DRY_RUN:-}
# The instance names everything this lab owns that another lab on the same
# host would otherwise share: the VMs, the API server's host port and the
# workload image's copy in $GYM_K8S_HOME. The downloaded tools stay shared.
INSTANCE=${GYM_INSTANCE:-1}
case "$INSTANCE" in
    [1-9]) ;;
    *) echo "lab: refusing GYM_INSTANCE=$INSTANCE: use a number from 1 to 9" >&2; exit 1 ;;
esac
if [ "$INSTANCE" = 1 ]; then
    PREFIX=${GYM_LAB_PREFIX:-gymk8s}
    GYM_IMAGE_TAR=$GYM_K8S_HOME/k3s/gym-image.tar
    ADDON_TAR=$GYM_K8S_HOME/k3s/addon-images.tar
else
    PREFIX=${GYM_LAB_PREFIX:-gymk8s-$INSTANCE}
    GYM_IMAGE_TAR=$GYM_K8S_HOME/k3s/gym-image-$INSTANCE.tar
    ADDON_TAR=$GYM_K8S_HOME/k3s/addon-images-$INSTANCE.tar
fi
# A plain lowercase name, so it can't smuggle a shell word into a command or
# name the shared reliaburger-* development VMs.
case "$PREFIX" in
    *[![:lower:][:digit:]-]*|reliaburger*|[![:lower:]]*) echo "lab: refusing GYM_LAB_PREFIX=$PREFIX: use lowercase letters, digits and dashes, starting with a letter" >&2; exit 1 ;;
esac
SERVER=$PREFIX-1
VMS=("$PREFIX-1" "$PREFIX-2" "$PREFIX-3")
API_PORT=$((16443 + INSTANCE - 1))
PROMETHEUS_PORT=$((19090 + INSTANCE - 1))
# gym-shop's archive (versions.env), loaded at every reset when it's there.
SHOP_TAR=${GYM_SHOP_IMAGE_TAR:-$HOME/github/rb-wt/gym-shop/gym-shop.tar}
CHAOS_MESH_CHART=chaos-mesh-$CHAOS_MESH_VERSION.tgz
PROMETHEUS_CHART=prometheus-$PROMETHEUS_CHART_VERSION.tgz
# The add-ons' images, which the charts' values above name.
CHAOS_MESH_IMAGES="cr.chaos-mesh.dev/chaos-mesh/chaos-mesh:v$CHAOS_MESH_VERSION cr.chaos-mesh.dev/chaos-mesh/chaos-daemon:v$CHAOS_MESH_VERSION"
PROMETHEUS_IMAGES="quay.io/prometheus/prometheus:$PROMETHEUS_VERSION"
# The kubelet's grace before the node controller marks a silent node
# NotReady, set rather than left to the default, so the partition
# scenario's settle (70 s) is long enough on any k3s.
GRACE=50s
# Which add-ons this reset installs (reset's flags); create's own reset, none.
WANT_CHAOS_MESH=""
WANT_PROMETHEUS=""
WANT_ADDONS=""

say() { echo "lab: $*" >&2; }
die() { echo "lab: $*" >&2; exit 1; }

run() {
    if [ -n "$DRY_RUN" ]; then
        printf '+ %s\n' "$*"
        return 0
    fi
    "$@"
}

# A command whose output the script needs. In a dry run, a placeholder.
capture() {
    local placeholder=$1; shift
    if [ -n "$DRY_RUN" ]; then
        printf '+ %s\n' "$*" >&2
        echo "$placeholder"
        return 0
    fi
    "$@"
}

on() {
    local vm=$1; shift
    case "$vm" in "$PREFIX"-[123]) ;; *) die "refusing to touch VM $vm" ;; esac
    run "$LIMACTL" shell "$vm" sudo sh -c "$*"
}

arch() {
    case "$(uname -m)" in
        arm64|aarch64) echo arm64 ;;
        x86_64|amd64) echo amd64 ;;
        *) die "unsupported architecture $(uname -m)" ;;
    esac
}

sha256_of() { shasum -a 256 "$1" | awk '{print $1}'; }

download() {
    local url=$1 out=$2
    [ -s "$out" ] && return 0
    run curl -fsSL --retry 3 -o "$out.part" "$url"
    run mv "$out.part" "$out"
}

# Checks a download against a checksum file that lists it; records the
# digest either way, so the record can quote what ran.
check_sum() {
    local file=$1 sums=$2 name=$3
    if [ -n "$DRY_RUN" ]; then
        printf '+ check %s against %s\n' "$file" "$sums"
        return 0
    fi
    local want got
    want=$(awk -v n="$name" '$2 == n || $2 == "*"n { print $1 }' "$sums")
    got=$(sha256_of "$file")
    [ -n "$want" ] || die "$sums lists no $name"
    [ "$want" = "$got" ] || die "$file: sha256 $got, expected $want"
}

check_pinned() {
    local file=$1 want=$2 got
    if [ -n "$DRY_RUN" ]; then
        printf '+ check %s against sha256 %s\n' "$file" "$want"
        return 0
    fi
    got=$(sha256_of "$file")
    [ "$want" = "$got" ] || die "$file: sha256 $got, expected $want (versions.env)"
    record_sum "$file"
}

record_sum() {
    [ -n "$DRY_RUN" ] && return 0
    printf '%s  %s\n' "$(sha256_of "$1")" "$(basename "$1")" >> "$GYM_K8S_HOME/SHA256SUMS"
}

command_tools() {
    local a os bin
    a=$(arch)
    os=$(uname -s | tr '[:upper:]' '[:lower:]')
    bin="$GYM_K8S_HOME/bin"
    run mkdir -p "$bin" "$GYM_K8S_HOME/k3s" "$GYM_K8S_HOME/downloads"
    [ -n "$DRY_RUN" ] || : > "$GYM_K8S_HOME/SHA256SUMS"

    # k3s for the VMs (always Linux), its air-gap images and install script.
    local k3s_tag k3s_url suffix
    k3s_tag=${K3S_VERSION//+/%2B}
    k3s_url="https://github.com/k3s-io/k3s/releases/download/$k3s_tag"
    suffix=""; [ "$a" = arm64 ] && suffix="-arm64"
    download "$k3s_url/k3s$suffix" "$GYM_K8S_HOME/k3s/k3s"
    download "$k3s_url/k3s-airgap-images-$a.tar.zst" "$GYM_K8S_HOME/k3s/k3s-airgap-images.tar.zst"
    download "$k3s_url/sha256sum-$a.txt" "$GYM_K8S_HOME/k3s/sha256sum.txt"
    check_sum "$GYM_K8S_HOME/k3s/k3s" "$GYM_K8S_HOME/k3s/sha256sum.txt" "k3s$suffix"
    check_sum "$GYM_K8S_HOME/k3s/k3s-airgap-images.tar.zst" "$GYM_K8S_HOME/k3s/sha256sum.txt" \
        "k3s-airgap-images-$a.tar.zst"
    download "https://raw.githubusercontent.com/k3s-io/k3s/$k3s_tag/install.sh" "$GYM_K8S_HOME/k3s/install.sh"
    record_sum "$GYM_K8S_HOME/k3s/install.sh"

    # kubectl for the host, with its published checksum.
    download "https://dl.k8s.io/release/$KUBECTL_VERSION/bin/$os/$a/kubectl" "$bin/kubectl"
    download "https://dl.k8s.io/release/$KUBECTL_VERSION/bin/$os/$a/kubectl.sha256" \
        "$GYM_K8S_HOME/downloads/kubectl.sha256"
    if [ -z "$DRY_RUN" ]; then
        [ "$(cat "$GYM_K8S_HOME/downloads/kubectl.sha256")" = "$(sha256_of "$bin/kubectl")" ] \
            || die "kubectl: checksum mismatch"
    fi

    # The Kubernetes MCP server. Its releases publish no checksum file, so the
    # digest is recorded on first download and quoted in the record.
    download "https://github.com/containers/kubernetes-mcp-server/releases/download/v$KUBERNETES_MCP_SERVER_VERSION/kubernetes-mcp-server-$os-$a" \
        "$bin/kubernetes-mcp-server"
    record_sum "$bin/kubernetes-mcp-server"

    run chmod 0755 "$bin/kubectl" "$bin/kubernetes-mcp-server"

    # The add-ons' charts, checked against the digests versions.env pins.
    run mkdir -p "$GYM_K8S_HOME/charts"
    download "https://charts.chaos-mesh.org/$CHAOS_MESH_CHART" "$GYM_K8S_HOME/charts/$CHAOS_MESH_CHART"
    download "https://github.com/prometheus-community/helm-charts/releases/download/prometheus-$PROMETHEUS_CHART_VERSION/$PROMETHEUS_CHART" \
        "$GYM_K8S_HOME/charts/$PROMETHEUS_CHART"
    check_pinned "$GYM_K8S_HOME/charts/$CHAOS_MESH_CHART" "$CHAOS_MESH_CHART_SHA256"
    check_pinned "$GYM_K8S_HOME/charts/$PROMETHEUS_CHART" "$PROMETHEUS_CHART_SHA256"
    say "tools in $bin; digests in $GYM_K8S_HOME/SHA256SUMS"
}

command_create() {
    command -v "$LIMACTL" >/dev/null || [ -n "$DRY_RUN" ] || die "limactl isn't installed"
    [ -s "$GYM_K8S_HOME/k3s/k3s" ] || [ -n "$DRY_RUN" ] || die "run lab.sh tools first"
    local vm
    for vm in "${VMS[@]}"; do
        if [ "$vm" = "$SERVER" ]; then
            run "$LIMACTL" create --name "$vm" --tty=false \
                --set ".portForwards = [{\"guestPort\": 6443, \"hostIP\": \"127.0.0.1\", \"hostPort\": $API_PORT}, {\"guestPort\": 9090, \"hostIP\": \"127.0.0.1\", \"hostPort\": $PROMETHEUS_PORT}] + .portForwards" \
                "$here/lima.yaml"
        else
            run "$LIMACTL" create --name "$vm" --tty=false "$here/lima.yaml"
        fi
    done
    for vm in "${VMS[@]}"; do run "$LIMACTL" start --tty=false --timeout 20m "$vm"; done
    for vm in "${VMS[@]}"; do
        run "$LIMACTL" copy "$GYM_K8S_HOME/k3s/k3s" "$vm:/tmp/k3s"
        run "$LIMACTL" copy "$GYM_K8S_HOME/k3s/install.sh" "$vm:/tmp/k3s-install.sh"
        run "$LIMACTL" copy "$GYM_K8S_HOME/k3s/k3s-airgap-images.tar.zst" "$vm:/tmp/k3s-airgap-images.tar.zst"
        run "$LIMACTL" copy "$here/audit-policy.yaml" "$vm:/tmp/audit-policy.yaml"
        on "$vm" "install -m 0755 /tmp/k3s /usr/local/bin/k3s && install -d /opt/gym/images /etc/gym \
            && install -m 0644 /tmp/k3s-airgap-images.tar.zst /opt/gym/images/ \
            && install -m 0755 /tmp/k3s-install.sh /opt/gym/k3s-install.sh \
            && install -m 0644 /tmp/audit-policy.yaml /etc/gym/audit-policy.yaml"
    done
    # The join token every reset uses, made once.
    on "$SERVER" "head -c 24 /dev/urandom | od -An -tx1 | tr -d ' \n' > /etc/gym/token"
    # One k3s install to pull the workload image, exported for every reset.
    command_reset_nodes 1
    on "$SERVER" "k3s ctr images pull $GYM_IMAGE && k3s ctr images export /opt/gym/images/gym-image.tar $GYM_IMAGE"
    run "$LIMACTL" copy "$SERVER:/opt/gym/images/gym-image.tar" "$GYM_IMAGE_TAR"
    for vm in "${VMS[@]:1}"; do
        run "$LIMACTL" copy "$GYM_IMAGE_TAR" "$vm:/tmp/gym-image.tar"
        on "$vm" "install -m 0644 /tmp/gym-image.tar /opt/gym/images/gym-image.tar"
    done
    # The add-ons' charts and images, kept apart from /opt/gym/images so a
    # reset without them imports nothing more than before.
    run "$LIMACTL" copy "$GYM_K8S_HOME/charts/$CHAOS_MESH_CHART" "$SERVER:/tmp/$CHAOS_MESH_CHART"
    run "$LIMACTL" copy "$GYM_K8S_HOME/charts/$PROMETHEUS_CHART" "$SERVER:/tmp/$PROMETHEUS_CHART"
    run "$LIMACTL" copy "$here/addons/chaos-mesh-values.yaml" "$SERVER:/tmp/chaos-mesh-values.yaml"
    run "$LIMACTL" copy "$here/addons/prometheus-values.yaml" "$SERVER:/tmp/prometheus-values.yaml"
    on "$SERVER" "install -d /opt/gym/charts /opt/gym/addons && \
        install -m 0644 /tmp/$CHAOS_MESH_CHART /tmp/$PROMETHEUS_CHART /tmp/chaos-mesh-values.yaml \
            /tmp/prometheus-values.yaml /opt/gym/charts/ && \
        for image in $CHAOS_MESH_IMAGES $PROMETHEUS_IMAGES; do k3s ctr images pull \$image >/dev/null; done && \
        k3s ctr images export /opt/gym/addons/addon-images.tar $CHAOS_MESH_IMAGES $PROMETHEUS_IMAGES"
    run "$LIMACTL" copy "$SERVER:/opt/gym/addons/addon-images.tar" "$ADDON_TAR"
    for vm in "${VMS[@]:1}"; do
        run "$LIMACTL" copy "$ADDON_TAR" "$vm:/tmp/addon-images.tar"
        on "$vm" "install -d /opt/gym/addons && install -m 0644 /tmp/addon-images.tar /opt/gym/addons/"
    done
    say "created ${VMS[*]}; the API server is at https://127.0.0.1:$API_PORT, Prometheus (reset --prometheus) at http://127.0.0.1:$PROMETHEUS_PORT"
}

address_of() {
    capture "<address of $1>" "$LIMACTL" shell "$1" sh -c \
        "ip -4 -o addr show scope global | awk 'NR == 1 { split(\$4, a, \"/\"); print a[1] }'"
}

interface_of() {
    capture "<interface of $1>" "$LIMACTL" shell "$1" sh -c \
        "ip -4 -o addr show scope global | awk 'NR == 1 { print \$2 }'"
}

uninstall() {
    on "$1" "iptables -F GYM-PARTITION 2>/dev/null; systemctl stop gym-heal.timer gym-heal.service 2>/dev/null; \
        if [ -x /usr/local/bin/k3s-uninstall.sh ]; then /usr/local/bin/k3s-uninstall.sh; fi; \
        if [ -x /usr/local/bin/k3s-agent-uninstall.sh ]; then /usr/local/bin/k3s-agent-uninstall.sh; fi; \
        install -m 0755 /opt/gym/k3s /usr/local/bin/k3s 2>/dev/null || true; true"
}

# k3s-uninstall.sh removes /usr/local/bin/k3s, so keep a copy to put back.
keep_binary() {
    on "$1" "test -x /opt/gym/k3s || install -m 0755 /usr/local/bin/k3s /opt/gym/k3s"
}
PUSH_IMAGE=$here/../rb-lab/push_image.py

# Refuse a gym-shop archive that isn't the pinned build (versions.env).
check_shop_digest() {
    local got
    if [ -n "$DRY_RUN" ]; then
        printf '+ check %s is %s\n' "$SHOP_TAR" "$GYM_SHOP_IMAGE_DIGEST"
        return 0
    fi
    got=$(python3 "$PUSH_IMAGE" --digest "$SHOP_TAR" linux/arm64)
    [ "$got" = "$GYM_SHOP_IMAGE_DIGEST" ] || die "$SHOP_TAR holds $got, not the pinned $GYM_SHOP_IMAGE_DIGEST"
}

# gym-shop into a node's image directory, so k3s imports it at start with the
# rest. A reset without the archive leaves it out, and says so.
shop_image_in() {
    if [ ! -s "$SHOP_TAR" ] && [ -z "$DRY_RUN" ]; then
        say "no gym-shop archive at $SHOP_TAR: the shop scenarios can't run on this reset"
        on "$1" "rm -f /opt/gym/images/gym-shop.tar"
        return 0
    fi
    check_shop_digest
    run "$LIMACTL" copy "$SHOP_TAR" "$1:/tmp/gym-shop.tar"
    on "$1" "install -m 0644 /tmp/gym-shop.tar /opt/gym/images/gym-shop.tar && rm -f /tmp/gym-shop.tar"
}

images_in() {
    local addons=""
    [ -z "$WANT_ADDONS" ] || addons=" && cp /opt/gym/addons/addon-images.tar /var/lib/rancher/k3s/agent/images/"
    on "$1" "install -d /var/lib/rancher/k3s/agent/images && cp /opt/gym/images/* /var/lib/rancher/k3s/agent/images/$addons"
}

# A HelmChart manifest for k3s's helm controller, the chart inline
# (https://docs.k3s.io/add-ons/helm), written where k3s applies manifests.
helm_chart() {
    local name=$1 namespace=$2 chart=$3 values=$4
    on "$SERVER" "{ printf 'apiVersion: helm.cattle.io/v1\nkind: HelmChart\nmetadata:\n  name: %s\n  namespace: kube-system\nspec:\n  targetNamespace: %s\n  createNamespace: true\n  chartContent: %s\n  valuesContent: |-\n' \
        $name $namespace \$(base64 -w0 /opt/gym/charts/$chart); sed 's/^/    /' /opt/gym/charts/$values; } \
        > /var/lib/rancher/k3s/server/manifests/gym-$name.yaml"
}

# Wait for a workload the helm controller's install job creates.
wait_rollout() {
    local namespace=$1 kind_name=$2
    on "$SERVER" "for _ in \$(seq 150); do k3s kubectl -n $namespace get $kind_name >/dev/null 2>&1 && break; sleep 2; done; \
        k3s kubectl -n $namespace rollout status $kind_name --timeout=300s"
}

install_addons() {
    local started=$SECONDS
    if [ -n "$WANT_CHAOS_MESH" ]; then
        helm_chart chaos-mesh chaos-mesh "$CHAOS_MESH_CHART" chaos-mesh-values.yaml
    fi
    if [ -n "$WANT_PROMETHEUS" ]; then
        helm_chart prometheus monitoring "$PROMETHEUS_CHART" prometheus-values.yaml
    fi
    if [ -n "$WANT_CHAOS_MESH" ]; then
        wait_rollout chaos-mesh deployment/chaos-controller-manager
        wait_rollout chaos-mesh daemonset/chaos-daemon
    fi
    if [ -n "$WANT_PROMETHEUS" ]; then
        wait_rollout monitoring deployment/prometheus-server
        # The forward is what the agent uses, so wait for it, not the pod.
        if [ -z "$DRY_RUN" ]; then
            local ready=""
            for _ in $(seq 60); do
                if curl -fsS --max-time 2 "http://127.0.0.1:$PROMETHEUS_PORT/-/ready" >/dev/null 2>&1; then
                    ready=yes; break
                fi
                sleep 2
            done
            [ -n "$ready" ] || die "Prometheus isn't ready at http://127.0.0.1:$PROMETHEUS_PORT"
        else
            printf '+ wait for http://127.0.0.1:%s/-/ready\n' "$PROMETHEUS_PORT"
        fi
    fi
    [ -n "$DRY_RUN" ] || say "add-ons:${WANT_CHAOS_MESH:+ chaos-mesh $CHAOS_MESH_VERSION}${WANT_PROMETHEUS:+ prometheus $PROMETHEUS_VERSION} ready in $((SECONDS - started)) s"
}

# Restart systemd-logind on a VM if it's spinning. On a fresh lab (16
# December 2026) it spun at a whole CPU from boot on one node, db's, which
# took half of that 2-vCPU VM from whatever ran there. It samples logind's
# CPU ticks over 2 s and restarts it past half a CPU, saying so; a quiet
# logind is left alone.
quiet_logind() {
    on "$1" "spun=\$(pid=\$(pgrep -x systemd-logind | head -1); [ -n \"\$pid\" ] || exit 0; \
        a=\$(awk '{print \$14 + \$15}' /proc/\$pid/stat); sleep 2; \
        b=\$(awk '{print \$14 + \$15}' /proc/\$pid/stat); \
        echo \$(( (b - a) * 100 / (2 * \$(getconf CLK_TCK)) ))); \
        if [ \"\${spun:-0}\" -gt 50 ]; then \
            echo \"lab: systemd-logind on $1 used \$spun% of a CPU; restarting it\" >&2; \
            systemctl restart systemd-logind; fi"
}

command_reset_nodes() {
    local nodes=$1 i vm server_ip ip iface
    case "$nodes" in 1|2|3) ;; *) die "--nodes must be 1, 2 or 3" ;; esac
    for vm in "${VMS[@]}"; do keep_binary "$vm"; uninstall "$vm"; done
    server_ip=$(address_of "$SERVER")
    iface=$(interface_of "$SERVER")
    shop_image_in "$SERVER"
    images_in "$SERVER"
    on "$SERVER" "INSTALL_K3S_SKIP_DOWNLOAD=true INSTALL_K3S_VERSION='$K3S_VERSION' \
        K3S_TOKEN=\$(cat /etc/gym/token 2>/dev/null || echo gym-lab) \
        INSTALL_K3S_EXEC='server --node-name gym-1 --node-ip $server_ip --flannel-iface $iface \
        --write-kubeconfig-mode 0600 \
        --kube-apiserver-arg=audit-policy-file=/etc/gym/audit-policy.yaml \
        --kube-apiserver-arg=audit-log-path=/var/lib/rancher/k3s/server/logs/audit.log \
        --kube-apiserver-arg=audit-log-maxage=1 \
        --kube-controller-manager-arg=node-monitor-grace-period=$GRACE' \
        /opt/gym/k3s-install.sh"
    # Not `seq 2 "$nodes"`: BSD seq counts down, so on macOS `seq 2 1` is
    # "2 1" and a one-node reset put an agent on the server itself.
    for ((i = 2; i <= nodes; i++)); do
        vm=$PREFIX-$i
        ip=$(address_of "$vm")
        iface=$(interface_of "$vm")
        shop_image_in "$vm"
        images_in "$vm"
        on "$vm" "INSTALL_K3S_SKIP_DOWNLOAD=true INSTALL_K3S_VERSION='$K3S_VERSION' \
            K3S_URL=https://$server_ip:6443 K3S_TOKEN='$(capture '<token>' "$LIMACTL" shell "$SERVER" sudo cat /etc/gym/token 2>/dev/null || echo gym-lab)' \
            INSTALL_K3S_EXEC='agent --node-name gym-$i --node-ip $ip --flannel-iface $iface' \
            /opt/gym/k3s-install.sh"
    done
    # k3s applies its CoreDNS manifest a few seconds after the server is up,
    # so wait for the deployment to exist before waiting on its rollout.
    on "$SERVER" "for _ in \$(seq 90); do [ \$(k3s kubectl get nodes --no-headers 2>/dev/null | wc -l) -eq $nodes ] && break; sleep 2; done; \
        k3s kubectl wait --for=condition=Ready node --all --timeout=180s && \
        for _ in \$(seq 90); do k3s kubectl -n kube-system get deployment/coredns >/dev/null 2>&1 && break; sleep 2; done; \
        k3s kubectl -n kube-system rollout status deployment/coredns --timeout=180s"
    run "$LIMACTL" copy "$here/rbac.yaml" "$SERVER:/tmp/gym-rbac.yaml"
    on "$SERVER" "k3s kubectl apply -f /tmp/gym-rbac.yaml"
    [ -z "$WANT_ADDONS" ] || install_addons
    for vm in "${VMS[@]}"; do quiet_logind "$vm"; done
    say "k3s $K3S_VERSION on $nodes node(s)"
}

command_status() {
    local vm state
    for vm in "${VMS[@]}"; do
        state=$(capture "<status of $vm>" "$LIMACTL" list --format '{{.Status}}' "$vm" 2>/dev/null || true)
        echo "$vm: ${state:-absent}"
    done
    echo "api server: https://127.0.0.1:$API_PORT"
    on "$SERVER" "k3s kubectl get nodes -o wide 2>/dev/null || echo 'k3s: not running'; \
        k3s kubectl -n kube-system get helmcharts.helm.cattle.io 2>/dev/null | grep -E '^(NAME|chaos-mesh|prometheus) ' || echo 'add-ons: none'" || true
    if [ -n "$DRY_RUN" ]; then
        printf '+ curl http://127.0.0.1:%s/-/ready\n' "$PROMETHEUS_PORT"
    elif curl -fsS --max-time 2 "http://127.0.0.1:$PROMETHEUS_PORT/-/ready" >/dev/null 2>&1; then
        echo "prometheus: ready at http://127.0.0.1:$PROMETHEUS_PORT"
    else
        echo "prometheus: not answering at http://127.0.0.1:$PROMETHEUS_PORT"
    fi
}

command_versions() {
    echo "k3s: $K3S_VERSION"
    echo "kubectl: $KUBECTL_VERSION"
    echo "lima: $(capture "<limactl --version>" "$LIMACTL" --version)"
    echo "image: $GYM_IMAGE"
    echo "kubernetes-mcp-server: $KUBERNETES_MCP_SERVER_VERSION"
    echo "chaos-mesh: $CHAOS_MESH_VERSION (chart sha256 $CHAOS_MESH_CHART_SHA256)"
    echo "prometheus: $PROMETHEUS_VERSION (chart $PROMETHEUS_CHART_VERSION, sha256 $PROMETHEUS_CHART_SHA256)"
    if [ -s "$GYM_K8S_HOME/SHA256SUMS" ]; then sed 's/^/sha256: /' "$GYM_K8S_HOME/SHA256SUMS"; fi
}

command_delete() {
    local vm
    for vm in "${VMS[@]}"; do run "$LIMACTL" delete --force "$vm" || true; done
}

case "${1:-}" in
    tools) command_tools ;;
    create) command_create ;;
    reset)
        [ "${2:-}" = --nodes ] || die "usage: lab.sh reset --nodes N [--chaos-mesh] [--prometheus]"
        nodes=${3:-}
        shift 3 || true
        for flag in "$@"; do
            case "$flag" in
                --chaos-mesh) WANT_CHAOS_MESH=yes ;;
                --prometheus) WANT_PROMETHEUS=yes ;;
                *) die "unknown reset option $flag" ;;
            esac
        done
        WANT_ADDONS=$WANT_CHAOS_MESH$WANT_PROMETHEUS
        command_reset_nodes "$nodes" ;;
    status) command_status ;;
    versions) command_versions ;;
    delete) command_delete ;;
    *) sed -n '2,40p' "$0" | sed 's/^# \{0,1\}//'; exit 2 ;;
esac
