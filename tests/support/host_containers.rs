//! A test double for a container runtime: [`HostContainers`] runs each
//! container's command as a host process on `ProcessGrill`.
//!
//! Since #914 the process runtime refuses an image app, and a node on it
//! tells the scheduler it runs no containers. The in-process cluster tests
//! still need image-only features, managed volumes above all, on nodes that
//! run on any developer's machine. This double says it runs containers and
//! hands `ProcessGrill` each one as a host workload. Nothing is pulled,
//! mounted or isolated, so it proves placement and lifecycle, not
//! containment. Bun never uses it.

use std::path::PathBuf;

use reliaburger::grill::oci::{HOST_ROOT, OciSpec};
use reliaburger::grill::process::ProcessGrill;
use reliaburger::grill::records::InstanceRecord;
use reliaburger::grill::state::ContainerState;
use reliaburger::grill::{Grill, GrillError, InstanceId, RuntimeGeneration, RuntimeLaunch};
use reliaburger::ketchup::types::{CaptureOffsets, CapturedLine};

/// `ProcessGrill`, posing as a container runtime for cluster tests.
#[derive(Clone)]
pub struct HostContainers {
    runtime: ProcessGrill,
    /// `false` makes this plain `ProcessGrill`: a node on
    /// `--runtime process`, which refuses image apps.
    containers: bool,
}

impl HostContainers {
    /// A double over a fresh in-memory `ProcessGrill` that runs containers.
    pub fn new() -> Self {
        Self {
            runtime: ProcessGrill::new(),
            containers: true,
        }
    }

    /// The `ProcessGrill` underneath, sharing its instances.
    pub fn process_runtime(&self) -> ProcessGrill {
        self.runtime.clone()
    }

    /// Plain `ProcessGrill`, as a node on `--runtime process` runs it.
    pub fn process_only() -> Self {
        Self {
            runtime: ProcessGrill::new(),
            containers: false,
        }
    }

    /// Plain `ProcessGrill` whose launches a `bun` owner process runs and
    /// records under `log_dir`, as Bun's own process runtime does: its
    /// launch inventory is complete, which durable discovery ownership
    /// needs (#3275). Plain, because the producer release checks that the
    /// launch is the spec the agent asked for, and the container double
    /// rewrites that spec.
    pub fn process_only_with_owner(log_dir: PathBuf) -> Self {
        Self {
            runtime: ProcessGrill::with_owner(log_dir, env!("CARGO_BIN_EXE_bun").into()),
            containers: false,
        }
    }
}

/// `spec` as the host workload `ProcessGrill` runs: the container's command,
/// on the node's own filesystem.
fn on_the_host(spec: &OciSpec) -> OciSpec {
    let mut host = spec.clone();
    if !host.host_process {
        host.host_process = true;
        host.root.path = HOST_ROOT.to_string();
    }
    // Nothing is mounted, so a workload finds each bind mount's host
    // directory in `RELIABURGER_TEST_MOUNT_<DESTINATION>` instead
    // (`/data` is `RELIABURGER_TEST_MOUNT_DATA`): a test app can write to
    // its managed volume as it would at the mount (#657's exit test).
    for mount in &spec.mounts {
        let Some(source) = &mount.source else {
            continue;
        };
        let name: String = mount
            .destination
            .to_string_lossy()
            .trim_start_matches('/')
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_uppercase()
                } else {
                    '_'
                }
            })
            .collect();
        host.process.env.push(format!(
            "RELIABURGER_TEST_MOUNT_{name}={}",
            source.display()
        ));
    }
    host
}

impl Grill for HostContainers {
    fn runs_containers(&self) -> bool {
        self.containers
    }

    async fn create(&self, instance: &InstanceId, spec: &OciSpec) -> Result<(), GrillError> {
        if !self.containers {
            return self.runtime.create(instance, spec).await;
        }
        self.runtime.create(instance, &on_the_host(spec)).await
    }

    async fn start(&self, instance: &InstanceId) -> Result<(), GrillError> {
        self.runtime.start(instance).await
    }

    async fn stop(&self, instance: &InstanceId) -> Result<(), GrillError> {
        self.runtime.stop(instance).await
    }

    async fn kill(&self, instance: &InstanceId) -> Result<(), GrillError> {
        self.runtime.kill(instance).await
    }

    async fn state(&self, instance: &InstanceId) -> Result<ContainerState, GrillError> {
        self.runtime.state(instance).await
    }

    async fn forget_retired_generation(
        &self,
        instance: &InstanceId,
        generation: &RuntimeGeneration,
    ) -> Result<(), GrillError> {
        self.runtime
            .forget_retired_generation(instance, generation)
            .await
    }

    async fn launch_generation(
        &self,
        instance: &InstanceId,
    ) -> Result<Option<RuntimeGeneration>, GrillError> {
        self.runtime.launch_generation(instance).await
    }

    async fn forget_retired(&self, instance: &InstanceId) -> Result<(), GrillError> {
        self.runtime.forget_retired(instance).await
    }

    async fn launch_inventory(&self) -> Result<Option<Vec<RuntimeLaunch>>, GrillError> {
        self.runtime.launch_inventory().await
    }

    async fn adopt(
        &self,
        instance: &InstanceId,
        record: &InstanceRecord,
    ) -> Result<bool, GrillError> {
        self.runtime.adopt(instance, record).await
    }

    async fn pid(&self, instance: &InstanceId) -> Result<Option<u32>, GrillError> {
        self.runtime.pid(instance).await
    }

    async fn log_stem(&self, instance: &InstanceId) -> Option<PathBuf> {
        self.runtime.log_stem(instance).await
    }

    async fn exit_code(&self, instance: &InstanceId) -> Result<Option<i32>, GrillError> {
        self.runtime.exit_code(instance).await
    }

    async fn logs(&self, instance: &InstanceId) -> Result<String, GrillError> {
        self.runtime.logs(instance).await
    }

    async fn exec(
        &self,
        instance: &InstanceId,
        command: &[String],
    ) -> Result<reliaburger::grill::ExecOutput, GrillError> {
        self.runtime.exec(instance, command).await
    }

    async fn attach(
        &self,
        instance: &InstanceId,
        request: &reliaburger::grill::exec_stream::AttachRequest,
    ) -> Result<reliaburger::grill::exec_stream::ExecSession, GrillError> {
        self.runtime.attach(instance, request).await
    }

    async fn follow_logs(
        &self,
        instance: &InstanceId,
        lines_tx: tokio::sync::mpsc::Sender<CapturedLine>,
        resume: &CaptureOffsets,
    ) {
        self.runtime.follow_logs(instance, lines_tx, resume).await
    }
}
