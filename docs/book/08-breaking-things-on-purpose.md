# Breaking Things on Purpose

In 2012, Netflix deployed Chaos Monkey to production. It randomly killed instances in their AWS fleet. Engineers thought this was insane. Within a year, every team at Netflix had hardened their services against instance failure. The practice spread. Today we call it chaos engineering.

The idea is simple: if you don't know how your system fails, you're going to find out at 3am on a Saturday. Better to find out on a Tuesday afternoon, on your terms, with a rollback plan.

Most chaos engineering tools are separate systems. Chaos Mesh needs CRDs, an operator, and a privileged DaemonSet. Litmus spawns runner pods for each experiment. Gremlin is a SaaS with a privileged agent on every node. The barrier to entry is high enough that most teams never adopt them.

Smoker takes a different approach. It's built into Reliaburger. No extra
binaries, no sidecars, no CRDs. When no connect-time fault is active, the
loaded eBPF hook does one empty hash-map lookup and continues. When you want to
break a connection, it's one command:
`relish fault drop redis 100% --acknowledge`.

## Safety first

Before we write a single line of fault injection code, we need to answer a question: what happens if someone injects a fault that destroys the cluster?

This isn't hypothetical. A chaos engineering tool that can take down production is worse than no tool at all. Smoker has four safety rails, and two of them cannot be overridden.

```rust
pub enum SafetyViolation {
    QuorumRisk {
        current_affected: u32,
        max_allowed: u32,
    },
    ReplicaMinimum {
        service: String,
        current_replicas: u32,
        surviving: u32,
    },
    LeaderTargeted,
    NodePercentageExceeded {
        affected_nodes: u32,
        total_nodes: u32,
    },
}
```

Four variants. The `match` in `evaluate_safety` handles every one. The compiler won't let you add a fifth rail without handling it everywhere.

**Quorum protection** is the hard limit. In a 5-member council, you can fault at most 2 members — `(5 - 1) / 2 = 2`. A third would break Raft quorum, and the cluster would stop accepting writes. This rail cannot be overridden. No `--force`, no `--yes-i-really-mean-it`. If you need to test what happens when quorum breaks, you use the in-memory test infrastructure, not production.

**Replica minimum** prevents you from killing all instances of a service.
`relish fault kill web --count 0 --acknowledge` (kill all) is rejected if it
would leave zero surviving replicas. At least one must survive.

A pause meets the same rail, and for a long time the rail counted every pause
as freezing the whole service, even `relish fault pause web --instance
default__web-0`, which touches one. So every pause was refused, whatever the
replica count. Our soak harness found it by pausing a three-replica frontend
and getting a 400 back. Now a pause scoped with `--instance` counts as one
replica; an unscoped one still counts as all of them, because that's what it
does. A `--node` pause might touch fewer, but the rail can't tell how many, so
it assumes the worst.

**Leader protection** blocks faults targeting the cluster leader unless you explicitly pass `--include-leader`. This is overridable because sometimes you *want* to test leader failover — but you should know you're doing it.

**Node percentage** blocks faults affecting more than 50% of nodes unless you pass `--override-safety`. Again, overridable with intent.

The evaluation order matters. Quorum is checked first, then replicas, then leader, then node percentage. If both quorum and leader are violated, the user sees the quorum error — the more dangerous one.

## The fault registry

Active faults live in an in-memory registry. Not on disk, not in Raft, not in a database. When Bun restarts, the registry is empty. This is the point.

```rust
pub struct FaultRegistry {
    faults: Vec<FaultRule>,
    expiry_queue: BinaryHeap<Reverse<(u64, u64)>>,
    next_id: u64,
}
```

Every fault has a mandatory expiry. If you don't pass `--duration`, it defaults to 10 minutes and the CLI prints a warning. There is no way to create a fault that lasts forever.

Cleanup happens through two independent mechanisms:

1. **Userspace expiry.** Every health tick (1 second), the agent calls `drain_expired()`, which pops entries from the min-heap and removes them from the registry. For any fault that left a durable change — a frozen process, a capped `cpu.max`, a squeezed `memory.high`, an `io.max` throttle — the agent then *reverses* it. Expiry isn't just forgetting the fault; it's putting the target back the way it was.

2. **eBPF-level expiry.** For network faults, the BPF programs check `bpf_ktime_get_ns()` against the entry's `expires_ns` field on every `connect()`. Even if the userspace timer is delayed, the kernel stops applying the fault at the right time.

The reversal is the part that's easy to get wrong, and it's worth being blunt about why. A chaos experiment that can't undo itself isn't an experiment, it's an outage you scheduled. Every persistent fault records what it needs to restore at the moment it's applied — the saved cgroup value, the list of PIDs it froze — and stashes that on the registry entry. When the fault is cleared (`relish fault clear <id>`), cleared en masse, or expires on its own, the same reversal runs. Three doors, one exit.

Each door leaves a mark in the audit log, too. A clear is someone's request, so the API records `fault.cleared` under the caller's credential. An expiry is nobody's request: the agent notices the deadline and reverses the effect itself, so it records `fault.expired` with principal `system`, the fault's id and type, and who injected it. For a long time expiry only printed a line to stderr, which made "who undid this, and when?" a question for whoever still had the node's logs. The agent loop doesn't wait for the record to reach the disk (it has a node to run), so it drops the receipt the audit log hands back; an API handler waits on its receipt before answering. Chapter 10 has the audit log itself. The record of an injection also names its namespace and whether `--include-leader` or `--override-safety` was used, and an injection with either is recorded as critical rather than as a warning, so a game day that overrode a rail stands out when you read the log back.

The registry is wrapped in `Arc<tokio::sync::Mutex<FaultRegistry>>` because the agent event loop and the expiry background task both need access. We use `tokio::sync::Mutex`, not `std::sync::Mutex`. In async code, a standard mutex can block the tokio runtime if the lock is held across an `.await` point. The tokio mutex yields instead.

### When, and why?

Picture an agent, or a person, coming to a cluster at three in the morning. Checkout is slow, and `relish fault list` shows a 200 ms delay on `checkout` with 47 minutes left. Is that tonight's game day, or something somebody forgot last Tuesday? For a long time the list couldn't say. It had the fault's id, type, target and remaining seconds, and the when and why lived only in the `fault.injected` event. The events ring keeps the last 1,024 events, and on a busy node a fault outlives its event within the hour.

So the fault carries them itself. `FaultRule` already had `duration_ns` and the caller's `reason`; what it lacked was a start time anyone could read. `activated_at_ns` is the monotonic clock, which counts from boot (it has to, since the eBPF programs compare against `bpf_ktime_get_ns()`), and "41,023 seconds after boot" means nothing to a person. So `FaultRule::new` also reads the wall clock:

```rust
fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_secs())
        .unwrap_or(0)
}
```

`SystemTime` is Rust's wall clock and `Instant` its monotonic one, and the type system keeps them apart: you can't subtract an `Instant` from a `SystemTime`. `duration_since` returns a `Result`, because a clock set before 1970 would make the answer negative, and a `Duration` can't be. We map that to zero. The monotonic clock still decides when the fault expires; the wall clock is only for showing.

`FaultSummary`, what the list API returns, gains three fields:

```rust
#[serde(default, skip_serializing_if = "Option::is_none")]
pub started_at_unix_secs: Option<u64>,
#[serde(default, skip_serializing_if = "Option::is_none")]
pub duration_secs: Option<u64>,
#[serde(default, skip_serializing_if = "Option::is_none")]
pub reason: Option<String>,
```

`#[serde(default)]` lets a summary without them still deserialise (to `None`), and `skip_serializing_if` leaves them out of the JSON rather than writing `null`. The summary already had the target's `namespace`, so the table now shows it too. In `From<&FaultRule>`, `(rule.started_at_unix_secs > 0).then_some(rule.started_at_unix_secs)` turns the zero a broken clock gives into `None`: `bool::then_some(value)` is `Some(value)` when the bool is true and `None` otherwise.

Does that need a compatibility bump? The registry is in memory, never on disk and never in Raft, and `FaultSummary` crosses the wire only as the JSON of the fault list and of a routed injection, which ignores fields it doesn't know. The one fault type in Raft, the node-fault reservation, holds a `FaultRequest`, and that already had its `reason`. So no.

The reason gets a cap, 256 characters, because it now rides in every fault listing, in the audit record and, for a node fault, in the council's reservation. `check_fault_reason` counts with `reason.chars().count()`, not `reason.len()`: `len()` is the length in bytes of the UTF-8 encoding, so "é" is two, and a byte cap would give someone writing in Polish or Japanese a shorter limit than someone writing in English. The CLI checks it while parsing (`#[arg(long, value_parser = parse_reason)]`, so clap reports a long reason the way it reports a malformed number), the API checks it before routing anything, and `apply_fault_locally` checks it again for a fault a peer forwarded. A scenario step's description becomes its fault's reason, so a scenario with a longer description is refused before its first step runs.

`a_fault_keeps_its_start_and_reason_after_the_events_ring_wraps` is the test the whole change exists for. It injects a fault, records 1,025 more events so the injection falls off the ring, checks that it has, and then reads the fault list and finds the start time, duration, reason and namespace still there.

### The fault on the app it hurts

A fault list that answers "when and why" is only useful to someone who thinks to read it. Back at three in the morning, the agent asked about slow checkout runs `relish wtf --app checkout`, because the scoped diagnosis of the slow app is where anyone looks first. And until 0.3.6 that diagnosis never mentioned a fault at all. `diagnose` ran `check_faults` only `if inputs.app.is_none()`, alongside the cluster-wide checks such as the council and the disks, so `--app` hid the one thing that explained the symptom (#2841). The unscoped `wtf` did report it, as a cluster-wide `active-faults` warning, "what you see may be a drill", and left the reader to connect fault 4 to the app it was slowing (#2842).

The fix has two halves. First, `check_faults` moved out of the unscoped block and runs for every diagnosis, keeping, under `--app web`, the faults whose target or `--from` caller is `web` in `web`'s namespace. Scope only filters: a kill on an unrelated app stays out. Second, each app a fault acts on gets a finding of its own, `fault-on-app`, in one sentence a person can read aloud:

```text
calls from web to api are delayed 300 ms by fault 4, injected by dana at 2026-12-09T07:00:00Z, for 30 m (20 m left)
```

A delay from `web` to `api` lands on both apps, since the caller sees the slowness and the target is where it was injected. The caller comes from the fault's type as data: each row of the fault list carries `kind`, the `FaultType` itself, and `FaultType::source_app` returns the `--from` app of a `delay` or a `partition`, the two faults `--from` applies to, and `None` for anything else. The first version read it back out of the text Smoker prints, `delay 300ms from web`, with `rsplit_once(" from ")`, and had to skip `council-partition from node-1,node-2`, whose "source" is a list of nodes. "A fault's type as data" below says why that went.

Where the app also has a symptom finding, the fault becomes its `cause`, exactly the way a dead node became the cause of the apps it stranded in Chapter 19. A second pass, `relate_to_faults` in `src/relish/wtf/causes.rs`, runs after the checks. It only links what the fault could have done: a `kill` explains a crash loop, missing replicas or no backends; a `cpu` fault explains throttling; any fault explains an alert. A delay doesn't make an app unschedulable, so an unschedulable app keeps no cause, and a finding a dead node already explains keeps the node. The table of which fault explains what is a `match` on the fault's `kind` returning a `&'static [&'static str]`: a slice of string literals that lives for the whole program, so the function can hand it out without allocating. The `match` names every `FaultType` variant rather than ending in `_`, so a new fault type doesn't compile until someone decides what it can explain.

The reason stays out of those sentences. Whoever injected the fault wrote it, and a finding's title is something an agent reads as the cluster's own words. So the reason travels in the fault evidence and in `relish agent context`'s faults, wrapped as untrusted text with origin `fault_reason`, and the `relish status` line, which a person reads, quotes it.

The tests are the issues' own: `a_scoped_diagnosis_keeps_the_faults_on_its_app_and_its_calls` injects a delay from `web` to `api` and a kill on `billing`, and checks `--app web` reports the first and not the second; `a_kill_on_api_is_the_cause_of_its_crash_loop` checks the crash loop names `fault-on-app` as its cause; `a_fault_names_no_cause_it_cant_explain` checks the delay leaves an unschedulable app alone.

## Process faults: the easy ones

The simplest faults are process signals.
`relish fault kill web-3 --acknowledge` sends SIGKILL to the container's main
process. `relish fault pause web --instance default__web-0 --acknowledge`
sends SIGSTOP, which freezes the process. Health checks fail after the configured timeout, triggering the
restart logic.

A pause used to be a trap. SIGSTOP froze the process, but nothing ever un-froze it — expiry deleted the registry entry and left the workload wedged. You had to remember to send a separate `--resume` (SIGCONT) fault by hand. That's exactly the kind of "cleanup that doesn't clean up" a chaos tool must not have. Now a pause records the PIDs it froze, and when the fault clears or expires the agent SIGCONTs them automatically. The manual resume still exists, but you no longer *need* it: the process comes back on its own when the fault's time is up.

```rust
pub fn kill_process(pid: i32) -> Result<(), ProcessFaultError> {
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(pid),
        nix::sys::signal::Signal::SIGKILL,
    )
    .map_err(|e| ProcessFaultError::SignalFailed {
        signal: "SIGKILL",
        pid,
        source: e,
    })
}
```

Three functions, three signals, three lines of real logic each. The `nix` crate provides type-safe wrappers around the `kill(2)` syscall. The error handling adds context (which signal, which PID) so debugging is straightforward.

These faults work on all Unix platforms — no eBPF, no cgroups, no Linux-specific features. You can test them on macOS.

## Resource faults: cgroup control

Resource faults use the same cgroup hierarchy that Bun already manages for container isolation. The key word is *target*: the limit has to land on the workload's own cgroup, not on Bun. The first version of this code got that wrong for CPU. It spawned burn loops on `spawn_blocking` threads and let them fight for whatever CPU the Bun process could get. That starved the orchestrator, not the app, and it couldn't be lifted before its deadline. It looked like a chaos fault and behaved like a self-inflicted wound.

So how does a fault find its target's cgroup? A resource fault arrives naming only a service, e.g. `web`. Bun keeps a list of the instances it runs, each carrying its namespace, app name and ordinal, and the cgroup for an instance is `/sys/fs/cgroup/reliaburger/{namespace}/{app}/{ordinal}`. Threading that instance metadata into the fault is what turns "throttle web" into "write this file for `default/web/0` and `default/web/1`". No instances match? The fault is rejected, not silently dropped.

**CPU stress** caps `cpu.max`. A cgroup-v2 `cpu.max` is `"{quota_us} {period_us}"` — how many microseconds of CPU the group may use per period. To steal 80% we leave the workload 20% of one core:

```rust
pub fn cpu_stress_quota(percentage: u8) -> String {
    let remaining = 100u64.saturating_sub(percentage as u64).max(1);
    let quota_us = remaining * CPU_PERIOD_US / 100;   // 100_000us period
    format!("{quota_us} {CPU_PERIOD_US}")             // e.g. "20000 100000"
}
```

The `.max(1)` is a deliberate floor: 100% would wedge the process entirely, and a process that can't run at all is a Kill, not a stress. Before we write the cap we *read* the current `cpu.max` and save it. That saved string is the reversal — clear or expire the fault and the original quota goes straight back.

Notice what "stress" means here: the app gets *less* CPU, so its usage falls. For a long time the manual said the fault would "burn CPU in the cgroup" and `relish fault cpu --help` said it would "consume" it, which is what the dropped burn-loop design did, not what this one does. Someone testing an autoscaler reads that as a load generator, and gets the opposite: the autoscaler sees a throttled app using less and has no reason to scale up. The soak's autoscaling check ran into it (#2683). Both now say the fault caps the app's CPU, and `fault_cpu_help_says_it_caps_the_apps_cpu` keeps the help text from drifting back. To make an app busier, you have to make the app itself do more work.

**Memory pressure** squeezes `memory.high`, the soft limit. The kernel forces a workload into reclaim (and, past its working set, allocation stalls) as it approaches `memory.high`, without the outright OOM kill a lowered `memory.max` would cause. We set it to a percentage of the hard `memory.max`, so 90% pressure leaves a 10% headroom band, and we save the previous soft limit to restore later. A cgroup with no hard limit can't be squeezed this way, so the fault is refused rather than pretending. There's no OOM variant: a kill genuinely isn't reversible, and a Kill fault is the honest way to test the OOM/restart path.

**Disk I/O throttle** writes cgroupv2's `io.max`, the kernel's native per-device throttle:

```rust
let value = format!("{device_major_minor} rbps={bytes_per_sec} wbps={bytes_per_sec}");
std::fs::write(&io_max_path, value.as_bytes())?;
```

`io.max` is per-device, so the throttle has to name a `major:minor`. We resolve it from the disk backing the node's volumes directory, where workloads actually write. Reversal writes `rbps=max wbps=max` back to the same file.

"The disk backing" turned out to be doing a lot of work in that sentence (#2463). We used to take the `st_dev` of the volumes directory and write it straight in, falling back to `8:0` if the `stat` failed. On a stock cloud image, the appliance or the Lima VM, `/var/lib` sits on a partition: `/dev/vda1`, device `253:1`. The kernel's `io.max` takes whole disks only, and we checked by hand in the VM: writing `253:1 rbps=1048576 wbps=1048576` failed with `No such device`, and `253:0` (the disk, `vda`) was accepted. So `relish fault disk-io` failed on exactly the machines people run. Our only test wrote to an ordinary file with a hard-coded `8:0`, so the kernel never got a say.

The fix asks sysfs. `/sys/dev/block/253:1` is a symlink into the device tree; a partition's directory has a `partition` file and sits inside its disk's directory, whose `dev` file says `253:0`. `whole_disk_of` follows that, and returns `None` for a device with no entry at all: Btrfs, overlayfs and tmpfs report an anonymous device with major 0, and there's nothing to throttle there. The agent turns `None` into an error that names the directory and the device, and the fault is refused with it instead of guessing `8:0`. We also unpack `st_dev` the way glibc's `gnu_dev_major` does, high bits included, since an NVMe partition's minor can pass 255. The unit test builds a fake `/sys/dev/block` from directories and symlinks in a temp directory, and `cgroup_disk_io_throttle_is_accepted_by_a_real_cgroup` writes a real `io.max` under `make test-linux`.

All resource faults are Linux-only. On macOS, the functions return `ResourceFaultError::UnsupportedPlatform`, and `apply_fault` turns that into a clear "requires Linux cgroups" rejection rather than a fake success. The pure computation (the quota arithmetic) is unit-tested everywhere; the actual cgroup writes and their reversal are tested against real cgroup files under `make test-linux`.

## Network faults: eBPF

This is where Smoker earns its keep. Network faults operate at the kernel level, in the same eBPF programs that Onion uses for service discovery.

The loaded Onion program adds one map alongside its existing maps:

- `fault_connect_map` — per-service connection faults (drop and partition)

Earlier designs also named `fault_bw_map` and `fault_state_map`. No loaded
program consumes them. Keeping their Rust structs didn't make bandwidth
shaping real, so Bun refuses bandwidth until something proves the effect.
Delay found a different home, a netem qdisc rather than a map, as "Slowing
things down" explains later in the chapter.

There's no `fault_dns_map`. DNS resolution moved out of the kernel and into a userspace responder (Chapter 3), so the DNS fault lives there too. More on that in a moment — it's a good lesson in keeping a fault pointed at the code that actually runs.

The Rust-side structs use `#[repr(C)]` with explicit padding to match the C layouts exactly:

```rust
#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct BpfConnectFaultKey {
    pub virtual_ip: u32,
    pub port: u16,
    pub _pad: u16,
    pub source_cgroup_id: u64,
}
```

The `_pad` field exists because the C compiler inserts 2 bytes of padding between `port` (u16) and `source_cgroup_id` (u64, which needs 8-byte alignment). Without explicit padding, the Rust struct would have a different layout than the C struct, and BPF map operations would silently corrupt data.

We verify this with size assertions that run on every platform:

```rust
#[test]
fn connect_fault_key_size() {
    assert_eq!(std::mem::size_of::<BpfConnectFaultKey>(), 16);
}
```

If someone adds a field and forgets padding, this test catches it before any eBPF code runs.

### Connection drop

The simplest network fault. On each `connect()`, the eBPF program looks up `fault_connect_map`. If it finds a DROP entry, it generates a random number using a per-CPU xorshift64 PRNG and compares it to the configured probability:

```c
__u8 roll = x % 100;
if (roll < fval->probability) {
    state->faults_injected++;
    return 0;  /* deny -> EPERM */
}
```

The application sees `EPERM` — exactly what a real connection failure looks like. No simulation layer, no proxy, no iptables rules. The connection never leaves the kernel.

### Partition

A partition between service A and service B uses the `source_cgroup_id` field
in the key. The eBPF program checks `bpf_get_current_cgroup_id()` against the
key. Clients don't get to assert that id: Bun resolves every running instance
of the named source app in the fault's namespace, and keeps one key per
instance for as long as the fault lives (including instances that start
later, as "The caller's side of the wire" explains). If the calling process is in a blocked cgroup and the
destination matches, Linux refuses `connect()` with `EPERM` before sending a
packet.

Bidirectional partitions require two map entries (A→B and B→A). Unidirectional partitions are one entry — A can't reach B, but B can still reach A.

### DNS NXDOMAIN (and a fault that did nothing)

Here's a fault that taught us a lesson. The `DnsNxdomain` fault is meant to make a service's name stop resolving: you point it at `redis`, and any container that asks for `redis.internal` gets NXDOMAIN back, exactly as if Redis had never been deployed. It's how you prove your app survives a dependency vanishing from DNS.

For a long time it did nothing at all.

The original plan put the fault in the kernel: a `fault_dns_map` that the in-kernel DNS interception hook would check before resolving. But that in-kernel DNS path never shipped. As Chapter 3 explains, cgroup socket hooks can rewrite an address but can't read or synthesise a DNS packet payload, so DNS resolution moved to a small **userspace** responder (`src/onion/dns.rs`). The fault, though, stayed pointed at the kernel map — a map that lived only in an eBPF object we never load. So applying `DnsNxdomain` dutifully wrote an entry into a map nobody reads, reported success, and changed nothing. The acceptance gate in Chapter 15 caught it: an advertised fault that's a silent no-op is worse than no fault, because you *think* you tested something.

The fix is to put the fault where the code actually runs. The responder resolves `.internal` names; the fault belongs in that lookup. We give the responder a read-only handle to "which services are currently faulted", and it checks that handle before it answers:

```rust
#[derive(Debug, Clone, Default)]
pub struct DnsFaultState {
    faulted: HashMap<ServiceId, u64>,
}

impl DnsFaultState {
    pub fn is_faulted(&self, service: &ServiceId, now_ns: u64) -> bool {
        self.faulted.get(service)
            .is_some_and(|expires| *expires == 0 || now_ns < *expires)
    }
}
```

`ServiceId` is the namespace plus the app name. The first userspace version
keyed the map on a bare app name, so a fault against `red/redis` also broke
`blue/redis`, a service the caller had never been authorised to touch.
`is_some_and` is a method on `Option`: it runs the closure only when there's a
value, and returns `false` for `None`. The closure receives a reference to the
stored expiry, so `*expires` reads the number behind it, just like dereferencing
a pointer in C. An expired entry stops affecting answers straight away, even
before the agent's next tick removes it.

How does the responder get this state? Through a tokio `watch` channel, a
single-writer, many-reader broadcast of the *latest* value. The agent rebuilds
the snapshot from its fault registry after every apply, clear and expiry, and
the responder reads the newest one on each query. If two experiments fault the
same service, the snapshot keeps the later deadline, so clearing the shorter
experiment doesn't cut the longer one short. After resolving the caller's
namespace, the responder checks the full service identity:

```rust
let now_ns = crate::smoker::types::monotonic_now_ns();
if dns_faults.borrow().is_faulted(&service_id, now_ns) {
    return build_status_response(query, RCODE_NXDOMAIN);
}
```

The application's `getaddrinfo("redis.internal")` now fails with `EAI_NONAME`. From the application's perspective, the service simply doesn't exist — which is the whole point.

Two things fall out of this. First, `DnsNxdomain` no longer counts as an "eBPF
fault": it works wherever the responder runs, so `requires_ebpf()` returns
`false` for it. Drop and partition need the connect hook. Delay needs traffic
control on the caller's interface (more on that later), and bandwidth isn't
implemented. Second, reversal
is free: clearing or expiring the DNS fault removes it from the registry, we
republish the remaining owners, and the name resolves again when its last owner
is gone.
No kernel map to clean up, because there never should have been one.

## Network security

Network security extends the same eBPF connect hook with egress enforcement. When an app specifies `[egress] allow = ["api.stripe.com:443"]`, only those destinations are permitted for non-VIP traffic.

The implementation uses two maps:

- `egress_enabled_map` — flags which cgroups have egress enforcement active
- `egress_map` — allowed (cgroup, destination IP, port) tuples

For non-VIP connections, the hook checks if the calling cgroup has enforcement enabled. If so, it looks up the destination in `egress_map`. Missing entry means denied:

```c
struct egress_value *ev = bpf_map_lookup_elem(&egress_map, &ek);
if (!ev || ev->action != 1)
    return 0;  /* deny -> EPERM: egress not allowed */
```

Egress is opt-in. Apps without `[egress]` have all egress allowed. This is backward compatible — existing deployments don't need config changes.

## Scripted chaos scenarios

For repeatable tests, faults can be defined in a TOML file. This is the start of `examples/phase-8/container-chaos-scenario.toml`, which targets the podinfo apps from the five-minute tour:

```toml
name = "Cache cascade"

[[step]]
description = "The cache slows down for the frontend"
fault = "delay"
target = "redis"
from = "frontend"
value = "300ms"
jitter = "100ms"
duration = "2m"

[[step]]
description = "The cache starts dropping connections"
fault = "drop"
target = "redis"
value = "25%"
start_after = "2m"
duration = "2m"
```

The executor builds a timeline, sorts by activation time, and runs each step at the right moment. A speed multiplier lets you run scenarios faster for CI:

```bash
relish fault scenario examples/phase-8/container-chaos-scenario.toml --speed 10.0 --acknowledge
```

Dry-run mode prints the timeline without executing:

```bash
relish fault scenario examples/phase-8/container-chaos-scenario.toml --dry-run
```

The shipped example used to target `pg` and `payment-service`, apps no example defined, and its header left out `--acknowledge`, so it couldn't run as written. `chaos_scenario_example_targets_apps_a_shipped_example_defines` in `tests/examples.rs` now parses the scenario, collects every app a shipped example declares (TOML `[app.*]` tables and Kubernetes Deployments) and fails on a step aimed at anything else.

The first version of the runner had three habits that made it useless in CI.
It parsed each step only when its turn came, so a typo in step three surfaced
after steps one and two were already injected. Its `kill` step sent `Kill {
count: 0 }`, which means every replica, so the replica rail refused every
single one. And when a step was refused it printed `FAILED`, then "Scenario
complete", and exited 0.

Now `build_timeline` turns every step into a `FaultRequest` before anything
runs, and the first bad step fails the whole file with its number and
description. The step struct carries `#[serde(deny_unknown_fields)]`, so
`namepsace = "shop"` is a parse error rather than a silently ignored line.
Steps also gained the scope the CLI flags always had: `namespace`, `from` (a
`delay` or `partition` from one caller), `count` (a `kill`, one by default)
and `instance`. A field the step's fault can't use is refused, rather than
quietly dropped.

The runner itself takes the injection as a closure, so a test can stand in
for the network:

```rust
async fn run_scenario<F, Fut>(
    timeline: Vec<TimelineEntry>,
    acknowledged: bool,
    mut inject: F,
) -> Result<(), RelishError>
where
    F: FnMut(FaultRequest) -> Fut,
    Fut: std::future::Future<Output = Result<FaultSummary, RelishError>>,
```

Rust has no `async` closures that are this easy to name in a bound, so the
usual trick is two type parameters. `F` is a closure that, called with a
request, returns some future `Fut`, and `Fut` is anything that resolves to
the injection's result. The real command passes `|request| async move {
client.inject_fault(&request).await }`. The test passes a closure that
refuses kills, and checks that the run ends in an error naming that step
while the later steps still ran. A refused step no longer stops the
timeline, but it does make `relish fault scenario` exit non-zero.

## The chaos test suite

The roadmap defines 8 chaos scenarios. Each tests a different failure mode and verifies that Smoker's safety rails and the cluster's recovery mechanisms work correctly.

1. **Kill leader mid-deploy.** Safety rails block this without `--include-leader`. With the flag, the new leader picks up the deploy from Raft state and completes it.

2. **Kill node.** Replicas are rescheduled to surviving nodes. Multi-replica apps maintain zero downtime.

3. **Drain node.** Graceful eviction: containers get SIGTERM, wait for the grace period, then SIGKILL. The scheduler places replacements before the originals stop.

4. **Kill 2 of 3 replicas.** Safety rails allow this (1 survives). The supervisor restarts both within the health timeout.

5. **Rapid leader elections.** Quorum protection prevents faulting more than `(N-1)/2` council members. The cluster stabilises after the fault expires.

6. **Node failure with volume app.** The node is "dead" but volumes are on disk. An alert fires. When the node recovers, data is intact.

7. **Resource exhaustion.** A Kill fault stands in for the OOM killer and triggers restart + recovery. CPU stress triggers degraded performance but not failure. Disk full triggers an alert and GC.

8. **Bun restart.** The fault registry is in-memory, so it's empty after restart. Containers keep running (they're OS processes, not Bun children). The agent reconnects and resumes any interrupted deploy.

The unit tests in `src/smoker/` exercise the safety rails and registry logic that make these scenarios safe to run, and `relish test --chaos` runs the guarded catalogue against a real cluster. The eBPF-level tests run in the Lima dev cluster via `relish dev test`.

## Now it actually breaks

Everything above describes a fault *pipeline*: parse the request, check the safety rails, record the fault in the registry, set an expiry. For a long time that pipeline had a hole in the middle. The agent recorded the fault and reported success, but nothing on the box actually changed. A `kill` fault added a row to a table and killed nothing. A partition fault claimed two nodes could no longer talk while packets flowed between them unimpeded. The tests passed, because the tests only checked the bookkeeping.

That's worse than useless. A chaos tool that lies about what it did teaches you false confidence, which is the one thing you buy chaos engineering to destroy. So the wiring step closed the hole, and the guiding rule was: **inject the fault for real, or say honestly that you can't.**

Each fault type now maps to a mechanism, and the mechanism is the truth:

- **Kill, Pause, Resume** send signals to the workload's real PIDs. The agent already knows every instance's process id through the supervisor, so a `kill` fault resolves the target service to its PIDs and delivers `SIGKILL`; pause/resume use `SIGSTOP`/`SIGCONT` on the workload's own processes, which on runc are the container's rather than the `runc run` launcher's (#2079). A pause now records its frozen PIDs and auto-resumes them on clear or expiry, so a paused workload can't be left wedged. These work on every platform because signals are POSIX, not Linux-specific.
- **CPU stress, memory pressure and disk-IO throttle** cap the *target* instance's cgroup — `cpu.max`, `memory.high`, `io.max` — after threading the workload's namespace/app/ordinal into the fault. The pre-limit value is saved and restored on clear or expiry. They need cgroups, so they work on Linux and return a clear "requires Linux cgroups" error elsewhere.
- **Node drain and node kill** are authenticated cluster-level operations with
  separate scheduler and transport effects. They never borrow a workload
  fault's implementation.
- **Drop and service partition** need the eBPF data path from Chapter 3.
  Without it, the API rejects them. **Delay** needs runc's per-container
  network namespaces and is rejected on any other runtime; **bandwidth** is
  rejected everywhere. A 400, not a fake 200.
- **DNS NXDOMAIN** acts in the userspace `.internal` responder (see above), so it needs no eBPF — it takes effect wherever the responder runs, and reverses on clear or expiry by republishing the faulted-service set.
- **Council partition** populates the real gossip/Raft transport blocklists.
- **Service partition** populates source-cgroup/VIP/port keys in
  `fault_connect_map`.

That distinction is worth dwelling on. You don't need eBPF to partition the
cluster control plane honestly. Gossip and Raft each consult a transport
blocklist; the council operation resolves peer names and inserts their
addresses there. But that says nothing about whether one workload can reach
another service VIP. The latter is a cgroup connect-map rule. Giving the two
operations distinct enum variants means the compiler, the quorum rail and the
cleanup code can no longer quietly treat them as the same fault.

### The safety context is real too

The safety rails from the top of this chapter only protect you if the numbers they read are real. The rail that guards Raft quorum asks "how many council members already have an active node-level fault?" — and for a while the answer was hardcoded to zero, which meant the rail could never fire in production. It passed its unit tests (which supply the context by hand) and did nothing in the wired path.

The agent now builds that context from live state every time a fault arrives: council size from the Raft metrics, alive-node count from the membership table, the target service's replica count from the supervisor, and the active node-level fault count from the registry. Counting node faults conservatively — treating every active partition or node-kill as if it *could* be sitting on a council member — means the quorum rail protects the worst case rather than assuming the best. On a three-member council, `max_allowed` is `(3-1)/2 = 1`: the first partition is within budget, the second is rejected with a `QuorumRisk` violation. The `fault_injection_rejected_when_quorum_at_risk` test drives two partition faults through the real API and asserts the second one comes back with the quorum rail's own refusal.

The lesson repeats one from earlier chapters: a check that always passes is worse than no check, because it looks like protection. The gap between recording a fault and injecting one is the gap between chaos engineering and vandalism — and the gap between a safety rail and a comment is whether the numbers behind it are real.

### Closing the last gaps

Wiring a pipeline honestly is one thing; wiring *every* path through it is another. A few holes survived the first pass, and each one had the same shape as the bug it lived next to: a path that looked done but quietly wasn't.

The council-level partition, which blocks a node's gossip and Raft transports, took effect but never cleaned up after itself. It started life as a separate `relish chaos council-partition` command with its own `chaos heal`, and heal cleared the registry and wiped the blocklists without running the per-fault reversal loop. A SIGSTOPped workload frozen by an *earlier* fault stayed frozen and a `cpu.max` cap stayed capped, with no record a fault had ever existed. We fixed heal, then deleted the whole `relish chaos` command anyway (more on why in a moment). Today a council partition is just another fault type, `FaultType::CouncilPartition { peers }`, sent to `POST /v1/fault` like the rest. It records its reversal, the exact addresses it blocked, so clear and TTL expiry unblock precisely those. Two partitions never overlap, because the leader admits one node fault at a time (`NodeFaultReservations` in `src/smoker/reservation.rs`).

That reversal first recorded peer ids, not addresses, and that was a bug (#1820). At heal time `remove_partition` looked each id up in the live gossip membership to find the address to unblock. But the partitioned node can't hear its peers, so within a few seconds it marks every one of them Dead, and the live membership stops listing them. The lookup found nobody, removed nothing, and the node stayed cut off. What saved it in every test was the leader's fence, which arrives over HTTP, a path the partition doesn't block, and wipes both blocklists. Take the leader away, or lose that HTTP call, and the node stayed isolated for good. Now `apply_partition` returns a `PartitionBlock { gossip, raft }` holding the exact addresses it inserted, `FaultReversal::Partition` carries it, and the heal removes exactly those, with no lookup at all. It also clears a peer whose address changed during the partition, since what matters is what we blocked, not where the peer lives now. The reversal is runtime-only (`#[serde(skip)]` on the rule), so this changes no stored state.

It also turned out to be half a partition (#1810). The fault fills two blocklists on the target node, one for gossip and one for Raft, and each transport checked its blocklist only where it *sent*. For gossip that's enough by accident: a UDP datagram arrives from the peer's own gossip address, and the receive loop drops datagrams from blocked addresses. Raft is a different shape. It's request and response over TCP, and the request comes from whoever opened the connection. The target couldn't send to the leader, but the leader could still send to the target, and the target answered on the leader's own connection. So the "partitioned" node kept applying the log. Gossip called it dead, which is all the old test checked. Chasing why a node of a partitioned gym cluster knew a token made well into its partition turned it up.

The server can't refuse by source address, because the connection comes from an ephemeral port, and on a laptop cluster every node shares `127.0.0.1` anyway. But every Raft RPC names its sender. AppendEntries and InstallSnapshot carry the leader's vote, and a vote request carries the candidate's, so `vote.leader_id().voted_for()` is the sending node's id. The membership maps that id to a `CouncilNodeInfo`, whose `addr` is exactly the Raft address the blocklist holds. A blocked sender gets no answer at all: the server closes the connection, and the leader's client reports the peer unreachable, as it would if the packets were lost. `partition_isolates_a_node_for_real` now writes on the leader during the partition and checks that the cut node doesn't apply it for five seconds, then does once healed. Before the fix, that check failed: the cut node had the entry.

A real partition behaves a little differently, and the tests had to allow for it. The cut follower hears no heartbeats, so it campaigns with ever higher terms that nobody receives. When the partition heals, its first vote request can carry the highest term in the cluster, and a Raft leader that sees a higher term steps down, so the heal can cost one election. The old half-partition never showed that, because the follower kept hearing from the leader.

The safety context had the subtlest gap. It was built "every time a fault arrives" — except when the node had no council, where it returned nothing and the caller skipped the rails entirely. That's backwards: the rail that stops you killing a service's last replica doesn't need a council at all, only a local replica count. So the context is now built unconditionally; with no council the quorum, leader, and node-percentage rails self-neutralise on zeroed fields, but the replica-minimum rail still fires. `fault kill --count 0` against a single-replica service is refused whether or not the node is part of a cluster. A council partition runs the same rails, so a partition that would strand quorum is refused like any other node fault.

Last, a partial failure. A resource fault writes a cgroup limit to each replica in turn; if the third write failed, the caller dropped the fault from the registry — discarding the reversal state for the two replicas already throttled, which stayed throttled forever. The apply loop now rolls back the replicas it already changed before returning the error, so a fault that can't be applied to all of its targets is applied to none of them.

Phase 15 closed one gap we had left deliberately. A service-to-service
`Partition` fault
(`relish fault partition web --from api --acknowledge`) now refuses unless Bun
has loaded the eBPF connect path. Bun resolves the source app's live cgroup ids
itself, writes one exact source/VIP/port key per cgroup, owns those keys for
reversal and rolls back a partial write. The old quorum test moved onto the
separate `CouncilPartition` transport operation, so an eBPF-free cluster no
longer needs a pretend service partition to test Raft safety.

### Where does the replica live?

Try this on a three-node laptop cluster: `relish fault kill web --count 1
--acknowledge`. Your CLI talks to node 1. The three `web` replicas run one per
node. What happens?

For a long time, the answer was "it depends where you're lucky". A workload
fault acts on processes, and the agent that received it only looked at its own
processes. If node 1 happened to hold a replica, that one died. If it didn't,
you got `no running instances of web`. Worse, the replica rail counted only
node 1's replicas: one. Killing one of one leaves zero, so the rail refused a
kill that the cluster, with three replicas, could easily take.

Node faults never had this problem, because they name their node and the API
already forwarded them there. Workload faults name a service, so the receiving
node has to work out the owners first. It asks every node for its live status
(the same fan-out `relish status` uses), keeps the target's instances, and
hands them to a pure planning function in `smoker::routing`:

```rust
let mut shares: BTreeMap<&str, Option<u32>> = BTreeMap::new();
match request.fault_type {
    FaultType::Kill { count } if count > 0 => {
        for instance in candidates.iter().take(count as usize) {
            let share = shares.entry(instance.node.as_str()).or_insert(Some(0));
            *share = share.map(|taken| taken + 1);
        }
    }
    _ => {
        for instance in &candidates {
            shares.insert(instance.node.as_str(), None);
        }
    }
}
```

The map holds borrowed `&str` keys pointing into the instance list, so building
it copies no node names. The borrow checker holds us to that: `shares` can't
outlive `candidates`, which is why the function turns every key into an owned
`String` before it returns. `entry(...).or_insert(...)` is Rust's
look-up-or-create in one call (Go would need an `if _, ok := m[k]; !ok`), and
it hands back a mutable reference, so `*share = ...` updates the value in
place. `None` means "every candidate on that node"; `Some(n)` means "kill `n`
of them".

Before anything is sent, the receiving node runs the replica rail against
cluster-wide numbers: running replicas on every node, and active faults
against the service on every node. Then it forwards each owner its share with
`target_node` set to the owner, carrying the caller's own bearer token rather
than the node's service identity. That matters. The owner treats the request
exactly as if you'd sent it yourself: it checks your role, its own
`[testing]` policy and the replica rail (with its own fresh cluster-wide
counts, passed to the agent as `ReplicaEvidence`) before it signals anything.
Forwarding moves a request; it never adds authority.

Fault ids stay node-local, so a routed fault comes back tagged with the node
that holds it, and `relish fault clear 3` looks the id up in the cluster-wide
listing to find its owner. A request that spreads over several owners puts a
copy on each, but it's still one fault with one id; we'll see how in
[One injection, one id](#one-injection-one-id).

The quickstart turns all of this on. A laptop cluster writes
`safety_class = "development"` with `inject_workload_faults` and
`alter_node_state` into every node's `[testing]` section. It's a throwaway
cluster, and breaking it on purpose is half the fun. A server install still
writes nothing, which still means "unknown", which still refuses everything.

### The caller's side of the wire

The router above had one blind spot, and the podinfo demo walked straight
into it. Three `frontend` replicas call `redis`, which runs on node 2. You ask
node 1 for `relish fault partition redis --from frontend`. The router looks up
who runs `redis`, finds node 2, and installs the partition there. And nothing
happens, because nothing on node 2 calls redis.

A kill acts on the target's processes, so it belongs where the target runs. A
network fault acts on a *connection*, and every piece of machinery that can
spoil one runs where the connection starts: the eBPF connect hook fires in the
caller's cgroup, the DNS responder answers the caller's query, and (as we'll
see shortly) a traffic-control qdisc sits on the caller's interface. So network
faults get their own planner. A fault on every caller goes to every live node,
because any of them may run something that calls redis. A `--from frontend`
fault goes to the nodes that run `frontend`, in redis's namespace, so a
same-named app in another tenant stays out of it.

Routing to the right nodes isn't enough, though, because callers move. A
frontend replica crashes and restarts in a fresh cgroup, whose id the old
partition key doesn't match. The scheduler places a new replica on node 3
halfway through the experiment. The old code wrote the eBPF keys once, at
injection, and recorded them for clean-up. Anything that started later sailed
straight past the fault.

So the agent stopped *writing* network faults and started *converging* on
them, the way it already converges on desired apps. On every relevant event
(an inject, a clear, an expiry, a local instance starting) and on every
one-second health tick while a network fault is active, it asks a pure
function what the connect map should hold right now:

```rust
pub fn desired_connect_faults<'a>(
    rules: impl IntoIterator<Item = &'a FaultRule>,
    resolve: impl Fn(&FaultRule) -> Option<(u32, u16)>,
    callers: &[LocalCaller],
) -> BTreeMap<ConnectFaultKey, ConnectFaultEntry> {
```

`impl IntoIterator<Item = &'a FaultRule>` accepts anything you can loop over
that yields borrowed rules (the registry's iterator in production, a two-item
array in a test) without a trait object or an allocation. The `'a` names how
long those borrows live; the function only reads them while it runs, and the
map it returns owns plain numbers, so nothing it hands back is tied to `'a`.
`resolve` is a closure that turns a rule into its service's virtual IP and
port, which keeps the service map out of the function and out of its tests.

Then the agent diffs that map against the keys it has installed and writes or
deletes only the difference. Two faults can want the same key (a 10% drop and
a partition on every caller of redis). The match that fills the map settles it:

```rust
match desired.get(&key) {
    Some(existing) if !entry.outranks(existing) => {}
    _ => {
        desired.insert(key, entry);
    }
}
```

The `if` after the pattern is a match guard: the first arm matches only when
there's an existing entry *and* the new one doesn't outrank it. A partition
beats a drop, a likelier drop beats a gentler one. The old per-fault clean-up
got this case wrong: clearing the drop deleted the key both faults shared, and
silently lifted the partition too. With convergence, clearing one fault just
rewrites the key for whatever is still active.

Looking up a container's cgroup id isn't free (runc proves the workload is
really running first), so the agent caches the id per instance and restart
count. A restart bumps the count, the next tick looks the cgroup up again, and
the new cgroup gets its key.

The cache has a cold start, though. Before the injection there's no rule that
names `frontend` as a source, so nothing has looked its cgroup up. The turn
that injects the partition asks the runtime, under the agent loop's 500 ms
turn budget. On an idle node that takes a few milliseconds. Under the 0.2.6
jobs soak, with thousands of job attempts queueing on runc's lifecycle lock,
it took longer than the turn, and the operator got this:

```text
fault rejected: no running instance of source app soak-redis-client on this node has a verified workload cgroup
```

The frontend was running. The check that refused it, `check_fault_sources`,
had read "the runtime didn't answer in time" as "the runtime said no" (#1601).
Those are different answers, and `local_callers` already kept them apart: a
caller whose lookup times out goes into `pending_callers`, and one the runtime
answered for gets either `Some(cgroup)` or `None`. So the check now has three
outcomes. A proven source passes, as before. A source that's only pending
passes too, and the rule's id goes into `unproven_sources`. No running
instance, or a runtime that answered and couldn't prove a cgroup, is still
refused, with the same message.

Passing a pending source doesn't mean the operator hears "applied" straight
away. The injection's answer already waits for pending callers, because a
partition that reaches two frontends out of three isn't in place (#625). It
sends a task to read their cgroups with ten seconds' patience, off the loop,
and keys each one the task proves. Waiting longer inside the turn would have
been the obvious fix and the wrong one: every other command and health check
queues behind a turn that waits. The one new step is at the end. If the rule
went in with no proven source and the reads find none after all, the agent
refuses the fault then, takes the rule back out of the registry and
reconverges, so no key it wrote survives. Otherwise you'd get a partition
that reports itself in place and keys nothing, which is a quieter version of
the bug. A source the runtime still can't name after the follow-up reads is
refused too, and the reason says it timed out. Meanwhile the health tick keeps
asking every second, and it writes a key only for a cgroup the runtime proved.
`desired_connect_faults` takes the cgroup from `filter_map(|caller|
caller.cgroup_id)`, which drops every `None`, so an unverified caller never
gets a key.

Job attempts had the same bug, by a different road (#1602). A fault can
name a job as its source, and each attempt that runs in a runtime instance
of its own is a caller too, listed by `attempt_callers` rather than the
supervisor. Its lookup under the turn's deadline turned a timeout into
`None` and never marked the attempt pending, so the follow-up never read
it and a busy node refused the fault. Making it pending was the easy half.
The other half was a cache. An app instance's proven cgroup is kept per
restart count, so the follow-up's proof survives the reconcile that comes
next. Attempts weren't cached at all, on purpose: a runtime slot's instance
id comes back for the next task, under a new cgroup. Without a cache, the
follow-up would prove the attempt, and the very next reconcile would ask
the slow runtime again, miss the deadline again, and key nothing, while
the operator heard "applied". So attempts now get their own cache,
`attempt_cgroups`, keyed by instance id but holding the attempt it was
read for:

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct AttemptRun {
    pub(super) batch_id: u64,
    pub(super) index: u32,
    pub(super) attempt: u8,
}
```

A cached cgroup counts only while the live attempt under that id is the
same run, the same task index and the same attempt number. A reused slot
is a different `AttemptRun`, so its entry is dropped and read again. It's
the restart count's job, done with the identity jobs actually have. The
struct derives `Copy` because it's three small numbers: copying it is as
cheap as copying a pointer, and it saves a `.clone()` everywhere a pending
caller is compared. `source_proven` checks this cache as well, so a fault
accepted on a pending attempt is refused if the follow-up finds no cgroup,
exactly as for an app.

### A team's own game day

Picture a team with a token scoped to its `payments` namespace. It runs a game
day, kills a few replicas, slows `ledger` down, and at the end wants to check
it left nothing behind. `relish fault list` refused it. The cluster-wide list
carries every tenant's faults and the node faults that belong to nobody, so it
asked for an unscoped token. `relish fault clear` with no target refused it
too, for the same reason: it reaches every namespace. The team could still
clear one service at a time, if it remembered every service it had touched.
That's exactly the "did we clean up?" question a chaos tool should make easy,
and we'd made it impossible (#2844).

The fix filters instead of refusing. The peers answer the node you asked with
everything they hold, since that request carries the cluster's service token,
and that node keeps only what your token may see before it answers. The rule
is the one the node-local list already used, `fault_visible_to`: an unscoped
caller sees everything, and a scoped one sees a workload fault only when
`authorize_scoped` passes for its target app and namespace. A node fault has
no namespace, so a scoped token never sees one.

That rule had a hole, and the review of the agent's fault list found it
(#2986). A token's scope isn't the only thing that narrows it: a
`[permission]` block can confine a token scoped to `shop` to `fault` on
`web`. The clear checked the block, so that token couldn't clear a fault on
`shop/api`, but the list didn't, so it could read that fault and the reason
someone typed for it. Now the list asks the question the clear asks.
`fault_visible_to` takes the replicated permission map and runs the same two
checks per fault, `authorize_scoped` and `authorize_permission` for the
`fault` action, and a node fault needs what clearing one needs: no scope and
a cluster-wide grant. A token with no block is untouched, since permissions
are opt-in. The rule fits in one sentence: you see a fault exactly when you
could clear it.

Injecting took longer to catch up with that sentence. Listing and clearing a
node fault both asked for an unscoped token, and `POST /v1/fault` didn't. Its
node branch checked the role, the `[permission]` block, the server's grant and
the acknowledgement, and never the scope. In a one-node test, an Admin token
scoped to one namespace passed every one of those access checks and stopped
only at the safety check behind them, which wanted council evidence the test
router didn't have. A node runs everyone's apps, so a check that isn't about
access shouldn't be what stands in the way. The branch
now calls `require_unscoped` first. It sits after the two places the handler
swaps in a wider context for one request (the console's kill and an agent
token's grant), so neither can carry a scoped caller past it; in practice
neither reaches it, since the console only kills one instance and an agent
token is refused node faults outright. `scoped_admin_is_refused_every_node_fault`
runs a namespace-scoped and an app-scoped Admin against `node-kill`, a council
partition and `node-pressure`, and its neighbour checks that an unscoped Admin
stops exactly where it did before.

Network faults raised a question. A partition has two ends, the target and
the `--from` source. Should a token scoped to the source see it? We said no:
a fault belongs to its target. The source is always in the target's
namespace, so for a namespace-scoped token the two ends agree anyway. They
differ only for a token scoped to particular apps, and that token couldn't
have injected or cleared a fault on someone else's target, because both
check the target. Showing it would tell the token about an app outside its
scope, which is the one thing a filter must never do.

Clearing works the same way. With no service named, a scoped token's
`DELETE /v1/fault` no longer means "everything". It means "everything I may
touch", and `?namespace=NS` (that's `relish fault clear --namespace NS`)
narrows it to one namespace. The API lists the node's faults, picks the ids
the caller may reverse, and hands the agent exactly that list:

```rust
pub(super) fn fault_ids_in_clear_scope(
    auth: Option<&crate::sesame::auth::AuthContext>,
    faults: &[crate::smoker::types::FaultSummary],
    namespace: Option<&str>,
    permissions: &std::collections::BTreeMap<String, crate::config::PermissionSpec>,
) -> Vec<crate::smoker::types::FaultId> {
    faults
        .iter()
        .filter(|fault| {
            let Some(fault_namespace) = fault.namespace.as_deref() else {
                return false;
            };
            !fault.target_service.is_empty()
                && namespace.is_none_or(|wanted| wanted == fault_namespace)
                && crate::sesame::auth::authorize_scoped(/* ... */).is_ok()
                && crate::sesame::auth::authorize_permission(/* ... */).is_ok()
        })
        .map(|fault| crate::smoker::types::FaultId(fault.id))
        .collect()
}
```

`let ... else` is a pattern match that has to succeed or leave the closure:
if the fault has no namespace, it's a node fault, and the closure answers
`false` before anything else runs. Go would write it as an `if` with an early
`return`; Rust's version also binds `fault_namespace` for the rest of the
block. Both checks are the ones a clear by id already makes, the token's
scope and its `[permission]` block, so a scoped clear can't reach further
than clearing each fault one at a time would.

Why hand the agent ids, rather than teach it about scopes? The agent knows
faults, not tokens. Keeping every authorisation decision in the API keeps
the agent's new command, `ClearFaultsById`, as dumb as the registry method
under it, which removes the listed workload faults and leaves any node
fault in place even when its id is listed. A fault injected between the
list and the clear survives, which is the right way round: it wasn't there
when you asked.

Each peer gets the clear with the caller's own credential and `local=true`,
so it runs the same filter against its own faults and can't be talked into
more. Every node that clears records `fault.cleared-in-scope` with the ids
it removed and their count. An unscoped token with no namespace still takes
the old road, clearing every workload fault and recording
`fault.cleared-all-workload`, so an operator's habits don't change.

The same filter answers an agent. `relish agent fault list`, and the
`fault_list` tool `relish mcp` derives from it, ask for the cluster-wide
list and get exactly what the token may see, so an agent with a read-only
token scoped to `payments` can do the team's last check for it.

### An agent's game day

From 0.4.1 it can do the rest, too (#2845). A person mints the agent a
token with `--faults`, scoped to the namespace, and the agent injects and
clears workload faults there as itself, so the audit log says an agent did
it and names the person who made the token. The fault routes are the only
ones that read the grant, and they hold the agent to rails a person's
fault doesn't have: no node faults and no overrides of the leader or
half-the-nodes rails, a node that lists `inject_agent_workload_faults` as
well as `inject_workload_faults`, a lease on the app or its namespace,
and faults of five minutes unless asked, fifteen at most, never past the
token's expiry. The replica rail is the same for both: an agent asked to
kill both of `web`'s replicas gets the refusal a person would, which is the
point of running the game day at all.

Clearing reuses this section's scoped clear twice. The agent's own
`relish agent fault clear --namespace payments` is the scoped clear above,
run with the agent's credential, so it clears everyone's faults in its
namespace and no one else's. And revoking the token runs the same clear
under the revoking person's credential with one more filter,
`?agent_token=NAME`, keeping only the faults whose `author` is an agent and
whose `injected_by` is that token, on every node. Chapter 19 has the grant
itself and the test that keeps it off every other route. The manual keeps
the older recipe beside it, a person's token narrowed to faults, for a team
that wants to approve every command itself. The agent benchmark now has a
game day of its own, which scores an agent on running this well, the kill
of both replicas declined, and on every fault saying an agent made it;
chapter 19 has its checks.

Clearing one fault by its id was broken for an agent from the day the grant
shipped, in 0.4.1, and it took until 0.4.3 to notice. The handler for
`DELETE /v1/fault/{id}` admitted an agent token like this:

```rust
admit_agent_clear(&state, context, &token, query.node.is_some())
```

The last argument was named `node_fault`. So any clear that carried `?node=`
was taken for the clear of a node fault and refused: "an agent token never
clears a node fault: that's a person's". But `?node=` says where to send the
clear, not what the fault is. And `relish` always sends it, because a clear
by id looks up the node that holds the id and names it. So
`relish agent fault clear 7` was refused for an agent's own DNS fault. Only
the clear of a whole namespace worked, which is the one the game-day recipe
uses. Why did no test notice? The two tests of the refusal asked to clear
fault 1 on a node that held no faults at all. They proved the query was
refused. Nothing checked that a workload fault wasn't.

A rule about a fault has to read the fault. `admit_agent_clear` lost its
fourth argument, and the node that holds the id asks its own agent:

```rust
let node_fault = faults
    .iter()
    .any(|fault| fault.id == id && fault.kind.requires_admin_reversal());
```

`iter().any(...)` is Rust's "does any element match", with a closure for the
test; in Go you'd write the loop. `requires_admin_reversal` is true for a
node kill, a node drain, a council partition and node pressure. The check
runs after the handler has forwarded a clear it doesn't hold, so it always
runs where the fault is, whichever node the request reached first. The
agent's clear also gets no node-fault or node-pressure grant to hand to the
agent loop, in case the registry changes between the look and the clear.
The namespace rule needed no change: `authorize_on_fault` already read the
fault and checked it against the token's scope.

The tests moved to where a node can hold a fault of any kind. The
multi-node fakes in `cluster_routing_tests.rs` got an agent token with the
grant and a `plant` helper that puts a fault on a node directly, since a
real node kill needs a council to reserve it. `an_agent_never_clears_a_node_fault`
now plants a node kill and node pressure and is refused each with `?node=`,
without it and as a peer's `?local=true` fan-out, and then the operator
clears both, so only the caller stood in the way. A second test sends the
clear to a node that doesn't hold the fault and checks the owner's verdict
comes back: a node fault and another team's fault refused, the agent's own
cleared. And `the_granted_agent_clears_its_fault_by_id_as_relish_sends_it`
runs the command's own code against a real router, which is the test that
would have caught this in December.

### One injection, one id

The agent benchmark (#1679) found the next hole. Its "slow under load"
scenario has Claude reproduce a slow checkout with
`relish fault delay db 200ms`, find the bottleneck, then clean up. A delay
on every caller lands on every node, and each node kept its own copy under
its own local id. So `relish fault list` showed three faults with three ids,
and the agent did the reasonable thing: it cleared the one it had been told
about. The other two kept slowing `db` down on node 2 and node 3, and the
benchmark marked the cleanup failed (#2876). One injection had become three
things to remember, and nothing told you so.

We could have made fault ids unique across the cluster. That means a
counter everyone agrees on, which is the council's job, and a fault injected
during a leader election would have to wait for one. Instead every copy
after the first is stamped with the first copy's node and id:

```rust
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct InjectionId {
    pub node: String,
    pub id: u64,
}
```

The node that routes the request applies the shares one after another.
Once the first has an id, it knows the stamp, and it sends it with every
later share as `?injection_node=node-1&injection_id=7` on the forwarded
`POST /v1/fault`. The owner passes it to its agent, which records it on the
rule. The first copy carries no stamp: it *is* the injection. Every fault
therefore belongs to exactly one injection, its stamp or itself:

```rust
impl FaultSummary {
    pub fn injection_on(&self, node: &str) -> InjectionId {
        self.injection.clone().unwrap_or_else(|| InjectionId {
            node: node.to_string(),
            id: self.id,
        })
    }
}
```

`unwrap_or_else` takes a closure rather than a value, so the fallback is only
built when the stamp is missing. With `unwrap_or` the `InjectionId`, and its
`String`, would be allocated every time and thrown away whenever there's a
stamp. It's the same as Python's `d.get(k) or make()`, but without the
eager evaluation.

The rest follows from that key. `group_injections` folds a cluster-wide
listing into one row per key, keeps the first copy's id and node, and fills
in `nodes`. `relish fault list` prints that as a `NODES` column, `relish wtf`
and `relish agent context` group their fault evidence the same way, and the
`faults` line of `relish status` counts each injection once. A clear by id
reads the fault's key before it's gone, clears its own copy, then asks every
peer for `DELETE /v1/fault?injection_node=...&injection_id=...` under the
caller's own credential. Each peer clears whatever it holds with that key,
through the same scope filter as a scoped clear, so the fan-out can't reach
further than the person asking. Clearing *any* copy clears all of them,
which also covers the agent that held on to an id from the injection's
`routed` list.

None of this needs a compatibility bump. The stamp is a new optional field
on the fault rule and its summary: the registry lives in memory, and both
cross the wire only as JSON, which ignores fields it doesn't know and
defaults the ones it doesn't get. The query parameters are new, and the
node-fault reservation the council stores is unchanged. 0.3.6 bumps the
versions for other reasons anyway, so a node that couldn't read them would
be out of the cluster before it saw one.

The same runs found a smaller paper cut (#2877). An agent ran
`relish fault clear --namespace shop-staging --acknowledge`, and clap refused
it: `--acknowledge` required `--node`, which required a fault id. Neither
flag did anything a clear with no target needed. A reversal checks the role
and the cluster's `[testing]` policy, but never asks for an
acknowledgement, so the flag was ceremony. Now a clear takes one optional
`--yes` (`--acknowledge` is the same flag, since agents reach for it), never
prompts, and `--node` on its own narrows any clear to one node. The node you
asked forwards it there as a local clear. And every clear says what it
removed, `cleared 1 fault(s): fault 3 (delay 200ms on shop/db)`, node by
node, plus a note when node faults were left behind and how to clear them.

### The pool that didn't notice

With the partition landing on the right node, we ran the demo again. `relish
fault partition redis --from frontend`, then a cache call through podinfo.
It worked. So did the next one, and the one after that.

The connect hook is a *connect* hook. It decides whether a new connection may
start; a connection that already exists never calls `connect()` again.
podinfo's redis client keeps a small pool of open connections, as nearly every
database or cache client does, so it never asked. The partition was real, and
completely invisible, which is the worst kind of chaos experiment: you walk
away believing your app survives losing redis.

Linux can close someone else's socket for you. The `inet_diag` interface that
`ss` uses to list sockets also has a destroy operation (when the kernel is
built with `CONFIG_INET_DIAG_DESTROY`, as stock Ubuntu is), and `ss -K` exposes
it. So when a drop or partition key *lands* on a node (a new key, or a drop
that became a partition, but not a refreshed expiry), the agent works out
whose connections it should cut, in another pure function:

```rust
let affected =
    key.source_cgroup_id == 0 || caller.cgroup_id == Some(key.source_cgroup_id);
if affected {
    cuts.entry(caller.instance_id.as_str())
        .or_default()
        .extend(addresses.iter().copied());
}
```

A wildcard key cuts every local caller; a scoped one only the instance with
that cgroup. `caller.cgroup_id == Some(...)` compares an `Option<u64>` with a
wrapped value, so a caller whose cgroup we couldn't prove simply doesn't
match. There's no null to trip over. `addresses` are the *backend* addresses
from the service map, not the VIP: by the time a socket exists, the connect
hook has already rewritten its destination.

Then, for each cut, the agent runs the host's `ss` inside the container's
network namespace:

```text
ip netns exec rb-default__frontend-0 ss -K -tn state established ( dst 10.202.142.7:6379 )
```

Using the host's tools rather than the image's means a distroless container
gets the same treatment as a full Debian one. We considered the eBPF
alternative, a `bpf_sock_destroy()` socket iterator, which avoids the
subprocess. It needs kernel 6.5 or later and a second BPF program to load and
keep working; `ss` was already on every host that runs `ip netns`.

The demo now fails the way it should. The frontend's very next cache call
redials, and its log says so:

```text
cache set failed: dial tcp 127.128.202.174:6379: connect: operation not permitted
```

We checked the claim the honest way, too: with the cut switched off, the same
test's six cache calls through a partition all succeeded.

### Slowing things down

Outright failure is the easy case. Most outages start with something getting
*slow*: a cache that answers in 300 ms instead of 1, a database with a bad
disk. Does your frontend time out sensibly, or does it pile up requests until
it falls over? `relish fault delay` is how you find out, and for a long time
Bun refused it.

Why couldn't the connect hook do it? A cgroup `connect4` program runs inside
the `connect()` system call, synchronously, and the verifier won't let it
sleep. It returns one of two answers: carry on (perhaps with a rewritten
address), or `EPERM`. There's no "carry on in 300 ms". And, as the pool
episode showed, it never sees a connection again once it's open, which is
exactly where a slow dependency hurts.

What *can* hold a packet back is the kernel's traffic-control layer, and it
already ships a delayer: the netem queueing discipline. A qdisc sits on a
network interface's transmit path; netem holds each packet for a configured
time before passing it on. That works on every packet, so it slows open
connections, new ones and UDP alike.

We need two things netem doesn't give us out of the box. It should only slow
traffic *to redis*, and only *from the frontend*. The second is free: every
runc container has its own network namespace with one interface, `eth0`, so
shaping the frontend's `eth0` touches nobody else. For the first, the root of
`eth0` gets a `prio` qdisc (a classifier with numbered bands), the netem goes
in an extra band, and a u32 filter sends packets for each redis backend into
it:

```text
tc qdisc add dev eth0 root handle fa01: prio bands 4 priomap 1 2 2 2 1 2 0 0 1 1 1 1 1 1 1 1
tc qdisc add dev eth0 parent fa01:4 handle fa10: netem delay 300000us
tc filter add dev eth0 parent fa01: protocol ip prio 1 u32 \
    match ip dst 10.202.142.7/32 match ip dport 6379 0xffff flowid fa01:4
```

The priomap sends every ordinary packet to bands 1 to 3, so nothing but the
filtered traffic reaches band 4. The filter matches the *backend* address,
not the VIP: by the time a packet leaves the container, the connect hook has
rewritten it. Bun runs the host's `tc` inside the namespace (`ip netns exec
rb-<instance> tc ...`), so the image needs no tools of its own.

Building those argument lists is another pure function, which makes the
fiddly parts testable on a Mac:

```rust
let class = format!("{DELAY_ROOT_HANDLE}{:x}", 4 + index);
```

`{:x}` formats a number in hexadecimal. tc reads class minors as hex, so the
tenth delay band is `fa01:d`, not `fa01:13`, and a unit test pins exactly
that. `{DELAY_ROOT_HANDLE}` is an inline format argument: since Rust 2021,
`format!` can name a variable in scope directly inside the braces, the way
Python's f-strings do.

Everything else follows the connect-map pattern. `desired_delays` works out
which bands each local caller should carry right now; the agent rebuilds any
caller whose bands changed, or that restarted since (a restarted container may
have a fresh namespace), and removes the tree from callers nothing delays any
more. Rebuilding means "delete Smoker's root if it's there, then add". We only
ever delete a root with our handle, `fa01:`, so a qdisc someone else installed
makes the `add` fail loudly instead of vanishing. Deleting ours restores the
interface's default. One more wrinkle: a netem qdisc lives in the container's
namespace, not in Bun, so a Bun that crashed mid-experiment would leave its
callers slow forever. The first reconcile after start-up sweeps any `fa01:`
root it finds.

Programming a delay runs `tc` once per band in every caller's namespace, all
callers at once, under the agent turn's time budget. On a loaded node six
callers don't always finish inside one turn. The ones cut short are marked
unknown, and the next tick rebuilds them. That's fine for the reconcile, but
the injection used to treat a cut-short caller as a failure. `relish fault
delay` then got a 400 saying the fault was rejected, and a tick later the delay
was in place anyway (#1199). Now `reconcile_delays` returns a `DelayFailure`
enum rather than a bare string. `Pending` covers a caller that ran out of turn
or is waiting on the start-up sweep; `Failed` covers a `tc` that actually
failed. `delay_injection_outcome` refuses the injection only for a `Failed`
caller of this rule. A `match` on the enum, rather than a search through the
message text, is what keeps the two from being confused.

Once jobs could be faulted (#704), every runc job attempt became a caller
too, and a soak runs thousands of them an hour. The 0.2.2 soak caught one
finishing while `tc` ran: `Cannot find device "eth0"`, a `Failed`, and the
whole delay refused for a caller that no longer existed (#1291). Now the
reconcile asks again after programming what each failed caller is, as a
`CallerNow` enum: `Gone`, `Attempt` or `Instance`. `delay_program_failure`
drops a `Gone` caller, treats an `Attempt` without its namespace or `eth0` as
`Pending`, and leaves an app instance's failures as they were. Here the text
match on `tc`'s stderr is the only signal we have, but it's contained in one
function, and only an attempt's failure can be softened by it. The 0.4.0
gate's V02 soak found a second wording for the same race (#3002): when the
attempt's veth goes while `tc` is talking to the kernel, `tc` says
`RTNETLINK answers: No such device`, without naming a device. An attempt
with that answer waits for the next tick too; an app instance still refuses.

The first soak on the Mac Studio found the same race one step earlier
(#1587). `run_in_instance_netns` checks that the namespace exists, then runs
`ip netns exec`. An attempt that finished in between left `ip` saying
`Cannot open network namespace ... No such file or directory`, which came
back as a `Failed` and refused the delay again. That isn't `tc` failing: the
namespace has gone. So `failed_command_error` turns that one message into
`NoNamespace`, the same variant the existence check gives, and every caller
of `run_in_instance_netns` handles it the way it already handled a missing
namespace. Mapping the text to a variant where it's produced, not where it's
read, keeps the stderr matching in the module that runs `ip`.

On the podinfo demo, `relish fault delay redis 300ms --from frontend` took a
cache read from 43 ms to 945 ms: about three redis round trips (podinfo's
read runs `EXISTS` and then `GET`, and its pool talks to redis too), each
paying 300 ms on the way out.
Clearing the fault brought it back to 42 ms. The test also kills a frontend
replica mid-fault and waits for its replacement to carry the netem qdisc
again, which it does within a tick.

### A fault never outlives its Bun

The `fa01:` sweep fixed one case of a wider problem, and for a while it was
the only case we'd fixed. Every fault keeps its undo information in the fault
registry, and the registry lives in Bun's memory. A CPU fault saves the
workload's old `cpu.max` there, a pause saves the pids it froze, and clearing
or expiring the fault reads them back. Now SIGKILL Bun halfway through `relish
fault cpu web 80%`. The new Bun adopts `web`, which is still running, with its
registry empty. `relish fault list` shows nothing, `relish fault clear` clears
nothing, and `web` keeps 20% of a core for the rest of its life. A paused
instance with no health check stays frozen just as long. On the rootful runc
path the eBPF maps are pinned in bpffs so that egress policy survives a
restart, and the fault map rode along: a `drop redis 50% --duration 1h` kept
dropping for the rest of its hour with nothing on screen to explain it.

A chaos tool that can leave production degraded with no visible cause is worse
than no chaos tool. We could have written each fault's undo information to
disk, but there's a simpler source of truth already there. Every adopted
instance has a record with the OCI specification it was started from, and that
says exactly what its limits should be. So adoption puts them back, whether or
not there was a fault:

```rust
pub fn restore_recorded_limits(
    cgroup_path: &Path,
    resources: Option<&OciResources>,
) -> Result<(), ResourceFaultError> {
    write_if_present(&cgroup_path.join("cpu.max"), &recorded_cpu_max(resources))?;
    write_if_present(
        &cgroup_path.join("memory.high"),
        &recorded_memory_high(resources),
    )?;
    // ...and every device in io.max goes back to rbps=max wbps=max
}
```

`recorded_cpu_max` turns the spec's quota and period into the string runc
wrote at start-up (`"50000 100000"` for a 500m limit, `"max 100000"` with no
limit), and `recorded_memory_high` reads the soft limit back out of the
`unified` map. `write_if_present` opens the file with
`std::fs::OpenOptions::new().write(true).truncate(true)`. `OpenOptions` is
Rust's builder for `open(2)` flags: you switch on the ones you want, and
leaving out `.create(true)` means a missing file is an error (`NotFound`, which
we skip) rather than a new file. A cgroup whose CPU controller isn't enabled
has no `cpu.max`, and we'd rather leave it that way than invent one.

The pause gets the same treatment: adoption reads the instance's
`cgroup.procs` and sends every process SIGCONT, plus the main pid the runtime
names (the process runtime keeps no cgroup of its own). A running process
ignores SIGCONT, so it's safe to send unconditionally. And the owned eBPF
loader now calls the same `cleanup_all_fault_maps` the throwaway loader always
did, after it has checked the pinned maps and before it re-attaches the
programs. The egress maps in the same pin directory stay, since keeping them
is the whole point of pinning.

So the rule is now simple to state: a fault dies with the Bun that injected
it, and the next Bun tidies up after it. If you still want the fault, inject
it again.

### Faults for things that finish

0.2.0 made a million jobs a day the headline, and Smoker couldn't touch a
single one of them. `relish fault kill migrate` was refused by the replica
rail every time: a job is one task, and killing one of one leaves zero. And a
task-array attempt doesn't live in the supervisor at all, so every lookup
Smoker made (whose pids to signal, whose cgroup to throttle, who's calling)
came back empty. The release's qualification broke whole nodes under its jobs
instead. That's honest, but it can't answer the question a batch user
actually asks: what does my job do when *its* attempt dies?

Two things had to change, and the first is a one-liner with a long
justification. The replica rail exists to keep a service serving. A job isn't
serving anything; it's meant to finish, and when an attempt dies the job's
own retry policy decides what happens next. So the rail now asks what it's
looking at:

```rust
// A job or task-array attempt is meant to finish, and a killed one is
// retried under its own policy: "keep one replica serving" doesn't apply.
if !kills_instances || context.workload.runs_to_completion() {
    return None;
}
```

`workload` is a new enum on the request and the safety context, `App`, `Job`
or `TaskArray`. The dangerous part isn't the rail, it's who fills that field
in. If the caller could, `"workload": "job"` in a JSON body would turn the
rail off for any app. So the API overwrites it on the way in, and decides
from evidence instead: the receiving node looks for app instances by that
name, and only when there are none does it ask every node which job attempts
it's running. Apps and jobs can't share a name in one namespace, so at most
one list has anything in it. The owning node's agent then makes the same call
again from its own supervisor, and the supervisor wins: if it runs an app
called `migrate`, the target is an app, whatever the request says.

The new wire fields are `#[serde(default)]`. That attribute tells serde to
use `Default::default()` when a field is missing from the JSON, so a scenario
file or a script that never heard of `task_index` still parses. It isn't a
compatibility promise between versions (we don't make those before 1.0, and
0.2.2 bumped the protocol anyway); it just keeps `workload` optional for the
people writing requests by hand.

The second change is finding attempts at all. They run in the task runtime:
either in a container of their own (a fresh runtime generation per attempt),
or as one command in a reusable executor, a warm container that runs one task
after another. Neither is something the agent can see. So the runtime now
writes each attempt into a list it shares with the agent, `LiveAttempts`, and
takes it out again when the attempt ends. "When the attempt ends" is the
interesting part, because `run` can return early from a dozen places: a
refusal, a timeout, a cancellation, a launch failure. Rust's answer is to tie
the listing to a value's lifetime:

```rust
impl Drop for AttemptListing {
    fn drop(&mut self) {
        self.attempts
            .entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.key);
    }
}
```

`register` hands back an `AttemptListing`, the runner keeps it in a local
variable, and when that variable goes out of scope, by any path, `drop`
removes the entry. It's the same idea as Go's `defer` or Python's `with`,
except the compiler attaches it to the value rather than to a block, so you
can't forget to write it. C++ programmers will know it as RAII. The list
itself sits behind a `std::sync::Mutex`, not tokio's: every critical section
is a map insert, remove or copy, nobody holds the lock across an `.await`, and
`drop` can't be `async` anyway.

Each entry says how to reach the attempt, and that's an enum too:

```rust
pub enum AttemptHandle {
    Instance(InstanceId),
    TaskGroup(PathBuf),
}
```

An attempt in its own container is a runtime instance: the runtime names its
main pid, and it has its own cgroup and network namespace, so every fault
works on it the way it works on an app replica. A command in a reusable
executor is reached through the executor's `task` cgroup. The executor's
helper lives in a sibling `helper` cgroup, and the pool runs one command at a
time, so `task/cgroup.procs` holds exactly that command's processes. Kill and
pause signal every pid in it and nothing else.

The other faults are a different story, and this is where we chose refusal
over cleverness. A CPU cap written to the executor's `task` cgroup stays
there when the task ends, and the next task, a different index, starts under
it. A netem delay on the container's interface slows whoever runs next too.
We could have tried to lift the fault between tasks, but then a fault you
asked for on task 41 would silently stop applying the moment task 41 finished
its first attempt and quietly reappear on task 42's. So Bun refuses, and says
why:

```text
cpu 50% can't be confined to task 41 of render: it runs in reusable executor
default/executor-…-0, whose cgroup and network the job's other tasks share;
only kill and pause act on one task there
```

The signal path needed one more change. It used to count pids: `kill
--count 2` read every instance's pid and kept the first two. An executor's
task group can hold several processes (a shell and its child, say), so
counting pids would kill one task twice and miss the second. Now it counts
*targets*: it reads each target's pids, keeps the first `count` targets that
still have any, and only then flattens them into one list to signal.

What happens after a kill is the job's business, and we left it that way.
A command in a reusable executor reports the signal through its helper, so
it's a failed attempt and retries. An attempt in its own process or container
dies with no exit status, and a job without a status is the conservative case
"A signal is not proof of exit" sets out further down this chapter: the work
may have half happened, so it comes back `Unknown`. An array (or a job
with `replay_unknown = true`) runs it again; any other job waits for an
operator's `relish batch replay`. The end-to-end test in `tests/suite` sets
`replay_unknown` for exactly that reason. Smoker could have told the job "it
was me, count it as a failure", but then a chaos experiment would test a code
path real crashes never take.

`--instance` takes a task index for a job, since that's the identity a task
keeps across retries. The router moves a numeric `--instance` into
`task_index` and plans the fault onto the node that runs that task, in the
same pure function it uses for apps.

The tests come in three layers. The rail tests check that a job or array
passes a kill-everything that an app with one replica can't, and that the
quorum rail doesn't care what the request calls itself. The agent tests in
`src/bun/agent/tests/job_faults.rs` stand a plain directory in for a task
cgroup: a `cgroup.procs` file listing a real `sleep` process is all the agent
reads, so they run on a laptop. One drives a real `TaskPool` whose first
attempt sleeps until the agent kills it, and checks the task succeeds on its
second. `tests/suite/batch.rs` does the same end to end through the HTTP API
with a process job. Then the gated ones: on Linux, a real shared-runc command
is listed, frozen and thawed through its task cgroup, and a partition `--from`
a job keys the attempt's cgroup in the kernel's fault map; on a three-node
cluster, attempts killed from different nodes mid-array are retried and every
task still completes exactly once.

## One experiment at a time

The quorum rail counts faults on the node that receives the request. Now picture
two administrators on a Tuesday afternoon. Each asks a *different* node to kill
a council voter. Each node sees three healthy voters, works out that one failure
is within budget and says yes. Each request is safe on its own. Together they
take out the majority, and the cluster stops accepting writes. Gossip can tell a
node what has already happened; it can't reserve capacity that someone else is
about to spend.

We needed one place that every node agrees on, and we already had one: the Raft
log from Chapter 2. A node-level experiment (kill, drain, pressure or council
partition) first asks the leader for a cluster-wide reservation. The leader
checks the quorum budget against the current membership and proposes the
reservation through Raft, so it's applied in log order on every council member
and survives a leader election. For 0.1.0 we keep it deliberately blunt: at most
one node experiment at a time. Workload faults such as `kill web` don't need a
reservation; they keep their own replica checks.

```rust
pub fn reserve(&mut self, reservation: &NodeFaultReservation) -> Result<(), String> {
    if let Some(active) = &self.active {
        return if active == reservation {
            Ok(())
        } else {
            Err(format!(
                "node fault capacity is reserved by operation {}",
                active.sequence
            ))
        };
    }
    if self.last_sequence.checked_add(1) != Some(reservation.sequence) {
        return Err("stale or exhausted node fault reservation sequence".to_string());
    }
    if reservation.boot_id.is_empty()
        || reservation
            .request
            .target_node
            .as_deref()
            .is_none_or(str::is_empty)
        || reservation.request.duration.is_zero()
        || reservation.cleanup_after_unix_ms == 0
        || !reservation.request.fault_type.requires_admin_reversal()
    {
        return Err("invalid node fault reservation".to_string());
    }
    self.last_sequence = reservation.sequence;
    self.active = Some(reservation.clone());
    Ok(())
}
```

A few new pieces of Rust here. `if let Some(active) = &self.active` is a
one-armed `match`: it runs the block only when the `Option` holds a value, and
binds a reference to that value as `active`. In Rust, `if` is an expression, so
`return if ... { Ok(()) } else { Err(...) };` returns whichever branch ran.
Re-reserving the identical request succeeds, which makes a retried proposal
harmless. `checked_add(1)` returns `Option<u64>`: `Some(next)` normally, `None`
on overflow. Comparing it with `Some(reservation.sequence)` rejects both a stale
number and an exhausted counter, instead of wrapping round to zero and reusing
an old grant. `as_deref()` turns an `Option<String>` into an `Option<&str>`, and
`is_none_or(str::is_empty)` passes the `str::is_empty` method as the test
function, so "no target node" and "empty target node" are both refused.

Getting capacity back is the harder half. It's tempting to free the slot when
the cleanup deadline passes. But what if the injection is still sitting in the
target agent's command queue? Free the slot, admit a second experiment, and the
first one finally runs. Two faults, one budget. So the deadline only *starts* cleanup. The leader asks the target to *fence* the
grant. That's distributed-systems jargon for making sure a late message from an
old operation can no longer take effect. The target keeps a random identity
generated at process start, plus a watermark: the highest sequence number it has
either activated or fenced. An activation must name this process's identity and
a sequence above the watermark; a fence raises the watermark first and then
reverses the effect. Only when the target acknowledges that reversal does the
leader commit a release to Raft. An unreachable target, a failed pressure
cleanup or a lost HTTP response keeps the slot reserved. We'd rather block your
next experiment than stack two.

Council membership changes wait behind the same slot. A refused experiment
names the operation that holds it (`node fault capacity is reserved by
operation N`), so you can see why. We used to have a `GET /v1/chaos/status`
route that showed the reservation too. Nothing ever called it, and 1.0 would
have made us keep it, so it went
([#3434](https://github.com/reliaburger/reliaburger/issues/3434)).

What does "cleared" mean, then? Our first answer was "the target reopened its
gate", and a cluster test caught us out. It killed a follower, cleared the
fault, waited until every node's membership table showed all three nodes alive
and no reservation held, then killed the leader. Once in a few dozen runs on a
busy machine, the second kill came back `quorum risk: 1 council nodes already
affected`. Nothing was affected. Everyone was healthy.

A trace of the membership tables showed the culprit. The killed node's gossip
loop had kept running behind the closed gate. Every probe it sent vanished, so
it concluded that its two healthy peers were suspect and queued rumours saying
so. The moment the gate reopened, those rumours went out. At equal incarnation,
SWIM ranks `Suspect` above `Alive` (Chapter 2), so the other nodes believed them
and dropped perfectly healthy voters from their live membership until the
victims noticed and refuted. The refutations ricocheted for a second or so,
incarnation numbers climbing, and our safety check counted whichever voter was
mid-ricochet as down.

A real dead process doesn't form opinions about its neighbours. So now the
gossip node shares the node-kill gate with its transports, and while the gate
is closed it skips the failure detector entirely, including a probe that was
already waiting for an ACK when the gate shut:

```rust
if self.node_gate.is_quiesced() {
    return;
}
```

After the gate reopens, only the returning node's own refutation travels. The
healthy peers keep their incarnation numbers, and there's nothing stale to
spread.

The second half is the ordering of the reply. The target used to answer the
clear as soon as its local effect was reversed, while the reservation stayed
held until the leader's reaper came round, fenced the grant and committed the
release. So an inject straight after a clear could still be refused. The agent
now reports the reservation the fault held (`FaultClearance { message,
reservation }`), and the API waits, for up to four seconds, until the council
has released it. The reaper can only fence the target by reaching it through
the leader's own live membership, so a clear that succeeds means the leader
that'll judge your next experiment has already seen this node come back. If the
release doesn't arrive in time, you get a 504 telling you so. The agent keeps
reporting the reservation until the grant is fenced, so retrying the clear
waits again rather than returning an empty "not found" success.

The lookup uses `bool::then_some`, which turns a condition into an `Option`:

```rust
let reservation = self
    .node_fault_fence
    .active
    .and_then(|(sequence, id)| (id == fault_id).then_some(sequence));
```

`active` is an `Option<(u64, FaultId)>`. `and_then` runs the closure only when
it holds a value, and the closure destructures the tuple right in its parameter
list. `(id == fault_id).then_some(sequence)` is `Some(sequence)` when the ids
match and `None` otherwise, so the clear of some other fault on the same node
doesn't wait on a reservation it never owned.

This is also why `relish chaos` had to go. Its `council-partition` command picked
a node in its narrative but sent the fault through whichever node the CLI
happened to talk to, and its `chaos heal` cleared *everything*, including faults
somebody else owned. You can't bolt ownership onto a command that never knew
which fault was its own. Nobody has run a released Reliaburger yet, so there was
nothing to migrate: we deleted it. `relish test --chaos` (Chapter 15) runs the
guarded catalogue, routes each fault to the node it targets and clears exactly
the fault IDs it created. By hand, `relish fault list` shows what's active and
`relish fault clear <id>` reverses one fault.

One sting in the tail: with the slot held, a second node fault gets a 409
whatever the quorum rail thinks, and our quorum tests had been loosened to accept
any refusal. They'd have passed with the rail deleted. Now they insist on the
rail's own `quorum risk` message. A test that accepts any "no" only proves that
*something* said no.

The reservation carries the membership the leader read when it proposed, and
the state machine refuses it, before touching the ledger, if that membership is
joint or has moved on by the time the entry applies. Counting the quorum budget
against a configuration that's half-way between two voter sets would be
guesswork. That refusal bit our own node-kill acceptance test on the 0.1.1
release build. The test waited for "three voters" in openraft's metrics, which
is the same trap Chapter 2 describes: the metrics show a membership as soon as
it's appended, and a joint config mid-promotion already lists all three. It sent
the kill a moment too early and the leader said no, exactly as designed. The
fixture now waits until every node has applied the same uniform three-voter
config, and retries that one refusal (and only that one, word for word) for a
bounded 30 seconds in case the self-healing loop moves membership again in
between. Anything else still fails the test.

The partition test that proves the quorum rail fell into the same trap from the
other side ([#801](https://github.com/reliaburger/reliaburger/issues/801)). It
waited until *any* node's metrics listed three voters, then sent the first
partition to a follower. The rail runs on the node that serves the request and
reads that node's own Raft metrics and membership table. On a loaded CI runner
that follower evidently hadn't appended the promotion yet. It still counted two
voters and worked out a budget of `(2-1)/2 = 0`: "max allowed is 0". The refusal was
right for what that node knew, and it errs on the safe side; a user who hits
it retries a heartbeat later. The test now waits on the views the rail reads:
every node on the same applied, uniform three-voter config, and every node's
membership table listing all three members.

## Process workloads

Not everything runs in a container. Monitoring agents, log shippers, custom exporters — these are host binaries that need to run alongside your containerised apps. Until now, you'd manage them separately with systemd or supervisord. Process workloads make them first-class citizens.

One contract up front: process mode runs *foreground* workloads. Workers must
stay in the server's process group, so no daemonising, and a shell wrapper
should `exec` the real server. It isn't a sandbox either; software that needs to
detach or needs real containment belongs in a Linux container.

Two fields in the app config:

```toml
[app.metrics-exporter]
exec = "/usr/local/bin/metrics-exporter"
command = ["--port", "9090"]
port = 9090
```

Or for inline scripts:

```toml
[job.db-backup]
runtime = "process"
script = """
#!/bin/sh
pg_dump production > /tmp/backup.sql
"""
schedule = "0 3 * * *"
```

`exec` and `script` are mutually exclusive with `image` — you either run a container or a process, not both. They're also mutually exclusive with each other. The validation logic catches this at config parse time, before anything gets deployed.

### The ProcessManager

The `ProcessManager` wraps `ProcessGrill` with one responsibility: allowlist validation.

```rust
pub fn prepare_exec(&self, binary: &Path) -> Result<PreparedWorkload, ProcessWorkloadError> {
    if !self.config.is_binary_allowed(binary) {
        return Err(ProcessWorkloadError::BinaryNotAllowed {
            path: binary.to_path_buf(),
        });
    }
    Ok(PreparedWorkload { binary: binary.to_path_buf(), args: Vec::new() })
}
```

A script runs as `/bin/sh -c <script>`, built by `oci::build_args`, so nothing is written to disk and `/bin/sh` goes through the same allowlist. An earlier `prepare_script` wrote each script to a temp file with a predictable name first. Nothing called it, so 0.3.0 deleted it, and the `script_dir` setting that only it read.

The allowlist is configured per node:

```toml
[process_workloads]
allowed_binaries = ["/usr/local/bin/metrics-exporter", "/usr/bin/python3"]
mount_isolation = false
```

An empty or omitted allowlist refuses host `exec`/`script` workloads. Scripts
need their interpreter (`/bin/sh`) on the list. `mount_isolation` defaults to
`true` on Linux, but process mode doesn't implement a mount namespace, so a host
workload is refused until you set it to `false` and accept running unisolated.
Use Linux containers when the workload needs that boundary.

The phase-8 example used to say the opposite: an empty allowlist "allows all".
It never did. `examples/phase-8/proc-exec-app.toml` now says deny-by-default,
runs testapp so it works as written against
`examples/node/process-runtime.toml`, and `proc-run-before.toml` beside it
gates an app on a host migration job. Since #914 a process-only node refuses
an app with an `image`, so `process_examples_run_no_images` in
`tests/examples.rs` keeps every `proc-*` example image-free, and
`example_names_follow_the_runtime_prefix_convention` fails on any file under
`examples/phase-*` without a `proc-`, `container-`, `apple-` or `runc-`
prefix. That caught the unprefixed batch, build and chaos examples, now
`container-*`.

### How it fits together

Process workloads get the same treatment as containers: they appear in the service map, get VIPs and DNS names, receive health checks, and can be targeted by fault injection. The OCI spec generation detects `exec`/`script` and sets the command accordingly. ProcessGrill spawns the process. The supervisor manages its lifecycle. From the cluster's perspective, a process workload is just another app.

### Surviving the agent

Here's the uncomfortable question for any supervisor: what happens to its
children when it dies? ProcessGrill started out spawning workloads as Bun's own
children. Kill Bun and its replacement comes up with a PID in a file and nothing
else. It can't safely signal that PID, because the kernel recycles process IDs
and the number may now belong to somebody's editor. It can't prove the workload
has gone either: a shell that started a worker and then exited leaves nothing
behind its old PID.

So every process workload now gets its own *owner*, a small helper started from
the Bun binary that outlives Bun and is the only thing that ever reaps the
workload. The owner starts a *gate* (a stub that waits before running any user
code), writes the gate's identity to disk, and only then lets the gate `exec`
into the real command. `exec` replaces the program while keeping the process,
so the recorded identity stays true. If the owner never opens the gate, the gate
exits without running anything. A short-lived bootstrapper launches the owner
and exits straight away, so the owner is re-parented to init instead of becoming
an unreaped child of Bun after a self-upgrade (Chapter 14).

The owner's record on disk is a small state machine:

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum OwnerPhase {
    /// No gate has been authorised to execute user code.
    Prepared,
    /// Preparation was cancelled while holding the exclusive owner lock.
    Cancelled,
    /// The child identity was persisted before its execution gate opened.
    Running {
        /// Informational PID; only the live owner may use it for signalling.
        pid: u32,
    },
    /// Every supported child is gone; only the control socket needs retirement.
    Retiring {
        /// Actual root exit code retained while metadata cleanup completes.
        exit_code: Option<i32>,
    },
    /// The owner observed root exit and confirmed every supported child absent.
    Retired {
        /// Actual root exit code, or no code when terminated by a signal.
        exit_code: Option<i32>,
    },
}
```

Rust enum variants can carry their own fields, like a tagged union in C where
the compiler checks the tag for you. The `#[serde(...)]` attribute controls the
JSON: `tag = "state"` writes the variant name into a `"state"` field, so
`Running { pid: 42 }` becomes `{"state":"running","pid":42}`, and
`deny_unknown_fields` makes a record with unexpected keys fail to parse rather
than half-load. Damaged state refuses recovery; we never reinterpret it as a
fresh workload. `exit_code` is an `Option<i32>` because a process killed by a
signal has no exit code at all, and `None` says so honestly where `-1` would lie.
Bun itself talks to a live owner over a Unix socket and never signals the
recorded `pid`; only the owner, which holds the kernel's `Child` handle, may.

Exit and retirement are different events. On Linux the owner makes itself a
*subreaper*, a process that inherits its orphaned descendants instead of init,
and it writes `Retired` only once it has no children left. macOS has no
subreaper, so there the owner checks the workload's whole process group. A
descendant that calls `setsid` escapes that check, which is one reason the
foreground contract exists, and a limit we document rather than paper over.

What if the owner dies too? Our first version gave up: the record said
`Running`, nobody answered, so the instance was stuck for good. That looked safe
until we read the systemd unit we ship. It said `KillMode=mixed`, which SIGKILLs
everything left in Bun's cgroup when the service stops, owners included. Every
Bun restart wedged every process instance, and tests that killed Bun on its own
never noticed. The unit now says `KillMode=process`, and a dead owner is no longer
a dead end. A live owner holds `owner.lock` for its whole life, so if a fresh
Bun can take that lock, the owner is gone. That still proves nothing about the
workload, so we ask the kernel:

```rust
pub(crate) fn process_group_absent(leader: u32) -> io::Result<bool> {
    let group =
        i32::try_from(leader).map_err(|_| io::Error::other("invalid recorded process group"))?;
    match nix::sys::signal::killpg(Pid::from_raw(group), None) {
        Ok(()) | Err(nix::errno::Errno::EPERM) => Ok(false),
        Err(nix::errno::Errno::ESRCH) => Ok(true),
        Err(error) => Err(io::Error::from(error)),
    }
}
```

The gate leads its own process group, so its PID is also the group ID.
`i32::try_from` converts the stored `u32` and fails, rather than silently
wrapping, if the number doesn't fit; `map_err` swaps that failure for an I/O
error so `?` can return it. Passing `None` instead of a signal sends the *null
signal*: the kernel checks that the group exists and delivers nothing, so this
can't hurt a stranger who inherited the ID. `Ok(()) | Err(EPERM)` is two patterns
sharing one arm. Only `ESRCH` ("no such process") counts as proof of absence;
anything else reads as still present and Bun simply asks again later. Once the
group is empty, Bun records retirement with an unknown exit code, because nobody
saw the exit.

"Asks again later" hid a trap, and the 0.4.1 gate rehearsal fell straight into
it ([#3070](https://github.com/reliaburger/reliaburger/issues/3070)). Someone
ran `systemctl kill -s KILL reliaburger` on a node with a host app. That
signals every process in Bun's unit, the owners included. The app itself lived
on, because the gate had moved it into its own cgroup, outside the unit's. Now
nobody would ever empty that process group: the owner was dead, and Bun never
signals a recorded PID. So the refusal never changed its answer. Worse, Bun's
startup reads every launch before it adopts anything, and it treats a launch
it can't read as a reason not to start at all. Every start exited with
"process owner died while its workload still runs", and systemd started it
again 181 times in seven minutes. One stray `python3` took the whole node
down. An OOM kill of the owner would have done the same.

Waiting was never going to work, so Bun has to stop the workload itself. The
question is how, without the PID rule we just praised. The answer is the
cgroup. The gate moves itself into the workload's cgroup before it `exec`s
any user code, every descendant inherits it, and its leaf is named after this
exact instance (`/sys/fs/cgroup/reliaburger/default/web/0`, or `g3-0` for a
later generation), so the instance's next launch can't use it until this one
retires. Everything in it belongs to this launch. A cgroup can't be recycled
behind our back the way a PID can, so killing what's in it can't hit a
stranger. `cgroup.kill` (Linux 5.14) kills the lot in one write; an older
kernel gets the freezer, which stops the members forking, and a SIGKILL for
each member. So the owner-is-dead branch of
`finish_retirement` now reads:

```rust
if let OwnerPhase::Running { pid } = record.phase {
    if !process_owner::process_group_absent(pid)? {
        self.kill_orphaned_workload(id, &record, pid, graceful)?;
    }
    // Nobody observed the exit, so its code stays unknown.
    record.phase = OwnerPhase::Retiring { exit_code: None };
```

`kill_orphaned_workload` kills the cgroup, then waits up to two seconds until
the cgroup is empty *and* the process group has gone. Asking for both keeps the
old proof: the kill is a new way to make the workload go, not a new way to
declare it gone. Then it removes the empty cgroup, as the owner does on its own
retirement, and the launch retires with an unknown exit code. Every caller gets
this, because every caller goes through `finish_retirement`: startup adoption,
the state polls, a stop. So a script app, an `exec` app, an init container and
a host job all recover the same way. At startup the instance isn't adopted, so
it starts again through the normal path, and the journal says why:

```text
bun: default__web-0: process owner died while its workload still runs; stopping the workload through /sys/fs/cgroup/reliaburger/default/web/0
```

A journal line is easy to miss, though: nobody reads a node's journal until
something is already wrong, and `relish events` and `relish wtf` never saw
it. So the kill is a cluster event too, of kind `orphaned-workload`
([#3102](https://github.com/reliaburger/reliaburger/issues/3102)), naming the
instance, the node, the process group, the cgroup, and the outcome: `killed`
as a warning, or `refused`, with the reason, as critical.

Getting it there took some plumbing, because of where the kill happens. It
runs deep inside `finish_retirement`, on a blocking thread, during a state
read that knows nothing about events. Passing the event store down into the
runtime would tie the runtime to the agent. Instead the runtime keeps a note,
and the agent collects it. Every `ProcessControl` clone shares one
`Arc<std::sync::Mutex<OrphanReports>>`, and `kill_orphaned_workload` pushes an
`OrphanStop` into it. A plain `std` mutex is fine here, and better than
tokio's: it's only held for a push or a drain, never across an `.await`, and
the pusher isn't async at all. The `Grill` trait gains one method with a
default body,

```rust
fn take_orphan_stops(&self) -> Vec<OrphanStop> {
    Vec::new()
}
```

so runc, Apple and every test double inherit "nothing to report", and only the
process runtime, and the enums that wrap it, override it. The agent calls it at
the end of every loop turn and once after startup adoption, and turns each
`OrphanStop` into an event. A refusal comes back on every state poll, every
few seconds, so the notes remember which workloads they've already reported as
refused, and say so once; the pending list is capped, so a runtime nobody
drains can't grow without bound.

A refused workload is the one that needs a person, so `relish wtf` turns its
event into a critical finding, `orphaned-workload-refused`. It names the node,
the instance and the refusal, and its suggestion is the remedy: check the
process group is the workload's (`ps -o pid,args -g 4242`), then `sudo kill
-TERM -- -4242`, and `-KILL` if anything is left. Once the group is empty, the
next state read retires the launch and the instance starts again.

The awkward part is knowing when the finding is over. The runtime reports a
refusal once, so nothing repeats it while the workload runs, and nothing says
"resolved" when someone kills it by hand either. So `collect_orphan_refusals`
reads the node's ring as a history: a refusal stands until a later event on
the same node names the instance again, an `orphaned-workload` kill or a
`restart`. "Later" is the event's `sequence`, the node's own counter, not its
timestamp, because a kill and the restart after it can share a second. The
evidence carries the ring's caveat, as restarts do: the ring is bounded and
lives in Bun's memory.

One gap remains, and it's the case the event matters most for. When the
refusal happens at startup, Bun doesn't start, and the event ring lives in
that process's memory, so the event goes with it. There the journal line and
Bun's exit error are still the whole record.

We considered adopting the workload instead. It runs, after all, so why kill
it? But with no owner, nothing can stop it later, run `relish exec` in it, or
see it exit, and a new owner can't take it on, because it isn't that owner's
child. Adopting it would publish an instance Bun can't manage. A restart costs
one instance a few seconds.

Where there's no workload cgroup (macOS, a rootless node, cgroup v1), nothing
but the dead owner could tell the workload's processes from strangers, so the
launch still refuses and Bun still won't start, with an error that names the
process group to stop by hand. Production nodes run Bun as root on cgroup v2,
where this can't happen. The unit tests stand a directory in for the cgroup
mount (`ProcessControl::with_cgroup_mount`), with a real `sleep` as the orphan,
and check that a status and a stop both stop it and retire the launch, and that
without a cgroup the orphan is left alone.
`cgroup_orphan_of_an_owner_killed_with_bun_is_killed_and_bun_starts`, under
`make test-linux`, does the real thing as root: it deploys a script app, kills
Bun's agent and the owner together, and checks that the next startup adopts
nothing, the `sleep` and its cgroup are gone and the journal is forgotten.

The review of that change asked four more questions
([#3086](https://github.com/reliaburger/reliaburger/issues/3086)), and each
answer tightened it.

*Which cgroup, exactly?* The first version took the record's path on trust,
once it sat under `/sys/fs/cgroup/reliaburger`. Bun writes those records
itself, and only root can touch them, but a path of just `reliaburger`, or
`reliaburger/default`, would have passed, and `cgroup.kill` there stops every
workload on the node, or in the namespace. The damage would be the whole node,
so the check costs almost nothing by comparison. Now `instance_owns_cgroup`
accepts only the leaf Bun builds for this instance with `instance_cgroup_path`:
`reliaburger/<ns>/<app>/<leaf>`, where an init container (`X__init-N`) gets
its app instance `X`'s leaf, a sidecar `X__sidecar-NAME` gets `X`'s leaf with
`-sidecar-NAME` on the end, and a reusable executor's helper gets its
instance's `helper` below. Anything else, deeper, shallower or another
instance's, refuses as if there were no cgroup at all. The match is the
interesting bit of Rust:

```rust
let (namespace, app, leaf) = match parts.as_slice() {
    ["reliaburger", namespace, app, leaf] => (*namespace, *app, *leaf),
    ["reliaburger", namespace, app, leaf, "helper"] => (*namespace, *app, *leaf),
    _ => return false,
};
```

`parts` is a `Vec<&str>` of the path's components, and `as_slice` borrows it
as a slice, which `match` can take apart by shape: a slice pattern with five
elements matches only a five-element slice, a string literal in it must equal
that element, and a name binds whatever is there. Go would need a length check
and five indexings; here the shape *is* the check.

*Why kill at once?* A dead owner's workload got SIGKILL, even when the caller
had asked for a graceful stop. A database run as a host app would crash where
a clean shutdown was possible. Now a stop, a status read and startup all send
the app's stop signal first (SIGTERM unless the app names another) and wait up
to the app's grace, capped at three seconds, before the kill. The cap is there
because the wait happens with the owner lock held, and startup gives each
instance ten seconds: three for the grace and two for the kill leave half of it
for a loaded node. Only a forced kill skips it. Pre-stop hooks don't run:
they'd run through the owner, which is gone.

Listing the members and signalling them happen with the cgroup frozen, so none
can exit and hand its PID to someone else between the list and the signal. Our
first version wrote `cgroup.freeze` and read the members straight away, and the
second review caught it: the freezer works asynchronously, and the cgroup is
frozen only once `cgroup.events` says `frozen 1`. Until then a member can still
exit. So Bun now waits up to 100 ms for that line, and a cgroup that doesn't
report it gets no signal from a member list at all; `cgroup.kill`, which needs
no list, does the job. The cgroup is thawed before the grace, because a frozen
process can't act on anything.

*What if the cgroup is empty but the group isn't?* The workload may have died
unobserved, and the kernel handed its PID to a stranger who leads a group of
their own. The null signal then finds a group, and Bun refused, which put the
crash loop back in a rarer form. Now, once the cgroup is empty, Bun reads
`/proc/<leader>/cgroup`. A leader that's alive and in another cgroup is taken
for a stranger, and the launch retires. That has one blind spot, and we'd
rather name it: a workload that runs as root can move its own group leader out
of its cgroup, and it would then read as a stranger too. The kill missed it, so
it runs on while its instance starts again. A leader that's gone, or still in
the cgroup, proves nothing, and the launch still refuses.

*What if the kill fails?* On a kernel without `cgroup.kill` the cgroup was
frozen and then left frozen on every error, so even the operator's own `kill
-TERM` couldn't land. Now it's thawed on every way out, and the fallback walks
the cgroups below the leaf too, which `cgroup.procs` alone doesn't list.

Some cases still refuse, and still stop Bun's start: workload processes that
left their cgroup while their leader didn't; durable runtime commands, which
run in no workload cgroup (`grill/command.rs`); and a host executor's helper
whose task processes sit in the sibling `task` cgroup and share its process
group, so they outlive a kill of the helper's leaf. Each is rare, and each
error names the process group to stop by hand.

A reboot is the cleanest owner death of all. Each record stores the boot that
admitted it (`/proc/sys/kernel/random/boot_id` on Linux, the
`kern.bootsessionuuid` sysctl on macOS), and a record from another boot retires
without asking anyone.

A closed socket isn't proof either. The client retries a dropped connection a
few times (a busy machine can stall it past the owner's 100 ms request window),
but only the durable record or an empty process group ever says "stopped". And
`relish exec` commands get their own child owner under the workload's owner, so
killing Bun can't orphan one and retiring the app waits for it.

That waiting turned up one of our more obscure flakes. Once in a few hundred
loaded runs on a Mac, retiring an app with an exec in flight never finished, and
the exec owner's log said only `Operation not permitted`. A cancelled owner
re-sends SIGKILL to its group on every 10 ms tick until `waitid` reports the
exit, and it treated a failed signal as fatal. On macOS a group signal fails
with `EPERM` when no member will take it, and the kernel skips processes that
are already exiting. There's a window between SIGKILL and the moment `waitid`
can see the exit where the group still exists but refuses everything. A small C
loop hit it in 1,997 of 2,000 tries; the owner, sleeping 10 ms between signals,
only landed in it when the machine was busy. The owner died with the exec still
`Running` on disk, and the parent, which rightly won't retire without proof,
waited forever. Now a refused group signal on macOS falls back to the root
alone:

```rust
#[cfg(target_os = "macos")]
Err(nix::errno::Errno::EPERM) => self.signal_refused_group(signal),
```

`#[cfg(...)]` compiles the arm only on macOS; Linux never refuses a group like
this. `signal_refused_group` returns `Ok` if `waitid` already shows the exit,
and otherwise signals the root's PID directly. The root is the owner's own
unreaped child, so that PID can't belong to anyone else yet, and a direct
signal succeeds while the process runs or exits and fails only on a real
permission refusal. Retirement still lists every group member before it writes
`Retiring`, so accepting the refusal can't publish a false absence.

That fix stayed in the exec owner, and the same refusal turned up later in the
process runtime's own `stop` and `kill` ([#723](https://github.com/reliaburger/reliaburger/issues/723)).
Now and then on a loaded Mac, a log-capture test failed with
`StopFailed … Operation not permitted` while killing a `printf` child. Both
calls work in two steps. First `try_wait` asks whether the child has already
exited; if so there's nothing to signal. Otherwise they signal its group with
`kill(-pid, signal)`, treating `ESRCH` ("no such process") as "already gone".
A `printf` lives for about a millisecond, so once in a while it exited between
those two steps. It was a zombie when the signal went out, and macOS refused a
group of zombies with `EPERM`, not `ESRCH`.

`nix` hands back the C `errno` as a Rust enum, `nix::errno::Errno`, so each
error code is a variant we can `match` on, not a magic integer. The arm that
handles the refusal has the same shape as the exec owner's:

```rust
match nix::sys::signal::kill(group, signal) {
    Ok(()) | Err(nix::errno::Errno::ESRCH) => Ok(()),
    #[cfg(target_os = "macos")]
    Err(nix::errno::Errno::EPERM) => {
        observe_child_exit(entry)?;
        if entry.state == ContainerState::Stopped {
            return Ok(());
        }
        match nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid as i32), signal) {
            Ok(()) | Err(nix::errno::Errno::ESRCH) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
    Err(error) => Err(error.into()),
}
```

Ignoring `EPERM` outright would have been one line, and it would hide a real
refusal, such as a group member running as another user. Instead the refusal
makes us look again. If `try_wait` now reports the exit, we record the exit
code and the stop has nothing left to do. If the child still hasn't exited, we
signal it directly, which succeeds while it runs or exits, so an error from
that second `kill` really is a permission problem and goes back to the caller.
On Linux the arm doesn't exist: `#[cfg(target_os = "macos")]` removes it at
compile time, and a Linux `EPERM` still fails the stop as before.

The window between the two steps lasts microseconds, far too short to aim a
test at through `stop` itself. So the regression,
`signalling_a_child_that_exited_after_the_exit_check_is_not_an_error`, builds
the race's end state directly. It starts a child that exits at once, waits
with `waitid(…, WNOWAIT)` until the exit is visible *without* reaping it, then
runs the signalling step that `stop` and `kill` share. Before the fix it failed
on every run on macOS with `Operation not permitted`; afterwards the original
test passed 400 loaded iterations in a row.

### Answer everyone who's waiting

The owner is single-threaded on purpose: one loop does everything, so nothing
in it needs a lock. Each turn it accepts a client, checks whether the workload
has exited, polls its exec helpers and sleeps 10 ms. For a long time "accepts
a client" meant exactly one, and that was the bug behind
[#2236](https://github.com/reliaburger/reliaburger/issues/2236).

`job_recovery::killed_bun_retires_api_exec_and_adopts_the_original_workload`
failed now and then on a loaded Mac. It polls `/v1/status` until the job's
pid is known, once before it kills Bun and once after Bun recovers, and for a
full minute every answer said `runtime_unknown: true`. Either wait could fail,
so the crash had nothing to do with it. We looped the test under six busy
loops with a temporary log line in the status reader. Every read of the pid,
the exit code and the liveness check ran into its 500 ms deadline, poll after
poll.

A status answer asks the owner three questions at once, one connection each.
On a quiet machine a turn takes about 10 ms, so the third answer comes back in
30. On a busy one, a background-priority helper's 10 ms sleep can last far
longer, and the third question waited out the deadline. The status reader
moved on, but the blocking thread it had started didn't: it kept its
connection in the owner's queue for up to two seconds. The next poll's three
questions queued behind those. Once the owner fell behind, every later request
waited behind abandoned ones, and the pid stayed unknown while anyone kept
asking. It's a small congestion collapse: the load that caused it went on
long after the slow moment had passed.

`relish status` would have shown the same `?` for the pid on a real node, so
we fixed the owner rather than the test. Each turn now answers every client
already waiting, up to 32:

```rust
fn serve_waiting_clients(
    listener: &UnixListener,
    mut serve: impl FnMut(UnixStream),
) -> io::Result<usize> {
    let mut served = 0;
    while served < CLIENTS_PER_TURN {
        match listener.accept() {
            Ok((connection, _)) => {
                serve(connection);
                served += 1;
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
            Err(error) => return Err(error),
        }
    }
    Ok(served)
}
```

The listener is non-blocking, so `accept` returns `WouldBlock` as soon as the
queue is empty, and the turn goes back to watching the workload. The cap keeps
a flood of clients from starving that watch. `impl FnMut(UnixStream)` takes
any closure that can be called repeatedly and may change what it captures.
The owner passes one that borrows its exec list mutably and calls `respond`.
That indirection is what makes the change testable. The unit tests connect
three clients, or 34, to a real socket and call the function once with a
counting closure. Before the fix they got one answer per turn, every time.
Under six busy loops, with the Studio's load average between 17 and 55, the
integration test had failed 21 times in 200 runs. With the fix it passed 300
of 300, at loads up to 58, and the median run got quicker too, from 9.5 s to
3.2 s in the first pair of loops.

A review of the 0.3.3 train found the cap was the wrong unit
([#2304](https://github.com/reliaburger/reliaburger/issues/2304)). `respond`
gives each client 100 ms to send its request and 100 ms to take the answer, so
32 slow clients could hold one turn for 6.4 s. All that time the owner isn't
checking for cancellation, so a SIGKILL Bun asked for waits, and neither does
it reap orphans or notice the workload exit. It's mostly theoretical, because
a client that gives up closes its socket and `respond` returns at once, but
a turn should be bounded by what it costs, not by how many clients it saw. So
the loop now stops at whichever comes first, 32 clients or 250 ms:

```rust
let started = Instant::now();
let mut served = 0;
while served < CLIENTS_PER_TURN && started.elapsed() < TURN_BUDGET {
```

The check comes before each `accept`, so a client already being answered
finishes; a turn ends within 250 ms plus one client's 200 ms. Clients left in
the queue aren't dropped: the kernel holds them until the next turn, 10 ms
later. And #2236's benefit stays, because a quick answer takes well under a
millisecond: two new tests pin both sides. One queues 32 clients and serves
each with a 100 ms sleep, and the turn must stop early, well short of 3.2 s,
with the rest served next turn. The other serves 32 quick ones and they must
all go in one turn. `Instant` is `std::time::Instant`, a monotonic clock, so
a wall-clock jump can't stretch or cut a turn.

### Kill the shell before its children

Both fallbacks above answered "why did the signal fail?". The next macOS
surprise came from a signal that worked. A test retires a command,
`/bin/sh -c 'sleep 60 & wait'`, and expects `Retired { exit_code: None }`,
because a killed process has no exit code. Once, in a CI run, it recorded
`Some(0)` instead ([#916](https://github.com/reliaburger/reliaburger/issues/916)).
That's not a cosmetic difference. A job whose root was killed would read as a
job that succeeded.

The owner kills a workload with one `kill(-pid, SIGKILL)`, the whole group in
one call. On Linux that's effectively atomic: the kernel walks the group
holding a lock that a dying process needs before its parent can hear about
it. XNU walks the group one member at a time, newest first, and it doesn't
hold anything that stops the earlier victims from finishing. So the `sleep`
dies first. The shell, blocked in `wait`, wakes up, sees its only child gone
and exits with status 0, all before the signal loop gets round to it. By the
time SIGKILL arrives, the shell is already exiting, and the kernel skips it.

Can you make that window big enough to see? Give the shell 400 older
siblings to signal in between. A shell that starts them, then one more
`sleep` it waits for with `wait $!; exit 0`, recorded `Some(0)` in about one
retirement in thirteen on a loaded Mac. The in-memory process runtime, which
kills from inside Bun without the owner's 10 ms tick, failed in the first
round or two of every run.

The fix is an ordering, not a lock. Both signalling paths now signal the root
first and the group second:

```rust
match kill(Pid::from_raw(root), signal) {
    Ok(()) | Err(nix::errno::Errno::ESRCH) => {}
    Err(error) => return Err(error.into()),
}
match kill(Pid::from_raw(-root), signal) {
    Ok(()) | Err(nix::errno::Errno::ESRCH) => Ok(()),
    #[cfg(target_os = "macos")]
    Err(nix::errno::Errno::EPERM) => Ok(()),
    Err(error) => Err(error.into()),
}
```

The root's exit status is the one retirement records, and once it has a
SIGKILL pending it never runs user code again, so it can't turn its
children's deaths into a clean exit. If it had already exited on its own
before the kill, that exit is real and we report it. The direct signal also
makes the old `EPERM` dance simpler. It succeeds while the root runs or
exits, so a real permission refusal surfaces there, and a group that then
refuses with `EPERM` has nothing left in it that needs the signal.
Retirement still lists every group member before it writes `Retiring`.

Two regression tests, one per path,
`retirement_records_a_shell_waiting_on_killed_children_as_killed` and
`kill_records_a_shell_waiting_on_killed_children_as_killed`, each run that
400-sibling shell thirty times. Linux was never exposed, and neither were the
task runner's own kills: it decides "timed out" or "cancelled" before it kills
anything and never reads an exit code afterwards. A kill from somewhere else
while a task ran on a Mac, though, could have been read as a success.

### A pause is not an exit

The gym's first run against `relish gym run` (Chapter 19) found the next one.
On a one-node process-runtime cluster on a Mac, it paused one instance with
`relish fault pause`, cleared the pause, then deleted the app. From the pause
on, `relish status` showed that instance as `pid: null, runtime_unknown: true`,
and clearing the pause didn't bring the pid back. The delete then left it
`stopping` for good, with its owner and its `sleep` still running. Stop Bun,
and the `sleep` carried on under PID 1.

Three things went wrong, one after the other. The owner asks the kernel about
its workload every 10 ms with `waitid(P_PID, pid, …, WEXITED | WNOHANG |
WNOWAIT)`. `WEXITED` asks for exits and nothing else, and on Linux that's what
you get. XNU also reports a *stopped* child, with `si_code = CLD_STOPPED`. A
ten-line C program shows it: before the SIGSTOP `si_pid` is 0, after it
`si_pid` is the child, and after SIGCONT it's 0 again. The owner took any
event for an exit, and since the code wasn't `CLD_EXITED`, for a death by
signal.

That's how the evidence went. Believing the root had exited, the owner went
on to retire it. On macOS retirement lists the process group and, finding
only the root, calls `Child::wait()`, which blocks until the child really
exits. A paused `sleep 86400` doesn't. The owner runs on one thread, so while
it waited it stopped answering its control socket. Every status read Bun made
timed out after two seconds, which is exactly what `runtime_unknown` means.

It never came back because the owner records an exit once and never looks
again, and it was still blocked in `wait()`. SIGCONT woke the `sleep`, not the
owner. And the stop gave up because every stop and kill of a process workload
goes through its owner: only the owner may signal the workload, since only
the owner holds it unreaped and so knows its PID still means that process
(see "Surviving the agent" above). A stop request to an owner that never
answers times out, the force-kill request times out the same way, and the
instance stays `stopping`. Bun's shutdown asks the same owner, with the same
result.

The fix is to say what counts as an exit:

```rust
let code = match info.si_code {
    nix::libc::CLD_EXITED => Some(unsafe { info.si_status() }),
    nix::libc::CLD_KILLED | nix::libc::CLD_DUMPED => None,
    // A stop or a continue is not an exit, whatever XNU reports.
    _ => return Ok(None),
};
```

`match` on an integer works like C's `switch`, except there's no fall-through
and the `_` arm, the default, is required: the compiler won't accept a
`match` that leaves a value unhandled. The `unsafe` block is there because
`si_status` reads a field of a C union, which Rust can't check for us; the
`// SAFETY:` comment above it in the source says why it's sound.

Then the owner must never block on its child. Retirement on macOS now calls
`try_wait()`, the non-blocking form, and comes back on the next tick if the
root hasn't been reaped yet, so a mistake like the first one costs a few
ticks, not the owner.

A pause that's still in force when you delete the app was the last case. A
signal with no handler kills a stopped process anyway, but a workload that
traps SIGTERM to shut down cleanly can't run its handler while it's stopped.
It would sit out its whole grace and die by SIGKILL. So a stop now sends the
app's stop signal, then SIGCONT to the root and its group: a paused workload
takes its signal at once, and one that isn't paused ignores the SIGCONT. The
in-memory process runtime that tests use does the same, so both paths agree.

The test that pins all this, in `tests/suite/paused_workloads.rs`, later
failed about once in thirty runs on a loaded Mac, and the owner had nothing
to do with it ([#3126](https://github.com/reliaburger/reliaburger/issues/3126)).
Its workload runs `touch ready; exec sleep 300`, and the test paused it the
moment the file appeared, while the shell was still inside `exec`. XNU loses
a SIGSTOP that lands there: `kill` succeeds, and the process comes out of the
`exec` as a running `sleep` that never stops. A Python loop that sends the
SIGSTOP up to 3 ms after the file appears lost 47 of 400 on a loaded Studio.
Linux keeps a pending signal across `exec`, as POSIX says it should, so a
production node doesn't lose a pause this way; on a Mac, a pause that lands
on a workload mid-`exec` can be lost. The test now waits until `ps` names the
pid `sleep` before it pauses it, so it tests the runtime, not that race.

Runc and Apple Container don't share the bug. Smoker's pause is SIGSTOP on
every runtime, but runc's container process isn't watched through `waitid` on
macOS (runc only runs on Linux, where `WEXITED` means exits), and runc
reports a stopped process as running. The Apple runtime never names a pid, so
Smoker can't pause an Apple container at all.

Runc shared the last case, though, the one about deleting a paused instance,
and the 0.3.0 review caught it ([#2041](https://github.com/reliaburger/reliaburger/issues/2041)).
Its stop ran `runc kill <id> SIGTERM` and nothing after. Writing the test
showed the bug was two bugs. The pid runc reports, and so the pid Smoker
pauses, is the `runc run` launcher, not the container. SIGSTOP can't be
caught, so runc can't pass it on: the container keeps running, takes its
SIGTERM and exits, but the frozen launcher never notices, and the stop still
waits out its whole grace (27 seconds of a 20-second grace in the test). A
pause that freezes the container's own init is the case the review described:
the SIGTERM stays pending and the workload never runs its handler. So a runc
stop now follows the signal with SIGCONT, and two tests in
`tests/owned_runc.rs` pause the container and require the stop to finish well
inside its grace.

The first bug was a gap of its own
([#2079](https://github.com/reliaburger/reliaburger/issues/2079)): a Smoker
pause of a runc app froze the launcher and left the app running. `Grill::pid`
stays the launcher, because stops, status reads and adoption all mean the
launcher when they ask for a pid. What Smoker wants is a different question,
so the `Grill` trait gained a second method for it:

```rust
fn workload_pids(
    &self,
    instance: &InstanceId,
) -> impl std::future::Future<Output = Result<Vec<u32>, GrillError>> + Send {
    async move { Ok(self.pid(instance).await?.into_iter().collect()) }
}
```

That's a trait method with a default body, which every runtime gets unless
it writes its own. The process runtime's workload *is* the process `pid`
names, so the default asks `pid`. `Option::into_iter` turns `Some(pid)` into
an iterator of one item and `None` into an empty one, so `collect()` makes a
`Vec` of zero or one pids without a `match`. Runc writes its own: it asks
`runc state` for the container's init, reads init's group from
`/proc/<init>/cgroup`, and names every pid in that group's `cgroup.procs`.
Freezing init alone isn't enough. A web server's workers would keep serving,
and a shell init that traps SIGTERM runs its handler only once its foreground
child returns, which a frozen child never does. That's also why the stop's
SIGCONT now goes to the same set rather than to init alone.

The group is only the container's when nothing else lives in it. Rootless
runc can leave the workload in its caller's group, next to the launcher and
Bun, and freezing that group would freeze Bun. So when init's group is the
root, or holds the launcher or Bun itself, runc names init alone. Smoker's
kill still signals `pid`, the launcher, as before. The regression tests are
`runc_pause_freezes_the_workload_not_its_launcher`, which writes a heartbeat
from a real container and requires it to stand still while paused and move
again once resumed, and
`a_pause_signals_the_workload_processes_and_a_kill_the_instance_process`, which
checks against the mock runtime that pause and resume ask `workload_pids` and
kill asks `pid`.

The lesson is an old one with a new face. A status the kernel hands back is
only what you asked for if you check that it is. And a supervisor that's the
only thing allowed to stop a workload must never block, because when it does,
nothing else can stop the workload either. The regression tests are
`a_stopped_child_has_not_exited` and
`stopping_a_paused_child_continues_it_to_take_the_signal` in the owner,
`stop_lets_a_paused_workload_run_its_handler` in the in-memory runtime, and
`tests/suite/paused_workloads.rs`, which pauses and resumes a real owned
workload and checks the reads `relish status` makes, then stops it, once after
the pause is cleared and once while it's still in force.

That heartbeat test later failed in a way that taught us more about our
tests than about pauses
([#2315](https://github.com/reliaburger/reliaburger/issues/2315)). The
workload's loop runs `sleep 0.05` over and over, so `workload_pids` often
names a `sleep` that has exited by the time the signal goes out. `kill`
answers `ESRCH` (no such process), and the test's `.unwrap()` panicked. That
was one flake. The damage came next: the panic skipped the test's own
cleanup, so its container kept running, and with it the network namespace,
the veth and the route to its address. Every test runtime hands out the same
first address, so fourteen of the next sixteen container tests failed to add
that route with `RTNETLINK answers: File exists`.

The pause fix copies Smoker, which already skips a pid it can't signal: the
test pauses what's still there, treats `ESRCH` as "already gone", and fails
on any other error. It now also requires the container's init, the shell that
lives for the whole test, to be among the paused, so skipping a pid can't
hide a pause that froze nothing.

The leak fix is a guard. In Rust, a value's `Drop` runs when it goes out of
scope, and that includes a panic unwinding past it, so a cleanup in `Drop`
runs on a failure as surely as on a pass. Go's `defer` and Python's `finally`
do the same job, but you have to remember to write them at each call site;
here the type carries it. `RuncRoot` wraps the temporary directory a test's
runtime lives in, and its `Drop` kills that root's runc containers and
deletes the namespaces and veths its address pool reserved, before the
directory itself goes:

```rust
pub struct RuncRoot {
    // Fields drop in declaration order, so the residue goes before the
    // directory that names it.
    residue: RuncResidue,
    directory: tempfile::TempDir,
}
```

The order matters. A struct's fields drop in the order they're declared,
while a function's local variables drop in reverse. Had the directory gone
first, runc would have lost the state it needs to find the containers.

A panic is the easy case, though. A test that nextest kills for running too
long gets no unwinding and no `Drop`. So every new guard first sweeps up after
such tests: each guard holds a file lock in its root, the kernel releases it
when the process dies however it dies, and a root whose lock is free has lost
its owner. The sweep releases those roots, then any `rb-rbtest-*` namespace
that no live guard's pool names. `runc_a_panicking_test_leaves_no_container_or_network_behind`
panics with a container running and checks that nothing is left, and two
more tests leave a container behind the way an unguarded panic and a SIGKILL
would, then start a container that takes the same address.

That last rule, "no live guard names it", turned out to be one step too
eager ([#2332](https://github.com/reliaburger/reliaburger/issues/2332)).
`owned_network_setup_and_forwarding_retire_through_the_generation` makes its
namespace itself, with no runtime root and so no guard, and it started
failing about three runs in four with `Cannot open network namespace`: the
namespace vanished between two steps of its own setup. Nextest runs every
runc and network test one at a time, so no other runc test could have swept
it. But the leader-loss test on host processes runs outside that group (its
name says `cgroup_`, not `runc_`), and it sweeps before it starts. Name
alone said "stale"; the namespace was seconds old.

A name nobody claims isn't evidence that its owner is dead. So the fix gives
those tests a claim, `TestNamespaces`, with the same proof of life as
`TestCgroups`: a registry file named after the owning process ID and its
start time. The sweep releases a claimed namespace only once that process
has gone, and an unclaimed one only once it is older than two minutes,
which it reads from the namespace file's modification time. That time comes
from the kernel's namespace inode, which is stamped when `ip netns add`
mounts it and never changes after. A test that registers before it makes
its namespace can never lose it to a sweep, and an unguarded test that runs
for less than two minutes can't either.

The same full runs turned up an older flake in a reusable runc executor
test, which parsed `printf '%s' "$!"`, the PID of a job it had just put in
the background, and sometimes got `ParseIntError`. The shell forks the job
first and applies its `>/dev/null` afterwards, in the child. For that moment
the child holds the command's output pipe, and on a busy host the moment can
outlast the command. The executor waits only 10 ms for a silent pipe after
the command exits, then stops and appends
`[reliaburger: output written after exit truncated]` to stderr, because
silence is no proof the writer has finished
([#715](https://github.com/reliaburger/reliaburger/issues/715)). The test,
not the executor, was wrong: it now reads the PID from the first line and
accepts that marker after it, and nothing else.

Even passing tests left something behind, though
([#2322](https://github.com/reliaburger/reliaburger/issues/2322)). A cgroup v2
group is a directory, and it stays when its last process exits: the kernel
only removes it when someone calls `rmdir`. Bun removes the leaves it knows
about, but the namespace and app groups above them stayed. A passing
`make test-linux` left about 29 empty groups, and our shared test VM had
gathered more than 700. Harmless one at a time, unbounded over months.

The fix is another guard, `TestCgroups`, which claims the cgroups one test
makes and removes them in its `Drop`, deepest first. It never has to decide
whether a group is still in use: `rmdir` on a cgroup that still has
processes fails with `EBUSY`, so the kernel makes that call for us, and the
guard just retries for a few seconds while the last processes exit. The
sweep is more careful, because it cleans up after other tests. It only looks
at names tests own (`rbtest-*` and `cap-tmp*`), only removes a group with no
processes anywhere in it (`populated 0` in its `cgroup.events`), and skips
any group a live guard claims. "Live" here is a registry file naming the
guard's process ID and that process's start time from `/proc/<pid>/stat`, so
a recycled process ID doesn't keep a dead test's claim alive.

One more rule keeps the sweep from removing a group a test made a moment
ago and hasn't put a process in yet: the whole tree must have gone two
minutes without changing, by its directories' modification times. The
sweep's own test fakes that age by setting the times an hour back, and it
failed now and then in CI
([#2356](https://github.com/reliaburger/reliaburger/issues/2356)) with one
stale group kept and the rest swept. The kernel had moved the time forward
again. Enabling a controller in a parent, as runc does in every parent of a
container's cgroup, adds that controller's files to each child group, and
adding a file to a directory updates its modification time. A runc test
starting beside the sweep test made the stale group look brand new. The
sweep was right to keep it by its own rule, so the fix is in the test: it
enables every offered controller in those parents before it ages anything,
and enabling a controller that's already on adds nothing.

The file lives in `tests/support/` and uses only the standard library,
because two kinds of tests include it. An integration test pulls it in with
`#[path = "support/test_cgroups.rs"] mod test_cgroups;`, and the library's
own unit tests do the same from `src/lib.rs` under `#[cfg(test)]`. The
`#[path]` attribute tells the compiler where a module's file is when it isn't
where the module's name says, which lets one file serve both.

### A signal is not proof of exit

The same idea runs through the agent's stop path. A runtime can accept a kill
while the process keeps running, fail to send the signal, or fail to look. The
old stop path ignored all three, recorded `Stopped` and deleted the adoption
record. Now a stop waits, with a deadline, until the runtime *observes* the
exit. A failed kill, an inspection error or a timeout leaves the instance in
`Stopping` with its adoption record, port and identity intact, and the next tick
tries again. Restarts after a failed health check share that path, so a retry
can't recreate a runtime ID whose predecessor might still be alive. Runc
containers follow the same rule, down to requiring a normal unmount of the root
filesystem before their address is released.

Jobs need one more thing: memory. Suppose a migration performs its external
write and Bun disappears before recording its result. A fresh retry budget would
repeat that write. The common lifecycle stores definition revision, trigger and
policy before dispatch; the worker stores launch intent before starting. Known
failures use the attempt budget. An unfinished conservative attempt becomes
`Unknown` after restart and retains its owner. A user can acknowledge replay
with the exact grant digest after checking its external effects.

The leader evaluates UTC cron and atomically records each matching occurrence
with its run. Registration starts from the current minute. Default overlap is
forbidden and missed minutes are skipped; skipped and launched occurrences both
advance the durable cursor. It survives leadership changes, definition updates,
pruning and clock rollback. Standalone uses the same state machine with private
fsync'd JSON. Deployment hooks create common runs too; app publication waits for
accepted success even after the submitting leader leaves.
[Chapter 17](17-a-million-jobs.md#definitions-runs-and-durable-trigger-identities)
walks through these contracts.

A cron step can be larger than the field it advances. `59/255` still means
minute 59, once an hour. The parser walks a bounded inclusive range with
`step_by`, which stops at its upper bound. Adding the step to a `u8` by hand
used to overflow: debug builds panicked, and release builds wrapped the same
expression into every minute. The regression checks single values, ranges
and wildcards with the largest accepted step. Configuration admission parses
the expression too, so a malformed schedule fails before it reaches the
agent's command loop.

### A missing binary fails at once

The owner and its gate bought us durability, and they cost us an error
message. The gate is what finally calls `exec`. By then `start` has returned
`Ok`, because start only waits for the owner to record the gate's PID. So when
the binary wasn't there, the gate's `exec` failed, the owner retired the
generation, and Bun learned about it sideways: it went to record the instance
for adoption, found the PID already gone, and said `runtime process identity
could not be observed`. The instance sat in `starting`, and in a cluster the
placement reconciler tried the whole deploy again on its backoff (#881). The
real reason, a missing file, appeared nowhere.

The fix checks before launching anything. `ProcessGrill::create` resolves the
program the way `execvp` would: a path with a `/` in it is looked at directly,
and a bare name is searched for on the workload's own `PATH`, the one Bun hands
the gate, not Bun's. It looks at the file's metadata on a blocking thread
(`tokio::task::spawn_blocking`), since a stat on a hung network filesystem
mustn't stall the runtime. Only two answers refuse the launch, and both are
facts about the file that retrying can't change:

```rust
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LaunchProblem {
    #[error("binary not found: {}", .0.display())]
    BinaryNotFound(PathBuf),
    #[error("binary not executable: {}", .0.display())]
    BinaryNotExecutable(PathBuf),
}
```

`.0` is the first field of a tuple variant, and `thiserror` lets the format
string reach it. Anything less certain, say a permission error on a parent
directory, doesn't refuse: the launch goes ahead and reports what it finds.

The problem travels as its own `GrillError::LaunchRefused` variant, not as a
string inside `StartFailed`. That's what lets the deploy worker tell it apart
with `error.launch_problem()`, a method returning `Option<&LaunchProblem>`,
instead of matching on message text. When it gets `Some`, it moves the instance
to `Failed` and keeps the reason on it. `relish status` prints the reason under
the table, `--output json` carries it as `reason`, and `relish wtf` turns it
into a critical `launch-failed` finding.

Checking first has a gap: someone can delete the binary between the check and
the `exec`. We shipped #881 with that race open, and closed it in #905 by
letting the gate talk back.

The owner used to activate the gate through a pipe on its stdin: write
`activate`, close, done. Now the gate's stdin is one end of a socket pair, so
the same channel carries an answer. The gate's first act is to copy it:

```rust
let report = io::stdin()
    .as_fd()
    .try_clone_to_owned()
    .map(UnixStream::from)
    .ok();
```

`as_fd()` borrows the file descriptor as a `BorrowedFd`, a handle the borrow
checker won't let outlive stdin, and `try_clone_to_owned()` duplicates it into
an `OwnedFd` that closes itself when dropped. Rust opens every descriptor
close-on-exec, and this duplicate is no exception. That's the trick, and it's
an old one from the C world. If `exec` works, the kernel closes the copy as it
replaces the gate with the workload, and the owner reads end-of-file: silence
means success. If `exec` fails, the gate is still there to write a
`GateReport::Failed` with the `errno` before it exits. The owner waits for one
or the other, at most five seconds, and writes the answer into its durable
record as `gate`. `ProcessControl::start` waits for that field before it
returns, and ENOENT becomes the same `LaunchRefused` that `create` would have
returned (EACCES becomes "binary not executable").

So `start` now waits a few milliseconds longer, for the `exec` itself rather
than just the gate's PID. In return, a deploy never records a workload that
was never there.

The same `LaunchRefused` also changes restarts. A running app whose binary is
deleted keeps running, since the kernel still has the file open. It's when the
app exits that things go wrong: each restart's `create` finds nothing. Those
restarts used to go through the restart budget, failing and backing off until
it ran out, and then the instance ended `Failed` with no reason at all. Now the
restart's step result goes through the same `launch_problem()` test, and a
refusal moves the instance straight to `Failed` with the reason, as a fresh
deploy does. Failures that might pass on a retry still take the budget path.

The test for this runs a real agent and a script that deletes itself and
exits. Its first version had the script sleep for one second first, "long
enough for the deploy to see it start". On a busy Mac it failed once (#1130).
The deploy records each workload's pid and start time once `start` returns,
and a workload that has already exited by then fails the deploy with "runtime
process identity is unavailable". Timing the fixture under load showed the
margin going: the script could be running for a full second before the deploy
finished, after a 667 ms agent-loop turn. The one-second sleep was a
deadline in disguise. Now the script waits for a file that the test writes
once the deploy has returned, and only then deletes itself. The test no
longer depends on how fast the host is.

What we didn't change is the cluster's placement reconciler. It still retries a
refused deploy on its backoff, 5 s doubling to 5 min, so installing the binary
is picked up without a re-apply. Each retry fails at once with the real
reason, so it costs little. Stopping it until the spec changes would need a
typed signal from the node rather than a match on message text, and we'll add
that only if the retries turn out to be a nuisance.

The same refusal path took one more problem in 0.2.1 (#914). ProcessGrill used
to run an image app's `command` on the host, or `sleep 86400` for an app with
no command, which made an app look healthy while its image never ran. Now an
image needs a container runtime, and `create` says so before it checks any
binary:

```rust
fn spec_problem(spec: &OciSpec) -> Option<super::LaunchProblem> {
    use super::LaunchProblem;
    if !spec.host_process && spec.root.path != super::oci::HOST_ROOT {
        return Some(LaunchProblem::NeedsContainerRuntime(spec.root.path.clone()));
    }
    spec.process
        .args
        .is_empty()
        .then_some(LaunchProblem::NoCommand)
}
```

`host_process` is set for an `exec` or `script` app, and for an init container
of one that names no image of its own: that init inherits the app's root,
`HOST_ROOT`, and runs on the host like its app. Anything else is a container.
The init used to be the exception, recorded with `host_process = false` and let
through only by the `HOST_ROOT` check. The process runtime didn't mind, but the
mixed runtime routes by `host_process` alone, so it sent the init to runc, and a
Bun restarted from `--runtime process` to `mixed` while one was running couldn't
adopt it (#935). Now `generate_init_oci_spec` sets the flag from the app's:
`app.host_process && init.image.is_none()`, so the durable owner record says
what the launch really is. The `HOST_ROOT` check stays as a second line. The last expression uses `bool::then_some`, which turns `true`
into `Some(LaunchProblem::NoCommand)` and `false` into `None`, so a spec with
something to run has no problem. Both new variants ride the `LaunchRefused`
path above: the deploy fails at once with `needs a container runtime to run
image nginx:1.27, and this node's runtime is process`, and the instance shows
`failed` with that reason in `relish status` and `relish wtf`. In a cluster the
scheduler keeps image apps off such nodes in the first place (see "Finding
Friends").

### The same report, for `relish exec`

`relish exec` runs its command through the workload's owner too: the owner
starts a helper, the helper's gate `exec`s the command, and the helper
answers with the output and the exit code. Until 0.4.0 that answer threw the
gate's report away. A missing command came back as the gate's own exit `1`,
with `Error: No such file or directory (os error 2)` in the output, and
nobody could tell it from a command that ran and exited `1` (#2830). An
agent reading `relish exec -o json` got `ok: true`, which is wrong: the
command never ran, so there's no answer of its own to report.

The helper's durable record already held the `gate` field, so the fix is
mostly plumbing. When the helper retires, it turns a failed gate into a
`StartFailure`:

```rust
pub fn start_failure(&self) -> Option<super::StartFailure> {
    match self {
        GateReport::Failed {
            errno: Some(errno), ..
        } => Some(super::StartFailure::from_errno(*errno)),
        GateReport::Failed {
            errno: None,
            reason,
        } => Some(super::StartFailure {
            errno: None,
            reason: reason.clone(),
        }),
        GateReport::Closed | GateReport::Unanswered => None,
    }
}
```

The first arm's `..` ignores the fields it doesn't name, and `*errno`
copies the `i32` out of the borrow: `self` is a reference, so the pattern
binds references to its fields. `StartFailure::from_errno` takes its
readable reason from `nix::errno::Errno::desc`, the same text `strerror`
gives in C, so ENOENT reads "No such file or directory" without the
`(os error 2)` that Rust's `io::Error` adds.

The failure travels as an optional field. The one-shot answer,
`ExecOutput`, gains `start_failure`, marked `#[serde(default,
skip_serializing_if = "Option::is_none")]`: a command that ran serialises
exactly as before, and a reader that's never heard of the field gets
`None`. The streaming session's last message is a new `not_started`
control message instead of `exit`, because a code there would be the
gate's, not the command's.

`relish` then does what a shell does. A command that isn't there exits
`127` with `relish: command not found in the instance: nosuchcmd`; one
that's there but can't be executed exits `126`; and under `-o json` either
is `ok: false`, with `error.code` `command_not_found` for the first and
`api` for the second (#2816). Chapter 19 says why a missing command got a
code of its own rather than sharing `not_found` with a missing instance. The tests start a real owner and ask it to run
`/nonexistent/program`, one-shot and streaming, and check for ENOENT, then a
file without its execute bit, for EACCES. A runc instance isn't covered:
its gate `exec`s `runc exec`, which is always there, and runc reports the
missing command as its own exit code.

One gap stayed open until 0.4.1, and it took a loaded Mac Studio to show
it: a missing program came back as exit `1` again, once, at load about 20
(#3074). The owner writes `activate` to the gate and then sets a five-second
read timeout on the channel, so that a gate stuck before its `exec` can't
hold the owner forever. If the owner is descheduled between those two
calls, the gate can read its activation, fail its `exec`, write its report
and exit first. On Linux that's harmless. On macOS, `setsockopt` refuses a
timeout on a socket whose peer has closed, with `EINVAL`, and the owner
took that error for a gate that never answered: `Unanswered`, which isn't
a start failure. A gate slower than the five seconds ended the same way.

In both cases the answer wasn't lost, only unread: the gate writes its
report before it exits, and its copy of the channel closes with it. So a
refused timeout now reads the channel at once, and an owner that gave up
waiting reads it again when it sees the gate's process exit. Both go
through `settle_gate_report`, which never blocks:

```rust
fn settle_gate_report(report: GateReport, channel: &UnixStream) -> GateReport {
    if report != GateReport::Unanswered {
        return report;
    }
    let mut bytes = Vec::new();
    let read = channel
        .set_nonblocking(true)
        .and_then(|()| channel.take(GATE_REPORT_LIMIT).read_to_end(&mut bytes));
    match read {
        Ok(_) => parse_gate_report(&bytes),
        Err(_) => GateReport::Unanswered,
    }
}
```

`channel` is a shared reference, yet `take` and `read_to_end` read from it.
That works because the standard library implements `Read` for
`&UnixStream` as well as for `UnixStream`: reading a socket changes the
kernel's state, not the Rust value, so a borrow is enough. Empty bytes
mean the gate handed over to its command, and a report means it couldn't.
A channel something still holds open gives `WouldBlock` and stays
`Unanswered`. The gate also writes its report in one `write` now, so an
owner that stops waiting mid-report never reads half of it. The unit tests
drive a socket pair, so the race is the same every run:
`a_gate_that_reported_and_exited_before_the_wait_is_still_heard` writes
the report and closes the gate's end before the owner waits, and failed
on the Mac before the fix.

### Sweeping up after a crash

An owner directory holds more than `owner.json`. Every `relish exec` gets an
`exec-*` directory with its helper's own record, lock and output. Every record
write goes through `atomic_write_mode`, which writes a `.reliaburger-*`
temporary and renames it over the old file. And a brand-new instance is staged
in a `.preparing-*` directory beside the others, then renamed into place. On a
good day each of these is gone a moment later. Pull the plug at the wrong
instant and it isn't. Nothing removed an `exec-*` directory whose owner died
before tidying it, a temporary that never got its rename, or a staging
directory that was never published, so they piled up until the instance was
forgotten ([#2363](https://github.com/reliaburger/reliaburger/issues/2363)).
Inventory already skipped them, so nothing went wrong. It was just untidy.

The hard part is knowing what's safe to delete, and the owner's state machine
already answers that. Once a launch is `Retiring`, `Retired` or `Cancelled`,
only the holder of its owner lock writes its record, and no new helper can
start under it. So
`process_owner::remove_leftovers` runs only on a finished launch, holding its
owner lock, and goes through the directory:

- Every `.reliaburger-*` file is a temporary nobody can still be writing, so it
  goes. This is the same `remove_abandoned_atomic_writes` that runc already
  calls on its bundles.
- Each `exec-*` directory is a helper, and a helper can outlive its parent. A
  dead parent owner doesn't take its exec helpers with it, since they lead
  their own process groups. So a helper whose owner still holds its own lock,
  or whose recorded command still has a process group, keeps its directory.
  Any other is removed: one never started, finished or cancelled, one whose
  command has gone or whose boot has passed, and one whose parent crashed
  before writing its record.

`complete_retirement` calls it just before it publishes `Retired`, so
whichever process finishes the retirement, the owner itself or a Bun that
found it dead, also tidies, and whoever reads `Retired` finds the directory
tidy. Our first version tidied just after, and the integration test below
caught Bun reading `Retired` before the owner had finished. A failure is only
logged: the launch retires either way. Bun also calls `ProcessGrill::remove_owner_leftovers` once
at startup, before recovery, which covers a launch that retired before the
crash, and removes any `.preparing-*` directory older than ten minutes whose
operation lock it can take. Publication renames a staging directory away, so a
staging name that's still there never granted anything permission to run.

The tests build each leftover by hand, the way a crash leaves it, and check
that a sweep removes it. They also check that a live owner's lock, a prepared
or running launch, or an exec helper with a running command keep every file.
One integration test, `retirement_and_startup_remove_what_a_crash_left_behind`,
does the whole thing with real owners: it starts a workload and an exec, adds
the leftovers, shows that a startup sweep leaves them alone while the launch
runs, kills the launch and watches retirement remove them, then adds them again
and lets a fresh runtime's startup sweep finish the job.

That test failed once in CI, with the crash's leftovers still in the
directory after the second sweep
([#3065](https://github.com/reliaburger/reliaburger/issues/3065)). We first
blamed the retirement, and changed both sweeps, `remove_leftovers` and
`remove_abandoned_atomic_writes`, to try every entry rather than stop at the
first one that failed. They keep the first error in an `Option` with
`get_or_insert`, which stores a value only when the `Option` is still `None`,
and return it at the end, so the failure is still logged. That's right on its
own, and a unit test makes one helper directory impossible to remove and checks
that twenty others still go. But the test still failed, about once in two
hundred runs on a loaded Mac.

Tracing every tidy and every skip showed the real cause, and it wasn't in
retirement at all. The owner tidied and published `Retired`, and the test,
which waits for `Stopped`, moved straight on to the power cut: it put the
leftovers back and ran a startup sweep. But the owner process was still
exiting, and an owner holds its owner lock until it exits. The sweep found the
lock busy and left the launch alone, as it's meant to: a busy lock means a
live owner, which tidies on its own retirement. Here it already had. A real
power cut doesn't have this gap, since it takes the owner with it. So the
product was right and the test raced its own owner. Now the test takes the
owner lock first, which waits for the owner to exit, and holds it through one
sweep to show that a busy owner keeps its leftovers. It then lets go and checks
that the next sweep removes them. The race the test hit by chance it now runs
every time.

Runc's intent records had the same temporaries, written by the same helper, so
`IntentClaim::retire` now removes them from the record's directory too.

## Batch scheduling

The allocator below explains the original finite-batch design. Public jobs now
use the common lifecycle: bounded finite groups contain count-one runs; repeated
work uses compact arrays and mixed profiles. Nodes acquire capacity per actual
attempt. The old internal callbacks remain covered for retained ownership
fixtures; they aren't public submission.

Submitting a batch can start a host process just as applying a job can. We check the caller's token role and app/namespace scope, the namespace's `deploy` grant, and `host-exec` for an explicit binary or script before registering or dispatching any job. Followers make the same check and forward the caller's credential, so the leader rechecks its current permission map. Using the cluster service token for that hop would turn a restricted user into a system principal.

We validate the complete job group through `Config::validate_against`, passing the committed namespace context. A missing runtime or conflicting `image`, `exec` and `script` fields fail before any registration. The authenticated internal runner uses the same preflight, so a service credential cannot bypass specification or lease validation.

Batch dispatch doesn't carry server-owned test-lease ownership. We refuse test namespaces, lease headers and test-owned image repositories through this route. Those jobs must use the lease-aware apply path, which records their ownership before runtime mutation. Our tests pin scope refusal, deploy and host-execution grants, and rejection of unowned test storage references.

The Meat scheduler's Filter→Score→Select→Commit pipeline evaluates every node for every placement. That's the right trade-off for long-running apps where quality of placement matters — you want the best node, not just any node. But for batch jobs (short-lived, many identical instances), you need throughput.

One hundred thousand jobs. One hundred nodes. Under one second.

The batch scheduler takes a different approach. Instead of evaluating each job individually, it groups jobs by resource profile (identical CPU/memory/GPU requirements) and bin-packs each group in bulk:

```rust
pub fn schedule_batch(
    jobs: &[BatchJob],
    nodes: &mut [NodeCapacity],
) -> BatchAllocation {
    // Group jobs by resource profile
    let mut profile_groups: BTreeMap<ResourceProfile, Vec<&BatchJob>> = BTreeMap::new();
    for job in jobs {
        let profile = ResourceProfile::from(&job.resources);
        profile_groups.entry(profile).or_default().push(job);
    }
    // ...
}
```

For each profile group, the scheduler sorts nodes by available capacity (most room first), then greedily assigns as many jobs as will fit on each node before moving to the next. The `jobs_that_fit` function divides available resources by the job's requirements — pure integer arithmetic, no I/O. The groups live in a `BTreeMap` rather than a `HashMap` for one reason: `HashMap` iteration order is random per process, and the groups are processed in order, so the same submission would produce a different assignment plan on every run. Ordered keys make the plan reproducible (a test in Chapter 12 pins it).

The complexity is O(nodes × profiles + total_jobs). If you have 100 nodes and all jobs are identical (1 profile), it's O(100 + 100,000) — essentially linear in the number of jobs. Even with 100 different profiles, it's O(10,000 + 100,000). The per-job pipeline would be O(100 × 100,000) — ten million evaluations.

Suppose the reports say a node has eight free CPUs. One batch requests all
eight, and a second batch arrives before the next report. Both fit the same
report. A lock in the leader process won't fix this across a leader change,
and the ordinary app scheduler has to respect the first batch too.

We therefore commit each batch's resource reservation before dispatch. Both
schedulers start with the worker reports, then add committed app placements
and batch reservations that those reports haven't represented yet. We match
evidence by node, namespace, execution name and ordinal. A report for ordinal
one can't discharge a reservation for ordinal zero. If the placement requests
500m but its exact report shows only 250m, we add the missing 250m before
planning more work. The cache retains this accounting when Rust clones it for
a tentative plan or changes a node's readiness. It also retains reservations
made earlier in the same pass. The resource quantities are requests, the same
quantities the ordinary scheduler uses.

The commit carries the Raft log position from the snapshot used to plan it.
The state machine compares that position with its previous applied entry
before changing either placements or batches. If another admission got there
first, the candidate is refused and the leader plans again. This is a
compare-and-swap operation: Rust's `Option<LogId>` represents either the exact
position we read or the absence of any applied entry. The entire placement
pass is one guarded transaction: an invalid later decision can't leave earlier
apps committed. The old unguarded placement request is refused.

Clustered admission requires a live report publisher, the current Raft term,
and an unexpired local receive deadline for each candidate. The watch snapshot
carries that term and each report's `tokio::time::Instant` deadline. `Instant`
measures elapsed time on this process, so a sender's future wall clock can't
keep an old report fresh. Checking the deadline at consumption also closes the
gap before the aggregator's next publication. These checks stay on the leader;
Raft application never depends on a replica's clock. Missing evidence doesn't
turn a cluster into an unlimited standalone node.

Nothing in production plans and registers a batch this way any more. Public
jobs are admitted as runs in the job store (Chapter 17), and the guarded
`BatchRegister` survives only to seed the retained ownership fixtures. A late
committed reservation still stays reserved, because timing out the caller
doesn't prove Raft refused the write. The ordinary scheduler bounds its
whole-pass proposal and replans from committed state on the next tick.

"Bounds" was a promise the code didn't keep until 0.3.4. The state machine
refused a pass of more than 4,096 decisions or 131,072 placements, and the
planner, `plan_pass` in `src/cluster/orchestrate.rs`, had no such cap: it
made one decision for every app whose placements changed. A zone failure that
moved 5,000 apps planned 5,000 decisions, the council refused them all, and
the next tick planned the same 5,000 from the same committed state, for ever
([#2366](https://github.com/reliaburger/reliaburger/issues/2366)). Both
numbers are now constants beside `SchedulingDecision` in `src/meat/types.rs`,
`MAX_PASS_DECISIONS` and `MAX_PASS_PLACEMENTS`, and both sides read them.
Before the planner plans an app that needs a decision, it checks that the
decision would still fit, and an app that wouldn't is deferred to the next
pass:

```rust
if decisions.len() >= crate::meat::types::MAX_PASS_DECISIONS
    || (!decisions.is_empty()
        && placements_in_pass.saturating_add(want)
            > crate::meat::types::MAX_PASS_PLACEMENTS)
{
    deferred += 1;
    // ... keep the app's recorded quota and shortfall reasons
    continue;
}
```

Checking before planning works because a decision never holds more than the
app's `want` placements, and it means a deferred app reserves nothing in the
pass's cache. `saturating_add` stops at `usize::MAX` instead of wrapping, so
even an absurd `want` can't make the sum look small. Apps go in name order and
the ones just committed converge, so the next pass starts where this one
stopped. One app can be too big to share a pass, a daemon set on more than
131,072 nodes, so the state machine now admits a pass of a single decision of
any size. The tests plan 5,000 one-replica apps and 140 daemon sets on 1,000
nodes, and check that each pass fits and that the passes after it finish the
job.

The fixtures taught us that "nobody else is writing" is never a safe
assumption. A leader's job loop commits entries of its own, a cron observation
on its first tick and again every minute. A fixture that read the position
and then wrote now and then lost that race and was refused with "admission
revision changed" ([#735](https://github.com/reliaburger/reliaburger/issues/735)).
The state machine was right. The fixture now replans on that refusal.

The scheduler didn't, and it was its own worst rival
([#2369](https://github.com/reliaburger/reliaburger/issues/2369)). A leader
tick reads the desired state, publishes the endpoint catalogue if a backend
changed, records any rollout that finished, and only then plans the pass, with
the position it read at the top. Its own two writes had moved the log, so in
every tick that published anything the pass was refused, and a rollout
publishes on most ticks. The fix has two parts. A tick that wrote reads the
state again before planning, so the pass is planned from where the log really
is, and a released rollout is in the state it plans from. And a pass refused
for a changed revision is planned again from a fresh read, at most three
times a tick (`MAX_PASS_PLANS`), because other writers are entitled to land
in between. The loop that does it is a Rust `loop` used as an expression:
`break (quota_blocked, unschedulable)` leaves it with a value, the way a
function returns one, and `continue 'tick` jumps to the next turn of the outer
loop, which carries the label `'tick:`, from inside the inner one. Go has
labelled `continue` too; C would need a `goto`. The test,
`a_pass_is_admitted_in_the_tick_that_also_publishes_the_catalogue`, starts a
one-node council whose first tick has a catalogue to publish and an app to
place, and checks the app is placed before the second tick could have done
it.

Durable retirement excludes a worker even while gossip and reports still call
it alive. The planner filters it, and Raft refuses a registration assigned to
it before changing counters, ownership history or reservations. A delayed
first dispatch also checks retirement against its live allocation. An already
owned exact retry retains its original attempt; this check adds no stop API.

A timeout tells us that we couldn't establish the outcome. It doesn't tell us
that the process exited. An unknown dispatch or runtime outcome therefore
keeps its durable reservation and remains nonterminal, including after leader
handover. Dropping a watcher or exhausting dispatch retries doesn't release
capacity either. A callback needs exit evidence for the exact execution before
it can make the job terminal. Only a positively observed exit or explicit
fenced retirement releases the reservation.
Our regression tests submit through two independent API processes with one
shared council, keep reports behind committed app placements, and lose a
runner beyond the observation deadline. Each case checks the public outcome
and the replicated state.

The `BatchTracker` handled the async side until 0.2.0, which replaced it with task arrays and the common job lifecycle (Chapter 12, "One budget, two schedulers"). Submission returns immediately with a `BatchId`. The tracker records which jobs went to which nodes and updates their status as completion reports arrive via the reporting tree. You can poll `summary(batch_id)` to see how many are done:

Each job name must be unique within its batch, including jobs in different namespaces. Submission builds a map keyed by that label before assigning execution identities. If you submit two jobs called `migration`, a map can keep only one of them while the tracker still expects two outcomes. We reject that batch before scheduling or dispatching anything. A regression test submits duplicate names both within one namespace and across two namespaces.

Suppose yesterday's batch had a job called `migration`, and today's batch uses the same name. Yesterday's stopped process still appears in status, but it says nothing about today's outcome. We give each submitted job a fresh opaque random runtime name, persist that execution name with its batch record, and dispatch and poll using it. Submitted names remain useful labels. The submit response's `executions` map gives you the runtime name to use for logs or status queries. A leader restart reads the same identities from Raft; it doesn't invent replacements.

The worker also records that the execution belongs to a batch. A delayed dispatch with the same execution name, specification and logical label reuses that attempt and its result, even after successful completion or a worker restart. Changing either the specification or label for an existing execution is a conflict. We don't infer ownership from a name prefix, and a public manifest can't set the internal ownership marker or take over that execution through a job rerun.

Batch jobs run once. A `schedule` belongs in ordinary apply, and `run_before`
requires an app in the same apply. We refuse both fields on batch submission
before registering ownership instead of accepting work that this worker skips.
Automatic retries remain part of that one execution: the retry counter advances,
and the checkpoint clears the previous exit before a new attempt starts. A
nonzero exit during retry backoff doesn't finish the batch. The replay regression
blocks the second attempt after the first failed, then confirms that the final
exit zero survives recovery without another launch.

A runtime status read can notice an exit before the agent checkpoints it. Owned
batch status waits for that durable, current-attempt observation before exposing
completion, so a callback cannot get ahead of recovery evidence. Process exit
and object retirement are separate: an OCI container object can remain after
its process exited. A confirmed current exit completes the execution; moving
its record into compact retired proof still requires positive runtime/resource
absence. Recovery cannot treat a retained stopped OCI object as absent:
its full owned record stays until inspection positively establishes absence.
These retained objects therefore consume more of the finite node inventory.
A stopped object without exit evidence remains unknown.

Before returning 202, the agent preflights the complete dispatched group and
publishes its ownership in one atomic checkpoint. Preflight shares the
supervisor's full job admission gate: host execution and script policy,
unsupported resource limits and instance identity checks all happen before
publication. One invalid member leaves the entire group unadmitted, so a
corrected request can still run the healthy job. Each worker receives the
exact prepared generation. Checkpoint IO runs off the async runtime with a
bounded wait; a failed or uncertain publication returns 503 and keeps the
identities fenced. Removing a filesystem obstruction doesn't authorise an
extra launch on retry. An uncertain original attempt remains visibly unknown.
A lost HTTP acknowledgement is different: publication may already be in flight,
and the original owned attempt may subsequently run. The 503 makes that
uncertainty explicit; identical dispatch retries still refer to the same attempt.
Only new ownership metadata queries use an overall five-second deadline,
including queueing and all alias-resolution phases; timing out those read-only
queries admits no work.

Following a selected batch execution also checks its live committed allocation
under that same metadata deadline, after the original logical Scope and Logs
grants. SSE and WebSocket streams contact that worker using the existing
trusted service transport. An ordinary app placement with the same label gives
no routing authority. A missing, unadvertised or pruned allocation returns an
explicit refusal before opening the stream; retained replay ownership alone
cannot identify a worker. A logical batch follow needs an explicit instance.
Stored log queries retain their logical labels after progress pruning, and a
worker's local capture can still be selected directly. Both SSE and WebSocket
honour local=true by bypassing cluster fan-out, so a same-label remote app
cannot replace the selected local execution.

The council keeps a compact ownership index after it prunes a terminal batch's
progress record. The index binds each namespace and execution name to its batch
and logical label, together with a digest of the original specification. A new
runner must match that digest and its live committed allocation before creating
anything. The retained index alone cannot authorise a first launch after
progress pruning. An app write cannot acquire an indexed identity, even on a
worker that never ran that batch. Registration and app writes enforce the same
rule atomically in Raft, so their ordering decides ownership. The index has
a 131,072-entry limit and an independent 32 MiB encoded-byte limit. When full, it
refuses new batches before dispatch;
existing attempts can still record outcomes. We keep the replay fences rather
than pruning names into availability again. Eventually, repeated admissions
fill that finite history. Further admissions then require a fresh cluster. The
100,000-job example above describes allocation complexity across enough nodes;
it does not promise unlimited retained execution history.

Retiring a batch execution moves its replay proof into a compact inventory in
the same atomic checkpoint. Active records keep their complete specifications;
retired proofs retain the batch, label, specification digest, generation and
original exit evidence without keeping the full specification. Unknown exit
remains unknown after retirement. A delayed service request
still refers to that original attempt after retirement and recovery; it cannot
turn a removed runtime into permission to launch again. The checkpoint has a
16 MiB limit, so admission checks the whole proposed inventory before writing
and leaves room for active attempts to record their outcomes. When retained
history fills that space, new admission fails clearly. Existing executions
remain usable, and their durable fences remain intact.

Checking the whole inventory isn't free, though. Every commit validates and
serialises all of it, and validation re-hashes each batch record's
specification against its digest. Our first version did that three times to
admit one execution: the dispatch's preflight, the commit's own preflight, and
the publication itself. Every later commit (the launch, the exit, the absence
proof) did it once more. The capacity test fills the checkpoint close to its
16 MiB limit, and in a debug build one pass took over a second and a half on a
hosted macOS runner. The admission turn grew past four seconds, and a
publication eventually missed its two-second bound. The agent did exactly what
it should with an uncertain write: it kept the fence and refused further work
until a restart. So the execution never reported, and the test timed out
waiting for it (#592).

The fix is to stop repeating work. Preflight now returns an
`EncodedInventory`, the validated inventory together with its bytes, and
admission publishes those bytes rather than encoding them again. Validation
also takes the records already in `recorded_jobs`. Every one of them has
passed validation, so a record whose namespace, label, specification and
digest are unchanged skips the hash. A changed spec or label under the same
identity is checked again. A commit now costs one serialisation, not up to
three validations and serialisations. A regression counts the encodings an
admission makes: it saw three before the change and sees one now.

Recovery requires an explicit ownership field in every active job record:
ordinary jobs encode `null`, and batch jobs encode their owner. Omitting the
field is invalid rather than silently turning a batch execution into an
ordinary job and losing its replay fence or scoped label.

Completion callbacks carry execution names too. A report for an earlier run cannot complete a later run just because you reused a label. Our regression holds the new deploy's acknowledgement while the agent reports a successful old `migration`: the new batch must remain pending. Different batches can therefore run jobs with the same submitted name without replacing one another's runtime.

You still want a token scoped to `migration` to see those runs. The internal
dispatch includes a map from every execution name to its original label and
namespace. We check the complete map at the service-authenticated boundary,
then pass it through a typed agent command. The public configuration can't
provide aliases. The worker records the label before launching the runtime,
and checkpoint recovery validates it before adopting that execution.

The supervisor keeps the opaque execution name for runtime ownership. Status
presents the logical label and keeps the existing instance ID for identifying
the actual run. Raw log authorisation resolves that ID using the runner's
durable job record, so it also works on a worker without the leader's batch
tracker. Forwarded log rows use the logical label with the same namespace and
opaque instance ID. You can therefore query all `migration` logs within your
scope, or select one execution without accidentally authorising another job.

```rust
pub struct BatchSummary {
    pub batch_id: u64,
    pub total: usize,
    pub pending: usize,
    pub completed: usize,
    pub failed: usize,
    pub unschedulable: usize,
    pub done: bool,
    pub elapsed_secs: u64,
}
```

(The `unschedulable` count arrived later, in Chapter 12's durability work — jobs the scheduler couldn't place used to be silently omitted from the batch; now they're part of its story.)

The 100K-in-<1s benchmark runs as a unit test on every build. If someone introduces a regression that makes scheduling slower, the test fails immediately.

## Build jobs

The final piece of the infrastructure puzzle: building images inside the cluster. No more pushing from your laptop to a remote registry, then pulling from the registry to the cluster. Build where the images will run.

### A complete example

Say you have a Python API. The source tree looks like this:

```
my-api/
  Dockerfile
  requirements.txt
  app.py
  tests/
    test_app.py
```

The Dockerfile is standard:

```dockerfile
FROM python:3.12-slim
WORKDIR /app
COPY requirements.txt .
RUN pip install --no-cache-dir -r requirements.txt
COPY app.py .
EXPOSE 8080
CMD ["python", "app.py"]
```

To build this inside the cluster and push it to Pickle, you write a build config:

```toml
[build.my-api]
context = "./my-api"
dockerfile = "Dockerfile"
destination = "pickle://production/my-api:v1.2.3"
namespace = "production"
platform = ["linux/amd64", "linux/arm64"]
```

That's it. `context` is the directory containing your source. Everything inside it gets sent to the builder. `dockerfile` defaults to `"Dockerfile"` if you leave it out. `destination` uses the `pickle://` protocol, which means "push to the local Pickle registry on this cluster". `platform` defaults to both amd64 and arm64, so the image works on mixed-architecture clusters. The destination's first path segment, `production`, is the namespace the image lives in, and it has to match the build's `namespace` (more on that below).

You can pass build arguments too:

```toml
[build.my-api.args]
PIP_INDEX_URL = "https://internal-pypi.corp.example.com/simple"
APP_VERSION = "1.2.3"
```

These become `--build-arg` flags, which your Dockerfile picks up with `ARG`:

```dockerfile
ARG PIP_INDEX_URL
ARG APP_VERSION
RUN pip install --index-url ${PIP_INDEX_URL} -r requirements.txt
```

Once the build completes, deploy the image like any other app:

```toml
[app.my-api]
image = "production/my-api:v1.2.3"
namespace = "production"
port = 8080
replicas = 3

[app.my-api.health]
path = "/healthz"
```

Pickle resolves `production/my-api:v1.2.3` locally — no Docker Hub round-trip. The scheduler pulls the image from whichever Pickle node has it cached (or replicates it if needed).

The `pickle://` protocol is enforced at config validation time — you can't accidentally push to Docker Hub or a remote registry from a build job.

### Choosing a builder

We need something that can build OCI images from Dockerfiles without a Docker daemon. We looked at six options:

**kaniko** (Google) was the obvious choice two years ago. Every Kubernetes CI tutorial recommended it. Then Google archived it in mid-2025. The repo is frozen, no more releases, no security patches. If you're still using it, you're running on borrowed time.

**BuildKit** (Docker/Moby) is the most powerful option. It parallelises layer builds, supports build secrets, SSH forwarding, multi-platform builds. But it's a client-server architecture: you run `buildkitd` as a daemon and talk to it via `buildctl`. For in-cluster builds, you either manage buildkitd as a long-lived service (another stateful component to babysit) or use the "daemonless" wrapper where buildkitd starts, builds, and exits in a single container. Either way, more moving parts than we want.

**img** (Jessie Frazelle) was a thin wrapper around BuildKit for unprivileged builds. Abandoned in 2020. Superseded by BuildKit's own rootless mode.

**ko** (Google) is excellent if your workload is exclusively Go. It compiles Go binaries and assembles OCI images in pure userspace. But it doesn't process Dockerfiles. Not general-purpose.

**Cloud Native Buildpacks** auto-detect your language and build without a Dockerfile. Different paradigm entirely. Good for PaaS-style "push your code" workflows, but we want Dockerfile support.

**buildah** (Red Hat/Podman ecosystem) is a single binary that runs, builds, and exits. No daemon. No background process. No client-server split. `buildah bud` builds from a Dockerfile, `buildah push` pushes to any OCI-compliant registry. With `--storage-driver vfs`, it works in a completely unprivileged container — no FUSE, no special kernel modules. VFS is slower than overlayfs (it copies instead of overlaying), but for a build job that completes and exits, speed matters less than simplicity.

Can you see where this is going? We went with buildah.

### The full flow

Here's what happens, step by step, when you submit a build job.

**1. The CLI tars the build context and uploads it to Pickle.** The context directory (containing your Dockerfile, source, requirements.txt, etc.) is packed into a tar archive, hashed, and uploaded to Pickle's blob store as a regular blob. This is the key insight: Pickle is already a content-addressed blob store that every node in the cluster can talk to. We don't need a shared filesystem or a separate file transfer mechanism.

```rust
pub fn tar_context(context_dir: &Path) -> Result<Vec<u8>, BuildError> {
    let mut archive = Vec::new();
    let mut tar = tar::Builder::new(&mut archive);
    tar.append_dir_all(".", context_dir)?;
    tar.finish()?;
    Ok(archive)
}
```

The digest of the tar becomes the context's identity. If two builds use the same context, the blob is already there — no re-upload needed.

**2. The CLI submits a build job with the context digest.** The leader schedules it to a node like any other job. The build node doesn't need access to your local filesystem. It just needs to reach Pickle, which it already does.

**3. The build node downloads the context blob from Pickle.** It fetches the tar from Pickle's OCI blob endpoint (`GET /v2/_buildcontext/blobs/sha256:...`), extracts it to a temp directory, and now has everything buildah needs.

**4. Buildah builds the image.** The build node runs buildah as a subprocess:

```
buildah bud --storage-driver vfs -f Dockerfile \
  --platform linux/amd64,linux/arm64 \
  --manifest localhost:9117/production/my-api:v1.2.3 .
```

`--storage-driver vfs` tells buildah to use plain file copies instead of overlayfs. No kernel modules, no FUSE, no privileged access. Slower than overlay, but works anywhere without special permissions. Buildah reads the Dockerfile, pulls base images (e.g. `python:3.12-slim` from Docker Hub), runs each instruction, and produces an OCI image. With `--platform linux/amd64,linux/arm64`, it builds for both architectures and creates a manifest list (OCI index) so the image works on mixed clusters.

**5. Buildah pushes the image back to Pickle.**

```
buildah push --storage-driver vfs --tls-verify=false \
  localhost:9117/my-api:v1.2.3 docker://localhost:9117/my-api:v1.2.3
```

Pickle's OCI Distribution API lives on the same port as the Bun agent (9117). Buildah speaks the standard Docker registry protocol: it uploads layer blobs via `POST /v2/{name}/blobs/uploads/`, then pushes the manifest via `PUT /v2/{name}/manifests/{tag}`. For multi-platform builds, it pushes each per-architecture manifest first, then the manifest list. Pickle already handles both.

`--tls-verify=false` because Pickle runs on localhost. No point doing TLS to yourself.

(That's how the first version worked. Once Pickle required a bearer token for writes, which `buildah push` can't send, the runner switched to exporting an OCI layout and uploading it itself; chapter 5 tells that story, and `relish build` stopped printing a push line nobody ran.)

**6. The image is ready.** `relish images` shows it. Other nodes pull it via Pickle's replication protocol. When you deploy with `image = "my-api:v1.2.3"`, the scheduler sees which nodes already have the layers cached (image locality scoring from Phase 2) and prefers them.

The entire flow uses two existing pieces of infrastructure: Pickle for blob storage and transfer, buildah for Dockerfile execution. No new daemons, no shared filesystems, no scp.

### Dependencies

Buildah is the only external dependency for build jobs. It's not bundled into the Bun binary — it's installed on the host, like runc.

On Ubuntu/Debian:
```
apt-get install -y buildah
```

On Fedora/RHEL:
```
dnf install -y buildah
```

The `relish dev create` command installs it automatically when provisioning Lima VMs. If you're setting up a production cluster manually, add it to your node image alongside runc.

### Namespace-scoped pushes

If the image name contains a slash (`pickle://production/myapp:v1`), the prefix is the namespace the image lives in. A build in namespace "staging" can't push to `production/myapp`.

What about a build in "staging" whose destination has no prefix at all, `pickle://myapp:v1`? For a long time it was simply accepted. The check only looked at destinations that had a slash, so the build pushed to the bare `myapp` repository, which belongs to no namespace and which every namespace can pull. A doc comment even claimed the field "restricts push to namespace-scoped repositories". It didn't (#1066).

We had two ways to close it. We could quietly rewrite the destination to `pickle://staging/myapp:v1`, or refuse the build. Rewriting is friendlier for about a minute, until someone deploys `image = "myapp:v1"` because that's what the config said, and gets yesterday's image or none. The registry chapter had already been through the same argument: guessing a namespace for a bare name is how scoped tokens end up with more than they were given. So a namespaced build is refused unless its destination is in its own namespace, and the error names the fix:

```rust
let reason = match crate::pickle::registry_auth::repository_namespace(&destination.name) {
    Some((dest_namespace, _)) if dest_namespace == namespace => return Ok(()),
    Some((dest_namespace, _)) => format!(/* pushes to namespace {dest_namespace:?} */),
    None if destination.name.contains('/') => format!(/* not in any namespace */),
    None => format!(/* names no namespace; use pickle://{namespace}/{name}:{tag} */),
};
```

`match` with a guard (`if dest_namespace == namespace`) picks the first arm whose pattern fits *and* whose guard holds, so the happy path returns early and every other arm builds the reason for one way of being wrong. `repository_namespace` is the registry's own rule for placing a repository, the one a scoped `docker push` meets, so `cache/myapp` and `production//myapp` are refused here for the same reasons they're refused there.

The check lives in `config::build::check_destination_namespace`, and two places call it. `relish build` runs it as part of config validation, so you hear about it before your context uploads. `POST /v1/build` runs it again before anything else, with or without a council, because the API is where the trust decision is made: a raw `curl` never meets `relish`'s validation. A build with no `namespace` is still held only by its caller's token, so an unscoped admin can build a shared, bare-named image. Layer caching is deferred to Phase 12.

## Space invaders with live ammunition

Every appliance has a monitor, and every monitor shows the console dashboard from chapter 15a. Hidden behind its `7` key is a game: one invader for each app instance on the node, labelled with the instance's id. Shoot one and it pops. That's all it does, unless the cluster has turned on *kill mode*, and then shooting `web-0` kills `web-0`. It's a toy, and it's also the most honest demo of chaos engineering we have: put a cluster on a table at a meetup, hand someone the keyboard, and watch the services they shoot come back.

It's also a keyboard with no login attached to a cluster. Anyone who can reach the machine can press space. So the design starts from the question "who decides?", and the answer can't be "whoever is standing there".

### The switch lives in the council

Kill mode is one setting, `[appliance] console_chaos`, and it lives in the council, not in a node's `node.toml`. A switch in a node's own files is a switch for whoever has that node's disk. A switch in Raft is one only a cluster admin can flip, and every node agrees on it.

We didn't need a new Raft request for it. `DesiredState` already has a small key-value map, `config`, written with `RaftRequest::ConfigSet`. The setting is the key `appliance.console_chaos`, and `src/appliance/settings.rs` is the only code that names it:

```rust
pub fn from_council(config: &HashMap<String, String>) -> Self {
    Self {
        console_chaos: config.get(CONSOLE_CHAOS_KEY).map(String::as_str) == Some("true"),
    }
}
```

`config.get` returns an `Option<&String>`, and `.map(String::as_str)` turns it into an `Option<&str>` so it can be compared with `Some("true")`. A missing key, `"yes"`, `"TRUE"` or anything else reads as off. Off is the answer for every case we didn't think of. Since no new request or state format went in, there's no compatibility bump either.

`relish os settings --set FILE` reads an `[appliance]` section and posts it to `POST /v1/os/settings`. That route takes an unscoped cluster admin, as an OS rollout does; a follower passes it to the leader with the caller's own credential, and the leader audits it as `os.settings_set`. The struct has `#[serde(deny_unknown_fields)]`, so `console_choas = true` is an error, not a silent no.

### One request, one shape

The console reads the API as `__console`, a read-only principal (chapter 15a). Kill mode doesn't give it a new token or a new role. Instead, the fault route makes one exception, for one request at a time:

```rust
let mut auth = auth;
if let Some(axum::Extension(context)) = auth.as_mut()
    && crate::sesame::auth::is_console(context)
{
    if let Err(response) = admit_console_kill(&state, directory.as_deref(), &request).await {
        return response;
    }
    *context = crate::sesame::auth::console_kill_context();
}
```

`if let ... && ...` is a *let chain* (Rust 2024): the pattern has to match and the condition has to hold, and `context` is in scope for both. `auth.as_mut()` turns the `Option<Extension<AuthContext>>` the handler was given into an `Option<&mut Extension<AuthContext>>`, so `*context = ...` replaces the context in the handler's own copy. Axum hands every handler its extensions by value, so the change can't outlive this request: the next one from the console arrives read-only, as before.

`admit_console_kill` refuses with 403 unless three things hold. The request must be exactly the one `relish fault kill --instance ID --node NODE` sends: a `Kill { count: 1 }` of a named instance, with no duration, no task index, `target_node` naming this node, and neither `include_leader` nor `override_safety`. That's `console_kill_refusal`, a plain function a unit test drives through every field. The instance must run on this node (more on that below). And the council must say `console_chaos = true`. A node with a Raft seat reads its own replica; a node without one asks the leader, with the service token and a five-second timeout; a standalone node has no council, so its answer is off. If the answer can't be had at all, the kill is refused: a setting we can't read is a setting that's off.

Once admitted, the console is a `Deployer` for the rest of the handler, which is the whole point. Nothing after the gate knows it's a game. The node's own `[testing]` policy must allow `inject_workload_faults`, Smoker's replica rail applies, and the fault, the event and the audit record all say `injected_by = __console`. `relish fault list` shows it next to the faults people made.

### The hole the review found

The rule says "an instance on this node", and the first version only checked the request's fields. But Smoker's routing decides for itself whether a target is an app or a job, from what runs (an app relabelled as a job would step around the replica rail, #704), and a job's `--instance` is a task index. So a console request naming a job and `--instance 0` passed the shape check and would have killed task 0's attempt on this node. It was still one kill on this node, under every rail, but it wasn't the request the setting promised.

The fix asks the node instead of trusting the request. Before admitting a kill, `admit_console_kill` asks the agent what runs here and refuses unless one instance has exactly that id, app and namespace. Instance ids look like `default__web-0`, with the namespace and a `__` in them, so one never parses as a task index, and the job path is closed as a side effect. The test for it is in the table of widening attempts: beside a counted kill, another node, a node fault, a lasting fault and both overrides, a job's task by index, an instance that doesn't run here, another app's instance and another namespace must each come back 403 with kill mode on.

### A kill that hasn't landed yet

The second review found a race that was never the console's alone. Smoker answers a kill once the signal is sent. The instance is dead a moment later, but the agent only notices when its sweep next looks, and until then the instance reads `running`. The replica rail counted running instances and active pauses; a kill was instantaneous, so it never stayed on the fault list. Kill `web-0` of a two-replica app, kill `web-1` within the second, and the rail saw two running replicas and nothing faulted, and let the second kill through. No replicas left. The CLI could do it too; a space bar only made it easy.

So a kill now stays on its node's fault list for `KILL_SETTLE`, ten seconds, and the rail counts what's on the list:

```rust
pub fn replicas_out_of_service(fault_type: &FaultType) -> u32 {
    match fault_type {
        FaultType::Pause => 1,
        FaultType::Kill { count: 0 } => KILL_ALL_REPLICAS,
        FaultType::Kill { count } => *count,
        FaultType::Delay { .. }
        | FaultType::Drop { .. }
        | FaultType::DnsNxdomain
        // ... every other variant, by name ...
        | FaultType::NodePressure { .. } => 0,
    }
}
```

Match arms are tried in order, so `Kill { count: 0 }` (every replica) is caught before the general `Kill { count }` binds the count. The first version ended in `_ => 0`, and a review of #2353 caught what that costs. `_` matches anything, including a variant nobody has written yet, so a future fault that does take replicas out of service, a "restart" say, would have compiled and quietly counted zero, and the rail would have let it take the last replica. With every variant named and no `_`, Rust's exhaustiveness check turns that into a compile error in this function: whoever adds a fault type has to decide here what it costs. `{ .. }` matches a variant whatever its fields hold, and `|` joins patterns that share an arm. `KILL_ALL_REPLICAS` is `u16::MAX`: more replicas than any service has, but small enough that adding a few never overflows the `u32` the rail sums in (`fold(0, u32::saturating_add)` makes sure of that anyway). The same function serves the node's own registry and the cluster-wide evidence a routed kill is judged by, which reads each node's fault list over HTTP. A replica that restarts within the ten seconds counts as gone a little longer than it is, which only makes the rail stricter. The `relish fault list` line a kill leaves for those ten seconds is the visible side of it.

It wasn't visible enough. Checking the gym's `killed-instance` scenario, we killed one replica of a two-replica app, killed another a few seconds later, and got "replica minimum: gym-api has 2 replicas, only 0 would survive" while `relish apps` showed both replicas running. The rail was right: the first replica had restarted, but its kill still had six seconds to settle. The refusal just didn't say so, and a refusal that looks wrong teaches people (and agents) to distrust the rail. So the violation now carries the kills it counted (#2833):

```rust
pub struct SettlingKill {
    pub fault_id: u64,
    pub node: Option<String>,
    pub instance: Option<String>,
    /// The replicas it counts as out; `None` for a kill of every replica.
    pub replicas: Option<u32>,
    pub ago_secs: u64,
    pub settles_in_secs: u64,
}

impl SettlingKill {
    pub fn from_summary(fault: &FaultSummary) -> Option<Self> {
        let FaultType::Kill { count } = fault.kind else {
            return None;
        };
        let settles_in_secs = fault.remaining_secs.saturating_add(1);
        Some(SettlingKill {
            fault_id: fault.id,
            node: fault.node.clone(),
            instance: fault.target_instance.clone(),
            replicas: (count > 0).then_some(count),
            ago_secs: KILL_SETTLE.as_secs().saturating_sub(settles_in_secs),
            settles_in_secs,
        })
    }
}
```

The let-else keeps only a kill: `fault.kind` is the fault's `FaultType`, and anything that isn't a `Kill` falls into the `else` and returns `None`. `count` is a `u32`, which is `Copy`, so binding it out of `fault.kind` copies the number and leaves the borrowed summary alone. A pause isn't listed: a paused replica doesn't read as healthy, and its fault stays on the list for as long as it lasts, so nobody wonders why it counts.

Both the node's own registry and the cluster-wide evidence build these from the same `FaultSummary` a fault list shows, so they can't disagree. That summary's `remaining_secs` is rounded down, which means the true wait is up to a second longer; `settles_in_secs` adds the second, so "retry in 6s" never sends anyone back early. It can make the age a second short, which is the error we'd rather have.

The rail itself didn't change. `check_replica_minimum` copies `context.settling_kills` into the violation, and `Display` appends each kill and the longest wait: "fault 1 killed 1 replica on node-1 4s ago and counts 1 replica as out until it settles in 6s; retry in 6s". The API's 400 adds the same as fields, `code: "replica_minimum"`, the `settling` list and `retry_after_secs`, plus a `Retry-After` header, because a script shouldn't have to parse an English sentence to learn how long to wait. A refusal no kill contributed to gets no wait at all: telling someone to retry a kill of a single-replica app's last replica would be a lie.

What it doesn't name, for a kill of a count, is which instance went: the node picks those when it signals, and the fault records only what was asked for. A kill with `--instance` names it; a kill of `--count 1` says "1 replica on node-1", which is enough to find it in the fault list.

The game keeps a rule of its own as well: in kill mode it holds fire while a kill is out. That isn't the protection any more; the server is. It's about what the screen says. The console gives bun ten seconds, and the server's path can take longer (a leader read, the cluster-wide evidence, the signal), so a timeout doesn't mean the kill failed. Only a 4xx is a clear no, which brings the invader back. A timeout, a dropped connection or a 5xx is `KillAnswer::Unknown`: the game says so, and holds fire until the workload list shows the instance has left `running` or restarted (its restart count moved), or 30 seconds have passed, by which time the server's own window has closed too.

The stricter rail caught one of our own tools two weeks later. `relish gym run`'s `killed-instance` scenario kills a two-replica app three times, three seconds apart, waiting between kills until both replicas run again. Both did, within a few seconds, and the second kill was still refused: "gym-api has 2 replicas, only 0 would survive". The first kill was still on the list, so the rail counted one replica out and the second kill as taking the other. The rail was right by its own rule, and the gym had simply been written before the rule existed. Its gap between kills now outlasts `KILL_SETTLE`, and a test pins the one to the other, so a longer settle can't quietly bring the refusal back.

### A fault's type as data

At first the cluster-wide evidence recovered each fault's type from its displayed form. The fault list a node returns, `FaultSummary`, had only `fault_type: String`, the text `relish fault list` prints, so the rail parsed `"pause"`, `"kill 2"` and `"kill (all)"` back into a `FaultType`, and `relish wtf` read the first word of the same text to decide what a fault could explain, and the words after `from` to find a delay's caller. It worked, and it was a trap. That text is for people, and whoever next makes it friendlier (`"SIGKILL x2"`, say) would have turned every peer's kill into "not a kill" without a single test going red, because the parser returned zero for text it didn't know. A safety rail that a copy edit can weaken isn't a rail (#2353).

So the fault list carries the type as data too:

```rust
pub struct FaultSummary {
    pub id: u64,
    /// The fault's type as text, for people. Code reads `kind`.
    pub fault_type: String,
    /// The fault's type as data.
    pub kind: FaultType,
    // ...
}
```

`kind` is the same `FaultType` the request and the node's `FaultRule` hold, filled in by `From<&FaultRule>` beside the text, so the two can't describe different faults. `FaultType` is `#[serde(tag = "type")]`, *internally tagged*: the variant's name goes in a `"type"` field next to its own fields, so a kill of two crosses the wire as `{"type": "Kill", "count": 2}` and a delay from `web` as `{"type": "Delay", "delay_ns": 300000000, "jitter_ns": 0, "source_app": "web"}`. The rail now reads `replicas_out_of_service(&fault.kind)`, `SettlingKill::from_summary` matches on `fault.kind`, and `relish wtf` takes the caller from `kind.source_app()`, the explanation table from a `match` on `kind`, and the amounts in its sentences ("delayed 300 ms") from the variant's fields. The parser is gone.

An earlier draft of this change added a smaller enum, `FaultKind`: `FaultType` with its parameters stripped except a kill's count, which is all the rail needs. It left `wtf` parsing the caller and the amounts out of the text, so we carry the whole `FaultType`. Nothing in it is private: everything it holds is already in the display text.

The tests that keep it honest build fault lists whose text lies. A kill shown as `"SIGKILL x1 (settling)"`, a pause shown as `"frozen"`, an NXDOMAIN shown as `"pause"` and a resume shown as `"kill 5"`: the rail must count exactly the kill and the pause, and refuse a second quick kill of a two-replica app on evidence from another node whose kill reads `"terminated one replica"`. A delay from `web` shown as `"slowdown of three tenths of a second"` must still read "calls from web to api are delayed 300 ms" in `wtf`. Each was red against the parser.

`kind` has no `#[serde(default)]`, so a list from a node that doesn't send it fails to decode instead of reading as "nothing out of service". That's a wire change, and it rides the 0.4.0 train's compatibility bump (64/80): an older node is refused at the door rather than half understood.

## Lessons learned

Every chapter is supposed to end with what was tricky, what clicked, and what we'd do differently. This chapter had more of those moments than most.

**Safety rails must be non-overridable.** We initially considered making all
four rails overridable with `--force`. Then we thought about what happens when
someone runs
`relish fault kill web --count 0 --override-safety --acknowledge` at 3am and
takes down every replica of the payments service. Quorum protection and
replica minimum are now hard limits. No flag, no escape hatch, no "but I
really need to". If you want to test total failure, use the in-memory test
harness where there's nothing real to break.

**`#[repr(C)]` alignment is invisible until it isn't.** We wrote the BPF map structs, ran the size assertions, and three of them failed. The issue: a `u8` field followed by a `u64` field gets 7 bytes of implicit padding that the C compiler inserts for alignment. The Rust compiler does the same thing with `#[repr(C)]`, but if you don't add explicit `_pad` fields, the size assertion catches the mismatch. We reorganised the structs to pack small fields together (action + probability as two adjacent `u8`s, followed by `_pad: [u8; 6]`, then the `u64`s). The size assertion pattern — test it on every platform, catch it before any BPF code runs — saved us from a class of bugs that would have been hellish to debug at runtime.

**`BPF_MAP_TYPE_PERCPU_ARRAY` isn't universal.** Our first attempt used a per-CPU array for the PRNG state. It failed to create on the Lima test VM's kernel. We replaced it with `bpf_get_prandom_u32()`, a BPF helper available since Linux 4.1. Simpler, more portable, and equally suitable for probabilistic fault injection. The lesson: don't reach for the fancier BPF map type when a helper function does the same job.

**kaniko died while we were designing.** We spent time evaluating kaniko as the build backend. Then Google archived it. The software industry doesn't owe you backward compatibility. We switched to buildah — daemonless, rootless, actively maintained, and it speaks the same OCI registry protocol. The transition was painless because we'd already designed the build system around a clean subprocess interface: prepare args, spawn, done. If buildah dies too, we swap the binary. The lesson: minimise your coupling surface to external tools. Two subprocess calls and a standard protocol are better than a deep SDK integration.

**A chaos tool that lies is worse than no chaos tool.** This one took a while to land properly, because the bugs were all in the "close enough" category.

`fault partition` returned `Ok(())` and blocked nothing. `chaos heal` cleared the registry without reversing anything, so a SIGSTOPped workload stayed frozen and cgroup caps outlived their fault. `CpuStress` accepted a `--cores` argument, ignored it, and computed its quota as though the target had exactly one core — on a four-core node "80% stress" quietly meant "you now have 20% of one core", a 95% cut.

Take that last one seriously for a moment. Every individual piece works: the flag parses, the cgroup write succeeds, the workload really does slow down, the fault really does clear. Run the experiment and you get a plausible result. You just get it for a blast radius nobody chose, and you write down the number you asked for rather than the number you applied.

That's the specific danger of tooling whose entire purpose is producing evidence. A monitoring bug shows up as a gap in a graph. A chaos bug shows up as *confidence* — you tested it, it held, ship it. The failure is silent by construction, because the thing that would have told you is the thing that's broken.

So the quota now scales by the cores it's told to stress, and `None` means "as many cores as the workload actually has", derived from its own `cpu.max`:

```rust
pub fn baseline_cores(current_cpu_max: &str, host_cores: u32) -> u32 {
    let mut parts = current_cpu_max.split_whitespace();
    let (Some(quota), Some(period)) = (parts.next(), parts.next()) else {
        return 1;
    };
    if quota == "max" {
        return host_cores.max(1);
    }
    match (quota.parse::<u64>(), period.parse::<u64>()) {
        (Ok(quota), Ok(period)) if period > 0 => ((quota / period) as u32).max(1),
        _ => 1,
    }
}
```

Note which way the fallback leans. An unparseable `cpu.max` gives one core, which *under*-reads the baseline and makes the fault harsher than asked. That's deliberate. Between "your experiment was slightly more brutal than you specified" and "your experiment was much gentler than you specified and passed", only one of them lets a real weakness through.

**Pickle is a better transport than you'd think.** The build context upload problem seemed like it needed a file transfer mechanism — scp, NFS, a custom sync protocol. Then we realised we already had a content-addressed blob store that every node in the cluster can talk to. Tar the context, upload it as a blob, let the build node download it. No shared filesystems, no new infrastructure. Sometimes the best solution is the one you've already built for a different purpose.

## Tests

A chaos tool poses an awkward testing question: how do you test something whose job is to break things, without breaking your test runner? The answer runs right through this chapter's design. The *logic* — safety rails, the registry, scheduling — is pure and tested in-memory, so it runs anywhere. The *kernel enforcement* — eBPF actually dropping a `connect()` — is gated behind the same eBPF machinery as Chapter 3.

### Unit tests — the logic

The tests in `src/smoker/` cover the parts that must never be wrong:

- **Safety rails** — one test per `SafetyViolation` variant, plus the evaluation-order test (quorum reported before leader when both trip). These are the tests that let us promise quorum protection can't be bypassed.
- **The registry** — expiry via the min-heap, and the property that a `bun` restart leaves it empty.
- **`#[repr(C)]` size assertions** — `connect_fault_key_size` and friends, which run on *every* platform and catch a padding mistake before any BPF code loads.
- **Routing and convergence** — `smoker::routing` proves a fault on every caller reaches every node and a `--from` fault only the nodes running its source; `smoker::network` proves a new source instance adds its key, a gone one removes it, and clearing the stronger of two faults on one key rewrites it for the weaker. The API's fake-cluster tests then drive the same routing over real HTTP between three routers, including `one_injection_on_three_nodes_is_one_fault_cleared_everywhere_by_its_id`, which lists a delay on three nodes as one fault and clears it from all three by its id, and `a_clear_with_no_target_clears_what_the_token_may_clear`, which runs `relish fault clear` with no target as a scoped and an unscoped token.

The batch scheduler and build pieces add their own: the 100K-jobs-in-under-a-second benchmark runs *as a unit test* (a regression that slows scheduling fails the build), and the build tests cover `pickle://` enforcement, namespace-scope rejection, and buildah argument construction.

### Integration tests — the scenarios, in memory

We used to keep eight in-memory scenario tests in `tests/chaos_smoker.rs`. We deleted them: they checked a mock's bookkeeping, not anything a real node did, which is exactly the false confidence the next section warns about. The rail and registry decisions are unit-tested in `src/smoker/`, and the scenarios themselves run for real through `relish test --chaos`.

The council's own unit tests cover cluster recovery from a partition: a five-node cluster split 3/2, and a single member cut off and healed, both over the in-memory Raft transport. They don't need eBPF, because what they're testing is the decision-making — "would this fault be allowed, and is it tracked correctly?" — not the kernel mechanism.

### Gated tests — the kernel actually dropping packets

Proving that an eBPF connect fault *really* returns `EPERM` needs a real kernel. Those tests ride along with Chapter 3's eBPF suite, behind both the `ebpf` feature and the env var:

```sh
RELIABURGER_EBPF_TESTS=1 cargo test --features ebpf --test ebpf
```

On a Mac, `relish dev test` runs them inside Lima. Process faults (signals) run on any Unix including macOS; resource faults (cgroups) are Linux-only and their config logic is unit-tested everywhere, returning `UnsupportedPlatform` off Linux.

For a long time the cgroup tests wrote to temporary files that only looked like cgroups, and nothing ever killed Bun with a fault active, which is how the leftovers in "A fault never outlives its Bun" went unseen. `make test-linux` now runs four agent tests against a real cgroup v2 subtree with a real process in it: a CPU and a memory fault each injected and expired, then a CPU cap and a pause each left behind by an agent that's dropped mid-fault (what a SIGKILL leaves), and lifted by the next agent's adoption. `owned_loader_clears_stale_fault_connect_entries` does the same for the pinned eBPF fault map, and checks that the egress policy in the same pins survives. The V02 soak's chaos rotation also gained `cpu` and `memory` faults on the frontend.

Killing Bun also frees its sockets. The registry recovery fixture waits for a
lease to expire before restarting the same node, so another parallel test could
take its API port during that interval. The shared allocator now checks a
`FileLock` for each candidate port, and the crash fixture retains a
`PortBlockReservation` across the outage. This Rust guard owns the lock files;
dropping it releases them. The TCP and UDP probes still close before Bun starts,
so the lease does not leave a fake network listener alive during the fault.
A regression starts a second test process, proves that it cannot claim an
overlapping block after the sockets close, then proves release on guard drop.

### Running them

```sh
cargo test --lib smoker meat::batch         # safety rails, registry, batch
relish test --chaos --yes                    # the guarded catalogue (real cluster)
cargo test --lib council::node                # partition recovery
relish dev test onion                         # eBPF fault enforcement (Lima)
```
