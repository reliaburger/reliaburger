/* Onion connect rewrite — intercepts connect() to VIPs.
 *
 * Attached to: BPF_CGROUP_INET4_CONNECT, plus connect6, sendmsg4 and
 * sendmsg6 below (root cgroup v2)
 *
 * When a process calls connect() with a destination in the VIP range
 * (127.128.0.0/16), or with that address v4-mapped (::ffff:127.128.x.y)
 * from an AF_INET6 socket, this program:
 * 1. Notes whether this node's cluster view lease has lapsed
 * 2. Looks up the backend list in backend_map
 * 3. Checks firewall rules (namespace isolation + per-app allow_from)
 * 4. Selects a healthy backend via round-robin, only among backends on
 *    this node once the lease has lapsed
 * 5. Rewrites the destination address and port
 *
 * A policy refusal (lease, fault, isolation) fails connect() with EPERM. A
 * VIP with no healthy backend yet fails it with ECONNREFUSED (#2570).
 *
 * A non-VIP destination is never rewritten, but namespace isolation still
 * applies when destination_map says a workload owns it (a backend's real
 * address, a published host port, a container address), and then the
 * calling cgroup's egress allowlist does.
 */
#include "onion_common.h"
#include "smoker_common.h"

/* ---------- Map definitions --------------------------------------------- */

struct {
    __uint(type, BPF_MAP_TYPE_HASH);
    __uint(max_entries, 65534);
    __type(key, struct backend_key);
    __type(value, struct backend_value);
    __uint(map_flags, BPF_F_NO_PREALLOC);
    RELIABURGER_MAP_PINNING
} backend_map SEC(".maps");

struct {
    __uint(type, BPF_MAP_TYPE_HASH);
    __uint(max_entries, 262144);
    __type(key, struct firewall_key);
    __type(value, struct firewall_value);
    __uint(map_flags, BPF_F_NO_PREALLOC);
    RELIABURGER_MAP_PINNING
} firewall_map SEC(".maps");

struct {
    __uint(type, BPF_MAP_TYPE_HASH);
    __uint(max_entries, 65536);
    __type(key, struct cgroup_ns_key);
    __type(value, struct cgroup_ns_value);
    __uint(map_flags, BPF_F_NO_PREALLOC);
    RELIABURGER_MAP_PINNING
} cgroup_namespace_map SEC(".maps");

/* A delegated task's cgroup -> its run identity (namespace plus job). Grants
 * that name a job key firewall_map on that identity, so they exist before any
 * of the job's tasks does. */
struct {
    __uint(type, BPF_MAP_TYPE_HASH);
    __uint(max_entries, 65536);
    __type(key, __u64);
    __type(value, struct identity);
    __uint(map_flags, BPF_F_NO_PREALLOC);
    RELIABURGER_MAP_PINNING
} cgroup_source_map SEC(".maps");

struct {
    __uint(type, BPF_MAP_TYPE_HASH);
    __uint(max_entries, 131072);
    __type(key, struct destination_key);
    __type(value, struct destination_value);
    __uint(map_flags, BPF_F_NO_PREALLOC);
    RELIABURGER_MAP_PINNING
} destination_map SEC(".maps");

struct {
    __uint(type, BPF_MAP_TYPE_HASH);
    __uint(max_entries, 1);
    __type(key, __u32);
    __type(value, struct view_lease_value);
    __uint(map_flags, BPF_F_NO_PREALLOC);
    RELIABURGER_MAP_PINNING
} view_lease_map SEC(".maps");

/* ---------- Egress allowlist map ---------------------------------------- */

struct {
    __uint(type, BPF_MAP_TYPE_HASH);
    __uint(max_entries, 65536);
    __type(key, struct egress_key);
    __type(value, struct egress_value);
    __uint(map_flags, BPF_F_NO_PREALLOC);
    RELIABURGER_MAP_PINNING
} egress_map SEC(".maps");

/* Exact IPv6 destinations. Same semantics as egress_map. */
struct {
    __uint(type, BPF_MAP_TYPE_HASH);
    __uint(max_entries, 65536);
    __type(key, struct egress6_key);
    __type(value, struct egress_value);
    __uint(map_flags, BPF_F_NO_PREALLOC);
    RELIABURGER_MAP_PINNING
} egress6_map SEC(".maps");

/* CIDR allowlists per family. LPM tries: a lookup returns the entry with
 * the longest matching prefix, so userspace folds the ports of enclosing
 * prefixes into every more-specific entry (see merge_cidr_ports). */
struct {
    __uint(type, BPF_MAP_TYPE_LPM_TRIE);
    __uint(max_entries, 65536);
    __type(key, struct egress_cidr4_key);
    __type(value, struct egress_cidr_value);
    __uint(map_flags, BPF_F_NO_PREALLOC);
    RELIABURGER_MAP_PINNING
} egress_cidr4_map SEC(".maps");

struct {
    __uint(type, BPF_MAP_TYPE_LPM_TRIE);
    __uint(max_entries, 65536);
    __type(key, struct egress_cidr6_key);
    __type(value, struct egress_cidr_value);
    __uint(map_flags, BPF_F_NO_PREALLOC);
    RELIABURGER_MAP_PINNING
} egress_cidr6_map SEC(".maps");

/* Per-cgroup flag: 1 = egress enforcement active for this cgroup.
 * If a cgroup is not in this map, all egress is allowed (no config). */
struct {
    __uint(type, BPF_MAP_TYPE_HASH);
    __uint(max_entries, 65536);
    __type(key, __u64);         /* cgroup ID */
    __type(value, __u32);       /* 1 = enforce egress */
    __uint(map_flags, BPF_F_NO_PREALLOC);
    RELIABURGER_MAP_PINNING
} egress_enabled_map SEC(".maps");

/* ---------- Namespace isolation helpers ---------------------------------- */

/* The calling process's namespace: its own cgroup's binding, or else the
 * binding of its /reliaburger/<namespace> ancestor, which delegated job
 * runtimes and host process workloads inherit. NULL means the caller sits
 * outside Reliaburger's workload cgroups (host daemons, Bun itself) and
 * namespace policy does not apply to it. */
static __always_inline struct cgroup_ns_value *source_namespace(__u64 cg)
{
    struct cgroup_ns_key key = { .cgroup_id = cg };
    struct cgroup_ns_value *ns = bpf_map_lookup_elem(&cgroup_namespace_map, &key);
    if (!ns) {
        key.cgroup_id = bpf_get_current_ancestor_cgroup_id(2);
        ns = bpf_map_lookup_elem(&cgroup_namespace_map, &key);
    }
    return ns;
}

/* Does namespace isolation refuse this caller a destination owned by
 * (namespace, app)? Same namespace passes; another namespace needs an
 * explicit firewall_map grant from allow_from: one for the caller's own
 * cgroup (an app), or else one for the run identity its cgroup is bound to
 * (a delegated task, whose job allow_from names). */
static __always_inline int isolation_denies(__u64 cg, const struct identity *namespace,
                                            const struct identity *app)
{
    struct cgroup_ns_value *src = source_namespace(cg);
    if (!src || same_identity(&src->namespace, namespace))
        return 0;
    struct firewall_key fw_key = {
        .src_cgroup_id = cg,
        .dst           = *app,
    };
    struct firewall_value *fw = bpf_map_lookup_elem(&firewall_map, &fw_key);
    if (!fw) {
        struct identity *source = bpf_map_lookup_elem(&cgroup_source_map, &cg);
        if (source) {
            fw_key.src_cgroup_id = 0;
            fw_key.src = *source;
            fw = bpf_map_lookup_elem(&firewall_map, &fw_key);
        }
    }
    return !fw || fw->action == FIREWALL_DENY;
}

/* Is this real IPv4 destination owned by a workload the caller may not
 * reach? An exact (address, port) entry wins over the address's any-port
 * entry. An address nothing owns passes to the egress check. */
static __always_inline int real_destination_denied(__u64 cg, __u32 ip_be, __u16 port_be)
{
    struct destination_key key = {
        .ip   = ip_be,
        .port = port_be,
        ._pad = 0,
    };
    struct destination_value *owner = bpf_map_lookup_elem(&destination_map, &key);
    if (!owner) {
        key.port = DESTINATION_ANY_PORT;
        owner = bpf_map_lookup_elem(&destination_map, &key);
    }
    if (!owner)
        return 0;
    /* Nobody can tell whose it is, so nobody in a namespace gets there. */
    if (owner->contested)
        return source_namespace(cg) != 0;
    return isolation_denies(cg, &owner->namespace, &owner->app);
}

/* The IPv4 address inside a v4-mapped IPv6 destination, or 0 when the
 * destination is native IPv6. Workload addresses are IPv4 only. */
static __always_inline __u32 mapped_ipv4(struct bpf_sock_addr *ctx)
{
    if (ctx->user_ip6[0] == 0 && ctx->user_ip6[1] == 0 &&
        ctx->user_ip6[2] == bpf_htonl(0x0000FFFF))
        return ctx->user_ip6[3];
    return 0;
}

/* ---------- Egress policy helpers ---------------------------------------- */

/* Write the cgroup id into the first 8 bytes of an LPM key in big-endian
 * order, so both userspace and the kernel produce identical bytes. */
static __always_inline void fill_cgroup_be(__u8 *data, __u64 cg)
{
    data[0] = cg >> 56;
    data[1] = cg >> 48;
    data[2] = cg >> 40;
    data[3] = cg >> 32;
    data[4] = cg >> 24;
    data[5] = cg >> 16;
    data[6] = cg >> 8;
    data[7] = cg;
}

/* Does a CIDR value allow this (network byte order) port? */
static __always_inline int cidr_port_allowed(struct egress_cidr_value *cv,
                                             __u16 port_be)
{
    __u16 n = cv->count;
    if (n > MAX_CIDR_PORTS)
        n = MAX_CIDR_PORTS;

    #pragma unroll
    for (int i = 0; i < MAX_CIDR_PORTS; i++) {
        if (i >= n)
            break;
        if (cv->ports[i] == port_be)
            return 1;
    }
    return 0;
}

/* Is this IPv4 destination allowed for the cgroup? Exact match first,
 * then the CIDR trie. ip_be and port_be are in network byte order. */
static __always_inline int egress4_allowed(__u64 cg, __u32 ip_be, __u16 port_be)
{
    struct egress_key ek = {
        .src_cgroup_id = cg,
        .dst_ip        = ip_be,
        .dst_port      = port_be,
        ._pad          = 0,
    };
    struct egress_value *ev = bpf_map_lookup_elem(&egress_map, &ek);
    if (ev && ev->action == 1)
        return 1;

    struct egress_cidr4_key ck = {};
    ck.prefixlen = CIDR_CGROUP_PREFIX_BITS + 32;
    fill_cgroup_be(ck.data, cg);
    __builtin_memcpy(&ck.data[8], &ip_be, 4);
    struct egress_cidr_value *cv = bpf_map_lookup_elem(&egress_cidr4_map, &ck);
    if (cv && cidr_port_allowed(cv, port_be))
        return 1;

    return 0;
}

/* IPv6 equivalent, including v4-mapped destinations. connect6 routes a
 * v4-mapped VIP before it gets here, as connect4 does, so VIPs stay outside
 * egress policy. sendmsg6 still passes a v4-mapped VIP through: there's no
 * UDP rewrite in either family. */
static __always_inline int egress6_allowed(__u64 cg, struct bpf_sock_addr *ctx)
{
    if (ctx->user_ip6[0] == 0 && ctx->user_ip6[1] == 0 &&
        ctx->user_ip6[2] == bpf_htonl(0x0000FFFF)) {
        __u32 v4 = ctx->user_ip6[3];
        if ((bpf_ntohl(v4) & VIP_MASK) == VIP_PREFIX)
            return 1;
        return egress4_allowed(cg, v4, ctx->user_port);
    }

    struct egress6_key ek = {};
    ek.src_cgroup_id = cg;
    ek.dst_ip[0]     = ctx->user_ip6[0];
    ek.dst_ip[1]     = ctx->user_ip6[1];
    ek.dst_ip[2]     = ctx->user_ip6[2];
    ek.dst_ip[3]     = ctx->user_ip6[3];
    ek.dst_port      = ctx->user_port;
    struct egress_value *ev = bpf_map_lookup_elem(&egress6_map, &ek);
    if (ev && ev->action == 1)
        return 1;

    struct egress_cidr6_key ck = {};
    ck.prefixlen = CIDR_CGROUP_PREFIX_BITS + 128;
    fill_cgroup_be(ck.data, cg);
    __builtin_memcpy(&ck.data[8],  &ek.dst_ip[0], 4);
    __builtin_memcpy(&ck.data[12], &ek.dst_ip[1], 4);
    __builtin_memcpy(&ck.data[16], &ek.dst_ip[2], 4);
    __builtin_memcpy(&ck.data[20], &ek.dst_ip[3], 4);
    struct egress_cidr_value *cv = bpf_map_lookup_elem(&egress_cidr6_map, &ck);
    return cv && cidr_port_allowed(cv, ctx->user_port);
}

/* ---------- Smoker fault maps ------------------------------------------- */

struct {
    __uint(type, BPF_MAP_TYPE_HASH);
    __uint(max_entries, 4096);
    __type(key, struct fault_connect_key);
    __type(value, struct fault_connect_value);
    __uint(map_flags, BPF_F_NO_PREALLOC);
    RELIABURGER_MAP_PINNING
} fault_connect_map SEC(".maps");

/* fault_state_map is not defined here — we use bpf_get_prandom_u32()
 * for probabilistic drops instead. The fault_state_key/value types in
 * smoker_common.h exist for userspace counters if needed later. */

/* ---------- VIP routing ------------------------------------------------- */

/* What route_vip decided about a connect to a VIP. */
enum route_verdict {
    /* Rewrite to the backend route_vip chose. */
    ROUTE_BACKEND,
    /* Policy refuses it (a lapsed view lease, a Smoker fault, namespace
     * isolation): the hook returns 0 and the caller sees EPERM. */
    ROUTE_DENY,
    /* Nothing to route to yet: no backend, or none healthy. A TCP caller
     * sees ECONNREFUSED, as from a port with nothing listening (#2570); a
     * UDP caller is denied (see REFUSE_IP4_BE). */
    ROUTE_REFUSE,
};

/* Route a connect to a VIP (both arguments in network byte order): apply
 * the view lease, any Smoker fault, namespace isolation and backend
 * selection. Sets *chosen to the backend when it returns ROUTE_BACKEND.
 * Shared by connect4 and by connect6 for a v4-mapped VIP, so a dual-stack
 * socket (the JVM's and .NET's default) gets the same rewrite and the same
 * policy (#2460). */
static __always_inline enum route_verdict route_vip(__u32 vip_be, __u16 port_be,
                                                    struct backend_endpoint **chosen)
{
    /* --- View lease: a lapsed cluster view routes only to this node --- */
    int local_only = 0;
    {
        __u32 lease_key = VIEW_LEASE_KEY;
        struct view_lease_value *lease =
            bpf_map_lookup_elem(&view_lease_map, &lease_key);
        /* The leader may have released and reused any remote address this
         * view names. A local backend's address can only be reused by this
         * node's own Bun, which withdraws it here first, so those stay
         * routable. CLOCK_BOOTTIME keeps counting while a machine is
         * suspended, so sleeping doesn't stretch the lease. */
        if (lease && lease->enforced == 1 &&
            bpf_ktime_get_boot_ns() >= lease->expires_ns)
            local_only = 1;
    }

    /* --- Smoker fault check (before normal path) --- */
    {
        __u64 src_cgroup = bpf_get_current_cgroup_id();

        /* Check partition fault: specific source -> destination */
        struct fault_connect_key fkey = {
            .virtual_ip       = vip_be,
            .port             = port_be,
            .source_cgroup_id = src_cgroup,
        };
        struct fault_connect_value *fval =
            bpf_map_lookup_elem(&fault_connect_map, &fkey);

        if (!fval) {
            /* Also check wildcard (source_cgroup_id = 0) for
             * non-partition faults that apply to all callers */
            fkey.source_cgroup_id = 0;
            fval = bpf_map_lookup_elem(&fault_connect_map, &fkey);
        }

        if (fval) {
            /* Check expiry */
            __u64 now = bpf_ktime_get_ns();
            if (fval->expires_ns == 0 || now <= fval->expires_ns) {
                /* Validate action field */
                if (fval->action > FAULT_ACTION_PARTITION)
                    goto no_fault;

                if (fval->action == FAULT_ACTION_PARTITION) {
                    /* Block this connection entirely */
                    return ROUTE_DENY;
                }

                if (fval->action == FAULT_ACTION_DROP) {
                    /* Probabilistic drop using kernel PRNG */
                    __u32 rand = bpf_get_prandom_u32();
                    __u8 roll = rand % 100;
                    if (roll < fval->probability)
                        return ROUTE_DENY;
                }

                /* FAULT_ACTION_DELAY is handled in sock_ops or tc netem,
                 * not in the connect hook. Fall through to normal path. */
            }
        }
    }
no_fault:
    ; /* C11 labels precede statements, not declarations. */

    /* Look up the backend list for this (VIP, port) */
    struct backend_key key = {
        .vip  = vip_be,   /* keep network byte order */
        .port = port_be,
        ._pad = 0,
    };

    struct backend_value *val = bpf_map_lookup_elem(&backend_map, &key);
    /* No service holds this VIP and port, so there's no owner to check
     * isolation against. A caller bound to a namespace is denied, as it
     * would be for another namespace's service: refusing it instead would
     * tell another namespace's caller which port that service declares,
     * since the declared one is denied. Only a caller outside every
     * namespace, which isolation never limits, is refused. */
    if (!val)
        return source_namespace(bpf_get_current_cgroup_id()) ? ROUTE_DENY : ROUTE_REFUSE;

    /* --- Firewall: namespace isolation. App-specific source bindings take
     * precedence over the inherited /reliaburger/<namespace> binding, which
     * is installed before any delegated descendant can start. Checked before
     * the backend count, so another namespace can't tell an empty service
     * from a full one. --- */
    if (isolation_denies(bpf_get_current_cgroup_id(), &val->namespace, &val->app))
        return ROUTE_DENY;  /* cross-namespace denied */

    if (val->count == 0)
        return ROUTE_REFUSE;  /* registered, no backend yet */

    /* --- Backend selection: round-robin among healthy (and, once the
     * lease has lapsed, local) backends --- */
    __u64 selected_idx = 0;
    int found = 0;
    int any_healthy = 0;

    /* Try up to count times to find a healthy backend.
     * We increment rr_index non-atomically. BPF map lookups return
     * a pointer to a copy, so true atomicity isn't possible anyway.
     * The slight skew from concurrent access is acceptable for
     * round-robin — it's still roughly even distribution. */
    __u32 rr = val->rr_index;

    #pragma unroll
    for (int i = 0; i < MAX_BACKENDS; i++) {
        if (i >= val->count)
            break;

        __u32 idx = (rr + i) % val->count;
        if (idx >= MAX_BACKENDS)
            continue;
        /* Already below MAX_BACKENDS, but the verifier must see the bound
         * on the 64-bit register that indexes the map value. Linux 7.0's
         * verifier treats the result of the 32-bit modulo above as unknown
         * in its upper half, so the 32-bit comparison no longer bounds it
         * and the program was refused (#1557). A 64-bit mask bounds it on
         * every kernel. The empty asm hides idx's value from clang, which
         * would otherwise drop the mask as redundant. */
        __u64 slot = idx;
        asm volatile("" : "+r"(slot));
        slot &= MAX_BACKENDS - 1;

        if (val->backends[slot].healthy != 1)
            continue;
        any_healthy = 1;
        if (!local_only || val->backends[slot].local == 1) {
            selected_idx = slot;
            found = 1;
            val->rr_index = rr + i + 1;
            break;
        }
    }

    /* Healthy backends the lapsed lease rules out are a policy refusal;
     * no healthy backend at all is nothing to route to yet. */
    if (!found)
        return any_healthy ? ROUTE_DENY : ROUTE_REFUSE;

    asm volatile("" : "+r"(selected_idx));
    *chosen = &val->backends[selected_idx & (MAX_BACKENDS - 1)];
    return ROUTE_BACKEND;
}

/* Where a refused connect goes: port 0 on loopback. No socket can listen
 * on port 0 (binding it picks an ephemeral port instead), so the kernel
 * answers the SYN with a reset and connect() fails with ECONNREFUSED.
 * bpf_set_retval() could set that errno directly, but it needs Linux 5.18
 * and Onion supports 5.8. */
#define REFUSE_IP4_BE   bpf_htonl(0x7F000001)  /* 127.0.0.1 */
#define REFUSE_PORT_BE  0

/* Only a stream socket can be refused that way. A UDP connect() to port 0
 * succeeds, its sends succeed too, and the port-unreachable only reaches a
 * later recv(), so a fire-and-forget client would lose every datagram
 * without an error. Anything but a stream socket is denied instead, which
 * fails at connect(). */
#ifndef SOCK_STREAM
#define SOCK_STREAM 1
#endif


/* ---------- Connect hook ------------------------------------------------ */

SEC("cgroup/connect4")
int onion_connect(struct bpf_sock_addr *ctx)
{
    __u32 dst_ip = bpf_ntohl(ctx->user_ip4);

    /* Only intercept VIPs in the 127.128.0.0/16 range */
    if ((dst_ip & VIP_MASK) != VIP_PREFIX) {
        /* Not a VIP. A workload's real address (container address, or a
         * node address and published host port) belongs to its namespace
         * exactly as its VIP does. */
        __u64 eg_cgroup = bpf_get_current_cgroup_id();
        if (real_destination_denied(eg_cgroup, ctx->user_ip4, ctx->user_port))
            return 0;  /* EPERM: another namespace's workload */

        /* Then the egress allowlist: if the calling cgroup has egress
         * enforcement enabled and the destination is neither an exact
         * allow entry nor inside an allowed CIDR, deny the connection. */
        __u32 *enforced = bpf_map_lookup_elem(&egress_enabled_map, &eg_cgroup);
        if (enforced && *enforced == 1 &&
            !egress4_allowed(eg_cgroup, ctx->user_ip4, ctx->user_port))
            return 0;  /* EPERM: egress not allowed */
        return 1;  /* pass through (no enforcement or allowed) */
    }

    struct backend_endpoint *be = NULL;
    switch (route_vip(ctx->user_ip4, ctx->user_port, &be)) {
    case ROUTE_BACKEND:
        if (!be)
            return 0;
        /* Rewrite destination to the selected backend */
        ctx->user_ip4  = be->host_ip;
        ctx->user_port = be->host_port;
        return 1;  /* proceed with connect() to the rewritten address */
    case ROUTE_REFUSE:
        if (ctx->type != SOCK_STREAM)
            return 0;  /* UDP: EPERM at connect(), not sends into nothing */
        ctx->user_ip4  = REFUSE_IP4_BE;
        ctx->user_port = REFUSE_PORT_BE;
        return 1;  /* connect() fails with ECONNREFUSED */
    default:
        return 0;  /* deny -> EPERM */
    }
}

/* ---------- Connect6 hook ------------------------------------------------ */

/* IPv6. Without this hook a dual-stack workload bypasses the whole
 * allowlist by connecting over IPv6 (NET7), and could reach another
 * namespace's workload through its v4-mapped address. A socket opened as
 * AF_INET6 reaches an IPv4 address as ::ffff:a.b.c.d and runs this program,
 * not connect4, so a v4-mapped VIP is routed here exactly as connect4 routes
 * it: only the last word of the address changes, and the ::ffff: prefix
 * stays (#2460). Native IPv6 destinations are policy only; the service map
 * never hands out IPv6 backends.
 */
SEC("cgroup/connect6")
int onion_connect6(struct bpf_sock_addr *ctx)
{
    __u64 cg = bpf_get_current_cgroup_id();
    __u32 v4 = mapped_ipv4(ctx);
    if (v4 && (bpf_ntohl(v4) & VIP_MASK) == VIP_PREFIX) {
        struct backend_endpoint *be = NULL;
        switch (route_vip(v4, ctx->user_port, &be)) {
        case ROUTE_BACKEND:
            if (!be)
                return 0;
            /* user_ip6 is read and written in 32-bit words; the verifier
             * refuses narrower access. */
            ctx->user_ip6[3] = be->host_ip;
            ctx->user_port   = be->host_port;
            return 1;
        case ROUTE_REFUSE:
            if (ctx->type != SOCK_STREAM)
                return 0;  /* as connect4 denies a UDP connect */
            /* ::ffff:127.0.0.1 port 0, as connect4 refuses. */
            ctx->user_ip6[3] = REFUSE_IP4_BE;
            ctx->user_port   = REFUSE_PORT_BE;
            return 1;
        default:
            return 0;  /* deny -> EPERM */
        }
    }
    if (v4 && real_destination_denied(cg, v4, ctx->user_port))
        return 0;
    __u32 *enforced = bpf_map_lookup_elem(&egress_enabled_map, &cg);
    if (!enforced || *enforced != 1)
        return 1;  /* no enforcement for this cgroup */

    return egress6_allowed(cg, ctx);
}

/* Unconnected UDP uses sendmsg()/sendto() without invoking connect hooks.
 * Mirror the same policy at both sendmsg hooks so protocol choice cannot
 * bypass namespace isolation or a declared allowlist. */
SEC("cgroup/sendmsg4")
int onion_sendmsg4(struct bpf_sock_addr *ctx)
{
    __u64 cg = bpf_get_current_cgroup_id();
    if ((bpf_ntohl(ctx->user_ip4) & VIP_MASK) == VIP_PREFIX)
        return 1;
    if (real_destination_denied(cg, ctx->user_ip4, ctx->user_port))
        return 0;
    __u32 *enforced = bpf_map_lookup_elem(&egress_enabled_map, &cg);
    if (!enforced || *enforced != 1)
        return 1;
    return egress4_allowed(cg, ctx->user_ip4, ctx->user_port);
}

SEC("cgroup/sendmsg6")
int onion_sendmsg6(struct bpf_sock_addr *ctx)
{
    __u64 cg = bpf_get_current_cgroup_id();
    __u32 v4 = mapped_ipv4(ctx);
    if (v4 && real_destination_denied(cg, v4, ctx->user_port))
        return 0;
    __u32 *enforced = bpf_map_lookup_elem(&egress_enabled_map, &cg);
    if (!enforced || *enforced != 1)
        return 1;
    return egress6_allowed(cg, ctx);
}

char _license[] SEC("license") = "GPL";
