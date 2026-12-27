//! Original OCI requests and exclusive authority over their runtime generations.
//!
//! Publish intent before allocating any resource. Keep the returned claim for
//! the entire lifecycle operation, including detached or blocking workers. A
//! caller may mark intent Retired only after every admitted command and resource
//! is positively absent. This journal does not establish that evidence itself.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use nix::libc;
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};

use super::process_control::sync_directory;
use super::{InstanceId, OciSpec};
use crate::durable::{Access, read_json, validate_directory, validate_file};
use crate::file_lock::{FileLock, FileLockError};

mod commands;
use super::command::CommandId;
pub use commands::{IntentCommands, RuntimeRole};

const RECORD_LIMIT: u64 = 1024 * 1024;

/// Runtime configuration whose meaning must remain unchanged during recovery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IntentConfiguration {
    /// Absolute directory containing the instance's prepared bundle.
    pub bundle_directory: PathBuf,
    /// Absolute Runc state root passed to every CLI invocation.
    pub state_directory: PathBuf,
    /// Absolute image cache used to prepare the root filesystem.
    pub image_directory: PathBuf,
    /// Runc executable, either an explicit path or its PATH-resolved name.
    pub runc_program: PathBuf,
    /// Whether preparation uses rootless user namespaces and networking.
    pub rootless: bool,
    /// Resolver address mounted during preparation, if configured.
    pub dns_nameserver: Option<std::net::Ipv4Addr>,
    /// Node subnet index used by rootful address reservations.
    pub node_index: u16,
}

/// Identity of one immutable preparation attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct IntentGeneration(String);

impl IntentGeneration {
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

/// Whether this generation still owns a cleanup obligation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum IntentPhase {
    /// Preparation or execution may have created resources; absence is unproven.
    Owned,
    /// New workload mutations are fenced while commands and resources retire.
    Retiring,
    /// The runtime confirmed every command and resource retired.
    Retired {
        /// Actual workload exit code, when known independently of cleanup.
        exit_code: Option<i32>,
    },
}

/// Durable role bindings, published before their commands may activate.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeRoles {
    /// Foreground Runc launcher, including its independently owned descendants.
    pub launcher: Option<CommandId>,
    /// Rootless network helper belonging to this generation.
    pub rootless_network: Option<CommandId>,
    /// Earlier helpers whose positive retirement permitted a replacement.
    pub retired_rootless_network: Vec<CommandId>,
}

/// One runtime generation's address retained for a discovery publisher.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkReference {
    /// Workload that originally reserved the address.
    pub instance_id: InstanceId,
    /// Original runtime generation; later generations cannot honour this reference.
    pub generation: IntentGeneration,
    /// Original allocation within the node's immutable subnet configuration.
    pub container_index: u16,
}

/// Durable discovery ownership, including an idempotent release receipt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum NetworkReferenceState {
    /// Execution may stop, but its address cannot be released yet.
    Held(NetworkReference),
    /// The publisher confirmed withdrawal before permitting address release.
    Released(NetworkReference),
}

/// Immutable original request plus the runtime's latest retirement evidence.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeIntent {
    version: u32,
    /// Linux kernel that admitted this generation, before any resource mutation.
    pub boot_id: Option<String>,
    /// Workload name shared with the agent's independent adoption record.
    pub instance_id: InstanceId,
    /// Generation required by any subsequent mutation.
    pub generation: IntentGeneration,
    /// Original specification, before image, rootfs or network preparation.
    /// Once retired, only environment variable names remain (see
    /// [`OciSpec::without_environment_values`]); compare it with
    /// [`OciSpec::matches_journal`], never `==`.
    pub spec: OciSpec,
    /// Runtime configuration that gave this request its meaning.
    pub configuration: IntentConfiguration,
    /// Whether replacement has been authorised by confirmed retirement.
    pub phase: IntentPhase,
    /// Exact commands permitted to execute long-lived runtime roles.
    pub roles: RuntimeRoles,
    /// Discovery ownership survives runtime exit independently of its launcher.
    pub network_reference: Option<NetworkReferenceState>,
    /// The signal the image's `STOPSIGNAL` asks for (#1309), recorded once
    /// the image is pulled, when the app names no signal of its own. The
    /// original spec can't carry it: it's published before the pull.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_stop_signal: Option<super::stop::StopSignal>,
}

impl RuntimeIntent {
    /// The signal a graceful stop sends this generation: the app's own,
    /// else its image's, else SIGTERM.
    pub fn stop_signal(&self) -> super::stop::StopSignal {
        super::stop::StopPolicy::signal_with_image(self.spec.stop.as_ref(), self.image_stop_signal)
    }

    /// Prove that this execution belongs to an earlier Linux kernel.
    pub async fn from_previous_boot(&self) -> io::Result<bool> {
        let original = self.boot_id.clone();
        tokio::task::spawn_blocking(move || {
            Ok(match (original, super::process_owner::current_boot_id()?) {
                (Some(original), Some(current)) => original != current,
                _ => false,
            })
        })
        .await
        .map_err(io::Error::other)?
    }
}

/// A node's persistent collection of original Runc preparation attempts.
#[derive(Debug, Clone)]
pub struct IntentJournal {
    directory: PathBuf,
    configuration: IntentConfiguration,
}

/// Exclusive lifecycle authority shared across independently opened adapters.
///
/// Keep this claim alive through all effects it authorises. Persistence consumes
/// and returns it so cancelling an async caller cannot release the lock while a
/// blocking write continues. Dropping a claim does not retire its generation.
#[derive(Debug)]
pub struct IntentClaim {
    journal: IntentJournal,
    instance: InstanceId,
    record: Option<RuntimeIntent>,
    _lock: FileLock,
}

impl IntentJournal {
    /// Open a journal lazily, without treating absent storage as launched work.
    pub fn new(directory: PathBuf, configuration: IntentConfiguration) -> Self {
        Self {
            directory,
            configuration,
        }
    }

    /// Read the current generation before queueing any operation that can mutate it.
    /// A published directory with missing or invalid intent always refuses.
    pub async fn observe(&self, instance: &InstanceId) -> io::Result<Option<IntentGeneration>> {
        let journal = self.clone();
        let instance = instance.clone();
        tokio::task::spawn_blocking(move || {
            Ok(journal.load(&instance)?.map(|record| record.generation))
        })
        .await
        .map_err(io::Error::other)?
    }

    /// Whether `generation` of `instance` has ended: its record is retired,
    /// a later generation has replaced it, or it has been forgotten. This
    /// needs no claim, so a log follower whose shared claim was consumed
    /// when the generation retired can still tell that its source stopped
    /// (#2879).
    pub async fn generation_ended(
        &self,
        instance: &InstanceId,
        generation: &IntentGeneration,
    ) -> io::Result<bool> {
        let journal = self.clone();
        let instance = instance.clone();
        let generation = generation.clone();
        tokio::task::spawn_blocking(move || {
            Ok(journal.load(&instance)?.is_none_or(|record| {
                record.generation != generation
                    || matches!(record.phase, IntentPhase::Retired { .. })
            }))
        })
        .await
        .map_err(io::Error::other)?
    }

    /// Acquire authority only if the previously observed generation still matches.
    /// Busy owners refuse immediately; callers must not reinterpret this as absence.
    pub async fn claim(
        &self,
        instance: &InstanceId,
        expected: Option<IntentGeneration>,
    ) -> io::Result<IntentClaim> {
        let journal = self.clone();
        let instance = instance.clone();
        tokio::task::spawn_blocking(move || {
            validate_instance(&instance)?;
            journal.validate_configuration()?;
            create_directory(&journal.directory)?;
            create_directory(&journal.directory.join("records"))?;
            let locks = journal.directory.join("locks");
            create_directory(&locks)?;
            let path = locks.join(&instance.0);
            let lock = loop {
                let file = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .mode(0o600)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                    .open(&path)?;
                validate_file(&file, Access::OwnerOnly)?;
                let lock = FileLock::try_lock(file).map_err(|error| match error {
                    FileLockError::Busy => {
                        io::Error::new(io::ErrorKind::WouldBlock, "runtime lifecycle is busy")
                    }
                    FileLockError::Io(error) => error,
                })?;
                // Only `IntentClaim::forget` unlinks a lock file, and only
                // while holding it. A file unlinked after we opened it
                // authorises nothing: lock the current one instead.
                if lock.still_names(&path)? {
                    break lock;
                }
            };
            let record = journal.load(&instance)?;
            if record.as_ref().map(|record| &record.generation) != expected.as_ref() {
                return Err(io::Error::other("runtime intent generation changed"));
            }
            Ok(IntentClaim {
                journal,
                instance,
                record,
                _lock: lock,
            })
        })
        .await
        .map_err(io::Error::other)?
    }

    /// Validate and return the entire published inventory, including retired work.
    /// The caller must exclude concurrent registration when using this as startup
    /// evidence; individual lifecycle locks do not freeze the whole collection.
    pub async fn inventory(&self) -> io::Result<Vec<RuntimeIntent>> {
        let journal = self.clone();
        tokio::task::spawn_blocking(move || {
            journal.validate_configuration()?;
            if !existing_directory(&journal.directory)? {
                return Ok(Vec::new());
            }
            let records = journal.directory.join("records");
            if !existing_directory(&records)? {
                return Ok(Vec::new());
            }
            let mut inventory = Vec::new();
            for entry in std::fs::read_dir(&records)? {
                let entry = entry?;
                let name = entry
                    .file_name()
                    .into_string()
                    .map_err(|_| io::Error::other("non-UTF-8 runtime intent identity"))?;
                if unpublished_entry(&name, &entry.path())? {
                    // No caller may allocate resources until atomic publication.
                    continue;
                }
                if let Some(record) = journal.load_published(&name, &entry.path())? {
                    inventory.push(record);
                }
            }
            inventory.sort_by(|left, right| left.instance_id.0.cmp(&right.instance_id.0));
            Ok(inventory)
        })
        .await
        .map_err(io::Error::other)?
    }

    fn validate_configuration(&self) -> io::Result<()> {
        let configuration = &self.configuration;
        if !self.directory.is_absolute()
            || !configuration.bundle_directory.is_absolute()
            || !configuration.state_directory.is_absolute()
            || !configuration.image_directory.is_absolute()
            || configuration.runc_program.as_os_str().is_empty()
            || configuration.node_index == 0
            || configuration.node_index > 32767
        {
            return Err(io::Error::other("invalid runtime intent configuration"));
        }
        Ok(())
    }

    // One published record an inventory enumerated at `path`, or none once
    // it is gone. Only `IntentClaim::forget` removes a published record: it
    // renames a retired generation away whole, under the instance's lock, so
    // a record that vanished owned nothing and the inventory leaves it out,
    // as it would have a moment later. Startup spawns that forget for every
    // retirement it finishes and then reads the inventory, so the two do
    // meet (#877). A directory that is still there but unreadable is corrupt
    // and still refuses.
    fn load_published(&self, name: &str, path: &Path) -> io::Result<Option<RuntimeIntent>> {
        match self.load(&InstanceId(name.to_owned())) {
            Err(error) if error.kind() == io::ErrorKind::NotFound && !existing_directory(path)? => {
                Ok(None)
            }
            result => result,
        }
    }

    fn load(&self, instance: &InstanceId) -> io::Result<Option<RuntimeIntent>> {
        validate_instance(instance)?;
        self.validate_configuration()?;
        if !existing_directory(&self.directory)? {
            return Ok(None);
        }
        let records = self.directory.join("records");
        if !existing_directory(&records)? {
            return Ok(None);
        }
        let directory = records.join(&instance.0);
        if !existing_directory(&directory)? {
            return Ok(None);
        }
        let record: RuntimeIntent = match read_json(
            &directory.join("intent.json"),
            RECORD_LIMIT,
            Access::OwnerOnly,
        ) {
            Ok(record) => record,
            // Publication is atomic, so a published directory always holds
            // its record. One that vanished since the check above was
            // forgotten in between (#924).
            Err(error)
                if error.kind() == io::ErrorKind::NotFound && !existing_directory(&directory)? =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        if record.version != 5
            || record
                .boot_id
                .as_deref()
                .is_some_and(|boot| !super::process_owner::valid_boot_id(boot))
            || (cfg!(target_os = "linux") && record.boot_id.is_none())
            || record.instance_id != *instance
            || record.generation.0.len() != 32
            || !record
                .generation
                .0
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(io::Error::other("invalid or incompatible runtime intent"));
        }
        // A retired generation owns nothing, so the configuration it ran under
        // no longer matters. A live one must be recovered with the paths and
        // resolver it was prepared with.
        if record.configuration != self.configuration
            && !matches!(record.phase, IntentPhase::Retired { .. })
        {
            return Err(io::Error::other(format!(
                "instance {} was started with a different runtime configuration; stop its \
                 workloads before changing the Runc program, runtime directories, DNS \
                 resolver or node index",
                instance.0
            )));
        }
        if let Some(state) = &record.network_reference {
            let reference = match state {
                NetworkReferenceState::Held(reference)
                | NetworkReferenceState::Released(reference) => reference,
            };
            if reference.instance_id != record.instance_id
                || reference.generation != record.generation
                || reference.container_index >= 509
                || record.configuration.rootless
                || (matches!(state, NetworkReferenceState::Held(_))
                    && matches!(record.phase, IntentPhase::Retired { .. }))
            {
                return Err(io::Error::other("invalid runtime network reference"));
            }
        }
        Ok(Some(record))
    }
}

impl IntentClaim {
    /// Original request protected by this claim, or none before first publication.
    pub fn record(&self) -> Option<&RuntimeIntent> {
        self.record.as_ref()
    }

    /// Publish a fresh generation before authorising its first resource mutation.
    /// Replacement requires the previous generation's confirmed retirement.
    pub async fn publish(mut self, spec: &OciSpec) -> io::Result<Self> {
        let spec = spec.clone();
        tokio::task::spawn_blocking(move || {
            if self
                .record
                .as_ref()
                .is_some_and(|record| !matches!(record.phase, IntentPhase::Retired { .. }))
            {
                return Err(io::Error::other("runtime intent still owns resources"));
            }
            let mut nonce = [0u8; 16];
            SystemRandom::new()
                .fill(&mut nonce)
                .map_err(|_| io::Error::other("cannot generate runtime intent identity"))?;
            let record = RuntimeIntent {
                version: 5,
                boot_id: super::process_owner::current_boot_id()?,
                instance_id: self.instance.clone(),
                generation: IntentGeneration(hex::encode(nonce)),
                spec,
                configuration: self.journal.configuration.clone(),
                phase: IntentPhase::Owned,
                network_reference: None,
                image_stop_signal: None,
                roles: RuntimeRoles {
                    launcher: None,
                    rootless_network: None,
                    retired_rootless_network: Vec::new(),
                },
            };
            let records = self.journal.directory.join("records");
            let directory = records.join(&self.instance.0);
            if self.record.is_none() {
                let staging = tempfile::Builder::new()
                    .prefix(".preparing-")
                    .permissions(std::fs::Permissions::from_mode(0o700))
                    .tempdir_in(&records)?;
                persist(staging.path(), &record)?;
                std::fs::rename(staging.path(), &directory)?;
                File::open(&records)?.sync_all()?;
            } else {
                persist(&directory, &record)?;
            }
            // The previous generation retired, so its command records and logs
            // have no remaining owner. Remove them only after the successor is
            // durable: a crash in between leaves an orphaned directory, never
            // a missing record.
            if let Some(previous) = &self.record {
                match std::fs::remove_dir_all(
                    directory.join("generations").join(&previous.generation.0),
                ) {
                    Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
                    _ => {}
                }
            }
            self.record = Some(record);
            Ok(self)
        })
        .await
        .map_err(io::Error::other)?
    }

    /// Retain an original allocation before discovery can publish its address.
    pub async fn retain_network(mut self, container_index: u16) -> io::Result<Self> {
        tokio::task::spawn_blocking(move || {
            let record = self
                .record
                .as_mut()
                .ok_or_else(|| io::Error::other("no runtime intent"))?;
            if record.phase != IntentPhase::Owned
                || record.configuration.rootless
                || container_index >= 509
            {
                return Err(io::Error::other(
                    "runtime cannot retain this network reference",
                ));
            }
            let reference = NetworkReference {
                instance_id: record.instance_id.clone(),
                generation: record.generation.clone(),
                container_index,
            };
            match &record.network_reference {
                Some(NetworkReferenceState::Held(existing)) if *existing == reference => {
                    return Ok(self);
                }
                Some(_) => {
                    return Err(io::Error::other(
                        "runtime network reference cannot be replaced",
                    ));
                }
                None => {}
            }
            record.network_reference = Some(NetworkReferenceState::Held(reference));
            persist(
                &self
                    .journal
                    .directory
                    .join("records")
                    .join(&self.instance.0),
                record,
            )?;
            Ok(self)
        })
        .await
        .map_err(io::Error::other)?
    }

    /// Record the stop signal the image asks for (#1309), once it's pulled,
    /// so every later stop sends it, after a Bun restart too. Only a live
    /// generation can take one; recording the same signal twice is a no-op.
    pub async fn record_image_stop_signal(
        mut self,
        signal: super::stop::StopSignal,
    ) -> io::Result<Self> {
        tokio::task::spawn_blocking(move || {
            let record = self
                .record
                .as_mut()
                .ok_or_else(|| io::Error::other("no runtime intent"))?;
            if record.phase != IntentPhase::Owned {
                return Err(io::Error::other(
                    "a retired runtime intent takes no stop signal",
                ));
            }
            if record.image_stop_signal == Some(signal) {
                return Ok(self);
            }
            record.image_stop_signal = Some(signal);
            persist(
                &self
                    .journal
                    .directory
                    .join("records")
                    .join(&self.instance.0),
                record,
            )?;
            Ok(self)
        })
        .await
        .map_err(io::Error::other)?
    }

    /// Save confirmed discovery withdrawal before the runtime may free its address.
    pub async fn release_network(mut self, reference: NetworkReference) -> io::Result<Self> {
        tokio::task::spawn_blocking(move || {
            let record = self
                .record
                .as_mut()
                .ok_or_else(|| io::Error::other("no runtime intent"))?;
            match &record.network_reference {
                Some(NetworkReferenceState::Released(existing)) if *existing == reference => {
                    return Ok(self);
                }
                Some(NetworkReferenceState::Held(existing)) if *existing == reference => {}
                _ => {
                    return Err(io::Error::other(
                        "network reference generation or allocation changed",
                    ));
                }
            }
            record.network_reference = Some(NetworkReferenceState::Released(reference));
            persist(
                &self
                    .journal
                    .directory
                    .join("records")
                    .join(&self.instance.0),
                record,
            )?;
            Ok(self)
        })
        .await
        .map_err(io::Error::other)?
    }

    /// Record externally established retirement while retaining lifecycle authority.
    /// This call must follow positive retirement of every admitted command and
    /// owned resource. A deadline, missing PID or missing socket is insufficient.
    pub async fn retire(mut self, exit_code: Option<i32>) -> io::Result<Self> {
        tokio::task::spawn_blocking(move || {
            let record = self
                .record
                .as_mut()
                .ok_or_else(|| io::Error::other("no runtime intent to retire"))?;
            if matches!(
                record.network_reference,
                Some(NetworkReferenceState::Held(_))
            ) {
                return Err(io::Error::other("discovery still owns the runtime address"));
            }
            if let IntentPhase::Retired {
                exit_code: recorded,
            } = record.phase
            {
                if recorded != exit_code {
                    return Err(io::Error::other(
                        "runtime exit evidence changed after retirement",
                    ));
                }
                remove_abandoned_writes(&self.journal, &self.instance)?;
                return Ok(self);
            }
            record.phase = IntentPhase::Retired { exit_code };
            // Nothing can adopt or relaunch a retired generation, so its
            // environment values, decrypted secrets included, have no reader.
            // Keep the names: recovery still matches the rest of the spec.
            record.spec = record.spec.without_environment_values();
            persist(
                &self
                    .journal
                    .directory
                    .join("records")
                    .join(&self.instance.0),
                record,
            )?;
            remove_abandoned_writes(&self.journal, &self.instance)?;
            Ok(self)
        })
        .await
        .map_err(io::Error::other)?
    }
}

impl IntentClaim {
    /// Delete a retired generation's journal and its lock file, so an
    /// identity that never runs again leaves nothing behind (#678).
    ///
    /// Refuses, deleting nothing, unless the generation is retired and no
    /// discovery publisher still holds its address. Afterwards the identity
    /// has no intent at all, as before its first launch, and
    /// [`IntentJournal::inventory`] no longer lists it.
    pub async fn forget(self) -> io::Result<()> {
        tokio::task::spawn_blocking(move || {
            let locks = self.journal.directory.join("locks");
            let lock = locks.join(&self.instance.0);
            let Some(record) = &self.record else {
                return self._lock.remove(&lock);
            };
            if !matches!(record.phase, IntentPhase::Retired { .. })
                || matches!(
                    record.network_reference,
                    Some(NetworkReferenceState::Held(_))
                )
            {
                return Err(io::Error::other(
                    "runtime intent still owns resources; nothing was forgotten",
                ));
            }
            let records = self.journal.directory.join("records");
            reap_forgotten(&records)?;
            // Unpublish first: inventory skips `.preparing-` names, so an
            // interrupted delete never leaves a partial published record.
            let staging = records.join(format!("{FORGOTTEN_PREFIX}{}", record.generation.as_str()));
            std::fs::rename(records.join(&self.instance.0), &staging)?;
            sync_directory(&records)?;
            // The deletion isn't flushed (#2628). The rename above already
            // took the generation out of the inventory durably, so a crash
            // that undoes the deletion, in part or whole, brings back only
            // an unpublished tree, which authorises nothing and which the
            // next forget of any instance deletes (`reap_forgotten`). On
            // btrfs, flushing a directory just after removing a
            // subdirectory from it is a full commit: one per finished task.
            remove_forgotten(&staging)?;
            self._lock.remove(&lock)?;
            sync_directory(&locks)
        })
        .await
        .map_err(io::Error::other)?
    }
}

/// The name a forgotten generation takes while its tree is deleted.
const FORGOTTEN_PREFIX: &str = ".preparing-forgotten-";

/// Delete what earlier forgets unpublished but a crash kept on disk.
///
/// Forgets of different instances run at once and share `records`, so an
/// entry can vanish under one of them while another deletes it. Only names
/// with [`FORGOTTEN_PREFIX`] are touched: a publication's own staging
/// directory has a random six-character name and may be in use.
fn reap_forgotten(records: &Path) -> io::Result<()> {
    if !existing_directory(records)? {
        return Ok(());
    }
    for entry in std::fs::read_dir(records)? {
        let entry = entry?;
        let is_forgotten = entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(FORGOTTEN_PREFIX));
        if is_forgotten && existing_directory(&entry.path())? {
            remove_forgotten(&entry.path())?;
        }
    }
    Ok(())
}

/// Delete one forgotten generation's tree, even while another forget's
/// [`reap_forgotten`] deletes the same tree. It left the inventory when it
/// was renamed, so whichever deletion finishes it, it is gone.
fn remove_forgotten(path: &Path) -> io::Result<()> {
    loop {
        match std::fs::remove_dir_all(path) {
            Ok(()) => return Ok(()),
            // The other deleter took part of the tree first. Each pass
            // still removes what is left, so this ends once it is gone.
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if !std::fs::exists(path)? {
                    return Ok(());
                }
            }
            Err(error) => return Err(error),
        }
    }
}

/// Remove the temporaries of intent writes a crash cut short (#2363).
///
/// Call only from a claim that is retiring its generation: the claim's lock
/// excludes every other writer of the record.
fn remove_abandoned_writes(journal: &IntentJournal, instance: &InstanceId) -> io::Result<()> {
    crate::sesame::identity::remove_abandoned_atomic_writes(
        &journal.directory.join("records").join(&instance.0),
    )
}

fn persist(directory: &Path, record: &RuntimeIntent) -> io::Result<()> {
    let bytes = serde_json::to_vec(record)?;
    if bytes.len() as u64 > RECORD_LIMIT {
        return Err(io::Error::other("runtime intent exceeds size limit"));
    }
    crate::sesame::identity::atomic_write_mode(&directory.join("intent.json"), &bytes, Some(0o600))
}

fn validate_instance(instance: &InstanceId) -> io::Result<()> {
    let name = &instance.0;
    if name.is_empty()
        || name.len() > 255
        || name.starts_with('.')
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
    {
        return Err(io::Error::other("invalid runtime intent identity"));
    }
    Ok(())
}

fn existing_directory(path: &Path) -> io::Result<bool> {
    match std::fs::symlink_metadata(path).and_then(|_| validate_directory(path)) {
        Ok(()) => Ok(true),
        // Gone before or while it was validated: a forget renamed it away.
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn create_directory(path: &Path) -> io::Result<()> {
    match std::fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {
            File::open(path)?.sync_all()?;
            if let Some(parent) = path.parent() {
                File::open(parent)?.sync_all()?;
            }
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    validate_directory(path)
}

// A staging name may disappear between enumeration and atomic publication.
// It has never authorised resource allocation. Every surviving entry still
// needs the same private-directory checks. Published names never take this
// exception; `IntentJournal::load_published` handles a forgotten one.
fn unpublished_entry(name: &str, path: &Path) -> io::Result<bool> {
    if !name.starts_with(".preparing-") {
        return Ok(false);
    }
    match validate_directory(path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod inventory_tests {
    use super::super::process_control::flushes_under;
    use super::*;

    fn journal(root: &Path) -> IntentJournal {
        IntentJournal::new(
            root.join("intents"),
            IntentConfiguration {
                bundle_directory: root.join("bundles"),
                state_directory: root.join("state"),
                image_directory: root.join("images"),
                runc_program: "runc".into(),
                rootless: false,
                dns_nameserver: None,
                node_index: 1,
            },
        )
    }

    fn spec() -> OciSpec {
        use super::super::oci::{OciLinux, OciProcess, OciRoot, OciUser};
        OciSpec {
            managed_volumes: Vec::new(),
            host_path_sources: Vec::new(),
            reusable_executor: false,
            host_process: false,
            initialiser: false,
            writer_lease: false,
            root: OciRoot {
                path: "/".into(),
                readonly: false,
            },
            process: OciProcess {
                no_new_privileges: false,
                rlimits: Vec::new(),
                args: vec!["sleep".into(), "60".into()],
                env: vec![],
                provider_env: Vec::new(),
                cwd: "/".into(),
                user: OciUser { uid: 0, gid: 0 },
                capabilities: None,
                oom_score_adj: None,
                overrides: None,
            },
            mounts: vec![],
            linux: OciLinux {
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
            port_mapping: None,
            stop: None,
            runtime_knobs: None,
        }
    }

    // Publishes and retires one generation, as a finished workload leaves it.
    async fn retired_record(journal: &IntentJournal, instance: &InstanceId) -> IntentGeneration {
        let claim = journal.claim(instance, None).await.unwrap();
        let claim = claim.publish(&spec()).await.unwrap();
        let claim = claim.retire(Some(0)).await.unwrap();
        claim.record().unwrap().generation.clone()
    }

    /// #2879: a log follower asks this once its shared claim stops
    /// answering. Only a retired, replaced or forgotten generation has ended;
    /// one still owned hasn't, so the follower keeps reading.
    #[tokio::test]
    async fn a_generation_has_ended_once_retired_replaced_or_forgotten() {
        let root = tempfile::tempdir().unwrap();
        let journal = journal(root.path());
        let instance = InstanceId("default__executor-0".into());
        let claim = journal.claim(&instance, None).await.unwrap();
        let claim = claim.publish(&spec()).await.unwrap();
        let owned = claim.record().unwrap().generation.clone();
        assert!(!journal.generation_ended(&instance, &owned).await.unwrap());
        let claim = claim.retire(Some(137)).await.unwrap();
        assert!(journal.generation_ended(&instance, &owned).await.unwrap());
        claim.forget().await.unwrap();
        assert!(journal.generation_ended(&instance, &owned).await.unwrap());
        // A later generation under the same name doesn't revive the old one.
        let claim = journal.claim(&instance, None).await.unwrap();
        let claim = claim.publish(&spec()).await.unwrap();
        let later = claim.record().unwrap().generation.clone();
        assert!(journal.generation_ended(&instance, &owned).await.unwrap());
        assert!(!journal.generation_ended(&instance, &later).await.unwrap());
    }

    /// A crash between an intent write and its rename leaves a temporary
    /// beside `intent.json`. An owned generation keeps it, since a write may
    /// be under way; retirement, and a retirement replayed by recovery,
    /// removes it (#2363).
    #[tokio::test]
    async fn retirement_removes_abandoned_intent_writes() {
        let root = tempfile::tempdir().unwrap();
        let journal = journal(root.path());
        let instance = InstanceId("default__web-0".into());
        let claim = journal.claim(&instance, None).await.unwrap();
        let claim = claim.publish(&spec()).await.unwrap();
        let directory = journal.directory.join("records").join(&instance.0);
        let abandoned = directory.join(".reliaburger-crashed");
        std::fs::write(&abandoned, b"{").unwrap();
        let claim = claim.retain_network(1).await.unwrap();
        assert!(abandoned.exists());

        let reference = match &claim.record().unwrap().network_reference {
            Some(NetworkReferenceState::Held(reference)) => reference.clone(),
            other => panic!("{other:?}"),
        };
        let claim = claim.release_network(reference).await.unwrap();
        let claim = claim.retire(Some(0)).await.unwrap();
        assert!(!abandoned.exists());

        std::fs::write(&abandoned, b"{").unwrap();
        claim.retire(Some(0)).await.unwrap();
        assert!(!abandoned.exists());
        assert!(directory.join("intent.json").exists());
    }

    /// #2628: forgetting flushes the unpublishing rename once. Deleting
    /// the renamed tree afterwards is not flushed: on btrfs, flushing a
    /// directory just after removing a subdirectory from it is a full
    /// filesystem commit, one per finished cron task.
    #[tokio::test]
    async fn forgetting_a_retired_generation_flushes_its_records_once() {
        let root = tempfile::tempdir().unwrap();
        let journal = journal(root.path());
        let instance = InstanceId("default__tick-0".into());
        let generation = retired_record(&journal, &instance).await;
        let records = journal.directory.join("records");
        let claim = journal.claim(&instance, Some(generation)).await.unwrap();
        let before = flushes_under(&records);
        claim.forget().await.unwrap();
        assert_eq!(flushes_under(&records) - before, 1);
        assert!(journal.inventory().await.unwrap().is_empty());
    }

    /// The crash the missing flush allows: the deletion of a forgotten
    /// generation never reaches the disk, so its unpublished tree is back
    /// after a restart, partly or whole. It never authorises anything: the
    /// inventory skips it, the identity starts afresh, and the next forget
    /// of any instance deletes it.
    #[tokio::test]
    async fn a_forgotten_generation_a_crash_leaves_behind_is_skipped_and_then_deleted() {
        let root = tempfile::tempdir().unwrap();
        let journal = journal(root.path());
        let instance = InstanceId("default__tick-0".into());
        let generation = retired_record(&journal, &instance).await;
        let records = journal.directory.join("records");
        let published = records.join(&instance.0);
        let leftover = records.join(format!(".preparing-forgotten-{}", generation.as_str()));
        let kept = root.path().join("kept");
        std::fs::create_dir_all(published.join("generations").join(generation.as_str())).unwrap();
        copy_tree(&published, &kept);
        let claim = journal.claim(&instance, Some(generation)).await.unwrap();
        claim.forget().await.unwrap();
        // The rename was flushed; the deletion after it was not.
        std::fs::rename(&kept, &leftover).unwrap();

        assert!(journal.inventory().await.unwrap().is_empty());
        let claim = journal.claim(&instance, None).await.unwrap();
        let claim = claim.publish(&spec()).await.unwrap();
        assert_eq!(journal.inventory().await.unwrap().len(), 1);
        claim.retire(Some(0)).await.unwrap();
        let other = InstanceId("default__tick-1".into());
        let generation = retired_record(&journal, &other).await;
        let claim = journal.claim(&other, Some(generation)).await.unwrap();
        claim.forget().await.unwrap();
        assert!(!leftover.exists());
        assert_eq!(journal.inventory().await.unwrap().len(), 1);
    }

    fn copy_tree(from: &Path, to: &Path) {
        std::fs::DirBuilder::new().mode(0o700).create(to).unwrap();
        for entry in std::fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            let target = to.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                copy_tree(&entry.path(), &target);
            } else {
                std::fs::copy(entry.path(), target).unwrap();
            }
        }
    }

    #[tokio::test]
    async fn record_forgotten_after_enumeration_is_absent_from_the_inventory() {
        let root = tempfile::tempdir().unwrap();
        let journal = journal(root.path());
        let instance = InstanceId("default__web-0".into());
        let generation = retired_record(&journal, &instance).await;
        let entry = std::fs::read_dir(journal.directory.join("records"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        // An inventory has enumerated the record while a forget, such as the
        // one startup spawns for each retirement it finishes, deletes it.
        let claim = journal.claim(&instance, Some(generation)).await.unwrap();
        claim.forget().await.unwrap();
        let name = entry.file_name().into_string().unwrap();
        assert!(
            journal
                .load_published(&name, &entry.path())
                .unwrap()
                .is_none()
        );
        assert!(journal.inventory().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn published_record_without_its_intent_still_refuses_the_inventory() {
        let root = tempfile::tempdir().unwrap();
        let journal = journal(root.path());
        let instance = InstanceId("default__web-0".into());
        retired_record(&journal, &instance).await;
        let directory = journal.directory.join("records").join(&instance.0);
        std::fs::remove_file(directory.join("intent.json")).unwrap();
        assert!(journal.load_published(&instance.0, &directory).is_err());
        assert!(journal.inventory().await.is_err());
    }

    #[test]
    fn vanished_prepublication_directory_has_never_authorised_a_launch() {
        let root = tempfile::tempdir().unwrap();
        let staging = root.path().join(".preparing-fixture");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&staging)
            .unwrap();
        let entry = std::fs::read_dir(root.path())
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        // A reader has enumerated this entry while publication renames it.
        std::fs::rename(&staging, root.path().join("published")).unwrap();
        assert!(unpublished_entry(".preparing-fixture", &entry.path()).unwrap());
        assert!(!unpublished_entry("published", &entry.path()).unwrap());
    }

    #[test]
    fn prepublication_entries_still_refuse_corrupt_privacy_and_file_types() {
        let root = tempfile::tempdir().unwrap();
        let staging = root.path().join(".preparing-fixture");
        std::fs::write(&staging, b"not a directory").unwrap();
        assert!(unpublished_entry(".preparing-fixture", &staging).is_err());
        std::fs::remove_file(&staging).unwrap();
        std::os::unix::fs::symlink(root.path().join("missing-target"), &staging).unwrap();
        assert!(unpublished_entry(".preparing-fixture", &staging).is_err());
        std::fs::remove_file(&staging).unwrap();
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&staging)
            .unwrap();
        std::fs::set_permissions(&staging, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(unpublished_entry(".preparing-fixture", &staging).is_err());
        std::fs::set_permissions(&staging, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(unpublished_entry(".preparing-fixture", &staging).unwrap());
    }
}
