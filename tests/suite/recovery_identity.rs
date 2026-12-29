//! A cluster that lost every machine comes back on a new one with a recovery
//! identity minted offline from the root CA backup (#3308).
//!
//! It drives the real binaries: `relish init`, a Bun taking sealed council
//! backups, then that machine thrown away, `relish council
//! recovery-identity` on the operator's side, `relish council recover
//! --recovery-identity` into an empty data directory with no node identity,
//! and a Bun started from it that leads and issues join tokens.

use std::path::Path;
use std::time::{Duration, Instant};

use crate::bun_process::{
    self, WAIT, assert_success, reserve_address, reserve_ports, run_relish, run_relish_init,
    spawn_bun_with_port_retry, wait_for_relish,
};

/// Point a node config's storage (and identity) at `machine`.
fn on_machine(node: &mut reliaburger::config::NodeConfig, machine: &Path) {
    node.storage.data = machine.join("data");
    node.storage.images = machine.join("images");
    node.storage.logs = machine.join("logs");
    node.storage.metrics = machine.join("metrics");
    node.storage.volumes = machine.join("volumes");
}

fn text(output: &std::process::Output) -> String {
    format!(
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn arg(path: &Path) -> &str {
    path.to_str().unwrap()
}

/// `relish council recover` onto `machine` with `recovery`.
fn recover(
    machine: &Path,
    backups: &str,
    master_key: &Path,
    recovery: &Path,
    api_port: u16,
) -> std::process::Output {
    run_relish(&[
        "council",
        "recover",
        "--data-dir",
        arg(&machine.join("data")),
        "--from",
        backups,
        "--master-key",
        arg(master_key),
        "--recovery-identity",
        arg(recovery),
        "--identity-dir",
        arg(&machine.join("identity")),
        "--api-port",
        &api_port.to_string(),
    ])
}

fn mint(cluster_dir: &Path, cluster: &str, node: &str, out: &Path) -> std::process::Output {
    let parent = cluster_dir.parent().unwrap();
    run_relish(&[
        "council",
        "recovery-identity",
        "--root-backup",
        arg(&parent.join(format!("{cluster}-root-backup.age"))),
        "--passphrase-file",
        arg(&parent.join("root-backup-passphrase")),
        "--node-id",
        node,
        "--out",
        arg(out),
    ])
}

#[test]
fn a_cluster_lost_entirely_recovers_on_a_new_machine_with_a_recovery_identity() {
    let root = tempfile::tempdir().unwrap();
    let cluster_dir = root.path().join("cluster");
    assert_success(
        &run_relish_init(&cluster_dir, "lost", "node-01"),
        "relish init",
    );
    let node_path = cluster_dir.join("reliaburger.toml");
    let mut node = reliaburger::config::NodeConfig::from_file(&node_path).unwrap();
    node.node.name = Some("node-01".into());
    node.network.advertise_address = Some("127.0.0.1".into());
    node.images.registry_port = 0;
    let backups_dir = root.path().join("bucket");
    std::fs::create_dir_all(&backups_dir).unwrap();
    let backups = format!("file://{}", backups_dir.display());
    node.cluster.backup.url = Some(backups.clone());
    node.cluster.backup.interval_secs = 1;
    let old_machine = root.path().join("old");
    on_machine(&mut node, &old_machine);
    let master_key = node.security.master_key_path.clone().unwrap();

    // The old machine runs until the bucket holds a backup.
    let (mut bun, address) = spawn_bun_with_port_retry(true, || {
        let [gossip, raft, reporting] = reserve_ports();
        node.cluster.gossip_port = gossip;
        node.cluster.raft_port = raft;
        node.cluster.reporting_port = reporting;
        std::fs::write(&node_path, toml::to_string_pretty(&node).unwrap()).unwrap();
        (
            node_path.clone(),
            reserve_address(),
            root.path().join("old-bun.log"),
        )
    });
    let deadline = Instant::now() + WAIT;
    loop {
        bun.assert_running();
        let listing = run_relish(&["council", "backups", "--from", &backups, "-o", "json"]);
        if listing.status.success() && String::from_utf8_lossy(&listing.stdout).contains("\"name\"")
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "no council backup appeared: {}\nbun log={}",
            text(&listing),
            bun_process::bun_log_diagnostic(&bun.log_path)
        );
        std::thread::sleep(Duration::from_millis(200));
    }
    // Every machine is gone: its data and its identity with it. What's left
    // is the bucket, the master key and the root backup with its passphrase.
    drop(bun);
    std::fs::remove_dir_all(&old_machine).unwrap();
    std::fs::remove_dir_all(cluster_dir.join("identity")).unwrap();

    // Another cluster's root backup mints a recovery identity this cluster
    // refuses, before it changes anything.
    let other_dir = root.path().join("other").join("cluster");
    std::fs::create_dir_all(other_dir.parent().unwrap()).unwrap();
    assert_success(
        &run_relish_init(&other_dir, "other", "node-01"),
        "relish init (another cluster)",
    );
    let foreign = root.path().join("foreign.pem");
    assert_success(
        &mint(&other_dir, "other", "node-01", &foreign),
        "mint from the other cluster's root",
    );
    let new_machine = root.path().join("new");
    let refused = recover(
        &new_machine,
        &backups,
        &master_key,
        &foreign,
        address.port(),
    );
    assert!(!refused.status.success(), "{}", text(&refused));
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("not this cluster's root"),
        "{}",
        text(&refused)
    );
    assert!(
        !new_machine.join("data/raft").exists() && !new_machine.join("identity").exists(),
        "a refused recovery wrote nothing"
    );

    // This cluster's root mints one, and recovery exchanges it for a node
    // identity on the new machine.
    let recovery = root.path().join("recovery-node-01.pem");
    let minted = mint(&cluster_dir, "lost", "node-01", &recovery);
    assert_success(&minted, "relish council recovery-identity");
    let recovered = recover(
        &new_machine,
        &backups,
        &master_key,
        &recovery,
        address.port(),
    );
    assert_success(&recovered, "relish council recover --recovery-identity");
    let identity = reliaburger::sesame::identity_store::load(&new_machine.join("identity"))
        .unwrap()
        .expect("recover wrote a node identity");
    assert_eq!(identity.node_id, "node-01");

    // The new machine starts as the recovered cluster's one voter.
    on_machine(&mut node, &new_machine);
    node.security.identity_dir = Some(new_machine.join("identity"));
    let (mut bun, address) = spawn_bun_with_port_retry(true, || {
        let [gossip, raft, reporting] = reserve_ports();
        node.cluster.gossip_port = gossip;
        node.cluster.raft_port = raft;
        node.cluster.reporting_port = reporting;
        std::fs::write(&node_path, toml::to_string_pretty(&node).unwrap()).unwrap();
        (
            node_path.clone(),
            reserve_address(),
            root.path().join("new-bun.log"),
        )
    });
    let endpoint = format!("https://{address}");
    // The new machine's identity carries the root it trusts.
    let root_ca = new_machine.join("identity/root-ca.crt");
    let relish = |args: &[&str]| -> Vec<String> {
        let mut all = vec![
            "--endpoint".to_string(),
            endpoint.clone(),
            "--ca-cert".to_string(),
            arg(&root_ca).to_string(),
        ];
        all.extend(args.iter().map(|arg| arg.to_string()));
        all
    };
    let status = relish(&["status"]);
    wait_for_relish(
        &mut bun,
        &status.iter().map(String::as_str).collect::<Vec<_>>(),
    );
    let token = relish(&["join-token", "create", "--node-id", "node-02"]);
    let token = wait_for_relish(
        &mut bun,
        &token.iter().map(String::as_str).collect::<Vec<_>>(),
    );
    assert!(!token.stdout.is_empty(), "{}", text(&token));

    // The use is in the recovered cluster's audit log.
    let audit = relish(&["audit", "-o", "json"]);
    let audit = wait_for_relish(
        &mut bun,
        &audit.iter().map(String::as_str).collect::<Vec<_>>(),
    );
    let audit = String::from_utf8_lossy(&audit.stdout);
    assert!(
        audit.contains("council.recovery-identity-used"),
        "the audit log doesn't record the recovery identity: {audit}"
    );
    drop(bun);
}
