//! Every check `relish wtf` runs: which findings and unknowns belong to it,
//! what exactly it tests, and where the manual covers it.
//!
//! A check is one row of the default table. Its OK row carries the check's
//! id, its findings carry their own ids (see [`super::findings`]), and an
//! UNKNOWN carries the evidence source it couldn't read. This catalogue ties
//! the three together, so the table can show one row per check and
//! `--explain` can say what each one tests.

/// Where the manual is published: the chapters on GitHub.
pub const MANUAL_URL: &str = "https://github.com/reliaburger/reliaburger/blob/main/docs/manual/";

/// One check `wtf` runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CheckKind {
    /// The row's name, and the id of its OK result, e.g. `council`.
    pub id: &'static str,
    /// The finding ids this check reports.
    pub findings: &'static [&'static str],
    /// The evidence sources whose UNKNOWN rows belong to this check.
    pub sources: &'static [&'static str],
    /// What the check reads and the rule it applies, in a sentence or two.
    pub tests: &'static str,
    /// The manual chapter file and heading anchor that cover it, e.g.
    /// `12_operations.md#gitops`.
    pub docs: &'static str,
    /// The `relish manual` chapter that covers it, e.g. `operations`.
    pub manual: &'static str,
}

impl CheckKind {
    /// The published manual page and section for this check.
    pub fn docs_url(&self) -> String {
        format!("{MANUAL_URL}{}", self.docs)
    }
}

/// Checks whose OK row is a note worth reading rather than a bare pass, so
/// the default table shows it. `runc` gives a row only for a runc the exec
/// helper has to work around (#2897), and `cordons` only for a cordoned
/// node (#656).
pub const NOTE_CHECKS: &[&str] = &["runc", "health", "cordons"];

/// Every check, in the order `wtf` runs them.
pub const CHECKS: &[CheckKind] = &[
    CheckKind {
        id: "collection",
        findings: &[],
        sources: &["collection"],
        tests: "Whether relish could reach the node it's connected to and collect any \
                evidence at all. With `--watch`, a failed round shows as this row.",
        docs: "07_diagnostics.md#when-the-cli-cant-reach-anything",
        manual: "diagnostics",
    },
    CheckKind {
        id: "nodes",
        findings: &["unreachable-nodes", "node-dead"],
        sources: &["nodes"],
        tests: "Reads the cluster's member list and asks every member's Bun API for its \
                health through the node you're connected to. A member that doesn't answer \
                is critical, and so is one that Mustard gossip marks dead or suspect.",
        docs: "02_cluster-basics.md#watch-it",
        manual: "cluster-basics",
    },
    CheckKind {
        id: "builds",
        findings: &["version-skew"],
        sources: &["builds"],
        tests: "Asks every node which bun it runs: version, commit and the binary's \
                SHA-256. Nodes match when version and commit match (the SHA-256 decides \
                only when the commit is unknown); any difference is a warning. A node that \
                doesn't answer makes the row UNKNOWN rather than OK.",
        docs: "12_operations.md#upgrading-bun",
        manual: "operations",
    },
    CheckKind {
        id: "os",
        findings: &["os-update-failed", "os-skew"],
        sources: &[],
        tests: "Reads the appliance OS version and update state each node reports. An OS \
                update that failed during `relish os upgrade`, or appliances on different \
                OS versions, is a warning. Nodes that aren't appliances give no row.",
        docs: "17_appliance.md#updating-the-os",
        manual: "appliance",
    },
    CheckKind {
        id: "runc",
        findings: &[],
        sources: &[],
        tests: "Reads the runc version each node reports. A runc that can miss a fast \
                `runc exec` command's exit (1.3.0 to 1.3.5 and 1.4.0 to 1.4.1, runc#5208) \
                gives an OK row that says so and names the releases that fix it: the exec \
                helper answers for a missed exit, so nothing needs doing now. Nodes on any \
                other runc, or none, give no row.",
        docs: "07_diagnostics.md#a-runc-that-loses-exec-exits",
        manual: "diagnostics",
    },
    CheckKind {
        id: "council",
        findings: &[
            "council-recovery-split",
            "council-fence-unpersisted",
            "council-fenced",
            "council-epoch-split",
            "council-voter-lagging",
            "council-retired-identities-nearly-full",
            "council-multiple-leaders",
            "no-leader",
            "quorum-loss",
            "council-member-down",
        ],
        sources: &["council"],
        tests: "Reads the council membership and every node's own view of it. No leader, \
                fewer members answering than a majority (members / 2 + 1), two leaders, \
                two recovery epochs or a fenced node is critical; a missing member while \
                quorum holds, a voter applying the log more slowly than the others, or a \
                retired-identity list 90% full, is a warning. A standalone node needs no \
                council and is OK.",
        docs: "12_operations.md#a-walk-through-a-recovery",
        manual: "operations",
    },
    CheckKind {
        id: "faults",
        findings: &["active-faults", "fault-on-app"],
        sources: &["faults"],
        tests: "Lists the Smoker faults every node reports as still active. Any active \
                fault is a warning, because what you see may be a drill, and each app a \
                fault acts on, as its target or as the caller it's limited to, gets a \
                warning of its own. With --app, only that app's faults count.",
        docs: "05_chaos.md#one-shot-faults",
        manual: "chaos",
    },
    CheckKind {
        id: "cordons",
        findings: &[
            "drain-blocked",
            "drain-waiting",
            "drain-timed-out",
            "drain-forced-stops",
            "drain-move-unfinished",
            "drain-move-released",
            "drain-move-stuck",
        ],
        sources: &["cordons"],
        tests: "Asks the leader which nodes the cordon record holds, with every reason \
                (an operator, a drain, a bun upgrade, an OS rollout, a node-drain fault) \
                and who set it, and reads each draining node's drain as `relish drain \
                status` does. A cordon by itself, a drain still moving work and a drained \
                node each give an OK row that says so. A drain with workloads that can't \
                move, a drain past its timeout with work left, and a forced drain holding \
                replicas stopped are warnings. A drain names each cold move it waits on \
                with its target and phase, or why it has no move yet; one that needs recovery, or sat in a phase \
                past the leader's deadline, is a warning, and so is a released move that \
                left what may be a replica's last good copy on the node. With no node \
                cordoned there's no row.",
        docs: "12_operations.md#taking-a-node-out-of-service",
        manual: "operations",
    },
    CheckKind {
        id: "disks",
        findings: &["disk-high"],
        sources: &["disks"],
        tests: "Reads how full each node's filesystem is for every storage domain it \
                holds (data, images, logs, metrics, volumes), from the node's diagnostics.",
        docs: "12_operations.md#sizing-a-nodes-disk",
        manual: "operations",
    },
    CheckKind {
        id: "exports",
        findings: &["export-failing"],
        sources: &["export_holds"],
        tests: "Asks every node whether its logs or metrics export to `export_path` keeps \
                failing. A node prunes only what it has exported, so a failing export puts \
                its size cap and retention on hold; each one is a warning. With no export \
                failing there's no row.",
        docs: "04_observability.md#logs",
        manual: "observability",
    },
    CheckKind {
        id: "images",
        findings: &["image-collection-failing"],
        sources: &["image_collection"],
        tests: "Asks every node whether its last image collection pass failed or was \
                refused. A node that can't collect never removes an unpacked image, so each \
                one is a warning. With every pass working there's no row; how full the \
                images filesystem is, the disks check says.",
        docs: "11_images-and-volumes.md#unpacked-images",
        manual: "images-and-volumes",
    },
    CheckKind {
        id: "volumes",
        findings: &["volume-orphaned", "move-tombstone-kept", "volume-owed-copy"],
        sources: &["orphan_volumes", "move_tombstones"],
        tests: "Lists every node's managed volumes and asks the desired state which app \
                still claims each. A volume whose app was deleted, no longer declares it, or \
                keeps its volume on another node now holds disk until someone removes it, so \
                each is a warning naming its node, size and the command that removes it; a \
                copy a move left half-moved on its target is one, and its reason names the \
                move. A volume a move still owes its node a copy of keeps its app from \
                starting there, so it's critical, naming the move. A move's tombstone isn't \
                orphaned, but one whose move was released or needs recovery, as the \
                cluster's list of moves has it, stays until someone removes it and may be \
                the replica's last good copy, so it's a warning naming the move and the \
                volume, unless its node's drain already names it. The warning asks you to \
                check the replica has its data before you remove the tombstone, since a \
                replica runs healthy on an empty volume, and says when a failover or a \
                restore set it aside, since that tombstone may hold writes the new copy \
                doesn't have.",
        docs: "11_images-and-volumes.md#removing-a-volume",
        manual: "images-and-volumes",
    },
    CheckKind {
        id: "move-fence",
        findings: &["move-fence-blocked"],
        sources: &["move_fence"],
        tests: "Asks every node whether its move fence keeps its placement reconciler from \
                acting. A fence it can't read stops the node acting on any placement, which \
                is critical; answers that name a council the fence has left are skipped for \
                about a minute before the node follows that council, which is a warning. \
                With no fence in the way there's no row.",
        docs: "12_operations.md#moving-a-replica-to-another-node",
        manual: "operations",
    },
    CheckKind {
        id: "certificates",
        findings: &["cert-expired", "cert-expiring"],
        sources: &["certificates", "certificate_rotation"],
        tests: "Reads every node and workload certificate's expiry and rotation state. One \
                past its not-after time is critical; one expiring soon without healthy \
                automatic rotation is a warning. A consumer that can't hot-rotate its leaf \
                makes the row UNKNOWN.",
        docs: "10_security.md#between-nodes",
        manual: "security",
    },
    CheckKind {
        id: "registry",
        findings: &[
            "registry-lost-images",
            "registry-needs-mtls",
            "registry-redundancy",
            "api-listen-misses-advertise",
        ],
        sources: &["registry"],
        tests: "Asks every node's Pickle registry whether it's listening, reaches its peers \
                and holds enough copies of each layer. An image with a layer no live node \
                holds is critical; a plaintext cluster, a registry that's down or \
                unreachable, or layers below `[images] redundancy` is a warning. On a \
                one-node cluster one copy is all there can be, so that row stays OK. A \
                node whose API listener misses its advertise address is a warning too: \
                the registry's own replication calls the API there.",
        docs: "11_images-and-volumes.md#image-durability-and-cleanup",
        manual: "images-and-volumes",
    },
    CheckKind {
        id: "tokens",
        findings: &["token-expired", "token-expiring", "admin-token-old"],
        sources: &["tokens"],
        tests: "Reads every API token's expiry and age (only an unscoped admin may list \
                them). An expired token, one expiring soon, or an admin token that never \
                expires and is old is a warning. Tokens `relish mcp` makes and renews \
                itself are left out.",
        docs: "10_security.md#lifetimes",
        manual: "security",
    },
    CheckKind {
        id: "environment",
        findings: &["environment-overrides-context"],
        sources: &[],
        tests: "Compares RELIABURGER_ENDPOINT, RELIABURGER_TOKEN and RELIABURGER_CA_CERT with \
                relish's saved context. One that is set and differs from it (an endpoint \
                outside the context's nodes, another token or another CA file) is a \
                warning: every command uses it in place of the context. It reads this \
                machine, not the cluster, so only `relish wtf` runs it.",
        docs: "10_security.md#how-relish-connects",
        manual: "security",
    },
    CheckKind {
        id: "namespace-isolation",
        findings: &["namespace-isolation"],
        sources: &["isolation"],
        tests: "Reads the namespaces that have desired apps and whether each node's live \
                eBPF hooks and runtime can keep them apart. With two or more namespaces, a \
                node that can't is a warning; with one there's nothing to keep apart.",
        docs: "03_networking.md#who-may-connect",
        manual: "networking",
    },
    CheckKind {
        id: "acme",
        findings: &[
            "acme-no-account",
            "acme-no-certificate",
            "acme-renewal-overdue",
            "acme-expiring",
        ],
        sources: &["acme"],
        tests: "Reads the cluster's ACME state from any node. An account the leader can't \
                create or open is critical. A `tls = \"acme\"` host with \
                no certificate whose last order failed is critical, and so is a \
                certificate with seven days or less left. One that passed its renewal \
                point a third of its remaining life ago is a warning. Without `acme` \
                routes there's no row.",
        docs: "03_networking.md#ingress",
        manual: "networking",
    },
    CheckKind {
        id: "addresses",
        findings: &[
            "address-unheld",
            "address-conflict",
            "address-intruder",
            "address-unreachable",
        ],
        sources: &["addresses"],
        tests: "Reads the cluster's failover addresses from the leader. An address no node \
                holds is critical, with the leader's reason: no eligible node (each node's \
                own reason, such as a rootless Bun or no interface on the segment), or \
                another device answering for it, named by its MAC. Every 30 s each other \
                ingress node probes a held address and sends it a plain HTTP request: a \
                device other than the holder answering the probe is critical and named \
                (`address-intruder`), \
                and an address no node's request reaches is critical (a warning when \
                only some can't). Without addresses there's no row.",
        docs: "03_networking.md#an-address-that-moves",
        manual: "networking",
    },
    CheckKind {
        id: "gitops",
        findings: &[
            "gitops-plaintext-secret",
            "gitops-local-config",
            "gitops-config-unreadable",
        ],
        sources: &["gitops"],
        tests: "When the cluster has a GitOps configuration, asks every node how it sees \
                it. A secret-looking plaintext value in the repository, a node whose own \
                `[gitops]` differs and is ignored, or a node that can't unseal the GitOps \
                credentials is a warning. Without GitOps there's no row.",
        docs: "12_operations.md#gitops",
        manual: "operations",
    },
    CheckKind {
        id: "backups",
        findings: &["backup-disabled", "backup-not-configured", "backup-failing"],
        sources: &["backups"],
        tests: "Asks every node what its council backup loop is doing. `[cluster.backup]` \
                set but unable to run is critical; a council member without it while others \
                have it, the leader's last export failing, or no export for several \
                intervals is a warning. No member configured is OK and says so.",
        docs: "12_operations.md#backing-up-the-council",
        manual: "operations",
    },
    CheckKind {
        id: "policies",
        findings: &["policy-broken", "policy-would-deny", "policy-audit"],
        sources: &["policies"],
        tests: "Evaluates every committed app and job against the policies in force, as \
                `relish policy audit` does. A policy that can't be evaluated, or work a \
                deny or audit policy would now flag, is a warning. With no policies \
                there's no row.",
        docs: "10_security.md#auditing-running-work",
        manual: "security",
    },
    CheckKind {
        id: "crashloops",
        findings: &["crashloop"],
        sources: &["restarts", "recent_logs"],
        tests: "Counts each instance's `restart` events in every node's event ring (the \
                same ones `relish events` shows) inside a recent window. Enough of them \
                for one instance is critical, with any recent deploy and the app's first \
                error log line attached. Replicas that restarted once each are not a crash \
                loop, and a lifetime restart count is not an input.",
        docs: "07_diagnostics.md#relish-wtf-whats-broken-and-why",
        manual: "diagnostics",
    },
    CheckKind {
        id: "orphaned-workloads",
        findings: &["orphaned-workload-refused"],
        sources: &["orphan_refusals"],
        tests: "Reads every node's `orphaned-workload` events (the same ones `relish events` \
                shows). A host workload whose process owner died and that Bun refused to \
                stop is critical, until a later event on that node names the instance \
                again: a kill, or a restart after someone stopped it by hand. The finding \
                names the node, the reason and the process group to kill.",
        docs: "07_diagnostics.md#every-finding",
        manual: "diagnostics",
    },
    CheckKind {
        id: "last-snapshots",
        findings: &["last-snapshot-failed"],
        sources: &["last_snapshot_failures"],
        tests: "Reads every node's `stop` events. An app that stopped on a node with a \
                snapshot schedule, by `relish stop` or a forced drain, and whose last \
                snapshot failed every time is a warning, until a later event on that node \
                says the app deployed there again or somebody ran `relish snapshot \
                create`. With no such app there's no row.",
        docs: "11_images-and-volumes.md#snapshots",
        manual: "images-and-volumes",
    },
    CheckKind {
        id: "services",
        findings: &["no-backends"],
        sources: &["services"],
        tests: "For every app with a service port that wants replicas, reads how many of \
                its backends are healthy. None healthy is critical.",
        docs: "01_deploy-an-app.md#health-checks",
        manual: "deploy-an-app",
    },
    CheckKind {
        id: "standby",
        findings: &[
            "standby-stale",
            "standby-lost",
            "standby-seeding-slow",
            "standby-new-volume",
            "volume-unprotected",
            "failover-needs-recovery",
            "failover-withheld",
        ],
        // The app evidence is the replicas check's; this one adds the
        // nodes that upload archives.
        sources: &["archiving_nodes", "standby"],
        tests: "For every app with [standby], reads the leader's record of its copy: late \
                (too old for an automatic failover inside the app's max_loss, or soon to \
                be) is a warning, and so is no node holding one, a \
                first copy still on its way an hour past max_loss, and an app started \
                afresh on another node while its standby keeps the old volume. An app \
                with one replica, a managed volume and no standby, on a node whose snapshot \
                schedule uploads no archives, is a warning too.",
        docs: "11_images-and-volumes.md#standby-copies",
        manual: "images-and-volumes",
    },
    CheckKind {
        id: "replicas",
        findings: &[
            "launch-failed",
            "sidecar-refused",
            "sidecar-crash-loop",
            "sidecar-down",
            "quota-blocked",
            "volume-held-after-recovery",
            "volume-home-away",
            "volume-home-unheard",
            "volume-home-mislabelled",
            "volume-home-unreported",
            "volume-home-not-ready",
            "volume-home-cordoned",
            "volume-home-full",
            "volume-home-problem",
            "placement-label-mismatch",
            "replicas-unknown",
            "unschedulable",
            "under-replicated",
        ],
        sources: &["replicas", "mislabelled_homes", "volume_homes"],
        tests: "Compares each app's desired replicas with the instances every node reports \
                running. Fewer running is a finding that names why: the runtime refused \
                the launch (critical), the app waits for the node holding its volume, or the \
                namespace quota, the scheduler or a lost node left replicas unplaced (warning). \
                Replicas placed on a suspect or dead node that make up the shortfall \
                are unknown, not missing: a warning naming the node. A wait for a volume's node \
                says which of seven reasons applies, in the leader's words, and is critical \
                unless it normally ends by itself: the node is away, lacks a label the app \
                requires, is full, or is cordoned by an operator. A cordon that only a bun \
                upgrade, an OS rollout or a fault holds is a warning. So are a node that hasn't \
                said which labels it has, hasn't reported yet or isn't ready, which are critical \
                after a minute. When the \
                leader can't say whether an app waits, the check is unknown. A volume app that runs on \
                a node without a label it requires is a warning: it stays with its data until \
                someone moves it or changes the requirement. A running app whose sidecar the node refused to start again is a warning too, \
                and so is one whose sidecar keeps crashing (in backoff or restarting after \
                three or more restarts).",
        docs: "01_deploy-an-app.md#when-some-replicas-dont-fit",
        manual: "deploy-an-app",
    },
    CheckKind {
        id: "jobs",
        findings: &["jobs-waiting-on-nodes"],
        sources: &["job_waits"],
        tests: "Asks the leader which job runs wait because every node that could run \
                them is withheld from new work: not ready, egress enforcement degraded, \
                retired, or cordoned (by an operator, a drain, a bun upgrade, an OS \
                rollout or a node-drain fault). Each such run is a warning naming the \
                nodes and why, with every reason a cordoned node is held for and who set \
                it. With none there's no row.",
        docs: "14_batch-jobs.md#runs-waiting-for-a-node",
        manual: "batch-jobs",
    },
    CheckKind {
        // The resilience check is #631.
        id: "resilience",
        findings: &["resilience-goal-unmet"],
        sources: &["resilience"],
        tests: "Asks the leader what losing each node would do to every app: its \
                scheduler runs its placement pass with the node gone, so the answer matches \
                what it would place. An app that declares a goal under `[placement]` \
                (`survive_node_loss`, or `spread_across` a label such as `zone`) and doesn't \
                meet it is a warning naming each loss it doesn't come through: it stops \
                serving, no survivor can take a replacement, its volume is only on that \
                node, or the council loses its majority. A goal the evidence can't judge, \
                such as a node without the label, is unknown. The OK row counts the apps \
                that keep serving whichever node dies. With no app there's no row.",
        docs: "07_diagnostics.md#if-a-node-dies",
        manual: "diagnostics",
    },
    CheckKind {
        id: "health",
        findings: &["never-ready", "health-flapping"],
        sources: &[],
        tests: "Reads each instance's health phase from its node and the node's \
                `restart.never_healthy` decisions. An instance given up as never ready \
                within its `startup_timeout`, and still failed, is a warning; so is one \
                withdrawn four times in an hour without a restart. One past half its \
                startup window gives an OK row that says so. With none of those there's no \
                row.",
        docs: "07_diagnostics.md#relish-wtf-whats-broken-and-why",
        manual: "diagnostics",
    },
    CheckKind {
        // A node out of the cluster holding a rollout step is #3082.
        id: "rollouts",
        findings: &[
            "rollout-failed",
            "rollout-waiting",
            "rollout-waiting-for-drain",
        ],
        sources: &["rollout_waiting_on"],
        tests: "Reads whether an app's current spec failed to roll out on a node, which \
                holds its other nodes on the previous spec, and whether a node out of the \
                cluster holds a step of an app's rollout. Each one is a warning. \
                With none there's no row.",
        docs: "01_deploy-an-app.md#rolling-deploys",
        manual: "deploy-an-app",
    },
    CheckKind {
        // The rehearsals check is #632.
        id: "rehearsals",
        findings: &["rehearsal-failed"],
        sources: &["last_rehearsal"],
        tests: "Reads each app's last recovery rehearsal from the council. One that \
                failed is a warning, with its code and whether its scratch copy is gone. A \
                pass, one still running, or an app never rehearsed gives no row.",
        docs: "11_images-and-volumes.md#rehearsing-a-recovery",
        manual: "images-and-volumes",
    },
    CheckKind {
        id: "deploys",
        findings: &["deploy-stuck"],
        sources: &["deploys"],
        tests: "Reads every node's deploy operations. One still active after the stuck \
                threshold is a warning.",
        docs: "01_deploy-an-app.md#rolling-deploys",
        manual: "deploy-an-app",
    },
    CheckKind {
        id: "alerts",
        findings: &["alerts-firing"],
        sources: &["alerts"],
        tests: "Reads the Mayo alert rules every node evaluates. Each firing alert is a \
                warning.",
        docs: "04_observability.md#alerts",
        manual: "observability",
    },
    CheckKind {
        id: "cpu-throttling",
        findings: &["cpu-throttling"],
        sources: &["cpu_throttling"],
        tests: "Reads each instance's stored CPU throttling counters over the last 20 \
                minutes and adds them up per app, minute by minute. Throttled in 25% of \
                its periods over the last 5 minutes, and at every minute for 15, is a \
                warning: the app wants more CPU than its limit. A CPU autoscaler with \
                room makes it an OK row instead.",
        docs: "07_diagnostics.md#every-finding",
        manual: "diagnostics",
    },
    CheckKind {
        id: "latency",
        findings: &["latency-knee"],
        sources: &["latency"],
        tests: "Reads each instance's stored latency histogram over the last 20 minutes, \
                adds them up per app minute by minute, and groups the minutes into five \
                rate bands. A busiest band of 3 minutes or more whose p99 is 3 times the \
                quieter half's, twice what the extra load explains and at least 100 ms is \
                a warning: latency takes off at that rate.",
        docs: "07_diagnostics.md#every-finding",
        manual: "diagnostics",
    },
];

/// The check an OK row, finding id or UNKNOWN source belongs to.
pub fn check_for(id: &str) -> Option<&'static CheckKind> {
    CHECKS
        .iter()
        .find(|check| check.id == id || check.findings.contains(&id) || check.sources.contains(&id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relish::manual::assets::chapters;
    use crate::relish::manual::find_chapter;
    use crate::relish::wtf::findings::FINDINGS;

    #[test]
    fn every_finding_belongs_to_exactly_one_check() {
        for kind in FINDINGS {
            let owners: Vec<&str> = CHECKS
                .iter()
                .filter(|check| check.findings.contains(&kind.id))
                .map(|check| check.id)
                .collect();
            assert_eq!(owners.len(), 1, "{} belongs to {owners:?}", kind.id);
        }
        for check in CHECKS {
            for id in check.findings {
                assert!(
                    FINDINGS.iter().any(|kind| kind.id == *id),
                    "{} lists unknown finding {id}",
                    check.id
                );
            }
        }
    }

    #[test]
    fn every_check_explains_itself_and_names_a_manual_section() {
        let chapters = chapters();
        for check in CHECKS {
            assert!(check.tests.len() > 40, "{} needs an explanation", check.id);
            let index = find_chapter(&chapters, check.manual)
                .unwrap_or_else(|_| panic!("{}: no chapter {}", check.id, check.manual));
            let (file, section) = check.docs.split_once('#').expect("docs names a section");
            let chapter = chapters
                .iter()
                .find(|chapter| chapter.file == file)
                .unwrap_or_else(|| panic!("{}: no chapter file {file}", check.id));
            assert_eq!(
                chapters[index].file, file,
                "{}: `relish manual {}` opens another chapter than its docs link",
                check.id, check.manual
            );
            let headings = crate::relish::agent::manual::anchors(&chapter.markdown);
            assert!(
                headings.iter().any(|heading| heading == section),
                "{}: {file} has no heading #{section}",
                check.id
            );
        }
    }

    #[test]
    fn every_unknown_source_belongs_to_a_check() {
        let inputs = crate::relish::wtf::diagnose::tests::unknown_inputs();
        let report = crate::relish::wtf::diagnose(&inputs);
        assert!(!report.unknown.is_empty());
        for unknown in &report.unknown {
            assert!(
                check_for(&unknown.source).is_some(),
                "UNKNOWN source {} belongs to no check",
                unknown.source
            );
        }
    }

    #[test]
    fn every_ok_row_names_a_check() {
        let report =
            crate::relish::wtf::diagnose(&crate::relish::wtf::diagnose::tests::healthy_inputs());
        for ok in &report.ok {
            assert!(
                CHECKS.iter().any(|check| check.id == ok.id),
                "OK row {} is no check",
                ok.id
            );
        }
    }

    #[test]
    fn ids_and_sources_are_never_shared_between_checks() {
        let mut seen = std::collections::BTreeMap::new();
        for check in CHECKS {
            let mut names: Vec<&str> = vec![check.id];
            names.extend(check.findings);
            names.extend(check.sources);
            names.sort_unstable();
            names.dedup();
            for name in names {
                if let Some(other) = seen.insert(name, check.id) {
                    panic!("{name} is in both {other} and {}", check.id);
                }
            }
        }
    }
}
