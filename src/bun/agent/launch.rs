//! Preparing and finishing instance launches on the loop: image trust,
//! secrets and identities, and the fresh and rolling instance steps a deploy
//! worker asks for.

use super::*;

/// Why a spec with sealed values can't be opened on this node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SealedLaunchRefusal {
    /// The node has no council or no wrapping key: nothing to look in.
    NoSecurityState,
    /// The namespace's key isn't on this node yet.
    KeyNotHere,
    /// The namespace's key is here and this node's master key doesn't
    /// unwrap it.
    KeyDoesNotUnwrap,
}

impl<G: Grill + Clone + 'static> BunAgent<G> {
    pub(super) fn validate_deploy_names(&self, config: &Config) -> Result<(), String> {
        // Jobs take the common job lifecycle (indexed runs the leader grants
        // to nodes); the agent only runs apps.
        if !config.job.is_empty() {
            return Err(
                "jobs run through the common job lifecycle, not a node's app deploy".into(),
            );
        }
        config
            .validate_workload_names()
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    /// Admit and track an app deploy through worker completion, including
    /// rollback and cancellation.
    pub(super) async fn begin_deploy(&mut self, config: Config, events: mpsc::Sender<ApplyEvent>) {
        if self.startup_cleanup_pending {
            // LOOP-INLINE: one of the first events on the caller's fresh channel; never waits
            let _ = events
                .send(ApplyEvent::Error {
                    status: None,
                    message: "startup cleanup still owns runtime allocations; retry after recovery"
                        .into(),
                })
                .await;
            return;
        }
        if let Err(message) = self.validate_deploy_names(&config) {
            // LOOP-INLINE: one of the first events on the caller's fresh channel; never waits
            let _ = events
                .send(ApplyEvent::Error {
                    status: None,
                    message,
                })
                .await;
            return;
        }
        // A stopping workload still owns its instances until their exit is
        // confirmed; a deploy must not replace them underneath the stop.
        if let Some(target) = self.stopping_target(&config) {
            let message = format!(
                "workload {}/{} is still stopping; retry once its exit is confirmed",
                target.namespace, target.name
            );
            // LOOP-INLINE: one of the first events on the caller's fresh channel; never waits
            let _ = events
                .send(ApplyEvent::Error {
                    status: None,
                    message,
                })
                .await;
            return;
        }
        // Its old incarnation retires first, whatever it was waiting on, and
        // the reconciler's next attempt deploys under the new allocation.
        // Nobody needs this stop's answer: that attempt asks again.
        if let Some(target) = self.superseded_target(&config) {
            let message = format!(
                "workload {}/{} has a new service allocation; retry once its previous one has retired",
                target.namespace, target.name
            );
            let (response, _) = oneshot::channel();
            self.request_app_stop(target.name, target.namespace, StopPurpose::Retire, response)
                .await;
            // LOOP-INLINE: one of the first events on the caller's fresh channel; never waits
            let _ = events
                .send(ApplyEvent::Error {
                    status: None,
                    message,
                })
                .await;
            return;
        }
        if let Some((namespace, app, operation)) = self.blocked_target(&config) {
            let message = format!(
                "volumes of {namespace}/{app} are {}; retry once that finishes",
                operation.describe()
            );
            // LOOP-INLINE: one of the first events on the caller's fresh channel; never waits
            let _ = events
                .send(ApplyEvent::Error {
                    status: None,
                    message,
                })
                .await;
            return;
        }
        // LOOP-INLINE: in-memory lock, no I/O
        let operation = match self.deploy_operations.start(&config).await {
            Ok(operation) => operation,
            Err(error) => {
                let message = format!("deploy refused: {error}");
                self.record_event(
                    crate::bun::events::EventKind::Deploy,
                    crate::bun::events::EventSeverity::Critical,
                    None,
                    None,
                    message.clone(),
                )
                .await;
                // LOOP-INLINE: one of the first events on the caller's fresh channel; never waits
                let _ = events
                    .send(ApplyEvent::Error {
                        status: None,
                        message,
                    })
                    .await;
                return;
            }
        };
        // LOOP-INLINE: one of the first events on the caller's fresh channel; never waits
        let _ = events
            .send(ApplyEvent::Accepted {
                operation_id: operation.id().to_string(),
            })
            .await;
        if self.draining.load(std::sync::atomic::Ordering::Relaxed) {
            let message = "node is draining for a binary upgrade; retry shortly".to_string();
            self.record_event(
                crate::bun::events::EventKind::Deploy,
                crate::bun::events::EventSeverity::Critical,
                None,
                None,
                "deploy refused while node is draining".to_string(),
            )
            .await;
            // LOOP-INLINE: in-memory lock, no I/O
            operation
                .finish(
                    crate::bun::deploy_operations::DeployOperationOutcome::Failed,
                    message.clone(),
                )
                .await;
            // LOOP-INLINE: one of the first events on the caller's fresh channel; never waits
            let _ = events
                .send(ApplyEvent::Error {
                    status: None,
                    message,
                })
                .await;
            return;
        }
        // Forward deploy events to the caller, mirroring errors into the
        // event store. The deploy itself runs on its own task so a slow
        // pull or a rolling health wait can't wedge this loop
        // (DEP4/codex-M3); it drives its authoritative steps back
        // through `deploy_ops_tx`.
        let (forward_tx, mut forward_rx) = mpsc::channel(64);
        let event_store = self.events.clone();
        let observed_operation = operation.clone();
        let worker = DeployWorker {
            grill: self.supervisor.grill().clone(),
            ops: DeployOps {
                tx: self.deploy_ops_tx.clone(),
            },
            drains: self.drains.clone(),
            operation: Some(operation),
            stop_confirmation_timeout: self.stop_confirmation_timeout,
            init_wait: self.init_wait,
            egress: self.egress_resolver(),
            secrets: self.secret_providers.clone(),
            budget: self.execution_budget(),
            perimeter: self.published_ports.clone(),
        };
        let worker_task = tokio::spawn(async move {
            worker.run_deploy(config, forward_tx).await;
        });
        tokio::spawn(async move {
            use crate::bun::deploy_operations::DeployOperationOutcome;
            let mut outcome = DeployOperationOutcome::Unknown;
            let mut message = "deploy worker ended without a terminal event".to_string();
            let mut completion = None;
            let mut events = Some(events);
            while let Some(event) = forward_rx.recv().await {
                match &event {
                    ApplyEvent::Complete { created, .. } => {
                        if outcome != DeployOperationOutcome::Failed {
                            outcome = DeployOperationOutcome::Completed;
                            message = format!("deploy completed ({created} instances)");
                            // Success becomes visible only after all trailing
                            // bookkeeping and the worker itself have finished.
                            completion = Some(event);
                        }
                        continue;
                    }
                    ApplyEvent::Error { message: error, .. } => {
                        outcome = DeployOperationOutcome::Failed;
                        message = error.clone();
                        completion = None;
                        if let Some(store) = &event_store {
                            let timestamp = SystemTime::now()
                                .duration_since(SystemTime::UNIX_EPOCH)
                                .unwrap_or_default()
                                .as_secs();
                            store.write().await.record(
                                timestamp,
                                crate::bun::events::EventKind::Deploy,
                                crate::bun::events::EventSeverity::Critical,
                                None,
                                None,
                                None,
                                error.clone(),
                            );
                        }
                    }
                    _ => {}
                }
                // A stalled or disconnected observer cannot hold the
                // worker's outcome hostage. Close a full stream; its
                // client sees an incomplete stream and can query the ID.
                if let Some(sender) = &events
                    && sender.try_send(event).is_err()
                {
                    events = None;
                }
            }
            if let Err(error) = worker_task.await {
                outcome = DeployOperationOutcome::Unknown;
                message = format!("deploy worker ended unexpectedly: {error}");
                completion = None;
            } else if observed_operation.cancellation_observed() {
                outcome = DeployOperationOutcome::Cancelled;
                message = "deploy cancelled; in-flight work has finished".into();
                completion = None;
            }
            // Error events can precede rollback. Release target ownership
            // only after the worker has completed every mutation.
            observed_operation.finish(outcome, message.clone()).await;
            if let Some(sender) = events {
                if let Some(event) = completion {
                    let _ = sender.try_send(event);
                } else if outcome == DeployOperationOutcome::Unknown {
                    let _ = sender.try_send(ApplyEvent::Error {
                        status: None,
                        message,
                    });
                }
            }
        });
    }

    /// Enforce the image trust policy for a workload before deploying it.
    ///
    /// Returns `Err(reason)` to reject the deploy. It's a no-op (`Ok(None)`)
    /// when the policy doesn't require signatures or for a process workload
    /// (no image to verify).
    ///
    /// When `require_signatures` is set and this node has no council handle,
    /// it can't reach the manifest catalogue or the cluster root CA — the
    /// verification material simply isn't here. That used to skip the check
    /// (a fail-OPEN: an unsigned image sailed through on any worker or
    /// standalone node). Now it fails CLOSED: an image deploy is refused
    /// because the node can't prove the image is signed (IMG2). Cluster nodes
    /// all run a `CouncilNode` that replicates this state, so only a genuine
    /// standalone node hits this refusal.
    ///
    /// For a Pickle-hosted image it verifies the signature against the cluster
    /// root CA and returns the digest-pinned reference (`repo@sha256:…`) the
    /// deploy must use, so the runtime pulls exactly the verified bytes — a
    /// tag can move between verify and pull (IMG1).
    ///
    /// An image from outside Pickle must pass the node's
    /// `[[images.trust_policy.upstream]]` rules first (F03 U2). That check
    /// runs where the runtime pulls images and a council holds the catalogue
    /// that tells Pickle's images from everyone else's. A standalone node
    /// has no such catalogue here; its apply checked the same rules against
    /// its own registry, on this node, before the deploy began.
    pub(super) async fn enforce_image_signature(
        &self,
        image: Option<&str>,
    ) -> Result<Option<String>, String> {
        self.enforce_upstream_rules(image).await?;
        if !self.trust_policy.require_signatures {
            return Ok(None);
        }
        // A process workload has no image; nothing to verify.
        if image.is_none() {
            return Ok(None);
        }
        let Some(council) = self.cluster.as_ref().and_then(|c| c.council.as_ref()) else {
            return Err(format!(
                "image {} requires a signature but this node has no cluster trust state to verify it against (require_signatures is enabled); run in cluster mode or disable require_signatures",
                image.unwrap_or("<none>")
            ));
        };
        // LOOP-INLINE: reads the local council state machine; no quorum round trip
        let catalog = council.manifest_catalog().await;
        // LOOP-INLINE: reads the local council state machine; no quorum round trip
        let security_state = council.security_state().await;
        // Every root the council trusts (F04 R2): an image signed under one
        // that's still trusted keeps verifying.
        let trusted_roots: Vec<Vec<u8>> = security_state
            .trusted_cas(crate::sesame::types::CaRole::Root)
            .into_iter()
            .map(|ca| ca.certificate_der.clone())
            .collect();
        let verified = crate::meat::scheduler::verify_image_signature(
            image,
            &catalog,
            &self.trust_policy,
            &trusted_roots,
            Some(&security_state.crl),
        )
        .map_err(|e| e.to_string())?;
        Ok(match (image, verified) {
            (Some(image), Some(digest)) => {
                Some(crate::meat::scheduler::pin_image_reference(image, &digest))
            }
            _ => None,
        })
    }

    /// Refuse an upstream image the node's upstream rules don't allow (see
    /// [`Self::enforce_image_signature`] for where this applies).
    async fn enforce_upstream_rules(&self, image: Option<&str>) -> Result<(), String> {
        // With the default `allow = true` no rule can refuse anything, so
        // skip the catalogue read.
        if self.trust_policy.upstream_default.allow {
            return Ok(());
        }
        // A path is a root filesystem runc runs as it is; no registry holds it.
        let Some(image) = image.filter(|image| crate::grill::image::looks_like_image_ref(image))
        else {
            return Ok(());
        };
        if self.supervisor.grill().runtime_kind() == crate::grill::records::RuntimeKind::Process {
            return Ok(());
        }
        let Some(council) = self.cluster.as_ref().and_then(|c| c.council.as_ref()) else {
            return Ok(());
        };
        // LOOP-INLINE: reads the local council state machine; no quorum round trip
        let catalog = council.manifest_catalog().await;
        if crate::meat::scheduler::lookup_pickle_manifest(image, &catalog).is_some() {
            return Ok(());
        }
        crate::pickle::trust::check_upstream(&self.trust_policy, image).map_err(|e| e.to_string())
    }

    /// The cosign signature check `image` owes before it deploys, if its
    /// upstream rule requires one (F03 U3). The caller runs it off the agent
    /// loop: it fetches the `.sig` image.
    ///
    /// Paths, images under the process runtime and Pickle's own images owe
    /// nothing, as with [`Self::enforce_upstream_rules`]. A standalone node,
    /// with no cluster catalogue, checks every image its rules name.
    pub(super) async fn cosign_check(
        &self,
        image: Option<&str>,
    ) -> Option<crate::pickle::trust::CosignCheck> {
        if !self
            .trust_policy
            .upstream
            .iter()
            .any(|rule| rule.require_signatures)
        {
            return None;
        }
        let image = image.filter(|image| crate::grill::image::looks_like_image_ref(image))?;
        if self.supervisor.grill().runtime_kind() == crate::grill::records::RuntimeKind::Process {
            return None;
        }
        if let Some(council) = self.cluster.as_ref().and_then(|c| c.council.as_ref()) {
            // LOOP-INLINE: reads the local council state machine; no quorum round trip
            let catalog = council.manifest_catalog().await;
            if crate::meat::scheduler::lookup_pickle_manifest(image, &catalog).is_some() {
                return None;
            }
        }
        crate::pickle::trust::CosignCheck::for_image(
            &self.trust_policy,
            image,
            self.signature_source.as_ref(),
        )
    }

    /// The age identities to open `spec`'s sealed values with, newest
    /// generation first: the namespace's own keys, never the cluster-wide
    /// ones (F05 I4, #3409).
    ///
    /// All live generations come back, not just the active one, which is
    /// what makes a secret survive a rotation window: a value encrypted
    /// under the retiring key still decrypts until it is retired, and a
    /// value re-encrypted under the new key decrypts immediately (PKI8).
    ///
    /// A spec with no sealed value needs none, and gets whatever is here.
    /// One with sealed values is refused when there's nothing to open them
    /// with, and the refusal says which of three things is wrong.
    pub(super) async fn identities_for(
        &self,
        namespace: &str,
        spec: &AppSpec,
    ) -> Result<Vec<age::x25519::Identity>, SealedLaunchRefusal> {
        use crate::sesame::secret::NamespaceKeys;

        let sealed = spec.env.values().any(|value| value.is_encrypted());
        let handles = self
            .cluster
            .as_ref()
            .and_then(|cluster| Some((cluster.council.as_ref()?, cluster.wrapping_ikm?)));
        let Some((council, ikm)) = handles else {
            return if sealed {
                Err(SealedLaunchRefusal::NoSecurityState)
            } else {
                Ok(Vec::new())
            };
        };
        // LOOP-INLINE: reads the local council state machine; no quorum round trip
        let security_state = council.security_state().await;
        match crate::sesame::secret::namespace_keys(&security_state, namespace, &ikm) {
            NamespaceKeys::Identities(identities) => Ok(identities),
            _ if !sealed => Ok(Vec::new()),
            NamespaceKeys::Unwrappable => Err(SealedLaunchRefusal::KeyDoesNotUnwrap),
            NamespaceKeys::Missing => {
                // Waiting here would stall the agent loop. Ask for the
                // leader's view now; the deploy worker asks us again.
                council.request_security_refresh();
                Err(SealedLaunchRefusal::KeyNotHere)
            }
        }
    }

    /// Build an OCI spec, decrypting `ENC[AGE:...]` env values with `identity`.
    ///
    /// This is synchronous on purpose: the `SecretDecryptor` closure is `!Send`
    /// and must never be held across an `.await` in the (spawned) agent task, so
    /// it is created and consumed entirely within this call.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn oci_spec_with_secrets(
        app_name: &str,
        namespace: &str,
        spec: &AppSpec,
        instance_id: &str,
        host_port: Option<u16>,
        cgroup_str: &str,
        volumes_dir: Option<&std::path::Path>,
        netns_path: Option<&str>,
        identities: Vec<age::x25519::Identity>,
    ) -> Result<crate::grill::oci::OciSpec, BunError> {
        // Try each live generation's identity until one decrypts the value, so
        // a secret encrypted under any still-present key is readable across a
        // rotation window (PKI8). With no identity at all (a namespace whose
        // key hasn't arrived) every encrypted value is refused, never passed
        // through as ciphertext.
        let owner = namespace.to_string();
        let decryptor: crate::grill::oci::SecretDecryptor = Box::new(move |encrypted: &str| {
            identities
                .iter()
                .find_map(|id| crate::sesame::secret::decrypt_secret(encrypted, id).ok())
                .ok_or_else(|| crate::sesame::secret::not_sealed_for(&owner))
        });
        // A decryption failure fails the deploy closed (M4): the container must
        // not start with a broken secret injected as `DECRYPT_ERROR:...`.
        crate::grill::oci::generate_oci_spec_with_decryptor(
            app_name,
            namespace,
            spec,
            instance_id,
            host_port,
            cgroup_str,
            volumes_dir,
            netns_path,
            Some(&decryptor),
        )
        .map_err(|reason| BunError::DeployFailed {
            app_name: app_name.to_string(),
            reason,
        })
    }

    /// [`Self::oci_spec_with_secrets`] on a blocking thread. Building the
    /// spec writes each inline config file and creates the identity mount
    /// directory with `std::fs`, and decrypts secrets, so on a runtime
    /// worker it would hold that worker, and the loop if it is queued
    /// there, for as long as the disk takes (#1860).
    #[allow(clippy::too_many_arguments)]
    async fn oci_spec_off_runtime(
        app_name: &str,
        namespace: &str,
        spec: &AppSpec,
        instance_id: &str,
        host_port: Option<u16>,
        cgroup_str: &str,
        volumes_dir: &std::path::Path,
        netns_path: Option<String>,
        identities: Vec<age::x25519::Identity>,
    ) -> Result<crate::grill::oci::OciSpec, BunError> {
        let (app, namespace, spec, instance_id, cgroup_str, volumes_dir) = (
            app_name.to_string(),
            namespace.to_string(),
            spec.clone(),
            instance_id.to_string(),
            cgroup_str.to_string(),
            volumes_dir.to_path_buf(),
        );
        // LOOP-INLINE: the container is built from this spec, so its launch waits for it; the writes run on a blocking thread, not the loop's worker
        tokio::task::spawn_blocking(move || {
            Self::oci_spec_with_secrets(
                &app,
                &namespace,
                &spec,
                &instance_id,
                host_port,
                &cgroup_str,
                Some(&volumes_dir),
                netns_path.as_deref(),
                identities,
            )
        })
        .await
        .map_err(|error| BunError::DeployFailed {
            app_name: app_name.to_string(),
            reason: format!("building the container spec stopped: {error}"),
        })?
    }

    /// Fast pre-create bookkeeping for a fresh instance (the loop side of the
    /// former `drive_instance_startup`): transition to Preparing, prepare
    /// managed volumes and the identity dir, and build the OCI spec. The
    /// spawned deploy task calls `grill.create` with the returned spec off the
    /// loop, so the image pull no longer blocks health checks (DEP4).
    pub(super) async fn prepare_fresh_instance(
        &mut self,
        instance_id: &InstanceId,
        app_name: &str,
        namespace: &str,
        spec: &AppSpec,
    ) -> Result<PreparedInstance, BunError> {
        // Pending → Preparing. Storage provisioning below can outlast the
        // turn and answer `StillRunning`; the deploy worker then asks again
        // for the same incarnation, which is already Preparing (#386).
        {
            let instance = self
                .supervisor
                .get_instance_mut(instance_id)
                .ok_or_else(|| BunError::InstanceNotFound {
                    instance_id: instance_id.clone(),
                })?;
            if instance.state != ContainerState::Preparing {
                instance.state = instance.state.transition_to(ContainerState::Preparing)?;
            }
        }

        let host_port = self
            .supervisor
            .get_instance(instance_id)
            .and_then(|i| i.host_port);

        let cgroup_path =
            crate::grill::cgroup::instance_cgroup_path(namespace, app_name, instance_id)?;
        // Before anything makes the cgroup, so the namespace's last app
        // retiring can't remove its directory mid-launch (#2324).
        self.supervisor.hold_workload_cgroup(app_name, namespace);
        let cgroup_str = cgroup_path.to_string_lossy().into_owned();
        let netns_path = self
            .netns_paths
            .get(instance_id)
            .map(|p| p.to_string_lossy().into_owned());
        let identities = match self.identities_for(namespace, spec).await {
            Ok(identities) => identities,
            Err(SealedLaunchRefusal::KeyNotHere) => {
                return Err(BunError::SecretKeyPending {
                    app_name: app_name.to_string(),
                    namespace: namespace.to_string(),
                });
            }
            Err(refusal) => {
                return Err(BunError::DeployFailed {
                    app_name: app_name.to_string(),
                    reason: match refusal {
                        SealedLaunchRefusal::KeyDoesNotUnwrap => {
                            crate::sesame::secret::key_does_not_unwrap(namespace)
                        }
                        _ => "encrypted secrets require cluster security state (unavailable here)"
                            .to_string(),
                    },
                });
            }
        };
        // Claim test storage and provision every bind source before launch.
        if let Err(error) = self.prepare_storage(app_name, namespace, spec).await {
            self.fail_unrestorable_copy(instance_id, &error).await;
            return Err(error);
        }

        // The per-instance identity dir must exist before create (PKI7).
        if let Err(e) = self.prepare_instance_identity(instance_id).await {
            crate::diag!("bun: warning: {e}");
        }

        // Mount the host paths the policy approves now, resolved (#797).
        // LOOP-INLINE: the container is built from the approved paths; symlinks resolve on a blocking thread, and an app with none does no I/O
        let spec = self.supervisor.approve_host_paths(app_name, spec).await?;
        let oci_spec = Self::oci_spec_off_runtime(
            app_name,
            namespace,
            &spec,
            &instance_id.0,
            host_port,
            &cgroup_str,
            &self.volumes_dir,
            netns_path,
            identities,
        )
        .await?;

        Ok(PreparedInstance {
            oci_spec,
            cgroup_path,
            has_init: !spec.init.is_empty(),
        })
    }

    /// A rehearsal copy whose archive can't be restored (#632) fails the
    /// same way every time (a wrong key, a corrupted archive), so its
    /// instance fails at once with the reader's code in its reason, which
    /// `relish snapshot rehearse` reads back. A store or disk that failed
    /// for a moment leaves it to retry.
    async fn fail_unrestorable_copy(&mut self, instance_id: &InstanceId, error: &BunError) {
        let reason = error.to_string();
        if crate::rehearsal::seed::failure_code(&reason).is_some_and(|(_, retry)| !retry) {
            self.record_launch_failure(instance_id, reason).await;
        }
    }

    /// The runtime refused to launch `instance_id` because its binary can't
    /// run here (#881). Launching it again fails the same way, so the
    /// instance is `Failed` at once, keeping the reason for `relish apps`
    /// and `relish wtf`, instead of waiting in `Starting`.
    pub(super) async fn record_launch_failure(&mut self, instance_id: &InstanceId, reason: String) {
        let Some(instance) = self.supervisor.get_instance_mut(instance_id) else {
            return;
        };
        if let Ok(failed) = instance.state.transition_to(ContainerState::Failed) {
            instance.state = failed;
        }
        instance.retry_pending = false;
        instance.launch_failure = Some(reason.clone());
        let app = instance.app_name.clone();
        let namespace = instance.namespace.clone();
        self.record_event(
            crate::bun::events::EventKind::Deploy,
            crate::bun::events::EventSeverity::Warning,
            Some(app),
            Some(namespace),
            format!("instance {instance_id} cannot launch: {reason}"),
        )
        .await;
    }

    /// Post-start bookkeeping for a fresh instance (the loop side of the tail
    /// of `drive_instance_startup`): journal its service-map backend, record
    /// the container IP, transition to HealthWait (→Running if no health
    /// checks), and finish kernel networking.
    ///
    /// The backend's journal write comes first and waits only until the
    /// turn's deadline (#1263). While it is in flight nothing about the
    /// start is recorded: the instance stays `Starting`, the op answers
    /// `StillRunning`, and the deploy worker's next ask finds the backend
    /// journalled and does the rest without writing it again.
    ///
    /// The adoption record's write comes next, the same way (#1853). Only
    /// once it has landed does the instance get its log forwarder, its state
    /// and its place in the service map, so an ask after `StillRunning`
    /// repeats nothing that can't be repeated.
    pub(super) async fn finish_fresh_instance(
        &mut self,
        instance_id: &InstanceId,
        app_name: &str,
        namespace: &str,
        evidence: &launch_evidence::LaunchEvidence,
    ) -> Result<(), BunError> {
        self.record_launch_execution(instance_id, &evidence.execution)?;
        let service_id = crate::onion::service_id::ServiceId::new(namespace, app_name);
        let instance = self.supervisor.get_instance(instance_id).ok_or_else(|| {
            BunError::InstanceNotFound {
                instance_id: instance_id.clone(),
            }
        })?;
        // Starting → HealthWait, then immediately to Running if no health checks
        let mut state = instance.state.transition_to(ContainerState::HealthWait)?;
        if instance.health_config.is_none() {
            state = state.transition_to(ContainerState::Running)?;
        }
        let mut candidate = self.service_map.clone();
        if let Some(host_port) = instance.host_port {
            let backend = self.local_backend(
                instance_id,
                &service_id,
                evidence.container_ip,
                host_port,
                state == ContainerState::Running,
            );
            candidate
                .add_backend(&service_id, backend)
                .map_err(|error| BunError::BackendPublication {
                    service: service_id.clone(),
                    reason: error.to_string(),
                })?;
        }
        let landing = self
            .journal_publication_within_turn(
                &service_id,
                &candidate,
                LoopBranch::DeployOp,
                "finish_fresh_instance/landed",
            )
            .await?;
        discovery_ownership::still_running_unless_landed(landing, || {
            format!("journalling {instance_id}'s backend")
        })?;

        self.persist_instance_record(instance_id, evidence).await?;
        self.spawn_log_forwarder(instance_id, app_name, namespace);
        if let Some(instance) = self.supervisor.get_instance_mut(instance_id) {
            instance.container_ip = evidence.container_ip;
            instance.state = state;
            instance.became_ready |= state == ContainerState::Running;
            if state == ContainerState::HealthWait {
                // Its startup window starts now (#634).
                instance.health_counters.start_startup(Instant::now());
            }
        }
        self.service_map = candidate;
        self.finish_journalled_networking(&service_id).await
    }

    pub(super) async fn reserve_rolling_instance(
        &mut self,
        id: &InstanceId,
        app_name: &str,
        namespace: &str,
        spec: &AppSpec,
    ) -> Result<Option<u16>, BunError> {
        if let Some(owner) = self.supervisor.get_instance(id) {
            return Err(BunError::DeployFailed {
                app_name: app_name.into(),
                reason: format!(
                    "instance {id} is still owned by {}/{}",
                    owner.namespace, owner.app_name
                ),
            });
        }
        // LOOP-INLINE: in-memory lock, no I/O
        let host_port = self
            .supervisor
            .claim_host_port(spec, &crate::meat::AppId::new(app_name, namespace))
            .await?;
        if let Err(error) = self.supervisor.reserve_execution(
            id.clone(),
            &crate::meat::AppId::new(app_name, namespace),
            crate::meat::admission::app_requests(spec),
        ) {
            if let Some(port) = host_port {
                // LOOP-INLINE: in-memory lock, no I/O
                self.supervisor.port_allocator.release(port).await?;
            }
            return Err(error);
        }
        self.supervisor.instances.insert(
            id.clone(),
            crate::bun::supervisor::WorkloadInstance {
                id: id.clone(),
                app_name: app_name.into(),
                namespace: namespace.into(),
                state: ContainerState::Preparing,
                health_counters: Default::default(),
                restart_count: 0,
                backoff_step: 0,
                last_restart: None,
                host_port,
                container_ip: None,
                created_at: Instant::now(),
                restart_policy: Default::default(),
                health_config: None,
                retry_pending: false,
                image: spec.image.clone().unwrap_or_default(),
                oci_spec: None,
                launch_spec: Some(spec.clone()),
                identity: None,
                identity_mount: None,
                launch_failure: None,
                restart_cause: None,
                became_ready: false,
            },
        );
        self.supervisor
            .app_instances
            .entry((app_name.into(), namespace.into()))
            .or_default()
            .push(id.clone());
        Ok(host_port)
    }

    /// Fast pre-create bookkeeping for a rolling-redeploy instance: fail closed
    /// on undecryptable secrets, prepare its identity dir, build the OCI spec.
    /// The spawned task then creates and starts it off the loop.
    pub(super) async fn prepare_rolling_instance(
        &mut self,
        instance_id: &InstanceId,
        app_name: &str,
        namespace: &str,
        spec: &AppSpec,
        host_port: Option<u16>,
    ) -> Result<crate::grill::oci::OciSpec, BunError> {
        // A replacement never went through `admit_app`, so the node gate for
        // runtime knobs (#1122) holds here, before anything is prepared.
        self.supervisor.admit_runtime_knobs(app_name, spec)?;
        let identities = match self.identities_for(namespace, spec).await {
            Ok(identities) => identities,
            Err(SealedLaunchRefusal::KeyNotHere) => {
                return Err(BunError::SecretKeyPending {
                    app_name: app_name.to_string(),
                    namespace: namespace.to_string(),
                });
            }
            Err(refusal) => {
                return Err(BunError::DeployFailed {
                    app_name: app_name.to_string(),
                    reason: format!(
                        "cannot start {}: {}",
                        instance_id.0,
                        match refusal {
                            SealedLaunchRefusal::KeyDoesNotUnwrap => {
                                crate::sesame::secret::key_does_not_unwrap(namespace)
                            }
                            _ => "encrypted secrets require cluster security state".to_string(),
                        }
                    ),
                });
            }
        };
        if let Err(error) = self.prepare_storage(app_name, namespace, spec).await {
            self.fail_unrestorable_copy(instance_id, &error).await;
            return Err(error);
        }
        if let Err(e) = self.prepare_instance_identity(instance_id).await {
            crate::diag!("bun: warning: {e}");
        }
        let cgroup_path =
            crate::grill::cgroup::instance_cgroup_path(namespace, app_name, instance_id)?;
        self.supervisor.hold_workload_cgroup(app_name, namespace);
        // A replacement never went through `admit_app`, so this is its host
        // path check as well as the resolution of what to mount (#797).
        // LOOP-INLINE: the container is built from the approved paths; symlinks resolve on a blocking thread, and an app with none does no I/O
        let spec = self.supervisor.approve_host_paths(app_name, spec).await?;
        let oci_spec = Self::oci_spec_off_runtime(
            app_name,
            namespace,
            &spec,
            &instance_id.0,
            host_port,
            &cgroup_path.to_string_lossy(),
            &self.volumes_dir,
            None,
            identities,
        )
        .await?;
        let owner = self
            .supervisor
            .get_instance_mut(instance_id)
            .ok_or_else(|| BunError::InstanceNotFound {
                instance_id: instance_id.clone(),
            })?;
        owner.oci_spec = Some(oci_spec.clone());
        Ok(oci_spec)
    }

    /// Forget the old instances and register the healthy new ones after a
    /// redeploy: rebuild the service map and health config, register backends,
    /// finish kernel networking, store ingress, record history.
    ///
    /// Bookkeeping only (M7): the deploy worker has already drained and
    /// stopped every instance in `existing` off the command loop — no
    /// waiting happens here.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn finalise_rolling_deploy(
        &mut self,
        app_name: &str,
        namespace: &str,
        spec: &AppSpec,
        existing: &[InstanceId],
        new_ids: &[InstanceId],
        new_ports: &std::collections::HashMap<InstanceId, Option<u16>>,
        new_ips: &std::collections::HashMap<InstanceId, Option<std::net::Ipv4Addr>>,
        mut new_specs: std::collections::HashMap<InstanceId, crate::grill::oci::OciSpec>,
        now: Instant,
        started_at: SystemTime,
    ) -> Result<(), BunError> {
        let service_id = crate::onion::service_id::ServiceId::new(namespace, app_name);
        // The service as the rollout leaves it is journalled before anything
        // else changes (#1336), waiting only until the turn's deadline. While
        // the write is in flight the op answers `StillRunning` with nothing
        // changed, and the worker's next ask finds it recorded. A refused
        // registration journals nothing, and fails below, after the old
        // bookkeeping and keeping the reservation, as it always has.
        let rolled_out = self.rolled_out_services(&service_id, spec, new_ids, new_ports, new_ips);
        if let Ok(candidate) = &rolled_out {
            let landing = self
                .journal_publication_within_turn(
                    &service_id,
                    candidate,
                    LoopBranch::DeployOp,
                    "finalise_rolling_deploy/landed",
                )
                .await?;
            discovery_ownership::still_running_unless_landed(landing, || {
                format!("journalling {service_id}'s replacements")
            })?;
        }
        // From here to `self.service_map = rolled_out?` below, a failed
        // backend add, retirement or kernel withdrawal returns with the
        // journal already recording the rolled-out service and memory still
        // on the old one. That's safe, so `rolled_out` isn't applied early:
        // the journal is a write-ahead record of what might be exposed, and
        // being ahead of memory only makes it claim more than is exposed.
        // A restart withdraws everything the journal names before it
        // publishes anything, and this service's next publication, built
        // from memory, journals over it. Only the opposite, something
        // exposed that the journal doesn't name, would be unsafe (#351).
        // Applying `rolled_out` before the bookkeeping instead would let
        // that bookkeeping change the map the journal recorded.
        // DEP5: the worker routed traffic to the fresh instances (published
        // backends) before draining and stopping the old ones, so by the time
        // this op runs the cut-over has already happened. What's left is to
        // tear the old bookkeeping down and install the new.
        // A failed first cleanup must not leave another exited old instance
        // eligible for the crash-restart driver.
        for old_id in existing {
            self.retain_stopped_instance(old_id);
        }
        // M7: publishing backends and retiring old instances now happen
        // incrementally as the rollout steps, so by the time we get here both
        // are usually already done. These loops are idempotent catch-ups for
        // anything the stepped path didn't cover (a zero-port app, or an
        // instance the planner retired before this call).
        if spec.port.is_some() {
            for new_id in new_ids {
                if let Some(host_port) = new_ports.get(new_id).copied().flatten() {
                    let backend = self.local_backend(
                        new_id,
                        &service_id,
                        new_ips.get(new_id).copied().flatten(),
                        host_port,
                        true,
                    );
                    self.service_map
                        .add_backend(&service_id, backend)
                        .map_err(|error| BunError::BackendPublication {
                            service: service_id.clone(),
                            reason: error.to_string(),
                        })?;
                }
            }
            self.rebuild_routing_table().await;
        }

        for old_id in existing {
            match self.finish_retire_bookkeeping(old_id).await {
                // The tick finishes either: one waits on the leader or on a
                // runtime inventory that didn't answer within the turn
                // (#2710), the other on disk cleanup running off the loop.
                // Neither is a reason to fail a rollout whose replacements
                // already serve: a retry would start another fleet.
                Err(BunError::ProducerReleasePending { .. } | BunError::StillRunning { .. }) => {
                    self.defer_retirement(old_id)
                }
                result => result?,
            }
        }
        // In a cluster the kernel entry also names other nodes' backends and
        // the new replicas; only the old instances leave it (#481). The
        // stepped rollout took them out of the local map, not the installed
        // view, so every local backend there that isn't a replacement is old.
        let replaced: Vec<InstanceId> = self
            .service_map_tx
            .borrow()
            .resolve(&service_id)
            .map(|entry| {
                entry
                    .backends
                    .iter()
                    .filter(|backend| backend.local)
                    .filter(|backend| !new_ids.iter().any(|new| new.0 == backend.instance_id))
                    .map(|backend| InstanceId(backend.instance_id.clone()))
                    .collect()
            })
            .unwrap_or_default();
        if !self
            .withdraw_backends_from_view(&service_id, &replaced)
            .await?
        {
            self.withdraw_service_ebpf(&service_id).await?;
        }
        for new_id in new_ids {
            let host_port = new_ports.get(new_id).copied().flatten();
            let health_config = crate::bun::health::HealthCheckConfig::for_app(spec);
            if let Some(ref cfg) = health_config {
                self.supervisor
                    .register_health(new_id.clone(), cfg.clone(), now);
            }
            let (identity, identity_mount) = self
                .supervisor
                .get_instance_mut(new_id)
                .map(|owner| (owner.identity.take(), owner.identity_mount.take()))
                .unwrap_or_default();
            self.supervisor.instances.insert(
                new_id.clone(),
                crate::bun::supervisor::WorkloadInstance {
                    id: new_id.clone(),
                    app_name: app_name.to_string(),
                    namespace: namespace.to_string(),
                    state: crate::grill::state::ContainerState::Running,
                    health_counters: crate::bun::health::HealthCounters::new(),
                    restart_count: 0,
                    backoff_step: 0,
                    last_restart: None,
                    host_port,
                    container_ip: new_ips.get(new_id).copied().flatten(),
                    created_at: now,
                    restart_policy: crate::bun::restart::RestartPolicy::default(),
                    health_config,
                    retry_pending: false,
                    image: spec.image.clone().unwrap_or_default(),
                    oci_spec: new_specs.remove(new_id),
                    launch_spec: Some(spec.clone()),
                    identity,
                    identity_mount,
                    launch_failure: None,
                    restart_cause: None,
                    became_ready: false,
                },
            );
        }
        let key = (app_name.to_string(), namespace.to_string());
        self.supervisor.app_instances.insert(key, new_ids.to_vec());

        // Re-registration can be refused: a stop that withdrew the council's
        // allocation mid-rollout leaves nothing to register against. The
        // retained replacements then retire by proving withdrawal against
        // this local reservation, so a refusal leaves it in place.
        //
        // The old bookkeeping above changed only this service's entry, which
        // the rolled-out map replaces whole, so this is exactly the map the
        // journal now records.
        self.service_map = rolled_out?;
        self.finish_journalled_networking(&service_id).await?;
        // The rolled-out spec owns the route now (#307): a changed host
        // replaces the old one, and a spec without ingress drops it. The
        // stopped-app restore before the rollout only inserts when nothing
        // is stored, so this is where a running app's route changes.
        let key = (namespace.to_string(), app_name.to_string());
        match &spec.ingress {
            Some(ingress) => {
                self.ingress_configs.insert(key, ingress.clone());
            }
            None => {
                self.ingress_configs.remove(&key);
            }
        }
        self.rebuild_routing_table().await;

        let entry = crate::meat::deploy_types::DeployHistoryEntry::finished(
            crate::meat::types::AppId::new(app_name, namespace),
            spec,
            crate::meat::deploy_types::DeployResult::Completed,
            started_at,
            new_ids.len(),
            new_ids.len(),
        );
        self.deploy_history.write().await.record(entry);
        Ok(())
    }

    /// The service map a rollout leaves: `service_id` registered afresh,
    /// with only the replacements' backends, and every other service as it
    /// is. `service_map` itself doesn't change. A refused registration
    /// (an allocation a stop withdrew mid-rollout) is the error.
    fn rolled_out_services(
        &mut self,
        service_id: &crate::onion::service_id::ServiceId,
        spec: &AppSpec,
        new_ids: &[InstanceId],
        new_ports: &std::collections::HashMap<InstanceId, Option<u16>>,
        new_ips: &std::collections::HashMap<InstanceId, Option<std::net::Ipv4Addr>>,
    ) -> Result<crate::onion::service_map::ServiceMap, BunError> {
        // Registration works on `service_map` in place, so build the result
        // there and put the original back.
        let current = self.service_map.clone();
        let _ = self.service_map.unregister(service_id);
        let registered = match spec.port {
            Some(port) => self
                .register_replacement_service(service_id, port, spec, new_ids, new_ports, new_ips),
            None => Ok(()),
        };
        let rolled_out = std::mem::replace(&mut self.service_map, current);
        registered.map(|()| rolled_out)
    }

    /// Refuse user/cleanup stops while a deploy can still mutate the target.
    pub(super) async fn refuse_while_deploying(
        &self,
        app_name: &str,
        namespace: &str,
    ) -> Result<(), BunError> {
        // Worker completion releases ownership only after its last runtime
        // mutation. Refuse before retiring a schedule or claiming a stop.
        // Both command admission and cron firing run on this same event loop.
        // LOOP-INLINE: in-memory lock, no I/O
        if let Some(operation) = self
            .deploy_operations
            .snapshot()
            .await
            .active_deploys
            .into_iter()
            .find(|operation| {
                operation
                    .targets
                    .iter()
                    .any(|target| target.name == app_name && target.namespace == namespace)
            })
        {
            return Err(BunError::WorkloadBusy {
                app_name: app_name.to_owned(),
                namespace: namespace.to_owned(),
                operation_id: operation.id,
            });
        }
        Ok(())
    }
}

/// Which instance of which app a launch is for: what a secret provider is
/// told, and what a refusal names.
#[derive(Debug, Clone, Copy)]
pub(super) struct LaunchTarget<'a> {
    pub(super) instance_id: &'a InstanceId,
    pub(super) app_name: &'a str,
    pub(super) namespace: &'a str,
}

/// Resolve `spec`'s `PROVIDER[...]` env values, close its host port to
/// non-members, then create the instance from the resolved spec (#1123,
/// #2537). Returns the spec it was created from, so
/// its init containers get the same environment.
///
/// This runs on a deploy or restart task, never on the agent loop: a
/// provider may take up to its timeout. The resolved spec lives only here
/// and in the runtime. What the supervisor keeps is `spec`, with the
/// references, so every restart asks the provider again.
///
/// A provider that fails refuses the launch with
/// [`LaunchProblem::SecretUnavailable`](crate::grill::LaunchProblem), the
/// same way a missing binary does (#881), so the instance fails closed with
/// the reason in `relish apps` and `relish wtf`.
pub(super) async fn create_with_secrets<'s, G: Grill>(
    grill: &G,
    providers: &crate::sesame::secret_provider::SecretProviders,
    perimeter: &crate::firewall::published::PublishedPorts,
    target: LaunchTarget<'_>,
    spec: &'s crate::grill::oci::OciSpec,
) -> Result<std::borrow::Cow<'s, crate::grill::oci::OciSpec>, crate::grill::GrillError> {
    let launch = if crate::sesame::secret_provider::needs_resolution(&spec.process.provider_env) {
        let context = crate::sesame::secret_provider::LaunchContext {
            namespace: target.namespace,
            app: target.app_name,
            instance: &target.instance_id.0,
        };
        let env = providers
            .resolve_env(&spec.process.env, &spec.process.provider_env, context)
            .await
            .map_err(|error| crate::grill::GrillError::LaunchRefused {
                instance: target.instance_id.clone(),
                problem: error.into(),
            })?;
        let mut resolved = spec.clone();
        resolved.process.env = env;
        // The runtime gets secrets, not references.
        resolved.process.provider_env.clear();
        std::borrow::Cow::Owned(resolved)
    } else {
        std::borrow::Cow::Borrowed(spec)
    };
    // The port joins the perimeter's set before anything can listen on it,
    // so it's never open to outsiders, not even for a moment (#2537).
    if let Some(mapping) = &launch.port_mapping {
        perimeter.cover(mapping.host_port).await.map_err(|error| {
            crate::grill::GrillError::StartFailed {
                instance: target.instance_id.clone(),
                reason: error.to_string(),
            }
        })?;
    }
    grill.create(target.instance_id, &launch).await?;
    Ok(launch)
}
