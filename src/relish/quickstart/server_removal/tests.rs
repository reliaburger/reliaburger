use super::*;
use crate::relish::quickstart::ssh::test_support::{
    HOST_KEY_CHECKS, HOST_KEYS, OTHER_TYPE, REINSTALLED,
};
use crate::relish::quickstart::state::ClusterSpec;
use std::os::unix::fs::PermissionsExt;

/// A machine's root for these tests: the fake `ssh` swaps it for each
/// destination's own directory, so every machine has its own files.
const MACHINE: &str = "@MACHINE@";

/// Machines reached through a stand-in `ssh`. Each destination is a
/// directory under `base` holding its files, plus `.stub/`, where stand-ins
/// for `systemctl`, `nft`, `iptables`, `findmnt` and `umount` keep their
/// state and log what they were asked.
struct Machines {
    base: tempfile::TempDir,
    ssh: Ssh,
}

fn stub(directory: &Path, name: &str, body: &str) {
    let path = directory.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

impl Machines {
    fn new() -> Self {
        let base = tempfile::tempdir().unwrap();
        let bin = base.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        stub(&bin, "systemctl", r#"echo "systemctl $*" >> "$STUB/log""#);
        stub(
            &bin,
            "nft",
            r#"case "$1 $2" in
"list tables") cat "$STUB/tables" 2>/dev/null ;;
"delete table") echo "nft $*" >> "$STUB/log"
    grep -vx "table $3 $4" "$STUB/tables" > "$STUB/tables.next"
    mv "$STUB/tables.next" "$STUB/tables" ;;
esac"#,
        );
        stub(
            &bin,
            "iptables",
            r#"[ "$1" = -C ] && [ -e "$STUB/forwarding" ] && exit 0
[ "$1" = -D ] && echo "iptables $*" >> "$STUB/log" && [ -e "$STUB/forwarding" ] && rm "$STUB/forwarding" && exit 0
exit 1"#,
        );
        stub(&bin, "findmnt", r#"cat "$STUB/mounts" 2>/dev/null"#);
        stub(
            &bin,
            "umount",
            r#"target=$1; [ "$1" = -l ] && target=$2
grep -qx "$target" "$STUB/busy" 2>/dev/null && exit 32
grep -vx "$target" "$STUB/mounts" > "$STUB/mounts.next"
mv "$STUB/mounts.next" "$STUB/mounts""#,
        );
        // Skip ssh's options, then run the remote command with this
        // destination's directory as its root. A destination with a `down`
        // file refuses the login, as an unreachable machine does. Host keys
        // are checked as OpenSSH does (`HOST_KEY_CHECKS`): `known_hosts`
        // records machines a, b and c, `offered/<host>` is each one's key,
        // and `StrictHostKeyChecking=accept-new` records an unknown one
        // (#2557, gap 1).
        let script = base.path().join("ssh");
        std::fs::write(
            &script,
            format!(
                r#"keys={base}
{HOST_KEY_CHECKS}
accept=no
config=no
while [ "$1" != -- ]; do
    case "$1" in
        -G) config=yes;;
        StrictHostKeyChecking=accept-new) accept=yes;;
    esac
    shift
done
host=${{2#*@}}
machine={base}/$host
[ $config = yes ] && {{ ssh_config "$host"; exit 0; }}
[ -e "$machine.down" ] && {{ echo "connection refused" >&2; exit 255; }}
check_host_key "$host" $accept || exit 255
export STUB=$machine/.stub PATH={bin}:$PATH
command=$(printf '%s' "$3" | sed "s#{MACHINE}#$machine#g")
sudo() {{ shift; "$@"; }}
eval "$command"
"#,
                base = base.path().display(),
                bin = bin.display(),
            ),
        )
        .unwrap();
        std::fs::create_dir(base.path().join("offered")).unwrap();
        let mut known_hosts = String::new();
        for (host, (key, _)) in ["a", "b", "c"].into_iter().zip(HOST_KEYS) {
            std::fs::write(base.path().join("offered").join(host), key).unwrap();
            known_hosts.push_str(&format!("{host} {key}\n"));
        }
        std::fs::write(base.path().join("known_hosts"), known_hosts).unwrap();
        let ssh = Ssh::shell_script(script, Duration::from_secs(20), MACHINE);
        Self { base, ssh }
    }

    /// This computer forgets `host`'s key, as if it had never met it.
    fn forget_host_key(&self, host: &str) {
        let path = self.base.path().join("known_hosts");
        let kept: String = std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .filter(|line| !line.starts_with(&format!("{host} ")))
            .map(|line| format!("{line}\n"))
            .collect();
        std::fs::write(path, kept).unwrap();
    }

    /// `host` offers the key `HOST_KEYS[index]`.
    fn offer(&self, host: &str, index: usize) {
        let path = self.base.path().join("offered").join(host);
        std::fs::write(path, HOST_KEYS[index].0).unwrap();
    }

    fn known_hosts(&self) -> String {
        std::fs::read_to_string(self.base.path().join("known_hosts")).unwrap()
    }

    fn root(&self, host: &str) -> PathBuf {
        self.base.path().join(host)
    }

    /// A machine as setup leaves it: the unit, config, data, binaries, a
    /// mounted workload, the firewall tables and a pinned eBPF program.
    fn built(&self, host: &str) {
        let root = self.root(host);
        for directory in [
            "etc/systemd/system",
            "etc/reliaburger/identity",
            "var/lib/reliaburger/instances/web-0/rootfs",
            "usr/local/bin",
            "sys/fs/bpf/reliaburger-0123",
            ".stub",
        ] {
            std::fs::create_dir_all(root.join(directory)).unwrap();
        }
        for file in [
            "etc/systemd/system/reliaburger.service",
            "etc/reliaburger/node.toml",
            "usr/local/bin/bun-0.3.5",
            "usr/local/bin/relish",
            "sys/fs/bpf/reliaburger-0123/connect4_link",
        ] {
            std::fs::write(root.join(file), "x").unwrap();
        }
        std::os::unix::fs::symlink("bun-0.3.5", root.join("usr/local/bin/bun")).unwrap();
        // Someone else's file beside ours, which must stay.
        std::fs::write(root.join("usr/local/bin/other"), "keep").unwrap();
        std::fs::write(
            root.join(".stub/tables"),
            "table ip reliaburger_fw\ntable ip6 reliaburger_fw\ntable ip reliaburger\n\
             table ip reliaburger_isolation\ntable inet filter\n",
        )
        .unwrap();
        std::fs::write(
            root.join(".stub/mounts"),
            format!(
                "/\n{}/var/lib/reliaburger/instances/web-0/rootfs\n",
                root.display()
            ),
        )
        .unwrap();
        std::fs::write(root.join(".stub/forwarding"), "").unwrap();
    }

    /// A machine with nothing of ours on it.
    fn bare(&self, host: &str) {
        let root = self.root(host);
        std::fs::create_dir_all(root.join(".stub")).unwrap();
        std::fs::create_dir_all(root.join("usr/local/bin")).unwrap();
        std::fs::write(root.join(".stub/tables"), "table inet filter\n").unwrap();
    }

    fn stub_log(&self, host: &str) -> String {
        std::fs::read_to_string(self.root(host).join(".stub/log")).unwrap_or_default()
    }

    async fn script(&self, host: &str, mode: &str) -> Result<String> {
        self.ssh
            .root_script(&target(host), MACHINE_SCRIPT, &[mode, self.ssh.root()])
            .await
    }
}

fn target(host: &str) -> SshTarget {
    format!("u@{host}").parse().unwrap()
}

#[tokio::test]
async fn the_check_lists_what_setup_left_and_changes_nothing() {
    let machines = Machines::new();
    machines.built("a");
    let output = machines.script("a", "check").await.unwrap();
    assert_eq!(
        parse_found(&output).unwrap(),
        [
            "unit",
            "config",
            "data",
            "binaries",
            "firewall",
            "forwarding",
            "ebpf"
        ]
    );
    assert!(machines.root("a").join("etc/reliaburger").exists());
    assert_eq!(machines.stub_log("a"), "");
}

#[tokio::test]
async fn the_removal_takes_away_everything_setup_put_there_and_nothing_else() {
    let machines = Machines::new();
    machines.built("a");
    machines.script("a", "remove").await.unwrap();
    let root = machines.root("a");
    for gone in [
        "etc/systemd/system/reliaburger.service",
        "etc/reliaburger",
        "var/lib/reliaburger",
        "usr/local/bin/bun",
        "usr/local/bin/bun-0.3.5",
        "usr/local/bin/relish",
        "sys/fs/bpf/reliaburger-0123",
    ] {
        assert!(
            std::fs::symlink_metadata(root.join(gone)).is_err(),
            "{gone} is still there"
        );
    }
    assert_eq!(
        std::fs::read_to_string(root.join("usr/local/bin/other")).unwrap(),
        "keep"
    );
    assert_eq!(
        std::fs::read_to_string(root.join(".stub/tables")).unwrap(),
        "table inet filter\n",
        "only the reliaburger tables go"
    );
    let log = machines.stub_log("a");
    assert!(
        log.starts_with("systemctl disable --now reliaburger.service\n"),
        "{log}"
    );
    assert!(log.contains("systemctl daemon-reload"), "{log}");
    assert!(
        log.contains("iptables -D FORWARD -i veth-+ -j ACCEPT"),
        "{log}"
    );
}

/// Bun's eBPF hooks stay pinned when it stops, so removal retires them with
/// `bun retire` while the data directory that records them is still there
/// (#3033).
#[tokio::test]
async fn the_removal_retires_the_ebpf_hooks_before_it_deletes_the_data() {
    let machines = Machines::new();
    machines.built("a");
    let root = machines.root("a");
    std::fs::remove_file(root.join("usr/local/bin/bun-0.3.5")).unwrap();
    stub(
        &root.join("usr/local/bin"),
        "bun-0.3.5",
        r#"data=gone; [ -d "$STUB/../var/lib/reliaburger" ] && data=present
echo "bun $* data=$data" >> "$STUB/log""#,
    );
    machines.script("a", "remove").await.unwrap();
    let log = machines.stub_log("a");
    let expected = format!(
        "bun --config {root}/etc/reliaburger/node.toml retire data=present\n",
        root = root.display()
    );
    assert!(log.contains(&expected), "{log}");
    let stop = log.find("systemctl disable --now").unwrap();
    assert!(stop < log.find(&expected).unwrap(), "{log}");
    assert!(!root.join("var/lib/reliaburger").exists());
}

/// A failed retirement doesn't stop the removal: the pin directories are
/// still removed directly.
#[tokio::test]
async fn a_failed_retirement_still_removes_the_pins() {
    let machines = Machines::new();
    machines.built("a");
    let root = machines.root("a");
    std::fs::remove_file(root.join("usr/local/bin/bun-0.3.5")).unwrap();
    stub(&root.join("usr/local/bin"), "bun-0.3.5", "exit 1");
    machines.script("a", "remove").await.unwrap();
    assert!(!root.join("sys/fs/bpf/reliaburger-0123").exists());
    assert!(!root.join("var/lib/reliaburger").exists());
}

/// Run twice, the second run finds nothing and still succeeds: an agent can
/// rerun a removal that stopped halfway.
#[tokio::test]
async fn removing_twice_finds_nothing_the_second_time() {
    let machines = Machines::new();
    machines.built("a");
    machines.script("a", "remove").await.unwrap();
    let again = machines.script("a", "remove").await.unwrap();
    assert_eq!(parse_found(&again).unwrap(), Vec::<String>::new());
}

/// A workload's bind mount is a host directory: deleting through one
/// deletes the host's files. A mount that won't come off stops the
/// removal before anything is deleted.
#[tokio::test]
async fn a_mount_that_stays_stops_the_removal_before_it_deletes() {
    let machines = Machines::new();
    machines.built("a");
    let mount = format!(
        "{}/var/lib/reliaburger/instances/web-0/rootfs",
        machines.root("a").display()
    );
    std::fs::write(machines.root("a").join(".stub/busy"), format!("{mount}\n")).unwrap();
    let error = machines
        .script("a", "remove")
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("still mounted, so nothing was deleted"),
        "{error}"
    );
    assert!(machines.root("a").join("var/lib/reliaburger").exists());
    assert!(machines.root("a").join("etc/reliaburger").exists());
}

/// A cluster over SSH as setup saves it on the operator's machine.
fn saved_cluster(root: &Path, hosts: &[&str]) {
    let spec = ClusterSpec {
        name: "servers".to_string(),
        nodes: hosts.len(),
        version: "0.3.5".parse().unwrap(),
        api_port: 19117,
        ingress_port: 18080,
        registry_port: 15050,
        ssh: hosts.iter().map(|host| target(host)).collect(),
        profile: crate::config::node::NodeProfile::Standard,
    };
    let operation = Operation::open(root, &spec).unwrap();
    std::fs::create_dir_all(operation.directory.join("security")).unwrap();
}

fn options(hosts: &[&str], confirmed: bool) -> Options {
    Options {
        name: "servers".to_string(),
        targets: hosts.iter().map(|host| target(host)).collect(),
        confirmed,
        accept_new_host_keys: false,
        output: OutputFormat::Json,
    }
}

fn never_asked() -> Result<bool> {
    panic!("asked for confirmation")
}

fn results(data: &RemoveData) -> Vec<MachineResult> {
    data.machines.iter().map(|machine| machine.result).collect()
}

#[tokio::test]
async fn without_yes_it_says_what_would_go_and_changes_nothing() {
    let machines = Machines::new();
    machines.built("a");
    machines.bare("b");
    let home = tempfile::tempdir().unwrap();
    saved_cluster(home.path(), &["a", "b"]);
    let data = remove(
        &machines.ssh,
        home.path(),
        &options(&["a", "b"], false),
        false,
        &mut never_asked,
    )
    .await
    .unwrap();
    assert!(!data.confirmed);
    assert_eq!(
        results(&data),
        [MachineResult::WouldRemove, MachineResult::Clean]
    );
    assert_eq!(data.local.result, LocalResult::Kept);
    assert!(machines.root("a").join("etc/reliaburger").exists());
    assert!(home.path().join("clusters/servers/state.json").exists());
}

#[tokio::test]
async fn a_person_who_says_no_changes_nothing() {
    let machines = Machines::new();
    machines.built("a");
    let home = tempfile::tempdir().unwrap();
    let data = remove(
        &machines.ssh,
        home.path(),
        &options(&["a"], false),
        true,
        &mut || Ok(false),
    )
    .await
    .unwrap();
    assert!(!data.confirmed);
    assert!(machines.root("a").join("etc/reliaburger").exists());
}

#[tokio::test]
async fn with_yes_every_machine_and_the_state_here_go() {
    let machines = Machines::new();
    machines.built("a");
    machines.built("b");
    let home = tempfile::tempdir().unwrap();
    saved_cluster(home.path(), &["a", "b"]);
    let data = remove(
        &machines.ssh,
        home.path(),
        &options(&["a", "b"], true),
        false,
        &mut never_asked,
    )
    .await
    .unwrap();
    assert_eq!(
        results(&data),
        [MachineResult::Removed, MachineResult::Removed]
    );
    assert!(data.complete());
    assert_eq!(data.local.result, LocalResult::Deleted);
    // The answer says the directory went, so it does, lock and all (#2557,
    // gap 13).
    assert!(!home.path().join("clusters/servers").exists());
    assert!(!machines.root("b").join("etc/reliaburger").exists());

    // Again: the machines are clean and the state is gone, and that's fine.
    let again = remove(
        &machines.ssh,
        home.path(),
        &options(&["a", "b"], true),
        false,
        &mut never_asked,
    )
    .await
    .unwrap();
    assert_eq!(
        results(&again),
        [MachineResult::Clean, MachineResult::Clean]
    );
    assert!(again.complete());
    assert_eq!(again.local.result, LocalResult::None);
}

#[tokio::test]
async fn a_machine_that_fails_its_check_stops_everything() {
    let machines = Machines::new();
    machines.built("a");
    std::fs::write(machines.base.path().join("b.down"), "").unwrap();
    let home = tempfile::tempdir().unwrap();
    let refusal = remove(
        &machines.ssh,
        home.path(),
        &options(&["a", "b"], true),
        false,
        &mut never_asked,
    )
    .await
    .unwrap_err();
    assert_eq!(refusal.code, ErrorCode::Unreachable);
    let message = format!("{:#}", refusal.error);
    assert!(message.contains("nothing changed"), "{message}");
    assert!(message.contains("connection refused"), "{message}");
    assert!(machines.root("a").join("etc/reliaburger").exists());
}

/// A machine whose host key this computer hasn't recorded isn't
/// unreachable: the removal answers `host_key_unknown`, names the flag that
/// records it, and changes nothing anywhere (#2557, gap 1).
#[tokio::test]
async fn an_unknown_host_key_has_its_own_code_and_names_the_flag() {
    let machines = Machines::new();
    machines.built("a");
    machines.built("b");
    machines.forget_host_key("b");
    let home = tempfile::tempdir().unwrap();
    let refusal = remove(
        &machines.ssh,
        home.path(),
        &options(&["a", "b"], true),
        false,
        &mut never_asked,
    )
    .await
    .unwrap_err();
    assert_eq!(refusal.code, ErrorCode::HostKeyUnknown);
    let message = format!("{:#}", refusal.error);
    assert!(message.contains("--accept-new-host-keys"), "{message}");
    assert!(
        message.contains("Host key verification failed"),
        "{message}"
    );
    assert!(!message.contains("by hand"), "{message}");
    assert!(machines.root("a").join("etc/reliaburger").exists());

    // With the flag, ssh records the key and the removal goes ahead.
    let ssh = machines.ssh.clone().accepting_new_host_keys(true);
    let data = remove(
        &ssh,
        home.path(),
        &options(&["a", "b"], true),
        false,
        &mut never_asked,
    )
    .await
    .unwrap();
    assert!(data.complete());
    assert!(!machines.root("b").join("etc/reliaburger").exists());
    // It says which key it accepted, as setup does (#2938).
    let keys: Vec<_> = data
        .machines
        .iter()
        .map(|machine| machine.host_key.clone())
        .collect();
    assert_eq!(keys, [host_key(0, false), host_key(1, true)]);
    let text = data.to_string();
    assert!(
        text.contains(&format!(
            "host key of u@b: {}, accepted now: compare it with the machine's console\n",
            HOST_KEYS[1].1
        )),
        "{text}"
    );
    assert!(
        text.contains(&format!("host key of u@a: {}\n", HOST_KEYS[0].1)),
        "{text}"
    );
}

/// Machine `index`'s key in [`HOST_KEYS`], as a report shows it.
fn host_key(index: usize, newly_accepted: bool) -> HostKey {
    HostKey {
        fingerprints: vec![HOST_KEYS[index].1.to_string()],
        newly_accepted,
    }
}

/// A changed host key is refused with the flag too, with its own code, and
/// the hint doesn't offer the flag as the way out.
#[tokio::test]
async fn a_changed_host_key_is_refused_even_with_the_flag() {
    let machines = Machines::new();
    machines.built("a");
    machines.offer("a", REINSTALLED);
    let home = tempfile::tempdir().unwrap();
    let ssh = machines.ssh.clone().accepting_new_host_keys(true);
    let refusal = remove(
        &ssh,
        home.path(),
        &options(&["a"], true),
        false,
        &mut never_asked,
    )
    .await
    .unwrap_err();
    assert_eq!(refusal.code, ErrorCode::HostKeyChanged);
    let message = format!("{:#}", refusal.error);
    assert!(
        message.contains("never replaces a recorded key"),
        "{message}"
    );
    assert!(machines.root("a").join("etc/reliaburger").exists());
}

/// A known machine offering a key of a type nothing is recorded for is
/// refused as changed, with the flag too: the flag is for machines this
/// computer has no key for, and the key isn't recorded (#2938).
#[tokio::test]
async fn a_known_machine_offering_a_key_of_another_type_is_refused_as_changed() {
    let machines = Machines::new();
    machines.built("a");
    machines.offer("a", OTHER_TYPE);
    let home = tempfile::tempdir().unwrap();
    for accept in [true, false] {
        let ssh = machines.ssh.clone().accepting_new_host_keys(accept);
        let refusal = remove(
            &ssh,
            home.path(),
            &options(&["a"], true),
            false,
            &mut never_asked,
        )
        .await
        .unwrap_err();
        assert_eq!(refusal.code, ErrorCode::HostKeyChanged, "accept={accept}");
        let known = machines.known_hosts();
        assert!(!known.contains(HOST_KEYS[OTHER_TYPE].0), "{known}");
        assert!(machines.root("a").join("etc/reliaburger").exists());
    }
}

#[tokio::test]
async fn a_failed_machine_keeps_the_state_here_for_another_run() {
    let machines = Machines::new();
    machines.built("a");
    machines.built("b");
    let busy = format!(
        "{}/var/lib/reliaburger/instances/web-0/rootfs\n",
        machines.root("b").display()
    );
    std::fs::write(machines.root("b").join(".stub/busy"), busy).unwrap();
    let home = tempfile::tempdir().unwrap();
    saved_cluster(home.path(), &["a", "b"]);
    let data = remove(
        &machines.ssh,
        home.path(),
        &options(&["a", "b"], true),
        false,
        &mut never_asked,
    )
    .await
    .unwrap();
    assert_eq!(
        results(&data),
        [MachineResult::Removed, MachineResult::Failed]
    );
    assert!(!data.complete());
    assert_eq!(data.local.result, LocalResult::Kept);
    assert!(home.path().join("clusters/servers/state.json").exists());
    let error = data.machines[1].error.as_deref().unwrap();
    assert!(error.contains("still mounted"), "{error}");
}

/// The wrong --name would forget another cluster's credentials here.
#[tokio::test]
async fn machines_that_are_not_the_named_clusters_are_refused() {
    let machines = Machines::new();
    machines.built("a");
    let home = tempfile::tempdir().unwrap();
    saved_cluster(home.path(), &["a", "b"]);
    let refusal = remove(
        &machines.ssh,
        home.path(),
        &options(&["a"], true),
        false,
        &mut never_asked,
    )
    .await
    .unwrap_err();
    assert_eq!(refusal.code, ErrorCode::Conflict);
    let message = refusal.error.to_string();
    assert!(message.contains("was built on u@a,u@b"), "{message}");
    assert!(machines.root("a").join("etc/reliaburger").exists());
}

#[test]
fn the_command_names_every_machine_and_confirms() {
    let targets = [target("a"), "root@b:2222".parse().unwrap()];
    assert_eq!(
        command_line("relish", "lab", &targets),
        "relish setup --ssh u@a,root@b:2222 --name lab --remove --yes"
    );
}

#[test]
fn an_unconfirmed_answer_offers_the_command_that_needs_a_yes() {
    let data = RemoveData {
        cluster: "servers".to_string(),
        confirmed: false,
        machines: vec![MachineRemoval {
            ssh: "u@a".to_string(),
            result: MachineResult::WouldRemove,
            found: vec!["unit".to_string()],
            error: None,
            host_key: host_key(0, true),
        }],
        local: LocalState {
            state_directory: PathBuf::from("/home/me/.reliaburger/clusters/servers"),
            result: LocalResult::Kept,
        },
    };
    let envelope = answered(&options(&["a"], false), data).unwrap();
    assert_eq!(envelope["command"], "setup remove");
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["data"]["machines"][0]["result"], "would_remove");
    let key = &envelope["data"]["machines"][0]["host_key"];
    assert_eq!(key["fingerprints"], serde_json::json!([HOST_KEYS[0].1]));
    assert_eq!(key["newly_accepted"], true);
    let next = &envelope["next"][0];
    assert_eq!(
        next["run"],
        "relish setup --ssh u@a --name servers --remove --yes"
    );
    assert_eq!(next["read_only"], false);
}

#[test]
fn people_read_one_line_a_machine() {
    let line = |result, error: Option<&str>| {
        MachineRemoval {
            ssh: "u@a".to_string(),
            result,
            found: vec!["unit".to_string(), "data".to_string()],
            error: error.map(str::to_owned),
            host_key: host_key(0, false),
        }
        .to_string()
    };
    assert_eq!(
        line(MachineResult::Removed, None),
        "removed u@a (unit, data)"
    );
    assert_eq!(line(MachineResult::Clean, None), "u@a is already clean");
    assert_eq!(
        line(MachineResult::WouldRemove, None),
        "would remove u@a (unit, data)"
    );
    assert_eq!(
        line(MachineResult::Failed, Some("busy")),
        "failed u@a: busy"
    );
}
