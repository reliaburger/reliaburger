/// Runc-based container runtime (Linux only).
///
/// Implements the `Grill` trait by calling the `runc` CLI directly.
/// Simpler than containerd gRPC — no protobuf, no gRPC client. Just
/// `tokio::process::Command` calling the `runc` binary. This proves
/// the OCI specs we've been generating since day one actually work.
///
/// Supports rootless mode via user namespaces and `--rootless` flag,
/// and pulls real OCI images from Docker Hub when the spec's root
/// path looks like an image reference.
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Mutex;

use super::command::RuntimeCommandExecutor;
use super::image::{ImageStore, looks_like_image_ref};
use super::netns::{self, ContainerNetwork, PortMapHandle};
use super::oci::OciSpec;
use super::state::ContainerState;
use super::{GrillError, InstanceId};

mod owned;

/// How often a node that keeps creating containers looks for image
/// generations nothing uses (#2423). A full image filesystem looks at the
/// next create whatever the interval.
const IMAGE_COLLECTION_INTERVAL: Duration = Duration::from_secs(3600);

/// How long a generation a pull handed out, or a tree an unpack left
/// without its marker, is spared by the collector.
const IMAGE_COLLECTION_GRACE: Duration = Duration::from_secs(3600);

/// Every image generation a bundle under `bundle_base` uses: the lower of a
/// writable overlay (its `rootfs-lower` marker) or the root a read-only
/// container runs straight from (its config.json). An error means the set
/// may be incomplete, and the caller must not collect with it.
pub(crate) fn live_image_generations(bundle_base: &Path) -> std::io::Result<HashSet<PathBuf>> {
    let mut live = HashSet::new();
    let entries = match std::fs::read_dir(bundle_base) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(live),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let bundle = entry.path();
        if let Some(lower) = super::rootfs::lower_generation(&bundle) {
            live.insert(lower);
        }
        let bytes = match std::fs::read(bundle.join("config.json")) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let spec: serde_json::Value =
            serde_json::from_slice(&bytes).map_err(std::io::Error::other)?;
        if let Some(root) = spec.pointer("/root/path").and_then(|path| path.as_str()) {
            let root = PathBuf::from(root);
            live.insert(std::fs::canonicalize(&root).unwrap_or(root));
        }
    }
    Ok(live)
}

/// Runc-based Grill implementation.
///
/// Calls the `runc` binary for each operation. Requires `runc` to be
/// installed and in PATH. Supports rootless mode for non-root users.
#[derive(Clone)]
pub struct RuncGrill {
    /// Base directory for OCI bundles.
    bundle_base: PathBuf,
    /// Independent owners that run every Runc command and outlive Bun.
    ownership: owned::Ownership,
    /// Image store for pulling and caching OCI images.
    image_store: ImageStore,
    /// Whether to run in rootless mode (user namespaces, no sudo).
    rootless: bool,
    /// Runc state directory (`--root` flag). Must be writable by the
    /// current user; in rootless mode this is under $XDG_RUNTIME_DIR.
    state_dir: PathBuf,
    /// Executable used for every invocation, including the foreground launcher.
    runc_program: PathBuf,
    /// Per-container network namespaces (root mode only).
    /// Rootless mode uses slirp4netns instead.
    networks: Arc<Mutex<HashMap<InstanceId, ContainerNetwork>>>,
    /// Active host-port publications, torn down with the container.
    port_handles: Arc<Mutex<HashMap<InstanceId, PortMapHandle>>>,
    /// Instances whose own exit is confirmed but whose network stays for a
    /// sidecar still running in it, each with its clock (#1315). In memory
    /// only: a restarted Bun starts each clock again.
    held_networks: Arc<Mutex<HashMap<InstanceId, owned::NetworkHold>>>,
    /// Node index for IP address assignment (maps to a /23 subnet).
    node_index: u16,
    /// Durable reservations, including incomplete network setup.
    network_leases: super::network_leases::NetworkLeases,
    /// Per-instance lifecycle serialisation prevents stale cleanup deleting a successor.
    lifecycle: Arc<Mutex<HashMap<InstanceId, std::sync::Weak<Mutex<()>>>>>,
    /// Nameserver written into each container's /etc/resolv.conf, so
    /// `.internal` names resolve inside containers. `None` leaves the
    /// image's resolv.conf untouched (host DNS).
    dns_nameserver: Option<std::net::Ipv4Addr>,
    /// Source identities change with network ownership, before workloads start.
    dns_sources: tokio::sync::watch::Sender<crate::onion::dns::DnsSourceNamespaces>,
    /// The agent's `[runtime] stop_confirmation_timeout_secs`, which bounds
    /// each stop and kill this runtime answers; a stop's patience with a
    /// late owner comes out of it (#2328).
    stop_confirmation: std::time::Duration,
}

impl RuncGrill {
    /// Create a RuncGrill whose Runc commands run under durable owners.
    ///
    /// `owner_executable` is the Bun binary; it is re-run in a hidden helper
    /// mode as each command's owner. Relative directories are made absolute,
    /// because owners outlive this process and its working directory.
    pub fn new(
        bundle_base: PathBuf,
        image_store: ImageStore,
        rootless: bool,
        state_dir: PathBuf,
        owner_executable: PathBuf,
    ) -> std::io::Result<Self> {
        let hostname = std::fs::read_to_string("/etc/hostname")
            .unwrap_or_else(|_| "localhost".to_string())
            .trim()
            .to_string();
        Self::for_hostname(
            bundle_base,
            image_store,
            rootless,
            state_dir,
            owner_executable,
            &hostname,
        )
    }

    /// [`RuncGrill::new`] on a host named `hostname`. The name only seeds
    /// the container subnet the first time this runtime's directories are
    /// used; after that the subnet stays, whatever the host is called
    /// (#2420).
    pub(crate) fn for_hostname(
        bundle_base: PathBuf,
        image_store: ImageStore,
        rootless: bool,
        state_dir: PathBuf,
        owner_executable: PathBuf,
        hostname: &str,
    ) -> std::io::Result<Self> {
        let bundle_base = std::path::absolute(&bundle_base)?;
        let node_index = super::network_leases::persisted_node_index(
            &bundle_base,
            hostname,
            &super::network_leases::host_networks_on_this_node(),
        )?;
        let state_dir = std::path::absolute(&state_dir)?;
        // Rootful containers run in the node's user namespace, so their
        // image files must be owned by ids that namespace maps (D1).
        let image_store = if rootless {
            image_store
        } else {
            image_store.with_owner_shift(super::userns::HOST_ID_BASE)
        };
        Ok(Self {
            network_leases: super::network_leases::NetworkLeases::new(bundle_base.clone()),
            lifecycle: Arc::new(Mutex::new(HashMap::new())),
            bundle_base,
            ownership: owned::Ownership::new(owner_executable),
            image_store,
            rootless,
            state_dir,
            runc_program: PathBuf::from("runc"),
            networks: Arc::new(Mutex::new(HashMap::new())),
            port_handles: Arc::new(Mutex::new(HashMap::new())),
            held_networks: Arc::new(Mutex::new(HashMap::new())),
            node_index,
            dns_nameserver: None,
            dns_sources: tokio::sync::watch::channel(
                crate::onion::dns::DnsSourceNamespaces::default(),
            )
            .0,
            stop_confirmation: crate::config::node::RuntimeSection::default()
                .stop_confirmation_timeout(),
        })
    }

    /// Bound stops and kills by the agent's configured stop confirmation
    /// timeout rather than its default.
    pub fn with_stop_confirmation_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.stop_confirmation = timeout;
        self
    }

    async fn lock_lifecycle(&self, instance: &InstanceId) -> tokio::sync::OwnedMutexGuard<()> {
        let lock = {
            let mut locks = self.lifecycle.lock().await;
            locks.retain(|_, lock| lock.strong_count() > 0);
            match locks.get(instance).and_then(std::sync::Weak::upgrade) {
                Some(lock) => lock,
                None => {
                    let lock = Arc::new(Mutex::new(()));
                    locks.insert(instance.clone(), Arc::downgrade(&lock));
                    lock
                }
            }
        };
        lock.lock_owned().await
    }

    /// Subscribe to namespace identities for this runtime's isolated addresses.
    pub fn dns_source_namespaces(
        &self,
    ) -> tokio::sync::watch::Receiver<crate::onion::dns::DnsSourceNamespaces> {
        self.dns_sources.subscribe()
    }

    /// Publish while holding the network lock so concurrent lifecycle updates
    /// cannot overwrite a newer source snapshot with an older one.
    fn publish_dns_sources(&self, networks: &HashMap<InstanceId, ContainerNetwork>) {
        self.dns_sources
            .send_replace(crate::onion::dns::DnsSourceNamespaces::from_bindings(
                networks.iter().filter_map(|(id, network)| {
                    let identity = super::InstanceIdentity::parse(&id.0)?;
                    Some((network.container_ip.into(), identity.namespace))
                }),
            ));
    }

    /// Point containers' `/etc/resolv.conf` at this nameserver.
    ///
    /// The address must be reachable from inside container network
    /// namespaces (i.e. not a host-loopback address like 127.0.0.53 —
    /// use the node's bridge/gateway IP).
    pub fn with_dns_nameserver(mut self, nameserver: std::net::Ipv4Addr) -> Self {
        self.dns_nameserver = Some(nameserver);
        self
    }

    /// Node-side address that rootful container namespaces use as their
    /// default gateway and DNS resolver endpoint.
    pub fn dns_gateway_address(&self) -> Option<std::net::Ipv4Addr> {
        (!self.rootless).then(|| netns::gateway_ip(self.node_index))
    }

    /// Whether this grill uses rootless runc.
    pub fn is_rootless(&self) -> bool {
        self.rootless
    }

    /// The image store this runtime pulls through. Clones share the
    /// cluster-source slot, so installing a source on the returned
    /// handle affects this grill's pulls.
    /// Bounded private helper/socket sources alongside owned bundles.
    pub(crate) fn executor_directory(&self) -> PathBuf {
        self.bundle_base.join(".executors")
    }

    /// The node's private directory for `ip -batch` files (#2621).
    fn ip_batch_directory(&self) -> PathBuf {
        self.bundle_base.join(".ip-batch")
    }

    /// Remove what a killed Bun left for this runtime: the `ip -batch`
    /// files whose commands were running when it died (#2621). Bun calls it
    /// once at startup, before recovery and before any network setup, while
    /// it holds the node's data directory alone. A command never runs again
    /// after a crash (recovery retires or cancels it), and an `ip` already
    /// running has its file open, so nothing still needs one.
    pub async fn remove_owner_leftovers(&self) -> std::io::Result<()> {
        let directory = self.ip_batch_directory();
        tokio::task::spawn_blocking(move || netns::remove_ip_batch_leftovers(&directory))
            .await
            .map_err(std::io::Error::other)?
    }

    pub fn image_store(&self) -> &ImageStore {
        &self.image_store
    }
}

impl RuncGrill {
    /// Prepare the bundle for `spec`. Returns the stop signal the image asks
    /// for, when the caller has one to record (#1309).
    async fn prepare_with_commands(
        &self,
        instance: &InstanceId,
        spec: &OciSpec,
        container_index: Option<u16>,
        commands: &impl RuntimeCommandExecutor,
    ) -> Result<Option<super::stop::StopSignal>, GrillError> {
        let bundle_dir = self.bundle_base.join(&instance.0);
        // The bundle will hold the decrypted environment: root-only.
        let private = bundle_dir.clone();
        // Container root's host group passes through a rootful bundle; a
        // rootless container's root is the bundle's owner (#2412).
        let group = (!self.rootless).then_some(super::userns::HOST_ID_BASE);
        tokio::task::spawn_blocking(move || {
            super::bundle::create_private_directory(&private, group)
        })
        .await
        .map_err(std::io::Error::other)
        .and_then(|result| result)
        .map_err(|e| GrillError::StartFailed {
            instance: instance.clone(),
            reason: format!("failed to create bundle dir: {e}"),
        })?;

        let mut spec = spec.clone();
        let mut rootfs_mount = None;

        if self.rootless && looks_like_image_ref(&spec.root.path) && !spec.root.readonly {
            return Err(GrillError::StartFailed {
                instance: instance.clone(),
                reason: "rootless runc cannot safely isolate a writable image rootfs; use a read-only rootfs or rootful runc"
                    .to_string(),
            });
        }

        if self.rootless && self.dns_nameserver.is_some() {
            return Err(GrillError::StartFailed {
                instance: instance.clone(),
                reason: "rootless runc has no supervised workload DNS path".to_string(),
            });
        }

        if self.rootless
            && let Some(problem) = spec.runtime_knobs_refusal("rootless runc")
        {
            return Err(GrillError::LaunchRefused {
                instance: instance.clone(),
                problem,
            });
        }

        // A sidecar joins its parent's named namespace (#1120). Rootless
        // runc names none, and the parent's must still be there.
        if let Some(joined) = spec.joined_network() {
            let reason = if self.rootless {
                Some("rootless runc can't share a network namespace with a sidecar".to_string())
            } else if !std::path::Path::new(joined).exists() {
                Some(format!("the parent's network namespace {joined} is gone"))
            } else {
                None
            };
            if let Some(reason) = reason {
                return Err(GrillError::StartFailed {
                    instance: instance.clone(),
                    reason,
                });
            }
        }

        // Set up per-container networking (root mode only, non-rootless).
        // For rootless, slirp4netns is set up after runc create (needs PID).
        if !self.rootless && spec.joined_network().is_none() {
            let container_index = container_index.ok_or_else(|| GrillError::StartFailed {
                instance: instance.clone(),
                reason: "missing durable network reservation".into(),
            })?;

            match netns::setup_container_network_with_commands(
                commands,
                &self.ip_batch_directory(),
                instance,
                self.node_index,
                container_index,
                false,
            )
            .await
            {
                Ok(network) => {
                    // Update the OCI spec to join our pre-created network namespace
                    let ns_path_str = network.namespace_path.to_string_lossy().to_string();
                    for ns in &mut spec.linux.namespaces {
                        if ns.ns_type == "network" {
                            ns.path = Some(ns_path_str.clone());
                        }
                    }

                    // Publish the app's port: host_port on the node DNATs
                    // (root: map element) or proxies (rootless) to the
                    // container. A failure here is fatal (M2): a container whose
                    // published port never listens must not be reported Running,
                    // so fail the prepare instead of just logging.
                    if let Some(pm) = &spec.port_mapping {
                        let handle = netns::add_port_mapping_with_commands(
                            commands,
                            &network,
                            pm.host_port,
                            pm.container_port,
                        )
                        .await
                        .map_err(|e| GrillError::StartFailed {
                            instance: instance.clone(),
                            reason: format!(
                                "port mapping {}->{} failed: {e}",
                                pm.host_port, pm.container_port
                            ),
                        })?;
                        self.port_handles
                            .lock()
                            .await
                            .insert(instance.clone(), handle);
                    }

                    let mut networks = self.networks.lock().await;
                    networks.insert(instance.clone(), network);
                    self.publish_dns_sources(&networks);
                }
                Err(e) => {
                    // The address is reserved and owned; a workload without
                    // its network would hold that reservation for nothing.
                    return Err(GrillError::StartFailed {
                        instance: instance.clone(),
                        reason: format!("failed to create container network: {e}"),
                    });
                }
            }
        }

        // If root.path looks like an image reference, pull and unpack it
        let from_image = looks_like_image_ref(&spec.root.path);
        let mut image_stop_signal = None;
        if from_image {
            let pulled = self
                .image_store
                .pull_and_unpack(&spec.root.path)
                .await
                .map_err(|error| GrillError::from_image(instance, error))?;
            // The image's STOPSIGNAL (#1309). One Reliaburger can't send
            // doesn't stop the launch: the stop sends SIGTERM, and the
            // grace's force-kill still ends it.
            image_stop_signal = match pulled.config.stop_signal_for(spec.stop.as_ref()) {
                Ok(signal) => signal,
                Err(error) => {
                    crate::diag!(
                        "grill: {instance}: the image's STOPSIGNAL can't be used, so a stop \
                         sends SIGTERM; set stop_signal in the app to choose another: {error}"
                    );
                    None
                }
            };
            let lower = pulled.rootfs;
            // Resolving the image's user reads the rootfs, and handing the
            // identity directory over chowns a tree: the blocking pool's work
            // (#1887).
            let rootless = self.rootless;
            let (id, rootfs) = (instance.clone(), lower.clone());
            spec = tokio::task::spawn_blocking(move || {
                let mut spec = spec;
                apply_image_config(rootless, &id, &mut spec, &pulled.config, &rootfs).map(|()| spec)
            })
            .await
            .map_err(|error| GrillError::StartFailed {
                instance: instance.clone(),
                reason: format!("applying the image config stopped: {error}"),
            })??;
            // An init container borrows the app's volumes: handing them to
            // its user would take them from the app's (#701). Root in the
            // container's user namespace can write them as they are.
            if !self.rootless && !spec.initialiser {
                prepare_volumes(instance, &spec).await?;
            }

            if spec.root.readonly {
                // A read-only OCI root cannot mutate the shared generation, so
                // it is safe to point runc at the immutable lower directly.
                spec.root.path = tokio::fs::canonicalize(&lower)
                    .await
                    .unwrap_or(lower)
                    .to_string_lossy()
                    .to_string();
            } else {
                // Writable workloads get a private upper layer. The image
                // generation remains the shared, content-addressed lower.
                let mounted = super::rootfs::mount_private(lower, bundle_dir.clone())
                    .await
                    .map_err(|error| GrillError::StartFailed {
                        instance: instance.clone(),
                        reason: format!("failed to isolate writable image rootfs: {error}"),
                    })?;
                spec.root.path = mounted.path().to_string_lossy().to_string();
                rootfs_mount = Some(mounted);
            }
        } else {
            // Without an image there is no config to resolve against: the
            // process is what the spec says.
            spec.process.overrides = None;
            // No image to pull — create an empty rootfs directory and point the
            // spec at its absolute path (same rationale as above).
            let rootfs = bundle_dir.join("rootfs");
            tokio::fs::create_dir_all(&rootfs)
                .await
                .map_err(|e| GrillError::StartFailed {
                    instance: instance.clone(),
                    reason: format!("failed to create rootfs: {e}"),
                })?;
            spec.root.path = tokio::fs::canonicalize(&rootfs)
                .await
                .unwrap_or(rootfs)
                .to_string_lossy()
                .to_string();
        }

        // Runtime knobs (#1122) go in after the user namespace has set the
        // default capabilities, so the added ones join them. The node writes
        // the network sysctls into the namespace it made; runc writes the
        // IPC ones.
        if let Some(knobs) = spec.runtime_knobs.clone() {
            let failed = |reason: String| GrillError::StartFailed {
                instance: instance.clone(),
                reason,
            };
            let devices = super::knobs::host_devices(&knobs)
                .await
                .map_err(|e| failed(e.to_string()))?;
            super::knobs::apply_to_spec(&mut spec, &knobs, |path| {
                devices.get(path).copied().ok_or_else(|| {
                    super::knobs::DeviceLookupError::NotADevice {
                        path: path.display().to_string(),
                    }
                })
            })
            .map_err(|e| failed(e.to_string()))?;
            let network_sysctls = super::knobs::take_network_sysctls(&mut spec);
            netns::write_sysctls_with_commands(commands, instance, &network_sysctls)
                .await
                .map_err(|e| failed(e.to_string()))?;
        }

        // Point the container at the node's DNS responder with a per-instance
        // read-only bind mount. Image rootfs directories are shared by every
        // instance of an image, so mutating rootfs/etc/resolv.conf here races
        // concurrent creates and leaks node-local configuration into the
        // unpacked image cache.
        if let Some(nameserver) = self.dns_nameserver {
            let resolv_path = tokio::fs::canonicalize(&bundle_dir)
                .await
                .unwrap_or_else(|_| bundle_dir.clone())
                .join("resolv.conf");
            let namespace = super::InstanceIdentity::parse(&instance.0).map(|id| id.namespace);
            let content =
                crate::onion::dns::container_resolv_conf(nameserver, namespace.as_deref());
            tokio::fs::write(&resolv_path, content)
                .await
                .map_err(|e| GrillError::StartFailed {
                    instance: instance.clone(),
                    reason: format!("failed to write per-instance resolv.conf: {e}"),
                })?;
            spec.mounts
                .retain(|mount| mount.destination != std::path::Path::new("/etc/resolv.conf"));
            spec.mounts.push(crate::grill::oci::OciMount {
                destination: std::path::PathBuf::from("/etc/resolv.conf"),
                source: Some(resolv_path),
                mount_type: Some("bind".to_string()),
                options: vec!["bind".to_string(), "ro".to_string()],
            });
        }

        // Apply rootless modifications if running as non-root
        if self.rootless {
            super::rootless::make_rootless(&mut spec, &instance.0);
        }

        // Ensure runc state directory exists
        tokio::fs::create_dir_all(&self.state_dir)
            .await
            .map_err(|e| GrillError::StartFailed {
                instance: instance.clone(),
                reason: format!("failed to create runc state dir: {e}"),
            })?;

        // Write the OCI spec as config.json. Its env holds decrypted
        // secrets, so only the owner may read it, and a crash mid-write
        // never leaves a truncated spec for runc.
        let spec_json = serde_json::to_vec_pretty(&spec).map_err(|e| GrillError::StartFailed {
            instance: instance.clone(),
            reason: format!("failed to serialise OCI spec: {e}"),
        })?;
        let private = bundle_dir.clone();
        tokio::task::spawn_blocking(move || super::bundle::write_spec(&private, &spec_json))
            .await
            .map_err(std::io::Error::other)
            .and_then(|result| result)
            .map_err(|e| GrillError::StartFailed {
                instance: instance.clone(),
                reason: format!("failed to write config.json: {e}"),
            })?;

        // Keep rollback armed until every fallible preparation step has
        // succeeded. Unwinding before here also drops the guard and releases
        // the host mount.
        if let Some(mounted) = rootfs_mount {
            mounted.commit();
        }
        if from_image {
            self.collect_images_in_background();
        }

        Ok(image_stop_signal)
    }

    /// Start an image collection pass on its own task when one is due
    /// (#2423). Unpacking is what grows the image store, so a create from
    /// an image is the time to look.
    fn collect_images_in_background(&self) {
        let store = self.image_store.clone();
        let bundle_base = self.bundle_base.clone();
        tokio::spawn(async move {
            let Some(_pass) = store.start_collection(IMAGE_COLLECTION_INTERVAL).await else {
                return;
            };
            let live = tokio::task::spawn_blocking(move || live_image_generations(&bundle_base))
                .await
                .map_err(std::io::Error::other)
                .and_then(|live| live);
            // `run_collection` records how the pass went for `relish wtf`
            // (#2524), including a live set it couldn't read.
            let now = crate::meat::batch_ids::epoch_now_secs();
            if let Some(report) = store
                .run_collection(live, IMAGE_COLLECTION_GRACE, now)
                .await
                && report != super::image::RootfsGcReport::default()
            {
                crate::diag!(
                    "grill: image collection removed {} generation(s), {} partial tree(s), \
                     {} manifest(s) and {} metadata file(s)",
                    report.generations_removed,
                    report.partials_removed,
                    report.manifests_removed,
                    report.metadata_removed
                );
            }
        });
    }
}

/// Resolve the process against the image config, then (rootful) move it
/// into the node's user namespace and hand it its identity directory.
/// Synchronous: it reads the rootfs and chowns a tree.
fn apply_image_config(
    rootless: bool,
    instance: &InstanceId,
    spec: &mut OciSpec,
    config: &super::image_config::ImageConfig,
    rootfs: &std::path::Path,
) -> Result<(), GrillError> {
    let failed = |reason: String| GrillError::StartFailed {
        instance: instance.clone(),
        reason,
    };
    super::image_config::resolve_process(&mut spec.process, config, rootfs)
        .map_err(|e| failed(e.to_string()))?;
    if rootless {
        return Ok(());
    }
    super::userns::apply(spec).map_err(|e| failed(e.to_string()))?;
    if let Some(identity) =
        super::userns::bind_source(spec, std::path::Path::new(IDENTITY_MOUNT)).cloned()
        && identity.is_dir()
    {
        super::userns::chown_to_container_user(&identity, spec).map_err(|e| {
            failed(format!(
                "failed to hand identity directory {} to the container user: {e}",
                identity.display()
            ))
        })?;
    }
    Ok(())
}

/// Where the workload identity directory appears inside a container.
const IDENTITY_MOUNT: &str = "/run/reliaburger/identity";

/// Make every read-write volume usable by the user-namespaced process.
///
/// Managed volumes (the ones the spec records in
/// [`OciSpec::managed_volumes`]) are handed to the container user. Every
/// other bind source is a host directory: the operator's, and never
/// chowned, whatever files sit beside it. When the mode bits say the
/// container user can't write to one, Bun warns and starts the container
/// anyway, since it may only read. Rootless containers need none of this:
/// their single mapped id is the user that created the volume.
async fn prepare_volumes(instance: &InstanceId, spec: &OciSpec) -> Result<(), GrillError> {
    let user = &spec.process.user;
    let (Some(uid), Some(gid)) = (
        super::userns::host_id(user.uid),
        super::userns::host_id(user.gid),
    ) else {
        // userns::apply already refused ids outside the range.
        return Ok(());
    };
    let wanted = super::volume::VolumeOwner { uid, gid };
    let sources = volume_sources(spec);
    let container_user = format!("{}:{}", user.uid, user.gid);
    let prepared = tokio::task::spawn_blocking(move || {
        for source in sources {
            prepare_volume(&source, wanted, &container_user)?;
        }
        Ok::<(), String>(())
    })
    .await
    .map_err(|e| e.to_string())
    .and_then(|result| result);
    prepared.map_err(|reason| GrillError::StartFailed {
        instance: instance.clone(),
        reason,
    })
}

/// A read-write bind source, and whether Bun manages it.
#[derive(Debug, Clone, PartialEq)]
enum VolumeSource {
    /// A managed volume, as the spec builder recorded it.
    Managed(super::oci::ManagedVolumeMount),
    /// Any other directory: the operator's.
    Host(PathBuf),
}

/// Every read-write bind source of `spec`, classed by the spec's own
/// record of its managed volumes, never by what lies beside the source.
fn volume_sources(spec: &OciSpec) -> Vec<VolumeSource> {
    spec.mounts
        .iter()
        .filter(|mount| mount.options.iter().any(|option| option == "rw"))
        .filter(|mount| mount.options.iter().any(|option| option == "bind"))
        .filter_map(|mount| mount.source.clone())
        .map(|source| {
            match spec
                .managed_volumes
                .iter()
                .find(|managed| managed.source == source)
            {
                Some(managed) => VolumeSource::Managed(managed.clone()),
                None => VolumeSource::Host(source),
            }
        })
        .collect()
}

/// Hand one managed volume over, or check one host directory.
fn prepare_volume(
    source: &VolumeSource,
    wanted: super::volume::VolumeOwner,
    container_user: &str,
) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;

    let source = match source {
        VolumeSource::Managed(managed) => {
            super::volume::hand_to_container_user(&managed.volumes_dir, &managed.source, wanted)
                .map_err(|e| {
                    format!(
                        "failed to hand volume {} to container user {container_user} \
                         (host {wanted}): {e}",
                        managed.source.display()
                    )
                })?;
            return Ok(());
        }
        VolumeSource::Host(source) => source,
    };
    // A host path that doesn't exist yet is runc's to report.
    let Ok(metadata) = std::fs::metadata(source) else {
        return Ok(());
    };
    let owner = super::volume::VolumeOwner {
        uid: metadata.uid(),
        gid: metadata.gid(),
    };
    if metadata.is_dir() && !super::volume::container_can_write(owner, metadata.mode(), wanted) {
        crate::diag!(
            "warning: host path volume {} is owned by {owner} with mode {:o}; container user \
             {container_user} runs as host {wanted} and can't write to it. Bun never chowns \
             host directories: chown it to {wanted} or make it writable by that user",
            source.display(),
            metadata.mode() & 0o7777,
        );
    }
    Ok(())
}

impl super::Grill for RuncGrill {
    async fn create(&self, instance: &InstanceId, spec: &OciSpec) -> Result<(), GrillError> {
        self.owned_create(instance, spec).await
    }

    async fn start(&self, instance: &InstanceId) -> Result<(), GrillError> {
        self.owned_start(instance).await
    }

    async fn stop(&self, instance: &InstanceId) -> Result<(), GrillError> {
        self.owned_stop(instance).await
    }

    async fn renew_writer_lease(
        &self,
        instance: &InstanceId,
        lease: crate::moves::writer_lease::WriterLease,
    ) -> Result<u64, GrillError> {
        self.owned_writer_lease(instance, Some(lease)).await
    }

    async fn revoke_writer_lease(&self, instance: &InstanceId) -> Result<(), GrillError> {
        self.owned_writer_lease(instance, None).await.map(|_| ())
    }

    async fn kill(&self, instance: &InstanceId) -> Result<(), GrillError> {
        self.owned_kill(instance).await
    }

    async fn state(&self, instance: &InstanceId) -> Result<ContainerState, GrillError> {
        self.owned_state(instance).await
    }

    async fn has_exited(&self, instance: &InstanceId) -> Result<bool, GrillError> {
        self.owned_has_exited(instance).await
    }

    async fn exit_code(&self, instance: &InstanceId) -> Result<Option<i32>, GrillError> {
        self.owned_exit_code(instance).await
    }

    async fn pid(&self, instance: &InstanceId) -> Result<Option<u32>, GrillError> {
        self.owned_pid(instance).await
    }

    async fn workload_pids(&self, instance: &InstanceId) -> Result<Vec<u32>, GrillError> {
        self.owned_workload_pids(instance).await
    }

    async fn workload_cgroup(&self, instance: &InstanceId) -> Result<Option<u64>, GrillError> {
        // Rootless runc may not own its cgroup tree.
        if self.rootless {
            return Ok(None);
        }
        self.owned_workload_cgroup(instance).await
    }

    async fn container_ip(&self, instance: &InstanceId) -> Option<std::net::Ipv4Addr> {
        // Rootful containers publish their isolated address even without a
        // mapped port. Rootless networking has no address in this node pool.
        let networks = self.networks.lock().await;
        networks.get(instance).map(|n| n.container_ip)
    }

    async fn launch_inventory(&self) -> Result<Option<Vec<super::RuntimeLaunch>>, GrillError> {
        self.owned_inventory().await
    }

    async fn forget_retired(&self, instance: &InstanceId) -> Result<(), GrillError> {
        self.owned_forget_retired(instance, None)
            .await
            .map_err(|error| GrillError::StateUnavailable {
                instance: instance.clone(),
                reason: error.to_string(),
            })
    }

    async fn forget_retired_generation(
        &self,
        instance: &InstanceId,
        generation: &super::RuntimeGeneration,
    ) -> Result<(), GrillError> {
        self.owned_forget_retired(instance, Some(generation))
            .await
            .map_err(|error| GrillError::StateUnavailable {
                instance: instance.clone(),
                reason: error.to_string(),
            })
    }

    async fn launch_generation(
        &self,
        instance: &InstanceId,
    ) -> Result<Option<super::RuntimeGeneration>, GrillError> {
        self.owned_launch_generation(instance)
            .await
            .map_err(|error| GrillError::StateUnavailable {
                instance: instance.clone(),
                reason: error.to_string(),
            })
    }

    async fn log_stem(&self, instance: &InstanceId) -> Option<PathBuf> {
        self.owned_log_stem(instance).await.ok().flatten()
    }

    async fn retain_network_reference(
        &self,
        instance: &InstanceId,
    ) -> Result<Option<super::runc_intent::NetworkReference>, GrillError> {
        if self.rootless {
            return Ok(None);
        }
        self.owned_retain_network_reference(instance)
            .await
            .map(Some)
    }

    async fn network_reference(
        &self,
        instance: &InstanceId,
    ) -> Result<Option<super::runc_intent::NetworkReference>, GrillError> {
        if self.rootless {
            return Ok(None);
        }
        match self.owned_network_reference(instance).await {
            Err(GrillError::NotFound { .. }) => Ok(None),
            result => result,
        }
    }

    async fn release_network_reference(
        &self,
        reference: &super::runc_intent::NetworkReference,
    ) -> Result<(), GrillError> {
        self.owned_release_network_reference(reference).await
    }

    fn runtime_kind(&self) -> super::records::RuntimeKind {
        super::records::RuntimeKind::Runc
    }

    async fn rootless_network_record(
        &self,
        instance: &InstanceId,
    ) -> Option<super::records::RootlessNetworkRecord> {
        self.owned_network_record(instance).await
    }

    /// Root-mode runc joins the exact cgroup v2 path from the OCI spec's
    /// `cgroupsPath`, so the agent can program egress before `start`.
    /// Rootless runc may not own the cgroup tree — decline there.
    fn reusable_runtime(&self) -> Option<Self> {
        (!self.rootless).then(|| self.clone())
    }

    fn honours_cgroup_path(&self) -> bool {
        !self.rootless
    }

    /// Rootful runc applies runtime knobs (#1122). Rootless runc can't: it
    /// owns no device cgroup and no capabilities beyond its own user's.
    fn applies_runtime_knobs(&self) -> bool {
        !self.rootless
    }

    async fn holds_network_for_sidecars(&self, instance: &InstanceId) -> bool {
        self.held_networks.lock().await.contains_key(instance)
    }

    /// Rootful runc names every instance's network namespace, so a sidecar
    /// can join its parent's (#1120). Rootless networking is slirp4netns,
    /// set up per container after create.
    fn shares_network_namespaces(&self) -> bool {
        !self.rootless
    }

    /// Rootful runc's guardian kills a leased container's cgroup when its
    /// owner dies (#3269). Rootless runc clears the cgroup path, so nothing
    /// could kill the container, which would outlive its owner and run
    /// past its lease (#3284).
    fn enforces_writer_lease(&self) -> bool {
        !self.rootless
    }

    async fn adopt(
        &self,
        instance: &InstanceId,
        record: &super::records::InstanceRecord,
    ) -> Result<bool, GrillError> {
        self.owned_adopt(instance, record).await
    }

    async fn logs(&self, instance: &InstanceId) -> Result<String, GrillError> {
        self.owned_logs(instance).await
    }

    async fn exec(
        &self,
        instance: &InstanceId,
        command: &[String],
    ) -> Result<super::ExecOutput, GrillError> {
        self.owned_exec(instance, command).await
    }

    async fn attach(
        &self,
        instance: &InstanceId,
        request: &super::exec_stream::AttachRequest,
    ) -> Result<super::exec_stream::ExecSession, GrillError> {
        self.owned_attach(instance, request).await
    }

    async fn follow_logs(
        &self,
        instance: &InstanceId,
        lines_tx: tokio::sync::mpsc::Sender<crate::ketchup::types::CapturedLine>,
        resume: &crate::ketchup::types::CaptureOffsets,
    ) {
        self.owned_follow_logs(instance, lines_tx, resume).await;
    }
}

impl Drop for RuncGrill {
    fn drop(&mut self) {
        // Intentionally leave runc and its rootfs mounts alive. Bun records the
        // foreground runc pid and the replacement process adopts it. Runtime
        // lifecycle methods own cleanup; doing it here would turn a Bun restart
        // or self-upgrade into a workload restart.
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grill::Grill;
    use crate::testkit::pinned_images::{ALPINE_IMAGE, NGINX_IMAGE, REDIS_IMAGE};

    /// The Bun binary that owns runtime commands in these tests.
    fn test_owner() -> PathBuf {
        crate::testkit::bun_binary::bun_binary().unwrap_or_else(|error| panic!("{error}"))
    }

    fn preparation_spec(command: &str) -> OciSpec {
        serde_json::from_value(serde_json::json!({
            "root": {"path": "/", "readonly": true},
            "process": {"args": [command], "env": [], "cwd": "/", "user": {"uid": 0, "gid": 0}},
            "mounts": [], "linux": {"namespaces": []}
        }))
        .unwrap()
    }

    /// Only the spec's own record makes a bind source a managed volume. A
    /// host directory with a provisioning record copied beside it is still
    /// the operator's: never chowned, never opened up.
    #[test]
    fn a_host_directory_beside_a_volume_record_is_never_handed_over() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let dir = tempfile::tempdir().unwrap();
        let volumes_dir = dir.path().join("volumes");
        let managed = super::super::volume::VolumeManager::new(&volumes_dir)
            .create_managed_volume("default", "db", std::path::Path::new("/data"), None)
            .unwrap();
        std::fs::set_permissions(&managed, std::fs::Permissions::from_mode(0o700)).unwrap();
        let host = dir.path().join("srv");
        std::fs::create_dir(&host).unwrap();
        std::fs::set_permissions(&host, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::copy(
            dir.path().join("volumes/default/db/data.volume.json"),
            dir.path().join("srv.volume.json"),
        )
        .unwrap();
        let mut spec = preparation_spec("true");
        for source in [&host, &managed] {
            spec.mounts.push(crate::grill::oci::OciMount {
                destination: PathBuf::from("/mnt"),
                source: Some(source.clone()),
                mount_type: Some("bind".to_string()),
                options: vec!["bind".to_string(), "rw".to_string()],
            });
        }
        let record = crate::grill::oci::ManagedVolumeMount {
            volumes_dir: volumes_dir.clone(),
            source: managed.clone(),
        };
        spec.managed_volumes.push(record.clone());

        let sources = volume_sources(&spec);
        assert_eq!(
            sources,
            vec![
                VolumeSource::Host(host.clone()),
                VolumeSource::Managed(record)
            ]
        );
        let metadata = std::fs::metadata(dir.path()).unwrap();
        let me = super::super::volume::VolumeOwner {
            uid: metadata.uid(),
            gid: metadata.gid(),
        };
        for source in &sources {
            prepare_volume(source, me, "test").unwrap();
        }

        let mode = |path: &std::path::Path| std::fs::metadata(path).unwrap().mode() & 0o7777;
        assert_eq!(mode(&host), 0o700, "host directory changed");
        assert_eq!(mode(&managed), 0o755, "managed volume not handed over");
    }

    /// The bundle holds decrypted env: only its owner may list or read it.
    fn assert_private_bundle(bundle: &std::path::Path) {
        use std::os::unix::fs::PermissionsExt;
        let mode =
            |path: &std::path::Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        // Root's, and at most container root's group may pass through
        // (#2412): 0710 on a rootful grill, 0700 on a rootless one.
        assert_eq!(mode(bundle) & 0o767, 0o700, "bundle directory mode");
        assert_eq!(mode(&bundle.join("config.json")), 0o600, "config.json mode");
    }

    #[tokio::test]
    async fn duplicate_rootless_create_preserves_preparation_until_retirement() {
        let root = tempfile::tempdir().unwrap();
        let grill = RuncGrill::new(
            root.path().join("bundles"),
            ImageStore::new(root.path().join("images")),
            true,
            root.path().join("state"),
            test_owner(),
        )
        .unwrap();
        let id = InstanceId("default__duplicate-0".into());
        let bundle = root.path().join("bundles").join(&id.0).join("config.json");
        grill.create(&id, &preparation_spec("first")).await.unwrap();
        assert_private_bundle(bundle.parent().unwrap());
        let original = std::fs::read(&bundle).unwrap();
        let replacement = grill.create(&id, &preparation_spec("second")).await;
        let preserved = std::fs::read(&bundle).unwrap() == original;
        grill.kill(&id).await.unwrap();
        assert!(
            !bundle.exists(),
            "retirement must delete the spec and its decrypted env"
        );
        grill
            .create(&id, &preparation_spec("second"))
            .await
            .unwrap();
        let replaced = std::fs::read(&bundle).unwrap() != original;
        grill.kill(&id).await.unwrap();
        assert!(!bundle.exists());
        assert!(
            replacement.is_err(),
            "duplicate create discarded the existing runtime owner"
        );
        assert!(preserved, "duplicate create rewrote the owned bundle");
        assert!(replaced, "confirmed retirement must allow a replacement");
    }

    #[tokio::test]
    async fn create_refuses_existing_oci_state_before_touching_its_bundle() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("state");
        let id = InstanceId("default__unadopted-0".into());
        std::fs::create_dir_all(state.join(&id.0)).unwrap();
        let bundle = root.path().join("bundles").join(&id.0);
        std::fs::create_dir_all(&bundle).unwrap();
        std::fs::write(bundle.join("config.json"), "original owner").unwrap();
        let grill = RuncGrill::new(
            root.path().join("bundles"),
            ImageStore::new(root.path().join("images")),
            true,
            state.clone(),
            test_owner(),
        )
        .unwrap();
        let result = grill.create(&id, &preparation_spec("replacement")).await;
        assert!(
            result.is_err(),
            "unadopted OCI state must fence a new create"
        );
        assert_eq!(
            std::fs::read_to_string(bundle.join("config.json")).unwrap(),
            "original owner"
        );
        assert!(state.join(&id.0).is_dir());
    }

    /// An image store that pulls the pinned test images from the local test
    /// mirror when the harness provides one (see `testkit::pinned_images`).
    fn pinned_image_store(root: &std::path::Path) -> ImageStore {
        ImageStore::new(root.join("images"))
            .with_mirrors(crate::testkit::pinned_images::local_test_mirrors().unwrap())
    }

    fn runc_tests_enabled() -> bool {
        std::env::var("RELIABURGER_RUNC_TESTS").is_ok()
    }

    fn remove_test_network(instance: &InstanceId) {
        let _ = std::process::Command::new("ip")
            .args(["link", "delete", &netns::host_veth_name(instance)])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        let _ = std::process::Command::new("ip")
            .args(["netns", "delete", &format!("rb-{}", instance.0)])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }

    struct TestNetworkCleanup(Vec<InstanceId>);

    /// Kills a test's container when dropped, so a panic between its
    /// create and the test's own kill doesn't leave it running (#2335).
    /// `Drop` can't await, and blocking the test's runtime from inside it
    /// would deadlock, so the kill runs on a thread of its own with a
    /// runtime of its own. A container the test already killed is killed
    /// again, which does nothing.
    struct KillOnDrop {
        grill: RuncGrill,
        id: InstanceId,
    }

    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            let (grill, id) = (self.grill.clone(), self.id.clone());
            let _ = std::thread::spawn(move || {
                let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    return;
                };
                let _ = runtime.block_on(grill.kill(&id));
            })
            .join();
        }
    }

    impl Drop for TestNetworkCleanup {
        fn drop(&mut self) {
            for instance in &self.0 {
                remove_test_network(instance);
            }
        }
    }

    #[tokio::test]
    async fn rootless_writable_image_fails_before_pull() {
        let tmp = tempfile::tempdir().unwrap();
        let grill = RuncGrill::new(
            tmp.path().join("bundles"),
            pinned_image_store(tmp.path()),
            true,
            tmp.path().join("state"),
            test_owner(),
        )
        .unwrap();
        let id = InstanceId("rootless-writable".to_string());
        let spec = crate::grill::oci::OciSpec {
            managed_volumes: Vec::new(),
            host_path_sources: Vec::new(),
            reusable_executor: false,
            host_process: false,
            initialiser: false,
            writer_lease: false,
            port_mapping: None,
            stop: None,
            root: crate::grill::oci::OciRoot {
                path: "invalid.example/reliaburger/no-pull:latest".to_string(),
                readonly: false,
            },
            process: crate::grill::oci::OciProcess {
                no_new_privileges: false,
                rlimits: Vec::new(),
                args: vec!["/bin/true".to_string()],
                env: vec![],
                provider_env: Vec::new(),
                cwd: "/".to_string(),
                user: crate::grill::oci::OciUser { uid: 0, gid: 0 },
                capabilities: None,
                oom_score_adj: None,
                overrides: None,
            },
            mounts: crate::grill::oci::standard_mounts(),
            linux: crate::grill::oci::OciLinux {
                seccomp: None,
                masked_paths: Vec::new(),
                readonly_paths: Vec::new(),
                namespaces: crate::grill::oci::standard_namespaces(None),
                resources: None,
                cgroups_path: None,
                uid_mappings: None,
                gid_mappings: None,
                sysctl: Default::default(),
                devices: Vec::new(),
            },
            runtime_knobs: None,
        };

        let error = grill.create(&id, &spec).await.unwrap_err();
        assert!(
            error
                .to_string()
                .contains("rootless runc cannot safely isolate a writable image rootfs")
        );
        assert!(!tmp.path().join("images/rootfs").exists());
        assert!(
            !tmp.path()
                .join("bundles/rootless-writable/rootfs-lower")
                .exists()
        );
    }

    /// Bun's startup housekeeping clears the node's `ip -batch` directory
    /// before any network setup (#2621). A Bun killed while `ip` ran left
    /// its batch file there; no command ever reads it again.
    #[tokio::test]
    async fn startup_housekeeping_clears_the_ip_batch_files_a_crash_left() {
        let tmp = tempfile::tempdir().unwrap();
        let bundle_base = tmp.path().join("bundles");
        let grill = RuncGrill::new(
            bundle_base.clone(),
            pinned_image_store(tmp.path()),
            false,
            tmp.path().join("state"),
            test_owner(),
        )
        .unwrap();
        let leftover = bundle_base.join(".ip-batch").join("rb-ip-batch-left");
        std::fs::create_dir_all(leftover.parent().unwrap()).unwrap();
        std::fs::write(&leftover, "netns add rb-a\n").unwrap();
        crate::grill::AnyGrill::Runc(grill)
            .remove_owner_leftovers()
            .await
            .unwrap();
        assert!(!leftover.exists());
    }

    /// #3284: rootless runc has no cgroup the guardian can kill when a
    /// container's owner dies, so it can't run an app with a standby;
    /// rootful runc can.
    #[test]
    fn only_rootful_runc_enforces_a_writer_lease() {
        let tmp = tempfile::tempdir().unwrap();
        let grill = |rootless| {
            RuncGrill::new(
                tmp.path().join(format!("bundles-{rootless}")),
                pinned_image_store(tmp.path()),
                rootless,
                tmp.path().join(format!("state-{rootless}")),
                test_owner(),
            )
            .unwrap()
        };
        assert!(grill(false).enforces_writer_lease());
        assert!(!grill(true).enforces_writer_lease());
    }

    #[tokio::test]
    async fn exhausted_address_pool_refuses_before_creating_a_bundle() {
        let tmp = tempfile::tempdir().unwrap();
        let bundle_base = tmp.path().join("bundles");
        std::fs::create_dir_all(&bundle_base).unwrap();
        let grill = RuncGrill::new(
            bundle_base.clone(),
            pinned_image_store(tmp.path()),
            false,
            tmp.path().join("state"),
            test_owner(),
        )
        .unwrap();
        let allocations: std::collections::BTreeMap<String, u16> = (0
            ..netns::MAX_CONTAINERS_PER_NODE)
            .map(|index| (format!("existing-{index}"), index))
            .collect();
        std::fs::write(bundle_base.join(".network-leases.json"), serde_json::to_vec(
            &serde_json::json!({"version": 1, "node_index": grill.node_index, "allocations": allocations})
        ).unwrap()).unwrap();
        let id = InstanceId(format!("capacity-{}", std::process::id()));
        let spec = crate::grill::oci::OciSpec {
            managed_volumes: Vec::new(),
            host_path_sources: Vec::new(),
            reusable_executor: false,
            host_process: false,
            initialiser: false,
            writer_lease: false,
            port_mapping: None,
            stop: None,
            root: crate::grill::oci::OciRoot {
                path: "./rootfs".into(),
                readonly: true,
            },
            process: crate::grill::oci::OciProcess {
                no_new_privileges: false,
                rlimits: Vec::new(),
                args: vec!["sh".into()],
                env: vec![],
                provider_env: Vec::new(),
                cwd: "/".into(),
                user: crate::grill::oci::OciUser { uid: 0, gid: 0 },
                capabilities: None,
                oom_score_adj: None,
                overrides: None,
            },
            mounts: vec![],
            linux: crate::grill::oci::OciLinux {
                seccomp: None,
                masked_paths: Vec::new(),
                readonly_paths: Vec::new(),
                namespaces: vec![],
                resources: None,
                cgroups_path: None,
                uid_mappings: None,
                gid_mappings: None,
                sysctl: Default::default(),
                devices: Vec::new(),
            },
            runtime_knobs: None,
        };
        let result = grill.create(&id, &spec).await;
        if result.is_ok() {
            grill.kill(&id).await.unwrap();
        }
        assert!(
            result.is_err(),
            "an exhausted subnet admitted another container"
        );
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("address pool exhausted")
        );
        assert!(!bundle_base.join(&id.0).exists());
    }

    #[tokio::test]
    #[ignore = "requires runc and RELIABURGER_RUNC_TESTS=1; run with make test-linux"]
    async fn runc_grill_creates_bundle_dir() {
        assert!(
            runc_tests_enabled(),
            "set RELIABURGER_RUNC_TESTS=1 after installing runc"
        );

        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path().join("state");
        // Use rootless=true to skip per-container networking setup,
        // which needs real network namespace permissions. This test
        // is about verifying the runc CLI interaction, not networking.
        let grill = RuncGrill::new(
            tmp.path().join("bundles"),
            pinned_image_store(tmp.path()),
            true,
            state_dir,
            test_owner(),
        )
        .unwrap();
        let id = InstanceId("runc-test-0".to_string());
        let spec = crate::grill::oci::OciSpec {
            managed_volumes: Vec::new(),
            host_path_sources: Vec::new(),
            reusable_executor: false,
            host_process: false,
            initialiser: false,
            writer_lease: false,
            port_mapping: None,
            stop: None,
            root: crate::grill::oci::OciRoot {
                // Use a path (not an image ref) to skip the image pull step
                path: "./rootfs".to_string(),
                readonly: false,
            },
            process: crate::grill::oci::OciProcess {
                no_new_privileges: false,
                rlimits: Vec::new(),
                args: vec!["sh".to_string(), "-c".to_string(), "echo hello".to_string()],
                env: vec![],
                provider_env: Vec::new(),
                cwd: "/".to_string(),
                user: crate::grill::oci::OciUser { uid: 0, gid: 0 },
                capabilities: None,
                oom_score_adj: None,
                overrides: None,
            },
            mounts: vec![],
            linux: crate::grill::oci::OciLinux {
                seccomp: None,
                masked_paths: Vec::new(),
                readonly_paths: Vec::new(),
                namespaces: vec![],
                resources: None,
                cgroups_path: None,
                uid_mappings: None,
                gid_mappings: None,
                sysctl: Default::default(),
                devices: Vec::new(),
            },
            runtime_knobs: None,
        };

        // runc create will fail (no real rootfs), but the bundle dir
        // and config.json should still be written before the runc call.
        let result = grill.create(&id, &spec).await;
        // The bundle dir should exist regardless
        assert!(tmp.path().join("bundles/runc-test-0").exists());
        assert!(tmp.path().join("bundles/runc-test-0/config.json").exists());

        if result.is_ok() {
            grill.kill(&id).await.unwrap();
        }
    }

    // Validates the run-and-capture model end-to-end: the container's exit code
    // is captured (so jobs don't get retried) and its stdout is readable.
    #[tokio::test]
    #[ignore = "requires runc, a pinned OCI image (local test mirror or registry access), and RELIABURGER_RUNC_TESTS=1; run with make test-linux"]
    async fn runc_netns_resolves_internal_name_through_mounted_resolv_conf() {
        assert!(
            runc_tests_enabled(),
            "set RELIABURGER_RUNC_TESTS=1 after provisioning runc"
        );

        let tmp = tempfile::tempdir().unwrap();
        let grill = RuncGrill::new(
            tmp.path().join("bundles"),
            pinned_image_store(tmp.path()),
            false,
            tmp.path().join("state"),
            test_owner(),
        )
        .unwrap();
        let nameserver = grill.dns_gateway_address().unwrap();
        let grill = grill.with_dns_nameserver(nameserver);

        let mut map = crate::onion::service_map::ServiceMap::new();
        map.register_app("redis", "default", 6379, None).unwrap();
        let payments_vip = map.register_app("redis", "payments", 6379, None).unwrap();
        let vip = map
            .resolve(&crate::onion::service_id::ServiceId::new(
                "default", "redis",
            ))
            .unwrap()
            .vip;
        let (_map_tx, map_rx) = tokio::sync::watch::channel(map);
        let (_fault_tx, fault_rx) =
            tokio::sync::watch::channel(crate::onion::dns::DnsFaultState::default());
        let shutdown = tokio_util::sync::CancellationToken::new();
        let responder =
            crate::onion::dns::BoundDnsResponder::bind_freebind(crate::onion::dns::DnsConfig {
                listen_addr: std::net::SocketAddr::new(nameserver.into(), 53),
                upstreams: vec!["192.0.2.1:53".parse().unwrap()],
                source_namespaces: grill.dns_source_namespaces(),
                ..Default::default()
            })
            .expect("bind the future runc gateway before its veth exists");
        let responder_shutdown = shutdown.clone();
        let responder_task = tokio::spawn(responder.run(map_rx, fault_rx, responder_shutdown));

        let ids = [
            InstanceId("default__runc-dns-netns-0".to_string()),
            InstanceId("payments__runc-dns-netns-0".to_string()),
        ];
        for id in &ids {
            remove_test_network(id);
        }
        let _network_cleanup = TestNetworkCleanup(ids.to_vec());
        let spec = crate::grill::oci::OciSpec {
            managed_volumes: Vec::new(),
            host_path_sources: Vec::new(),
            reusable_executor: false,
            host_process: false,
            initialiser: false,
            writer_lease: false,
            port_mapping: None,
            stop: None,
            root: crate::grill::oci::OciRoot {
                path: ALPINE_IMAGE.to_string(),
                readonly: false,
            },
            process: crate::grill::oci::OciProcess {
                no_new_privileges: false,
                rlimits: Vec::new(),
                args: vec![
                    "/bin/sh".to_string(),
                    "-c".to_string(),
                    // Keep both namespaces alive while they query. This catches
                    // duplicate-gateway routing bugs that a single-container
                    // proof cannot see.
                    // `getent` resolves through musl's getaddrinfo, which
                    // walks the search list the way applications do (Z1.2).
                    "sleep 1; cat /etc/resolv.conf; nslookup redis.internal; \
                     echo short=$(getent hosts redis | cut -d' ' -f1); \
                     echo qualified=$(getent hosts redis.default | cut -d' ' -f1); \
                     sleep 2"
                        .to_string(),
                ],
                env: vec!["PATH=/usr/sbin:/usr/bin:/sbin:/bin".to_string()],
                provider_env: Vec::new(),
                cwd: "/".to_string(),
                user: crate::grill::oci::OciUser { uid: 0, gid: 0 },
                capabilities: None,
                oom_score_adj: None,
                overrides: None,
            },
            mounts: crate::grill::oci::standard_mounts(),
            linux: crate::grill::oci::OciLinux {
                seccomp: None,
                masked_paths: Vec::new(),
                readonly_paths: Vec::new(),
                namespaces: crate::grill::oci::standard_namespaces(None),
                resources: None,
                cgroups_path: None,
                uid_mappings: None,
                gid_mappings: None,
                sysctl: Default::default(),
                devices: Vec::new(),
            },
            runtime_knobs: None,
        };

        // Read the first instance's spec while it still owns its bundle: once
        // the DNS client exits, cleanup deletes `config.json` (it holds the
        // decrypted environment).
        let config_path = tmp
            .path()
            .join("bundles")
            .join(&ids[0].0)
            .join("config.json");
        let mut first_config = None;
        for id in &ids {
            grill
                .create(id, &spec)
                .await
                .expect("create a rootful runc workload and netns");
            if first_config.is_none() {
                first_config = Some(std::fs::read(&config_path).unwrap());
            }
            grill.start(id).await.expect("start a DNS client");
        }

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            let mut all_stopped = true;
            for id in &ids {
                all_stopped &= matches!(grill.state(id).await, Ok(ContainerState::Stopped));
            }
            if all_stopped {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "DNS client did not exit"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }

        for (id, expected_vip) in ids.iter().zip([vip, payments_vip]) {
            let logs = grill.logs(id).await.unwrap();
            assert!(
                logs.contains(&format!("nameserver {nameserver}")),
                "{id} did not receive the derived resolver: {logs}"
            );
            assert!(
                logs.contains(&expected_vip.0.to_string()),
                "{id} did not resolve redis.internal to {expected_vip:?}: {logs}"
            );
            // Kubernetes-style names: `redis` stays in the caller's own
            // namespace, `redis.default` names the default one explicitly.
            assert!(
                logs.contains(&format!("short={}", expected_vip.0)),
                "{id} did not resolve the short name redis to {expected_vip:?}: {logs}"
            );
            assert!(
                logs.contains(&format!("qualified={}", vip.0)),
                "{id} did not resolve redis.default to {vip:?}: {logs}"
            );
            assert_eq!(
                grill.exit_code(id).await.unwrap(),
                Some(0),
                "{id} logs: {logs}"
            );
        }

        let config: crate::grill::oci::OciSpec =
            serde_json::from_slice(&first_config.expect("the first spec was read")).unwrap();
        let resolver_mount = config
            .mounts
            .iter()
            .find(|mount| mount.destination == std::path::Path::new("/etc/resolv.conf"))
            .expect("per-instance resolver bind mount");
        assert_eq!(
            resolver_mount.source.as_deref(),
            Some(
                tmp.path()
                    .join("bundles")
                    .join(&ids[0].0)
                    .join("resolv.conf")
                    .as_path()
            )
        );

        for id in &ids {
            grill.kill(id).await.ok();
        }
        shutdown.cancel();
        responder_task.await.ok();
    }

    #[test]
    fn live_generations_are_overlay_lowers_and_read_only_roots() {
        let tmp = tempfile::tempdir().unwrap();
        let bundles = tmp.path().join("bundles");
        let writable_lower = tmp.path().join("images/rootfs/a/gen-0123456789abcdef");
        let read_only_root = tmp.path().join("images/rootfs/b/gen-fedcba9876543210");
        std::fs::create_dir_all(&writable_lower).unwrap();
        std::fs::create_dir_all(&read_only_root).unwrap();
        let writable = bundles.join("default__web-0");
        std::fs::create_dir_all(&writable).unwrap();
        std::fs::write(
            writable.join("rootfs-lower"),
            writable_lower.as_os_str().as_encoded_bytes(),
        )
        .unwrap();
        let read_only = bundles.join("default__cache-0");
        std::fs::create_dir_all(&read_only).unwrap();
        std::fs::write(
            read_only.join("config.json"),
            serde_json::json!({"root": {"path": read_only_root, "readonly": true}}).to_string(),
        )
        .unwrap();
        // A bundle that exited cleanly keeps its upper but not its spec.
        std::fs::create_dir_all(bundles.join("default__done-0")).unwrap();

        let live = live_image_generations(&bundles).unwrap();
        assert!(live.contains(&writable_lower));
        assert!(live.contains(&std::fs::canonicalize(&read_only_root).unwrap()));
        assert_eq!(live.len(), 2);
    }

    #[test]
    fn an_unreadable_spec_refuses_the_whole_live_set() {
        let tmp = tempfile::tempdir().unwrap();
        let bundle = tmp.path().join("bundles/default__web-0");
        std::fs::create_dir_all(&bundle).unwrap();
        std::fs::write(bundle.join("config.json"), b"not json").unwrap();
        assert!(
            live_image_generations(&tmp.path().join("bundles")).is_err(),
            "a set missing a running container's root must never drive a collection"
        );
    }

    /// A long-running container of `image` that checks a file of its image
    /// is still there before it exits.
    fn sleeping_image_spec(image: &str, readonly: bool) -> OciSpec {
        let mut spec = preparation_spec("/bin/sh");
        spec.root = crate::grill::oci::OciRoot {
            path: image.to_string(),
            readonly,
        };
        spec.process.args = vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "sleep 20; test -s /bin/sh".to_string(),
        ];
        spec.process.env = vec!["PATH=/usr/sbin:/usr/bin:/sbin:/bin".to_string()];
        spec.mounts = crate::grill::oci::standard_mounts();
        spec.linux.namespaces = crate::grill::oci::standard_namespaces(None);
        spec
    }

    #[tokio::test]
    #[ignore = "requires rootful runc, overlayfs, pinned OCI images (local test mirror or registry access), and RELIABURGER_RUNC_TESTS=1; run with make test-linux"]
    async fn runc_image_collection_removes_a_replaced_generation_and_keeps_running_ones() {
        assert!(
            runc_tests_enabled(),
            "set RELIABURGER_RUNC_TESTS=1 after provisioning rootful runc"
        );
        let tmp = tempfile::tempdir().unwrap();
        let store = pinned_image_store(tmp.path());
        let grill = RuncGrill::new(
            tmp.path().join("bundles"),
            store.clone(),
            false,
            tmp.path().join("state"),
            test_owner(),
        )
        .unwrap();
        let web = InstanceId("runc-image-gc-web-0".to_string());
        let cache = InstanceId("runc-image-gc-cache-0".to_string());
        for id in [&web, &cache] {
            remove_test_network(id);
        }
        let _network_cleanup = TestNetworkCleanup(vec![web.clone(), cache.clone()]);
        let bundles = tmp.path().join("bundles");

        // The first version of `web`, then its replacement on another image.
        grill
            .create(&web, &sleeping_image_spec(ALPINE_IMAGE, false))
            .await
            .unwrap();
        let replaced = crate::grill::rootfs::lower_generation(&bundles.join(&web.0)).unwrap();
        grill.kill(&web).await.ok();
        grill.forget_retired(&web).await.unwrap();
        grill
            .create(&web, &sleeping_image_spec(REDIS_IMAGE, false))
            .await
            .unwrap();
        grill.start(&web).await.unwrap();
        let running = crate::grill::rootfs::lower_generation(&bundles.join(&web.0)).unwrap();
        assert_ne!(replaced, running);
        // A read-only container runs straight from its generation.
        grill
            .create(&cache, &sleeping_image_spec(NGINX_IMAGE, true))
            .await
            .unwrap();
        grill.start(&cache).await.unwrap();
        let config: OciSpec = serde_json::from_slice(
            &std::fs::read(bundles.join(&cache.0).join("config.json")).unwrap(),
        )
        .unwrap();
        let read_only = PathBuf::from(config.root.path);

        let live = live_image_generations(&bundles).unwrap();
        let report = store
            .collect_rootfs_garbage(&live, Duration::ZERO)
            .await
            .unwrap();

        assert!(!replaced.exists(), "the replaced image's generation stays");
        assert!(report.generations_removed >= 1);
        assert!(running.join("bin/sh").exists());
        assert!(read_only.join("bin/sh").exists());
        for id in [&web, &cache] {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
            while !matches!(grill.state(id).await, Ok(ContainerState::Stopped)) {
                assert!(std::time::Instant::now() < deadline, "{id} did not exit");
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            assert_eq!(
                grill.exit_code(id).await.unwrap(),
                Some(0),
                "{id} lost its image files: {}",
                grill.logs(id).await.unwrap_or_default()
            );
        }
    }

    #[tokio::test]
    #[ignore = "requires rootful runc, overlayfs, a pinned OCI image (local test mirror or registry access), and RELIABURGER_RUNC_TESTS=1; run with make test-linux"]
    async fn runc_replicas_cannot_observe_each_others_rootfs_writes() {
        assert!(
            runc_tests_enabled(),
            "set RELIABURGER_RUNC_TESTS=1 after provisioning rootful runc"
        );
        assert_eq!(
            nix::unistd::Uid::effective().as_raw(),
            0,
            "the rootfs overlay acceptance must run as root"
        );

        let tmp = tempfile::tempdir().unwrap();
        let grill = RuncGrill::new(
            tmp.path().join("bundles"),
            pinned_image_store(tmp.path()),
            false,
            tmp.path().join("state"),
            test_owner(),
        )
        .unwrap();
        let ids = [
            InstanceId("runc-rootfs-isolation-0".to_string()),
            InstanceId("runc-rootfs-isolation-1".to_string()),
        ];
        for id in &ids {
            remove_test_network(id);
        }
        let _network_cleanup = TestNetworkCleanup(ids.to_vec());

        let spec_for =
            |value: &str, initial_delay: u64, final_delay: u64| crate::grill::oci::OciSpec {
                managed_volumes: Vec::new(),
                host_path_sources: Vec::new(),
                reusable_executor: false,
                host_process: false,
                initialiser: false,
                writer_lease: false,
                port_mapping: None,
                stop: None,
                root: crate::grill::oci::OciRoot {
                    path: ALPINE_IMAGE.to_string(),
                    readonly: false,
                },
                process: crate::grill::oci::OciProcess {
                    no_new_privileges: false,
                    rlimits: Vec::new(),
                    args: vec![
                        "/bin/sh".to_string(),
                        "-c".to_string(),
                        format!(
                            "sleep {initial_delay}; echo {value} > /reliaburger-isolation; \
                             sleep {final_delay}; test \"$(cat /reliaburger-isolation)\" = {value}"
                        ),
                    ],
                    env: vec!["PATH=/usr/sbin:/usr/bin:/sbin:/bin".to_string()],
                    provider_env: Vec::new(),
                    cwd: "/".to_string(),
                    user: crate::grill::oci::OciUser { uid: 0, gid: 0 },
                    capabilities: None,
                    oom_score_adj: None,
                    overrides: None,
                },
                mounts: crate::grill::oci::standard_mounts(),
                linux: crate::grill::oci::OciLinux {
                    seccomp: None,
                    masked_paths: Vec::new(),
                    readonly_paths: Vec::new(),
                    namespaces: crate::grill::oci::standard_namespaces(None),
                    resources: None,
                    cgroups_path: None,
                    uid_mappings: None,
                    gid_mappings: None,
                    sysctl: Default::default(),
                    devices: Vec::new(),
                },
                runtime_knobs: None,
            };
        let specs = [spec_for("alpha", 0, 3), spec_for("beta", 1, 1)];

        for (id, spec) in ids.iter().zip(&specs) {
            grill
                .create(id, spec)
                .await
                .expect("prepare isolated rootfs");
            grill.start(id).await.expect("start rootfs writer");
        }

        for id in &ids {
            assert_private_bundle(&tmp.path().join("bundles").join(&id.0));
        }
        let configs: Vec<crate::grill::oci::OciSpec> = ids
            .iter()
            .map(|id| {
                serde_json::from_slice(
                    &std::fs::read(tmp.path().join("bundles").join(&id.0).join("config.json"))
                        .unwrap(),
                )
                .unwrap()
            })
            .collect();
        assert_ne!(
            configs[0].root.path, configs[1].root.path,
            "replicas must not point runc at one writable rootfs"
        );
        let rootfs_paths: Vec<PathBuf> = configs
            .iter()
            .map(|config| PathBuf::from(&config.root.path))
            .collect();
        for rootfs in &rootfs_paths {
            assert!(
                crate::grill::rootfs::is_mountpoint(rootfs),
                "private rootfs must remain mounted while runc uses it"
            );
        }

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            let mut all_stopped = true;
            for id in &ids {
                all_stopped &= matches!(grill.state(id).await, Ok(ContainerState::Stopped));
            }
            if all_stopped {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "writers did not exit");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }

        for id in &ids {
            assert_eq!(
                grill.exit_code(id).await.unwrap(),
                Some(0),
                "{id} observed another replica's write: {}",
                grill.logs(id).await.unwrap()
            );
        }
        for rootfs in &rootfs_paths {
            assert!(
                !crate::grill::rootfs::is_mountpoint(rootfs),
                "natural exit must not leak an overlay mount"
            );
        }
        for id in &ids {
            assert!(
                !tmp.path()
                    .join("bundles")
                    .join(&id.0)
                    .join("config.json")
                    .exists(),
                "natural exit must delete the spec and its decrypted env"
            );
        }

        // Recreating the same instance on the same image generation remounts
        // its private upper. Each replica keeps its own file across restart.
        for ((id, spec), value) in ids.iter().zip(&specs).zip(["alpha", "beta"]) {
            let mut restart = spec.clone();
            restart.process.args = vec![
                "/bin/sh".to_string(),
                "-c".to_string(),
                format!("test \"$(cat /reliaburger-isolation)\" = {value}"),
            ];
            grill
                .create(id, &restart)
                .await
                .expect("remount private rootfs");
            grill.start(id).await.expect("restart rootfs reader");
        }

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            let mut all_stopped = true;
            for id in &ids {
                all_stopped &= matches!(grill.state(id).await, Ok(ContainerState::Stopped));
            }
            if all_stopped {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "restarted readers did not exit"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        for (id, rootfs) in ids.iter().zip(&rootfs_paths) {
            assert_eq!(grill.exit_code(id).await.unwrap(), Some(0));
            assert!(!crate::grill::rootfs::is_mountpoint(rootfs));
        }
    }

    #[tokio::test]
    #[ignore = "requires rootful runc, overlayfs, a pinned OCI image (local test mirror or registry access), and RELIABURGER_RUNC_TESTS=1; run with make test-linux"]
    async fn runc_create_failure_rolls_back_private_rootfs_mount() {
        assert!(runc_tests_enabled());
        assert_eq!(nix::unistd::Uid::effective().as_raw(), 0);

        let tmp = tempfile::tempdir().unwrap();
        let id = InstanceId("runc-rootfs-create-failure-0".to_string());
        remove_test_network(&id);
        let _network_cleanup = TestNetworkCleanup(vec![id.clone()]);
        let bundle = tmp.path().join("bundles").join(&id.0);
        std::fs::create_dir_all(bundle.join("config.json")).unwrap();
        let grill = RuncGrill::new(
            tmp.path().join("bundles"),
            pinned_image_store(tmp.path()),
            false,
            tmp.path().join("state"),
            test_owner(),
        )
        .unwrap();
        let spec = crate::grill::oci::OciSpec {
            managed_volumes: Vec::new(),
            host_path_sources: Vec::new(),
            reusable_executor: false,
            host_process: false,
            initialiser: false,
            writer_lease: false,
            port_mapping: None,
            stop: None,
            root: crate::grill::oci::OciRoot {
                path: ALPINE_IMAGE.to_string(),
                readonly: false,
            },
            process: crate::grill::oci::OciProcess {
                no_new_privileges: false,
                rlimits: Vec::new(),
                args: vec!["/bin/true".to_string()],
                env: vec![],
                provider_env: Vec::new(),
                cwd: "/".to_string(),
                user: crate::grill::oci::OciUser { uid: 0, gid: 0 },
                capabilities: None,
                oom_score_adj: None,
                overrides: None,
            },
            mounts: crate::grill::oci::standard_mounts(),
            linux: crate::grill::oci::OciLinux {
                seccomp: None,
                masked_paths: Vec::new(),
                readonly_paths: Vec::new(),
                namespaces: crate::grill::oci::standard_namespaces(None),
                resources: None,
                cgroups_path: None,
                uid_mappings: None,
                gid_mappings: None,
                sysctl: Default::default(),
                devices: Vec::new(),
            },
            runtime_knobs: None,
        };

        let error = grill.create(&id, &spec).await.unwrap_err();
        assert!(error.to_string().contains("failed to write config.json"));
        assert!(
            !crate::grill::rootfs::is_mountpoint(&bundle.join("rootfs")),
            "a failed create must release its overlay mount"
        );
        assert!(grill.networks.lock().await.get(&id).is_none());
        assert_eq!(
            grill
                .network_leases
                .lookup(&id, grill.node_index)
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    #[ignore = "requires rootful runc, overlayfs, a pinned OCI image (local test mirror or registry access), and RELIABURGER_RUNC_TESTS=1; run with make test-linux"]
    async fn runc_adoption_keeps_private_rootfs_and_releases_mount() {
        assert!(
            runc_tests_enabled(),
            "set RELIABURGER_RUNC_TESTS=1 after provisioning rootful runc"
        );
        assert_eq!(nix::unistd::Uid::effective().as_raw(), 0);

        let tmp = tempfile::tempdir().unwrap();
        let bundle_base = tmp.path().join("bundles");
        let image_store = pinned_image_store(tmp.path());
        let state_dir = tmp.path().join("state");
        let id = InstanceId("payments__runc-rootfs-adoption-0".to_string());
        remove_test_network(&id);
        let _network_cleanup = TestNetworkCleanup(vec![id.clone()]);
        let spec = crate::grill::oci::OciSpec {
            managed_volumes: Vec::new(),
            host_path_sources: Vec::new(),
            reusable_executor: false,
            host_process: false,
            initialiser: false,
            writer_lease: false,
            port_mapping: None,
            stop: None,
            root: crate::grill::oci::OciRoot {
                path: ALPINE_IMAGE.to_string(),
                readonly: false,
            },
            process: crate::grill::oci::OciProcess {
                no_new_privileges: false,
                rlimits: Vec::new(),
                args: vec![
                    "/bin/sh".to_string(),
                    "-c".to_string(),
                    "echo adopted > /reliaburger-isolation; sleep 30".to_string(),
                ],
                env: vec!["PATH=/usr/sbin:/usr/bin:/sbin:/bin".to_string()],
                provider_env: Vec::new(),
                cwd: "/".to_string(),
                user: crate::grill::oci::OciUser { uid: 0, gid: 0 },
                capabilities: None,
                oom_score_adj: None,
                overrides: None,
            },
            mounts: crate::grill::oci::standard_mounts(),
            linux: crate::grill::oci::OciLinux {
                seccomp: None,
                masked_paths: Vec::new(),
                readonly_paths: Vec::new(),
                namespaces: crate::grill::oci::standard_namespaces(None),
                resources: None,
                cgroups_path: None,
                uid_mappings: None,
                gid_mappings: None,
                sysctl: Default::default(),
                devices: Vec::new(),
            },
            runtime_knobs: None,
        };

        let original = RuncGrill::new(
            bundle_base.clone(),
            image_store.clone(),
            false,
            state_dir.clone(),
            test_owner(),
        )
        .unwrap();
        let gateway = original.dns_gateway_address().unwrap();
        let original = original.with_dns_nameserver(gateway);
        let sources = original.dns_source_namespaces();
        original.create(&id, &spec).await.unwrap();
        let container_ip = original.container_ip(&id).await.unwrap();
        assert_eq!(
            sources.borrow().namespace(container_ip.into()),
            Some("payments")
        );
        original.start(&id).await.unwrap();
        assert!(
            original.create(&id, &spec).await.is_err(),
            "duplicate create must refuse before cleanup"
        );
        assert_eq!(original.container_ip(&id).await, Some(container_ip));
        let pid = original.pid(&id).await.unwrap().unwrap();
        let started_at = crate::grill::records::process_start_time(pid).unwrap();
        let rootfs = bundle_base.join(&id.0).join("rootfs");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if original
                .exec(
                    &id,
                    &["cat".to_string(), "/reliaburger-isolation".to_string()],
                )
                .await
                .is_ok_and(|output| output.output.trim() == "adopted")
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "workload did not write its private file"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }

        let record = crate::grill::records::InstanceRecord {
            schema: crate::grill::records::RECORD_SCHEMA,
            instance_id: id.0.clone(),
            namespace: "payments".to_string(),
            app_name: "rootfs-adoption".to_string(),
            replica_index: 0,
            image: ALPINE_IMAGE.to_string(),
            runtime: crate::grill::records::RuntimeKind::Runc,
            pid,
            pid_started_at: started_at,
            boot_id: crate::grill::records::current_boot(),
            runc_container_id: Some(id.0.clone()),
            // Owned adoption checks the launcher's log identity too.
            log_stem: original.log_stem(&id).await,
            host_port: None,
            app_spec: None,
            oci_spec: spec,
            rootless_network: None,
            sidecar_restarts: None,
        };
        // A terminal exec's process spec that a Bun killed mid-session left
        // behind (#3334). The owner ended that session when Bun died.
        let leftover = bundle_base
            .join(&id.0)
            .join("exec-process-left-by-a-dead-bun.json");
        std::fs::write(&leftover, b"{\"env\":[\"DB_PASSWORD=hunter2\"]}").unwrap();
        drop(original); // A Bun exec/process death drops the child handle only.

        let adopter = RuncGrill::new(bundle_base, image_store, false, state_dir, test_owner())
            .unwrap()
            .with_dns_nameserver(gateway);
        let adopted_sources = adopter.dns_source_namespaces();
        assert!(adopter.adopt(&id, &record).await.unwrap());
        assert!(
            !leftover.exists(),
            "adoption sweeps a dead Bun's exec specs"
        );
        assert_eq!(adopter.container_ip(&id).await, Some(container_ip));
        assert_eq!(
            adopted_sources.borrow().namespace(container_ip.into()),
            Some("payments")
        );
        assert!(crate::grill::rootfs::is_mountpoint(&rootfs));
        let contents = adopter
            .exec(
                &id,
                &["cat".to_string(), "/reliaburger-isolation".to_string()],
            )
            .await
            .unwrap()
            .output;
        assert_eq!(contents.trim(), "adopted");

        let next_id = InstanceId("payments__runc-rootfs-adoption-1".into());
        let _next_cleanup = TestNetworkCleanup(vec![next_id.clone()]);
        adopter.create(&next_id, &record.oci_spec).await.unwrap();
        assert_ne!(
            adopter.container_ip(&next_id).await,
            Some(container_ip),
            "adoption reused a live source address"
        );
        adopter.start(&next_id).await.unwrap();
        adopter.kill(&next_id).await.unwrap();
        let busy_mount = std::fs::File::open(&rootfs).unwrap();
        let error = adopter.kill(&id).await.unwrap_err();
        assert!(error.to_string().contains("rootfs"), "{error}");
        assert!(crate::grill::rootfs::is_mountpoint(&rootfs));
        // An unfinished teardown may report its error, but never Stopped.
        assert!(!matches!(
            adopter.state(&id).await,
            Ok(ContainerState::Stopped)
        ));
        drop(busy_mount);
        adopter.kill(&id).await.unwrap();
        assert!(
            adopted_sources
                .borrow()
                .namespace(container_ip.into())
                .is_none()
        );
        assert!(!netns::namespace_path(&id).exists());
        assert!(!crate::grill::rootfs::is_mountpoint(&rootfs));
        adopter.create(&next_id, &record.oci_spec).await.unwrap();
        assert_eq!(
            adopter.container_ip(&next_id).await,
            Some(container_ip),
            "confirmed teardown should make the retired address reusable"
        );
        adopter.kill(&next_id).await.unwrap();

        // Batch commands may finish before startup's first OCI state query.
        // Both successful and failed jobs must retain their actual exit status.
        for code in [0, 7] {
            let job_id = InstanceId(format!("payments__runc-short-job-{code}"));
            let _job_cleanup = TestNetworkCleanup(vec![job_id.clone()]);
            let mut job_spec = record.oci_spec.clone();
            job_spec.process.args = vec!["/bin/sh".into(), "-c".into(), format!("exit {code}")];
            adopter.create(&job_id, &job_spec).await.unwrap();
            adopter.start(&job_id).await.unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while adopter.state(&job_id).await.unwrap() != ContainerState::Stopped {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
            })
            .await
            .unwrap();
            assert_eq!(adopter.exit_code(&job_id).await.unwrap(), Some(code));
            adopter.kill(&job_id).await.unwrap();
        }
    }

    #[tokio::test]
    #[ignore = "requires runc, a pinned OCI image (local test mirror or registry access), and RELIABURGER_RUNC_TESTS=1; run with make test-linux"]
    async fn runc_runs_pinned_multiarchitecture_test_workload() {
        assert!(
            runc_tests_enabled(),
            "set RELIABURGER_RUNC_TESTS=1 after provisioning runc"
        );

        let tmp = tempfile::tempdir().unwrap();
        let grill = RuncGrill::new(
            tmp.path().join("bundles"),
            pinned_image_store(tmp.path()),
            true,
            tmp.path().join("state"),
            test_owner(),
        )
        .unwrap();
        let id = InstanceId("runc-pinned-workload".to_string());
        let spec = crate::grill::oci::OciSpec {
            managed_volumes: Vec::new(),
            host_path_sources: Vec::new(),
            reusable_executor: false,
            host_process: false,
            initialiser: false,
            writer_lease: false,
            port_mapping: None,
            stop: None,
            root: crate::grill::oci::OciRoot {
                path: crate::testkit::PINNED_TEST_WORKLOAD_IMAGE.to_string(),
                readonly: true,
            },
            process: crate::grill::oci::OciProcess {
                no_new_privileges: false,
                rlimits: Vec::new(),
                args: vec!["/bin/sleep".to_string(), "30".to_string()],
                env: vec![],
                provider_env: Vec::new(),
                cwd: "/".to_string(),
                user: crate::grill::oci::OciUser { uid: 0, gid: 0 },
                capabilities: None,
                oom_score_adj: None,
                overrides: None,
            },
            mounts: crate::grill::oci::standard_mounts(),
            linux: crate::grill::oci::OciLinux {
                seccomp: None,
                masked_paths: Vec::new(),
                readonly_paths: Vec::new(),
                namespaces: crate::grill::oci::standard_namespaces(None),
                resources: None,
                cgroups_path: None,
                uid_mappings: None,
                gid_mappings: None,
                sysctl: Default::default(),
                devices: Vec::new(),
            },
            runtime_knobs: None,
        };

        grill
            .create(&id, &spec)
            .await
            .expect("runc create should succeed in the provisioned Linux suite");
        grill.start(&id).await.expect("runc run should spawn");
        assert_eq!(grill.state(&id).await.ok(), Some(ContainerState::Running));
        let output = grill
            .exec(
                &id,
                &[
                    "/bin/sh".to_string(),
                    "-c".to_string(),
                    "printf reliaburger-pinned-workload".to_string(),
                ],
            )
            .await
            .expect("the pinned workload should support exec")
            .output;
        assert_eq!(
            output, "reliaburger-pinned-workload",
            "unexpected output from the selected platform manifest"
        );

        grill.kill(&id).await.unwrap();
    }

    /// Start `app` (replica 0 in `default`) as a container under a writer
    /// lease that runs out `seconds` from now, refused first without one
    /// (#2114). Its command line carries `{app}-marker`.
    async fn start_leased_container(
        tmp: &std::path::Path,
        app: &str,
        script: &str,
        seconds: u64,
    ) -> (RuncGrill, InstanceId, u64, KillOnDrop) {
        use crate::moves::writer_lease::{LEASE, book};
        let id = InstanceId(format!("default__{app}-0"));
        remove_test_network(&id);
        let (grill, mut spec) = image_app(
            tmp,
            &id,
            &format!(
                "image = \"{}\"\ncommand = [\"/bin/sh\", \"-c\", \"{script}\", \"{app}-marker\"]",
                crate::testkit::PINNED_TEST_WORKLOAD_IMAGE
            ),
        );
        spec.writer_lease = true;
        // A cgroup of its own, as Bun gives every container: the one the
        // owner's guardian empties if the owner dies (#3269).
        spec.linux.cgroups_path = Some(format!("/reliaburger/test-lease/{}", id.0));
        let kill = KillOnDrop {
            grill: grill.clone(),
            id: id.clone(),
        };
        grill.create(&id, &spec).await.unwrap();
        let replica = crate::moves::Replica {
            app: crate::meat::types::AppId::new(app, "default"),
            ordinal: 0,
        };
        // No lease yet: the container never starts.
        let now = crate::onion::lease::boot_clock_ns();
        book().place(&[(replica.clone(), 0)].into_iter().collect(), now);
        let refused = grill.start(&id).await.unwrap_err().to_string();
        assert!(refused.contains("standby-protected"), "{refused}");
        let sent = (now + seconds * 1_000_000_000).saturating_sub(LEASE.as_nanos() as u64);
        let expires = book().grant(&replica, 0, sent).unwrap().expires_ns;
        grill.start(&id).await.unwrap();
        assert_eq!(grill.state(&id).await.ok(), Some(ContainerState::Running));
        (grill, id, expires, kill)
    }

    /// The PID of the process whose command line is `runc ... run ...`
    /// for `id`, and its parent's: the launcher's workload owner.
    fn runc_launcher_and_owner(id: &InstanceId) -> (i32, i32) {
        let mut seen = Vec::new();
        for entry in std::fs::read_dir("/proc")
            .unwrap()
            .filter_map(|entry| entry.ok())
        {
            let Ok(pid) = entry.file_name().to_string_lossy().parse::<i32>() else {
                continue;
            };
            let Ok(cmdline) = std::fs::read(entry.path().join("cmdline")) else {
                continue;
            };
            // Each argument ends with a NUL, so the split ends with an
            // empty one.
            let args: Vec<String> = cmdline
                .split(|byte| *byte == 0)
                .filter(|arg| !arg.is_empty())
                .map(|arg| String::from_utf8_lossy(arg).into_owned())
                .collect();
            if args.iter().any(|arg| arg.contains(&id.0)) {
                seen.push(args.join(" "));
            }
            let is_launcher = args.iter().any(|arg| arg == "run")
                && args.iter().any(|arg| arg == "--bundle")
                && args.last() == Some(&id.0);
            if !is_launcher {
                continue;
            }
            let stat = std::fs::read_to_string(entry.path().join("stat")).unwrap();
            let parent = stat
                .rsplit_once(") ")
                .unwrap()
                .1
                .split_whitespace()
                .nth(1)
                .unwrap()
                .parse()
                .unwrap();
            return (pid, parent);
        }
        panic!("no runc launcher for {id} among {seen:#?}");
    }

    /// The owner's guardian (#3269): its child with the owner's own command
    /// line, since it's a fork that never execs.
    fn guardian_of(owner: i32) -> Option<i32> {
        let cmdline = |pid: i32| std::fs::read(format!("/proc/{pid}/cmdline")).ok();
        let own = cmdline(owner)?;
        std::fs::read_to_string(format!("/proc/{owner}/task/{owner}/children"))
            .ok()?
            .split_whitespace()
            .filter_map(|pid| pid.parse().ok())
            .find(|pid| cmdline(*pid).as_ref() == Some(&own))
    }

    /// Wait up to 10 s for every process carrying `marker` to be gone, and
    /// require that before `expires`.
    async fn all_gone_before(marker: &str, expires: u64) {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !processes_marked(marker).is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("container processes left: {:?}", processes_marked(marker)));
        assert!(
            crate::onion::lease::boot_clock_ns() < expires,
            "gone only after the lease ran out"
        );
    }

    /// Review of #3358: a failover's revoke can clear the book after a
    /// start read its lease, and reach the launcher before it runs, where
    /// no owner hears it. The start reads the book again once the launcher
    /// runs, and ends the lease then: the container stops at once.
    #[tokio::test]
    #[ignore = "requires rootful runc, a pinned OCI image (local test mirror or registry access), and RELIABURGER_RUNC_TESTS=1; run with make test-linux"]
    async fn runc_lease_revoked_as_the_container_started_stops_it() {
        assert!(runc_tests_enabled(), "set RELIABURGER_RUNC_TESTS=1");
        assert!(nix::unistd::geteuid().is_root(), "rootful runc needs root");
        let tmp = tempfile::tempdir().unwrap();
        let app = "lease-raced";
        let (grill, id, expires, _kill) =
            start_leased_container(tmp.path(), app, "while :; do sleep 0.1; done", 50).await;
        let _network_cleanup = TestNetworkCleanup(vec![id.clone()]);
        // Still granted: nothing changes.
        grill.owned_confirm_writer_lease(&id).await.unwrap();
        assert!(!processes_marked(&format!("{app}-marker")).is_empty());
        let replica = crate::moves::Replica {
            app: crate::meat::types::AppId::new(app, "default"),
            ordinal: 0,
        };
        // #3359: a placement poll that leaves it out for a pass, while the
        // leader still grants it, ends nothing.
        let book = crate::moves::writer_lease::book();
        let now = crate::onion::lease::boot_clock_ns();
        book.place(&std::collections::BTreeMap::new(), now);
        grill.owned_confirm_writer_lease(&id).await.unwrap();
        assert!(!processes_marked(&format!("{app}-marker")).is_empty());
        book.place(&[(replica.clone(), 0)].into_iter().collect(), now);
        // The revoke that raced the start cleared the book.
        book.revoke(&replica);
        let refused = grill
            .owned_confirm_writer_lease(&id)
            .await
            .unwrap_err()
            .to_string();
        assert!(refused.contains("ended as it started"), "{refused}");
        all_gone_before(&format!("{app}-marker"), expires).await;
    }

    /// #3352: a lease push that finds no launcher running under the lease
    /// is `NoLeaseHolder`, which Bun doesn't log: before the container's
    /// start (an extension arriving between create and start, which takes
    /// its lease from the book anyway), and after its workload exited (the
    /// leader's revoke reaching a cut-off home when the link returns).
    /// Before, both were `the runtime role has no bound command`.
    #[tokio::test]
    #[ignore = "requires rootful runc, a pinned OCI image (local test mirror or registry access), and RELIABURGER_RUNC_TESTS=1; run with make test-linux"]
    async fn runc_lease_push_with_no_running_launcher_is_no_lease_holder() {
        use crate::moves::writer_lease::{LEASE, WriterLease, book};
        assert!(runc_tests_enabled(), "set RELIABURGER_RUNC_TESTS=1");
        assert!(nix::unistd::geteuid().is_root(), "rootful runc needs root");
        let tmp = tempfile::tempdir().unwrap();
        let app = "lease-unheld";
        let id = InstanceId(format!("default__{app}-0"));
        remove_test_network(&id);
        let _network_cleanup = TestNetworkCleanup(vec![id.clone()]);
        let (grill, mut spec) = image_app(
            tmp.path(),
            &id,
            &format!(
                "image = \"{}\"\ncommand = [\"/bin/sh\", \"-c\", \"while :; do sleep 0.1; done\", \"{app}-marker\"]",
                crate::testkit::PINNED_TEST_WORKLOAD_IMAGE
            ),
        );
        spec.writer_lease = true;
        spec.linux.cgroups_path = Some(format!("/reliaburger/test-lease/{}", id.0));
        let _kill = KillOnDrop {
            grill: grill.clone(),
            id: id.clone(),
        };
        grill.create(&id, &spec).await.unwrap();
        let no_holder = |result: Result<(), GrillError>| {
            matches!(result, Err(GrillError::NoLeaseHolder { .. }))
        };
        let lease = WriterLease {
            epoch: 0,
            expires_ns: crate::onion::lease::boot_clock_ns() + 60_000_000_000,
            recovery_epoch: 0,
        };
        // Created, not started: no launcher is bound yet.
        assert!(no_holder(
            grill.renew_writer_lease(&id, lease).await.map(|_| ())
        ));
        assert!(no_holder(grill.revoke_writer_lease(&id).await));

        // Started under a lease that runs out in 13 s: its owner stops it.
        let replica = crate::moves::Replica {
            app: crate::meat::types::AppId::new(app, "default"),
            ordinal: 0,
        };
        let now = crate::onion::lease::boot_clock_ns();
        book().place(&[(replica.clone(), 0)].into_iter().collect(), now);
        let sent = (now + 13_000_000_000).saturating_sub(LEASE.as_nanos() as u64);
        let expires = book().grant(&replica, 0, sent).unwrap().expires_ns;
        grill.start(&id).await.unwrap();
        assert!(!processes_marked(&format!("{app}-marker")).is_empty());
        all_gone_before(&format!("{app}-marker"), expires).await;
        // Its launcher retires once the owner has reaped the workload.
        let retired = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if no_holder(grill.revoke_writer_lease(&id).await) {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        })
        .await;
        assert!(
            retired.is_ok(),
            "the revoke never found the launcher retired"
        );
        assert!(no_holder(
            grill.renew_writer_lease(&id, lease).await.map(|_| ())
        ));
    }

    /// Review of #3277: the guardian is itself a process something can
    /// kill. Its owner forks another at once, in the root cgroup, and the
    /// container still dies with the owner after that.
    #[tokio::test]
    #[ignore = "requires rootful runc, a pinned OCI image (local test mirror or registry access), and RELIABURGER_RUNC_TESTS=1; run with make test-linux"]
    async fn runc_container_keeps_its_fence_when_its_guardian_dies() {
        assert!(runc_tests_enabled(), "set RELIABURGER_RUNC_TESTS=1");
        assert!(nix::unistd::geteuid().is_root(), "rootful runc needs root");
        let tmp = tempfile::tempdir().unwrap();
        let (grill, id, expires, _kill) = start_leased_container(
            tmp.path(),
            "guardian-death",
            "trap '' TERM; while :; do sleep 0.1; done",
            30,
        )
        .await;
        let _network_cleanup = TestNetworkCleanup(vec![id.clone()]);
        let (_, owner) = runc_launcher_and_owner(&id);
        let first = guardian_of(owner).expect("a leased container's owner has a guardian");
        nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(first),
            nix::sys::signal::Signal::SIGKILL,
        )
        .unwrap();
        let second = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Some(next) = guardian_of(owner).filter(|pid| *pid != first) {
                    return next;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the owner never replaced its guardian");
        let cgroup = std::fs::read_to_string(format!("/proc/{second}/cgroup")).unwrap();
        assert_eq!(
            cgroup.trim(),
            "0::/",
            "the new guardian left its owner's cgroup"
        );
        assert!(!processes_marked("guardian-death-marker").is_empty());
        drop(grill);
        nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(owner),
            nix::sys::signal::Signal::SIGKILL,
        )
        .unwrap();
        all_gone_before("guardian-death-marker", expires).await;
    }

    /// Review of #3277: the owner sits in Bun's unit's cgroup, which can be
    /// killed as a unit (`systemctl kill`, `memory.oom.group`). The guardian
    /// lives in the root cgroup, so it outlives such a kill and fences the
    /// container. The test moves the owner into a cgroup of its own, with
    /// its guardian if the guardian shares the owner's cgroup, so killing
    /// it is the unit's kill without killing the test.
    #[tokio::test]
    #[ignore = "requires rootful runc, a pinned OCI image (local test mirror or registry access), and RELIABURGER_RUNC_TESTS=1; run with make test-linux"]
    async fn runc_container_dies_when_its_owners_cgroup_is_killed() {
        assert!(runc_tests_enabled(), "set RELIABURGER_RUNC_TESTS=1");
        assert!(nix::unistd::geteuid().is_root(), "rootful runc needs root");
        let tmp = tempfile::tempdir().unwrap();
        let (grill, id, expires, _kill) = start_leased_container(
            tmp.path(),
            "owner-cgroup",
            "trap '' TERM; while :; do sleep 0.1; done",
            30,
        )
        .await;
        let _network_cleanup = TestNetworkCleanup(vec![id.clone()]);
        let (_, owner) = runc_launcher_and_owner(&id);
        let cgroup_of =
            |pid: i32| std::fs::read_to_string(format!("/proc/{pid}/cgroup")).unwrap_or_default();
        let guardian = guardian_of(owner).expect("a leased container's owner has a guardian");
        let shares_the_owners_cgroup = cgroup_of(guardian) == cgroup_of(owner);
        let unit = std::path::PathBuf::from(format!(
            "/sys/fs/cgroup/rbtest-owner-unit-{}",
            std::process::id()
        ));
        std::fs::create_dir(&unit).unwrap();
        std::fs::write(unit.join("cgroup.procs"), owner.to_string()).unwrap();
        if shares_the_owners_cgroup {
            std::fs::write(unit.join("cgroup.procs"), guardian.to_string()).unwrap();
        }
        drop(grill);
        std::fs::write(unit.join("cgroup.kill"), "1").unwrap();
        all_gone_before("owner-cgroup-marker", expires).await;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::fs::remove_dir(&unit).is_err() {
            assert!(
                std::time::Instant::now() < deadline,
                "the owner's cgroup never emptied"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    /// #3269: the owner of a leased container dies (the OOM killer, say)
    /// while Bun is gone. Nothing is left to stop the container before its
    /// lease runs out, so it must go with its owner: every one of its
    /// processes gone before the lease is.
    #[tokio::test]
    #[ignore = "requires rootful runc, a pinned OCI image (local test mirror or registry access), and RELIABURGER_RUNC_TESTS=1; run with make test-linux"]
    async fn runc_container_under_a_writer_lease_dies_with_its_owner() {
        assert!(runc_tests_enabled(), "set RELIABURGER_RUNC_TESTS=1");
        assert!(nix::unistd::geteuid().is_root(), "rootful runc needs root");
        let tmp = tempfile::tempdir().unwrap();
        let (grill, id, expires, _kill) = start_leased_container(
            tmp.path(),
            "owner-death",
            "trap '' TERM; while :; do sleep 0.1; done",
            30,
        )
        .await;
        let _network_cleanup = TestNetworkCleanup(vec![id.clone()]);
        assert!(!processes_marked("owner-death-marker").is_empty());
        let (_, owner) = runc_launcher_and_owner(&id);
        // Bun goes away, then the owner dies without a word.
        drop(grill);
        nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(owner),
            nix::sys::signal::Signal::SIGKILL,
        )
        .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !processes_marked("owner-death-marker").is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            let left: Vec<String> = processes_marked("owner-death-marker")
                .into_iter()
                .map(|pid| {
                    let cgroup =
                        std::fs::read_to_string(format!("/proc/{pid}/cgroup")).unwrap_or_default();
                    format!("{pid} in {}", cgroup.trim())
                })
                .collect();
            panic!(
                "container processes outlived their owner: {left:?}; still naming it: {:?}",
                processes_marked(&id.0)
            )
        });
        assert!(
            crate::onion::lease::boot_clock_ns() < expires,
            "gone only after the lease ran out"
        );
    }

    /// #3347: an exec into a container under a writer lease runs, as one
    /// into any other container does. The exec helper's record kept the
    /// workload's `writer_lease`, so its owner refused it for want of a
    /// lease and every exec answered "exec command was interrupted".
    #[tokio::test]
    #[ignore = "requires rootful runc, a pinned OCI image (local test mirror or registry access), and RELIABURGER_RUNC_TESTS=1; run with make test-linux"]
    async fn runc_exec_into_a_leased_container_runs() {
        assert!(runc_tests_enabled(), "set RELIABURGER_RUNC_TESTS=1");
        assert!(nix::unistd::geteuid().is_root(), "rootful runc needs root");
        let tmp = tempfile::tempdir().unwrap();
        let (grill, id, _expires, _kill) =
            start_leased_container(tmp.path(), "exec-leased", "while :; do sleep 0.1; done", 60)
                .await;
        let _network_cleanup = TestNetworkCleanup(vec![id.clone()]);
        let output = grill
            .exec(
                &id,
                &[
                    "/bin/sh".to_string(),
                    "-c".to_string(),
                    "printf hi; exit 3".to_string(),
                ],
            )
            .await
            .expect("an exec into a leased container runs");
        assert_eq!((output.output.as_str(), output.exit_code), ("hi", 3));
    }

    /// #3347: an exec lives and dies with its leased container. Its command
    /// is in the container's cgroup, so when the owner dies the guardian
    /// that empties the cgroup takes it too, before the lease runs out.
    #[tokio::test]
    #[ignore = "requires rootful runc, a pinned OCI image (local test mirror or registry access), and RELIABURGER_RUNC_TESTS=1; run with make test-linux"]
    async fn runc_exec_into_a_leased_container_dies_with_its_owner() {
        assert!(runc_tests_enabled(), "set RELIABURGER_RUNC_TESTS=1");
        assert!(nix::unistd::geteuid().is_root(), "rootful runc needs root");
        let tmp = tempfile::tempdir().unwrap();
        let (grill, id, expires, _kill) = start_leased_container(
            tmp.path(),
            "exec-owner-death",
            "while :; do sleep 0.1; done",
            30,
        )
        .await;
        let _network_cleanup = TestNetworkCleanup(vec![id.clone()]);
        let exec = {
            let grill = grill.clone();
            let id = id.clone();
            tokio::spawn(async move {
                grill
                    .exec(
                        &id,
                        &[
                            "/bin/sh".to_string(),
                            "-c".to_string(),
                            "trap '' TERM; while :; do sleep 0.1; done".to_string(),
                            "exec-owner-death-exec".to_string(),
                        ],
                    )
                    .await
            })
        };
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            // The command inside the container, not `runc exec` on the host,
            // which carries the same arguments: only it is in the cgroup.
            while !processes_marked("exec-owner-death-exec").iter().any(|pid| {
                std::fs::read(format!("/proc/{pid}/cmdline"))
                    .is_ok_and(|cmdline| cmdline.starts_with(b"/bin/sh\0"))
            }) {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "the exec never ran: {:?}",
                processes_marked("exec-owner-death")
            )
        });
        let (_, owner) = runc_launcher_and_owner(&id);
        drop(grill);
        nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(owner),
            nix::sys::signal::Signal::SIGKILL,
        )
        .unwrap();
        all_gone_before("exec-owner-death-exec", expires).await;
        all_gone_before("exec-owner-death-marker", expires).await;
        exec.abort();
        let _ = exec.await;
    }

    /// Start `app` (replica 0 in `default`) as a container under a writer
    /// lease that runs out 13 s from now, drop the grill as a dead Bun
    /// would, and return when its owner was first seen to have stopped it,
    /// the lease's expiry, and a grill to inspect what's left (#2114).
    async fn leased_container_left_to_its_owner(
        tmp: &std::path::Path,
        app: &str,
        script: &str,
    ) -> (u64, u64, RuncGrill, InstanceId, KillOnDrop) {
        let (grill, id, expires, kill) = start_leased_container(tmp, app, script, 13).await;
        // Bun goes away: only the owner is left to stop it.
        let observer = grill.clone();
        drop(grill);
        let stopped = tokio::time::timeout(std::time::Duration::from_secs(25), async {
            loop {
                if matches!(observer.state(&id).await, Ok(ContainerState::Stopped)) {
                    return crate::onion::lease::boot_clock_ns();
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("the container outlived its writer lease");
        (stopped, expires, observer, id, kill)
    }

    /// Every process on the host whose command line carries `marker`.
    fn processes_marked(marker: &str) -> Vec<String> {
        std::fs::read_dir("/proc")
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().parse::<u32>().is_ok())
            .filter_map(|entry| {
                let cmdline = std::fs::read(entry.path().join("cmdline")).ok()?;
                String::from_utf8_lossy(&cmdline)
                    .contains(marker)
                    .then(|| entry.file_name().to_string_lossy().into_owned())
            })
            .collect()
    }

    /// #2114, F1's first condition with a real container: with Bun gone,
    /// the runc launcher's workload owner stops a container under a writer
    /// lease before the lease runs out, by its stop signal.
    #[tokio::test]
    #[ignore = "requires rootful runc, a pinned OCI image (local test mirror or registry access), and RELIABURGER_RUNC_TESTS=1; run with make test-linux"]
    async fn runc_container_under_a_writer_lease_stops_before_it_runs_out_without_bun() {
        assert!(runc_tests_enabled(), "set RELIABURGER_RUNC_TESTS=1");
        assert!(nix::unistd::geteuid().is_root(), "rootful runc needs root");
        let tmp = tempfile::tempdir().unwrap();
        let (stopped, expires, observer, id, _kill) = leased_container_left_to_its_owner(
            tmp.path(),
            "writer-lease",
            "trap 'exit 0' TERM; while :; do sleep 0.1; done",
        )
        .await;
        let _network_cleanup = TestNetworkCleanup(vec![id.clone()]);
        assert!(stopped < expires, "seen running past its lease");
        assert_eq!(observer.exit_code(&id).await.unwrap(), Some(0));
    }

    /// The owner's kill path, with a real container: one that ignores its
    /// stop signal is killed 5 s before its lease runs out, and every one
    /// of its processes is gone before the lease is (review of #3263).
    #[tokio::test]
    #[ignore = "requires rootful runc, a pinned OCI image (local test mirror or registry access), and RELIABURGER_RUNC_TESTS=1; run with make test-linux"]
    async fn runc_container_that_ignores_its_stop_is_killed_before_its_lease_runs_out() {
        assert!(runc_tests_enabled(), "set RELIABURGER_RUNC_TESTS=1");
        assert!(nix::unistd::geteuid().is_root(), "rootful runc needs root");
        let tmp = tempfile::tempdir().unwrap();
        let (stopped, expires, observer, id, _kill) = leased_container_left_to_its_owner(
            tmp.path(),
            "writer-lease-kill",
            "trap '' TERM; while :; do sleep 0.1; done",
        )
        .await;
        let _network_cleanup = TestNetworkCleanup(vec![id.clone()]);
        let left = processes_marked("writer-lease-kill-marker");
        let checked = crate::onion::lease::boot_clock_ns();
        assert!(stopped < expires, "seen running past its lease");
        assert!(left.is_empty(), "container processes left: {left:?}");
        assert!(checked < expires, "the check came after the lease ran out");
        drop(observer);
    }

    /// A rootful grill and the spec Bun would generate for `app_toml`.
    fn image_app(tmp: &std::path::Path, id: &InstanceId, app_toml: &str) -> (RuncGrill, OciSpec) {
        let grill = RuncGrill::new(
            tmp.join("bundles"),
            pinned_image_store(tmp),
            false,
            tmp.join("state"),
            test_owner(),
        )
        .unwrap();
        let app: crate::config::app::AppSpec = toml::from_str(app_toml).unwrap();
        let identity = super::super::InstanceIdentity::parse(&id.0).unwrap();
        let volumes = tmp.join("volumes");
        let mut spec = crate::grill::oci::generate_oci_spec(
            &identity.app,
            &identity.namespace,
            &app,
            &id.0,
            None,
            "/unused",
            Some(&volumes),
            None,
        );
        spec.linux.cgroups_path = None;
        (grill, spec)
    }

    async fn wait_for_log(grill: &RuncGrill, id: &InstanceId, needle: &str) -> String {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        loop {
            let logs = grill.logs(id).await.unwrap_or_default();
            if logs.contains(needle) {
                return logs;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "{id} never logged {needle:?}: {logs}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    }

    /// Z1.1: an app that sets nothing but its image runs the image's own
    /// entrypoint, env and working directory, as the image's user, and
    /// that user is root only inside the container's user namespace.
    #[tokio::test]
    #[ignore = "requires rootful runc, a pinned OCI image (local test mirror or registry access), and RELIABURGER_RUNC_TESTS=1; run with make test-linux"]
    async fn runc_runs_an_image_by_its_own_entrypoint_env_and_working_dir() {
        assert!(runc_tests_enabled(), "set RELIABURGER_RUNC_TESTS=1");
        assert!(nix::unistd::geteuid().is_root(), "rootful runc needs root");
        let tmp = tempfile::tempdir().unwrap();
        let id = InstanceId("default__image-config-0".to_string());
        remove_test_network(&id);
        let _network_cleanup = TestNetworkCleanup(vec![id.clone()]);
        let (grill, spec) = image_app(
            tmp.path(),
            &id,
            &format!("image = \"{REDIS_IMAGE}\"\nenv = {{ GREETING = \"hello\" }}"),
        );

        grill.create(&id, &spec).await.unwrap();
        grill.start(&id).await.unwrap();
        // docker-entrypoint.sh chowns /data and drops to `redis` with gosu:
        // both need capabilities that only exist inside the user namespace.
        wait_for_log(&grill, &id, "Ready to accept connections").await;

        let probe = grill
            .exec(
                &id,
                &[
                    "/bin/sh".to_string(),
                    "-c".to_string(),
                    "echo \"$REDIS_VERSION|$GREETING|$(pwd)|$(id -u)|$(stat -c %U /data)\"; \
                     grep ^Uid: /proc/1/status; cat /proc/self/uid_map"
                        .to_string(),
                ],
            )
            .await
            .unwrap()
            .output;
        assert!(
            probe.contains("8.8.0|hello|/data|0|redis"),
            "image env, app env, working dir, image user and image-owned files: {probe}"
        );
        assert!(
            probe.contains("Uid:\t999\t999"),
            "the entrypoint should have dropped redis-server to the redis user: {probe}"
        );
        let mapping: Vec<&str> = probe.lines().last().unwrap().split_whitespace().collect();
        assert_eq!(
            mapping,
            [
                "0",
                crate::grill::userns::HOST_ID_BASE.to_string().as_str(),
                "65536"
            ],
            "container root must map to the node's unprivileged range"
        );

        let bundle: OciSpec = serde_json::from_slice(
            &std::fs::read(tmp.path().join("bundles").join(&id.0).join("config.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            bundle.process.args,
            ["docker-entrypoint.sh", "redis-server"]
        );
        assert!(
            bundle.process.overrides.is_none(),
            "config.json is pure OCI"
        );

        grill.kill(&id).await.unwrap();
    }

    /// #2402: a container runs under the default seccomp filter with
    /// `no_new_privs` set, sees its own cgroup at `/sys/fs/cgroup` rather
    /// than the node's tree, and can't read `/proc/kcore`.
    #[tokio::test]
    #[ignore = "requires rootful runc, a pinned OCI image (local test mirror or registry access), and RELIABURGER_RUNC_TESTS=1; run with make test-linux"]
    async fn runc_container_runs_under_seccomp_without_new_privileges() {
        assert!(runc_tests_enabled(), "set RELIABURGER_RUNC_TESTS=1");
        assert!(nix::unistd::geteuid().is_root(), "rootful runc needs root");
        let tmp = tempfile::tempdir().unwrap();
        let id = InstanceId("default__confined-0".to_string());
        remove_test_network(&id);
        let _network_cleanup = TestNetworkCleanup(vec![id.clone()]);
        let (grill, mut spec) = image_app(
            tmp.path(),
            &id,
            &format!("image = \"{ALPINE_IMAGE}\"\ncommand = [\"sleep\", \"3608\"]\n"),
        );
        // A cgroup of its own, as Bun gives every instance, so the cgroup
        // namespace has something to hide.
        spec.linux.cgroups_path = Some(format!("/reliaburger-test/{}", id.0));
        grill.create(&id, &spec).await.unwrap();
        grill.start(&id).await.unwrap();
        let probe = grill
            .exec(
                &id,
                &[
                    "/bin/sh".to_string(),
                    "-c".to_string(),
                    "grep -E '^(Seccomp|NoNewPrivs):' /proc/1/status; \
                     echo listing-start; ls /sys/fs/cgroup; echo listing-end; \
                     [ -s /proc/kcore ] && echo kcore-visible; \
                     unshare -U true 2>/dev/null && echo nested-userns"
                        .to_string(),
                ],
            )
            .await
            .unwrap()
            .output;
        grill.kill(&id).await.unwrap();
        let _ = std::fs::remove_dir("/sys/fs/cgroup/reliaburger-test");

        assert!(probe.contains("Seccomp:\t2"), "{probe}");
        assert!(probe.contains("NoNewPrivs:\t1"), "{probe}");
        let listing = probe
            .split("listing-start")
            .nth(1)
            .and_then(|rest| rest.split("listing-end").next())
            .unwrap_or_default();
        assert!(!listing.contains("reliaburger"), "{probe}");
        assert!(listing.contains("cgroup.procs"), "{probe}");
        assert!(!probe.contains("kcore-visible"), "{probe}");
        assert!(!probe.contains("nested-userns"), "{probe}");
    }

    /// #2386: an app's container gets a `pids.max` by default, a fork bomb
    /// fills its own limit, and the node still starts the next container.
    #[tokio::test]
    #[ignore = "requires rootful runc, a pinned OCI image (local test mirror or registry access), and RELIABURGER_RUNC_TESTS=1; run with make test-linux"]
    async fn runc_a_fork_bomb_fills_its_own_pids_limit_not_the_nodes() {
        assert!(runc_tests_enabled(), "set RELIABURGER_RUNC_TESTS=1");
        assert!(nix::unistd::geteuid().is_root(), "rootful runc needs root");
        let tmp = tempfile::tempdir().unwrap();
        let ids: Vec<InstanceId> = ["default__quiet-0", "default__bomb-0", "default__after-0"]
            .iter()
            .map(|id| InstanceId(id.to_string()))
            .collect();
        for id in &ids {
            remove_test_network(id);
        }
        let _network_cleanup = TestNetworkCleanup(ids.clone());
        let cgroup = |id: &InstanceId| format!("/reliaburger-test/{}", id.0);
        let host_cgroup =
            |id: &InstanceId| std::path::PathBuf::from(format!("/sys/fs/cgroup{}", cgroup(id)));
        let (grill, _) = image_app(tmp.path(), &ids[0], &format!("image = \"{ALPINE_IMAGE}\""));
        let start = |id: &InstanceId, toml: String| {
            // One grill for all three, as on a node; only the spec is new.
            let (_, mut spec) = image_app(tmp.path(), id, &toml);
            spec.linux.cgroups_path = Some(cgroup(id));
            let (grill, id) = (&grill, id.clone());
            async move {
                grill.create(&id, &spec).await.unwrap();
                grill.start(&id).await.unwrap();
            }
        };

        start(
            &ids[0],
            format!("image = \"{ALPINE_IMAGE}\"\ncommand = [\"sleep\", \"3609\"]\n"),
        )
        .await;
        let default_limit = std::fs::read_to_string(host_cgroup(&ids[0]).join("pids.max")).unwrap();

        // A small limit of its own keeps the bomb cheap for the test host.
        // The bomb runs through exec, so the shell that dies on a failed
        // fork isn't the container's init. Its children let go of exec's
        // output, or exec would wait for them.
        start(
            &ids[1],
            format!("image = \"{ALPINE_IMAGE}\"\npids = 32\ncommand = [\"sleep\", \"3614\"]\n"),
        )
        .await;
        let _ = grill
            .exec(
                &ids[1],
                &[
                    "/bin/sh".to_string(),
                    "-c".to_string(),
                    "for i in $(seq 1 64); do sleep 600 >/dev/null 2>&1 & done; true".to_string(),
                ],
            )
            .await;
        let events = std::fs::read_to_string(host_cgroup(&ids[1]).join("pids.events")).unwrap();
        let refused: u64 = events
            .lines()
            .find_map(|line| line.strip_prefix("max "))
            .and_then(|count| count.trim().parse().ok())
            .unwrap_or(0);
        let bomb_limit = std::fs::read_to_string(host_cgroup(&ids[1]).join("pids.max")).unwrap();

        // The node can still fork runc for another container.
        start(
            &ids[2],
            format!("image = \"{ALPINE_IMAGE}\"\ncommand = [\"sleep\", \"3610\"]\n"),
        )
        .await;
        let after_state = grill.state(&ids[2]).await.ok();

        for id in &ids {
            grill.kill(id).await.unwrap();
        }
        let _ = std::fs::remove_dir("/sys/fs/cgroup/reliaburger-test");

        assert_eq!(
            default_limit.trim(),
            crate::grill::oci::DEFAULT_CONTAINER_PIDS.to_string()
        );
        assert_eq!(bomb_limit.trim(), "32");
        assert!(refused > 0, "the bomb never reached its limit");
        assert_eq!(after_state, Some(ContainerState::Running));
    }

    /// #2722: runc's pid is its `runc run` launcher, which idles while
    /// the container spins, so CPU autoscaling never saw a busy container.
    /// The collector reads the instance's cgroup instead and sees the spin.
    #[tokio::test]
    #[ignore = "requires rootful runc, a pinned OCI image (local test mirror or registry access), and RELIABURGER_RUNC_TESTS=1; run with make test-linux"]
    async fn runc_a_spinning_container_reads_busy_through_its_cgroup() {
        use crate::mayo::collector::{CollectedMetric, InstanceProcess, SystemCollector};
        use crate::mayo::job_metrics::CgroupCpu;

        assert!(runc_tests_enabled(), "set RELIABURGER_RUNC_TESTS=1");
        assert!(nix::unistd::geteuid().is_root(), "rootful runc needs root");
        let tmp = tempfile::tempdir().unwrap();
        let id = InstanceId("default__spinner-0".to_string());
        remove_test_network(&id);
        let _network_cleanup = TestNetworkCleanup(vec![id.clone()]);
        let (grill, mut spec) = image_app(
            tmp.path(),
            &id,
            &format!(
                "image = \"{ALPINE_IMAGE}\"\ncommand = [\"/bin/sh\", \"-c\", \"while :; do :; done\"]\n"
            ),
        );
        spec.linux.cgroups_path = Some(format!("/reliaburger-test/{}", id.0));
        let cgroup = PathBuf::from(format!("/sys/fs/cgroup/reliaburger-test/{}", id.0));
        grill.create(&id, &spec).await.unwrap();
        grill.start(&id).await.unwrap();
        let pid = grill
            .pid(&id)
            .await
            .unwrap()
            .expect("a running container has a pid");

        let mut collector = SystemCollector::new();
        let mut cgroups = CgroupCpu::default();
        let instance = InstanceProcess {
            pid: Some(pid),
            namespace: "default",
            app: "spinner",
            instance: &id.0,
            cgroup: Some(cgroup.as_path()),
        };
        let cpu = |metrics: &[CollectedMetric]| {
            metrics
                .iter()
                .find(|m| m.key.name.as_str() == "process_cpu_percent")
                .map(|m| m.value)
        };
        // The kernel's own count of the cgroup's CPU time, read around the
        // collector's window: what the spinner really got. A spinning shell
        // gets a core on a quiet host and only its share on a busy one, so
        // a fixed "over 50%" failed there whatever the collector read
        // (#2955). The reading has to match the kernel's instead.
        let used = || -> (std::time::Instant, u64) {
            let stat = std::fs::read_to_string(cgroup.join("cpu.stat")).unwrap();
            let usage = stat
                .lines()
                .find_map(|line| line.strip_prefix("usage_usec "))
                .and_then(|value| value.trim().parse().ok())
                .expect("cpu.stat has usage_usec");
            (std::time::Instant::now(), usage)
        };
        let first = used();
        collector.refresh();
        collector.collect_instance_metrics(&[instance], "node-a", &mut cgroups);
        tokio::time::sleep(Duration::from_secs(2)).await;
        collector.refresh();
        let by_cgroup =
            cpu(&collector.collect_instance_metrics(&[instance], "node-a", &mut cgroups));
        let by_pid = cpu(&collector.collect_process_metrics(pid, "default/spinner"));
        let last = used();

        grill.kill(&id).await.unwrap();
        let _ = std::fs::remove_dir("/sys/fs/cgroup/reliaburger-test");

        let window = last.0.duration_since(first.0).as_micros() as f64;
        let spun = (last.1 - first.1) as f64 / window * 100.0;
        // Even a crowded host gives a spinner some of a core; this only
        // makes sure there was a spin to see.
        assert!(spun > 5.0, "the spinner got only {spun}% of a core");
        // The kernel's window is a little wider than the collector's, so
        // half of it is the floor. Reading the launcher, as #2722 did, saw
        // about none of it.
        let by_cgroup = by_cgroup.expect("the cgroup gave a CPU reading");
        assert!(
            by_cgroup > spun / 2.0,
            "the container read as {by_cgroup}% busy while it used {spun}% of a core"
        );
        let by_pid = by_pid.expect("the launcher is a live process");
        assert!(by_pid < 20.0, "the launcher itself read as {by_pid}% busy");
    }

    /// #2847: a container spinning against a 100m CPU limit runs out of
    /// quota in most CFS periods. The collector stores the cgroup's period
    /// counters, and the throttled one rises between two ticks.
    #[tokio::test]
    #[ignore = "requires rootful runc, a pinned OCI image (local test mirror or registry access), and RELIABURGER_RUNC_TESTS=1; run with make test-linux"]
    async fn runc_a_cpu_limited_container_counts_throttled_periods() {
        use crate::mayo::collector::{
            CPU_PERIODS_METRIC, CPU_THROTTLED_PERIODS_METRIC, CPU_THROTTLED_SECONDS_METRIC,
            CollectedMetric, InstanceProcess, SystemCollector,
        };
        use crate::mayo::job_metrics::CgroupCpu;

        assert!(runc_tests_enabled(), "set RELIABURGER_RUNC_TESTS=1");
        assert!(nix::unistd::geteuid().is_root(), "rootful runc needs root");
        let tmp = tempfile::tempdir().unwrap();
        let id = InstanceId("default__throttled-0".to_string());
        remove_test_network(&id);
        let _network_cleanup = TestNetworkCleanup(vec![id.clone()]);
        let (grill, mut spec) = image_app(
            tmp.path(),
            &id,
            &format!(
                "image = \"{ALPINE_IMAGE}\"\ncpu = \"50m-100m\"\n\
                 command = [\"/bin/sh\", \"-c\", \"while :; do :; done\"]\n"
            ),
        );
        spec.linux.cgroups_path = Some(format!("/reliaburger-test/{}", id.0));
        let cgroup = PathBuf::from(format!("/sys/fs/cgroup/reliaburger-test/{}", id.0));
        grill.create(&id, &spec).await.unwrap();
        grill.start(&id).await.unwrap();
        let pid = grill
            .pid(&id)
            .await
            .unwrap()
            .expect("a running container has a pid");

        let collector = SystemCollector::new();
        let mut cgroups = CgroupCpu::default();
        let instance = InstanceProcess {
            pid: Some(pid),
            namespace: "default",
            app: "throttled",
            instance: &id.0,
            cgroup: Some(cgroup.as_path()),
        };
        let value = |metrics: &[CollectedMetric], name: &str| {
            metrics
                .iter()
                .find(|m| m.key.name.as_str() == name)
                .map(|m| m.value)
        };
        let first = collector.collect_instance_metrics(&[instance], "node-a", &mut cgroups);
        tokio::time::sleep(Duration::from_secs(2)).await;
        let second = collector.collect_instance_metrics(&[instance], "node-a", &mut cgroups);
        let cpu_stat = std::fs::read_to_string(cgroup.join("cpu.stat")).unwrap_or_default();

        grill.kill(&id).await.unwrap();
        let _ = std::fs::remove_dir("/sys/fs/cgroup/reliaburger-test");

        eprintln!("cpu.stat after two seconds:\n{cpu_stat}");
        let periods = |metrics: &[CollectedMetric]| {
            value(metrics, CPU_PERIODS_METRIC).expect("the cgroup has the cpu controller")
        };
        let throttled = |metrics: &[CollectedMetric]| {
            value(metrics, CPU_THROTTLED_PERIODS_METRIC).expect("nr_throttled is stored")
        };
        let ran = periods(&second) - periods(&first);
        let throttled_in = throttled(&second) - throttled(&first);
        eprintln!("{throttled_in} of {ran} periods throttled");
        // Two seconds of 100 ms periods is about 20, and a spinner capped at
        // a tenth of a core runs out of quota in nearly all of them.
        assert!(ran >= 10.0, "only {ran} periods in two seconds");
        assert!(
            throttled_in >= ran / 2.0,
            "{throttled_in} of {ran} periods throttled"
        );
        assert!(
            value(&second, CPU_THROTTLED_SECONDS_METRIC).unwrap()
                > value(&first, CPU_THROTTLED_SECONDS_METRIC).unwrap(),
            "throttled time didn't grow"
        );
    }

    /// #2420: renaming the host doesn't strand its containers. A runtime
    /// built after the rename, over the same directories, still stops the
    /// container the first one started.
    #[tokio::test]
    #[ignore = "requires rootful runc, a pinned OCI image (local test mirror or registry access), and RELIABURGER_RUNC_TESTS=1; run with make test-linux"]
    async fn runc_a_hostname_change_leaves_live_containers_under_control() {
        assert!(runc_tests_enabled(), "set RELIABURGER_RUNC_TESTS=1");
        assert!(nix::unistd::geteuid().is_root(), "rootful runc needs root");
        let tmp = tempfile::tempdir().unwrap();
        let id = InstanceId("default__renamed-0".to_string());
        remove_test_network(&id);
        let _network_cleanup = TestNetworkCleanup(vec![id.clone()]);
        let runtime = |hostname: &str| {
            RuncGrill::for_hostname(
                tmp.path().join("bundles"),
                pinned_image_store(tmp.path()),
                false,
                tmp.path().join("state"),
                test_owner(),
                hostname,
            )
            .unwrap()
        };
        // The first runtime over these directories picks the subnet.
        let before = runtime("ip-10-0-3-17");
        assert_eq!(before.node_index, netns::node_index_from_id("ip-10-0-3-17"));
        let (_, spec) = image_app(
            tmp.path(),
            &id,
            &format!("image = \"{ALPINE_IMAGE}\"\ncommand = [\"sleep\", \"3621\"]\n"),
        );
        before.create(&id, &spec).await.unwrap();
        before.start(&id).await.unwrap();
        assert_ne!(
            netns::node_index_from_id("ip-10-0-3-17"),
            netns::node_index_from_id("web-node-3")
        );

        // Bun restarts after the rename: the old runtime goes first, as the
        // old process would.
        let pinned = before.node_index;
        drop(before);
        let after = runtime("web-node-3");
        let killed = after.kill(&id).await;
        if killed.is_err() {
            let _ = runtime("ip-10-0-3-17").kill(&id).await;
        }
        killed.unwrap();
        assert_eq!(after.state(&id).await.unwrap(), ContainerState::Stopped);
        assert_eq!(after.node_index, pinned);
    }

    /// #2392: `runc exec` goes through the same exec helper as a host
    /// command, so a container's chatty command is cut at 1 MiB too.
    #[tokio::test]
    #[ignore = "requires rootful runc, a pinned OCI image (local test mirror or registry access), and RELIABURGER_RUNC_TESTS=1; run with make test-linux"]
    async fn runc_exec_output_past_the_limit_is_cut_and_the_first_mebibyte_returned() {
        assert!(runc_tests_enabled(), "set RELIABURGER_RUNC_TESTS=1");
        assert!(nix::unistd::geteuid().is_root(), "rootful runc needs root");
        let tmp = tempfile::tempdir().unwrap();
        let id = InstanceId("default__chatty-0".to_string());
        remove_test_network(&id);
        let _network_cleanup = TestNetworkCleanup(vec![id.clone()]);
        let (grill, spec) = image_app(
            tmp.path(),
            &id,
            &format!("image = \"{ALPINE_IMAGE}\"\ncommand = [\"sleep\", \"3620\"]\n"),
        );
        grill.create(&id, &spec).await.unwrap();
        grill.start(&id).await.unwrap();
        let result = grill
            .exec(
                &id,
                &[
                    "/bin/sh".to_string(),
                    "-c".to_string(),
                    "yes a | head -c 4194304".to_string(),
                ],
            )
            .await;
        grill.kill(&id).await.unwrap();

        let result = result.unwrap();
        assert_eq!(result.exit_code, 0);
        let marker = crate::grill::process_owner::exec::CUT_MARKER;
        let limit = crate::grill::process_owner::exec::OUTPUT_LIMIT as usize;
        assert!(result.output.ends_with(marker), "not cut");
        assert!(result.output.len() <= limit + 1 + marker.len());
        assert!(result.output.starts_with("a\na\n"));
    }

    /// An exec health check of `command` with a `timeout`, as `[health]`
    /// with `protocol = "exec"` resolves to.
    fn exec_check(
        command: &[&str],
        timeout: std::time::Duration,
    ) -> crate::bun::health::HealthCheckConfig {
        crate::bun::health::HealthCheckConfig {
            kind: crate::bun::health::ProbeKind::Exec {
                command: command.iter().map(|word| word.to_string()).collect(),
            },
            interval: std::time::Duration::from_secs(10),
            timeout,
            threshold_unhealthy: 3,
            threshold_healthy: 1,
            initial_delay: std::time::Duration::ZERO,
            startup_timeout: std::time::Duration::from_secs(300),
            restart_after: Some(std::time::Duration::from_secs(60)),
        }
    }

    /// Run `config` once against `id` through `grill`.
    async fn exec_probe(
        grill: &RuncGrill,
        id: &InstanceId,
        config: &crate::bun::health::HealthCheckConfig,
    ) -> crate::bun::probe::ProbeReport {
        let slots = crate::bun::probe::ExecSlots::new(1, 1);
        let target = crate::bun::probe::ProbeTarget {
            grill,
            instance: id,
            host: "127.0.0.1",
            exec_slots: &slots,
            slot_patience: std::time::Duration::from_secs(60),
        };
        crate::bun::probe::probe_instance(config, &target)
            .await
            .unwrap()
    }

    /// #634: `redis-cli ping` as an exec health check passes while the
    /// server answers and fails once it has gone, with what redis-cli said.
    #[tokio::test]
    #[ignore = "requires rootful runc, a pinned OCI image (local test mirror or registry access), and RELIABURGER_RUNC_TESTS=1; run with make test-linux"]
    async fn runc_an_exec_health_check_follows_the_redis_server() {
        assert!(runc_tests_enabled(), "set RELIABURGER_RUNC_TESTS=1");
        assert!(nix::unistd::geteuid().is_root(), "rootful runc needs root");
        let tmp = tempfile::tempdir().unwrap();
        let id = InstanceId("default__redis-probe-0".to_string());
        remove_test_network(&id);
        let _network_cleanup = TestNetworkCleanup(vec![id.clone()]);
        // The server runs beside a sleep, so shutting it down leaves the
        // container running and the check able to fail.
        let (grill, spec) = image_app(
            tmp.path(),
            &id,
            &format!(
                "image = \"{REDIS_IMAGE}\"\n\
                 command = [\"/bin/sh\", \"-c\", \"redis-server --save '' --appendonly no & exec sleep 3635\"]\n"
            ),
        );
        grill.create(&id, &spec).await.unwrap();
        grill.start(&id).await.unwrap();
        let ping = exec_check(&["redis-cli", "ping"], std::time::Duration::from_secs(5));
        let mut passed = None;
        for _ in 0..50 {
            let report = exec_probe(&grill, &id, &ping).await;
            if report.status == crate::bun::health::HealthStatus::Healthy {
                passed = Some(report);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
        let shutdown = grill
            .exec(
                &id,
                &["redis-cli".into(), "shutdown".into(), "nosave".into()],
            )
            .await;
        let mut failed = None;
        for _ in 0..50 {
            let report = exec_probe(&grill, &id, &ping).await;
            if report.status != crate::bun::health::HealthStatus::Healthy {
                failed = Some(report);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
        grill.kill(&id).await.unwrap();

        let passed = passed.expect("redis-cli ping never passed");
        assert_eq!(passed.output.as_deref(), Some("exited 0: PONG"));
        shutdown.unwrap();
        let failed = failed.expect("redis-cli ping still passed after the server shut down");
        assert_eq!(failed.status, crate::bun::health::HealthStatus::Unhealthy);
        assert!(
            failed
                .output
                .as_deref()
                .is_some_and(|said| said.starts_with("exited 1")),
            "{failed:?}"
        );
    }

    /// #634: an exec health check that hangs inside a container fails at
    /// its timeout, and the hung command is killed in the container too:
    /// `runc exec` runs it in a session of its own, which the exec helper's
    /// cancellation reaches (#710), so no probe process is left behind.
    #[tokio::test]
    #[ignore = "requires rootful runc, a pinned OCI image (local test mirror or registry access), and RELIABURGER_RUNC_TESTS=1; run with make test-linux"]
    async fn runc_a_hanging_exec_health_check_leaves_no_process_in_the_container() {
        assert!(runc_tests_enabled(), "set RELIABURGER_RUNC_TESTS=1");
        assert!(nix::unistd::geteuid().is_root(), "rootful runc needs root");
        let tmp = tempfile::tempdir().unwrap();
        let id = InstanceId("default__hung-probe-0".to_string());
        remove_test_network(&id);
        let _network_cleanup = TestNetworkCleanup(vec![id.clone()]);
        let (grill, spec) = image_app(
            tmp.path(),
            &id,
            &format!("image = \"{ALPINE_IMAGE}\"\ncommand = [\"sleep\", \"3636\"]\n"),
        );
        grill.create(&id, &spec).await.unwrap();
        grill.start(&id).await.unwrap();
        // A marker no other process on the host has in its command line.
        let hang = exec_check(&["sleep", "3637"], std::time::Duration::from_secs(1));
        let report = exec_probe(&grill, &id, &hang).await;
        let probe_alive = || {
            std::fs::read_dir("/proc")
                .unwrap()
                .filter_map(Result::ok)
                .filter_map(|entry| std::fs::read(entry.path().join("cmdline")).ok())
                .any(|cmdline| cmdline == b"sleep\x003637\x00")
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut alive = probe_alive();
        while alive && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            alive = probe_alive();
        }
        grill.kill(&id).await.unwrap();

        assert_eq!(report.status, crate::bun::health::HealthStatus::Timeout);
        assert!(!alive, "the hung probe's `sleep 3637` outlived its timeout");
    }

    /// #2412: a set-uid file a container writes, and the unpacked image it
    /// runs from, are out of reach of an unprivileged local user, while the
    /// container itself still starts from both a writable and a read-only
    /// root.
    #[tokio::test]
    #[ignore = "requires rootful runc, overlayfs, setpriv, a pinned OCI image (local test mirror or registry access), and RELIABURGER_RUNC_TESTS=1; run with make test-linux"]
    async fn runc_a_local_user_cannot_reach_a_containers_set_id_files() {
        use std::os::unix::fs::PermissionsExt;
        assert!(runc_tests_enabled(), "set RELIABURGER_RUNC_TESTS=1");
        assert!(nix::unistd::geteuid().is_root(), "rootful runc needs root");
        let tmp = tempfile::tempdir().unwrap();
        // Like /var/lib/reliaburger: any user may pass through the top.
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let writable = InstanceId("default__setid-0".to_string());
        let read_only = InstanceId("default__setid-ro-0".to_string());
        for id in [&writable, &read_only] {
            remove_test_network(id);
        }
        let _network_cleanup = TestNetworkCleanup(vec![writable.clone(), read_only.clone()]);
        let (grill, spec) = image_app(
            tmp.path(),
            &writable,
            &format!(
                "image = \"{ALPINE_IMAGE}\"\n\
                 command = [\"/bin/sh\", \"-c\", \"cp /bin/busybox /pwn && chmod 4755 /pwn && sleep 3611\"]\n"
            ),
        );
        grill.create(&writable, &spec).await.unwrap();
        grill.start(&writable).await.unwrap();
        let (_, mut read_only_spec) = image_app(
            tmp.path(),
            &read_only,
            &format!("image = \"{ALPINE_IMAGE}\"\ncommand = [\"sleep\", \"3612\"]\n"),
        );
        read_only_spec.root.readonly = true;
        grill.create(&read_only, &read_only_spec).await.unwrap();
        grill.start(&read_only).await.unwrap();

        let planted = tmp
            .path()
            .join("bundles")
            .join(&writable.0)
            .join("rootfs-upper/pwn");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !planted.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "the container never wrote /pwn"
            );
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        let mode = std::fs::metadata(&planted).unwrap().permissions().mode();
        let as_nobody = |path: &std::path::Path| {
            std::process::Command::new("setpriv")
                .args([
                    "--reuid",
                    "65534",
                    "--regid",
                    "65534",
                    "--clear-groups",
                    "stat",
                ])
                .arg(path)
                .output()
                .unwrap()
        };
        let upper = as_nobody(&planted);
        // Something inside the store: reaching it needs search permission
        // on `rootfs`, which stat of `rootfs` itself doesn't.
        let unpacked = std::fs::read_dir(tmp.path().join("images/rootfs"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let images = as_nobody(&unpacked);
        let writable_state = grill.state(&writable).await.ok();
        let read_only_state = grill.state(&read_only).await.ok();
        for id in [&writable, &read_only] {
            grill.kill(id).await.unwrap();
        }

        assert_eq!(
            mode & 0o4000,
            0o4000,
            "the container's file is set-uid: {mode:o}"
        );
        for (what, output) in [("the writable layer", &upper), ("the image store", &images)] {
            let said = String::from_utf8_lossy(&output.stderr);
            assert!(
                !output.status.success(),
                "a local user reached {what}: {said}"
            );
            assert!(said.contains("Permission denied"), "{said}");
        }
        assert_eq!(writable_state, Some(ContainerState::Running));
        assert_eq!(read_only_state, Some(ContainerState::Running));
    }

    /// #1309: an app that names no stop signal is stopped with its image's
    /// `STOPSIGNAL`. nginx's image asks for SIGQUIT, its graceful shutdown,
    /// and nginx logs each signal it gets. An app that names its own signal
    /// still gets that one.
    #[tokio::test]
    #[ignore = "requires rootful runc, a pinned OCI image (local test mirror or registry access), and RELIABURGER_RUNC_TESTS=1; run with make test-linux"]
    async fn runc_stops_an_image_with_its_stopsignal_unless_the_app_names_one() {
        assert!(runc_tests_enabled(), "set RELIABURGER_RUNC_TESTS=1");
        assert!(nix::unistd::geteuid().is_root(), "rootful runc needs root");
        let cases = [
            (
                "default__image-stopsignal-0",
                "",
                "signal 3 (SIGQUIT) received",
            ),
            (
                "default__own-stopsignal-0",
                "stop_signal = \"SIGTERM\"\n",
                "signal 15 (SIGTERM) received",
            ),
        ];
        for (instance, own_signal, received) in cases {
            let tmp = tempfile::tempdir().unwrap();
            let id = InstanceId(instance.to_string());
            remove_test_network(&id);
            let _network_cleanup = TestNetworkCleanup(vec![id.clone()]);
            let (grill, spec) = image_app(
                tmp.path(),
                &id,
                &format!("image = \"{NGINX_IMAGE}\"\n{own_signal}"),
            );

            grill.create(&id, &spec).await.unwrap();
            grill.start(&id).await.unwrap();
            wait_for_log(&grill, &id, "start worker process").await;

            grill.stop(&id).await.unwrap();
            wait_for_log(&grill, &id, received).await;

            grill.kill(&id).await.unwrap();
        }
    }

    /// Z1.1/D1: image root binds port 80 and nginx's workers drop to their
    /// own user, yet no container process is root on the node.
    #[tokio::test]
    #[ignore = "requires rootful runc, a pinned OCI image (local test mirror or registry access), and RELIABURGER_RUNC_TESTS=1; run with make test-linux"]
    async fn runc_image_root_binds_port_80_without_being_host_root() {
        use std::os::unix::fs::MetadataExt;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        assert!(runc_tests_enabled(), "set RELIABURGER_RUNC_TESTS=1");
        assert!(nix::unistd::geteuid().is_root(), "rootful runc needs root");
        let tmp = tempfile::tempdir().unwrap();
        let id = InstanceId("default__image-root-0".to_string());
        remove_test_network(&id);
        let _network_cleanup = TestNetworkCleanup(vec![id.clone()]);
        let (grill, spec) = image_app(tmp.path(), &id, &format!("image = \"{NGINX_IMAGE}\""));

        grill.create(&id, &spec).await.unwrap();
        grill.start(&id).await.unwrap();
        wait_for_log(&grill, &id, "start worker process").await;

        let address = grill.container_ip(&id).await.expect("rootful address");
        let mut stream = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            tokio::net::TcpStream::connect((address, 80)),
        )
        .await
        .unwrap()
        .expect("nginx listens on port 80");
        stream
            .write_all(b"GET / HTTP/1.0\r\nHost: test\r\n\r\n")
            .await
            .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");

        // Find the container's processes by their user namespace, which
        // differs from ours, and check their host uids.
        let own_namespace = std::fs::read_link("/proc/self/ns/user").unwrap();
        let mut container_uids = Vec::new();
        for entry in std::fs::read_dir("/proc").unwrap().flatten() {
            let Ok(namespace) = std::fs::read_link(entry.path().join("ns/user")) else {
                continue;
            };
            let Ok(cmdline) = std::fs::read(entry.path().join("cmdline")) else {
                continue;
            };
            if namespace != own_namespace && cmdline.starts_with(b"nginx") {
                container_uids.push(entry.metadata().unwrap().uid());
            }
        }
        assert!(
            container_uids.len() >= 2,
            "expected an nginx master and worker: {container_uids:?}"
        );
        for uid in container_uids {
            assert!(
                uid >= crate::grill::userns::HOST_ID_BASE,
                "an nginx process runs as host uid {uid}"
            );
        }

        grill.kill(&id).await.unwrap();
    }

    /// Run redis (append-only persistence) over the managed `/data` volume
    /// as instance `id` and wait until it serves.
    async fn start_redis_on_volume(
        tmp: &std::path::Path,
        id: &InstanceId,
        user: &str,
    ) -> RuncGrill {
        let (grill, spec) = image_app(
            tmp,
            id,
            &format!(
                "image = \"{REDIS_IMAGE}\"\nargs = [\"--appendonly\", \"yes\"]\n{user}\n\
                 [[volumes]]\npath = \"/data\"\n"
            ),
        );
        grill.create(id, &spec).await.unwrap();
        grill.start(id).await.unwrap();
        wait_for_log(&grill, id, "Ready to accept connections").await;
        grill
    }

    /// #701: an init container runs its own image with the app's env and
    /// writes the app's managed volume, without taking the volume from the
    /// app's user.
    #[tokio::test]
    #[ignore = "requires rootful runc, a pinned OCI image (local test mirror or registry access), and RELIABURGER_RUNC_TESTS=1; run with make test-linux"]
    async fn runc_init_container_runs_its_own_image_with_app_env() {
        use std::os::unix::fs::MetadataExt;

        assert!(runc_tests_enabled(), "set RELIABURGER_RUNC_TESTS=1");
        assert!(nix::unistd::geteuid().is_root(), "rootful runc needs root");
        let tmp = tempfile::tempdir().unwrap();
        let app_id = InstanceId("default__init-image-0".to_string());
        let init_id = InstanceId("default__init-image-0__init-0".to_string());
        for id in [&app_id, &init_id] {
            remove_test_network(id);
        }
        let _network_cleanup = TestNetworkCleanup(vec![app_id.clone(), init_id.clone()]);
        let volume = crate::grill::volume::VolumeManager::new(tmp.path().join("volumes"))
            .create_managed_volume("default", "init-image", std::path::Path::new("/data"), None)
            .unwrap();

        // Bun creates the app first, which hands the volume to its user.
        let (grill, app) = image_app(
            tmp.path(),
            &app_id,
            &format!(
                "image = \"{REDIS_IMAGE}\"\nrun_as_user = 999\nrun_as_group = 999\n\
                 env = {{ GREETING = \"hello\" }}\n[[volumes]]\npath = \"/data\"\n"
            ),
        );
        grill.create(&app_id, &app).await.unwrap();
        let init = crate::grill::oci::generate_init_oci_spec(
            &crate::config::app::InitContainerSpec {
                image: Some(ALPINE_IMAGE.to_string()),
                command: vec![
                    "/bin/sh".to_string(),
                    "-c".to_string(),
                    "echo \"$GREETING|$FRONTEND_ADDR|$(. /etc/os-release; echo $ID)\" > /data/marker"
                        .to_string(),
                ],
                // #1498: its own env, on top of the app's.
                env: std::collections::BTreeMap::from([(
                    "FRONTEND_ADDR".to_string(),
                    crate::config::types::EnvValue::Plain("frontend:80".to_string()),
                )]),
            },
            &app,
        );
        grill.create(&init_id, &init).await.unwrap();
        grill.start(&init_id).await.unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while grill.state(&init_id).await.unwrap() != ContainerState::Stopped {
            assert!(
                std::time::Instant::now() < deadline,
                "the init container never finished"
            );
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        let exit = grill.exit_code(&init_id).await.unwrap();
        let logs = grill.logs(&init_id).await.unwrap_or_default();
        grill.kill(&init_id).await.unwrap();
        grill.kill(&app_id).await.unwrap();

        assert_eq!(exit, Some(0), "init failed: {logs}");
        assert_eq!(
            std::fs::read_to_string(volume.join("marker")).unwrap(),
            "hello|frontend:80|alpine\n",
            "the init ran in its own image (alpine) with the app's env and its own"
        );
        let redis_host_uid = crate::grill::userns::host_id(999).unwrap();
        assert_eq!(
            std::fs::metadata(&volume).unwrap().uid(),
            redis_host_uid,
            "the volume still belongs to the app's user"
        );
    }

    /// #1120: a sidecar joins its app's network namespace, so it reaches the
    /// app on `localhost`, and it gets no address of its own.
    #[tokio::test]
    #[ignore = "requires rootful runc, a pinned OCI image (local test mirror or registry access), and RELIABURGER_RUNC_TESTS=1; run with make test-linux"]
    async fn runc_sidecar_reaches_its_app_on_localhost() {
        assert!(runc_tests_enabled(), "set RELIABURGER_RUNC_TESTS=1");
        assert!(nix::unistd::geteuid().is_root(), "rootful runc needs root");
        let tmp = tempfile::tempdir().unwrap();
        let app_id = InstanceId("default__sidecar-redis-0".to_string());
        let sidecar_id = crate::grill::oci::sidecar_instance_id(&app_id, "probe");
        for id in [&app_id, &sidecar_id] {
            remove_test_network(id);
        }
        let _network_cleanup = TestNetworkCleanup(vec![app_id.clone(), sidecar_id.clone()]);
        let app_toml = format!(
            "image = \"{REDIS_IMAGE}\"\n[[sidecar]]\nname = \"probe\"\ncommand = [\"sleep\", \"3600\"]\n"
        );
        let (grill, app) = image_app(tmp.path(), &app_id, &app_toml);
        let config: crate::config::app::AppSpec = toml::from_str(&app_toml).unwrap();
        let sidecar =
            crate::grill::oci::generate_sidecar_oci_spec(&config.sidecar[0], &app, &app_id);

        // Bun's order: the app's create makes the namespace, the sidecar
        // starts in it, then the app starts.
        grill.create(&app_id, &app).await.unwrap();
        grill.create(&sidecar_id, &sidecar).await.unwrap();
        grill.start(&sidecar_id).await.unwrap();
        grill.start(&app_id).await.unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let answer = loop {
            let answer = redis_cli(&grill, &sidecar_id, &["-h", "127.0.0.1", "ping"]).await;
            if answer == "PONG" || std::time::Instant::now() >= deadline {
                break answer;
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        };
        let sidecar_ip = grill.container_ip(&sidecar_id).await;
        let app_ip = grill.container_ip(&app_id).await;
        grill.kill(&app_id).await.unwrap();
        grill.kill(&sidecar_id).await.unwrap();

        assert_eq!(
            answer, "PONG",
            "the sidecar couldn't reach its app on localhost"
        );
        assert!(app_ip.is_some(), "the app has its address");
        assert_eq!(sidecar_ip, None, "a sidecar reserves no address of its own");
    }

    /// #1315: on runc the network namespace and its interface belong to
    /// the app's instance. A sidecar still running when the app exits keeps
    /// them until it has exited too, so it isn't cut off for its own grace;
    /// asking for the app once the sidecar is gone releases them.
    #[tokio::test]
    #[ignore = "requires rootful runc, a pinned OCI image (local test mirror or registry access), and RELIABURGER_RUNC_TESTS=1; run with make test-linux"]
    async fn runc_sidecar_keeps_its_apps_network_until_it_exits() {
        assert!(runc_tests_enabled(), "set RELIABURGER_RUNC_TESTS=1");
        assert!(nix::unistd::geteuid().is_root(), "rootful runc needs root");
        let tmp = tempfile::tempdir().unwrap();
        let app_id = InstanceId("default__sidecar-netkeep-0".to_string());
        let sidecar_id = crate::grill::oci::sidecar_instance_id(&app_id, "shipper");
        for id in [&app_id, &sidecar_id] {
            remove_test_network(id);
        }
        let _network_cleanup = TestNetworkCleanup(vec![app_id.clone(), sidecar_id.clone()]);
        let app_toml = format!(
            "image = \"{REDIS_IMAGE}\"\n[[sidecar]]\nname = \"shipper\"\ncommand = [\"sleep\", \"3600\"]\n"
        );
        let (grill, app) = image_app(tmp.path(), &app_id, &app_toml);
        let config: crate::config::app::AppSpec = toml::from_str(&app_toml).unwrap();
        let sidecar =
            crate::grill::oci::generate_sidecar_oci_spec(&config.sidecar[0], &app, &app_id);
        grill.create(&app_id, &app).await.unwrap();
        grill.create(&sidecar_id, &sidecar).await.unwrap();
        grill.start(&sidecar_id).await.unwrap();
        grill.start(&app_id).await.unwrap();

        // The app goes first, as a stop or a crash takes it.
        grill.kill(&app_id).await.unwrap();
        let app_state = grill.state(&app_id).await.unwrap();
        let interfaces = grill
            .exec(
                &sidecar_id,
                &["cat".to_string(), "/proc/net/dev".to_string()],
            )
            .await
            .unwrap()
            .output;
        let namespace_kept = netns::namespace_path(&app_id).exists();
        let veth_kept = std::path::Path::new("/sys/class/net")
            .join(netns::host_veth_name(&app_id))
            .exists();

        // Then its sidecar; asking for the app again releases its network.
        grill.kill(&sidecar_id).await.unwrap();
        grill.kill(&app_id).await.unwrap();
        let namespace_released = !netns::namespace_path(&app_id).exists();
        let veth_released = !std::path::Path::new("/sys/class/net")
            .join(netns::host_veth_name(&app_id))
            .exists();

        assert_eq!(app_state, ContainerState::Stopped, "the app has exited");
        assert!(
            interfaces.contains("eth0"),
            "the sidecar lost its app's interface when the app exited: {interfaces}"
        );
        assert!(
            namespace_kept && veth_kept,
            "the app's network went before its sidecar"
        );
        assert!(
            namespace_released && veth_released,
            "the app's network outlived its sidecar"
        );
    }

    /// The host pid of the process with this command line that runs in a
    /// user namespace other than the test's own: a container's.
    fn container_process(cmdline: &[u8]) -> String {
        let own_namespace = std::fs::read_link("/proc/self/ns/user").unwrap();
        std::fs::read_dir("/proc")
            .unwrap()
            .flatten()
            .find(|entry| {
                std::fs::read(entry.path().join("cmdline")).ok().as_deref() == Some(cmdline)
                    && std::fs::read_link(entry.path().join("ns/user"))
                        .is_ok_and(|namespace| namespace != own_namespace)
            })
            .expect("the container's process")
            .file_name()
            .to_string_lossy()
            .into_owned()
    }

    /// #1427: why the network capabilities and the `m` device permission
    /// are refused at parse time. The container's network namespace belongs
    /// to the node's user namespace. A process that joins the container's
    /// user namespace from the host holds every capability there,
    /// `CAP_NET_ADMIN` included, and still can't change that network. And
    /// only the initial user namespace may make device nodes, so `mknod`
    /// fails inside the container, though its default set has `CAP_MKNOD`
    /// and runc's device cgroup allows it. If either starts working, the
    /// refusal can go.
    #[tokio::test]
    #[ignore = "requires rootful runc, a pinned OCI image (local test mirror or registry access), and RELIABURGER_RUNC_TESTS=1; run with make test-linux"]
    async fn runc_a_container_cannot_use_a_network_capability_or_make_device_nodes() {
        assert!(runc_tests_enabled(), "set RELIABURGER_RUNC_TESTS=1");
        assert!(nix::unistd::geteuid().is_root(), "rootful runc needs root");
        let tmp = tempfile::tempdir().unwrap();
        let id = InstanceId("default__net-admin-0".to_string());
        remove_test_network(&id);
        let _network_cleanup = TestNetworkCleanup(vec![id.clone()]);
        let (grill, spec) = image_app(
            tmp.path(),
            &id,
            // An odd duration, to find this container's process on the host.
            &format!("image = \"{ALPINE_IMAGE}\"\ncommand = [\"sleep\", \"3607\"]\n"),
        );
        grill.create(&id, &spec).await.unwrap();
        grill.start(&id).await.unwrap();
        let target = container_process(b"sleep\x003607\x00");
        // Every capability in the container's user namespace: setns into a
        // user namespace grants the full set there.
        let network = tokio::process::Command::new("nsenter")
            .args(["--target", &target, "--user", "--net", "--"])
            .args(["ip", "link", "set", "dev", "lo", "mtu", "1400"])
            .output()
            .await
            .unwrap();
        let run = |command: &[&str]| {
            let argv: Vec<String> = command.iter().map(|part| part.to_string()).collect();
            let grill = &grill;
            let id = &id;
            async move { grill.exec(id, &argv).await.unwrap() }
        };
        let mknod = run(&["mknod", "/tmp/rb-null", "c", "1", "3"]).await;
        // The same container can change what its own namespaces own.
        let own = run(&["chown", "65534", "/tmp"]).await;
        grill.kill(&id).await.unwrap();

        let said = String::from_utf8_lossy(&network.stderr);
        assert!(!network.status.success(), "CAP_NET_ADMIN worked: {said}");
        assert!(said.contains("not permitted"), "{said}");
        assert_ne!(mknod.exit_code, 0, "mknod worked: {}", mknod.output);
        assert_eq!(own.exit_code, 0, "{}", own.output);
    }

    /// #3274: a managed volume is mounted `nosuid,nodev`. Whatever lands
    /// in it (written by the app, restored from an archive, carried by a
    /// move) can't raise the app's privilege: a setuid-root binary runs as
    /// the app's own user, and a device node, even one the device cgroup
    /// allows, can't be opened.
    #[tokio::test]
    #[ignore = "requires rootful runc, a pinned OCI image (local test mirror or registry access), and RELIABURGER_RUNC_TESTS=1; run with make test-linux"]
    async fn runc_a_setuid_binary_or_device_node_in_a_managed_volume_gives_nothing() {
        use std::os::unix::fs::PermissionsExt;

        assert!(runc_tests_enabled(), "set RELIABURGER_RUNC_TESTS=1");
        assert!(nix::unistd::geteuid().is_root(), "rootful runc needs root");
        let tmp = tempfile::tempdir().unwrap();
        let id = InstanceId("default__nosuid-0".to_string());
        remove_test_network(&id);
        let _network_cleanup = TestNetworkCleanup(vec![id.clone()]);
        let volume = crate::grill::volume::VolumeManager::new(tmp.path().join("volumes"))
            .create_managed_volume("default", "nosuid", std::path::Path::new("/data"), None)
            .unwrap();
        // Debian's `id` reports the effective uid; Alpine's is BusyBox,
        // which drops a setuid euid itself and would prove nothing.
        let (grill, spec) = image_app(
            tmp.path(),
            &id,
            &format!(
                "image = \"{REDIS_IMAGE}\"\nrun_as_user = 999\nrun_as_group = 999\n\
                 command = [\"sleep\", \"3613\"]\n[[volumes]]\npath = \"/data\"\n"
            ),
        );
        grill.create(&id, &spec).await.unwrap();
        grill.start(&id).await.unwrap();
        let target = container_process(b"sleep\x003613\x00");

        // What an archive or a moved copy could carry: `id`, setuid to the
        // container's root, and a world-writable /dev/null (1:3), which
        // runc's device cgroup allows.
        let planted = volume.join("id");
        std::fs::copy(format!("/proc/{target}/root/usr/bin/id"), &planted).unwrap();
        let root = crate::grill::userns::HOST_ID_BASE;
        std::os::unix::fs::chown(&planted, Some(root), Some(root)).unwrap();
        std::fs::set_permissions(&planted, std::fs::Permissions::from_mode(0o4755)).unwrap();
        let device = volume.join("null");
        nix::sys::stat::mknod(
            &device,
            nix::sys::stat::SFlag::S_IFCHR,
            nix::sys::stat::Mode::from_bits_truncate(0o666),
            nix::sys::stat::makedev(1, 3),
        )
        .unwrap();
        std::fs::set_permissions(&device, std::fs::Permissions::from_mode(0o666)).unwrap();

        let run = |command: &[&str]| {
            let argv: Vec<String> = command.iter().map(|part| part.to_string()).collect();
            let grill = &grill;
            let id = &id;
            async move { grill.exec(id, &argv).await.unwrap() }
        };
        let euid = run(&["/data/id", "-u"]).await;
        let opened = run(&["sh", "-c", "echo burger > /data/null && echo opened"]).await;
        let control = run(&["sh", "-c", "echo burger > /dev/null && echo opened"]).await;
        let mounted = run(&["grep", " /data ", "/proc/self/mounts"]).await;
        grill.kill(&id).await.unwrap();

        assert_eq!(euid.exit_code, 0, "{}", euid.output);
        assert_eq!(euid.output.trim(), "999", "the setuid bit took effect");
        assert_ne!(
            opened.exit_code, 0,
            "the device opened: {}; /data is {}",
            opened.output, mounted.output
        );
        assert!(
            opened.output.contains("denied"),
            "refused by nodev, not something else: {}",
            opened.output
        );
        assert_eq!(control.output.trim(), "opened", "{}", control.output);
    }

    /// #3336: a host-path volume is mounted `nosuid,nodev` too, so a
    /// setuid binary or a device node in the operator's directory gives the
    /// app nothing. `holds_devices = true` keeps both flags off for a directory
    /// that really holds devices: there the device opens. (A setuid binary
    /// still runs as the app's user, because of `noNewPrivileges`.) A
    /// host-path config file is always `nosuid,nodev`: a device node swapped
    /// in for it can't be opened, whatever its volume says.
    #[tokio::test]
    #[ignore = "requires rootful runc, a pinned OCI image (local test mirror or registry access), and RELIABURGER_RUNC_TESTS=1; run with make test-linux"]
    async fn runc_a_host_path_volume_is_nosuid_and_nodev_unless_it_holds_devices() {
        use std::os::unix::fs::PermissionsExt;

        assert!(runc_tests_enabled(), "set RELIABURGER_RUNC_TESTS=1");
        assert!(nix::unistd::geteuid().is_root(), "rootful runc needs root");
        for (ordinal, holds_devices) in [(0, false), (1, true)] {
            let tmp = tempfile::tempdir().unwrap();
            // /tmp may be a nodev tmpfs, whose flags a container's mount
            // namespace can't clear; /var/tmp sits on the root filesystem.
            let host = tempfile::tempdir_in("/var/tmp").unwrap();
            std::fs::set_permissions(host.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
            let world_writable_null = |path: &std::path::Path| {
                nix::sys::stat::mknod(
                    path,
                    nix::sys::stat::SFlag::S_IFCHR,
                    nix::sys::stat::Mode::from_bits_truncate(0o666),
                    nix::sys::stat::makedev(1, 3),
                )
                .unwrap();
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o666)).unwrap();
            };
            // A config file's source must exist before the container is
            // built; the volume's contents are planted once it runs.
            let config_files = tempfile::tempdir_in("/var/tmp").unwrap();
            std::fs::set_permissions(config_files.path(), std::fs::Permissions::from_mode(0o755))
                .unwrap();
            let config_source = config_files.path().join("burger.conf");
            world_writable_null(&config_source);
            let id = InstanceId(format!("default__hostpath-{ordinal}"));
            remove_test_network(&id);
            let _network_cleanup = TestNetworkCleanup(vec![id.clone()]);
            // Debian's `id` reports the effective uid; see the managed test.
            let (grill, spec) = image_app(
                tmp.path(),
                &id,
                &format!(
                    "image = \"{REDIS_IMAGE}\"\nrun_as_user = 999\nrun_as_group = 999\n\
                     command = [\"sleep\", \"361{ordinal}\"]\n[[volumes]]\npath = \"/data\"\n\
                     source = {:?}\nholds_devices = {holds_devices}\n\
                     [[config_file]]\npath = \"/etc/burger.conf\"\nsource = {:?}\n",
                    host.path().to_str().unwrap(),
                    config_source.to_str().unwrap()
                ),
            );
            grill.create(&id, &spec).await.unwrap();
            grill.start(&id).await.unwrap();
            let target = container_process(format!("sleep\x00361{ordinal}\x00").as_bytes());

            let planted = host.path().join("id");
            std::fs::copy(format!("/proc/{target}/root/usr/bin/id"), &planted).unwrap();
            let root = crate::grill::userns::HOST_ID_BASE;
            std::os::unix::fs::chown(&planted, Some(root), Some(root)).unwrap();
            std::fs::set_permissions(&planted, std::fs::Permissions::from_mode(0o4755)).unwrap();
            world_writable_null(&host.path().join("null"));

            let run = |command: &[&str]| {
                let argv: Vec<String> = command.iter().map(|part| part.to_string()).collect();
                let grill = &grill;
                let id = &id;
                async move { grill.exec(id, &argv).await.unwrap() }
            };
            let euid = run(&["/data/id", "-u"]).await;
            let opened = run(&["sh", "-c", "echo burger > /data/null && echo opened"]).await;
            let mounted = run(&["grep", " /data ", "/proc/self/mounts"]).await;
            let config = run(&["sh", "-c", "cat /etc/burger.conf && echo opened"]).await;
            let config_mounted = run(&["grep", " /etc/burger.conf ", "/proc/self/mounts"]).await;
            grill.kill(&id).await.unwrap();

            assert_ne!(
                config.exit_code, 0,
                "the config file's device opened: {}; it's mounted {}",
                config.output, config_mounted.output
            );
            assert!(
                config.output.contains("denied"),
                "refused by nodev, not something else: {}",
                config.output
            );

            assert_eq!(euid.exit_code, 0, "{}", euid.output);
            assert_eq!(euid.output.trim(), "999", "the setuid bit took effect");
            let flags: Vec<&str> = mounted
                .output
                .split_whitespace()
                .nth(3)
                .unwrap_or_else(|| panic!("no /data mount: {}", mounted.output))
                .split(',')
                .collect();
            if holds_devices {
                assert_eq!(opened.output.trim(), "opened", "{}", opened.output);
                assert!(
                    !flags.contains(&"nodev") && !flags.contains(&"nosuid"),
                    "{}",
                    mounted.output
                );
            } else {
                assert_ne!(
                    opened.exit_code, 0,
                    "the device opened: {}; /data is {}",
                    opened.output, mounted.output
                );
                assert!(
                    opened.output.contains("denied"),
                    "refused by nodev, not something else: {}",
                    opened.output
                );
                assert!(
                    flags.contains(&"nodev") && flags.contains(&"nosuid"),
                    "{}",
                    mounted.output
                );
            }
        }
    }

    /// The capabilities a container can't use whatever it holds: the kernel
    /// checks each against the node's own user namespace (#1474). On the
    /// host, as root, each probe's operation works; inside the container's
    /// user namespace, with every capability there, it's refused.
    /// `CAP_MAC_OVERRIDE` has no probe: only Smack checks it, against the
    /// initial user namespace, and the test hosts run AppArmor.
    const CAPABILITIES_CHECKED_AGAINST_THE_NODE: [&str; 21] = [
        "CAP_AUDIT_CONTROL",
        "CAP_AUDIT_READ",
        "CAP_AUDIT_WRITE",
        "CAP_BLOCK_SUSPEND",
        "CAP_BPF",
        "CAP_DAC_READ_SEARCH",
        "CAP_IPC_LOCK",
        "CAP_LEASE",
        "CAP_LINUX_IMMUTABLE",
        "CAP_MAC_ADMIN",
        "CAP_MKNOD",
        "CAP_PERFMON",
        "CAP_SYSLOG",
        "CAP_SYS_MODULE",
        "CAP_SYS_NICE",
        "CAP_SYS_PACCT",
        "CAP_SYS_RAWIO",
        "CAP_SYS_RESOURCE",
        "CAP_SYS_TIME",
        "CAP_SYS_TTY_CONFIG",
        "CAP_WAKE_ALARM",
    ];

    /// The capabilities outside Docker's default set that work on what the
    /// container's own namespaces own: its pid namespace (checkpoint and
    /// restore, reboot, ptrace), its IPC namespace and its UTS namespace.
    const CAPABILITIES_CHECKED_AGAINST_THE_CONTAINER: [&str; 5] = [
        "CAP_CHECKPOINT_RESTORE",
        "CAP_IPC_OWNER",
        "CAP_SYS_ADMIN",
        "CAP_SYS_BOOT",
        "CAP_SYS_PTRACE",
    ];

    /// Run `tests/fixtures/capability_probe.py` for one capability: as root
    /// on the host when `container` is `None`, or else in the container's
    /// user, pid, IPC, UTS and network namespaces.
    async fn capability_probe(
        directory: &std::path::Path,
        container: Option<&str>,
        capability: &str,
        drop: bool,
    ) -> String {
        let mut command = match container {
            Some(target) => {
                let mut nsenter = tokio::process::Command::new("nsenter");
                nsenter.args(["--target", target, "--user", "--pid", "--ipc", "--uts"]);
                nsenter.args(["--net", "--", "python3"]);
                nsenter
            }
            None => tokio::process::Command::new("python3"),
        };
        command
            .arg(directory.join("probe.py"))
            .arg(capability)
            .arg("--file")
            .arg(directory.join("file"))
            .arg("--dir")
            .arg(directory);
        if drop {
            command.arg("--drop");
        }
        let output = command.output().await.unwrap();
        assert!(
            output.status.success(),
            "{capability} probe crashed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    /// #1474: which capability knobs do anything. A container runs in its
    /// own user namespace, and the kernel checks each capability against
    /// some user namespace: the one owning the object for most, the
    /// initial one for the rest. Joining the container's user namespace
    /// from the host grants every capability in it, the most any knob
    /// could, so a probe refused there can never work, and the parser
    /// refuses that capability. The ones that work are probed there with
    /// and without the capability, and granted through the knob to show it
    /// reaches the container.
    #[tokio::test]
    #[ignore = "requires rootful runc, a pinned OCI image (local test mirror or registry access), python3, and RELIABURGER_RUNC_TESTS=1; run with make test-linux"]
    async fn runc_capability_knobs_work_only_where_the_container_owns_the_check() {
        use std::os::unix::fs::PermissionsExt;

        assert!(runc_tests_enabled(), "set RELIABURGER_RUNC_TESTS=1");
        assert!(nix::unistd::geteuid().is_root(), "rootful runc needs root");
        let tmp = tempfile::tempdir().unwrap();
        // Container root (host uid HOST_ID_BASE) runs the probe from here.
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let probes = tmp.path().join("probe");
        std::fs::create_dir(&probes).unwrap();
        std::fs::set_permissions(&probes, std::fs::Permissions::from_mode(0o755)).unwrap();
        let base = crate::grill::userns::HOST_ID_BASE;
        std::os::unix::fs::chown(&probes, Some(base), Some(base)).unwrap();
        std::fs::write(
            probes.join("probe.py"),
            include_str!("../../tests/fixtures/capability_probe.py"),
        )
        .unwrap();
        // Another container user's file, for leases, file flags and FIBMAP.
        std::fs::write(probes.join("file"), "burger\n").unwrap();
        std::os::unix::fs::chown(probes.join("file"), Some(base + 1), Some(base + 1)).unwrap();
        for file in ["probe.py", "file"] {
            std::fs::set_permissions(probes.join(file), std::fs::Permissions::from_mode(0o644))
                .unwrap();
        }

        let id = InstanceId("default__cap-probe-0".to_string());
        remove_test_network(&id);
        let _network_cleanup = TestNetworkCleanup(vec![id.clone()]);
        let granted = CAPABILITIES_CHECKED_AGAINST_THE_CONTAINER
            .map(|name| format!("\"{name}\""))
            .join(", ");
        let (grill, spec) = image_app(
            tmp.path(),
            &id,
            &format!(
                "image = \"{ALPINE_IMAGE}\"\ncommand = [\"sleep\", \"3608\"]\n\
                 [runtime]\ncapabilities = [{granted}]\n"
            ),
        );
        grill.create(&id, &spec).await.unwrap();
        grill.start(&id).await.unwrap();
        let target = container_process(b"sleep\x003608\x00");

        let mut table = Vec::new();
        let mut wrong = Vec::new();
        for name in CAPABILITIES_CHECKED_AGAINST_THE_NODE {
            let host = capability_probe(&probes, None, name, false).await;
            let inside = capability_probe(&probes, Some(&target), name, false).await;
            if !host.starts_with("allowed") || !inside.starts_with("denied") {
                wrong.push(name);
            }
            table.push(format!(
                "{name}: host root {host}; container, every capability {inside}"
            ));
        }
        for name in CAPABILITIES_CHECKED_AGAINST_THE_CONTAINER {
            let with = capability_probe(&probes, Some(&target), name, false).await;
            let without = capability_probe(&probes, Some(&target), name, true).await;
            if !with.starts_with("allowed") || !without.starts_with("denied") {
                wrong.push(name);
            }
            table.push(format!(
                "{name}: container {with}; container without it {without}"
            ));
        }

        // The knob put the working ones in the container's own process.
        let status = grill
            .exec(&id, &["cat".to_string(), "/proc/self/status".to_string()])
            .await
            .unwrap()
            .output;
        let effective = status
            .lines()
            .find_map(|line| line.strip_prefix("CapEff:"))
            .map(|hex| u64::from_str_radix(hex.trim(), 16).unwrap())
            .unwrap();
        for (name, bit) in [
            ("CAP_CHECKPOINT_RESTORE", 40),
            ("CAP_IPC_OWNER", 15),
            ("CAP_SYS_ADMIN", 21),
            ("CAP_SYS_BOOT", 22),
            ("CAP_SYS_PTRACE", 19),
        ] {
            assert_ne!(
                effective & (1 << bit),
                0,
                "the knob didn't grant {name}: {status}"
            );
        }
        let hostname = grill
            .exec(&id, &["hostname".to_string(), "rb-cap-probe".to_string()])
            .await
            .unwrap();
        grill.kill(&id).await.unwrap();

        eprintln!("{}", table.join("\n"));
        assert!(
            wrong.is_empty(),
            "unexpected for {wrong:?}:\n{}",
            table.join("\n")
        );
        assert_eq!(hostname.exit_code, 0, "{}", hostname.output);
        // And the parser agrees with the kernel.
        for name in CAPABILITIES_CHECKED_AGAINST_THE_NODE {
            assert!(
                name.parse::<super::super::knobs::Capability>().is_err(),
                "{name}"
            );
        }
    }

    /// #1316: the sysctl and device knobs reach a real container, together
    /// with a capability. The node writes the `net.*` sysctl into the
    /// network namespace it made, runc writes the IPC one, and the device
    /// appears with a cgroup rule that lets the container open it. Neither
    /// sysctl changes the host's own value.
    #[tokio::test]
    #[ignore = "requires rootful runc, a pinned OCI image (local test mirror or registry access), /dev/fuse, and RELIABURGER_RUNC_TESTS=1; run with make test-linux"]
    async fn runc_sysctl_and_device_knobs_take_effect_inside_the_container() {
        assert!(runc_tests_enabled(), "set RELIABURGER_RUNC_TESTS=1");
        assert!(nix::unistd::geteuid().is_root(), "rootful runc needs root");
        assert!(
            std::path::Path::new("/dev/fuse").exists(),
            "the test host needs /dev/fuse"
        );
        let host_somaxconn = std::fs::read_to_string("/proc/sys/net/core/somaxconn").unwrap();
        let host_shmmni = std::fs::read_to_string("/proc/sys/kernel/shmmni").unwrap();
        // Values no default kernel picks, so seeing them proves the knob.
        let (somaxconn, shmmni) = ("4321", "2345");
        assert_ne!(host_somaxconn.trim(), somaxconn);
        assert_ne!(host_shmmni.trim(), shmmni);

        let tmp = tempfile::tempdir().unwrap();
        let id = InstanceId("default__knobs-0".to_string());
        remove_test_network(&id);
        let _network_cleanup = TestNetworkCleanup(vec![id.clone()]);
        let (grill, spec) = image_app(
            tmp.path(),
            &id,
            &format!(
                "image = \"{ALPINE_IMAGE}\"\ncommand = [\"sleep\", \"3609\"]\n\
                 [runtime]\ncapabilities = [\"IPC_OWNER\"]\n\
                 sysctls = {{ \"net.core.somaxconn\" = \"{somaxconn}\", \
                 \"kernel.shmmni\" = \"{shmmni}\" }}\n\
                 devices = [{{ path = \"/dev/fuse\", permissions = \"rw\" }}]\n"
            ),
        );
        grill.create(&id, &spec).await.unwrap();
        let _container = KillOnDrop {
            grill: grill.clone(),
            id: id.clone(),
        };
        grill.start(&id).await.unwrap();
        let run = |command: &str| {
            let argv = ["/bin/sh".to_string(), "-c".to_string(), command.to_string()];
            let grill = &grill;
            let id = &id;
            async move { grill.exec(id, &argv).await.unwrap() }
        };
        let network = run("cat /proc/sys/net/core/somaxconn").await;
        let ipc = run("cat /proc/sys/kernel/shmmni").await;
        let device = run("test -c /dev/fuse && exec 3<>/dev/fuse && echo opened").await;
        let status = run("cat /proc/self/status").await;
        grill.kill(&id).await.unwrap();

        assert_eq!(network.output.trim(), somaxconn, "{}", network.output);
        assert_eq!(ipc.output.trim(), shmmni, "{}", ipc.output);
        assert_eq!(
            (device.exit_code, device.output.trim()),
            (0, "opened"),
            "the container couldn't open /dev/fuse read-write"
        );
        let effective = status
            .output
            .lines()
            .find_map(|line| line.strip_prefix("CapEff:"))
            .map(|hex| u64::from_str_radix(hex.trim(), 16).unwrap())
            .unwrap();
        assert_ne!(
            effective & (1 << 15),
            0,
            "no CAP_IPC_OWNER: {}",
            status.output
        );
        assert_eq!(
            std::fs::read_to_string("/proc/sys/net/core/somaxconn").unwrap(),
            host_somaxconn,
            "the network sysctl leaked to the host"
        );
        assert_eq!(
            std::fs::read_to_string("/proc/sys/kernel/shmmni").unwrap(),
            host_shmmni,
            "the IPC sysctl leaked to the host"
        );
    }

    async fn redis_cli(grill: &RuncGrill, id: &InstanceId, command: &[&str]) -> String {
        let mut argv = vec!["redis-cli".to_string()];
        argv.extend(command.iter().map(|part| part.to_string()));
        grill
            .exec(id, &argv)
            .await
            .unwrap()
            .output
            .trim()
            .to_string()
    }

    /// Z1.1: user-namespaced redis writes to a managed volume and finds its
    /// data again after a restart, first as the image's `redis` user
    /// directly (no entrypoint chown to help), then as image root after a
    /// user change.
    #[tokio::test]
    #[ignore = "requires rootful runc, a pinned OCI image (local test mirror or registry access), and RELIABURGER_RUNC_TESTS=1; run with make test-linux"]
    async fn runc_redis_persists_to_a_managed_volume_across_restarts() {
        use std::os::unix::fs::MetadataExt;

        assert!(runc_tests_enabled(), "set RELIABURGER_RUNC_TESTS=1");
        assert!(nix::unistd::geteuid().is_root(), "rootful runc needs root");
        let tmp = tempfile::tempdir().unwrap();
        let ids: Vec<InstanceId> = (0..3)
            .map(|index| InstanceId(format!("default__redis-data-{index}")))
            .collect();
        for id in &ids {
            remove_test_network(id);
        }
        let _network_cleanup = TestNetworkCleanup(ids.clone());
        // Bun provisions the volume before creating the container.
        let volume = crate::grill::volume::VolumeManager::new(tmp.path().join("volumes"))
            .create_managed_volume("default", "redis-data", std::path::Path::new("/data"), None)
            .unwrap();
        assert_eq!(std::fs::metadata(&volume).unwrap().uid(), 0);
        let redis_host_uid = crate::grill::userns::host_id(999).unwrap();
        let as_redis = "run_as_user = 999\nrun_as_group = 999";

        // First start: redis-server runs as 999 from the first instruction,
        // so only the hand-over can make /data writable.
        let grill = start_redis_on_volume(tmp.path(), &ids[0], as_redis).await;
        assert_eq!(
            redis_cli(&grill, &ids[0], &["SET", "burger", "cheese"]).await,
            "OK"
        );
        let root = std::fs::metadata(&volume).unwrap();
        assert_eq!((root.uid(), root.gid()), (redis_host_uid, redis_host_uid));
        assert!(
            volume.join("appendonlydir").is_dir(),
            "redis should persist into the volume"
        );
        grill.kill(&ids[0]).await.unwrap();

        // Restart as the same user: the data is back, ownership untouched.
        let grill = start_redis_on_volume(tmp.path(), &ids[1], as_redis).await;
        assert_eq!(
            redis_cli(&grill, &ids[1], &["GET", "burger"]).await,
            "cheese"
        );
        assert_eq!(
            redis_cli(&grill, &ids[1], &["SET", "bun", "sesame"]).await,
            "OK"
        );
        grill.kill(&ids[1]).await.unwrap();

        // Restart as image root: the volume moves to container root, and
        // docker-entrypoint.sh chowns /data to redis and drops to it.
        let grill = start_redis_on_volume(tmp.path(), &ids[2], "").await;
        assert_eq!(
            redis_cli(&grill, &ids[2], &["GET", "burger"]).await,
            "cheese"
        );
        assert_eq!(redis_cli(&grill, &ids[2], &["GET", "bun"]).await, "sesame");
        assert_eq!(
            redis_cli(&grill, &ids[2], &["SET", "pickle", "yes"]).await,
            "OK"
        );
        let sidecar: serde_json::Value = serde_json::from_slice(
            &std::fs::read(volume.with_file_name("data.volume.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            sidecar["owner"]["uid"],
            crate::grill::userns::HOST_ID_BASE,
            "the volume was last handed to container root: {sidecar}"
        );
        grill.kill(&ids[2]).await.unwrap();
    }
}
