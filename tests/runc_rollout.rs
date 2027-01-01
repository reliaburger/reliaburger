//! A rollout on real runc containers (#3451), where a new one starts while
//! the old ones still run. Gated: run with `make test-linux`.
#![cfg(target_os = "linux")]

#[path = "support/runc_residue.rs"]
mod runc_residue;

use std::path::Path;

use reliaburger::bun::agent::{AgentCommand, ApplyEvent, BunAgent, InstanceStatus};
use reliaburger::grill::runc::RuncGrill;
use reliaburger::grill::{Grill, ImageStore, InstanceId};
use tokio::sync::{mpsc, oneshot};

fn runtime(root: &Path) -> RuncGrill {
    RuncGrill::new(
        root.join("bundles"),
        ImageStore::new(root.join("images")),
        false,
        root.join("state"),
        env!("CARGO_BIN_EXE_bun").into(),
    )
    .unwrap()
}

/// The namespace [`runc_residue::RuncRoot`] claims the cgroups of.
fn namespace(root: &Path) -> String {
    let suffix = root.file_name().unwrap().to_str().unwrap();
    format!("cap-{}", suffix.trim_start_matches('.').to_lowercase())
}

fn install_fixture(root: &Path, id: &InstanceId) {
    let rootfs = root.join("bundles").join(&id.0).join("rootfs");
    std::fs::create_dir_all(rootfs.join("bin")).unwrap();
    std::fs::copy("/usr/bin/busybox", rootfs.join("bin/busybox")).unwrap();
}

/// Version 2's first container exits while the first old one stops. The
/// second old one is never stopped, and the first comes back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires root, runc, static /usr/bin/busybox, ip and nft; run with make test-linux"]
async fn runc_a_replacement_that_exits_after_its_gate_rolls_back() {
    let root = runc_residue::RuncRoot::new();
    let namespace = namespace(root.path());
    let id = |generation: &str, ordinal: u32| {
        InstanceId(format!("{namespace}__web-{generation}{ordinal}"))
    };
    for generation in ["", "g1-", "g2-"] {
        for ordinal in 0..2 {
            install_fixture(root.path(), &id(generation, ordinal));
        }
    }
    let grill = runtime(root.path());
    let (tx, commands) = mpsc::channel(64);
    let shutdown = tokio_util::sync::CancellationToken::new();
    let mut agent = BunAgent::new(
        grill.clone(),
        reliaburger::grill::port::PortAllocator::new(43100, 43200),
        commands,
        shutdown.clone(),
    );
    agent.set_volumes_dir(root.path().join("volumes"));
    agent.set_records_dir(root.path().join("records"));
    let task = tokio::spawn(async move { agent.run().await });

    let deploy = async |command: &str| {
        let config = reliaburger::config::Config::parse(&format!(
            "[app.web]\nnamespace = '{namespace}'\nimage = '/empty-fixture'\nreplicas = 2\n\
             command = ['/bin/busybox', 'sh', '-c', '{command}']\n\
             [app.web.deploy]\ndrain_timeout = '4s'\nhealth_timeout = '20s'\n"
        ))
        .unwrap();
        let (events, mut results) = mpsc::channel(64);
        tx.send(AgentCommand::Deploy { config, events })
            .await
            .unwrap();
        let mut errors = Vec::new();
        while let Some(event) = results.recv().await {
            if let ApplyEvent::Error { message, .. } = event {
                errors.push(message);
            }
        }
        errors
    };
    // A shell that ignores its stop signal, so stopping it takes the grace.
    let first = deploy("trap : TERM; while :; do /bin/busybox sleep 1; done").await;
    assert_eq!(first, Vec::<String>::new());
    let kept = grill.pid(&id("", 1)).await.unwrap();
    assert!(kept.is_some());

    let errors = deploy("/bin/busybox sleep 2; exit 7").await;

    let (response, statuses) = oneshot::channel();
    tx.send(AgentCommand::Status { response }).await.unwrap();
    let statuses: Vec<InstanceStatus> = statuses.await.unwrap();
    let still = grill.pid(&id("", 1)).await.unwrap();
    let (response, stopped) = oneshot::channel();
    tx.send(AgentCommand::Stop {
        app_name: "web".into(),
        namespace: namespace.clone(),
        response,
    })
    .await
    .unwrap();
    let stopped = stopped.await.unwrap();
    shutdown.cancel();
    task.await.unwrap();

    assert!(
        errors
            .first()
            .is_some_and(|why| why.contains(&format!("{} exited with code 7", id("g1-", 0)))),
        "{errors:?}"
    );
    assert!(errors.last().unwrap().contains("rolled back"), "{errors:?}");
    assert_eq!(still, kept, "the second old container was replaced");
    let mut left: Vec<&str> = statuses.iter().map(|one| one.id.as_str()).collect();
    left.sort_unstable();
    assert_eq!(left, [&id("", 1).0, &id("g2-", 0).0], "{statuses:?}");
    stopped.unwrap();
}
