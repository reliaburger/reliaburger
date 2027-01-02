//! Durable namespace and egress ownership before any kernel policy mutation.

use std::collections::{BTreeSet, HashMap};
use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::grill::{InstanceId, oci::OciSpec, records::RuntimeKind};
use crate::onion::identity::KernelIdentity;
use crate::sesame::egress::EgressDestination;

const CHECKPOINT_FILE: &str = "egress-owners.checkpoint";
const MAX_CHECKPOINT_BYTES: u64 = 16 * 1024 * 1024;
/// The checkpoint's format. 3 records each owner's sidecar cgroups (#2693), and
/// 4 its namespace as a [`KernelIdentity`] instead of a 32-bit number.
const SCHEMA: u32 = 4;

/// Kernel identity, independent of the Bun process or any workload PID.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct KernelBootId([u8; 16]);

/// Positive cleanup evidence survives until the adoption record is removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum PolicyPhase {
    /// Kernel cleanup remains an obligation of this original owner.
    Owned,
    /// Kernel cleanup is confirmed; adoption metadata may still remain.
    Retired,
}

/// Original authority for one instance's kernel policy, independent of adoption.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct EgressBinding {
    /// Whether this owner still has a kernel cleanup obligation.
    pub phase: PolicyPhase,
    /// Original kernel cgroup identity, retained even after runtime deletion.
    pub cgroup_id: u64,
    /// Original namespace identity, including workloads without an egress policy.
    pub source_namespace: Option<KernelIdentity>,
    /// The cgroups of the instance's sidecars that its namespace identity
    /// (and its `allow_from` grants) may be written for (#2693), and its
    /// egress allowlist too (#1315). Each runs in a cgroup of its own
    /// beside the instance's, so the kernel holds a source entry, and any
    /// allowlist, for each, and the owner answers for it. A cgroup is
    /// recorded before its first entry is written, which is before its
    /// sidecar starts, and dropped only once its entries are gone.
    pub sidecar_cgroups: BTreeSet<u64>,
    /// Original allowlist, re-resolved periodically while the instance is live.
    pub allow: Vec<String>,
    /// Runtime responsible for proving execution and retirement.
    pub runtime: RuntimeKind,
    /// Original launch input used to correlate the complete runtime inventory.
    pub original_spec: OciSpec,
    /// Kernel boot identity; cgroup numbers cannot be compared across boots.
    pub boot_id: KernelBootId,
    /// Current resolution is transient. Recovery resolves the original policy
    /// afresh while retaining the existing enforcement flag.
    #[serde(skip)]
    pub resolved: Vec<EgressDestination>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Owner {
    instance_id: InstanceId,
    binding: EgressBinding,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Checkpoint {
    schema: u32,
    owners: Vec<Owner>,
}

fn validate(owners: &HashMap<InstanceId, EgressBinding>) -> io::Result<()> {
    for (id, owner) in owners {
        let path = owner.original_spec.linux.host_cgroup_path();
        if id.0.is_empty()
            || !id
                .0
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
            || owner.cgroup_id == 0
            || owner.sidecar_cgroups.contains(&0)
            || owner.sidecar_cgroups.contains(&owner.cgroup_id)
            || (!owner.sidecar_cgroups.is_empty() && owner.source_namespace.is_none())
            || owner.boot_id.0 == [0; 16]
            || (owner.allow.is_empty() && owner.source_namespace.is_none())
            || owner.allow.iter().any(String::is_empty)
            || path.is_none_or(|path| {
                !path.is_absolute()
                    || path.components().any(|component| {
                        matches!(
                            component,
                            std::path::Component::ParentDir | std::path::Component::CurDir
                        )
                    })
            })
        {
            return Err(io::Error::other("invalid durable egress ownership"));
        }
    }
    Ok(())
}

/// Read every original owner before adoption or kernel cleanup. Only a missing
/// checkpoint denotes no owners; invalid or partial inventories refuse recovery.
pub(super) fn load(directory: &Path) -> io::Result<HashMap<InstanceId, EgressBinding>> {
    let Some(checkpoint) = crate::durable::read_json_if_exists::<Checkpoint>(
        &directory.join(CHECKPOINT_FILE),
        MAX_CHECKPOINT_BYTES,
        crate::durable::Access::Exclusive,
    )?
    else {
        return Ok(HashMap::new());
    };
    if checkpoint.schema != SCHEMA {
        return Err(io::Error::other("unsupported egress ownership schema"));
    }
    let mut owners = HashMap::new();
    for owner in checkpoint.owners {
        if owners.insert(owner.instance_id, owner.binding).is_some() {
            return Err(io::Error::other("duplicate egress ownership identity"));
        }
    }
    validate(&owners)?;
    Ok(owners)
}

/// Durably replace the complete inventory before allowing policy mutation.
#[cfg(any(test, all(feature = "ebpf", target_os = "linux")))]
pub(super) fn persist(
    directory: &Path,
    owners: HashMap<InstanceId, EgressBinding>,
) -> io::Result<()> {
    validate(&owners)?;
    let mut owners: Vec<_> = owners
        .into_iter()
        .map(|(instance_id, binding)| Owner {
            instance_id,
            binding,
        })
        .collect();
    owners.sort_by(|left, right| left.instance_id.0.cmp(&right.instance_id.0));
    let bytes = serde_json::to_vec(&Checkpoint {
        schema: SCHEMA,
        owners,
    })?;
    if bytes.len() as u64 > MAX_CHECKPOINT_BYTES {
        return Err(io::Error::other("egress ownership checkpoint is too large"));
    }
    std::fs::create_dir_all(directory)?;
    crate::sesame::identity::atomic_write_mode(
        &directory.join(CHECKPOINT_FILE),
        &bytes,
        Some(0o600),
    )?;
    if let Some(parent) = directory.parent() {
        std::fs::File::open(parent)?.sync_all()?;
    }
    Ok(())
}

/// Positive identity of the running kernel, never inferred from PID reuse.
#[cfg(all(feature = "ebpf", target_os = "linux"))]
pub(super) fn boot_id() -> io::Result<KernelBootId> {
    let value = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
    let value = value.trim();
    if value.len() != 36
        || value.bytes().enumerate().any(|(index, byte)| {
            if [8, 13, 18, 23].contains(&index) {
                byte != b'-'
            } else {
                !byte.is_ascii_hexdigit()
            }
        })
    {
        return Err(io::Error::other("kernel boot identity is invalid"));
    }
    let mut bytes = [0; 16];
    hex::decode_to_slice(value.replace('-', ""), &mut bytes).map_err(io::Error::other)?;
    if bytes == [0; 16] {
        return Err(io::Error::other("kernel boot identity is unavailable"));
    }
    Ok(KernelBootId(bytes))
}

#[cfg(any(test, all(feature = "ebpf", target_os = "linux")))]
impl EgressBinding {
    /// Every cgroup whose kernel source entries this owner answers for:
    /// the instance's own and its sidecars'.
    pub(super) fn source_cgroups(&self) -> impl Iterator<Item = u64> + '_ {
        std::iter::once(self.cgroup_id).chain(self.sidecar_cgroups.iter().copied())
    }

    /// Whether `cgroup` is the instance's own or one of its sidecars', so
    /// this owner's allowlist binds it (#1315).
    pub(super) fn answers_for(&self, cgroup: u64) -> bool {
        self.cgroup_id == cgroup || self.sidecar_cgroups.contains(&cgroup)
    }
}

/// The cgroup directories among `candidates`, by their cgroup id now
/// (`id_of`, which looks at each once), leaving out those that are gone
/// (#3089). Built once per sweep or sync, outside the eBPF lock, so the
/// questions [`populated_cgroup`] answers from it cost no syscalls each.
#[cfg(any(test, all(feature = "ebpf", target_os = "linux")))]
pub(super) fn cgroup_directories(
    candidates: impl IntoIterator<Item = std::path::PathBuf>,
    id_of: impl Fn(&Path) -> Option<u64>,
) -> HashMap<u64, Vec<std::path::PathBuf>> {
    let mut directories: HashMap<u64, Vec<std::path::PathBuf>> = HashMap::new();
    for path in candidates {
        if let Some(cgroup) = id_of(&path) {
            directories.entry(cgroup).or_default().push(path);
        }
    }
    directories
}

/// Whether `cgroup` is one of `directories` and still holds a process
/// (#1315): its `cgroup.events` says `populated 1`, which counts the
/// processes of every cgroup below it too (#3089), or can't be read.
/// Egress state is deleted only for a cgroup that's gone or empty, so a
/// slip in the bookkeeping that forgets a live sidecar denies more instead
/// of letting it go anywhere.
#[cfg(any(test, all(feature = "ebpf", target_os = "linux")))]
pub(super) fn populated_cgroup(
    cgroup: u64,
    directories: &HashMap<u64, Vec<std::path::PathBuf>>,
) -> bool {
    directories.get(&cgroup).is_some_and(|paths| {
        paths.iter().any(|path| {
            std::fs::read_to_string(path.join("cgroup.events")).map_or(true, |events| {
                !events
                    .lines()
                    .any(|line| line.split_whitespace().eq(["populated", "0"]))
            })
        })
    })
}

/// What one sync does with an owner's recorded sidecar cgroups (#3089).
#[cfg(any(test, all(feature = "ebpf", target_os = "linux")))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SidecarRecordPlan {
    /// The cgroups the owner records after this sync.
    pub record: BTreeSet<u64>,
    /// Whether `record` differs from what's recorded, so the owner must be
    /// checkpointed before any entry is written.
    pub changed: bool,
    /// Recorded cgroups that aren't live by the bookkeeping but still hold
    /// a process: bound to their app's namespace like the live ones, so a
    /// slip in the bookkeeping loses neither the allowlist nor the
    /// namespace identity.
    pub held: BTreeSet<u64>,
    /// Cgroups that leave the record: their egress state goes.
    pub departed: BTreeSet<u64>,
}

/// Plan an owner's sidecar record from what it `recorded`, its sidecars'
/// `live` cgroups and the cgroups the kernel may hold entries for
/// (`published`), by [`sidecar_cgroups_to_record`], keeping each recorded
/// cgroup that `populated` says still holds a process (#3089). Only the
/// recorded cgroups that aren't live are looked at.
#[cfg(any(test, all(feature = "ebpf", target_os = "linux")))]
pub(super) fn plan_sidecar_record(
    recorded: &BTreeSet<u64>,
    live: &BTreeSet<u64>,
    published: &std::collections::HashSet<u64>,
    mut populated: impl FnMut(u64) -> bool,
) -> SidecarRecordPlan {
    let held: BTreeSet<u64> = recorded
        .difference(live)
        .copied()
        .filter(|cgroup| populated(*cgroup))
        .collect();
    let mut record = sidecar_cgroups_to_record(recorded, live, published);
    record.extend(held.iter().copied());
    let departed = recorded.difference(&record).copied().collect();
    SidecarRecordPlan {
        changed: record != *recorded,
        record,
        held,
        departed,
    }
}

/// What a sidecar's launch gets from its instance's kernel policy (#1315).
#[cfg(any(test, all(feature = "ebpf", target_os = "linux")))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SidecarBinding {
    /// Bind its cgroup to this namespace identity, and to the owner's
    /// allowlist if it has one.
    Bind { source_namespace: KernelIdentity },
    /// The kernel holds no policy for its instance: nothing to bind.
    Nothing,
    /// Its instance has an allowlist nothing can hold it to here.
    Refuse,
}

/// What a sidecar's launch gets (#1315), from its instance's `owner`,
/// whether its instance was launched with an allowlist (`launched_allowlist`,
/// from the instance's own spec, never the app's current one), and whether
/// the runtime starts the sidecar in the cgroup its spec names
/// (`runs_in_cgroup`). An allowlist the kernel can't hold the sidecar to
/// refuses the launch rather than run it unbound.
#[cfg(any(test, all(feature = "ebpf", target_os = "linux")))]
pub(super) fn sidecar_binding(
    owner: Option<&EgressBinding>,
    launched_allowlist: bool,
    runs_in_cgroup: bool,
) -> SidecarBinding {
    let owner = owner.filter(|owner| owner.phase == PolicyPhase::Owned);
    let allowlist = launched_allowlist || owner.is_some_and(|owner| !owner.allow.is_empty());
    match owner.and_then(|owner| owner.source_namespace) {
        Some(source_namespace) if runs_in_cgroup => SidecarBinding::Bind { source_namespace },
        _ if allowlist => SidecarBinding::Refuse,
        _ => SidecarBinding::Nothing,
    }
}

/// Every cgroup the kernel must hold to an allowlist: each owned binding
/// with one, its own cgroup and its sidecars' (#1315). A sidecar runs in a
/// cgroup of its own, and an allowlist on the app's alone would let it
/// reach what the app can't.
#[cfg(any(test, all(feature = "ebpf", target_os = "linux")))]
pub(super) fn egress_cgroups<'a>(
    owners: impl IntoIterator<Item = &'a EgressBinding>,
) -> std::collections::HashSet<u64> {
    owners
        .into_iter()
        .filter(|owner| owner.phase == PolicyPhase::Owned && !owner.allow.is_empty())
        .flat_map(EgressBinding::source_cgroups)
        .collect()
}

/// The kernel source cgroups this boot's owners answer for: each owned
/// source binding's own cgroup and its sidecars' (#2693). An owner from an
/// earlier boot answers for nothing here, because cgroup ids restart with
/// the kernel.
#[cfg(any(test, all(feature = "ebpf", target_os = "linux")))]
pub(super) fn owned_sources(
    owners: &HashMap<InstanceId, EgressBinding>,
    boot: KernelBootId,
) -> std::collections::HashSet<u64> {
    owners
        .values()
        .filter(|owner| {
            owner.phase == PolicyPhase::Owned
                && owner.boot_id == boot
                && owner.source_namespace.is_some()
        })
        .flat_map(EgressBinding::source_cgroups)
        .collect()
}

/// Refuse kernel source entries no original owner accounts for. A
/// `cgroup_namespace_map` key must be an owned source or a delegated
/// namespace's root; a `firewall_map` grant's source must be an owned
/// source, since a namespace root authorises no application grant.
#[cfg(any(test, all(feature = "ebpf", target_os = "linux")))]
pub(super) fn account_kernel_sources(
    owned: &std::collections::HashSet<u64>,
    delegated: impl IntoIterator<Item = u64>,
    namespace_keys: &std::collections::HashSet<u64>,
    mut grant_sources: impl Iterator<Item = u64>,
) -> io::Result<()> {
    let known: std::collections::HashSet<u64> = owned.iter().copied().chain(delegated).collect();
    if !namespace_keys.is_subset(&known) || grant_sources.any(|source| !owned.contains(&source)) {
        return Err(io::Error::other(
            "kernel source entries have no original ownership",
        ));
    }
    Ok(())
}

/// The sidecar cgroups an owner must record before its sidecars' source
/// entries are written: every `live` one, plus each it recorded before
/// whose entries the kernel may still hold (`published`). A cgroup leaves
/// the record only once its entries are gone, so a crash at any point
/// leaves no entry the checkpoint doesn't account for (#2693).
#[cfg(any(test, all(feature = "ebpf", target_os = "linux")))]
pub(super) fn sidecar_cgroups_to_record(
    recorded: &BTreeSet<u64>,
    live: &BTreeSet<u64>,
    published: &std::collections::HashSet<u64>,
) -> BTreeSet<u64> {
    recorded
        .iter()
        .copied()
        .filter(|cgroup| published.contains(cgroup))
        .chain(live.iter().copied())
        .collect()
}

/// An owned binding for `default__web-0`, for tests elsewhere in Bun.
#[cfg(test)]
pub(super) fn owned_test_binding(cgroup_id: u64, allow: Vec<String>) -> EgressBinding {
    let original_spec = crate::grill::oci::generate_oci_spec(
        "web",
        "default",
        &crate::config::Config::parse("[app.web]\nimage = 'example:v1'\n")
            .unwrap()
            .app["web"],
        "default__web-0",
        None,
        "/sys/fs/cgroup/reliaburger/default/web/0",
        None,
        None,
    );
    EgressBinding {
        phase: PolicyPhase::Owned,
        cgroup_id,
        source_namespace: None,
        sidecar_cgroups: BTreeSet::new(),
        allow,
        runtime: RuntimeKind::Runc,
        original_spec,
        boot_id: KernelBootId([1; 16]),
        resolved: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owners() -> HashMap<InstanceId, EgressBinding> {
        let original_spec = crate::grill::oci::generate_oci_spec(
            "web",
            "default",
            &crate::config::Config::parse("[app.web]\nimage = 'example:v1'\n")
                .unwrap()
                .app["web"],
            "default__web-0",
            None,
            "/sys/fs/cgroup/reliaburger/default/web/0",
            None,
            None,
        );
        HashMap::from([(
            InstanceId("default__web-0".into()),
            EgressBinding {
                phase: PolicyPhase::Owned,
                cgroup_id: 42,
                source_namespace: None,
                sidecar_cgroups: BTreeSet::new(),
                allow: vec!["203.0.113.1:443".into()],
                runtime: RuntimeKind::Runc,
                original_spec,
                boot_id: KernelBootId([1; 16]),
                resolved: Vec::new(),
            },
        )])
    }

    #[test]
    fn source_only_ownership_survives_recovery_without_an_external_allowlist() {
        let root = tempfile::tempdir().unwrap();
        let mut expected = owners();
        let owner = expected.values_mut().next().unwrap();
        owner.allow.clear();
        owner.source_namespace = Some(KernelIdentity::of_namespace("default"));
        persist(root.path(), expected.clone()).unwrap();
        assert_eq!(load(root.path()).unwrap(), expected);
        expected.values_mut().next().unwrap().phase = PolicyPhase::Retired;
        persist(root.path(), expected.clone()).unwrap();
        assert_eq!(load(root.path()).unwrap(), expected);
    }

    #[test]
    fn old_policy_schema_cannot_supply_source_ownership() {
        let root = tempfile::tempdir().unwrap();
        persist(root.path(), owners()).unwrap();
        let path = root.path().join(CHECKPOINT_FILE);
        let mut document: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        document["schema"] = 1.into();
        std::fs::write(path, serde_json::to_vec(&document).unwrap()).unwrap();
        assert!(load(root.path()).is_err());
    }

    #[test]
    fn original_policy_ownership_survives_checkpoint_replacement() {
        let root = tempfile::tempdir().unwrap();
        assert!(load(root.path()).unwrap().is_empty());
        let expected = owners();
        persist(root.path(), expected.clone()).unwrap();
        assert_eq!(load(root.path()).unwrap(), expected);
        persist(root.path(), HashMap::new()).unwrap();
        assert!(load(root.path()).unwrap().is_empty());
    }

    #[test]
    fn damaged_or_duplicate_policy_inventory_refuses_recovery() {
        let root = tempfile::tempdir().unwrap();
        persist(root.path(), owners()).unwrap();
        let path = root.path().join(CHECKPOINT_FILE);
        let mut document: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let first = document["owners"][0].clone();
        document["owners"].as_array_mut().unwrap().push(first);
        std::fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
        assert!(load(root.path()).is_err());
        std::fs::write(&path, b"{").unwrap();
        assert!(load(root.path()).is_err());
    }

    #[test]
    fn invalid_policy_identity_never_replaces_the_original_inventory() {
        let root = tempfile::tempdir().unwrap();
        let original = owners();
        persist(root.path(), original.clone()).unwrap();
        let mut invalid = original.clone();
        invalid.values_mut().next().unwrap().cgroup_id = 0;
        assert!(persist(root.path(), invalid).is_err());
        assert_eq!(load(root.path()).unwrap(), original);
    }

    /// Node 3's state from #2693: `default/soak-kitchen` instance 2 runs in
    /// cgroup 10625 and its sidecar `helper` in 10726, and the namespace's
    /// own cgroup 7266 is a delegated job namespace's root.
    fn kitchen_owner(sidecars: &[u64]) -> HashMap<InstanceId, EgressBinding> {
        let mut owners = owners();
        let owner = owners.values_mut().next().unwrap();
        owner.cgroup_id = 10625;
        owner.allow.clear();
        owner.source_namespace = Some(KernelIdentity::of_namespace("default"));
        owner.sidecar_cgroups = sidecars.iter().copied().collect();
        owners
    }

    #[test]
    fn a_sidecars_kernel_source_is_accounted_for_by_its_instances_owner() {
        let kernel = std::collections::HashSet::from([10625, 10726, 7266]);
        let recorded = owned_sources(&kitchen_owner(&[10726]), KernelBootId([1; 16]));
        assert!(account_kernel_sources(&recorded, [7266], &kernel, [10726].into_iter()).is_ok());
        // Before #2693 the owner recorded only its own cgroup, and the
        // sidecar's entry refused every restart.
        let unrecorded = owned_sources(&kitchen_owner(&[]), KernelBootId([1; 16]));
        let refused = account_kernel_sources(&unrecorded, [7266], &kernel, std::iter::empty());
        assert_eq!(
            refused.unwrap_err().to_string(),
            "kernel source entries have no original ownership"
        );
    }

    #[test]
    fn a_namespace_root_authorises_no_grant_and_another_boot_owns_nothing() {
        let owners = kitchen_owner(&[10726]);
        let owned = owned_sources(&owners, KernelBootId([1; 16]));
        let kernel = std::collections::HashSet::from([10625, 7266]);
        assert!(account_kernel_sources(&owned, [7266], &kernel, [7266].into_iter()).is_err());
        assert!(owned_sources(&owners, KernelBootId([2; 16])).is_empty());
        let mut retired = owners;
        retired.values_mut().next().unwrap().phase = PolicyPhase::Retired;
        assert!(owned_sources(&retired, KernelBootId([1; 16])).is_empty());
    }

    #[test]
    fn a_relaunched_sidecars_old_cgroup_stays_recorded_until_its_entry_is_gone() {
        let recorded = BTreeSet::from([10726]);
        let live = BTreeSet::from([11001]);
        let published = std::collections::HashSet::from([10625, 10726]);
        assert_eq!(
            sidecar_cgroups_to_record(&recorded, &live, &published),
            BTreeSet::from([10726, 11001])
        );
        let published = std::collections::HashSet::from([10625, 11001]);
        assert_eq!(
            sidecar_cgroups_to_record(&BTreeSet::from([10726, 11001]), &live, &published),
            BTreeSet::from([11001])
        );
        // A stopped sidecar's cgroup is recorded while its entry remains.
        assert_eq!(
            sidecar_cgroups_to_record(&live, &BTreeSet::new(), &published),
            live
        );
        assert!(
            sidecar_cgroups_to_record(&live, &BTreeSet::new(), &std::collections::HashSet::new())
                .is_empty()
        );
    }

    #[test]
    fn an_allowlist_binds_the_sidecars_cgroups_as_well_as_the_instances() {
        let mut owners = kitchen_owner(&[10726, 10727]);
        let owner = owners.values_mut().next().unwrap();
        assert!(owner.answers_for(10625) && owner.answers_for(10726));
        assert!(!owner.answers_for(7266));
        // No allowlist, nothing to enforce: the source entries are enough.
        assert!(egress_cgroups(owners.values()).is_empty());
        let owner = owners.values_mut().next().unwrap();
        owner.allow = vec!["203.0.113.1:443".into()];
        assert_eq!(
            egress_cgroups(owners.values()),
            std::collections::HashSet::from([10625, 10726, 10727])
        );
        owners.values_mut().next().unwrap().phase = PolicyPhase::Retired;
        assert!(egress_cgroups(owners.values()).is_empty());
    }

    /// #1315 (review): a sidecar launch binds only where the runtime uses
    /// the cgroup it names, and an allowlist from the instance's own launch
    /// or its owner, never one it can't enforce, refuses it.
    #[test]
    fn a_sidecar_binds_only_where_its_instances_policy_can_hold_it() {
        let namespace = KernelIdentity::of_namespace("default");
        let owners = kitchen_owner(&[]);
        let owner = owners.values().next().unwrap();
        assert_eq!(
            sidecar_binding(Some(owner), false, true),
            SidecarBinding::Bind {
                source_namespace: namespace
            }
        );
        // Rootless runc and the like start it elsewhere: binding the cgroup
        // its spec names would bind nothing.
        assert_eq!(
            sidecar_binding(Some(owner), false, false),
            SidecarBinding::Nothing
        );
        assert_eq!(
            sidecar_binding(Some(owner), true, false),
            SidecarBinding::Refuse
        );
        // An allowlist with no namespace identity to bind it under.
        let mut sourceless = owner.clone();
        sourceless.source_namespace = None;
        sourceless.allow = vec!["203.0.113.1:443".into()];
        assert_eq!(
            sidecar_binding(Some(&sourceless), false, true),
            SidecarBinding::Refuse
        );
        // No owner: the instance's own launch decides, not the app's spec.
        assert_eq!(sidecar_binding(None, true, true), SidecarBinding::Refuse);
        assert_eq!(sidecar_binding(None, false, true), SidecarBinding::Nothing);
        let mut retired = owner.clone();
        retired.phase = PolicyPhase::Retired;
        retired.allow = vec!["203.0.113.1:443".into()];
        // A retired owner binds nothing; the instance's launch still decides.
        assert_eq!(
            sidecar_binding(Some(&retired), true, true),
            SidecarBinding::Refuse
        );
    }

    /// #1315 (review, round 3): only a cgroup that's gone or empty may lose
    /// its egress state. `cgroup.events` says whether the cgroup or any
    /// cgroup below it holds a process (#3089); `cgroup.procs` lists only
    /// the cgroup's own.
    #[test]
    fn a_cgroup_with_a_process_in_it_or_below_it_counts_as_populated() {
        let root = tempfile::tempdir().unwrap();
        let [busy, below, empty, unreadable, gone] =
            ["busy", "below", "empty", "unreadable", "gone"].map(|name| root.path().join(name));
        for (directory, events) in [
            (&busy, Some("populated 1\nfrozen 0\n")),
            // Its own process list is empty: the process is in a child.
            (&below, Some("populated 1\nfrozen 0\n")),
            (&empty, Some("populated 0\nfrozen 0\n")),
            (&unreadable, None),
        ] {
            std::fs::create_dir(directory).unwrap();
            std::fs::write(directory.join("cgroup.procs"), "").unwrap();
            if let Some(events) = events {
                std::fs::write(directory.join("cgroup.events"), events).unwrap();
            }
        }
        let ids = [(&busy, 1), (&below, 2), (&empty, 3), (&unreadable, 4)];
        let directories = cgroup_directories(
            [&busy, &below, &empty, &unreadable, &gone].map(|path| path.to_path_buf()),
            |path: &Path| {
                ids.iter()
                    .find(|(candidate, _)| candidate.as_path() == path)
                    .map(|(_, id)| *id)
            },
        );
        assert!(populated_cgroup(1, &directories));
        assert!(populated_cgroup(2, &directories), "a child's process");
        assert!(!populated_cgroup(3, &directories));
        assert!(populated_cgroup(4, &directories), "unreadable keeps it");
        assert!(!populated_cgroup(5, &directories), "gone");
    }

    /// #3089: each candidate directory is looked at once, however many
    /// cgroups are asked about.
    #[test]
    fn cgroup_directories_read_each_candidate_once() {
        let reads = std::cell::Cell::new(0);
        let directories = cgroup_directories(
            ["/a", "/b", "/c"].map(std::path::PathBuf::from),
            |path: &Path| {
                reads.set(reads.get() + 1);
                (path != Path::new("/c")).then_some(path.as_os_str().len() as u64)
            },
        );
        for cgroup in 0..100 {
            let _ = populated_cgroup(cgroup, &directories);
        }
        assert_eq!(reads.get(), 3);
    }

    fn set(cgroups: &[u64]) -> BTreeSet<u64> {
        cgroups.iter().copied().collect()
    }

    /// #3089, items 1 and 2: a recorded sidecar cgroup that still holds a
    /// process stays recorded and bound to its namespace, whatever the
    /// bookkeeping says, and an unchanged record isn't written again.
    #[test]
    fn a_populated_recorded_cgroup_stays_recorded_and_bound_without_a_rewrite() {
        // 7 dropped out of the bookkeeping, and its namespace entry with
        // it, but still holds a process.
        let plan = plan_sidecar_record(
            &set(&[7, 8]),
            &set(&[8]),
            &std::collections::HashSet::from([8]),
            |cgroup| cgroup == 7,
        );
        assert_eq!(plan.record, set(&[7, 8]));
        assert!(!plan.changed, "nothing to checkpoint");
        assert_eq!(plan.held, set(&[7]), "bound under its app's namespace");
        assert!(plan.departed.is_empty());
    }

    /// #3089: an empty cgroup whose entries the kernel may still hold stays
    /// recorded, unbound, until reconciliation has deleted them; then it
    /// departs and the record shrinks.
    #[test]
    fn an_empty_recorded_cgroup_departs_once_its_entries_are_gone() {
        let published = std::collections::HashSet::from([7, 8]);
        let plan = plan_sidecar_record(&set(&[7, 8]), &set(&[8]), &published, |_| false);
        assert_eq!(plan.record, set(&[7, 8]));
        assert!(!plan.changed);
        assert!(plan.held.is_empty());

        let published = std::collections::HashSet::from([8]);
        let plan = plan_sidecar_record(&set(&[7, 8]), &set(&[8]), &published, |_| false);
        assert_eq!(plan.record, set(&[8]));
        assert!(plan.changed);
        assert_eq!(plan.departed, set(&[7]));
    }

    /// #3089: a new live cgroup is recorded, and only the leftovers are
    /// looked at on cgroupfs.
    #[test]
    fn a_new_live_cgroup_is_recorded_and_live_ones_are_never_looked_at() {
        let plan = plan_sidecar_record(
            &set(&[8]),
            &set(&[8, 9]),
            &std::collections::HashSet::from([8]),
            |cgroup| panic!("looked at live cgroup {cgroup}"),
        );
        assert_eq!(plan.record, set(&[8, 9]));
        assert!(plan.changed);
        assert!(plan.held.is_empty() && plan.departed.is_empty());
    }

    #[test]
    fn sidecar_cgroups_survive_the_checkpoint_and_need_a_source_namespace() {
        let root = tempfile::tempdir().unwrap();
        let expected = kitchen_owner(&[10726]);
        persist(root.path(), expected.clone()).unwrap();
        assert_eq!(load(root.path()).unwrap(), expected);
        let mut sourceless = expected.clone();
        let owner = sourceless.values_mut().next().unwrap();
        owner.source_namespace = None;
        owner.allow = vec!["203.0.113.1:443".into()];
        assert!(persist(root.path(), sourceless).is_err());
        let mut itself = expected.clone();
        itself
            .values_mut()
            .next()
            .unwrap()
            .sidecar_cgroups
            .insert(10625);
        assert!(persist(root.path(), itself).is_err());
        assert_eq!(load(root.path()).unwrap(), expected);
    }

    #[cfg(unix)]
    #[test]
    fn policy_checkpoint_refuses_redirected_or_public_files() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let root = tempfile::tempdir().unwrap();
        persist(root.path(), owners()).unwrap();
        let path = root.path().join(CHECKPOINT_FILE);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(load(root.path()).is_err());
        let redirected = root.path().join("redirected");
        std::fs::rename(&path, &redirected).unwrap();
        symlink(redirected, path).unwrap();
        assert!(load(root.path()).is_err());
    }
}
