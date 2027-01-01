//! Durable ownership records for Phase 15-created resources.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, OwnedMutexGuard};

use crate::meat::AppId;

/// The schema number this binary stamps on a lease it creates.
///
/// It labels the record. Only the standalone store, which is one node's
/// own file, compares it. The council's state machine never does: a lease
/// in a Raft entry is guarded by the cluster's format level like every
/// other entry, and comparing it with *this binary's* number at apply
/// would let two releases apply one log differently (#3404).
pub const TEST_LEASE_SCHEMA_VERSION: u32 = 5;

/// Maximum live lease records accepted by one standalone node or cluster.
pub const MAX_ACTIVE_TEST_LEASES: usize = 64;

/// Maximum resources which one lease may own.
pub const MAX_LEASED_RESOURCES: usize = 128;

const CLEANUP_STEP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
const MAX_LOCAL_LEASE_STORE_BYTES: usize = 4 * 1024 * 1024;

/// Location and resource kinds owned by a lease.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeaseScope {
    /// Applications and their namespace or scoped credentials.
    #[default]
    Applications,
    /// Jobs and their cron registrations. They run through the common job
    /// lifecycle, so with a council the lease lives in Raft like any other.
    NodeJobs,
}

/// Whether `lease_id` names a job lease (its id says so even when malformed).
pub fn is_node_job_lease(lease_id: &str) -> bool {
    lease_id.starts_with("node-jobs-")
}

/// A resource whose lifecycle belongs to one server-side lease.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
#[serde(deny_unknown_fields)]
pub enum LeasedResource {
    /// A declarative or local application.
    App { app_id: AppId },
    /// A job definition (and its runs) or cron registration.
    Job { job_id: AppId },
    /// A declarative namespace created for an owned app.
    Namespace { name: String },
    /// An exact API credential, never a name-only deletion target.
    ApiToken { name: String, fingerprint: [u8; 32] },
}

/// Whether a lease accepts new resources or is being reclaimed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "status")]
#[serde(deny_unknown_fields)]
pub enum TestLeaseState {
    /// The owner may renew the lease and attach resources.
    Active,
    /// Cleanup has started. The record stays durable until every resource is
    /// confirmed absent, so process death resumes rather than forgets it.
    Cleaning {
        /// Number of cleanup attempts started.
        attempts: u32,
        /// Latest bounded failure reason, if an attempt was inconclusive.
        last_error: Option<String>,
    },
}

/// One node that may still own a leased application, including former placements.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LeasedPlacement {
    /// Exact application whose runtime resources must retire.
    pub app_id: AppId,
    /// Node that accepted or could have accepted the assignment.
    pub node_id: crate::meat::NodeId,
}

/// Bound retained placement history without silently discarding an owner.
pub const MAX_LEASED_PLACEMENTS: usize = 65_536;

/// Durable server-owned lifetime for one isolated test namespace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TestLease {
    /// Wire and persistence schema version.
    pub schema_version: u32,
    /// Where the resources live and which kinds may attach.
    pub scope: LeaseScope,
    /// Random, unguessable lease identifier.
    pub lease_id: String,
    /// Stable fingerprint of the exact credential which created the lease.
    pub owner_id: String,
    /// Human-readable token name retained for audit output.
    pub owner_name: String,
    /// Dedicated DNS-label namespace. Always starts with `rbtest-`.
    pub namespace: String,
    /// Current lifecycle state.
    pub state: TestLeaseState,
    /// Creation time.
    pub issued_at_unix_ms: u64,
    /// Hard server-side expiry.
    pub expires_at_unix_ms: u64,
    /// Resources atomically associated with this lease.
    pub resources: BTreeSet<LeasedResource>,
    /// All possible runtime owners, removed only by confirmed retirement.
    pub placements: BTreeSet<LeasedPlacement>,
    /// Repositories and every node that may hold uploads or metadata for them.
    /// Empty owner sets remain until the global catalogue has been retired.
    pub repositories: BTreeMap<String, BTreeSet<u64>>,
    /// Confirmed workload retirement, required before repository deletion.
    pub workloads_retired: bool,
}

impl TestLease {
    /// Build a validated active lease from server-selected values.
    pub fn new(
        lease_id: String,
        owner_id: String,
        owner_name: String,
        namespace: String,
        issued_at_unix_ms: u64,
        expires_at_unix_ms: u64,
    ) -> Result<Self, LeaseError> {
        Self::new_scoped(
            lease_id,
            owner_id,
            owner_name,
            namespace,
            issued_at_unix_ms,
            expires_at_unix_ms,
            LeaseScope::Applications,
        )
    }

    /// Build a lease with an explicit resource scope.
    pub fn new_scoped(
        lease_id: String,
        owner_id: String,
        owner_name: String,
        namespace: String,
        issued_at_unix_ms: u64,
        expires_at_unix_ms: u64,
        scope: LeaseScope,
    ) -> Result<Self, LeaseError> {
        let lease = Self {
            schema_version: TEST_LEASE_SCHEMA_VERSION,
            scope,
            lease_id,
            owner_id,
            owner_name,
            namespace,
            state: TestLeaseState::Active,
            issued_at_unix_ms,
            expires_at_unix_ms,
            resources: BTreeSet::new(),
            placements: BTreeSet::new(),
            repositories: BTreeMap::new(),
            workloads_retired: false,
        };
        lease.validate()?;
        Ok(lease)
    }

    /// Whether the lease may still accept a mutation at `now_unix_ms`.
    pub fn is_active_at(&self, now_unix_ms: u64) -> bool {
        matches!(self.state, TestLeaseState::Active) && now_unix_ms < self.expires_at_unix_ms
    }

    /// Validate a deserialised or replicated record before accepting it.
    ///
    /// The state machine calls this when it applies an entry, so the
    /// verdict may depend only on the lease, never on the binary that's
    /// asking: it doesn't look at `schema_version`. Changing a rule here
    /// changes what a replica stores, which makes it a format change.
    pub fn validate(&self) -> Result<(), LeaseError> {
        if self.lease_id.is_empty() {
            return Err(LeaseError::InvalidId);
        }
        if self.owner_id.is_empty() || self.owner_name.is_empty() {
            return Err(LeaseError::InvalidOwner);
        }
        if !valid_test_namespace(&self.namespace) {
            return Err(LeaseError::InvalidNamespace);
        }
        if self.expires_at_unix_ms <= self.issued_at_unix_ms {
            return Err(LeaseError::InvalidExpiry);
        }
        match self.scope {
            LeaseScope::Applications
                if is_node_job_lease(&self.lease_id)
                    || self.namespace.starts_with("rbtest-node-") =>
            {
                return Err(LeaseError::InvalidScope);
            }
            LeaseScope::NodeJobs => {
                let suffix = self
                    .lease_id
                    .strip_prefix("node-jobs-")
                    .ok_or(LeaseError::InvalidScope)?;
                if suffix.len() != 32
                    || !suffix
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
                    || self.namespace != format!("rbtest-node-{suffix}")
                {
                    return Err(LeaseError::InvalidScope);
                }
            }
            _ => {}
        }
        if self.resources.iter().any(|resource| {
            matches!(resource, LeasedResource::Job { .. }) != (self.scope == LeaseScope::NodeJobs)
        }) {
            return Err(LeaseError::InvalidScope);
        }
        if self.resources.iter().any(|resource| match resource {
            LeasedResource::App { app_id } | LeasedResource::Job { job_id: app_id } => {
                app_id.namespace != self.namespace
            }
            LeasedResource::Namespace { name } => name != &self.namespace,
            LeasedResource::ApiToken { name, .. } => {
                !name.starts_with(&format!("{}-", self.namespace))
            }
        }) {
            return Err(LeaseError::NamespaceMismatch);
        }
        if self.placements.iter().any(|placement| {
            placement.node_id.0.is_empty()
                || !self.resources.contains(&LeasedResource::App {
                    app_id: placement.app_id.clone(),
                })
                || self.scope != LeaseScope::Applications
        }) {
            return Err(LeaseError::InvalidScope);
        }
        if self.placements.len() > MAX_LEASED_PLACEMENTS {
            return Err(LeaseError::ResourceLimit);
        }
        if (!self.repositories.is_empty() && self.scope != LeaseScope::Applications)
            || self
                .repositories
                .keys()
                .any(|name| !self.owns_repository_name(name))
            || (self.workloads_retired
                && (matches!(self.state, TestLeaseState::Active) || !self.placements.is_empty()))
        {
            return Err(LeaseError::InvalidScope);
        }
        if self.repositories.values().map(BTreeSet::len).sum::<usize>() > MAX_LEASED_PLACEMENTS {
            return Err(LeaseError::ResourceLimit);
        }
        if self.resource_count() > MAX_LEASED_RESOURCES {
            return Err(LeaseError::ResourceLimit);
        }
        Ok(())
    }

    /// Count workload, credential and repository resources under the common cap.
    pub fn resource_count(&self) -> usize {
        self.resources.len().saturating_add(self.repositories.len())
    }

    /// Whether this canonical repository path belongs beneath this lease's namespace.
    pub fn owns_repository_name(&self, repository: &str) -> bool {
        let Some((namespace, path)) = repository.split_once('/') else {
            return false;
        };
        namespace == self.namespace
            && repository.len() <= 255
            && path.split('/').all(|part| {
                !part.is_empty()
                    && part
                        .as_bytes()
                        .first()
                        .is_some_and(u8::is_ascii_alphanumeric)
                    && part
                        .as_bytes()
                        .last()
                        .is_some_and(u8::is_ascii_alphanumeric)
                    && part.bytes().all(|byte| {
                        byte.is_ascii_lowercase()
                            || byte.is_ascii_digit()
                            || matches!(byte, b'.' | b'_' | b'-')
                    })
            })
    }

    /// Attach a possible storage owner before bytes are accepted. A node-only
    /// replication claim may join an existing repository, never create one.
    pub fn attach_registry_writer(
        &mut self,
        repository: &str,
        node_id: u64,
        owner_id: Option<&str>,
        now_unix_ms: u64,
    ) -> Result<(), LeaseError> {
        if self.scope != LeaseScope::Applications || !self.owns_repository_name(repository) {
            return Err(LeaseError::NamespaceMismatch);
        }
        if let Some(owner_id) = owner_id {
            self.authorise_owner(owner_id, now_unix_ms)?;
        } else if !self.is_active_at(now_unix_ms) || !self.repositories.contains_key(repository) {
            return Err(LeaseError::NotActive);
        }
        let mut next = self.clone();
        next.repositories
            .entry(repository.into())
            .or_default()
            .insert(node_id);
        next.validate()?;
        *self = next;
        Ok(())
    }

    /// Recheck publication against the committed lease and its writer receipt.
    pub fn permits_registry_commit(
        &self,
        commit: &crate::pickle::types::ManifestCommit,
        now_unix_ms: u64,
    ) -> bool {
        commit.holder_nodes == BTreeSet::from([commit.manifest.pushed_by])
            && self.permits_registry_copy(
                &commit.manifest.repository,
                commit.manifest.pushed_by,
                now_unix_ms,
            )
    }

    /// Recheck that the exact repository writer still belongs to this active lease.
    pub fn permits_registry_copy(&self, repository: &str, node_id: u64, now_unix_ms: u64) -> bool {
        self.is_active_at(now_unix_ms)
            && self.owns_repository_name(repository)
            && self
                .repositories
                .get(repository)
                .is_some_and(|owners| owners.contains(&node_id))
    }

    /// Whether every possible storage node has confirmed repository retirement.
    pub fn registry_retirement_confirmed(&self) -> bool {
        self.repositories.is_empty()
            || (self.workloads_retired && self.repositories.values().all(BTreeSet::is_empty))
    }

    /// Validate a test credential before atomically attaching it in Raft.
    pub fn token_resource(
        &self,
        token: &crate::sesame::types::ApiToken,
        owner_id: &str,
        now_unix_ms: u64,
    ) -> Result<LeasedResource, LeaseError> {
        self.authorise_owner(owner_id, now_unix_ms)?;
        if self.scope != LeaseScope::Applications {
            return Err(LeaseError::InvalidScope);
        }
        let expires = token
            .expires_at
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok());
        if !token.name.starts_with(&format!("{}-", self.namespace))
            || token.role == crate::sesame::types::ApiRole::Admin
            || token.scope.namespaces.as_deref() != Some(std::slice::from_ref(&self.namespace))
            || expires.is_none_or(|expiry| {
                expiry <= std::time::Duration::from_millis(now_unix_ms)
                    || expiry > std::time::Duration::from_millis(self.expires_at_unix_ms)
            })
        {
            return Err(LeaseError::InvalidToken);
        }
        if self.resource_count() >= MAX_LEASED_RESOURCES {
            return Err(LeaseError::ResourceLimit);
        }
        Ok(LeasedResource::ApiToken {
            name: token.name.clone(),
            fingerprint: token_fingerprint(token),
        })
    }

    /// Check ownership and active lifetime before attaching a resource.
    pub fn authorise_owner(&self, owner_id: &str, now_unix_ms: u64) -> Result<(), LeaseError> {
        if self.owner_id != owner_id {
            return Err(LeaseError::WrongOwner);
        }
        if !self.is_active_at(now_unix_ms) {
            return Err(LeaseError::NotActive);
        }
        Ok(())
    }
}

/// Public fingerprint used to fence cleanup against a replaced credential.
pub fn token_fingerprint(token: &crate::sesame::types::ApiToken) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    Sha256::digest(&token.token_hash).into()
}

/// Return whether a namespace is reserved and safe for lease-wide cleanup.
pub fn valid_test_namespace(namespace: &str) -> bool {
    namespace.starts_with("rbtest-")
        && namespace.len() <= 63
        && namespace
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        && !namespace.ends_with('-')
}

/// A disposable image may only be used by its active owning application lease.
/// The supplied observation time is part of the caller's committed admission decision.
/// Ordinary images remain independent of test ownership.
pub fn authorise_image_references<'a>(
    images: impl IntoIterator<Item = &'a str>,
    lease: Option<(&TestLease, u64)>,
) -> Result<(), LeaseError> {
    for image in images {
        // An unparseable reference cannot resolve a repository in the image store.
        let Ok(reference) = crate::grill::image::ImageReference::parse(image) else {
            continue;
        };
        if !crate::pickle::lease::is_test_repository(&reference.repository) {
            continue;
        }
        if !lease.is_some_and(|(lease, now)| {
            lease.scope == LeaseScope::Applications
                && lease.is_active_at(now)
                && lease.owns_repository_name(&reference.repository)
                && lease.repositories.contains_key(&reference.repository)
        }) {
            return Err(LeaseError::ImageOwnership);
        }
    }
    Ok(())
}

/// Lease lifecycle or persistence failure.
#[derive(Debug, thiserror::Error)]
pub enum LeaseError {
    #[error("leased image requires its active application lease and a registered repository")]
    ImageOwnership,
    #[error("lease schema {found} is unsupported")]
    UnsupportedSchema { found: u32 },
    #[error("lease id is empty")]
    InvalidId,
    #[error("lease scope does not allow this identifier, namespace or resource kind")]
    InvalidScope,
    #[error("lease owner is empty")]
    InvalidOwner,
    #[error("lease namespace must be a DNS label beginning with rbtest-")]
    InvalidNamespace,
    #[error("lease expiry must be after its issue time")]
    InvalidExpiry,
    #[error("lease already exists")]
    AlreadyExists,
    #[error("lease namespace is already owned")]
    NamespaceOwned,
    #[error("too many active test leases")]
    TooManyLeases,
    #[error("lease not found")]
    NotFound,
    #[error("lease belongs to another principal")]
    WrongOwner,
    #[error("lease has an in-flight operation; retry cleanup later")]
    Busy,
    #[error("lease cleanup is waiting for runtime retirement acknowledgements")]
    CleanupPending,
    #[error("lease is expired or cleanup has started")]
    NotActive,
    #[error("app namespace does not match its lease")]
    NamespaceMismatch,
    #[error(
        "leased token must use its namespace prefix, a non-admin role, exactly its namespace scope and a positive lifetime within the lease"
    )]
    InvalidToken,
    #[error("lease resource limit reached")]
    ResourceLimit,
    #[error("local lease store exceeds 4 MiB")]
    StoreTooLarge,
    #[error("lease persistence is uncertain; reopen the store before further mutations")]
    PersistenceUncertain,
    #[error("lease persistence failed: {0}")]
    Persistence(std::io::Error),
    #[error("lease state is malformed: {0}")]
    Malformed(serde_json::Error),
    #[error("lease cleanup failed: {0}")]
    Cleanup(String),
    #[error("lease consensus write failed: {0}")]
    Consensus(String),
}

crate::error_chain::cause_from!(
    LeaseError::Persistence(std::io::Error),
    LeaseError::Malformed(serde_json::Error),
);

/// Whether the standalone store may hold `lease`: only one this binary's
/// schema wrote. The store is a node's own file, so its number is the
/// node's own business, unlike a lease in a Raft entry.
fn check_local_schema(lease: &TestLease) -> Result<(), LeaseError> {
    if lease.schema_version != TEST_LEASE_SCHEMA_VERSION {
        return Err(LeaseError::UnsupportedSchema {
            found: lease.schema_version,
        });
    }
    Ok(())
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct LocalLeaseFile {
    #[serde(default)]
    leases: BTreeMap<String, TestLease>,
}

#[derive(Debug)]
struct LocalLeaseInner {
    leases: BTreeMap<String, TestLease>,
    operation_locks: BTreeMap<String, Arc<Mutex<()>>>,
    path: Option<PathBuf>,
    persistence_uncertain: bool,
    #[cfg(test)]
    before_commit: Option<(
        tokio::sync::oneshot::Sender<()>,
        std::sync::mpsc::Receiver<()>,
    )>,
}

/// Proof that cleanup cannot overtake an in-flight standalone lease mutation.
///
/// Dropping this value lets the lease reaper proceed. The guard is deliberately
/// opaque: callers may keep it alive, but cannot mutate lease state through it.
pub struct LocalLeaseOperation {
    _guard: OwnedMutexGuard<()>,
}

/// Standalone Bun's durable lease store.
///
/// Cluster mode keeps the same records in Raft. This store covers a Bun
/// restart in standalone mode and also provides an in-memory test adapter.
#[derive(Clone, Debug)]
pub struct LocalLeaseStore {
    inner: Arc<Mutex<LocalLeaseInner>>,
}

impl LocalLeaseStore {
    /// Build an ephemeral store for embedded routers and unit tests.
    pub fn in_memory() -> Self {
        Self {
            inner: Arc::new(Mutex::new(LocalLeaseInner {
                leases: BTreeMap::new(),
                operation_locks: BTreeMap::new(),
                path: None,
                persistence_uncertain: false,
                #[cfg(test)]
                before_commit: None,
            })),
        }
    }

    /// Open a durable store, refusing malformed state rather than forgetting
    /// resources which may still be live.
    pub async fn open(path: PathBuf) -> Result<Self, LeaseError> {
        let leases = match tokio::fs::read(&path).await {
            Ok(bytes) if bytes.len() > MAX_LOCAL_LEASE_STORE_BYTES => {
                return Err(LeaseError::StoreTooLarge);
            }
            Ok(bytes) => serde_json::from_slice::<LocalLeaseFile>(&bytes)?.leases,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(error) => return Err(error.into()),
        };
        for lease in leases.values() {
            check_local_schema(lease)?;
            lease.validate()?;
        }
        if leases.len() > MAX_ACTIVE_TEST_LEASES {
            return Err(LeaseError::TooManyLeases);
        }
        let unique_namespaces: BTreeSet<&str> = leases
            .values()
            .map(|lease| lease.namespace.as_str())
            .collect();
        if unique_namespaces.len() != leases.len() {
            return Err(LeaseError::NamespaceOwned);
        }
        let operation_locks = leases
            .keys()
            .map(|lease_id| (lease_id.clone(), Arc::new(Mutex::new(()))))
            .collect();
        Ok(Self {
            inner: Arc::new(Mutex::new(LocalLeaseInner {
                leases,
                operation_locks,
                path: Some(path),
                persistence_uncertain: false,
                #[cfg(test)]
                before_commit: None,
            })),
        })
    }

    /// Insert a new lease and durably record it before returning.
    pub async fn create(&self, lease: TestLease) -> Result<(), LeaseError> {
        check_local_schema(&lease)?;
        lease.validate()?;
        let inner = Arc::clone(&self.inner).lock_owned().await;
        if inner.leases.contains_key(&lease.lease_id) {
            return Err(LeaseError::AlreadyExists);
        }
        if inner.leases.len() >= MAX_ACTIVE_TEST_LEASES {
            return Err(LeaseError::TooManyLeases);
        }
        if inner
            .leases
            .values()
            .any(|existing| existing.namespace == lease.namespace)
        {
            return Err(LeaseError::NamespaceOwned);
        }
        let lease_id = lease.lease_id.clone();
        let mut next = inner.leases.clone();
        next.insert(lease_id.clone(), lease);
        commit_leases(inner, next).await?;
        Ok(())
    }

    /// Read one current lease.
    pub async fn get(&self, lease_id: &str) -> Option<TestLease> {
        self.inner.lock().await.leases.get(lease_id).cloned()
    }

    /// Read a coherent ownership inventory, refusing uncertain persistence.
    pub async fn snapshot(&self) -> Result<BTreeMap<String, TestLease>, LeaseError> {
        let inner = self.inner.lock().await;
        if inner.persistence_uncertain {
            return Err(LeaseError::PersistenceUncertain);
        }
        Ok(inner.leases.clone())
    }

    /// Recheck a local publication while excluding lease cleanup until it persists.
    pub async fn begin_registry_commit(
        &self,
        lease_id: &str,
        commit: &crate::pickle::types::ManifestCommit,
        now_unix_ms: u64,
    ) -> Result<LocalLeaseOperation, LeaseError> {
        let operation_guard = self.operation_lock(lease_id).await?.lock_owned().await;
        let inner = self.inner.lock().await;
        if inner.persistence_uncertain {
            return Err(LeaseError::PersistenceUncertain);
        }
        let lease = inner.leases.get(lease_id).ok_or(LeaseError::NotFound)?;
        if !lease.permits_registry_commit(commit, now_unix_ms) {
            return Err(LeaseError::NotActive);
        }
        Ok(LocalLeaseOperation {
            _guard: operation_guard,
        })
    }

    /// Serialise local copy publication against lease cleanup and expiry.
    pub async fn begin_registry_copy(
        &self,
        copy: &crate::pickle::types::ImageCopyConfirmation,
    ) -> Result<LocalLeaseOperation, LeaseError> {
        let id = copy.lease_id.as_ref().ok_or(LeaseError::NotFound)?;
        let operation_guard = self.operation_lock(id).await?.lock_owned().await;
        let inner = self.inner.lock().await;
        if inner.persistence_uncertain {
            return Err(LeaseError::PersistenceUncertain);
        }
        let lease = inner.leases.get(id).ok_or(LeaseError::NotFound)?;
        if !lease.permits_registry_copy(&copy.repository, copy.node_id, copy.observed_at_unix_ms) {
            return Err(LeaseError::NotActive);
        }
        Ok(LocalLeaseOperation {
            _guard: operation_guard,
        })
    }

    /// Attach an app atomically with the durable lease record.
    pub async fn attach_app(
        &self,
        lease_id: &str,
        owner_id: &str,
        app_id: AppId,
        now_unix_ms: u64,
    ) -> Result<(), LeaseError> {
        self.begin_app_operation(lease_id, owner_id, vec![app_id], now_unix_ms)
            .await?;
        Ok(())
    }

    /// Durably attach all apps and prevent cleanup from overtaking their
    /// deployment. The caller keeps the returned guard until the agent closes
    /// its event channel.
    pub async fn begin_app_operation(
        &self,
        lease_id: &str,
        owner_id: &str,
        app_ids: Vec<AppId>,
        now_unix_ms: u64,
    ) -> Result<LocalLeaseOperation, LeaseError> {
        self.begin_workload_operation(
            lease_id,
            owner_id,
            app_ids,
            now_unix_ms,
            LeaseScope::Applications,
        )
        .await
    }

    /// Durably attach jobs before deployment and hold off cleanup until completion.
    pub async fn begin_job_operation(
        &self,
        lease_id: &str,
        owner_id: &str,
        job_ids: Vec<AppId>,
        now_unix_ms: u64,
    ) -> Result<LocalLeaseOperation, LeaseError> {
        self.begin_workload_operation(
            lease_id,
            owner_id,
            job_ids,
            now_unix_ms,
            LeaseScope::NodeJobs,
        )
        .await
    }

    async fn begin_workload_operation(
        &self,
        lease_id: &str,
        owner_id: &str,
        app_ids: Vec<AppId>,
        now_unix_ms: u64,
        scope: LeaseScope,
    ) -> Result<LocalLeaseOperation, LeaseError> {
        let operation_lock = self.operation_lock(lease_id).await?;
        let operation_guard = operation_lock.lock_owned().await;
        let inner = Arc::clone(&self.inner).lock_owned().await;
        let mut next = inner.leases.clone();
        let lease = next.get_mut(lease_id).ok_or(LeaseError::NotFound)?;
        lease.authorise_owner(owner_id, now_unix_ms)?;
        if lease.scope != scope {
            return Err(LeaseError::InvalidScope);
        }
        let resources: BTreeSet<_> = app_ids
            .into_iter()
            .map(|app_id| {
                if app_id.namespace != lease.namespace {
                    Err(LeaseError::NamespaceMismatch)
                } else {
                    Ok(match scope {
                        LeaseScope::Applications => LeasedResource::App { app_id },
                        LeaseScope::NodeJobs => LeasedResource::Job { job_id: app_id },
                    })
                }
            })
            .collect::<Result<_, _>>()?;
        let additional = resources.difference(&lease.resources).count();
        if lease.resource_count().saturating_add(additional) > MAX_LEASED_RESOURCES {
            return Err(LeaseError::ResourceLimit);
        }
        lease.resources.extend(resources);
        commit_leases(inner, next).await?;
        Ok(LocalLeaseOperation {
            _guard: operation_guard,
        })
    }

    /// Persist a repository writer before accepting bytes on a standalone node.
    pub async fn register_registry_writer(
        &self,
        lease_id: &str,
        repository: &str,
        node_id: u64,
        owner_id: Option<&str>,
        now_unix_ms: u64,
    ) -> Result<(), LeaseError> {
        let inner = Arc::clone(&self.inner).lock_owned().await;
        let mut next = inner.leases.clone();
        next.get_mut(lease_id)
            .ok_or(LeaseError::NotFound)?
            .attach_registry_writer(repository, node_id, owner_id, now_unix_ms)?;
        commit_leases(inner, next).await
    }

    /// Persist the reaper's confirmation after every local workload retires.
    /// Call only while holding the lease's cleanup operation guard.
    pub async fn confirm_workloads_retired(&self, lease_id: &str) -> Result<(), LeaseError> {
        let inner = Arc::clone(&self.inner).lock_owned().await;
        let mut next = inner.leases.clone();
        let lease = next.get_mut(lease_id).ok_or(LeaseError::NotFound)?;
        if !matches!(lease.state, TestLeaseState::Cleaning { .. }) || !lease.placements.is_empty() {
            return Err(LeaseError::CleanupPending);
        }
        lease.workloads_retired = true;
        commit_leases(inner, next).await
    }

    /// Record confirmed local upload/metadata retirement for one exact repository.
    pub async fn record_registry_retirement(
        &self,
        lease_id: &str,
        repository: &str,
        node_id: u64,
    ) -> Result<(), LeaseError> {
        let inner = Arc::clone(&self.inner).lock_owned().await;
        let mut next = inner.leases.clone();
        let lease = next.get_mut(lease_id).ok_or(LeaseError::NotFound)?;
        if !matches!(lease.state, TestLeaseState::Cleaning { .. }) || !lease.workloads_retired {
            return Err(LeaseError::CleanupPending);
        }
        lease
            .repositories
            .get_mut(repository)
            .ok_or(LeaseError::NotFound)?
            .remove(&node_id);
        commit_leases(inner, next).await
    }

    /// Extend an active lease without letting a caller revive an expired one.
    pub async fn renew(
        &self,
        lease_id: &str,
        owner_id: &str,
        now_unix_ms: u64,
        expires_at_unix_ms: u64,
    ) -> Result<TestLease, LeaseError> {
        let inner = Arc::clone(&self.inner).lock_owned().await;
        let mut next = inner.leases.clone();
        let lease = next.get_mut(lease_id).ok_or(LeaseError::NotFound)?;
        lease.authorise_owner(owner_id, now_unix_ms)?;
        if expires_at_unix_ms <= now_unix_ms {
            return Err(LeaseError::InvalidExpiry);
        }
        lease.expires_at_unix_ms = expires_at_unix_ms;
        let result = lease.clone();
        commit_leases(inner, next).await?;
        Ok(result)
    }

    /// Mark a lease for cleanup. Repeated calls resume the same cleanup.
    pub async fn begin_cleanup(
        &self,
        lease_id: &str,
        owner_id: Option<&str>,
    ) -> Result<TestLease, LeaseError> {
        let (lease, _operation) = self.begin_cleanup_operation(lease_id, owner_id).await?;
        Ok(lease)
    }

    async fn begin_cleanup_operation(
        &self,
        lease_id: &str,
        owner_id: Option<&str>,
    ) -> Result<(TestLease, LocalLeaseOperation), LeaseError> {
        let operation_lock = self.operation_lock(lease_id).await?;
        let operation_guard = operation_lock
            .try_lock_owned()
            .map_err(|_| LeaseError::Busy)?;
        let inner = Arc::clone(&self.inner).lock_owned().await;
        let mut next = inner.leases.clone();
        let lease = next.get_mut(lease_id).ok_or(LeaseError::NotFound)?;
        if owner_id.is_some_and(|owner_id| owner_id != lease.owner_id) {
            return Err(LeaseError::WrongOwner);
        }
        let attempts = match lease.state {
            TestLeaseState::Active => 1,
            TestLeaseState::Cleaning { attempts, .. } => attempts.saturating_add(1),
        };
        lease.state = TestLeaseState::Cleaning {
            attempts,
            last_error: None,
        };
        let result = lease.clone();
        commit_leases(inner, next).await?;
        Ok((
            result,
            LocalLeaseOperation {
                _guard: operation_guard,
            },
        ))
    }

    /// Retain an inconclusive cleanup for the next reaper attempt.
    pub async fn cleanup_failed(&self, lease_id: &str, reason: &str) -> Result<(), LeaseError> {
        let inner = Arc::clone(&self.inner).lock_owned().await;
        let mut next = inner.leases.clone();
        let lease = next.get_mut(lease_id).ok_or(LeaseError::NotFound)?;
        let attempts = match lease.state {
            TestLeaseState::Cleaning { attempts, .. } => attempts,
            TestLeaseState::Active => return Err(LeaseError::NotActive),
        };
        lease.state = TestLeaseState::Cleaning {
            attempts,
            last_error: Some(reason.chars().take(512).collect()),
        };
        commit_leases(inner, next).await?;
        Ok(())
    }

    /// Delete a lease only after its caller confirmed cleanup.
    pub async fn finish_cleanup(&self, lease_id: &str) -> Result<(), LeaseError> {
        let inner = Arc::clone(&self.inner).lock_owned().await;
        let lease = inner.leases.get(lease_id).ok_or(LeaseError::NotFound)?;
        if !matches!(lease.state, TestLeaseState::Cleaning { .. }) {
            return Err(LeaseError::NotActive);
        }
        if !lease.registry_retirement_confirmed() {
            return Err(LeaseError::CleanupPending);
        }
        let mut next = inner.leases.clone();
        next.remove(lease_id);
        commit_leases(inner, next).await?;
        Ok(())
    }

    /// Active expired and interrupted-cleanup records which the reaper owns.
    pub async fn due_for_cleanup(&self, now_unix_ms: u64) -> Vec<String> {
        self.inner
            .lock()
            .await
            .leases
            .values()
            .filter(|lease| {
                lease.expires_at_unix_ms <= now_unix_ms
                    || matches!(lease.state, TestLeaseState::Cleaning { .. })
            })
            .map(|lease| lease.lease_id.clone())
            .collect()
    }

    async fn operation_lock(&self, lease_id: &str) -> Result<Arc<Mutex<()>>, LeaseError> {
        self.inner
            .lock()
            .await
            .operation_locks
            .get(lease_id)
            .cloned()
            .ok_or(LeaseError::NotFound)
    }
}

impl Default for LocalLeaseStore {
    fn default() -> Self {
        Self::in_memory()
    }
}

// Move the guard into the blocking transaction: cancelling its caller must not
// release ownership while a rename can still publish the previous snapshot.
async fn commit_leases(
    mut inner: OwnedMutexGuard<LocalLeaseInner>,
    next: BTreeMap<String, TestLease>,
) -> Result<(), LeaseError> {
    if inner.persistence_uncertain {
        return Err(LeaseError::PersistenceUncertain);
    }
    tokio::task::spawn_blocking(move || {
        #[cfg(test)]
        if let Some((entered, release)) = inner.before_commit.take() {
            let _ = entered.send(());
            let _ = release.recv();
        }
        if let Err(error) = persist_leases(inner.path.as_deref(), &next) {
            // A directory-sync error can occur after rename. Keep the last
            // acknowledged view, but never overwrite possibly newer disk state.
            inner.persistence_uncertain = true;
            return Err(error);
        }
        inner.operation_locks.retain(|id, _| next.contains_key(id));
        for id in next.keys() {
            inner
                .operation_locks
                .entry(id.clone())
                .or_insert_with(|| Arc::new(Mutex::new(())));
        }
        inner.leases = next;
        Ok(())
    })
    .await
    .map_err(|error| {
        LeaseError::Persistence(std::io::Error::other(format!(
            "lease write task failed: {error}"
        )))
    })?
}

fn persist_leases(
    path: Option<&Path>,
    leases: &BTreeMap<String, TestLease>,
) -> Result<(), LeaseError> {
    let Some(path) = path else {
        return Ok(());
    };
    let bytes = serde_json::to_vec_pretty(&LocalLeaseFile {
        leases: leases.clone(),
    })?;
    if bytes.len() > MAX_LOCAL_LEASE_STORE_BYTES {
        return Err(LeaseError::StoreTooLarge);
    }
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)?;
    }
    crate::sesame::identity::atomic_write_mode(path, &bytes, Some(0o600))?;
    Ok(())
}

/// Current wall-clock time for lease API and reaper decisions.
pub fn now_unix_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

/// Reclaim one standalone lease, retaining its durable record on uncertainty.
pub async fn cleanup_local_lease(
    store: &LocalLeaseStore,
    cmd_tx: &tokio::sync::mpsc::Sender<crate::bun::agent::AgentCommand>,
    jobs: Option<&crate::bun::task_array_leader::TaskArrayService>,
    lease_id: &str,
    owner_id: Option<&str>,
) -> Result<(), LeaseError> {
    let (lease, _operation) = store.begin_cleanup_operation(lease_id, owner_id).await?;
    for resource in lease.resources {
        match resource {
            LeasedResource::Job { job_id } => {
                let result = match jobs {
                    Some(service) => tokio::time::timeout(
                        CLEANUP_STEP_TIMEOUT,
                        retire_local_job(service, &job_id),
                    )
                    .await
                    .unwrap_or_else(|_| Err("job cleanup timed out".into())),
                    None => Err("job cleanup needs this node's task arrays".into()),
                };
                if let Err(reason) = result {
                    store.cleanup_failed(lease_id, &reason).await?;
                    return Err(LeaseError::Cleanup(reason));
                }
            }
            LeasedResource::App { app_id } => {
                // The agent refuses to stop a workload a deploy still owns,
                // so wait for that deploy inside the step's budget.
                let cleanup = async {
                    loop {
                        let (response_tx, response_rx) = tokio::sync::oneshot::channel();
                        cmd_tx
                            .send(crate::bun::agent::AgentCommand::RetireTestResources {
                                app_name: app_id.name.clone(),
                                namespace: app_id.namespace.clone(),
                                response: response_tx,
                            })
                            .await
                            .map_err(|_| {
                                LeaseError::Cleanup("agent command channel is closed".to_string())
                            })?;
                        let result = response_rx.await.map_err(|_| {
                            LeaseError::Cleanup("agent dropped the cleanup response".to_string())
                        })?;
                        if !matches!(result, Err(crate::bun::BunError::WorkloadBusy { .. })) {
                            return Ok::<_, LeaseError>(result);
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    }
                };
                let result = tokio::time::timeout(CLEANUP_STEP_TIMEOUT, cleanup).await;
                match result {
                    Ok(Ok(Ok(()))) | Ok(Ok(Err(crate::bun::BunError::AppNotFound { .. }))) => {}
                    Ok(Ok(Err(error))) => {
                        let reason = error.to_string();
                        store.cleanup_failed(lease_id, &reason).await?;
                        return Err(LeaseError::Cleanup(reason));
                    }
                    Ok(Err(error)) => {
                        store.cleanup_failed(lease_id, &error.to_string()).await?;
                        return Err(error);
                    }
                    Err(_) => {
                        let reason = "agent cleanup timed out";
                        store.cleanup_failed(lease_id, reason).await?;
                        return Err(LeaseError::Cleanup(reason.to_string()));
                    }
                }
            }
            LeasedResource::ApiToken { .. } => {
                let reason = "API token cleanup requires a council";
                store.cleanup_failed(lease_id, reason).await?;
                return Err(LeaseError::Cleanup(reason.into()));
            }
            LeasedResource::Namespace { .. } => {
                // Standalone namespace specs are validation input rather than
                // durable agent state. Cluster mode removes its Raft record.
            }
        }
    }
    if !lease.repositories.is_empty() && !lease.workloads_retired {
        store.confirm_workloads_retired(lease_id).await?;
    }
    store.finish_cleanup(lease_id).await
}

/// The writes that stop a leased job for good: cancel every unsettled
/// deployment that owns it (which cancels its runs), then stop and forget its
/// definition (which cancels any later runs and its schedule).
fn job_retirement_writes(
    arrays: &crate::meat::task_array_store::TaskArrays,
    job_id: &AppId,
    now_epoch_secs: u64,
) -> Vec<crate::meat::task_array_store::TaskArrayWrite> {
    use crate::meat::task_array_store::TaskArrayWrite;
    let mut writes: Vec<_> = arrays
        .deployments()
        .filter(|(_, record)| {
            !record.completed
                && !record.cancelled()
                && record.config.job.get(&job_id.name).is_some_and(|spec| {
                    spec.namespace.as_deref().unwrap_or("default") == job_id.namespace
                })
        })
        .map(|(operation_id, _)| TaskArrayWrite::DeployCancel {
            operation_id: operation_id.to_string(),
            now_epoch_secs,
        })
        .collect();
    if arrays
        .jobs()
        .definition(&job_id.namespace, &job_id.name)
        .is_some()
    {
        writes.push(TaskArrayWrite::StopDefinition {
            name: job_id.name.clone(),
            namespace: job_id.namespace.clone(),
            forget: true,
            now_epoch_secs,
        });
    }
    writes
}

/// Stop and forget one leased job on a standalone node.
async fn retire_local_job(
    service: &crate::bun::task_array_leader::TaskArrayService,
    job_id: &AppId,
) -> Result<(), String> {
    // Admission, cancellation and stops share the standalone apply gate.
    let _gate = service.apply_gate.clone().lock_owned().await;
    retire_job(
        job_id,
        || async {
            crate::bun::task_array_leader::read_standalone(service)
                .await
                .into()
        },
        |write| async move {
            crate::bun::task_array_leader::write_standalone(service, write)
                .await
                .map(|_| ())
                .map_err(|error| error.to_string())
        },
    )
    .await
}

/// Stop and forget one leased job through `read` and `write`, tolerating
/// anyone else who retires it at the same time.
///
/// Two cleanups of one lease can overlap: a client's `DELETE` and the lease
/// reaper both pick up a lease in `Cleaning` (#3117). Each builds its writes
/// from its own snapshot, so the second `StopDefinition { forget }` finds no
/// definition and fails. A prune can also drop a one-off definition between
/// the snapshot and the write. Either way the job is already retired, which
/// is all this function promises. So a failed write re-reads the state and
/// fails only if that write is still needed.
async fn retire_job<E, Read, ReadFuture, Write, WriteFuture>(
    job_id: &AppId,
    read: Read,
    write: Write,
) -> Result<(), E>
where
    Read: Fn() -> ReadFuture,
    ReadFuture: std::future::Future<
            Output = crate::council::types::Shared<crate::meat::task_array_store::TaskArrays>,
        >,
    Write: Fn(crate::meat::task_array_store::TaskArrayWrite) -> WriteFuture,
    WriteFuture: std::future::Future<Output = Result<(), E>>,
{
    let now = crate::meat::batch_ids::epoch_now_secs();
    let arrays = read().await;
    for step in job_retirement_writes(&arrays, job_id, now) {
        if let Err(error) = write(step.clone()).await {
            let fresh = read().await;
            if job_retirement_writes(&fresh, job_id, now).contains(&step) {
                return Err(error);
            }
        }
    }
    Ok(())
}

/// Reclaim one replicated lease through Raft. Every step is idempotent; a
/// leader failure leaves `Cleaning` plus the complete resource list for its
/// successor to resume.
pub async fn cleanup_cluster_lease(
    council: &crate::council::CouncilNode,
    lease_id: &str,
    owner_id: Option<&str>,
) -> Result<(), LeaseError> {
    let before = council.desired_state().await;
    let lease = before
        .test_leases
        .get(lease_id)
        .ok_or(LeaseError::NotFound)?;
    if owner_id.is_some_and(|owner_id| owner_id != lease.owner_id) {
        return Err(LeaseError::WrongOwner);
    }
    if let Err(error) = write_cluster_lease_request(
        council,
        crate::council::RaftRequest::TestLeaseBeginCleanup {
            lease_id: lease_id.to_string(),
        },
    )
    .await
    {
        if !council
            .desired_state()
            .await
            .test_leases
            .contains_key(lease_id)
        {
            return Ok(());
        }
        return Err(error);
    }
    // Re-read after BeginCleanup commits. The `before` snapshot was taken
    // ahead of that write, so a resource attached in the window between the
    // snapshot and the commit is missing from it. BeginCleanup moves the lease
    // to `Cleaning`, which blocks any further attach, so this fresh view is the
    // final, authoritative owned set. Iterating the stale snapshot instead
    // would leak the raced resource forever.
    let after = council.desired_state().await;
    let resources = match after.test_leases.get(lease_id) {
        Some(lease) => lease.resources.clone(),
        None => return Ok(()),
    };
    for resource in &resources {
        match resource {
            LeasedResource::Job { job_id } => {
                if let Err(error) = retire_job(
                    job_id,
                    || async { council.desired_state().await.task_arrays },
                    |write| {
                        write_cluster_lease_request(
                            council,
                            crate::council::RaftRequest::TaskArray(Box::new(write)),
                        )
                    },
                )
                .await
                {
                    record_cluster_cleanup_failure(council, lease_id, &error).await;
                    return Err(error);
                }
            }
            LeasedResource::ApiToken { name, fingerprint } => {
                if let Err(error) = write_cluster_lease_request(
                    council,
                    crate::council::RaftRequest::TestLeaseRevokeApiToken {
                        lease_id: lease_id.to_string(),
                        name: name.clone(),
                        fingerprint: *fingerprint,
                    },
                )
                .await
                {
                    record_cluster_cleanup_failure(council, lease_id, &error).await;
                    return Err(error);
                }
            }
            LeasedResource::App { app_id } => {
                if let Err(error) = write_cluster_lease_request(
                    council,
                    crate::council::RaftRequest::TestLeaseAppDelete {
                        lease_id: lease_id.to_string(),
                        app_id: app_id.clone(),
                    },
                )
                .await
                {
                    record_cluster_cleanup_failure(council, lease_id, &error).await;
                    return Err(error);
                }
            }
            LeasedResource::Namespace { name } => {
                if let Err(error) = write_cluster_lease_request(
                    council,
                    crate::council::RaftRequest::TestLeaseNamespaceDelete {
                        lease_id: lease_id.to_string(),
                        name: name.clone(),
                    },
                )
                .await
                {
                    record_cluster_cleanup_failure(council, lease_id, &error).await;
                    return Err(error);
                }
            }
        }
    }
    if council
        .desired_state()
        .await
        .test_leases
        .get(lease_id)
        .is_some_and(|lease| !lease.placements.is_empty())
    {
        return Err(LeaseError::CleanupPending);
    }
    // A cancelled deployment still owns its job until the leader settles it,
    // and one that committed after the read above has a definition to stop.
    // Either way a later attempt finishes the job.
    let settled = council.desired_state().await;
    if resources.iter().any(|resource| match resource {
        LeasedResource::Job { job_id } => {
            settled
                .task_arrays
                .deployment_owner(&job_id.name, &job_id.namespace)
                .is_some()
                || settled
                    .task_arrays
                    .jobs()
                    .definition(&job_id.namespace, &job_id.name)
                    .is_some()
        }
        _ => false,
    }) {
        return Err(LeaseError::CleanupPending);
    }
    if council
        .desired_state()
        .await
        .test_leases
        .get(lease_id)
        .is_some_and(|lease| !lease.repositories.is_empty() && !lease.workloads_retired)
    {
        write_cluster_lease_request(
            council,
            crate::council::RaftRequest::TestLeaseWorkloadsRetired {
                lease_id: lease_id.into(),
            },
        )
        .await?;
    }
    // Storage retirement is asynchronous, just like placement retirement.
    // BeginCleanup fences new writers, so outstanding receipts can only shrink.
    if council
        .desired_state()
        .await
        .test_leases
        .get(lease_id)
        .is_some_and(|lease| !lease.registry_retirement_confirmed())
    {
        return Err(LeaseError::CleanupPending);
    }
    let result = write_cluster_lease_request(
        council,
        crate::council::RaftRequest::TestLeaseFinishCleanup {
            lease_id: lease_id.to_string(),
        },
    )
    .await;
    if result.is_err()
        && !council
            .desired_state()
            .await
            .test_leases
            .contains_key(lease_id)
    {
        return Ok(());
    }
    if let Err(error) = &result {
        record_cluster_cleanup_failure(council, lease_id, error).await;
    }
    result
}

async fn record_cluster_cleanup_failure(
    council: &crate::council::CouncilNode,
    lease_id: &str,
    error: &LeaseError,
) {
    let _ = write_cluster_lease_request(
        council,
        crate::council::RaftRequest::TestLeaseCleanupFailed {
            lease_id: lease_id.to_string(),
            reason: error.to_string().chars().take(512).collect(),
        },
    )
    .await;
}

async fn write_cluster_lease_request(
    council: &crate::council::CouncilNode,
    request: crate::council::RaftRequest,
) -> Result<(), LeaseError> {
    let response = tokio::time::timeout(CLEANUP_STEP_TIMEOUT, council.write(request))
        .await
        .map_err(|_| LeaseError::Consensus("consensus write timed out".to_string()))?;
    match response {
        Ok(crate::council::CouncilResponse::Refused { reason }) => {
            Err(LeaseError::Consensus(reason))
        }
        Ok(_) => Ok(()),
        Err(error) => Err(LeaseError::Consensus(error.to_string())),
    }
}

/// Start the node-local expiry reaper. Cancellation stops new attempts but
/// leaves any incomplete record durable for the next Bun process.
pub fn spawn_local_lease_reaper(
    store: LocalLeaseStore,
    cmd_tx: tokio::sync::mpsc::Sender<crate::bun::agent::AgentCommand>,
    jobs: Option<Arc<crate::bun::task_array_leader::TaskArrayService>>,
    shutdown: tokio_util::sync::CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(1));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => return,
                _ = interval.tick() => {}
            }
            for lease_id in store.due_for_cleanup(now_unix_millis()).await {
                if let Err(error) =
                    cleanup_local_lease(&store, &cmd_tx, jobs.as_deref(), &lease_id, None).await
                {
                    crate::diag!("bun: test lease {lease_id} cleanup deferred: {error}");
                }
            }
        }
    })
}

/// Start one reaper on every cluster node. Only the current Raft leader acts;
/// leadership transfer therefore resumes persisted cleanup automatically.
pub fn spawn_cluster_lease_reaper(
    council: Arc<crate::council::CouncilNode>,
    shutdown: tokio_util::sync::CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(1));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => return,
                _ = interval.tick() => {}
            }
            if !council.is_leader().await {
                continue;
            }
            let now = now_unix_millis();
            let leases = council.desired_state().await.test_leases;
            let due: Vec<String> = leases
                .values()
                .filter(|lease| {
                    lease.expires_at_unix_ms <= now
                        || matches!(lease.state, TestLeaseState::Cleaning { .. })
                })
                .map(|lease| lease.lease_id.clone())
                .collect();
            // An owner still running when its lease expires loses what the
            // lease held: say so once, when the reaper takes it (#1527).
            for lease in leases.values().filter(|lease| {
                lease.expires_at_unix_ms <= now && matches!(lease.state, TestLeaseState::Active)
            }) {
                crate::diag!(
                    "bun: test lease {} expired {} ms ago; reclaiming it and everything it holds",
                    lease.lease_id,
                    now - lease.expires_at_unix_ms
                );
            }
            for lease_id in due {
                if let Err(error) = cleanup_cluster_lease(&council, &lease_id, None).await
                    && !matches!(error, LeaseError::CleanupPending)
                {
                    crate::diag!("bun: cluster test lease {lease_id} cleanup deferred: {error}");
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// How long a test waits for the expiry reaper, whose first tick is
    /// immediate: one in-memory or file pass, so only a hang fails (#2955).
    const REAPER_HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(30);

    fn lease(id: &str, now: u64, expires: u64) -> TestLease {
        TestLease::new(
            id.to_string(),
            "token:ci".to_string(),
            "ci".to_string(),
            format!("rbtest-{id}"),
            now,
            expires,
        )
        .unwrap()
    }

    #[test]
    fn repository_admission_validates_owner_namespace_expiry_and_shared_limits() {
        let original = lease("run1", 10, 100);
        for repository in [
            "rbtest-run2/web",
            "rbtest-run1",
            "rbtest-run1/../web",
            "rbtest-run1//web",
            "rbtest-run1/%77eb",
            "rbtest-run1/Web",
            "rbtest-run1/web/",
        ] {
            let mut record = original.clone();
            assert!(
                record
                    .attach_registry_writer(repository, 1, Some("token:ci"), 20)
                    .is_err()
            );
            assert_eq!(record, original);
        }
        for (owner, now) in [(Some("other"), 20), (Some("token:ci"), 100), (None, 20)] {
            let mut record = original.clone();
            assert!(
                record
                    .attach_registry_writer("rbtest-run1/web", 1, owner, now)
                    .is_err()
            );
            assert_eq!(record, original);
        }
        let mut record = original;
        record
            .attach_registry_writer("rbtest-run1/team/web", 1, Some("token:ci"), 20)
            .unwrap();
        record
            .attach_registry_writer("rbtest-run1/team/web", 2, None, 20)
            .unwrap();
        assert_eq!(
            record.repositories["rbtest-run1/team/web"],
            BTreeSet::from([1, 2])
        );
        assert_eq!(record.resource_count(), 1);
        for index in 0..MAX_LEASED_RESOURCES - 1 {
            record.resources.insert(LeasedResource::App {
                app_id: AppId::new(format!("app-{index}"), "rbtest-run1"),
            });
        }
        let full = record.clone();
        assert!(
            record
                .attach_registry_writer("rbtest-run1/extra", 1, Some("token:ci"), 20)
                .is_err()
        );
        assert_eq!(record, full);
        record
            .attach_registry_writer("rbtest-run1/team/web", 3, Some("token:ci"), 20)
            .unwrap();
        record.workloads_retired = true;
        assert!(
            record.validate().is_err(),
            "an active lease cannot already have retired workloads"
        );
    }

    #[tokio::test]
    async fn local_registry_receipts_survive_reload_and_block_early_completion() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("leases.json");
        let store = LocalLeaseStore::open(path.clone()).await.unwrap();
        store.create(lease("run1", 10, 100)).await.unwrap();
        store
            .register_registry_writer("run1", "rbtest-run1/web", 1, Some("token:ci"), 20)
            .await
            .unwrap();
        drop(store);
        let store = LocalLeaseStore::open(path.clone()).await.unwrap();
        assert_eq!(
            store.get("run1").await.unwrap().repositories["rbtest-run1/web"],
            BTreeSet::from([1])
        );
        store.begin_cleanup("run1", None).await.unwrap();
        assert!(store.finish_cleanup("run1").await.is_err());
        assert!(
            store
                .record_registry_retirement("run1", "rbtest-run1/web", 1)
                .await
                .is_err()
        );
        store.confirm_workloads_retired("run1").await.unwrap();
        assert!(
            store
                .register_registry_writer("run1", "rbtest-run1/web", 2, Some("token:ci"), 20)
                .await
                .is_err()
        );
        assert!(store.finish_cleanup("run1").await.is_err());
        store
            .record_registry_retirement("run1", "rbtest-run1/web", 1)
            .await
            .unwrap();
        drop(store);
        let store = LocalLeaseStore::open(path.clone()).await.unwrap();
        store.finish_cleanup("run1").await.unwrap();
        assert!(
            LocalLeaseStore::open(path.clone())
                .await
                .unwrap()
                .get("run1")
                .await
                .is_none()
        );
    }

    fn node_job_lease(now: u64, expires: u64) -> TestLease {
        let suffix = "a123456789abcdefa123456789abcdef";
        TestLease::new_scoped(
            format!("node-jobs-{suffix}"),
            "token:ci".into(),
            "ci".into(),
            format!("rbtest-node-{suffix}"),
            now,
            expires,
            LeaseScope::NodeJobs,
        )
        .unwrap()
    }

    #[test]
    fn node_job_lease_reserves_its_namespace_and_resource_kind() {
        let mut record = node_job_lease(10, 20);
        record.resources.insert(LeasedResource::App {
            app_id: AppId::new("web", &record.namespace),
        });
        assert!(matches!(record.validate(), Err(LeaseError::InvalidScope)));
        record.resources.clear();
        record.scope = LeaseScope::Applications;
        assert!(matches!(record.validate(), Err(LeaseError::InvalidScope)));
        record.lease_id = "ordinary".into();
        assert!(matches!(record.validate(), Err(LeaseError::InvalidScope)));
        let mut record = node_job_lease(10, 20);
        record.namespace.push('a');
        assert!(matches!(record.validate(), Err(LeaseError::InvalidScope)));
        let mut record = lease("ordinary", 10, 20);
        record.resources.insert(LeasedResource::Job {
            job_id: AppId::new("batch", &record.namespace),
        });
        assert!(matches!(record.validate(), Err(LeaseError::InvalidScope)));
    }

    /// A volatile standalone task-array service holding one leased job's
    /// definition and an unsettled deployment of another.
    async fn leased_job_arrays(
        namespace: &str,
    ) -> std::sync::Arc<crate::bun::task_array_leader::TaskArrayService> {
        use crate::bun::task_array_leader::{TaskArrayService, write_standalone};
        use crate::meat::task_array_store::TaskArrayWrite;
        let service = std::sync::Arc::new(TaskArrayService::with_timings(
            None,
            std::time::Duration::from_millis(10),
            std::time::Duration::from_secs(30),
        ));
        let spec: crate::config::job::JobSpec =
            toml::from_str("image = 'app:v1'\ncommand = ['true']\n").unwrap();
        let mut definition = crate::meat::job::JobDefinition::from_spec(spec.clone());
        definition.template.namespace = Some(namespace.into());
        write_standalone(
            &service,
            TaskArrayWrite::Job(Box::new(crate::meat::job::JobWrite::Put {
                name: "cron".into(),
                namespace: namespace.into(),
                definition: Box::new(definition),
                trigger: None,
                now_epoch_secs: 1,
            })),
        )
        .await
        .unwrap();
        let mut config = crate::config::Config::default();
        let mut queued = spec;
        queued.namespace = Some(namespace.into());
        config.job.insert("queued".into(), queued);
        write_standalone(
            &service,
            TaskArrayWrite::DeployBegin {
                operation_id: "a".repeat(32),
                config: Box::new(config),
                declared_images: Default::default(),
                now_epoch_secs: 1,
            },
        )
        .await
        .unwrap();
        service
    }

    /// A job lease's cleanup stops its jobs on the common lifecycle: the
    /// unsettled deployment is cancelled and the definition forgotten, so
    /// nothing in the lease namespace can start again.
    #[tokio::test]
    async fn node_job_cleanup_stops_and_forgets_its_jobs_in_the_task_arrays() {
        let dir = tempfile::tempdir().unwrap();
        let store = LocalLeaseStore::open(dir.path().join("node-test-leases.json"))
            .await
            .unwrap();
        let record = node_job_lease(10, 100);
        let id = record.lease_id.clone();
        let namespace = record.namespace.clone();
        store.create(record).await.unwrap();
        drop(
            store
                .begin_job_operation(
                    &id,
                    "token:ci",
                    vec![
                        AppId::new("cron", &namespace),
                        AppId::new("queued", &namespace),
                    ],
                    20,
                )
                .await
                .unwrap(),
        );
        let service = leased_job_arrays(&namespace).await;
        let (tx, _rx) = tokio::sync::mpsc::channel(4);

        cleanup_local_lease(&store, &tx, Some(&service), &id, None)
            .await
            .unwrap();

        assert!(store.get(&id).await.is_none());
        let arrays = crate::bun::task_array_leader::read_standalone(&service).await;
        assert!(arrays.jobs().definition(&namespace, "cron").is_none());
        let (_, deployment) = arrays.deployments().next().unwrap();
        assert!(deployment.cancelled());
    }

    /// Read and write one standalone task-array service, as a cleanup does,
    /// for driving [`retire_job`] directly.
    async fn standalone_write(
        service: &crate::bun::task_array_leader::TaskArrayService,
        write: crate::meat::task_array_store::TaskArrayWrite,
    ) -> Result<(), String> {
        crate::bun::task_array_leader::write_standalone(service, write)
            .await
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    /// The client's `DELETE` and the lease reaper can clean one lease at the
    /// same time (#3117). Both read the job before either writes, so both
    /// send the same stop; the second finds the definition gone. Both still
    /// succeed, because the job is retired either way.
    #[tokio::test]
    async fn two_overlapping_retirements_of_one_job_both_succeed() {
        let namespace = "lease-race";
        let service = leased_job_arrays(namespace).await;
        let read = || async {
            crate::bun::task_array_leader::read_standalone(&service)
                .await
                .into()
        };
        // Yield before each write, so the two retirements interleave: both
        // snapshots come first, then both writes.
        let write = |step| {
            let service = &service;
            async move {
                tokio::task::yield_now().await;
                standalone_write(service, step).await
            }
        };
        for name in ["cron", "queued"] {
            let job_id = AppId::new(name, namespace);
            let (first, second) = tokio::join!(
                retire_job(&job_id, read, write),
                retire_job(&job_id, read, write)
            );
            assert_eq!(first, Ok(()), "{name}");
            assert_eq!(second, Ok(()), "{name}");
        }

        let arrays = crate::bun::task_array_leader::read_standalone(&service).await;
        assert!(arrays.jobs().definition(namespace, "cron").is_none());
        let (_, deployment) = arrays.deployments().next().unwrap();
        assert!(deployment.cancelled());
    }

    /// A prune drops a one-off definition nothing references. One that lands
    /// between a cleanup's snapshot and its stop leaves nothing to stop, and
    /// the cleanup succeeds (#3117).
    #[tokio::test]
    async fn a_prune_between_snapshot_and_stop_does_not_fail_the_retirement() {
        use crate::meat::task_array_store::TaskArrayWrite;
        let namespace = "lease-prune";
        let service = leased_job_arrays(namespace).await;
        let pruned = std::sync::atomic::AtomicBool::new(false);
        let read = || async {
            crate::bun::task_array_leader::read_standalone(&service)
                .await
                .into()
        };
        let write = |step| {
            let service = &service;
            let pruned = &pruned;
            async move {
                if !pruned.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    standalone_write(
                        service,
                        TaskArrayWrite::Prune {
                            now_epoch_secs: crate::meat::batch_ids::epoch_now_secs(),
                            retention_secs: 0,
                        },
                    )
                    .await
                    .unwrap();
                    let arrays = crate::bun::task_array_leader::read_standalone(service).await;
                    assert!(arrays.jobs().definition(namespace, "cron").is_none());
                }
                standalone_write(service, step).await
            }
        };

        assert_eq!(
            retire_job(&AppId::new("cron", namespace), read, write).await,
            Ok(())
        );
        assert!(pruned.load(std::sync::atomic::Ordering::SeqCst));
    }

    /// A write that fails while the job still needs it fails the retirement,
    /// so the lease stays `Cleaning` for a later attempt.
    #[tokio::test]
    async fn a_failed_write_the_job_still_needs_fails_the_retirement() {
        let namespace = "lease-down";
        let service = leased_job_arrays(namespace).await;
        let read = || async {
            crate::bun::task_array_leader::read_standalone(&service)
                .await
                .into()
        };
        let write = |_| async { Err::<(), _>("consensus unavailable".to_string()) };

        assert_eq!(
            retire_job(&AppId::new("cron", namespace), read, write).await,
            Err("consensus unavailable".to_string())
        );
        let arrays = crate::bun::task_array_leader::read_standalone(&service).await;
        assert!(arrays.jobs().definition(namespace, "cron").is_some());
    }

    /// Without the task arrays a job lease can't prove its jobs stopped, so
    /// its record stays for a later attempt.
    #[tokio::test]
    async fn node_job_cleanup_without_task_arrays_keeps_the_lease() {
        let store = LocalLeaseStore::in_memory();
        let record = node_job_lease(10, 100);
        let id = record.lease_id.clone();
        let namespace = record.namespace.clone();
        store.create(record).await.unwrap();
        drop(
            store
                .begin_job_operation(&id, "token:ci", vec![AppId::new("cron", &namespace)], 20)
                .await
                .unwrap(),
        );
        let (tx, _rx) = tokio::sync::mpsc::channel(4);

        assert!(matches!(
            cleanup_local_lease(&store, &tx, None, &id, None).await,
            Err(LeaseError::Cleanup(_))
        ));
        assert!(store.get(&id).await.is_some());
    }

    #[tokio::test]
    async fn node_job_lease_reaper_recovers_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node-test-leases.json");
        let store = LocalLeaseStore::open(path.clone()).await.unwrap();
        let record = node_job_lease(10, 100);
        let id = record.lease_id.clone();
        let namespace = record.namespace.clone();
        let job_id = AppId::new("cron", &namespace);
        store.create(record).await.unwrap();
        assert!(matches!(
            store
                .begin_app_operation(&id, "token:ci", vec![job_id.clone()], 20)
                .await,
            Err(LeaseError::InvalidScope)
        ));
        assert!(matches!(
            store
                .begin_job_operation(&id, "token:other", vec![job_id.clone()], 20)
                .await,
            Err(LeaseError::WrongOwner)
        ));
        let operation = store
            .begin_job_operation(&id, "token:ci", vec![job_id.clone()], 20)
            .await
            .unwrap();
        assert!(matches!(
            store.begin_cleanup(&id, None).await,
            Err(LeaseError::Busy)
        ));
        drop(operation);
        drop(store);
        let store = LocalLeaseStore::open(path.clone()).await.unwrap();
        let service = leased_job_arrays(&namespace).await;
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        let shutdown = tokio_util::sync::CancellationToken::new();
        let reaper =
            spawn_local_lease_reaper(store.clone(), tx, Some(service.clone()), shutdown.clone());
        // The reaper's first tick is immediate, so this is one pass; the
        // bound only catches a reaper that never finishes (#2955).
        tokio::time::timeout(REAPER_HANG_GUARD, async {
            while store.get(&id).await.is_some() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        shutdown.cancel();
        reaper.await.unwrap();
        assert!(
            crate::bun::task_array_leader::read_standalone(&service)
                .await
                .jobs()
                .definition(&namespace, "cron")
                .is_none()
        );
        assert!(
            LocalLeaseStore::open(path)
                .await
                .unwrap()
                .get(&id)
                .await
                .is_none()
        );
    }

    #[test]
    fn namespaces_are_reserved_dns_labels() {
        assert!(valid_test_namespace("rbtest-a1b2"));
        assert!(!valid_test_namespace("production"));
        assert!(!valid_test_namespace("rbtest-UPPER"));
        assert!(!valid_test_namespace("rbtest-trailing-"));
    }

    /// `validate` runs when the state machine applies an entry, so it may
    /// only judge the lease: every binary has to give the same verdict
    /// (#3404).
    #[test]
    fn a_lease_s_rules_dont_depend_on_its_schema_number() {
        for written_by in [TEST_LEASE_SCHEMA_VERSION + 1, 0, u32::MAX] {
            let mut record = lease("abc", 10, 20);
            record.schema_version = written_by;
            assert!(record.validate().is_ok(), "schema {written_by}");
            record
                .attach_registry_writer("rbtest-abc/web", 1, Some("token:ci"), 15)
                .unwrap();
        }
    }

    /// The standalone store is one node's own file. It keeps its number:
    /// a record from another schema isn't taken in.
    #[tokio::test]
    async fn the_local_store_refuses_a_lease_with_another_schema_number() {
        let store = LocalLeaseStore::in_memory();
        let mut record = lease("abc", 10, 20);
        record.schema_version = TEST_LEASE_SCHEMA_VERSION + 1;
        let error = store.create(record).await.unwrap_err();
        assert!(
            matches!(error, LeaseError::UnsupportedSchema { found } if found == TEST_LEASE_SCHEMA_VERSION + 1),
            "{error}"
        );
        assert!(store.get("abc").await.is_none());
    }

    #[tokio::test]
    async fn the_local_store_refuses_to_open_a_file_from_another_schema() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("leases.json");
        let store = LocalLeaseStore::open(path.clone()).await.unwrap();
        store.create(lease("abc", 10, 20)).await.unwrap();
        drop(store);

        let mut file: serde_json::Value =
            serde_json::from_slice(&tokio::fs::read(&path).await.unwrap()).unwrap();
        file["leases"]["abc"]["schema_version"] = (TEST_LEASE_SCHEMA_VERSION - 1).into();
        tokio::fs::write(&path, serde_json::to_vec(&file).unwrap())
            .await
            .unwrap();

        let error = LocalLeaseStore::open(path).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            format!(
                "lease schema {} is unsupported",
                TEST_LEASE_SCHEMA_VERSION - 1
            )
        );
    }

    #[test]
    fn namespace_resources_must_match_their_lease() {
        let mut record = lease("abc", 10, 20);
        record.resources.insert(LeasedResource::Namespace {
            name: "rbtest-other".to_string(),
        });
        assert!(matches!(
            record.validate(),
            Err(LeaseError::NamespaceMismatch)
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn durable_store_ignores_predictable_temporary_path() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("leases.json");
        let sentinel = dir.path().join("other-writer");
        std::fs::write(&sentinel, b"untouched").unwrap();
        symlink(&sentinel, dir.path().join("leases.json.tmp")).unwrap();
        let store = LocalLeaseStore::open(path.clone()).await.unwrap();
        store.create(lease("abc", 10, 20)).await.unwrap();
        assert_eq!(std::fs::read(&sentinel).unwrap(), b"untouched");
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(
            LocalLeaseStore::open(path)
                .await
                .unwrap()
                .get("abc")
                .await
                .is_some()
        );
    }

    #[tokio::test]
    async fn cancelled_caller_cannot_release_a_live_write_transaction() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("leases.json");
        let store = LocalLeaseStore::open(path.clone()).await.unwrap();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        store.inner.lock().await.before_commit = Some((entered_tx, release_rx));
        let first = store.clone();
        let caller = tokio::spawn(async move { first.create(lease("a", 10, 20)).await });
        entered_rx.await.unwrap();
        caller.abort();
        let _ = caller.await;
        let second = store.clone();
        let writer = tokio::spawn(async move { second.create(lease("b", 10, 20)).await });
        tokio::task::yield_now().await;
        assert!(!writer.is_finished());
        release_tx.send(()).unwrap();
        writer.await.unwrap().unwrap();
        for view in [store, LocalLeaseStore::open(path).await.unwrap()] {
            assert!(view.get("a").await.is_some());
            assert!(view.get("b").await.is_some());
        }
    }

    #[tokio::test]
    async fn durable_store_survives_restart_with_owned_resources() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("leases.json");
        let store = LocalLeaseStore::open(path.clone()).await.unwrap();
        store.create(lease("abc", 10, 20)).await.unwrap();
        store
            .attach_app("abc", "token:ci", AppId::new("web", "rbtest-abc"), 11)
            .await
            .unwrap();
        drop(store);

        let reopened = LocalLeaseStore::open(path).await.unwrap();
        let found = reopened.get("abc").await.unwrap();
        assert_eq!(found.resources.len(), 1);
        assert_eq!(reopened.due_for_cleanup(21).await, vec!["abc"]);
    }

    #[tokio::test]
    async fn failed_persistence_does_not_publish_an_in_memory_mutation() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("not-a-directory");
        tokio::fs::write(&blocker, b"block persistence")
            .await
            .unwrap();
        let store = LocalLeaseStore {
            inner: Arc::new(Mutex::new(LocalLeaseInner {
                leases: BTreeMap::new(),
                operation_locks: BTreeMap::new(),
                path: Some(blocker.join("leases.json")),
                persistence_uncertain: false,
                #[cfg(test)]
                before_commit: None,
            })),
        };

        assert!(matches!(
            store.create(lease("abc", 10, 20)).await,
            Err(LeaseError::Persistence(_))
        ));
        assert!(store.get("abc").await.is_none());
        assert!(matches!(
            store.create(lease("second", 10, 20)).await,
            Err(LeaseError::PersistenceUncertain)
        ));
    }

    #[tokio::test]
    async fn cleanup_cannot_overtake_an_in_flight_app_operation() {
        let store = LocalLeaseStore::in_memory();
        store.create(lease("abc", 10, 20)).await.unwrap();
        let operation = store
            .begin_app_operation("abc", "token:ci", vec![AppId::new("web", "rbtest-abc")], 11)
            .await
            .unwrap();

        assert!(matches!(
            store.begin_cleanup("abc", None).await,
            Err(LeaseError::Busy)
        ));
        drop(operation);
        assert!(store.begin_cleanup("abc", None).await.is_ok());
    }

    #[tokio::test]
    async fn busy_lease_does_not_block_reaping_other_expired_leases() {
        let store = LocalLeaseStore::in_memory();
        store.create(lease("a", 10, 20)).await.unwrap();
        store.create(lease("b", 10, 20)).await.unwrap();
        let operation = store
            .begin_app_operation("a", "token:ci", vec![], 11)
            .await
            .unwrap();
        let (commands, _receiver) = tokio::sync::mpsc::channel(1);
        let shutdown = tokio_util::sync::CancellationToken::new();
        let reaper = spawn_local_lease_reaper(store.clone(), commands, None, shutdown.clone());
        // A busy lease that blocked the pass would block every later pass
        // too, so the bound only has to catch that hang (#2955).
        let result = tokio::time::timeout(REAPER_HANG_GUARD, async {
            while store.get("b").await.is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await;
        shutdown.cancel();
        reaper.abort();
        let _ = reaper.await;
        assert!(
            result.is_ok(),
            "busy lease a prevented cleanup of expired lease b"
        );
        assert_eq!(store.get("a").await.unwrap().state, TestLeaseState::Active);
        drop(operation);
        assert!(store.begin_cleanup("a", None).await.is_ok());
    }

    #[tokio::test]
    async fn expired_or_wrong_owner_cannot_attach_or_renew() {
        let store = LocalLeaseStore::in_memory();
        store.create(lease("abc", 10, 20)).await.unwrap();
        assert!(matches!(
            store
                .attach_app("abc", "token:other", AppId::new("web", "rbtest-abc"), 11,)
                .await,
            Err(LeaseError::WrongOwner)
        ));
        assert!(matches!(
            store.renew("abc", "token:ci", 20, 30).await,
            Err(LeaseError::NotActive)
        ));
    }

    #[tokio::test]
    async fn duplicate_namespaces_and_unbounded_lease_counts_are_refused() {
        let store = LocalLeaseStore::in_memory();
        store.create(lease("first", 10, 20)).await.unwrap();
        let duplicate = TestLease::new(
            "second".to_string(),
            "token:ci".to_string(),
            "ci".to_string(),
            "rbtest-first".to_string(),
            10,
            20,
        )
        .unwrap();
        assert!(matches!(
            store.create(duplicate).await,
            Err(LeaseError::NamespaceOwned)
        ));

        for index in 1..MAX_ACTIVE_TEST_LEASES {
            store
                .create(lease(&format!("lease{index}"), 10, 20))
                .await
                .unwrap();
        }
        assert!(matches!(
            store.create(lease("overflow", 10, 20)).await,
            Err(LeaseError::TooManyLeases)
        ));
    }

    #[tokio::test]
    async fn one_lease_cannot_accumulate_unbounded_resources() {
        let store = LocalLeaseStore::in_memory();
        store.create(lease("abc", 10, 20)).await.unwrap();
        for index in 0..MAX_LEASED_RESOURCES {
            store
                .attach_app(
                    "abc",
                    "token:ci",
                    AppId::new(format!("app-{index}"), "rbtest-abc"),
                    11,
                )
                .await
                .unwrap();
        }
        assert!(matches!(
            store
                .attach_app("abc", "token:ci", AppId::new("overflow", "rbtest-abc"), 11,)
                .await,
            Err(LeaseError::ResourceLimit)
        ));
    }

    #[tokio::test]
    async fn failed_cleanup_stays_durable_and_retryable() {
        let store = LocalLeaseStore::in_memory();
        store.create(lease("abc", 10, 20)).await.unwrap();
        store.begin_cleanup("abc", Some("token:ci")).await.unwrap();
        store
            .cleanup_failed("abc", "agent unavailable")
            .await
            .unwrap();
        assert_eq!(store.due_for_cleanup(11).await, vec!["abc"]);
        let retry = store.begin_cleanup("abc", None).await.unwrap();
        assert!(matches!(
            retry.state,
            TestLeaseState::Cleaning { attempts: 2, .. }
        ));
        store.finish_cleanup("abc").await.unwrap();
        assert!(store.get("abc").await.is_none());
    }

    #[tokio::test]
    async fn restarted_standalone_reaper_finishes_an_expired_lease() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("leases.json");
        let store = LocalLeaseStore::open(path.clone()).await.unwrap();
        store.create(lease("abc", 1, 2)).await.unwrap();
        drop(store);

        let reopened = LocalLeaseStore::open(path).await.unwrap();
        let (command_tx, _command_rx) = tokio::sync::mpsc::channel(1);
        let shutdown = tokio_util::sync::CancellationToken::new();
        let task = spawn_local_lease_reaper(reopened.clone(), command_tx, None, shutdown.clone());
        // A hang guard: the restarted reaper finishes the lease or never
        // does (#2955).
        tokio::time::timeout(REAPER_HANG_GUARD, async {
            loop {
                if reopened.get("abc").await.is_none() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        shutdown.cancel();
        task.await.unwrap();
    }
}
