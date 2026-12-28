//! Bounded, in-memory cluster events for the Relish TUI.
//!
//! The ring forgets: it keeps the newest [`EVENT_BUFFER_CAP`] events and a
//! restart empties it. Audit records pass through it too, so the TUI and the
//! live stream show them, but their durable copy goes to the node's audit log
//! ([`crate::bun::audit`]), which job and health events can't evict.

use std::collections::{BTreeMap, VecDeque};

use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

/// Maximum number of historical events retained in memory.
pub const EVENT_BUFFER_CAP: usize = 1024;

/// How often a followed event stream carries a keep-alive when it has no
/// event to send: an SSE comment on `/v1/events?follow=true`, and a ping from
/// `relish tui` on the WebSocket. The manual promises it to controllers, so a
/// client can tell a quiet stream from a dead one (#3220).
pub const FOLLOW_KEEP_ALIVE: std::time::Duration = std::time::Duration::from_secs(15);

/// How long a followed event stream may stay silent, keep-alives included,
/// before its reader counts it as dead and opens it again: three keep-alives
/// missed. A peer that lost power never closes the connection, and TCP only
/// notices a dead peer when it sends (#3220).
pub const FOLLOW_IDLE: std::time::Duration =
    std::time::Duration::from_secs(3 * FOLLOW_KEEP_ALIVE.as_secs());

/// A cluster event suitable for display and streaming.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClusterEvent {
    /// Monotonically increasing process-local sequence number.
    pub sequence: u64,
    /// Unix timestamp in seconds.
    pub timestamp: u64,
    /// Kind of lifecycle event.
    pub kind: EventKind,
    /// Event severity.
    pub severity: EventSeverity,
    /// Related app, when applicable.
    pub app: Option<String>,
    /// Related namespace, when applicable.
    pub namespace: Option<String>,
    /// Related node, when applicable: the node the event is about, which
    /// needn't be the node that recorded it.
    pub node: Option<String>,
    /// The node that recorded the event, whose `sequence` this is. A node's
    /// own store leaves it empty; a cluster-wide answer fills it in, and
    /// orders one node's events in a second by it and `sequence` (#3170).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorder: Option<String>,
    /// Stable audit action, for example `fault.injected`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    /// Authenticated principal responsible for an audited action.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub principal: Option<String>,
    /// The address an audited request came from, as this node saw it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_address: Option<String>,
    /// Stable action-specific facts for machine consumers.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub details: BTreeMap<String, String>,
    /// Human-readable description.
    pub message: String,
}

/// Named input for a structured, authenticated audit event.
#[derive(Debug, Clone)]
pub struct AuditEvent {
    /// Unix timestamp in seconds.
    pub timestamp: u64,
    /// Event category.
    pub kind: EventKind,
    /// Event importance.
    pub severity: EventSeverity,
    /// Stable machine-readable action.
    pub action: String,
    /// Stable authenticated credential principal.
    pub principal: String,
    /// What kind of principal that is (#1682's design).
    pub principal_kind: crate::sesame::types::PrincipalKind,
    /// Related app, when applicable.
    pub app: Option<String>,
    /// Related namespace, when applicable.
    pub namespace: Option<String>,
    /// Related node, when applicable.
    pub node: Option<String>,
    /// The address the request came from, when a client asked for the
    /// action. `None` for the cluster's own actions (expiry, sweeps).
    pub source_address: Option<std::net::SocketAddr>,
    /// Stable action-specific facts.
    pub details: BTreeMap<String, String>,
    /// Human-readable description.
    pub message: String,
}

/// Categories emitted by the Bun agent in Phase 13.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EventKind {
    /// A deployment completed or failed.
    Deploy,
    /// An instance restarted.
    Restart,
    /// Instance health changed.
    Health,
    /// An app stopped.
    Stop,
    /// A job completed successfully.
    JobCompleted,
    /// A job exhausted its retries.
    JobFailed,
    /// A cron occurrence was claimed but not run: no active-run slot was free.
    JobSkipped,
    /// A job run was cancelled.
    JobCancelled,
    /// A node holding a job run's work went quiet; the outcome is unknown.
    JobUnknown,
    /// An alert changed state.
    Alert,
    /// A fault was injected or cleared.
    Fault,
    /// An API or join token was created or revoked.
    Token,
    /// A secret-encryption key was rotated or a rotation finalised.
    Secret,
    /// A workload identity or image signature was issued.
    Identity,
    /// An operator changed the cluster: apply, delete, exec, upgrade,
    /// snapshot, job submission and the other audited actions.
    Operation,
    /// The API refused a request to an audited route, or summarises the
    /// refusals it suppressed (#798).
    Refusal,
    /// The scheduler couldn't place every replica of an app, or now has
    /// (#702).
    Placement,
    /// The autoscaler has had no metrics for an app for longer than its
    /// window, so it can't scale it, or has them again (#2882).
    Autoscale,
    /// A node was cordoned for a reason, or a reason was cleared (#2106).
    Cordon,
    /// A host workload's process owner died while the workload ran, and
    /// Bun killed the workload through its cgroup, or couldn't (#3102).
    OrphanedWorkload,
    /// A node's drain started, timed out, finished or ended (#659).
    Drain,
    /// A replica's move was requested, activated or ended (#659).
    Move,
    /// A recovery rehearsal started or ended (#632).
    Rehearsal,
}

/// Importance of an event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EventSeverity {
    /// Normal operation.
    Info,
    /// Degraded operation that deserves attention.
    Warning,
    /// Operation failed or service is unavailable.
    Critical,
}

/// A bounded event history with a live broadcast feed.
pub struct EventStore {
    buffer: VecDeque<ClusterEvent>,
    next_sequence: u64,
    live: broadcast::Sender<ClusterEvent>,
    /// The node's durable audit log, when it has one. Every audit record
    /// goes there as well as into the ring.
    audit: Option<crate::bun::audit::AuditLog>,
}

impl Default for EventStore {
    fn default() -> Self {
        Self::new()
    }
}

impl EventStore {
    /// Create an empty store.
    pub fn new() -> Self {
        let (live, _) = broadcast::channel(256);
        Self {
            buffer: VecDeque::with_capacity(EVENT_BUFFER_CAP),
            next_sequence: 1,
            live,
            audit: None,
        }
    }

    /// Send every audit record to `log` as well as the ring.
    pub fn set_audit_log(&mut self, log: crate::bun::audit::AuditLog) {
        self.audit = Some(log);
    }

    /// The durable audit log, when this node keeps one.
    pub fn audit_log(&self) -> Option<&crate::bun::audit::AuditLog> {
        self.audit.as_ref()
    }

    /// Record an event, returning its assigned sequence number.
    #[allow(clippy::too_many_arguments)]
    pub fn record(
        &mut self,
        timestamp: u64,
        kind: EventKind,
        severity: EventSeverity,
        app: Option<String>,
        namespace: Option<String>,
        node: Option<String>,
        message: String,
    ) -> u64 {
        self.record_with_details(
            timestamp,
            kind,
            severity,
            app,
            namespace,
            node,
            message,
            BTreeMap::new(),
        )
    }

    /// Record an event that carries machine-readable `details`, such as a
    /// decision's rule and evidence ([`crate::bun::decisions`]).
    #[allow(clippy::too_many_arguments)]
    pub fn record_with_details(
        &mut self,
        timestamp: u64,
        kind: EventKind,
        severity: EventSeverity,
        app: Option<String>,
        namespace: Option<String>,
        node: Option<String>,
        message: String,
        details: BTreeMap<String, String>,
    ) -> u64 {
        let sequence = self.next_sequence;
        self.next_sequence = self.next_sequence.saturating_add(1);
        let event = ClusterEvent {
            sequence,
            timestamp,
            kind,
            severity,
            app,
            namespace,
            node,
            recorder: None,
            action: None,
            principal: None,
            source_address: None,
            details,
            message,
        };
        if self.buffer.len() == EVENT_BUFFER_CAP {
            self.buffer.pop_front();
        }
        self.buffer.push_back(event.clone());
        let _ = self.live.send(event);
        sequence
    }

    /// Record a machine-readable audit event with authenticated attribution.
    ///
    /// The event goes into the ring and, when the node has one, to its
    /// durable audit log. The receipt says when the log has it on disk; an
    /// API handler waits for that before answering (after releasing this
    /// store's lock), while the cluster's own background actions drop it.
    pub fn record_audit(&mut self, audit: AuditEvent) -> crate::bun::audit::AuditReceipt {
        let receipt = match &self.audit {
            Some(log) => log.submit(audit.clone()),
            None => crate::bun::audit::AuditReceipt::none(),
        };
        let sequence = self.next_sequence;
        self.next_sequence = self.next_sequence.saturating_add(1);
        let event = ClusterEvent {
            sequence,
            timestamp: audit.timestamp,
            kind: audit.kind,
            severity: audit.severity,
            app: audit.app,
            namespace: audit.namespace,
            node: audit.node,
            recorder: None,
            action: Some(audit.action),
            principal: Some(audit.principal),
            source_address: audit.source_address.map(|address| address.to_string()),
            details: audit.details,
            message: audit.message,
        };
        if self.buffer.len() == EVENT_BUFFER_CAP {
            self.buffer.pop_front();
        }
        self.buffer.push_back(event.clone());
        let _ = self.live.send(event);
        receipt
    }

    /// Return recent matching events in chronological order.
    pub fn recent(
        &self,
        limit: usize,
        app: Option<&str>,
        min_severity: Option<EventSeverity>,
    ) -> Vec<ClusterEvent> {
        let mut events: Vec<_> = self
            .buffer
            .iter()
            .rev()
            .filter(|event| {
                app.is_none_or(|name| {
                    crate::bun::audit::touched_app(event.app.as_deref(), &event.details, name)
                })
            })
            .filter(|event| min_severity.is_none_or(|level| event.severity >= level))
            .take(limit.min(EVENT_BUFFER_CAP))
            .cloned()
            .collect();
        events.reverse();
        events
    }

    /// Subscribe to events recorded after this call.
    pub fn subscribe(&self) -> broadcast::Receiver<ClusterEvent> {
        self.live.subscribe()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(store: &mut EventStore, app: &str, severity: EventSeverity) -> u64 {
        store.record(
            1,
            EventKind::Deploy,
            severity,
            Some(app.to_string()),
            Some("default".to_string()),
            None,
            format!("deployed {app}"),
        )
    }

    #[test]
    fn sequence_increases_and_ring_discards_oldest() {
        let mut store = EventStore::new();
        for index in 0..EVENT_BUFFER_CAP + 2 {
            record(&mut store, &format!("app-{index}"), EventSeverity::Info);
        }
        let events = store.recent(EVENT_BUFFER_CAP, None, None);
        assert_eq!(events.len(), EVENT_BUFFER_CAP);
        assert_eq!(events.first().map(|event| event.sequence), Some(3));
        assert_eq!(events.last().map(|event| event.sequence), Some(1026));
    }

    #[test]
    fn recent_filters_by_app_and_minimum_severity() {
        let mut store = EventStore::new();
        record(&mut store, "web", EventSeverity::Info);
        record(&mut store, "web", EventSeverity::Critical);
        record(&mut store, "worker", EventSeverity::Critical);
        let events = store.recent(10, Some("web"), Some(EventSeverity::Warning));
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].app.as_deref(), Some("web"));
    }

    #[test]
    fn recent_finds_a_multi_app_apply_by_any_app_it_listed() {
        let mut store = EventStore::new();
        store.record_audit(AuditEvent {
            timestamp: 1,
            kind: EventKind::Operation,
            severity: EventSeverity::Info,
            action: "app.applied".to_string(),
            principal: "token:alice".to_string(),
            principal_kind: crate::sesame::types::PrincipalKind::Human,
            app: None,
            namespace: Some("default".to_string()),
            node: None,
            source_address: None,
            details: BTreeMap::from([(
                "workloads".to_string(),
                "backend@default,frontend@default".to_string(),
            )]),
            message: "app.applied in default by alice".to_string(),
        });
        assert_eq!(store.recent(10, Some("backend"), None).len(), 1);
        assert_eq!(store.recent(10, Some("frontend"), None).len(), 1);
        assert!(store.recent(10, Some("worker"), None).is_empty());
    }

    #[tokio::test]
    async fn job_events_cannot_evict_audit_records() {
        let dir = tempfile::tempdir().unwrap();
        let log = crate::bun::audit::AuditLog::open(
            dir.path().join("audit"),
            crate::bun::audit::AuditLimits::from_total(1 << 20),
        )
        .unwrap();
        let mut store = EventStore::new();
        store.set_audit_log(log.clone());
        let receipt = store.record_audit(AuditEvent {
            timestamp: 1,
            kind: EventKind::Token,
            severity: EventSeverity::Info,
            action: "token.created".to_string(),
            principal: "token:admin".to_string(),
            principal_kind: crate::sesame::types::PrincipalKind::Human,
            app: None,
            namespace: None,
            node: Some("node-1".to_string()),
            source_address: None,
            details: BTreeMap::new(),
            message: "token ci created".to_string(),
        });
        assert!(receipt.written().await);
        // A busy array's completions push the record out of the ring...
        for index in 0..EVENT_BUFFER_CAP + 10 {
            store.record(
                2,
                EventKind::JobCompleted,
                EventSeverity::Info,
                Some(format!("job-{index}")),
                Some("default".to_string()),
                None,
                "completed".to_string(),
            );
        }
        let ring = store.recent(EVENT_BUFFER_CAP, None, None);
        assert!(ring.iter().all(|event| event.action.is_none()));
        // ...but the audit log still has it.
        let records = log
            .query(crate::bun::audit::AuditFilter::default())
            .await
            .unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].action, "token.created");
    }

    #[tokio::test]
    async fn subscribers_receive_new_events() {
        let mut store = EventStore::new();
        let mut receiver = store.subscribe();
        record(&mut store, "web", EventSeverity::Info);
        assert_eq!(receiver.recv().await.unwrap().sequence, 1);
    }
}
