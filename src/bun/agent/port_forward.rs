//! Where a `relish port-forward` tunnel connects on this node (#2111).
//!
//! The rules live in [`crate::bun::port_forward::choose_target`]; this reads
//! the supervisor's instances into its candidates. It runs on the command
//! loop, and only reads.

use super::*;

use crate::bun::port_forward::{Candidate, Refusal, Resolved, choose_target, generation_of};

impl<G: Grill + Clone + 'static> BunAgent<G> {
    /// Resolve the address a tunnel to `port` of an instance of
    /// `app_name` connects to.
    pub(super) fn resolve_forward_target(
        &self,
        app_name: &str,
        namespace: &str,
        instance: Option<&str>,
        generation: Option<u64>,
        port: u16,
    ) -> Result<Resolved, Refusal> {
        let candidates: Vec<Candidate> = self
            .supervisor
            .list_instances()
            .into_iter()
            .filter(|candidate| candidate.app_name == app_name && candidate.namespace == namespace)
            .map(|candidate| Candidate {
                instance: candidate.id.0.clone(),
                running: candidate.state == ContainerState::Running,
                container_ip: candidate.container_ip,
                host_port: candidate.host_port,
                generation: generation_of(candidate.created_at),
            })
            .collect();
        let app_port = self
            .deployed_specs
            .get(&(app_name.to_string(), namespace.to_string()))
            .and_then(|spec| spec.port);
        choose_target(
            &candidates,
            app_name,
            namespace,
            app_port,
            instance,
            generation,
            port,
        )
    }
}
