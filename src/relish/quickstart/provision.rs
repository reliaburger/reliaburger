//! Reproducible VM and node configuration for the managed laptop cluster.

use std::net::Ipv4Addr;

use crate::config::node::{NodeConfig, NodeProfile};
use anyhow::{Result, bail};

/// Generate an isolated VM using an already verified local Ubuntu image.
pub fn vm_config(
    image: &str,
    arch: &str,
    api_port: u16,
    ingress_port: Option<u16>,
    registry_port: Option<u16>,
    profile: NodeProfile,
) -> Result<String> {
    if !matches!(arch, "aarch64" | "x86_64") {
        bail!("unsupported VM architecture");
    }
    let mut forwards = vec![serde_json::json!({
        "guestPort":9117, "hostPort":api_port, "hostIP":"127.0.0.1"
    })];
    if let Some(port) = ingress_port {
        forwards.push(serde_json::json!({"guestPort":80,"hostPort":port,"hostIP":"127.0.0.1"}));
    }
    if let Some(port) = registry_port {
        forwards.push(serde_json::json!({"guestPort":5050,"hostPort":port,"hostIP":"127.0.0.1"}));
    }
    // Lima otherwise forwards every listening guest port automatically.
    forwards.push(serde_json::json!({
        "guestPortRange":[1,65535], "guestIP":"0.0.0.0", "proto":"any", "ignore":true
    }));
    let value = serde_json::json!({
        "vmType": if cfg!(target_os="macos") {"vz"} else {"qemu"},
        "arch":arch,
        "images":[{"location":image,"arch":arch}],
        "cpus":2,"memory":vm_memory(profile),"disk":"10GiB",
        "mounts":[],
        "containerd":{"system":false,"user":false},
        "networks":[{"lima":"user-v2"}],
        "portForwards":forwards,
        "provision":[{"mode":"system","script": format!(
            "#!/bin/bash\nset -eu\nexport DEBIAN_FRONTEND=noninteractive\n{}{}{}{}{}{}{}",
            // Lima changes the user manager during first boot. Reconnect logind
            // after that transition so subsequent PAM sessions do not stall.
            // A graceful stop sometimes spins until systemd's 90 s stop
            // timeout kills it, stalling boot. Kill it straight away instead.
            "systemctl kill --signal=SIGKILL systemd-logind.service || true\n\
             systemctl restart systemd-logind.service\n",
            ONE_CLOCK_SOURCE,
            KEEP_LOCKED_CODE_MAPPED,
            NO_AUTOMATIC_UPDATES,
            install_missing_packages(&super::artifacts::guest_image_pins()?.packages)?,
            match profile {
                NodeProfile::Standard => "",
                NodeProfile::Lite => LITE_CONNTRACK_TABLE,
            },
            "install -d -m 700 /etc/reliaburger\n")
        }]
    });
    Ok(yaml_serde::to_string(&value)?)
}

/// Shell that gives a lite VM a 65,536-entry connection-tracking table.
///
/// The kernel sizes the table from memory: 7,680 entries on a 1 GiB VM, half
/// a 2 GiB one's. On one lite node the tour's apps hold about 6,000
/// connections in `TIME_WAIT` (two minutes each), and with Bun's own and DNS
/// traffic the table filled and the kernel dropped packets (#2561). A full
/// table costs about 20 MB of kernel memory. The module usually loads later,
/// when Bun sets up its firewall and container networking, so the module
/// option sets the size then; the `sysctl` covers a module already loaded.
const LITE_CONNTRACK_TABLE: &str = "echo 'options nf_conntrack hashsize=65536' | tee /etc/modprobe.d/reliaburger-conntrack.conf >/dev/null\n\
     if [ -e /proc/sys/net/netfilter/nf_conntrack_max ]; then\n  \
     echo 65536 | tee /sys/module/nf_conntrack/parameters/hashsize >/dev/null || true\n  \
     sysctl -qw net.netfilter.nf_conntrack_max=65536\n\
     fi\n";

/// A quickstart VM's memory: 2 GiB, or 1 GiB on the lite profile (#2561).
fn vm_memory(profile: NodeProfile) -> &'static str {
    match profile {
        NodeProfile::Standard => "2GiB",
        NodeProfile::Lite => "1GiB",
    }
}

/// Shell that leaves the guest's wall clock to Lima's guest agent alone.
///
/// Lima's host agent (2.1 and 2.2 alike) sets the guest clock to the host's every 10 s
/// whenever they differ by more than 100 ms, and has no setting to turn
/// that off. With systemd-timesyncd also running, the two fought: timesyncd
/// slewed the clock forward at its +500 ppm limit and the agent stepped it
/// back every 10 s (#608). Ubuntu 26.04 replaced timesyncd with chrony,
/// which would fight the agent the same way. The release image ships its
/// time daemon disabled; this covers the stock Ubuntu image of development
/// runs, whichever daemon it has.
const ONE_CLOCK_SOURCE: &str = "for service in chrony.service systemd-timesyncd.service; do\n  \
     if systemctl cat \"$service\" >/dev/null 2>&1; then\n    \
     systemctl disable --now \"$service\"\n  fi\ndone\n";

/// Shell that stops memory compaction moving locked pages (#3012).
///
/// Bun locks its code in memory so the agent loop never waits on the disk
/// for an instruction. With the kernel's default
/// `vm.compact_unevictable_allowed = 1`, compaction splits a large
/// page-cache folio of that code it can't move whole, the split unmaps the
/// pieces despite the lock, and reclaim takes them: in a 2 GiB guest under
/// load, 55 MB of Bun's 129 MB of locked code went in 15 minutes, and each
/// page came back through a disk read on an instruction fetch. With 0 none
/// did. The file keeps it across reboots; `sysctl -e` skips the key on a
/// kernel built without compaction, which has no such setting.
/// `image/tests/test_sysctl.py` checks it against the appliance's file.
const KEEP_LOCKED_CODE_MAPPED: &str = "echo 'vm.compact_unevictable_allowed = 0' | tee /etc/sysctl.d/60-reliaburger-memory.conf >/dev/null\n\
     sysctl -q -e -p /etc/sysctl.d/60-reliaburger-memory.conf\n";

/// Shell that stops Ubuntu updating and restarting services on its own.
///
/// Ubuntu's defaults run unattended-upgrades from `apt-daily-upgrade.timer`,
/// and needrestart then restarts every service whose libraries changed. In a
/// power-cut endurance run a libc upgrade restarted Bun mid-run (#2274): an
/// unexplained API outage for a tester, and an apt run that a laptop sleep or
/// hard stop could interrupt. The VM is disposable and rebuilt from the
/// pinned image each release, so updates arrive with releases instead. The
/// release image ships these masked; this covers stock images and VMs made
/// from older image versions. Masking a unit that isn't installed still
/// works; stopping one doesn't, hence `|| true`. needrestart, where present,
/// only lists what it would restart.
const NO_AUTOMATIC_UPDATES: &str = "systemctl mask apt-daily.timer apt-daily-upgrade.timer unattended-upgrades.service\n\
     systemctl stop apt-daily.timer apt-daily-upgrade.timer unattended-upgrades.service || true\n\
     if dpkg-query -W -f='${db:Status-Abbrev}\\n' needrestart 2>/dev/null | grep -q '^ii'; then\n  \
     install -d -m 755 /etc/needrestart/conf.d\n  \
     echo \"\\$nrconf{restart} = 'l';\" | tee /etc/needrestart/conf.d/50-reliaburger.conf >/dev/null\n\
     fi\n";

/// Shell that installs the node packages unless the image already has them.
///
/// The release image has them baked in, so its VMs never touch apt. A stock
/// Ubuntu image (development runs) installs them at first boot, which costs
/// 15–40 s of `apt-get update` and downloads from Ubuntu's mirrors.
fn install_missing_packages(packages: &[String]) -> Result<String> {
    let valid = |name: &String| {
        !name.is_empty()
            && name.bytes().all(|byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"+-.".contains(&byte)
            })
    };
    if packages.is_empty() || !packages.iter().all(valid) {
        bail!("guest package pins must be plain Debian package names");
    }
    let list = packages.join(" ");
    // `dpkg-query` prints nothing for a package it has never heard of, so
    // count the installed ones rather than looking for a missing one.
    Ok(format!(
        "installed=$(dpkg-query -W -f='${{db:Status-Abbrev}}\\n' {list} 2>/dev/null | grep -c '^ii' || true)\n\
         if [ \"$installed\" -ne {count} ]; then\n  \
         apt-get update -qq\n  apt-get install -y -qq {list}\nfi\n",
        count = packages.len()
    ))
}

/// Generate a node config with pinned identity paths and authenticated transport.
pub fn node_config(
    cluster: &str,
    name: &str,
    address: Ipv4Addr,
    seed: Option<Ipv4Addr>,
    peers: &[Ipv4Addr],
    profile: NodeProfile,
) -> Result<String> {
    let mut config = base_config(cluster, name, address, seed, peers, profile)?;
    // A laptop VM has a 10 GiB disk; the node default assumes a server's.
    config.images.build_cache_max_bytes = LAPTOP_BUILD_CACHE_MAX_BYTES;
    config.testing = laptop_test_policy();
    Ok(toml::to_string_pretty(&config)?)
}

/// The configuration for a node on a machine reached over SSH.
///
/// Unlike a laptop VM it keeps the protected test policy and the server build
/// cache, and `operator` is admitted to the API port so `relish` works from the
/// machine that ran setup.
pub fn server_node_config(
    cluster: &str,
    name: &str,
    address: Ipv4Addr,
    seed: Option<Ipv4Addr>,
    peers: &[Ipv4Addr],
    operator: Option<Ipv4Addr>,
    profile: NodeProfile,
) -> Result<String> {
    let mut config = base_config(cluster, name, address, seed, peers, profile)?;
    config.security.operator_cidrs = operator.iter().map(|ip| format!("{ip}/32")).collect();
    Ok(toml::to_string_pretty(&config)?)
}

fn base_config(
    cluster: &str,
    name: &str,
    address: Ipv4Addr,
    seed: Option<Ipv4Addr>,
    peers: &[Ipv4Addr],
    profile: NodeProfile,
) -> Result<NodeConfig> {
    let mut config = NodeConfig::default();
    config.resources.profile = profile;
    if profile == NodeProfile::Lite {
        // A sixth of the samples and scrapes of the default ten seconds.
        config.metrics.collection_interval_secs = LITE_METRICS_INTERVAL_SECS;
        config.metrics.app_scrape_interval_secs = LITE_METRICS_INTERVAL_SECS;
    }
    config.node.name = Some(name.to_owned());
    config.cluster.name = cluster.to_owned();
    config.cluster.validate()?;
    config.cluster.join = seed.into_iter().map(|ip| format!("{ip}:9443")).collect();
    config.network.advertise_address = Some(address.to_string());
    config.security.require_mtls = true;
    config.security.bootstrap_peers = peers.iter().map(ToString::to_string).collect();
    config.security.allow_insecure_cluster = false;
    config.security.identity_dir = Some("/etc/reliaburger/identity".into());
    config.security.master_key_path = Some("/etc/reliaburger/master.key".into());
    if seed.is_none() {
        config.security.bootstrap_path = Some("/etc/reliaburger/security-bootstrap.json".into());
    }
    config.ebpf.enabled = true;
    config.dns.enabled = true;
    config.dns.listen = format!("{address}:53");
    config.ingress.enabled = true;
    Ok(config)
}

/// How often a lite node samples itself and scrapes its apps (#2561).
pub const LITE_METRICS_INTERVAL_SECS: u64 = 60;

/// The Buildah base-image cache a quickstart node keeps between builds:
/// room for the tour's Go image (about 880 MiB on disk) and a second base
/// image beside it, still small for a 10 GiB disk.
pub const LAPTOP_BUILD_CACHE_MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// The fault policy every quickstart node serves (decision D3).
///
/// A laptop cluster is a throwaway development cluster, and breaking it on
/// purpose is half the point of having one. So it admits workload faults
/// (kill, pause, CPU, memory, network) and node faults (`node-kill`,
/// `node-drain`), which the quorum and leader rails still guard and which
/// expire on their own. It leaves out node pressure, which could starve a
/// 2 GiB VM's own control plane, external path probes, and isolated test
/// workloads. Server installs keep the protected default: a missing
/// `[testing]` section still means `unknown`, which allows nothing.
pub fn laptop_test_policy() -> crate::testkit::safety::ClusterTestPolicy {
    use crate::testkit::safety::{ClusterSafetyClass, ClusterTestPolicy, OperationPermission};
    ClusterTestPolicy {
        safety_class: ClusterSafetyClass::Development,
        allowed_operations: [
            OperationPermission::InjectWorkloadFaults,
            OperationPermission::InjectAgentWorkloadFaults,
            OperationPermission::AlterNodeState,
        ]
        .into(),
        ..ClusterTestPolicy::default()
    }
}

/// One line describing a node's live fault policy, for `relish local status`.
pub fn describe_test_policy(policy: &crate::testkit::safety::ClusterTestPolicy) -> String {
    let class = serde_json::to_value(policy.safety_class)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_else(|| "unknown".to_string());
    if policy.allowed_operations.is_empty() {
        return format!("fault policy: {class}; faults are refused");
    }
    let operations: Vec<String> = policy
        .allowed_operations
        .iter()
        .map(ToString::to_string)
        .collect();
    format!("fault policy: {class}; allows {}", operations.join(", "))
}

/// Guest service supervised and restarted by systemd; logs go to its journal.
pub const SERVICE: &str = "[Unit]\nDescription=Reliaburger node\nAfter=network-online.target\nWants=network-online.target\n\n[Service]\nType=simple\nExecStartPre=/bin/sh -ec 'mountpoint -q /sys/fs/bpf || mount -t bpf bpf /sys/fs/bpf'\nExecStart=/usr/local/bin/bun --cluster --runtime runc --config /etc/reliaburger/node.toml --listen 0.0.0.0:9117\nRestart=always\nRestartSec=2\nOOMScoreAdjust=-900\nLimitNOFILE=1048576\nKillMode=process\nTimeoutStopSec=30\n\n[Install]\nWantedBy=multi-user.target\n";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::node::NodeProfile::{Lite, Standard};

    #[test]
    fn service_restarts_leave_durable_owners_running() {
        // Owners outlive Bun by design; `mixed` or `control-group` would
        // SIGKILL them on every restart and leave their records unowned.
        assert!(SERVICE.contains("\nKillMode=process\n"), "{SERVICE}");
        assert!(!SERVICE.contains("KillMode=mixed"));
    }

    #[test]
    fn service_unit_sets_oom_score_adjust() {
        // Under memory pressure the kernel must pick a container before Bun,
        // or discovery map updates stall for every workload (#700).
        assert!(SERVICE.contains("\nOOMScoreAdjust=-900\n"), "{SERVICE}");
        assert!(SERVICE.contains("\nRestartSec=2\n"), "{SERVICE}");
    }

    #[test]
    fn service_restarts_bun_even_after_a_clean_exit() {
        // A release that exits 0 while its upgrade is being verified (or a
        // stray SIGTERM) would leave the node down under `on-failure`, and
        // the automatic revert only runs when bun starts again.
        assert!(SERVICE.contains("\nRestart=always\n"), "{SERVICE}");
    }

    #[test]
    fn managed_vm_has_no_host_mounts_and_only_explicit_loopback_forwards() {
        let yaml = vm_config(
            "/private/cache/ubuntu.img",
            "aarch64",
            19117,
            Some(18080),
            Some(15050),
            Standard,
        )
        .unwrap();
        let value: yaml_serde::Value = yaml_serde::from_str(&yaml).unwrap();
        assert_eq!(value["mounts"].as_sequence().unwrap().len(), 0);
        assert_eq!(value["containerd"]["user"], false);
        assert_eq!(value["containerd"]["system"], false);
        let forwards = value["portForwards"].as_sequence().unwrap();
        assert_eq!(forwards.len(), 4);
        assert_eq!(forwards[2]["guestPort"], 5050);
        assert_eq!(forwards[2]["hostPort"], 15050);
        assert_eq!(forwards[2]["hostIP"], "127.0.0.1");
        assert_eq!(forwards[0]["hostIP"], "127.0.0.1");
        assert_eq!(forwards[0]["hostPort"], 19117);
        assert_eq!(forwards[1]["hostPort"], 18080);
        assert_eq!(forwards[3]["ignore"], true);
        assert_eq!(forwards[3]["proto"], "any");
        assert_eq!(forwards[3]["guestIP"], "0.0.0.0");
        assert_eq!(value["networks"][0]["lima"], "user-v2");
    }

    /// #2561: a lite VM is half the size of a standard one.
    #[test]
    fn a_lite_vm_has_1_gib_and_a_standard_one_2() {
        let memory = |profile| {
            let yaml = vm_config(
                "/private/cache/ubuntu.img",
                "aarch64",
                19117,
                None,
                None,
                profile,
            )
            .unwrap();
            let value: yaml_serde::Value = yaml_serde::from_str(&yaml).unwrap();
            (
                value["memory"].as_str().unwrap().to_string(),
                value["cpus"].as_u64().unwrap(),
            )
        };
        assert_eq!(memory(Standard), ("2GiB".to_string(), 2));
        assert_eq!(memory(Lite), ("1GiB".to_string(), 2));
    }

    /// #2561: a 1 GiB VM gets half a 2 GiB one's connection-tracking table
    /// (7,680 entries), and the tour's traffic filled it on one lite node:
    /// the kernel dropped packets. A lite VM raises it; a standard one
    /// keeps the kernel's default.
    #[test]
    fn a_lite_vm_raises_the_connection_tracking_table() {
        let script = |profile| {
            let yaml = vm_config(
                "/private/cache/ubuntu.img",
                "aarch64",
                19117,
                None,
                None,
                profile,
            )
            .unwrap();
            let value: yaml_serde::Value = yaml_serde::from_str(&yaml).unwrap();
            value["provision"][0]["script"]
                .as_str()
                .unwrap()
                .to_string()
        };
        let lite = script(Lite);
        assert!(
            lite.contains("options nf_conntrack hashsize=65536"),
            "{lite}"
        );
        assert!(
            lite.contains("net.netfilter.nf_conntrack_max=65536"),
            "{lite}"
        );
        assert!(!script(Standard).contains("nf_conntrack"));
    }

    /// #2561: a lite node's config names the profile and samples metrics
    /// once a minute; a standard one says neither, on either setup path.
    #[test]
    fn a_lite_node_config_names_its_profile_and_samples_metrics_once_a_minute() {
        use crate::config::node::{MetricsSection, NodeConfig, NodeProfile};
        let address = "192.168.104.2".parse().unwrap();
        let laptop = |profile| node_config("laptop", "rb-1", address, None, &[], profile).unwrap();
        let server = |profile| {
            server_node_config("servers", "rb-1", address, None, &[], None, profile).unwrap()
        };
        for text in [laptop(Lite), server(Lite)] {
            assert!(text.contains("profile = \"lite\""), "{text}");
            let node = NodeConfig::parse(&text).unwrap();
            assert_eq!(node.resources.profile, NodeProfile::Lite);
            assert_eq!(node.metrics.collection_interval_secs, 60);
            assert_eq!(node.metrics.app_scrape_interval_secs, 60);
            // The reservation stays: the OS and Bun need it on any node.
            assert_eq!(node.resources.reserved_memory, "512Mi");
        }
        for text in [laptop(Standard), server(Standard)] {
            assert!(!text.contains("profile"), "{text}");
            let node = NodeConfig::parse(&text).unwrap();
            assert_eq!(
                node.metrics.collection_interval_secs,
                MetricsSection::default().collection_interval_secs
            );
        }
    }

    #[test]
    fn provisioning_never_waits_for_a_graceful_logind_stop() {
        let yaml = vm_config(
            "/private/cache/ubuntu.img",
            "aarch64",
            19117,
            None,
            None,
            Standard,
        )
        .unwrap();
        let value: yaml_serde::Value = yaml_serde::from_str(&yaml).unwrap();
        let script = value["provision"][0]["script"].as_str().unwrap();
        let kill = script
            .find("systemctl kill --signal=SIGKILL systemd-logind.service")
            .unwrap();
        let restart = script
            .find("systemctl restart systemd-logind.service")
            .unwrap();
        assert!(kill < restart, "{script}");
    }

    /// What the generated provision script asked of `apt-get`, `systemctl`
    /// and `sysctl`, and what it wrote through `tee`: the target path, then
    /// each line written.
    #[cfg(unix)]
    struct Provisioned {
        apt: Vec<String>,
        systemctl: Vec<String>,
        written: Vec<String>,
        sysctl: Vec<String>,
    }

    /// Run the generated provision script with stub system tools and
    /// record every `apt-get` and `systemctl` invocation. `missing` is a
    /// package the stub `dpkg-query` has never heard of.
    ///
    /// The stubs are shell functions defined ahead of the script, not files
    /// on `PATH`: macOS assesses every newly written executable on its first
    /// launch, one at a time across the host, so fresh stub files could wait
    /// out nextest's limit behind another process's large binary (#762).
    #[cfg(unix)]
    fn run_provisioning(missing: Option<&str>) -> Provisioned {
        let yaml = vm_config(
            "/private/cache/guest.qcow2",
            "aarch64",
            19117,
            None,
            None,
            Standard,
        )
        .unwrap();
        let value: yaml_serde::Value = yaml_serde::from_str(&yaml).unwrap();
        let script = value["provision"][0]["script"].as_str().unwrap();
        let logs = tempfile::tempdir().unwrap();
        let apt_log = logs.path().join("apt.log");
        let systemctl_log = logs.path().join("systemctl.log");
        let tee_log = logs.path().join("tee.log");
        let sysctl_log = logs.path().join("sysctl.log");
        let stubs = "dpkg-query() { for arg in \"$@\"; do case \"$arg\" in -*) ;; \"$MISSING\") ;; *) echo 'ii ' ;; esac; done; }\n\
                     apt-get() { echo \"$*\" >> \"$APT_LOG\"; }\n\
                     systemctl() { echo \"$*\" >> \"$SYSTEMCTL_LOG\"; }\n\
                     install() { true; }\n\
                     tee() { echo \"$*\" >> \"$TEE_LOG\"; cat >> \"$TEE_LOG\"; }\n\
                     sysctl() { echo \"$*\" >> \"$SYSCTL_LOG\"; }\n";
        let status = std::process::Command::new("bash")
            .arg("-c")
            .arg(format!("{stubs}{script}"))
            .env("PATH", "/usr/bin:/bin")
            .env("MISSING", missing.unwrap_or(""))
            .env("APT_LOG", &apt_log)
            .env("SYSTEMCTL_LOG", &systemctl_log)
            .env("TEE_LOG", &tee_log)
            .env("SYSCTL_LOG", &sysctl_log)
            .status()
            .unwrap();
        assert!(status.success());
        let lines = |path: &std::path::Path| {
            std::fs::read_to_string(path)
                .map(|text| text.lines().map(str::to_string).collect())
                .unwrap_or_default()
        };
        Provisioned {
            apt: lines(&apt_log),
            systemctl: lines(&systemctl_log),
            written: lines(&tee_log),
            sysctl: lines(&sysctl_log),
        }
    }

    #[cfg(unix)]
    #[test]
    fn provisioning_a_baked_image_never_runs_apt() {
        assert!(run_provisioning(None).apt.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn provisioning_a_stock_image_installs_every_node_package() {
        let calls = run_provisioning(Some("uidmap")).apt;
        let packages = crate::relish::quickstart::artifacts::guest_image_pins()
            .unwrap()
            .packages
            .join(" ");
        assert_eq!(
            calls,
            vec![
                "update -qq".to_string(),
                format!("install -y -qq {packages}")
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn provisioning_leaves_the_guest_clock_to_the_lima_guest_agent() {
        // Lima's guest agent steps the clock to the host's every 10 s and
        // can't be switched off; timesyncd slewing the other way made the
        // two fight, stepping the clock back every 10 s (#608). Ubuntu
        // 26.04 runs chrony instead, which would fight the agent the same way.
        let calls = run_provisioning(None).systemctl;
        for service in ["chrony.service", "systemd-timesyncd.service"] {
            assert!(
                calls
                    .iter()
                    .any(|call| call == &format!("disable --now {service}")),
                "{service}: {calls:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn provisioning_masks_automatic_updates_before_touching_apt() {
        // unattended-upgrades upgraded libc in a quickstart guest and
        // needrestart restarted Bun with it (#2274). The guest gets its
        // updates from the next release's image instead.
        let calls = run_provisioning(None).systemctl;
        assert!(
            calls.contains(
                &"mask apt-daily.timer apt-daily-upgrade.timer unattended-upgrades.service"
                    .to_string()
            ),
            "{calls:?}"
        );
        let yaml = vm_config(
            "/private/cache/guest.qcow2",
            "aarch64",
            19117,
            None,
            None,
            Standard,
        )
        .unwrap();
        let mask = yaml.find("systemctl mask apt-daily.timer").unwrap();
        assert!(mask < yaml.find("apt-get update").unwrap());
    }

    /// The lines `tee` wrote to `path`, from a [`Provisioned::written`] log
    /// of one path line followed by its contents.
    #[cfg(unix)]
    fn written_to(written: &[String], path: &str) -> Vec<String> {
        let Some(start) = written.iter().position(|line| line == path) else {
            return Vec::new();
        };
        written[start + 1..]
            .iter()
            .take_while(|line| !line.starts_with('/'))
            .cloned()
            .collect()
    }

    #[cfg(unix)]
    #[test]
    fn provisioning_sets_needrestart_to_list_only() {
        let written = run_provisioning(None).written;
        assert_eq!(
            written_to(&written, "/etc/needrestart/conf.d/50-reliaburger.conf"),
            vec!["$nrconf{restart} = 'l';".to_string()]
        );
    }

    #[cfg(unix)]
    #[test]
    fn provisioning_writes_no_needrestart_config_without_needrestart() {
        let written = run_provisioning(Some("needrestart")).written;
        assert!(
            !written
                .iter()
                .any(|line| line.starts_with("/etc/needrestart")),
            "{written:?}"
        );
    }

    /// Where provisioning writes the guest's memory setting, the name the
    /// appliance image ships in `/usr/lib/sysctl.d`.
    const MEMORY_SYSCTL_FILE: &str = "/etc/sysctl.d/60-reliaburger-memory.conf";

    /// #3012: with compaction allowed to move locked pages, Bun's locked
    /// code was unmapped and paged out under memory pressure. The guest
    /// turns that off now and for every boot after.
    #[cfg(unix)]
    #[test]
    fn provisioning_stops_compaction_moving_locked_code() {
        let provisioned = run_provisioning(None);
        assert_eq!(
            written_to(&provisioned.written, MEMORY_SYSCTL_FILE),
            vec!["vm.compact_unevictable_allowed = 0".to_string()]
        );
        assert_eq!(
            provisioned.sysctl,
            vec![format!("-q -e -p {MEMORY_SYSCTL_FILE}")]
        );
    }

    #[test]
    fn guest_package_pins_cannot_inject_shell() {
        assert!(install_missing_packages(&["runc".into(), "x; reboot".into()]).is_err());
        assert!(install_missing_packages(&[]).is_err());
        assert!(install_missing_packages(&["libc6".into(), "g++".into()]).is_ok());
    }

    #[test]
    fn node_config_enforces_authenticated_cluster_and_linux_dataplane() {
        let first = node_config(
            "laptop",
            "rb-laptop-123-1",
            "192.168.104.2".parse().unwrap(),
            None,
            &["192.168.104.3".parse().unwrap()],
            Standard,
        )
        .unwrap();
        let node: crate::config::node::NodeConfig = toml::from_str(&first).unwrap();
        assert!(node.security.require_mtls);
        assert_eq!(
            node.security.bootstrap_peers,
            vec!["192.168.104.3".to_string()]
        );
        assert!(!node.security.allow_insecure_cluster);
        assert!(node.security.bootstrap_path.is_some());
        assert!(node.ebpf.enabled);
        assert!(node.dns.enabled);
        assert_eq!(node.dns.listen, "192.168.104.2:53");
        assert!(node.ingress.enabled);
        assert_eq!(node.images.build_cache_max_bytes, 2 * 1024 * 1024 * 1024);
        let peer = node_config(
            "laptop",
            "rb-laptop-123-2",
            "192.168.104.3".parse().unwrap(),
            Some("192.168.104.2".parse().unwrap()),
            &["192.168.104.2".parse().unwrap()],
            Standard,
        )
        .unwrap();
        let node: crate::config::node::NodeConfig = toml::from_str(&peer).unwrap();
        assert!(node.security.bootstrap_path.is_none());
        assert_eq!(node.cluster.join, vec!["192.168.104.2:9443"]);
    }

    #[test]
    fn laptop_nodes_admit_workload_and_node_faults_but_not_pressure() {
        use crate::sesame::types::ApiRole;
        use crate::testkit::safety::{OperationAuthorisation, OperationPermission};

        let text = node_config(
            "laptop",
            "rb-laptop-123-1",
            "192.168.104.2".parse().unwrap(),
            None,
            &[],
            Standard,
        )
        .unwrap();
        assert!(text.contains("[testing]"), "{text}");
        assert!(text.contains("safety_class = \"development\""), "{text}");
        let node: crate::config::node::NodeConfig = toml::from_str(&text).unwrap();
        node.testing.validate().unwrap();
        let admin = OperationAuthorisation {
            principal: "laptop",
            role: ApiRole::Admin,
            acknowledged: true,
        };
        for allowed in [
            OperationPermission::InjectWorkloadFaults,
            OperationPermission::InjectAgentWorkloadFaults,
            OperationPermission::AlterNodeState,
        ] {
            assert!(node.testing.authorise(allowed, &admin).is_ok(), "{allowed}");
        }
        for refused in [
            OperationPermission::SaturateCapacity,
            OperationPermission::ProbeExternalDestination,
            OperationPermission::ProvisionIsolatedWorkloads,
        ] {
            assert!(
                node.testing.authorise(refused, &admin).is_err(),
                "{refused}"
            );
        }
        // Consent is still required: the policy grants permission, not intent.
        let unacknowledged = OperationAuthorisation {
            acknowledged: false,
            ..admin
        };
        assert!(
            node.testing
                .authorise(OperationPermission::InjectWorkloadFaults, &unacknowledged)
                .is_err()
        );
    }

    #[test]
    fn local_status_describes_the_live_fault_policy() {
        assert_eq!(
            describe_test_policy(&laptop_test_policy()),
            "fault policy: development; allows inject_workload_faults, \
             inject_agent_workload_faults, alter_node_state"
        );
        assert_eq!(
            describe_test_policy(&crate::testkit::safety::ClusterTestPolicy::default()),
            "fault policy: unknown; faults are refused"
        );
    }
}
