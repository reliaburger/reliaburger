//! Every finding `relish wtf` can report: its id, what it means, and the
//! thresholds that decide it.
//!
//! The thresholds are the constants [`super::diagnose`] compares against, so
//! `relish agent explain` reads the same number the check uses and the two
//! can't drift. Where the check is decided in the source is found at run time
//! by searching the embedded source for the id, not written down here.

use schemars::JsonSchema;
use serde::Serialize;

use crate::relish::council_view::VOTER_LAG_WARNING;
use crate::sesame::token::{ADMIN_TOKEN_AGE_WARNING, TOKEN_EXPIRY_WARNING};

/// `crashloop`: this many restarts inside [`CRASHLOOP_WINDOW_SECONDS`].
pub const CRASHLOOP_RESTARTS: usize = 3;
/// `sidecar-crash-loop`: a sidecar beside a running instance in backoff or
/// restarting after this many restarts (#1315). Its first restarts are
/// immediate or a second apart, so a few are a blip; this many mean it
/// keeps dying.
pub const SIDECAR_CRASH_LOOP_RESTARTS: u32 = 3;
/// `crashloop`: the window restarts are counted in.
pub const CRASHLOOP_WINDOW_SECONDS: u64 = 15 * 60;
/// `crashloop`: a deploy this recent is named as the likely cause.
pub const RECENT_DEPLOY_SECONDS: u64 = 30 * 60;
/// `deploy-stuck`: an operation still active after this long.
pub const STUCK_DEPLOY_SECONDS: u64 = 15 * 60;
/// `cert-expiring`: a certificate expiring within this, without healthy
/// automatic rotation.
pub const CERTIFICATE_WARNING_SECONDS: u64 = 14 * 24 * 60 * 60;
/// `disk-high`: a warning from this percentage full.
pub const DISK_WARNING_PERCENT: u64 = 85;
/// `disk-high`: critical from this percentage full.
pub const DISK_CRITICAL_PERCENT: u64 = 95;
/// `acme-expiring`: critical with this little left before an ACME
/// certificate expires.
pub const ACME_CRITICAL_SECONDS: u64 = 7 * 24 * 60 * 60;
/// `volume-home-unheard`, `volume-home-unreported` and
/// `volume-home-not-ready`: critical once the leader has seen the same problem
/// for this long (#3454, #3485). A node that starts says what labels it has,
/// reports and is ready within seconds, and a new leader hears from every node
/// as fast.
pub const VOLUME_HOME_WAIT_SECONDS: u64 = 60;
/// `volume-home-away`: how long a node that a rollout is restarting may be
/// away before it's critical, when the rollout doesn't say when it began
/// (#3485). When it does, the rollout's own limit for a node counts.
pub const VOLUME_HOME_RESTART_SECONDS: u64 = 10 * 60;
/// `backup-failing`: no council backup exported for this many intervals.
pub const BACKUP_STALE_INTERVALS: u64 = 3;
/// `cpu-throttling`: how far back the stored throttling counters are read:
/// a rate window plus the hold, so the oldest rate judged has its minutes.
pub const CPU_THROTTLING_WINDOW_SECONDS: u64 = crate::bun::diagnostics::CPU_THROTTLE_WINDOW_SECONDS;
/// `cpu-throttling`: the share is judged over this recent window, as
/// kubernetes-mixin's `CPUThrottlingHigh` judges `increase(...[5m])` (#2880).
/// Five minutes smooths a single slow request, and an episode that has
/// ended stops being reported within one window.
pub const CPU_THROTTLING_RATE_SECONDS: u64 = 300;
/// `cpu-throttling`: the share must have stayed over the warning at every
/// minute mark for this long, `CPUThrottlingHigh`'s `for: 15m` (#2880). A
/// burst that an autoscaler (60 s window plus cooldown) or the load itself
/// settles in a few minutes never reaches it; throttling that's simply how
/// the app runs does.
pub const CPU_THROTTLING_HOLD_SECONDS: u64 = 900;
/// `cpu-throttling`: a warning from this percent of periods throttled.
/// It's the default of the widely used `CPUThrottlingHigh` alert in
/// kubernetes-mixin: past it, a request that lands in a throttled period
/// waits for the next one (up to 100 ms), often enough to show in the
/// tail latency. There's no critical tier (#2880): an app can be healthy
/// while throttled, and when it isn't, its failing health checks or alerts
/// are their own findings.
pub const CPU_THROTTLING_WARNING_PERCENT: u64 = 25;
/// `cpu-throttling`: fewer periods than this in a rate window (ten seconds
/// of running at the 100 ms period) say too little to judge.
pub const CPU_THROTTLING_MIN_PERIODS: u64 = 100;

/// `latency-knee`: how far back the stored latency histograms are read,
/// the same twenty minutes as the throttling counters, one
/// `/v1/diagnostics` request for both.
pub const LATENCY_KNEE_WINDOW_SECONDS: u64 = crate::bun::diagnostics::CPU_THROTTLE_WINDOW_SECONDS;
/// `latency-knee`: the busiest rate band must hold this many whole
/// minutes. One slow minute at the peak is a blip (a garbage collection, a
/// cold cache); three is a load the app can't carry.
pub const LATENCY_KNEE_MIN_MINUTES: usize = 3;
/// `latency-knee`: p99 in the busiest band must be at least this many
/// times the quieter half's. A p99 estimated from buckets moves by up to a
/// bucket's width between minutes, and the default buckets grow by about
/// 2.5x each, so less than 3x can be one bucket's rounding.
pub const LATENCY_KNEE_RATIO: u64 = 3;
/// `latency-knee`: and at least this many times what load alone predicts.
/// If p99 doubled when the rate doubled, latency grows with load in a
/// straight line, a trend to plan capacity by; a knee is latency growing
/// much faster than the load that drives it.
pub const LATENCY_KNEE_LOAD_MULTIPLE: u64 = 2;
/// `latency-knee`: the busiest band's rate must be at least this percent
/// of the quieter half's. Below it the load hardly moved, and a slower
/// p99 has some other cause.
pub const LATENCY_KNEE_MIN_LOAD_PERCENT: u64 = 150;
/// `latency-knee`: p99 in the busiest band must reach this, in
/// milliseconds. Going from 2 ms to 20 ms is a knee no user feels; 100 ms
/// is about where people notice a wait. Histograms in seconds or
/// milliseconds (by their name's unit) are judged; others aren't.
pub const LATENCY_KNEE_FLOOR_MILLISECONDS: u64 = 100;
/// `latency-knee`: each side must hold this many requests. A p99 needs a
/// hundred observations to be more than the single slowest one.
pub const LATENCY_KNEE_MIN_REQUESTS: u64 = 100;

// The lookback must hold the oldest rate window the hold judges. A `const`
// assertion makes a mismatch a compile error, not a finding that can never
// fire.
const _: () = assert!(
    CPU_THROTTLING_RATE_SECONDS + CPU_THROTTLING_HOLD_SECONDS <= CPU_THROTTLING_WINDOW_SECONDS
);

/// How bad a finding is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    /// Needs action now: something is down or about to be.
    Critical,
    /// Needs attention, but doesn't prove an outage.
    Warning,
}

/// What a threshold's number counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Unit {
    /// A plain count.
    Count,
    /// Seconds.
    Seconds,
    /// Percent of capacity.
    Percent,
}

/// One number a check compares against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Threshold {
    /// The constant's name in the source, e.g. `CRASHLOOP_RESTARTS`.
    pub constant: &'static str,
    /// Its value.
    pub value: u64,
    /// What the value counts.
    pub unit: Unit,
    /// What the number decides, in one line.
    pub meaning: &'static str,
}

/// One kind of finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FindingKind {
    /// The id `wtf` reports, e.g. `crashloop`.
    pub id: &'static str,
    /// The severities it can be reported at.
    pub severities: &'static [Severity],
    /// What it means, in a sentence or two.
    pub meaning: &'static str,
    /// The numbers that decide it; empty when the check is a plain fact.
    pub thresholds: &'static [Threshold],
}

const CRITICAL: &[Severity] = &[Severity::Critical];
const WARNING: &[Severity] = &[Severity::Warning];

/// Every finding `wtf` reports, in the order its checks run.
pub const FINDINGS: &[FindingKind] = &[
    FindingKind {
        id: "unreachable-nodes",
        severities: CRITICAL,
        meaning: "a member node's Bun API didn't answer the authenticated requests wtf sends through the entry node",
        thresholds: &[],
    },
    FindingKind {
        id: "node-dead",
        severities: CRITICAL,
        meaning: "Mustard gossip marks the node dead or suspect: the cluster no longer counts it as alive. It names the apps it strands in `strands`, and their own findings name it as their `cause`",
        thresholds: &[],
    },
    FindingKind {
        id: "version-skew",
        severities: WARNING,
        meaning: "the nodes run different bun builds (version and commit, or the binary's SHA-256 when the commit is unknown)",
        thresholds: &[],
    },
    FindingKind {
        id: "os-update-failed",
        severities: WARNING,
        meaning: "an appliance couldn't update its OS during `relish os upgrade`; the rollout stops at that node until `relish os resume`",
        thresholds: &[],
    },
    FindingKind {
        id: "os-skew",
        severities: WARNING,
        meaning: "the appliances run different Reliaburger OS versions, as they do partway through a rollout",
        thresholds: &[],
    },
    FindingKind {
        id: "council-recovery-split",
        severities: CRITICAL,
        meaning: "two `relish council recover` runs landed on the same recovery epoch, so both councils fenced themselves and refuse writes",
        thresholds: &[],
    },
    FindingKind {
        id: "council-fence-unpersisted",
        severities: WARNING,
        meaning: "a node couldn't write its recovery fence to disk; restarting it before the write lands brings it back unfenced",
        thresholds: &[],
    },
    FindingKind {
        id: "council-fenced",
        severities: CRITICAL,
        meaning: "nodes belong to a council that `relish council recover` replaced; they serve no Raft and refuse writes until re-enrolled",
        thresholds: &[],
    },
    FindingKind {
        id: "council-epoch-split",
        severities: CRITICAL,
        meaning: "nodes serve different recovery epochs: there are two councils",
        thresholds: &[],
    },
    FindingKind {
        id: "council-voter-lagging",
        severities: WARNING,
        meaning: "a council voter answers but has applied fewer log entries than the others, as a voter with a full disk does",
        thresholds: &[Threshold {
            constant: "VOTER_LAG_WARNING",
            value: VOTER_LAG_WARNING,
            unit: Unit::Count,
            meaning: "applied log entries behind the furthest voter",
        }],
    },
    FindingKind {
        id: "council-retired-identities-nearly-full",
        severities: WARNING,
        meaning: "the council's list of permanently retired node identities is nearly at its limit, after which `relish decommission-node` is refused",
        thresholds: &[Threshold {
            constant: "RETIRED_IDENTITY_WARNING_PERCENT",
            value: crate::cluster::retirement::RETIRED_IDENTITY_WARNING_PERCENT as u64,
            unit: Unit::Percent,
            meaning: "of the 65,536 retired identities a cluster can hold",
        }],
    },
    FindingKind {
        id: "council-multiple-leaders",
        severities: CRITICAL,
        meaning: "more than one node reports itself, or is reported, as the council leader",
        thresholds: &[],
    },
    FindingKind {
        id: "no-leader",
        severities: CRITICAL,
        meaning: "the council has no elected leader, so the cluster can't commit changes",
        thresholds: &[],
    },
    FindingKind {
        id: "quorum-loss",
        severities: CRITICAL,
        meaning: "fewer council members answer than a majority (member_count / 2 + 1), so Raft can't commit",
        thresholds: &[],
    },
    FindingKind {
        id: "council-member-down",
        severities: WARNING,
        meaning: "a council member doesn't answer but quorum holds; the detail says how many more failures would lose it",
        thresholds: &[],
    },
    FindingKind {
        id: "active-faults",
        severities: WARNING,
        meaning: "Smoker faults are injected and still active, so what you see may be a drill. It lists each fault with who injected it, when, for how long and why, and names the apps it affects in `strands`; `wtf --app` keeps the faults on that app or on its calls",
        thresholds: &[],
    },
    FindingKind {
        id: "fault-on-app",
        severities: WARNING,
        meaning: "an active Smoker fault acts on this app, or on its calls to another (`--from`): what it does, who injected it, when, for how long and why. The app's own findings that the fault explains name it as their `cause`",
        thresholds: &[],
    },
    FindingKind {
        id: "drain-blocked",
        severities: WARNING,
        meaning: "a node is draining (`relish drain`) and workloads on it can't move: each keeps its data in a managed volume or a host path on the node. A drain never stops them by itself, so it can't finish until someone forces it or gives it up. It lists each blocked workload with its reason (`managed_volume`, `host_path`) and what else is left. An OS rollout's drain never raises it: the rollout doesn't wait for such a workload, which stays on the node through the reboot",
        thresholds: &[],
    },
    FindingKind {
        id: "drain-waiting",
        severities: WARNING,
        meaning: "a node is draining (`relish drain`) and no other node can take a replacement for a replica the drain would move: a required label only that node has, no room elsewhere, or every other node cordoned or down. The replica keeps running where it is and moves by itself once a node can take it, so the drain can't finish until one can, until `relish drain --force` stops it (its app then runs short until the node is uncordoned), or until `relish uncordon` gives the drain up. `--force` stops what waits when it runs, so on a drain already forced the finding says to run it again. It lists each waiting replica with the scheduler's reason. An OS rollout's drain never raises it",
        thresholds: &[],
    },
    FindingKind {
        id: "drain-timed-out",
        severities: WARNING,
        meaning: "a drain's timeout passed with work left on the node. The timeout stops nothing: the node stays cordoned, what can move carries on, and the finding lists what's left. For an OS rollout's drain it's raised while the rollout is paused on the node, which it stays until someone resumes or aborts it, even after the work it timed out on has gone: the next step is `relish os resume`, `relish os resume --skip-drain NODE` or `relish os abort`, never `relish uncordon`. A timeout that passes while the rollout is updating the node, or with only workloads that can't move left, raises nothing",
        thresholds: &[],
    },
    FindingKind {
        id: "drain-forced-stops",
        severities: WARNING,
        meaning: "a forced drain (`relish drain --force`) stopped replicas that couldn't move and holds them stopped until `relish uncordon`: ones whose data is still on the node, and ones no other node could take, whose apps run short meanwhile. It names their apps in `strands`, and the apps' own `no-backends` and `under-replicated` findings name it as their `cause`",
        thresholds: &[],
    },
    FindingKind {
        id: "drain-move-unfinished",
        severities: WARNING,
        meaning: "a drain waits on a move off its node that is `recovery-required`: its target keeps the replica and keeps trying it until `relish move resolve`. Such a move holds the drain, whoever asked for it, so the drain doesn't report drained until it's resolved",
        thresholds: &[],
    },
    FindingKind {
        id: "drain-move-released",
        severities: WARNING,
        meaning: "a move off a draining or drained node was `released` after it activated (its target was lost, or `relish move resolve`) and nothing has moved the replica since. It doesn't hold the drain, which can report drained, but the copy the move set aside on the node may be the replica's last good one: the finding says where it was set aside, as `relish drain status` does, without having looked for it (`relish volumes` lists it if it's still there), and the node's disk should be kept until you've checked the replica has its data elsewhere: it can run healthy on an empty volume, so `relish status` isn't the test",
        thresholds: &[],
    },
    FindingKind {
        id: "drain-move-stuck",
        severities: WARNING,
        meaning: "a cold move a drain waits on has had no progress recorded for longer than the leader allows its phase before it cancels the move (before activation) or holds it for recovery (after). A move's clock restarts when its phase changes and when the leader records progress (a volume's copy, or the hashing before it), and a change of leader starts the leader's own count again",
        thresholds: &[
            Threshold {
                constant: "PREPARE_DEADLINE_MS",
                value: crate::moves::plan::PREPARE_DEADLINE_MS / 1000,
                unit: Unit::Seconds,
                meaning: "how long a move may sit requested, prepared or source-fenced with no progress before the leader cancels it",
            },
            Threshold {
                constant: "START_DEADLINE_MS",
                value: crate::moves::plan::START_DEADLINE_MS / 1000,
                unit: Unit::Seconds,
                meaning: "how long an activated move's target has to say it started the replica before the move needs recovery",
            },
            Threshold {
                constant: "HEALTHY_DEADLINE_MS",
                value: crate::moves::plan::HEALTHY_DEADLINE_MS / 1000,
                unit: Unit::Seconds,
                meaning: "how long the replica has to turn healthy on its target before the move needs recovery",
            },
        ],
    },
    FindingKind {
        id: "disk-high",
        severities: &[Severity::Warning, Severity::Critical],
        meaning: "a node's filesystem for one or more storage domains is nearly full",
        thresholds: &[
            Threshold {
                constant: "DISK_WARNING_PERCENT",
                value: DISK_WARNING_PERCENT,
                unit: Unit::Percent,
                meaning: "used space that makes it a warning",
            },
            Threshold {
                constant: "DISK_CRITICAL_PERCENT",
                value: DISK_CRITICAL_PERCENT,
                unit: Unit::Percent,
                meaning: "used space that makes it critical",
            },
        ],
    },
    FindingKind {
        id: "export-failing",
        severities: WARNING,
        meaning: "a node can't export its logs or metrics; it prunes only what it has exported, so the store's size cap and retention are on hold until an export works",
        thresholds: &[],
    },
    FindingKind {
        id: "image-collection-failing",
        severities: WARNING,
        meaning: "a node's image collection pass keeps failing or being refused (a container bundle whose spec it can't read), so no unpacked image is removed and each new image version takes more disk",
        thresholds: &[],
    },
    FindingKind {
        id: "volume-orphaned",
        severities: WARNING,
        meaning: "a managed volume no app claims any more (its app was deleted, dropped it from its spec, or keeps its volume on another node) holds disk on its node until `relish volumes delete` removes it. A copy a move left half-moved on its target (`<volume>.move-orphan-<id>`) is one, and its reason names the move",
        thresholds: &[],
    },
    FindingKind {
        id: "move-tombstone-kept",
        severities: WARNING,
        meaning: "a node holds the tombstone of a move that didn't complete: the move was `released` after it activated or is `recovery-required`, so the node keeps the old copy until someone removes it, and it may be the replica's last good one. The finding names the move, the volume, its node and size, and the `relish volumes delete` command, for once you've checked the replica has its data: it can run healthy on an empty volume, so its health isn't the test. A failover's or a restore's tombstone says so, since it may hold writes the new copy doesn't have. A tombstone its node's drain already names (`drain-move-released`, `drain-move-unfinished`) isn't reported again",
        thresholds: &[],
    },
    FindingKind {
        id: "volume-owed-copy",
        severities: CRITICAL,
        meaning: "a cold move or a failover handed a managed volume to a node and its copy isn't live there, so the node won't make the volume empty and the app doesn't start there until the copy is switched in, or an operator stops the app and removes the volume to start it empty",
        thresholds: &[],
    },
    FindingKind {
        id: "move-fence-blocked",
        severities: &[Severity::Warning, Severity::Critical],
        meaning: "a node's move fence keeps its placement reconciler from acting: critical when the fence file can't be read (the node acts on no placement), a warning while the leader's answers name a council the fence has left (it follows that council after about a minute)",
        thresholds: &[],
    },
    FindingKind {
        id: "cert-expired",
        severities: CRITICAL,
        meaning: "a node or workload certificate is past its not-after time",
        thresholds: &[],
    },
    FindingKind {
        id: "cert-expiring",
        severities: WARNING,
        meaning: "a certificate expires soon and nothing shows it rotating automatically",
        thresholds: &[Threshold {
            constant: "CERTIFICATE_WARNING_SECONDS",
            value: CERTIFICATE_WARNING_SECONDS,
            unit: Unit::Seconds,
            meaning: "time left before expiry that starts the warning",
        }],
    },
    FindingKind {
        id: "registry-lost-images",
        severities: CRITICAL,
        meaning: "some layer of an image has no live copy anywhere, so the image can't be pulled or deployed until it's pushed again",
        thresholds: &[],
    },
    FindingKind {
        id: "registry-needs-mtls",
        severities: WARNING,
        meaning: "the cluster runs plaintext transports, so the registry can't replicate or reach its leader",
        thresholds: &[],
    },
    FindingKind {
        id: "registry-redundancy",
        severities: WARNING,
        meaning: "a node's registry isn't listening, peers can't reach it, or, on a cluster of more than one node, layers have fewer live copies than [images] redundancy asks for",
        thresholds: &[],
    },
    FindingKind {
        id: "api-listen-misses-advertise",
        severities: WARNING,
        meaning: "a node's API listener (bun --listen) doesn't cover its advertise address, so other nodes and its own image pulls can't reach its API",
        thresholds: &[],
    },
    FindingKind {
        id: "token-expired",
        severities: WARNING,
        meaning: "an API token is past its expiry; clients using it are refused",
        thresholds: &[],
    },
    FindingKind {
        id: "token-expiring",
        severities: WARNING,
        meaning: "an API token expires soon",
        thresholds: &[Threshold {
            constant: "TOKEN_EXPIRY_WARNING",
            value: TOKEN_EXPIRY_WARNING.as_secs(),
            unit: Unit::Seconds,
            meaning: "time left before expiry that starts the warning",
        }],
    },
    FindingKind {
        id: "admin-token-old",
        severities: WARNING,
        meaning: "an admin token never expires and its secret is old enough to rotate",
        thresholds: &[Threshold {
            constant: "ADMIN_TOKEN_AGE_WARNING",
            value: ADMIN_TOKEN_AGE_WARNING.as_secs(),
            unit: Unit::Seconds,
            meaning: "age of the secret that starts the warning",
        }],
    },
    FindingKind {
        id: "environment-overrides-context",
        severities: WARNING,
        meaning: "RELIABURGER_ENDPOINT, RELIABURGER_TOKEN or RELIABURGER_CA_CERT is set and \
                  differs from relish's saved context, so every command uses it instead",
        thresholds: &[],
    },
    FindingKind {
        id: "namespace-isolation",
        severities: WARNING,
        meaning: "apps span more than one namespace and a node can't keep them apart (no live eBPF hooks), so any namespace reaches any other there",
        thresholds: &[],
    },
    FindingKind {
        id: "gitops-plaintext-secret",
        severities: WARNING,
        meaning: "a secret-looking value is plaintext in the GitOps repository",
        thresholds: &[],
    },
    FindingKind {
        id: "gitops-local-config",
        severities: WARNING,
        meaning: "a node's own [gitops] differs from the cluster's and is ignored",
        thresholds: &[],
    },
    FindingKind {
        id: "gitops-config-unreadable",
        severities: WARNING,
        meaning: "a node can't unseal the cluster's GitOps credentials, so as leader it couldn't sync",
        thresholds: &[],
    },
    FindingKind {
        id: "address-unheld",
        severities: CRITICAL,
        meaning: "no node holds a failover address, so nothing answers the router's port forward",
        thresholds: &[],
    },
    FindingKind {
        id: "address-conflict",
        severities: CRITICAL,
        meaning: "another device answers for a failover address, so the cluster won't take it",
        thresholds: &[],
    },
    FindingKind {
        id: "address-intruder",
        severities: CRITICAL,
        meaning: "another device answers for a failover address a node holds, so clients may reach that device instead",
        thresholds: &[],
    },
    FindingKind {
        id: "address-unreachable",
        severities: &[Severity::Warning, Severity::Critical],
        meaning: "other nodes' plain HTTP requests to a held failover address got no answer from its holder",
        thresholds: &[],
    },
    FindingKind {
        id: "acme-no-account",
        severities: CRITICAL,
        meaning: "the cluster's leader can't create or open its ACME account, so no tls = \"acme\" host gets a certificate",
        thresholds: &[],
    },
    FindingKind {
        id: "acme-no-certificate",
        severities: CRITICAL,
        meaning: "a tls = \"acme\" host has no certificate from the CA and its last order failed, so clients are served the cluster CA's certificate and warn",
        thresholds: &[],
    },
    FindingKind {
        id: "acme-renewal-overdue",
        severities: WARNING,
        meaning: "an ACME certificate passed its renewal point a third of its remaining life ago and hasn't been replaced",
        thresholds: &[],
    },
    FindingKind {
        id: "acme-expiring",
        severities: CRITICAL,
        meaning: "an ACME certificate is about to expire, or has, without a replacement",
        thresholds: &[Threshold {
            constant: "ACME_CRITICAL_SECONDS",
            value: ACME_CRITICAL_SECONDS,
            unit: Unit::Seconds,
            meaning: "time left before expiry that makes it critical",
        }],
    },
    FindingKind {
        id: "backup-disabled",
        severities: CRITICAL,
        meaning: "a node has [cluster.backup] set but its backup loop can't run: no master key to seal with, or a destination the object store can't open",
        thresholds: &[],
    },
    FindingKind {
        id: "backup-not-configured",
        severities: WARNING,
        meaning: "some council members have [cluster.backup] but this one doesn't, so as leader it would export nothing (a cluster with none configured gets an OK row that says so)",
        thresholds: &[],
    },
    FindingKind {
        id: "backup-failing",
        severities: WARNING,
        meaning: "the leader's last council backup export failed, or no node has exported one for several intervals",
        thresholds: &[Threshold {
            constant: "BACKUP_STALE_INTERVALS",
            value: BACKUP_STALE_INTERVALS,
            unit: Unit::Count,
            meaning: "backup intervals without an export before the warning",
        }],
    },
    FindingKind {
        id: "policy-broken",
        severities: WARNING,
        meaning: "a policy in force can't be evaluated, so every app apply is refused",
        thresholds: &[],
    },
    FindingKind {
        id: "policy-would-deny",
        severities: WARNING,
        meaning: "a committed app or job breaks a deny policy; it keeps running, but its next apply is refused",
        thresholds: &[],
    },
    FindingKind {
        id: "policy-audit",
        severities: WARNING,
        meaning: "a committed app or job breaks an audit policy, which only records",
        thresholds: &[],
    },
    FindingKind {
        id: "crashloop",
        severities: CRITICAL,
        meaning: "one instance of an app restarted repeatedly in a short window; a recent deploy and the app's first error line are attached when there are any",
        thresholds: &[
            Threshold {
                constant: "CRASHLOOP_RESTARTS",
                value: CRASHLOOP_RESTARTS as u64,
                unit: Unit::Count,
                meaning: "restarts of one instance inside the window that make a crash loop",
            },
            Threshold {
                constant: "CRASHLOOP_WINDOW_SECONDS",
                value: CRASHLOOP_WINDOW_SECONDS,
                unit: Unit::Seconds,
                meaning: "the window restarts are counted in",
            },
            Threshold {
                constant: "RECENT_DEPLOY_SECONDS",
                value: RECENT_DEPLOY_SECONDS,
                unit: Unit::Seconds,
                meaning: "a deploy started this recently is named as the likely cause",
            },
        ],
    },
    FindingKind {
        id: "orphaned-workload-refused",
        severities: CRITICAL,
        meaning: "a host workload's process owner died, and Bun refused to stop the workload (no cgroup of its own to stop it by, say), so it runs unsupervised and its instance can't start again; the finding names the node, the reason and the process group to kill by hand",
        thresholds: &[],
    },
    FindingKind {
        id: "last-snapshot-failed",
        severities: WARNING,
        meaning: "an app stopped on a node, and the node couldn't take the last snapshot of its volumes: what it wrote since the scheduled snapshot before is on that disk alone",
        thresholds: &[],
    },
    FindingKind {
        id: "no-backends",
        severities: CRITICAL,
        meaning: "a service wants replicas but none of its backends is healthy",
        thresholds: &[],
    },
    FindingKind {
        id: "never-ready",
        severities: WARNING,
        meaning: "a node gave an instance up because it never passed its health check within its startup_timeout; it won't be restarted until the app is applied again",
        thresholds: &[],
    },
    FindingKind {
        id: "health-flapping",
        severities: WARNING,
        meaning: "an instance keeps flipping between ready and not ready without a restart, so its traffic comes and goes",
        thresholds: &[Threshold {
            constant: "FLAPPING_WITHDRAWALS_PER_HOUR",
            value: crate::bun::health::FLAPPING_WITHDRAWALS_PER_HOUR as u64,
            unit: Unit::Count,
            meaning: "withdrawals in an hour that make it flapping",
        }],
    },
    FindingKind {
        id: "launch-failed",
        severities: CRITICAL,
        meaning: "the runtime refused to launch an app's instances (a missing binary, say); waiting won't start them",
        thresholds: &[],
    },
    FindingKind {
        id: "sidecar-refused",
        severities: WARNING,
        meaning: "an app runs without a sidecar the node refused to start again, because a host path it mounts isn't allowed any more",
        thresholds: &[],
    },
    FindingKind {
        id: "sidecar-crash-loop",
        severities: WARNING,
        meaning: "an app runs, but a sidecar beside one of its instances keeps crashing and restarting",
        thresholds: &[Threshold {
            constant: "SIDECAR_CRASH_LOOP_RESTARTS",
            value: SIDECAR_CRASH_LOOP_RESTARTS as u64,
            unit: Unit::Count,
            meaning: "restarts of a sidecar, in backoff or restarting, that make a crash loop",
        }],
    },
    FindingKind {
        id: "sidecar-down",
        severities: WARNING,
        meaning: "an app runs, but a sidecar beside one of its instances is down: failing its own health check, or restarting short of a crash loop",
        thresholds: &[],
    },
    FindingKind {
        id: "quota-blocked",
        severities: WARNING,
        meaning: "an app isn't placed because its namespace quota has no room",
        thresholds: &[],
    },
    FindingKind {
        id: "standby-stale",
        severities: WARNING,
        meaning: "an app's standby copy is late: too old for the leader to fail the app over by itself without losing more than its max_loss, or soon to be",
        thresholds: &[],
    },
    FindingKind {
        id: "standby-lost",
        severities: WARNING,
        meaning: "an app has [standby], but no node holds its copy",
        thresholds: &[],
    },
    FindingKind {
        id: "standby-seeding-slow",
        severities: WARNING,
        meaning: "an app's standby has been seeding its first copy for longer than its max_loss and an hour more",
        thresholds: &[Threshold {
            constant: "SEED_ALLOWANCE_SECS",
            value: crate::standby::types::SEED_ALLOWANCE_SECS,
            unit: Unit::Seconds,
            meaning: "added to the app's max_loss: how long a first copy may take",
        }],
    },
    FindingKind {
        id: "standby-new-volume",
        severities: WARNING,
        meaning: "an app was started afresh on another node with a new volume, and its standby keeps the last copy of the old one",
        thresholds: &[],
    },
    FindingKind {
        id: "failover-needs-recovery",
        severities: WARNING,
        meaning: "an app failed over onto its standby, and the new home never started it: the failover holds the app until an operator resolves it",
        thresholds: &[],
    },
    FindingKind {
        id: "failover-withheld",
        severities: WARNING,
        meaning: "an app isn't running, and the leader won't fail it over by itself (failover = \"manual\", an old or unsettled copy, a cordoned node or a standby node that can't fence it)",
        thresholds: &[],
    },
    FindingKind {
        id: "volume-unprotected",
        severities: WARNING,
        meaning: "an app with one replica and a managed volume has no standby, and its node uploads no archives: the volume dies with the node",
        thresholds: &[],
    },
    FindingKind {
        id: "volume-held-after-recovery",
        severities: CRITICAL,
        meaning: "after a council recovery, a managed-volume app isn't started on a home that doesn't hold its volume; `relish stop`, then restore and apply, or apply to start it empty",
        thresholds: &[],
    },
    FindingKind {
        id: "volume-home-away",
        severities: &[Severity::Warning, Severity::Critical],
        meaning: "a managed-volume app waits for the node holding its volume, which is out of the cluster: a warning while an OS rollout or a bun upgrade under way is restarting the node, for as long as that rollout gives a node to come back",
        thresholds: &[Threshold {
            constant: "VOLUME_HOME_RESTART_SECONDS",
            value: VOLUME_HOME_RESTART_SECONDS,
            unit: Unit::Seconds,
            meaning: "how long the node may be away when the rollout doesn't say when it began there",
        }],
    },
    FindingKind {
        id: "volume-home-unheard",
        severities: &[Severity::Warning, Severity::Critical],
        meaning: "a managed-volume app waits because the node holding its volume is back, but hasn't said yet whether it has the labels the app requires",
        thresholds: &[Threshold {
            constant: "VOLUME_HOME_WAIT_SECONDS",
            value: VOLUME_HOME_WAIT_SECONDS,
            unit: Unit::Seconds,
            meaning: "how long the leader may see the same problem before it's critical",
        }],
    },
    FindingKind {
        id: "volume-home-mislabelled",
        severities: CRITICAL,
        meaning: "a replica of a managed-volume app has no placement and waits, because the node holding its volume doesn't have a label the app requires: someone changed the node's `[node] labels` or the app's `placement.required`, and labels never move an app off its data",
        thresholds: &[],
    },
    FindingKind {
        id: "volume-home-unreported",
        severities: &[Severity::Warning, Severity::Critical],
        meaning: "a managed-volume app waits because the node holding its volume hasn't reported fresh state to the leader, as happens for a few seconds after a restart or a new leader",
        thresholds: &[Threshold {
            constant: "VOLUME_HOME_WAIT_SECONDS",
            value: VOLUME_HOME_WAIT_SECONDS,
            unit: Unit::Seconds,
            meaning: "how long the leader may see the same problem before it's critical",
        }],
    },
    FindingKind {
        id: "volume-home-not-ready",
        severities: &[Severity::Warning, Severity::Critical],
        meaning: "a managed-volume app waits because the node holding its volume isn't ready, or can't run the app as its spec asks",
        thresholds: &[Threshold {
            constant: "VOLUME_HOME_WAIT_SECONDS",
            value: VOLUME_HOME_WAIT_SECONDS,
            unit: Unit::Seconds,
            meaning: "how long the leader may see the same problem before it's critical",
        }],
    },
    FindingKind {
        id: "volume-home-cordoned",
        severities: &[Severity::Warning, Severity::Critical],
        meaning: "a managed-volume app waits because the node holding its volume is cordoned: critical when an operator's cordon or drain holds it, a warning when only a bun upgrade, an OS rollout or a fault does, which end their own",
        thresholds: &[],
    },
    FindingKind {
        id: "volume-home-full",
        severities: CRITICAL,
        meaning: "a managed-volume app waits because the node holding its volume doesn't have room for it",
        thresholds: &[],
    },
    FindingKind {
        id: "volume-home-problem",
        severities: CRITICAL,
        meaning: "a managed-volume app waits for the node holding its volume, for a reason this `relish` doesn't know; the title has the leader's own words",
        thresholds: &[],
    },
    FindingKind {
        id: "placement-label-mismatch",
        severities: WARNING,
        meaning: "a managed-volume app runs on a node that doesn't have a label the app requires: the scheduler leaves it with its data until someone moves it with `relish move` or changes the requirement",
        thresholds: &[],
    },
    FindingKind {
        id: "replicas-unknown",
        severities: WARNING,
        meaning: "an app's replicas are placed on a node gossip calls suspect or dead: they may still run, but nobody can see them",
        thresholds: &[],
    },
    FindingKind {
        id: "unschedulable",
        severities: WARNING,
        meaning: "the scheduler placed only some of an app's replicas and recorded why the rest have no node",
        thresholds: &[],
    },
    FindingKind {
        id: "under-replicated",
        severities: WARNING,
        meaning: "an app runs fewer replicas than it wants, for no reason the scheduler recorded",
        thresholds: &[],
    },
    FindingKind {
        id: "rollout-failed",
        severities: WARNING,
        meaning: "an app's current spec failed to roll out on a node; the leader holds its other nodes on the previous spec",
        thresholds: &[],
    },
    FindingKind {
        id: "rehearsal-failed",
        severities: WARNING,
        meaning: "an app's last recovery rehearsal failed, so its archives may not bring it back; the finding gives the code and whether the scratch copy is gone",
        thresholds: &[],
    },
    FindingKind {
        id: "rollout-waiting",
        severities: WARNING,
        meaning: "a node out of the cluster holds a step of an app's rollout, and with it part of the rollout's budget, so the rest of the rollout waits",
        thresholds: &[],
    },
    FindingKind {
        id: "rollout-waiting-for-drain",
        severities: WARNING,
        meaning: "a drain is moving an app's replicas off a node, so the app's rollout gives the node no step and completes once they have moved",
        thresholds: &[],
    },
    FindingKind {
        id: "jobs-waiting-on-nodes",
        severities: WARNING,
        meaning: "a job run waits because every node that could run it is withheld from new work: not ready, egress enforcement degraded, retired, or cordoned (by an operator, a drain, a bun upgrade, an OS rollout or a node-drain fault). It names each node with its cause, and every reason a cordoned one is held for and who set it",
        thresholds: &[],
    },
    FindingKind {
        id: "resilience-goal-unmet",
        severities: WARNING,
        meaning: "an app declares a resilience goal under `[placement]` (`survive_node_loss`, or `spread_across` a node label) that the cluster can't meet today. Each detail is one loss it doesn't come through, from the leader's placement pass run without the lost nodes: it stops serving, no survivor can take a replacement, its volume is only there, or the council loses its majority",
        thresholds: &[],
    },
    FindingKind {
        id: "deploy-stuck",
        severities: WARNING,
        meaning: "a deploy operation has stayed active for too long",
        thresholds: &[Threshold {
            constant: "STUCK_DEPLOY_SECONDS",
            value: STUCK_DEPLOY_SECONDS,
            unit: Unit::Seconds,
            meaning: "how long an active deploy may run before it counts as stuck",
        }],
    },
    FindingKind {
        id: "alerts-firing",
        severities: WARNING,
        meaning: "a Mayo alert rule is firing",
        thresholds: &[],
    },
    FindingKind {
        id: "cpu-throttling",
        severities: WARNING,
        meaning: "an app's instances ran out of CPU quota in a share of their CFS periods over the last five minutes, and have for fifteen, read from the stored `process_cpu_throttled_periods_total` and `process_cpu_periods_total`: the app wants more CPU than its limit. Not raised while a CPU autoscaler on the app is below its max, since adding replicas is the answer, and never critical",
        thresholds: &[
            Threshold {
                constant: "CPU_THROTTLING_WARNING_PERCENT",
                value: CPU_THROTTLING_WARNING_PERCENT,
                unit: Unit::Percent,
                meaning: "periods throttled that make it a warning",
            },
            Threshold {
                constant: "CPU_THROTTLING_RATE_SECONDS",
                value: CPU_THROTTLING_RATE_SECONDS,
                unit: Unit::Seconds,
                meaning: "the recent window the share is judged over",
            },
            Threshold {
                constant: "CPU_THROTTLING_HOLD_SECONDS",
                value: CPU_THROTTLING_HOLD_SECONDS,
                unit: Unit::Seconds,
                meaning: "how long the share must stay over the warning",
            },
            Threshold {
                constant: "CPU_THROTTLING_WINDOW_SECONDS",
                value: CPU_THROTTLING_WINDOW_SECONDS,
                unit: Unit::Seconds,
                meaning: "how far back the stored counters are read",
            },
            Threshold {
                constant: "CPU_THROTTLING_MIN_PERIODS",
                value: CPU_THROTTLING_MIN_PERIODS,
                unit: Unit::Count,
                meaning: "periods in a rate window below which it isn't judged",
            },
        ],
    },
    FindingKind {
        id: "latency-knee",
        severities: WARNING,
        meaning: "an app's p99 latency took off at its busiest request rates over the last twenty minutes, read from its stored latency histogram: its busiest rate band's p99 is several times the quieter half of its minutes', far more than the extra load explains, and above a floor people notice. Never critical",
        thresholds: &[
            Threshold {
                constant: "LATENCY_KNEE_WINDOW_SECONDS",
                value: LATENCY_KNEE_WINDOW_SECONDS,
                unit: Unit::Seconds,
                meaning: "how far back the stored histograms are read",
            },
            Threshold {
                constant: "LATENCY_KNEE_MIN_MINUTES",
                value: LATENCY_KNEE_MIN_MINUTES as u64,
                unit: Unit::Count,
                meaning: "whole minutes the busiest rate band must hold",
            },
            Threshold {
                constant: "LATENCY_KNEE_RATIO",
                value: LATENCY_KNEE_RATIO,
                unit: Unit::Count,
                meaning: "times the quieter half's p99 the busiest band's must reach",
            },
            Threshold {
                constant: "LATENCY_KNEE_LOAD_MULTIPLE",
                value: LATENCY_KNEE_LOAD_MULTIPLE,
                unit: Unit::Count,
                meaning: "times the rise in load the rise in p99 must reach",
            },
            Threshold {
                constant: "LATENCY_KNEE_MIN_LOAD_PERCENT",
                value: LATENCY_KNEE_MIN_LOAD_PERCENT,
                unit: Unit::Percent,
                meaning: "the busiest band's rate as a percent of the quieter half's, at least",
            },
            Threshold {
                constant: "LATENCY_KNEE_FLOOR_MILLISECONDS",
                value: LATENCY_KNEE_FLOOR_MILLISECONDS,
                unit: Unit::Count,
                meaning: "milliseconds of p99 below which the busiest band isn't a problem",
            },
            Threshold {
                constant: "LATENCY_KNEE_MIN_REQUESTS",
                value: LATENCY_KNEE_MIN_REQUESTS,
                unit: Unit::Count,
                meaning: "requests each side must hold to have a p99",
            },
        ],
    },
];

/// The finding with this id, if `wtf` has one.
pub fn finding(id: &str) -> Option<&'static FindingKind> {
    FINDINGS.iter().find(|kind| kind.id == id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_unique_and_kebab_case() {
        let mut seen = std::collections::BTreeSet::new();
        for kind in FINDINGS {
            assert!(seen.insert(kind.id), "{} twice", kind.id);
            assert!(
                kind.id
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
                "{}",
                kind.id
            );
            assert!(!kind.severities.is_empty(), "{}", kind.id);
        }
    }

    #[test]
    fn a_known_id_is_found_and_an_unknown_one_is_not() {
        assert_eq!(finding("crashloop").map(|kind| kind.id), Some("crashloop"));
        assert!(finding("crashloops").is_none(), "that's an OK row's id");
    }

    /// #3189 review: a replica runs healthy on an empty volume, so the two
    /// findings about a move's old copy name the data as the test, and
    /// never the replica's health.
    #[test]
    fn a_moves_old_copy_is_kept_until_the_data_is_checked_not_until_health() {
        for id in ["move-tombstone-kept", "drain-move-released"] {
            let meaning = finding(id).expect(id).meaning;
            assert!(!meaning.contains("runs healthy"), "{id}: {meaning}");
            assert!(meaning.contains("you've checked"), "{id}: {meaning}");
            assert!(meaning.contains("has its data"), "{id}: {meaning}");
        }
        let kept = finding("move-tombstone-kept").expect("listed").meaning;
        assert!(
            kept.contains("A failover's or a restore's tombstone says so"),
            "{kept}"
        );
    }
}
