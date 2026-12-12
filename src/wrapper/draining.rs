/// Connection draining for zero-downtime deploys.
///
/// When a backend needs to be replaced (rolling deploy, health
/// failure), Bun tells Wrapper to drain it. The backend moves
/// from active to draining: no new requests are routed to it,
/// but in-flight requests are allowed to complete. Once all
/// connections are done, Wrapper tells
/// Bun the drain is complete and the container can be stopped.
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{Mutex, mpsc};
use tokio_util::sync::CancellationToken;

/// The drain a backend gets when its timeout is too large to add to the
/// clock: the most `drain_timeout` config accepts.
const DRAIN_TIMEOUT_FALLBACK: Duration = Duration::from_secs(60 * 60);

/// A drain tracker shared between the live Wrapper proxy and Bun's deploy
/// path.
///
/// The proxy holds a clone and captures each candidate backend's request count
/// as requests come and go; Bun holds another clone, starts a drain when it
/// retires an old instance, and waits until that instance's in-flight count
/// reaches zero before killing the container. Deadlines cancel requests; both
/// sides reach through the same `Arc<Mutex<DrainTracker>>`, so the tracker
/// that was library-only in earlier phases now governs the real path.
///
/// `Arc<Mutex<…>>` is Rust's shared-mutable-state idiom for async code: the
/// `Arc` (atomically reference-counted pointer) lets several tasks own a
/// handle to the same tracker, and the tokio `Mutex` serialises access so
/// only one task mutates it at a time. We use the tokio `Mutex`, not the
/// std one, because it yields rather than blocking the runtime thread.
#[derive(Clone)]
pub struct SharedDrains(Arc<Mutex<DrainTracker>>);

impl SharedDrains {
    /// Wrap a tracker so several tasks can share it.
    pub fn new(tracker: DrainTracker) -> Self {
        Self(Arc::new(Mutex::new(tracker)))
    }

    /// Begin draining an instance. New traffic should already be routed away
    /// (the caller rebuilds the routing table first); this only starts the
    /// in-flight countdown.
    pub async fn start_drain(&self, cmd: &DrainCommand) -> bool {
        self.0.lock().await.start_drain(cmd)
    }

    /// Capture every candidate while the caller still holds the routing read lock.
    /// A deadline that has already fired refuses the whole capture.
    ///
    /// Returns one termination token per candidate, in the same order as
    /// `instance_ids`, so the caller can keep only the one it ends up using.
    pub(crate) async fn capture_requests(
        &self,
        instance_ids: &[String],
        websocket: bool,
    ) -> Option<Vec<CancellationToken>> {
        let mut tracker = self.0.lock().await;
        if instance_ids.iter().any(|id| tracker.is_terminating(id)) {
            return None;
        }
        let tokens = instance_ids
            .iter()
            .map(|id| {
                let entry = tracker
                    .draining
                    .entry(id.clone())
                    .or_insert_with(DrainEntry::active);
                entry.active_connections += 1;
                if websocket {
                    entry.websocket_connections += 1;
                    entry.websockets.clone()
                } else {
                    entry.terminate.clone()
                }
            })
            .collect();
        Some(tokens)
    }

    /// End every WebSocket spliced to these backends now, with Close 1001,
    /// while their ordinary requests keep the rest of their drain (#2712).
    ///
    /// The consumer calls this when it withdraws a backend another node
    /// runs: that node stops the instance on its own clock, and a WebSocket
    /// left to this node's longer drain would see the backend vanish under
    /// it, a bare EOF instead of a Close frame. A backend nothing has
    /// captured is left untracked.
    pub async fn close_websockets(&self, instance_ids: &[String]) {
        let tracker = self.0.lock().await;
        for id in instance_ids {
            if let Some(entry) = tracker.draining.get(id) {
                entry.websockets.cancel();
            }
        }
    }

    /// True while `instance_id` is still draining.
    pub async fn is_draining(&self, instance_id: &str) -> bool {
        self.0.lock().await.is_draining(instance_id)
    }

    /// True once `instance_id`'s drain deadline has passed but it is still
    /// tracked — the window in which its connections are being force-torn-down
    /// and any new request must be rejected with 503.
    pub async fn is_terminating(&self, instance_id: &str) -> bool {
        self.0.lock().await.is_terminating(instance_id)
    }

    /// The termination signal for `instance_id`, if it is draining.
    ///
    /// An in-flight request to a draining backend clones this token and races
    /// it against its own work: when the drain deadline forces completion the
    /// token is cancelled, so the request stops streaming and the connection
    /// closes rather than running on against a container about to be killed.
    pub async fn terminate_token(&self, instance_id: &str) -> Option<CancellationToken> {
        self.0.lock().await.terminate_token(instance_id)
    }

    /// Record a request arriving at a draining backend.
    pub async fn increment_connections(&self, instance_id: &str) {
        self.0.lock().await.increment_connections(instance_id);
    }

    /// Record a request to a draining backend finishing.
    pub async fn decrement_connections(&self, instance_id: &str) {
        self.0.lock().await.decrement_connections(instance_id);
    }

    /// Record a WebSocket splice opening to a draining backend (ING4).
    pub async fn increment_websocket(&self, instance_id: &str) {
        self.0.lock().await.increment_websocket(instance_id);
    }

    /// Record a WebSocket splice to a draining backend closing (ING4).
    pub async fn decrement_websocket(&self, instance_id: &str) {
        self.0.lock().await.decrement_websocket(instance_id);
    }

    /// Sweep for completed drains, returning the instance IDs that are done.
    pub async fn check_completions(&self) -> Vec<String> {
        self.0.lock().await.check_completions().await
    }

    /// Start draining every command's instance, sweep finished drains, and
    /// report whether all of those instances have released their requests.
    /// An instance that is already draining keeps its earlier deadline.
    pub async fn drain_all(&self, commands: &[DrainCommand]) -> bool {
        for command in commands {
            self.start_drain(command).await;
        }
        self.check_completions().await;
        for command in commands {
            if self.is_draining(&command.instance_id).await {
                return false;
            }
        }
        true
    }

    /// Wait until `instance_id` has no in-flight requests. Its deadline asks
    /// those requests to cancel; their guards must still release. Returns once it is no longer
    /// tracked. Polls rather than blocks, so it never wedges the runtime.
    pub async fn wait_drained(&self, instance_id: &str) {
        loop {
            let done = {
                let mut tracker = self.0.lock().await;
                if !tracker.is_draining(instance_id) {
                    break;
                }
                tracker.check_completions().await;
                !tracker.is_draining(instance_id)
            };
            if done {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

/// A command from Bun to Wrapper to drain a backend.
#[derive(Debug, Clone)]
pub struct DrainCommand {
    /// App name.
    pub app_name: String,
    /// Instance being drained.
    pub instance_id: String,
    /// How long to wait for in-flight requests before force-closing.
    pub timeout: Duration,
}

/// Notification from Wrapper to Bun that draining is complete.
#[derive(Debug, Clone)]
pub struct DrainComplete {
    /// App name.
    pub app_name: String,
    /// Instance that finished draining.
    pub instance_id: String,
}

/// Tracks draining backends and their deadlines.
pub struct DrainTracker {
    /// Captured backends, active or draining, keyed by instance ID.
    draining: HashMap<String, DrainEntry>,
    /// Channel to notify Bun when draining is complete.
    complete_tx: mpsc::Sender<DrainComplete>,
}

/// Request ownership for one active or draining backend.
struct DrainEntry {
    app_name: String,
    /// None while active; Some asks requests to cancel after this deadline.
    deadline: Option<Instant>,
    /// Number of in-flight connections to this backend.
    active_connections: u32,
    /// Number of WebSocket connections (subset of active_connections).
    websocket_connections: u32,
    /// Requests cancellation at the deadline, or when an idle drain completes.
    /// Cancellation itself does not release a request count.
    terminate: CancellationToken,
    /// What a WebSocket splice to this backend watches: a child of
    /// `terminate`, so the drain deadline ends it too, but one that can also
    /// be cancelled on its own to close WebSockets before ordinary requests
    /// (#2712).
    websockets: CancellationToken,
}

impl DrainTracker {
    /// Create a new drain tracker.
    pub fn new(complete_tx: mpsc::Sender<DrainComplete>) -> Self {
        Self {
            draining: HashMap::new(),
            complete_tx,
        }
    }

    /// Start draining a backend. Returns true if the backend was
    /// added, false if it was already draining.
    pub fn start_drain(&mut self, cmd: &DrainCommand) -> bool {
        let entry = self
            .draining
            .entry(cmd.instance_id.clone())
            .or_insert_with(DrainEntry::active);
        if entry.deadline.is_some() {
            return false;
        }
        entry.app_name = cmd.app_name.clone();
        // `Instant + Duration` panics when the sum doesn't fit the clock
        // (#2378), so a timeout too large to add gets the most config
        // accepts.
        let now = Instant::now();
        entry.deadline = Some(
            now.checked_add(cmd.timeout)
                .or_else(|| now.checked_add(DRAIN_TIMEOUT_FALLBACK))
                .unwrap_or(now),
        );
        true
    }

    /// Whether `instance_id` is draining and its deadline has already passed.
    ///
    /// This is the "terminating" state: the backend is about to be killed, so
    /// the proxy rejects any *new* request routed to it with 503 rather than
    /// piling more load onto a container on its way out.
    pub fn is_terminating(&self, instance_id: &str) -> bool {
        self.draining.get(instance_id).is_some_and(|entry| {
            entry.terminate.is_cancelled()
                || entry
                    .deadline
                    .is_some_and(|deadline| Instant::now() >= deadline)
        })
    }

    /// The termination token for a captured or draining `instance_id`.
    pub fn terminate_token(&self, instance_id: &str) -> Option<CancellationToken> {
        self.draining.get(instance_id).map(|e| e.terminate.clone())
    }

    /// Record a captured backend before releasing the routing read lock.
    pub fn increment_connections(&mut self, instance_id: &str) {
        let entry = self
            .draining
            .entry(instance_id.to_owned())
            .or_insert_with(DrainEntry::active);
        entry.active_connections += 1;
    }

    /// Record that a connection to a draining backend completed.
    pub fn decrement_connections(&mut self, instance_id: &str) {
        if let Some(entry) = self.draining.get_mut(instance_id) {
            entry.active_connections = entry.active_connections.saturating_sub(1);
        }
        self.forget_idle_active(instance_id);
    }

    /// Record that a WebSocket connection was established to a draining backend.
    pub fn increment_websocket(&mut self, instance_id: &str) {
        if let Some(entry) = self.draining.get_mut(instance_id) {
            entry.websocket_connections += 1;
        }
    }

    /// Record that a WebSocket connection to a draining backend closed.
    pub fn decrement_websocket(&mut self, instance_id: &str) {
        if let Some(entry) = self.draining.get_mut(instance_id) {
            entry.websocket_connections = entry.websocket_connections.saturating_sub(1);
        }
        self.forget_idle_active(instance_id);
    }

    /// Get the WebSocket Close frame bytes to send during draining.
    ///
    /// Returns a Close frame with status 1001 (Going Away) for each
    /// draining backend that has active WebSocket connections.
    pub fn websocket_close_frame() -> Vec<u8> {
        super::websocket::build_close_frame(1001)
    }

    /// Check whether a backend is currently draining.
    pub fn is_draining(&self, instance_id: &str) -> bool {
        self.draining
            .get(instance_id)
            .is_some_and(|entry| entry.deadline.is_some())
    }

    /// Check all draining backends and complete any that are done
    /// (zero connections). A deadline requests cancellation, but does not
    /// acknowledge release. Returns the instance IDs
    /// that completed.
    pub async fn check_completions(&mut self) -> Vec<String> {
        let now = Instant::now();
        let mut completed = Vec::new();

        for (id, entry) in &self.draining {
            let Some(deadline) = entry.deadline else {
                continue;
            };
            let idle = entry.active_connections == 0 && entry.websocket_connections == 0;
            if idle || now >= deadline {
                entry.terminate.cancel();
            }
            // Cancellation asks a request to stop; its guard proves it stopped.
            if idle {
                // The shared tracker lock also protects request cleanup.
                // Never hold it while waiting for a notification consumer.
                match self.complete_tx.try_send(DrainComplete {
                    app_name: entry.app_name.clone(),
                    instance_id: id.clone(),
                }) {
                    Ok(()) | Err(mpsc::error::TrySendError::Closed(_)) => {
                        completed.push(id.clone());
                    }
                    Err(mpsc::error::TrySendError::Full(_)) => {}
                }
            }
        }

        for id in &completed {
            self.draining.remove(id);
        }

        completed
    }

    /// Number of backends currently draining.
    pub fn draining_count(&self) -> usize {
        self.draining
            .values()
            .filter(|entry| entry.deadline.is_some())
            .count()
    }

    fn forget_idle_active(&mut self, instance_id: &str) {
        if self.draining.get(instance_id).is_some_and(|entry| {
            entry.deadline.is_none()
                && entry.active_connections == 0
                && entry.websocket_connections == 0
        }) {
            self.draining.remove(instance_id);
        }
    }
}

impl DrainEntry {
    fn active() -> Self {
        let terminate = CancellationToken::new();
        Self {
            app_name: String::new(),
            deadline: None,
            active_connections: 0,
            websocket_connections: 0,
            websockets: terminate.child_token(),
            terminate,
        }
    }
}

/// Wait for any captured backend to require cancellation; an empty set never fires.
pub(crate) async fn wait_for_termination(tokens: &[CancellationToken]) {
    use futures_util::{StreamExt, stream::FuturesUnordered};
    if tokens.is_empty() {
        std::future::pending::<()>().await;
    }
    let mut waits: FuturesUnordered<_> = tokens.iter().map(CancellationToken::cancelled).collect();
    waits.next().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drain_cmd(app: &str, instance: &str, timeout_secs: u64) -> DrainCommand {
        DrainCommand {
            app_name: app.to_string(),
            instance_id: instance.to_string(),
            timeout: Duration::from_secs(timeout_secs),
        }
    }

    /// A drain timeout too large to add to the clock still drains, rather
    /// than panicking the caller (#2378, #2527). Passed in directly: config
    /// refuses such a `drain_timeout` before it gets here.
    #[tokio::test]
    async fn a_drain_timeout_too_large_to_add_to_the_clock_does_not_panic() {
        let (tx, _rx) = mpsc::channel(1);
        let mut tracker = DrainTracker::new(tx);
        let command = DrainCommand {
            app_name: "web".into(),
            instance_id: "web-0".into(),
            timeout: Duration::MAX,
        };
        assert!(tracker.start_drain(&command));
        assert!(!tracker.is_terminating("web-0"));
    }

    #[tokio::test]
    async fn full_completion_queue_preserves_pending_notification_without_blocking_cleanup() {
        let (tx, mut rx) = mpsc::channel(1);
        tx.send(DrainComplete {
            app_name: "previous".into(),
            instance_id: "previous-0".into(),
        })
        .await
        .unwrap();
        let drains = SharedDrains::new(DrainTracker::new(tx));
        drains.start_drain(&drain_cmd("web", "web-0", 30)).await;
        let completed =
            tokio::time::timeout(Duration::from_millis(100), drains.check_completions())
                .await
                .expect("full notification queue blocked the shared drain tracker");
        assert!(completed.is_empty());
        assert!(drains.is_draining("web-0").await);
        assert_eq!(rx.recv().await.unwrap().instance_id, "previous-0");
        assert_eq!(drains.check_completions().await, vec!["web-0"]);
        assert_eq!(rx.recv().await.unwrap().instance_id, "web-0");
        assert!(!drains.is_draining("web-0").await);
    }

    #[tokio::test]
    async fn drain_all_reports_released_only_when_every_instance_is_idle() {
        let (tx, _rx) = mpsc::channel(16);
        let drains = SharedDrains::new(DrainTracker::new(tx));
        drains.increment_connections("web-1").await;
        let commands = [drain_cmd("web", "web-0", 30), drain_cmd("web", "web-1", 30)];
        assert!(!drains.drain_all(&commands).await);
        assert!(!drains.is_draining("web-0").await);
        drains.decrement_connections("web-1").await;
        assert!(drains.drain_all(&commands).await);
    }

    #[tokio::test]
    async fn closed_completion_receiver_does_not_prevent_observed_drain_completion() {
        let (tx, rx) = mpsc::channel(1);
        drop(rx);
        let drains = SharedDrains::new(DrainTracker::new(tx));
        drains.start_drain(&drain_cmd("web", "web-0", 30)).await;
        assert_eq!(drains.check_completions().await, vec!["web-0"]);
        assert!(!drains.is_draining("web-0").await);
    }

    #[tokio::test]
    async fn deadline_cancels_but_waits_for_positive_request_release() {
        let (tx, mut rx) = mpsc::channel(1);
        let mut tracker = DrainTracker::new(tx);
        tracker.start_drain(&drain_cmd("web", "web-0", 0));
        tracker.increment_connections("web-0");
        let token = tracker.terminate_token("web-0").unwrap();
        assert!(
            tracker.check_completions().await.is_empty(),
            "deadline was mistaken for completed cleanup"
        );
        assert!(token.is_cancelled());
        assert!(tracker.is_draining("web-0"));
        assert!(rx.try_recv().is_err());
        tracker.decrement_connections("web-0");
        assert_eq!(tracker.check_completions().await, vec!["web-0"]);
        assert_eq!(rx.recv().await.unwrap().instance_id, "web-0");
    }

    #[tokio::test]
    async fn start_drain_adds_entry() {
        let (tx, _rx) = mpsc::channel(16);
        let mut tracker = DrainTracker::new(tx);

        let cmd = drain_cmd("web", "web-0", 30);
        assert!(tracker.start_drain(&cmd));
        assert!(tracker.is_draining("web-0"));
        assert_eq!(tracker.draining_count(), 1);
    }

    #[tokio::test]
    async fn duplicate_drain_returns_false() {
        let (tx, _rx) = mpsc::channel(16);
        let mut tracker = DrainTracker::new(tx);

        let cmd = drain_cmd("web", "web-0", 30);
        assert!(tracker.start_drain(&cmd));
        assert!(!tracker.start_drain(&cmd));
    }

    #[tokio::test]
    async fn zero_connections_completes_immediately() {
        let (tx, mut rx) = mpsc::channel(16);
        let mut tracker = DrainTracker::new(tx);

        tracker.start_drain(&drain_cmd("web", "web-0", 30));

        let completed = tracker.check_completions().await;
        assert_eq!(completed, vec!["web-0"]);
        assert!(!tracker.is_draining("web-0"));

        // Should have sent completion notification
        let notification = rx.try_recv().unwrap();
        assert_eq!(notification.instance_id, "web-0");
        assert_eq!(notification.app_name, "web");
    }

    #[tokio::test]
    async fn active_connections_prevent_completion() {
        let (tx, _rx) = mpsc::channel(16);
        let mut tracker = DrainTracker::new(tx);

        tracker.start_drain(&drain_cmd("web", "web-0", 30));
        tracker.increment_connections("web-0");

        let completed = tracker.check_completions().await;
        assert!(completed.is_empty());
        assert!(tracker.is_draining("web-0"));
    }

    #[tokio::test]
    async fn connections_drained_then_completes() {
        let (tx, _rx) = mpsc::channel(16);
        let mut tracker = DrainTracker::new(tx);

        tracker.start_drain(&drain_cmd("web", "web-0", 30));
        tracker.increment_connections("web-0");
        tracker.increment_connections("web-0");

        // Still active
        let completed = tracker.check_completions().await;
        assert!(completed.is_empty());

        // Drain both connections
        tracker.decrement_connections("web-0");
        tracker.decrement_connections("web-0");

        let completed = tracker.check_completions().await;
        assert_eq!(completed, vec!["web-0"]);
    }

    #[tokio::test]
    async fn timeout_requests_cancellation_before_completion() {
        let (tx, _rx) = mpsc::channel(16);
        let mut tracker = DrainTracker::new(tx);

        // Use a zero timeout so it expires immediately
        tracker.start_drain(&drain_cmd("web", "web-0", 0));
        tracker.increment_connections("web-0");

        // Despite active connections, timeout = 0 means deadline is already past
        // (or at Instant::now()). We need to wait a tiny bit.
        tokio::time::sleep(Duration::from_millis(1)).await;

        let completed = tracker.check_completions().await;
        assert!(completed.is_empty());
        tracker.decrement_connections("web-0");
        assert_eq!(tracker.check_completions().await, vec!["web-0"]);
    }

    #[tokio::test]
    async fn not_draining_returns_false() {
        let (tx, _rx) = mpsc::channel(16);
        let tracker = DrainTracker::new(tx);

        assert!(!tracker.is_draining("nonexistent"));
    }

    #[tokio::test]
    async fn open_websocket_prevents_completion() {
        // ING4: a live WebSocket splice holds the drain open even though the
        // plain HTTP count is zero, so a rolling deploy waits for it.
        let (tx, _rx) = mpsc::channel(16);
        let mut tracker = DrainTracker::new(tx);

        tracker.start_drain(&drain_cmd("web", "web-0", 30));
        // A WebSocket bumps both the connection and the websocket counter.
        tracker.increment_connections("web-0");
        tracker.increment_websocket("web-0");

        // The HTTP request part finishes, but the WebSocket is still spliced.
        tracker.decrement_connections("web-0");
        let completed = tracker.check_completions().await;
        assert!(
            completed.is_empty(),
            "drain completed while a WebSocket was still open"
        );
        assert!(tracker.is_draining("web-0"));

        // The WebSocket closes; now the drain can complete.
        tracker.decrement_websocket("web-0");
        let completed = tracker.check_completions().await;
        assert_eq!(completed, vec!["web-0"]);
    }

    #[tokio::test]
    async fn expired_drain_signals_termination() {
        // ING/§5.5: when the deadline passes while a connection is still
        // open, the terminate token fires so the live
        // proxy tears that connection down instead of leaving it running.
        let (tx, _rx) = mpsc::channel(16);
        let mut tracker = DrainTracker::new(tx);

        tracker.start_drain(&drain_cmd("web", "web-0", 0));
        tracker.increment_connections("web-0");
        let token = tracker.terminate_token("web-0").unwrap();
        assert!(!token.is_cancelled(), "token fired before the deadline");

        tokio::time::sleep(Duration::from_millis(1)).await;
        let completed = tracker.check_completions().await;
        assert!(completed.is_empty());
        assert!(
            token.is_cancelled(),
            "terminate token did not fire at the deadline"
        );
    }

    #[tokio::test]
    async fn drain_within_window_is_not_terminating() {
        // A backend still inside its drain window is draining but not yet
        // terminating, so the proxy keeps counting racing requests rather than
        // rejecting them with 503.
        let (tx, _rx) = mpsc::channel(16);
        let mut tracker = DrainTracker::new(tx);

        tracker.start_drain(&drain_cmd("web", "web-0", 30));
        assert!(tracker.is_draining("web-0"));
        assert!(!tracker.is_terminating("web-0"));
    }

    #[tokio::test]
    async fn expired_drain_is_terminating_before_the_sweep() {
        // Once the deadline passes, the backend is "terminating" even before
        // the next `check_completions` sweep removes it — that is the window in
        // which a new request must get 503.
        let (tx, _rx) = mpsc::channel(16);
        let mut tracker = DrainTracker::new(tx);

        tracker.start_drain(&drain_cmd("web", "web-0", 0));
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert!(tracker.is_draining("web-0"));
        assert!(tracker.is_terminating("web-0"));
    }

    #[tokio::test]
    async fn websocket_drain_waits_for_release_after_timeout() {
        // Cancellation must not acknowledge a WebSocket that has not closed.
        let (tx, _rx) = mpsc::channel(16);
        let mut tracker = DrainTracker::new(tx);

        tracker.start_drain(&drain_cmd("web", "web-0", 0));
        tracker.increment_connections("web-0");
        tracker.increment_websocket("web-0");

        tokio::time::sleep(Duration::from_millis(1)).await;
        let completed = tracker.check_completions().await;
        assert!(completed.is_empty());
        tracker.decrement_connections("web-0");
        assert!(tracker.check_completions().await.is_empty());
        tracker.decrement_websocket("web-0");
        assert_eq!(tracker.check_completions().await, vec!["web-0"]);
    }

    /// #2712: closing a backend's WebSockets ends its spliced WebSockets
    /// at once, while its ordinary requests keep the rest of their drain.
    #[tokio::test]
    async fn closing_websockets_ends_only_the_websocket_captures() {
        let (tx, _rx) = mpsc::channel(16);
        let drains = SharedDrains::new(DrainTracker::new(tx));
        let ids = vec!["web-0".to_string()];
        let http = drains.capture_requests(&ids, false).await.unwrap();
        let websocket = drains.capture_requests(&ids, true).await.unwrap();
        drains.start_drain(&drain_cmd("web", "web-0", 30)).await;

        drains.close_websockets(&ids).await;

        assert!(websocket[0].is_cancelled(), "the WebSocket was left open");
        assert!(
            !http[0].is_cancelled(),
            "an ordinary request lost the rest of its drain"
        );
        assert!(!drains.is_terminating("web-0").await);
        // The WebSocket still has to release its count before the drain ends.
        assert!(drains.check_completions().await.is_empty());
        drains.decrement_connections("web-0").await;
        drains.decrement_websocket("web-0").await;
        drains.decrement_connections("web-0").await;
        assert_eq!(drains.check_completions().await, vec!["web-0"]);
    }

    /// The drain deadline still ends a WebSocket nobody closed early.
    #[tokio::test]
    async fn a_drain_deadline_still_ends_a_websocket_capture() {
        let (tx, _rx) = mpsc::channel(16);
        let drains = SharedDrains::new(DrainTracker::new(tx));
        let ids = vec!["web-0".to_string()];
        let websocket = drains.capture_requests(&ids, true).await.unwrap();
        drains.start_drain(&drain_cmd("web", "web-0", 0)).await;
        tokio::time::sleep(Duration::from_millis(1)).await;
        drains.check_completions().await;
        assert!(websocket[0].is_cancelled());
    }

    /// Closing the WebSockets of a backend nothing captured creates no entry.
    #[tokio::test]
    async fn closing_websockets_of_an_unknown_backend_tracks_nothing() {
        let (tx, _rx) = mpsc::channel(16);
        let drains = SharedDrains::new(DrainTracker::new(tx));
        drains.close_websockets(&["web-0".to_string()]).await;
        assert!(!drains.is_draining("web-0").await);
        assert!(drains.terminate_token("web-0").await.is_none());
    }
}
