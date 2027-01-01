/// Namespace resource quotas.
///
/// Enforced at scheduling time. Each namespace can have limits on
/// CPU, memory, GPUs, app count, and total replica count.
use std::collections::HashMap;

use super::types::Resources;

/// Resource quota for a namespace.
#[derive(Debug, Clone)]
pub struct NamespaceQuota {
    /// Namespace this quota applies to.
    pub namespace: String,
    /// Maximum CPU in millicores.
    pub max_cpu_millicores: Option<u64>,
    /// Maximum memory in bytes.
    pub max_memory_bytes: Option<u64>,
    /// Maximum GPU devices.
    pub max_gpus: Option<u32>,
    /// Maximum number of distinct apps.
    pub max_apps: Option<u32>,
    /// Maximum total replicas across all apps.
    pub max_replicas: Option<u32>,
}

/// Tracked usage for a namespace.
#[derive(Debug, Clone, Default)]
pub struct NamespaceUsage {
    pub cpu_millicores: u64,
    pub memory_bytes: u64,
    pub gpus: u32,
    pub app_count: u32,
    pub replica_count: u32,
}

/// Quota check error.
///
/// Also the durable reason an app isn't placed: the leader records it in
/// the council's `DesiredState::quota_blocked`, so it is serialisable.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, thiserror::Error)]
#[serde(deny_unknown_fields)]
pub enum QuotaError {
    #[error("namespace {namespace:?} would exceed CPU quota: {current}+{requested} > {limit}m")]
    CpuExceeded {
        namespace: String,
        current: u64,
        requested: u64,
        limit: u64,
    },
    #[error("namespace {namespace:?} would exceed memory quota: {current}+{requested} > {limit}")]
    MemoryExceeded {
        namespace: String,
        current: u64,
        requested: u64,
        limit: u64,
    },
    #[error("namespace {namespace:?} would exceed GPU quota: {current}+{requested} > {limit}")]
    GpuExceeded {
        namespace: String,
        current: u32,
        requested: u32,
        limit: u32,
    },
    #[error("namespace {namespace:?} would exceed max apps: {current}/{limit}")]
    MaxAppsExceeded {
        namespace: String,
        current: u32,
        limit: u32,
    },
    #[error("namespace {namespace:?} would exceed max replicas: {current}+{requested} > {limit}")]
    MaxReplicasExceeded {
        namespace: String,
        current: u32,
        requested: u32,
        limit: u32,
    },
}

/// Check whether scheduling `requested` resources for `new_replicas`
/// replicas would exceed the namespace quota.
///
/// `is_new_app` should be true if this is the first time this app is
/// being scheduled (counts against max_apps).
pub fn check_quota(
    quota: &NamespaceQuota,
    usage: &NamespaceUsage,
    requested: &Resources,
    new_replicas: u32,
    is_new_app: bool,
) -> Result<(), QuotaError> {
    check_totals(
        quota,
        usage,
        &requested.saturating_mul(new_replicas),
        new_replicas,
        is_new_app,
    )
}

/// Check whether adding `requested` in total, as `new_replicas` more
/// replicas, would exceed the namespace quota. Totals saturate rather than
/// wrap (DEP9): a saturated total still exceeds any real limit. Adding nothing of a resource
/// never exceeds its limit, even in a namespace already over it: an app
/// that keeps or shrinks what it runs is never refused (#2462).
fn check_totals(
    quota: &NamespaceQuota,
    usage: &NamespaceUsage,
    requested: &Resources,
    new_replicas: u32,
    is_new_app: bool,
) -> Result<(), QuotaError> {
    if let Some(limit) = quota.max_cpu_millicores {
        let total = usage
            .cpu_millicores
            .saturating_add(requested.cpu_millicores);
        if requested.cpu_millicores > 0 && total > limit {
            return Err(QuotaError::CpuExceeded {
                namespace: quota.namespace.clone(),
                current: usage.cpu_millicores,
                requested: requested.cpu_millicores,
                limit,
            });
        }
    }

    if let Some(limit) = quota.max_memory_bytes {
        let total = usage.memory_bytes.saturating_add(requested.memory_bytes);
        if requested.memory_bytes > 0 && total > limit {
            return Err(QuotaError::MemoryExceeded {
                namespace: quota.namespace.clone(),
                current: usage.memory_bytes,
                requested: requested.memory_bytes,
                limit,
            });
        }
    }

    if let Some(limit) = quota.max_gpus {
        let total = usage.gpus.saturating_add(requested.gpus);
        if requested.gpus > 0 && total > limit {
            return Err(QuotaError::GpuExceeded {
                namespace: quota.namespace.clone(),
                current: usage.gpus,
                requested: requested.gpus,
                limit,
            });
        }
    }

    if let Some(limit) = quota.max_apps
        && is_new_app
        && usage.app_count >= limit
    {
        return Err(QuotaError::MaxAppsExceeded {
            namespace: quota.namespace.clone(),
            current: usage.app_count,
            limit,
        });
    }

    if let Some(limit) = quota.max_replicas {
        let total = usage.replica_count.saturating_add(new_replicas);
        if new_replicas > 0 && total > limit {
            return Err(QuotaError::MaxReplicasExceeded {
                namespace: quota.namespace.clone(),
                current: usage.replica_count,
                requested: new_replicas,
                limit,
            });
        }
    }

    Ok(())
}

/// Build a scheduler `NamespaceQuota` from a declared `NamespaceSpec`.
///
/// The config carries human strings (`"8000m"`, `"16Gi"`); the scheduler
/// wants parsed integers. A budget string that fails to parse is dropped
/// to `None` (no limit for that resource) rather than failing the whole
/// pass — `Config::validate` already rejects a malformed budget at apply
/// time, so a bad value can't reach here in practice.
pub fn quota_from_spec(name: &str, spec: &crate::config::NamespaceSpec) -> NamespaceQuota {
    use crate::config::types::{parse_byte_size, parse_cpu_millicores};
    NamespaceQuota {
        namespace: name.to_string(),
        max_cpu_millicores: spec
            .cpu
            .as_deref()
            .and_then(|v| parse_cpu_millicores(v).ok()),
        max_memory_bytes: spec.memory.as_deref().and_then(|v| parse_byte_size(v).ok()),
        max_gpus: spec.gpu,
        max_apps: spec.max_apps,
        max_replicas: spec.max_replicas,
    }
}

/// Build a `QuotaLedger` from the desired-state namespace table.
///
/// Namespaces with no configured limits still produce a quota entry, but
/// one that admits everything — harmless and keeps the map complete.
pub fn ledger_from_namespaces(
    namespaces: &std::collections::BTreeMap<String, crate::config::NamespaceSpec>,
) -> QuotaLedger {
    let quotas = namespaces
        .iter()
        .map(|(name, spec)| (name.clone(), quota_from_spec(name, spec)))
        .collect();
    QuotaLedger::new(quotas)
}

/// Per-namespace usage ledger for one scheduling pass.
///
/// The leader plans every app in a single pass. Quotas are *cumulative*
/// within a namespace, so a ledger accumulates usage as each app is
/// admitted: the second app in `prod` is checked against the first's
/// footprint, not a clean slate. Without this a namespace could hold two
/// apps that each fit alone but together bust the budget.
///
/// The leader builds this table from replicated desired-state namespaces with
/// [`ledger_from_namespaces`]. Namespaces without configured limits are unlimited;
/// declared limits apply cumulatively across the scheduling pass.
#[derive(Debug, Default)]
pub struct QuotaLedger {
    quotas: HashMap<String, NamespaceQuota>,
    usage: HashMap<String, NamespaceUsage>,
}

impl QuotaLedger {
    /// Build a ledger from a namespace → quota table.
    pub fn new(quotas: HashMap<String, NamespaceQuota>) -> Self {
        Self {
            quotas,
            usage: HashMap::new(),
        }
    }

    /// Whether any quota is configured. An empty ledger admits everything
    /// without allocating usage maps.
    pub fn is_empty(&self) -> bool {
        self.quotas.is_empty()
    }

    /// Check whether admitting `replicas` of an app requesting `per_replica`
    /// resources in `namespace` fits its quota; if so, record the usage.
    ///
    /// Returns `Ok(())` and mutates the ledger on admission, or the quota
    /// error without mutating on rejection. A namespace with no configured
    /// quota is always admitted (its usage is still tracked, harmlessly).
    pub fn try_admit(
        &mut self,
        namespace: &str,
        per_replica: &Resources,
        replicas: u32,
        is_new_app: bool,
    ) -> Result<(), QuotaError> {
        let entry = self.usage.entry(namespace.to_string()).or_default();
        if let Some(quota) = self.quotas.get(namespace) {
            check_quota(quota, entry, per_replica, replicas, is_new_app)?;
        }
        accumulate(entry, per_replica, replicas, is_new_app);
        Ok(())
    }

    /// Record one app's committed placements, `footprints` being the
    /// resources each was committed with, without an admission check. The
    /// app counts once, each placement as a replica.
    ///
    /// The leader charges every app's committed placements before admitting
    /// anything, converged or not, because they run whatever this pass
    /// decides (#2462). Charging only converged apps let a scale-up the
    /// quota refused, or an app that lost a node, vanish from the ledger, and
    /// the next app was admitted into the room its running replicas use.
    /// Already-running replicas are never rejected, hence no check.
    pub fn charge_committed_placements<'a>(
        &mut self,
        namespace: &str,
        footprints: impl IntoIterator<Item = &'a Resources>,
    ) {
        let entry = self.usage.entry(namespace.to_string()).or_default();
        for footprint in footprints {
            accumulate(entry, footprint, 1, false);
        }
        entry.app_count = entry.app_count.saturating_add(1);
    }

    /// Admit what an app adds to its committed footprint: `growth` in total
    /// resources and `new_replicas` more replicas, plus one app when
    /// `is_new_app`. Records the growth on admission; returns the quota
    /// error without recording anything on rejection.
    pub fn try_admit_growth(
        &mut self,
        namespace: &str,
        growth: &Resources,
        new_replicas: u32,
        is_new_app: bool,
    ) -> Result<(), QuotaError> {
        let entry = self.usage.entry(namespace.to_string()).or_default();
        if let Some(quota) = self.quotas.get(namespace) {
            check_totals(quota, entry, growth, new_replicas, is_new_app)?;
        }
        add_usage(entry, growth, new_replicas, is_new_app);
        Ok(())
    }

    /// Record `tasks` job attempts already in flight, each reserving
    /// `per_task`. Jobs count towards CPU, memory and GPUs, never towards
    /// the app or replica counts.
    pub fn charge_tasks(&mut self, namespace: &str, per_task: &Resources, tasks: u64) {
        let entry = self.usage.entry(namespace.to_string()).or_default();
        let tasks32 = u32::try_from(tasks).unwrap_or(u32::MAX);
        entry.cpu_millicores = entry
            .cpu_millicores
            .saturating_add(per_task.cpu_millicores.saturating_mul(tasks));
        entry.memory_bytes = entry
            .memory_bytes
            .saturating_add(per_task.memory_bytes.saturating_mul(tasks));
        entry.gpus = entry
            .gpus
            .saturating_add(per_task.gpus.saturating_mul(tasks32));
    }

    /// How many more job attempts reserving `per_task` fit in `namespace`
    /// now. `u64::MAX` when nothing limits them: no quota, or the quota
    /// doesn't cover any resource the task asks for.
    pub fn room_for_tasks(&self, namespace: &str, per_task: &Resources) -> u64 {
        let Some(quota) = self.quotas.get(namespace) else {
            return u64::MAX;
        };
        let usage = self.usage.get(namespace).cloned().unwrap_or_default();
        let fit = |limit: Option<u64>, used: u64, each: u64| match limit {
            Some(limit) if each > 0 => limit.saturating_sub(used) / each,
            _ => u64::MAX,
        };
        fit(
            quota.max_cpu_millicores,
            usage.cpu_millicores,
            per_task.cpu_millicores,
        )
        .min(fit(
            quota.max_memory_bytes,
            usage.memory_bytes,
            per_task.memory_bytes,
        ))
        .min(fit(
            quota.max_gpus.map(u64::from),
            u64::from(usage.gpus),
            u64::from(per_task.gpus),
        ))
    }

    /// The quota error for starting `tasks` more attempts reserving
    /// `per_task`, or `None` if they fit.
    pub fn task_quota_error(
        &self,
        namespace: &str,
        per_task: &Resources,
        tasks: u64,
    ) -> Option<QuotaError> {
        let quota = self.quotas.get(namespace)?;
        let usage = self.usage.get(namespace).cloned().unwrap_or_default();
        // App and replica limits don't apply to jobs: check the resources only.
        let resources_only = NamespaceQuota {
            max_apps: None,
            max_replicas: None,
            ..quota.clone()
        };
        let replicas = u32::try_from(tasks).unwrap_or(u32::MAX);
        check_quota(&resources_only, &usage, per_task, replicas, false).err()
    }
}

/// Whether two quota refusals name the same limit, ignoring the usage
/// numbers, which move with every finished task.
pub fn same_limit(a: &QuotaError, b: &QuotaError) -> bool {
    use QuotaError::*;
    match (a, b) {
        (
            CpuExceeded {
                namespace: a,
                limit: x,
                ..
            },
            CpuExceeded {
                namespace: b,
                limit: y,
                ..
            },
        )
        | (
            MemoryExceeded {
                namespace: a,
                limit: x,
                ..
            },
            MemoryExceeded {
                namespace: b,
                limit: y,
                ..
            },
        ) => a == b && x == y,
        (
            GpuExceeded {
                namespace: a,
                limit: x,
                ..
            },
            GpuExceeded {
                namespace: b,
                limit: y,
                ..
            },
        ) => a == b && x == y,
        _ => a == b,
    }
}

/// Add `replicas` of `per_replica` (and, when `count_app`, one app) to `entry`.
fn accumulate(entry: &mut NamespaceUsage, per_replica: &Resources, replicas: u32, count_app: bool) {
    add_usage(
        entry,
        &per_replica.saturating_mul(replicas),
        replicas,
        count_app,
    );
}

/// Add `total` resources, `replicas` replicas and, when `count_app`, one app
/// to `entry`.
fn add_usage(entry: &mut NamespaceUsage, total: &Resources, replicas: u32, count_app: bool) {
    entry.cpu_millicores = entry.cpu_millicores.saturating_add(total.cpu_millicores);
    entry.memory_bytes = entry.memory_bytes.saturating_add(total.memory_bytes);
    entry.gpus = entry.gpus.saturating_add(total.gpus);
    entry.replica_count = entry.replica_count.saturating_add(replicas);
    if count_app {
        entry.app_count = entry.app_count.saturating_add(1);
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn quota(ns: &str) -> NamespaceQuota {
        NamespaceQuota {
            namespace: ns.to_string(),
            max_cpu_millicores: Some(2000),
            max_memory_bytes: Some(4 * 1024 * 1024 * 1024),
            max_gpus: Some(2),
            max_apps: Some(5),
            max_replicas: Some(10),
        }
    }

    fn empty_usage() -> NamespaceUsage {
        NamespaceUsage::default()
    }

    #[test]
    fn allows_within_limits() {
        let res = Resources::new(500, 1024 * 1024 * 1024, 0);
        assert!(check_quota(&quota("prod"), &empty_usage(), &res, 2, true).is_ok());
    }

    #[test]
    fn rejects_cpu_exceeded() {
        let res = Resources::new(1500, 1024, 0);
        let err = check_quota(&quota("prod"), &empty_usage(), &res, 2, false);
        assert!(matches!(err, Err(QuotaError::CpuExceeded { .. })));
    }

    #[test]
    fn rejects_memory_exceeded() {
        let res = Resources::new(100, 3 * 1024 * 1024 * 1024, 0);
        let err = check_quota(&quota("prod"), &empty_usage(), &res, 2, false);
        assert!(matches!(err, Err(QuotaError::MemoryExceeded { .. })));
    }

    #[test]
    fn rejects_max_apps_exceeded() {
        let usage = NamespaceUsage {
            app_count: 5,
            ..Default::default()
        };
        let res = Resources::new(100, 1024, 0);
        let err = check_quota(&quota("prod"), &usage, &res, 1, true);
        assert!(matches!(err, Err(QuotaError::MaxAppsExceeded { .. })));
    }

    #[test]
    fn rejects_max_replicas_exceeded() {
        let usage = NamespaceUsage {
            replica_count: 9,
            ..Default::default()
        };
        let res = Resources::new(100, 1024, 0);
        let err = check_quota(&quota("prod"), &usage, &res, 2, false);
        assert!(matches!(err, Err(QuotaError::MaxReplicasExceeded { .. })));
    }

    #[test]
    fn quota_does_not_overflow_on_absurd_replica_product() {
        // A spec asking for a huge per-replica memory times a large replica
        // count must reject cleanly (saturate), not wrap around to a small
        // total that spuriously passes (DEP9).
        let q = NamespaceQuota {
            namespace: "prod".to_string(),
            max_cpu_millicores: None,
            max_memory_bytes: Some(1024),
            max_gpus: None,
            max_apps: None,
            max_replicas: None,
        };
        let res = Resources::new(0, u64::MAX, 0);
        let err = check_quota(&q, &empty_usage(), &res, 1_000_000, false);
        assert!(matches!(err, Err(QuotaError::MemoryExceeded { .. })));
    }

    #[test]
    fn ledger_accumulates_across_apps_in_a_namespace() {
        let q = NamespaceQuota {
            namespace: "prod".to_string(),
            max_cpu_millicores: Some(1000),
            max_memory_bytes: None,
            max_gpus: None,
            max_apps: None,
            max_replicas: None,
        };
        let mut ledger = QuotaLedger::new(HashMap::from([("prod".to_string(), q)]));
        // First app: 2 × 300m = 600m — fits under 1000m.
        assert!(
            ledger
                .try_admit("prod", &Resources::new(300, 0, 0), 2, true)
                .is_ok()
        );
        // Second app: 2 × 300m = 600m more → 1200m total > 1000m — rejected
        // because the first app already consumed the namespace budget.
        let err = ledger.try_admit("prod", &Resources::new(300, 0, 0), 2, true);
        assert!(
            matches!(err, Err(QuotaError::CpuExceeded { .. })),
            "cumulative usage should bust the quota: {err:?}"
        );
    }

    #[test]
    fn ledger_without_quota_admits_everything() {
        let mut ledger = QuotaLedger::default();
        assert!(ledger.is_empty());
        assert!(
            ledger
                .try_admit("anything", &Resources::new(9_999_999, 0, 0), 100, true)
                .is_ok()
        );
    }

    #[test]
    fn quota_from_spec_parses_resource_strings() {
        let spec = crate::config::NamespaceSpec {
            cpu: Some("8000m".to_string()),
            memory: Some("16Gi".to_string()),
            gpu: Some(2),
            max_apps: Some(50),
            max_replicas: Some(200),
            secret_key: false,
        };
        let quota = quota_from_spec("team", &spec);
        assert_eq!(quota.namespace, "team");
        assert_eq!(quota.max_cpu_millicores, Some(8000));
        assert_eq!(quota.max_memory_bytes, Some(16 * 1024 * 1024 * 1024));
        assert_eq!(quota.max_gpus, Some(2));
        assert_eq!(quota.max_apps, Some(50));
        assert_eq!(quota.max_replicas, Some(200));
    }

    #[test]
    fn quota_from_spec_reads_bare_cpu_as_cores() {
        let spec = crate::config::NamespaceSpec {
            cpu: Some("4".to_string()),
            memory: None,
            gpu: None,
            max_apps: None,
            max_replicas: None,
            secret_key: false,
        };
        assert_eq!(
            quota_from_spec("team", &spec).max_cpu_millicores,
            Some(4000)
        );
    }

    #[test]
    fn ledger_from_namespaces_enforces_declared_budget() {
        let mut namespaces = std::collections::BTreeMap::new();
        namespaces.insert(
            "prod".to_string(),
            crate::config::NamespaceSpec {
                cpu: Some("1000m".to_string()),
                memory: None,
                gpu: None,
                max_apps: None,
                max_replicas: None,
                secret_key: false,
            },
        );
        let mut ledger = ledger_from_namespaces(&namespaces);
        assert!(!ledger.is_empty());
        // 2 × 700m = 1400m > 1000m — rejected.
        let err = ledger.try_admit("prod", &Resources::new(700, 0, 0), 2, true);
        assert!(matches!(err, Err(QuotaError::CpuExceeded { .. })));
    }

    #[test]
    fn empty_namespaces_produce_empty_ledger() {
        let ledger = ledger_from_namespaces(&std::collections::BTreeMap::new());
        assert!(ledger.is_empty());
    }

    #[test]
    fn no_quota_allows_everything() {
        let unlimited = NamespaceQuota {
            namespace: "free".to_string(),
            max_cpu_millicores: None,
            max_memory_bytes: None,
            max_gpus: None,
            max_apps: None,
            max_replicas: None,
        };
        let res = Resources::new(999_999, 999_999_999, 100);
        assert!(check_quota(&unlimited, &empty_usage(), &res, 100, true).is_ok());
    }

    #[test]
    fn jobs_and_apps_share_one_namespace_quota() {
        // 2 CPUs: a 1.5-CPU app leaves room for two 250m attempts, not eight.
        let mut ledger = QuotaLedger::new(HashMap::from([("prod".to_string(), quota("prod"))]));
        let per_task = Resources::new(250, 0, 0);
        assert_eq!(ledger.room_for_tasks("prod", &per_task), 8);
        ledger.charge_tasks("prod", &Resources::new(1500, 0, 0), 1);
        assert_eq!(ledger.room_for_tasks("prod", &per_task), 2);
        ledger.charge_tasks("prod", &per_task, 2);
        assert_eq!(ledger.room_for_tasks("prod", &per_task), 0);
        // Job attempts never count as apps or replicas.
        assert!(
            ledger
                .try_admit("prod", &Resources::new(0, 0, 0), 10, true)
                .is_ok()
        );
    }

    #[test]
    fn namespace_without_quota_is_unlimited_for_jobs() {
        let mut ledger = QuotaLedger::new(HashMap::from([("prod".to_string(), quota("prod"))]));
        let per_task = Resources::new(1000, 64 << 20, 0);
        ledger.charge_tasks("batch", &per_task, 1_000_000);
        assert_eq!(ledger.room_for_tasks("batch", &per_task), u64::MAX);
        assert_eq!(ledger.task_quota_error("batch", &per_task, 1_000), None);
        // A quota that limits only GPUs leaves CPU-only tasks unlimited.
        let gpus_only = NamespaceQuota {
            max_cpu_millicores: None,
            max_memory_bytes: None,
            ..quota("gpu")
        };
        let ledger = QuotaLedger::new(HashMap::from([("gpu".to_string(), gpus_only)]));
        assert_eq!(ledger.room_for_tasks("gpu", &per_task), u64::MAX);
    }

    #[test]
    fn a_refusal_names_the_same_limit_however_usage_moves() {
        let refusal = |current| QuotaError::CpuExceeded {
            namespace: "prod".into(),
            current,
            requested: 500,
            limit: 2000,
        };
        assert!(same_limit(&refusal(1600), &refusal(1900)));
        assert!(!same_limit(
            &refusal(1600),
            &QuotaError::MemoryExceeded {
                namespace: "prod".into(),
                current: 0,
                requested: 1,
                limit: 2000,
            }
        ));
    }
}
