//! A rollout on a node whose runtime inventory fails for a moment (#3270).
//!
//! The 0.4.1 rehearsal soak rolled a WebSocket app on a node that was also
//! running a jobs tier. The replacement's launch evidence read the whole
//! runtime inventory, and one read met a job executor's route record just
//! as the executor replaced it, so the read failed. The rollout took that
//! one failed read as final and rolled back. A failed inventory read is
//! now asked again until the read's own deadline, and the rollout
//! completes.

use super::*;

fn replacement(strategy: &str) -> Config {
    Config::parse(&listening(&format!(
        "[app.web]\nimage = 'web:v2'\nport = 8080\n[app.web.deploy]\nstrategy = '{strategy}'\n"
    )))
    .unwrap()
}

#[tokio::test]
async fn a_rollout_completes_when_an_inventory_read_fails_for_a_moment() {
    for strategy in ["rolling", "blue-green"] {
        let grill = MockGrill::new();
        grill.set_pid(std::process::id());
        grill.set_launch_inventory(vec![]).await;
        let (_, receiver) = mpsc::channel(8);
        let mut agent = BunAgent::new(
            grill.clone(),
            PortAllocator::new(30000, 30010),
            receiver,
            CancellationToken::new(),
        );
        let root = tempfile::tempdir().unwrap();
        agent.set_volumes_dir(root.path().join("volumes"));
        agent.set_records_dir(root.path().join("records"));
        agent
            .enable_fresh_discovery_ownership(&root.path().join("discovery"))
            .await
            .unwrap();
        expect_complete(&drain_deploy(&mut agent, basic_config()).await);
        let old = InstanceId("default__web-0".into());
        assert!(agent.supervisor.get_instance(&old).is_some());

        // The next two reads meet a record mid-replacement, as the soak's
        // did; the third answers.
        grill.fail_next_inventory_reads(2);
        let events = drain_deploy(&mut agent, replacement(strategy)).await;
        expect_complete(&events);

        let running: Vec<_> = agent
            .supervisor
            .list_instances()
            .iter()
            .filter(|instance| {
                instance.app_name == "web" && instance.state == ContainerState::Running
            })
            .map(|instance| instance.id.clone())
            .collect();
        assert_eq!(running.len(), 1, "{strategy}: {running:?}");
        assert_ne!(running[0], old, "{strategy}: the old instance still serves");
    }
}
