/* Shared definitions for Onion eBPF programs.
 *
 * These structs MUST match the #[repr(C)] Rust types in
 * src/onion/types.rs exactly. Any change here requires a
 * corresponding change there.
 */
#ifndef ONION_COMMON_H
#define ONION_COMMON_H

#include <linux/bpf.h>
#include <bpf/bpf_helpers.h>
#include <bpf/bpf_endian.h>

#ifdef RELIABURGER_PERSISTENT_MAPS
#define RELIABURGER_MAP_PINNING __uint(pinning, 1);
#else
#define RELIABURGER_MAP_PINNING
#endif

/* ---------- Constants --------------------------------------------------- */

#define MAX_BACKENDS        32
/* onion_connect bounds a backend index by masking it with MAX_BACKENDS - 1. */
_Static_assert((MAX_BACKENDS & (MAX_BACKENDS - 1)) == 0,
               "MAX_BACKENDS must be a power of two");
#define VIP_PREFIX          0x7F800000  /* 127.128.0.0 */
#define VIP_MASK            0xFFFF0000  /* /16 */
#define FIREWALL_DENY       0
#define FIREWALL_ALLOW      1

/* ---------- Identities -------------------------------------------------- */

/* A namespace, a source of grants or a destination: the SHA-256 of its
 * name (KernelIdentity in src/onion/identity.rs). Wide enough that
 * nobody can find a second name for one. No value is reserved. */
struct identity {
    __u64 word[4];
};

static __always_inline int same_identity(const struct identity *a,
                                         const struct identity *b)
{
    return a->word[0] == b->word[0] && a->word[1] == b->word[1] &&
           a->word[2] == b->word[2] && a->word[3] == b->word[3];
}

/* ---------- backend_map ------------------------------------------------- */

struct backend_key {
    __u32 vip;    /* network byte order */
    __u16 port;   /* network byte order */
    __u16 _pad;
};

struct backend_endpoint {
    __u32 host_ip;    /* network byte order */
    __u16 host_port;  /* network byte order */
    __u8  healthy;    /* 1 = healthy, 0 = unhealthy */
    __u8  local;      /* 1 = runs on this node; routable after the lease lapses */
};

struct backend_value {
    __u32 count;
    __u32 rr_index;
    struct identity app;
    struct identity namespace;
    struct backend_endpoint backends[MAX_BACKENDS];
};

/* ---------- view_lease_map ---------------------------------------------- */

/* One entry, key VIEW_LEASE_KEY. A clustered node's permission to route with
 * the cluster view it last published. Bun renews it whenever the leader
 * answers a placement poll; once it lapses, the connect hook routes only to
 * backends on this node, even if Bun itself has died. No entry means a
 * standalone node, which has nothing to fence. */

#define VIEW_LEASE_KEY 0

struct view_lease_value {
    __u64 expires_ns;  /* CLOCK_BOOTTIME, as bpf_ktime_get_boot_ns() */
    __u32 enforced;    /* 1 = route only locally once expired */
    __u32 _pad;
};

/* ---------- firewall_map ------------------------------------------------ */

/* The source is one cgroup, or everything cgroup_source_map binds to one
 * name. Cgroup ids start at 1, so cgroup 0 always means the second sort. */
struct firewall_key {
    __u64 src_cgroup_id;
    struct identity src;    /* all zeroes when the source is one cgroup */
    struct identity dst;
};

struct firewall_value {
    __u32 action;  /* FIREWALL_DENY or FIREWALL_ALLOW */
};

/* ---------- destination_map --------------------------------------------- */

/* Who owns a real destination: a backend's container address and port, a
 * published node address and host port, or (port 0) every port of a
 * container address. The connect hooks hold a non-VIP destination to the
 * same namespace rules as a VIP. */

#define DESTINATION_ANY_PORT   0

struct destination_key {
    __u32 ip;     /* network byte order */
    __u16 port;   /* network byte order; DESTINATION_ANY_PORT for any */
    __u16 _pad;
};

struct destination_value {
    struct identity app;        /* the firewall_map destination */
    struct identity namespace;  /* owning namespace */
    __u32 contested;            /* 1 = two owners claim it: deny all */
    __u32 _pad;
};

/* ---------- cgroup_namespace_map ---------------------------------------- */

struct cgroup_ns_key {
    __u64 cgroup_id;
};

struct cgroup_ns_value {
    struct identity namespace;
};

/* ---------- egress_map -------------------------------------------------- */

struct egress_key {
    __u64 src_cgroup_id;   /* cgroup of the connecting app */
    __u32 dst_ip;          /* destination IP, network byte order */
    __u16 dst_port;        /* destination port, network byte order */
    __u16 _pad;
};

struct egress_value {
    __u32 action;          /* 1 = allow */
};

/* ---------- egress6_map (exact IPv6 destinations) ------------------------ */

struct egress6_key {
    __u64 src_cgroup_id;   /* cgroup of the connecting app */
    __u32 dst_ip[4];       /* destination IPv6, network byte order */
    __u16 dst_port;        /* destination port, network byte order */
    __u16 _pad;
    __u32 _pad2;
};

/* ---------- egress CIDR maps (LPM tries) --------------------------------- */

/* An LPM trie key is { u32 prefixlen; u8 data[] } with the data starting
 * at byte offset 4. The first 8 data bytes are the cgroup id in big-endian
 * byte order (always fully matched: prefixlen includes all 64 bits), the
 * rest is the destination address in network byte order. */

#define CIDR_CGROUP_PREFIX_BITS  64
#define MAX_CIDR_PORTS           8

struct egress_cidr4_key {
    __u32 prefixlen;       /* 64 (cgroup) + IPv4 prefix length */
    __u8  data[12];        /* cgroup id (big-endian) + IPv4 (network order) */
};

struct egress_cidr6_key {
    __u32 prefixlen;       /* 64 (cgroup) + IPv6 prefix length */
    __u8  data[24];        /* cgroup id (big-endian) + IPv6 (network order) */
};

struct egress_cidr_value {
    __u16 ports[MAX_CIDR_PORTS];  /* allowed ports, network byte order */
    __u16 count;                  /* how many entries in ports[] are valid */
    __u16 _pad;
};

#endif /* ONION_COMMON_H */
