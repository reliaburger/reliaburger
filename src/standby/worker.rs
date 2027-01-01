//! A node's side of its standbys (#2114), run once per placement pass.
//!
//! As a **standby**, the node pulls each cut that's due: it asks the home
//! to take one, receives every volume's `btrfs send` stream into the cut's
//! own directory, writes the cut's durable receipt, and reports it
//! to the leader, which records it. As a **home**, it serves those asks
//! from its API ([`crate::bun::api`]'s standby handlers). Both sides prune
//! what the leader's record no longer needs.
//!
//! A copy runs as a task of its own, so a large first send never holds up
//! the pass that deploys the node's apps. One copy per app at a time.

use std::collections::{BTreeMap, HashMap};
use std::io::{self, Read};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use tokio::task::JoinHandle;

use super::copy::{HeldCuts, HeldReceipt, HomeCuts, RECEIPT_SCHEMA, ReceivedVolume};
use super::node::{StandbyOrder, StandbyStanding};
use super::types::StandbyCut;
use crate::cluster::move_guard::VolumeLinks;
use crate::meat::types::AppId;

/// How long a copy that failed waits before the next try.
pub const RETRY_AFTER: Duration = Duration::from_secs(30);

/// How often each side prunes what the record no longer needs.
pub const PRUNE_EVERY: Duration = Duration::from_secs(60);

/// How long a node keeps cuts it no longer needs, counted from the first
/// prune that found them so: a home's cuts of an app it's no longer the
/// home of, and received cuts the leader has released. A leader that
/// briefly hands out a short list, or a reassignment that's undone,
/// shouldn't cost a full copy.
pub const ORPHAN_AFTER: Duration = Duration::from_secs(600);

/// Which side of a standby a node's cuts are on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Side {
    /// `.standby-cuts/`: snapshots the home took to send.
    Home,
    /// `.standby/`: copies the standby received.
    Held,
}

/// One app's cuts on one side, `(side, (namespace, name))`.
pub type SideApp = (Side, (String, String));

/// How long the home may take to answer an ask for a cut: a Btrfs snapshot
/// per volume.
const CUT_ANSWER: Duration = Duration::from_secs(60);

/// How long a volume's stream may go without a byte.
const STREAM_IDLE: Duration = Duration::from_secs(120);

/// The header a home sets on a `404` for a stream when what's missing is
/// the parent cut, not the cut: the one failure a full send can fix.
pub const MISSING_HEADER: &str = "x-reliaburger-missing";

/// Why one volume's copy failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReceiveFailure {
    /// The parent cut isn't held, on the home (its `404` says so) or here
    /// (`btrfs receive` found no parent): a full send fixes it.
    ParentMissing(String),
    /// Anything else: the copy fails and is tried again later.
    Other(String),
}

impl std::fmt::Display for ReceiveFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReceiveFailure::ParentMissing(why) | ReceiveFailure::Other(why) => f.write_str(why),
        }
    }
}

/// Whether `btrfs receive`'s error says the parent subvolume of an
/// incremental stream isn't here. A second line of defence: the worker
/// checks the parent is on disk before it asks for an increment, and runs
/// `btrfs receive` with `LC_ALL=C`, so the text is btrfs-progs' own; a
/// Btrfs test pins it to the installed btrfs-progs.
pub fn says_parent_missing(error: &str) -> bool {
    let error = error.to_ascii_lowercase();
    error.contains("cannot find parent subvolume") || error.contains("could not find parent")
}

/// What a node asks a home for: a new cut of `app` for this generation.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CutRequest {
    /// The app.
    pub app: AppId,
    /// The assignment's generation, as the standby was handed it.
    pub generation: u64,
}

/// What a home answers: the cut it took.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CutTaken {
    /// Its name.
    pub name: String,
    /// Its place in the generation's cuts.
    pub sequence: u64,
    /// When, on the home's clock.
    pub taken_at_unix_ms: u64,
    /// The replica's ownership epoch the home holds.
    pub epoch: u64,
    /// Each volume's identity on the home, by mount path.
    pub volume_ids: std::collections::BTreeMap<String, String>,
    /// The container user each volume had last been handed to, by mount
    /// path; a volume never handed over isn't listed.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub volume_owners: std::collections::BTreeMap<String, crate::grill::volume::VolumeOwner>,
}

/// What a standby reports to the leader: it holds `cut` whole.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CutReport {
    /// The reporting node.
    pub node: String,
    /// The app.
    pub app: AppId,
    /// The generation it received the cut for.
    pub generation: u64,
    /// The cut.
    pub cut: StandbyCut,
}

/// When this node asked for a cut, on its monotonic clock and its wall
/// clock.
#[derive(Debug, Clone, Copy)]
struct Asked {
    at: Instant,
    unix_ms: u64,
}

impl Asked {
    fn now() -> Self {
        Asked {
            at: Instant::now(),
            unix_ms: crate::mustard::stats::now_unix_ms(),
        }
    }
}

/// One app's asks, for one generation of its standby.
#[derive(Debug)]
struct AppAsks {
    generation: u64,
    /// The first ask no answer has come to since the last answer: the home
    /// may have taken a cut for it all the same.
    unanswered: Option<Asked>,
    /// The cut the home last answered with, and the first ask it can have
    /// taken it for.
    answered: Option<(String, Asked)>,
    /// When the last cut received whole had been first asked for.
    last_received: Option<Instant>,
}

/// When this node asked for each app's copies.
///
/// The next copy counts from when the last whole one was *asked for*, not
/// from when it arrived (#3385): the home takes the cut as it's asked, so
/// counting from the arrival would add every copy's sending time to the age
/// of the cut the next one replaces. A copy that failed counts from its
/// first try, because the home hands a retry the cut it already took.
#[derive(Debug, Default)]
struct CopySchedule {
    apps: HashMap<AppId, AppAsks>,
}

impl CopySchedule {
    /// A cut of `app` is asked for, for the first time or again.
    fn ask(&mut self, app: &AppId, generation: u64, asked: Asked) {
        self.apps
            .entry(app.clone())
            .or_insert_with(|| AppAsks {
                generation,
                unanswered: None,
                answered: None,
                last_received: None,
            })
            .unanswered
            .get_or_insert(asked);
    }

    /// The home answered with `cut`: the one it answered with before, or a
    /// newer one, which it took after that answer.
    fn answered(&mut self, app: &AppId, cut: &str) {
        let Some(asks) = self.apps.get_mut(app) else {
            return;
        };
        let asked = asks.unanswered.take();
        if asks.answered.as_ref().is_none_or(|(name, _)| name != cut) {
            asks.answered = asked.map(|asked| (cut.to_string(), asked));
        }
    }

    /// `cut` of `app` arrived whole. Returns when it was first asked for, on
    /// this node's wall clock, if this Bun knows.
    fn received(&mut self, app: &AppId, cut: &str) -> Option<u64> {
        let asks = self.apps.get_mut(app)?;
        let (_, asked) = asks.answered.take().filter(|(name, _)| name == cut)?;
        asks.last_received = Some(asked.at);
        Some(asked.unix_ms)
    }

    /// Forget every app that `node` is no longer the standby of, or is at
    /// another generation: its old asks say nothing of the next copy. An app
    /// whose copy is still arriving (`copying`) keeps them until it has, so
    /// an order missing from one poll can't lose that copy's first ask.
    fn keep(&mut self, node: &str, orders: &[StandbyOrder], copying: &dyn Fn(&AppId) -> bool) {
        self.apps.retain(|app, asks| {
            copying(app)
                || orders.iter().any(|order| {
                    &order.app == app && order.node.0 == node && order.generation == asks.generation
                })
        });
    }

    /// How long before `now` the last whole copy of `app` was asked for, or
    /// `None` when none arrived since this Bun started.
    fn since_asked(&self, app: &AppId, now: Instant) -> Option<Duration> {
        self.apps
            .get(app)?
            .last_received
            .map(|at| now.saturating_duration_since(at))
    }
}

/// When the standby says a cut was taken: the earlier of the home's stamp
/// and the standby's own clock when it first asked for that cut. The ask
/// comes before the cut, so this never makes a copy look fresher than it
/// is, however far ahead the home's clock runs (review of #3385). When the
/// home also leads, the leader's clock can't catch that: it's the same one.
/// `first_asked_unix_ms` is `None` when a restart of this Bun lost it.
pub fn reported_taken_ms(home_unix_ms: u64, first_asked_unix_ms: Option<u64>) -> u64 {
    first_asked_unix_ms.map_or(home_unix_ms, |asked| asked.min(home_unix_ms))
}

/// A copy that failed.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CopyFailed {
    /// The cut the home had answered with, if it had.
    cut: Option<String>,
    reason: String,
}

/// A node's standby work across passes.
#[derive(Debug, Default)]
pub struct StandbyWorker {
    copies: HashMap<AppId, JoinHandle<Result<HeldReceipt, CopyFailed>>>,
    /// Whole cuts this node holds that the leader hasn't recorded yet.
    unreported: HashMap<AppId, (u64, StandbyCut)>,
    retry_at: HashMap<AppId, Instant>,
    pruned_at: Option<Instant>,
    volumes_dir: Option<PathBuf>,
    /// When each app's copies were asked for: what schedules the next one.
    schedule: CopySchedule,
    /// Whether this node may hold cuts to prune: it has taken part in a
    /// standby since it started, or held cuts when it started.
    had_orders: bool,
    /// Whether this node has looked for cuts it held when it started.
    looked_on_disk: bool,
    /// When each app's cuts on each side were first found unneeded.
    orphaned_since: HashMap<SideApp, Instant>,
    /// Why each app's received cuts aren't being pruned, as last logged, so
    /// the same cause isn't logged again every [`PRUNE_EVERY`].
    prune_held_back: BTreeMap<AppId, String>,
}

/// The cut a receipt names, as the leader records it.
pub fn cut_of(receipt: &HeldReceipt) -> StandbyCut {
    StandbyCut {
        name: receipt.name.clone(),
        sequence: receipt.sequence,
        taken_at_unix_ms: receipt.taken_at_unix_ms,
        recorded_at_unix_ms: 0,
        epoch: receipt.epoch,
        bytes: receipt.bytes(),
        volume_ids: receipt
            .volumes
            .iter()
            .map(|volume| (volume.volume.clone(), volume.identity.clone()))
            .collect(),
    }
}

/// Which orders need a copy started now: this node is their standby, none
/// runs, no failure is waiting out its retry, no whole cut waits to be
/// recorded, and one is due.
pub fn due_copies<'a>(
    node: &str,
    orders: &'a [StandbyOrder],
    running: &dyn Fn(&AppId) -> bool,
    waiting: &dyn Fn(&AppId) -> bool,
    since_last_asked: &dyn Fn(&AppId) -> Option<Duration>,
) -> Vec<&'a StandbyOrder> {
    orders
        .iter()
        .filter(|order| order.node.0 == node && !order.held_back)
        .filter(|order| !running(&order.app) && !waiting(&order.app))
        .filter(|order| order.due(since_last_asked(&order.app)))
        .collect()
}

impl StandbyWorker {
    async fn volumes_dir(&mut self, links: &VolumeLinks<'_>) -> Option<PathBuf> {
        if self.volumes_dir.is_none() {
            let (response, answer) = tokio::sync::oneshot::channel();
            let asked = links
                .cmd_tx
                .send(crate::bun::agent::AgentCommand::VolumesDir { response })
                .await;
            if asked.is_ok() {
                self.volumes_dir = tokio::time::timeout(Duration::from_secs(5), answer)
                    .await
                    .ok()
                    .and_then(Result::ok);
            }
        }
        self.volumes_dir.clone()
    }

    /// One pass: record the orders for the API, reap finished copies,
    /// report whole cuts, start the copies that are due, and prune.
    pub async fn pass(
        &mut self,
        links: &VolumeLinks<'_>,
        orders: &[StandbyOrder],
        standing: &StandbyStanding,
        leader_url: &str,
        io_timeout: Duration,
    ) {
        super::node::record(links.node_name, orders);
        super::gauge::record(links.node_name, &standing.homes);
        self.had_orders |= !orders.is_empty();
        // A node that restarted after its last order went still holds what
        // it received or took before, and must sweep it (#3368).
        if !self.had_orders && !self.looked_on_disk {
            let volumes_dir = self.volumes_dir(links).await;
            self.look_on_disk(volumes_dir).await;
        }
        // A node that has taken part in no standby since it started, and
        // started with no cuts, has nothing to do.
        if !self.had_orders {
            return;
        }
        let Some(volumes_dir) = self.volumes_dir(links).await else {
            return;
        };
        self.reap().await;
        self.schedule.keep(links.node_name, orders, &|app| {
            self.copies.contains_key(app)
        });
        self.report(links, orders, leader_url, io_timeout).await;
        self.start_due(links, orders, &volumes_dir);
        if self.pruned_at.is_none_or(|at| at.elapsed() >= PRUNE_EVERY) {
            self.pruned_at = Some(Instant::now());
            let copying = self.copies.keys().cloned().collect();
            prune(
                links.node_name,
                orders,
                &volumes_dir,
                copying,
                &mut self.prune_held_back,
            )
            .await;
            self.prune_orphans(
                links.node_name,
                orders,
                standing,
                &volumes_dir,
                Instant::now(),
            )
            .await;
        }
    }

    /// Look once in `volumes_dir` for cuts this node held when it started:
    /// a former standby or home that restarted after its last order went
    /// (a power cut, say) gets no order to wake it, yet its cuts still need
    /// the sweep (#3368). With no directory yet (the agent didn't answer),
    /// the next pass looks again.
    async fn look_on_disk(&mut self, volumes_dir: Option<PathBuf>) {
        let Some(dir) = volumes_dir else {
            return;
        };
        self.looked_on_disk = true;
        let found = tokio::task::spawn_blocking(move || {
            let home = HomeCuts::new(&dir).apps();
            let held = HeldCuts::new(&dir).apps();
            [home, held].into_iter().any(|apps| match apps {
                Ok(apps) => !apps.is_empty(),
                Err(error) => error.kind() != io::ErrorKind::NotFound,
            })
        })
        .await
        .unwrap_or(true);
        self.had_orders |= found;
    }

    /// Delete the cuts this node no longer needs: a home's of an app it
    /// isn't the home of any more, and received ones the leader has
    /// released ([`keeps`]), each once unneeded for [`ORPHAN_AFTER`].
    async fn prune_orphans(
        &mut self,
        node: &str,
        orders: &[StandbyOrder],
        standing: &StandbyStanding,
        volumes_dir: &std::path::Path,
        now: Instant,
    ) {
        let dir = volumes_dir.to_path_buf();
        let listed = tokio::task::spawn_blocking(move || {
            (HomeCuts::new(&dir).apps(), HeldCuts::new(&dir).apps())
        })
        .await;
        let (home, held) = match listed {
            Ok(lists) => lists,
            Err(error) => {
                crate::diag!("standby: listing the cuts here stopped: {error}");
                return;
            }
        };
        let mut found: Vec<SideApp> = Vec::new();
        for (side, apps) in [(Side::Home, home), (Side::Held, held)] {
            match apps {
                Ok(apps) => found.extend(apps.into_iter().map(|app| (side, app))),
                Err(error) => {
                    crate::diag!("standby: listing the {side:?} cuts here failed: {error}")
                }
            }
        }
        let due = orphans_due(
            &found,
            |side, app| keeps(side, node, app, orders, standing),
            &mut self.orphaned_since,
            now,
        );
        if due.is_empty() {
            return;
        }
        let dir = volumes_dir.to_path_buf();
        let forgotten = tokio::task::spawn_blocking(move || {
            due.into_iter()
                .map(|(side, (namespace, app))| {
                    let result = match side {
                        Side::Home => HomeCuts::new(&dir).forget(&namespace, &app),
                        Side::Held => HeldCuts::new(&dir).forget(&namespace, &app),
                    };
                    (side, namespace, app, result)
                })
                .collect::<Vec<_>>()
        })
        .await
        .unwrap_or_default();
        for (side, namespace, app, result) in forgotten {
            match (side, result) {
                (Side::Home, Ok(())) => crate::diag!(
                    "standby: removed the cuts taken here of {namespace}/{app}: this node hasn't \
                     been its home for {}s",
                    ORPHAN_AFTER.as_secs()
                ),
                (Side::Held, Ok(())) => crate::diag!(
                    "standby: removed the copies received here of {namespace}/{app}: the leader \
                     released them {}s ago (another node holds a whole copy, or the app or its \
                     [standby] is gone)",
                    ORPHAN_AFTER.as_secs()
                ),
                (_, Err(error)) => {
                    crate::diag!("standby: removing {namespace}/{app}'s cuts failed: {error}")
                }
            }
        }
    }

    async fn reap(&mut self) {
        let done: Vec<AppId> = self
            .copies
            .iter()
            .filter(|(_, task)| task.is_finished())
            .map(|(app, _)| app.clone())
            .collect();
        for app in done {
            let Some(task) = self.copies.remove(&app) else {
                continue;
            };
            match task.await {
                Ok(Ok(receipt)) => {
                    crate::diag!(
                        "standby: {app}'s cut {} is here, checked and durable ({} bytes)",
                        receipt.name,
                        receipt.bytes()
                    );
                    self.schedule.answered(&app, &receipt.name);
                    let asked = self.schedule.received(&app, &receipt.name);
                    // Only in the report: the receipt keeps the home's own
                    // stamp, as the home recorded it.
                    let mut cut = cut_of(&receipt);
                    cut.taken_at_unix_ms = reported_taken_ms(cut.taken_at_unix_ms, asked);
                    self.unreported.insert(app, (receipt.generation, cut));
                }
                Ok(Err(CopyFailed { cut, reason })) => {
                    if let Some(cut) = cut {
                        self.schedule.answered(&app, &cut);
                    }
                    crate::diag!("standby: copying {app}'s cut failed: {reason}; trying again");
                    self.retry_at.insert(app, Instant::now() + RETRY_AFTER);
                }
                Err(error) => {
                    crate::diag!("standby: copying {app}'s cut stopped: {error}; trying again");
                    self.retry_at.insert(app, Instant::now() + RETRY_AFTER);
                }
            }
        }
    }

    async fn report(
        &mut self,
        links: &VolumeLinks<'_>,
        orders: &[StandbyOrder],
        leader_url: &str,
        io_timeout: Duration,
    ) {
        // Keep only what the leader hasn't recorded, for an order this node
        // still holds at the same generation.
        self.unreported.retain(|app, (generation, cut)| {
            orders.iter().any(|order| {
                &order.app == app
                    && order.node.0 == links.node_name
                    && !order.held_back
                    && order.generation == *generation
                    && order
                        .last_cut
                        .as_ref()
                        .is_none_or(|last| last.sequence < cut.sequence)
            })
        });
        for (app, (generation, cut)) in &self.unreported {
            let body = CutReport {
                node: links.node_name.to_string(),
                app: app.clone(),
                generation: *generation,
                cut: cut.clone(),
            };
            let mut request = links
                .cluster_http
                .client()
                .post(format!("{leader_url}/v1/standby/report"))
                .json(&body);
            if let Some(token) = links.service_token {
                request = request.bearer_auth(token);
            }
            match tokio::time::timeout(io_timeout, request.send()).await {
                Ok(Ok(response)) if response.status().is_success() => {}
                Ok(Ok(response)) => crate::diag!(
                    "standby: the leader refused {app}'s cut {}: {}",
                    cut.name,
                    response.status()
                ),
                _ => crate::diag!(
                    "standby: could not report {app}'s cut {} to the leader",
                    cut.name
                ),
            }
        }
    }

    fn start_due(
        &mut self,
        links: &VolumeLinks<'_>,
        orders: &[StandbyOrder],
        volumes_dir: &std::path::Path,
    ) {
        let now = Instant::now();
        self.retry_at.retain(|_, at| *at > now);
        let due: Vec<StandbyOrder> = due_copies(
            links.node_name,
            orders,
            &|app| self.copies.contains_key(app),
            &|app| self.retry_at.contains_key(app) || self.unreported.contains_key(app),
            &|app| self.schedule.since_asked(app, now),
        )
        .into_iter()
        .cloned()
        .collect();
        for order in due {
            // Copy the home's address out of the directory in one statement.
            let address = links
                .directory
                .borrow()
                .endpoints
                .get(&order.home)
                .map(|endpoints| endpoints.api_address);
            let Some(address) = address else {
                crate::diag!(
                    "standby: {} has no known API address yet; {}'s copy waits",
                    order.home,
                    order.app
                );
                continue;
            };
            let base = links.cluster_http.url(&address.to_string(), "");
            // Bound to the home: a volume copy is only taken from the node
            // the leader named, whatever else the cluster CA signed.
            let client = match links.cluster_http.client_bound_to(&order.home.0) {
                Ok(client) => client,
                Err(error) => {
                    crate::diag!(
                        "standby: no client bound to {} for {}'s copy: {error}",
                        order.home,
                        order.app
                    );
                    continue;
                }
            };
            let token = links.service_token.clone();
            let volumes_dir = volumes_dir.to_path_buf();
            let (app, generation) = (order.app.clone(), order.generation);
            self.schedule.ask(&app, generation, Asked::now());
            let task =
                tokio::spawn(
                    async move { copy_cut(client, token, base, volumes_dir, order).await },
                );
            self.copies.insert(app, task);
        }
    }
}

/// What one [`prune_now`] found.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct PruneReport {
    /// Each prune that failed, as `app: error`.
    pub(crate) failures: Vec<String>,
    /// Each app whose received cuts this pass looked at: `None` when it
    /// pruned them, or why it deleted nothing
    /// ([`super::copy::Pruned::unjudged`]).
    pub(crate) received: BTreeMap<AppId, Option<String>>,
}

/// Prune each side's cuts to what the record needs: the blocking half of
/// [`prune`]. A standby never prunes an app it's copying: its cut in flight
/// has no receipt yet, and to the prune that looks like a leftover.
pub(crate) fn prune_now(
    node: &str,
    orders: &[StandbyOrder],
    volumes_dir: &std::path::Path,
    copying: &std::collections::BTreeSet<AppId>,
) -> PruneReport {
    let home = HomeCuts::new(volumes_dir);
    let held = HeldCuts::new(volumes_dir);
    let mut report = PruneReport::default();
    for order in orders {
        let (namespace, app) = (&order.app.namespace, &order.app.name);
        let recorded = order.last_cut.as_ref().map(|cut| cut.name.as_str());
        let result = if order.home.0 == node {
            home.prune(namespace, app, &order.volumes, recorded)
                .map(|_| ())
        } else if order.node.0 == node && !copying.contains(&order.app) {
            held.prune(
                namespace,
                app,
                &order.volumes,
                recorded,
                order.generation,
                order.keep_cut.as_deref(),
            )
            .map(|pruned| {
                let cause = (!pruned.unjudged.is_empty()).then(|| pruned.unjudged.join("; "));
                report.received.insert(order.app.clone(), cause);
            })
        } else {
            continue;
        };
        if let Err(error) = result {
            report.failures.push(format!("{}: {error}", order.app));
        }
    }
    report
}

/// What to log about received cuts that aren't being pruned: a line when an
/// app's cause first appears or changes, and one when it clears. `said` is
/// what was last logged. An app this pass didn't look at (it's being
/// copied, or its prune failed) keeps what was said of it.
pub(crate) fn held_back_lines(
    said: &mut BTreeMap<AppId, String>,
    received: BTreeMap<AppId, Option<String>>,
) -> Vec<String> {
    let mut lines = Vec::new();
    for (app, cause) in received {
        match cause {
            Some(cause) if said.get(&app) != Some(&cause) => {
                lines.push(format!(
                    "standby: not pruning {app}'s received cuts, and deleting none of them, \
                     until this can be read: {cause}"
                ));
                said.insert(app, cause);
            }
            Some(_) => {}
            None => {
                if said.remove(&app).is_some() {
                    lines.push(format!("standby: pruning {app}'s received cuts again"));
                }
            }
        }
    }
    lines
}

/// Whether `node` must keep its `side` cuts of `app` (review of #3288). A
/// home keeps the cuts it took while it's the app's home. A node keeps
/// the copies it received while it's the app's standby, and also while
/// the leader lists the app as unsettled: no node holds a recorded whole
/// cut of its current generation (it's being re-seeded elsewhere, or its
/// standby is lost), so these may be the only copy there is. Being in no
/// order is never enough: only the leader's word releases a copy.
pub fn keeps(
    side: Side,
    node: &str,
    (namespace, app): &(String, String),
    orders: &[StandbyOrder],
    standing: &StandbyStanding,
) -> bool {
    let named = |id: &AppId| &id.namespace == namespace && &id.name == app;
    match side {
        // The old home of a failover keeps the cuts it took while its first
        // copy as the standby still goes against one of them, the base
        // (#2114): without it, it would take a full send.
        Side::Home => orders.iter().any(|order| {
            named(&order.app)
                && (order.home.0 == node
                    || (order.node.0 == node && order.base.is_some() && order.last_cut.is_none()))
        }),
        Side::Held => {
            orders
                .iter()
                .any(|order| named(&order.app) && order.node.0 == node)
                || standing.unsettled.iter().any(named)
        }
    }
}

/// The cuts in `found` that `keep` hasn't wanted for [`ORPHAN_AFTER`];
/// `since` keeps when each was first found unwanted, and forgets the ones
/// wanted again.
pub fn orphans_due(
    found: &[SideApp],
    keep: impl Fn(Side, &(String, String)) -> bool,
    since: &mut HashMap<SideApp, Instant>,
    now: Instant,
) -> Vec<SideApp> {
    let named = |(side, app): &SideApp| keep(*side, app);
    since.retain(|app, _| found.contains(app) && !named(app));
    let mut due = Vec::new();
    for app in found.iter().filter(|app| !named(app)) {
        let first = *since.entry(app.clone()).or_insert(now);
        if now.saturating_duration_since(first) >= ORPHAN_AFTER {
            due.push(app.clone());
        }
    }
    for app in &due {
        since.remove(app);
    }
    due
}

/// Prune each side's cuts to what the record needs, off the runtime.
async fn prune(
    node: &str,
    orders: &[StandbyOrder],
    volumes_dir: &std::path::Path,
    copying: std::collections::BTreeSet<AppId>,
    held_back: &mut BTreeMap<AppId, String>,
) {
    let node = node.to_string();
    let orders = orders.to_vec();
    let volumes_dir = volumes_dir.to_path_buf();
    // An app this node no longer stands by for has nothing held back.
    held_back.retain(|app, _| orders.iter().any(|order| &order.app == app));
    let pruned =
        tokio::task::spawn_blocking(move || prune_now(&node, &orders, &volumes_dir, &copying))
            .await;
    match pruned {
        Ok(report) => {
            for failure in report.failures {
                crate::diag!("standby: pruning {failure}");
            }
            for line in held_back_lines(held_back, report.received) {
                crate::diag!("{line}");
            }
        }
        Err(error) => crate::diag!("standby: pruning stopped: {error}"),
    }
}

/// Bytes from an async body, for a blocking reader on another thread.
struct ChannelReader {
    chunks: std::sync::mpsc::Receiver<io::Result<Vec<u8>>>,
    current: Vec<u8>,
    /// How far into `current` the reader is.
    offset: usize,
}

impl Read for ChannelReader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        while self.offset == self.current.len() {
            match self.chunks.recv() {
                Ok(Ok(chunk)) => {
                    self.current = chunk;
                    self.offset = 0;
                }
                Ok(Err(error)) => return Err(error),
                // The sender is gone: the body ended.
                Err(_) => return Ok(0),
            }
        }
        let left = &self.current[self.offset..];
        let read = buffer.len().min(left.len());
        buffer[..read].copy_from_slice(&left[..read]);
        self.offset += read;
        Ok(read)
    }
}

/// Take one cut from the home and receive it here, ending with its durable
/// receipt.
pub(crate) async fn copy_cut(
    client: reqwest::Client,
    token: Option<String>,
    base: String,
    volumes_dir: PathBuf,
    order: StandbyOrder,
) -> Result<HeldReceipt, CopyFailed> {
    let authed = |request: reqwest::RequestBuilder| match &token {
        Some(token) => request.bearer_auth(token),
        None => request,
    };
    let taken = ask_for_cut(&client, &authed, &base, &volumes_dir, &order)
        .await
        .map_err(|reason| CopyFailed { cut: None, reason })?;
    let cut = taken.name.clone();
    receive_cut(&client, &authed, &base, &volumes_dir, &order, taken)
        .await
        .map_err(|reason| CopyFailed {
            cut: Some(cut),
            reason,
        })
}

/// Ask the home for a cut: a new one, or the one this node failed to
/// receive.
async fn ask_for_cut(
    client: &reqwest::Client,
    authed: &impl Fn(reqwest::RequestBuilder) -> reqwest::RequestBuilder,
    base: &str,
    volumes_dir: &std::path::Path,
    order: &StandbyOrder,
) -> Result<CutTaken, String> {
    // A standby that would fill its disk receives nothing; it tries again
    // after the usual wait.
    let floor_dir = volumes_dir.to_path_buf();
    if let Some(full) =
        tokio::task::spawn_blocking(move || super::copy::floor_refusal_at(&floor_dir))
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())?
    {
        return Err(format!("not copying: {full}"));
    }
    let asked = authed(
        client
            .post(format!("{base}/v1/standby/cut"))
            .json(&CutRequest {
                app: order.app.clone(),
                generation: order.generation,
            }),
    )
    .send();
    let taken: CutTaken = tokio::time::timeout(CUT_ANSWER, asked)
        .await
        .map_err(|_| {
            format!(
                "{} didn't take a cut within {}s",
                order.home,
                CUT_ANSWER.as_secs()
            )
        })?
        .and_then(reqwest::Response::error_for_status)
        .map_err(|error| format!("asking {} for a cut: {error}", order.home))?
        .json()
        .await
        .map_err(|error| format!("reading {}'s cut: {error}", order.home))?;
    if super::copy::parse_cut_name(&taken.name) != Some((order.generation, taken.sequence)) {
        return Err(format!("{} answered with cut {:?}", order.home, taken.name));
    }
    Ok(taken)
}

/// Receive every volume of `taken` and write its receipt.
async fn receive_cut(
    client: &reqwest::Client,
    authed: &impl Fn(reqwest::RequestBuilder) -> reqwest::RequestBuilder,
    base: &str,
    volumes_dir: &std::path::Path,
    order: &StandbyOrder,
    taken: CutTaken,
) -> Result<HeldReceipt, String> {
    let (namespace, app) = (order.app.namespace.clone(), order.app.name.clone());
    // The parent both sides hold: the cut the leader recorded, if this node
    // still holds it whole; or, before the first of this generation, the
    // base a failover left, if this node (the old home) still holds the cut
    // it took itself.
    let parent = {
        let (namespace, app, order) = (namespace.clone(), app.clone(), order.clone());
        let volumes_dir = volumes_dir.to_path_buf();
        tokio::task::spawn_blocking(move || parent_held(&volumes_dir, &namespace, &app, &order))
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())?
    };
    let mut volumes = Vec::new();
    for volume in &order.volumes {
        // The council compares it with the copy's last whole cut: without
        // it, a volume recreated in place couldn't be told apart.
        let Some(identity) = taken.volume_ids.get(volume).cloned() else {
            return Err(format!(
                "{} answered cut {} without {volume}'s identity",
                order.home, taken.name
            ));
        };
        let received = receive_volume(
            client,
            authed,
            base,
            volumes_dir,
            order,
            volume,
            &taken.name,
            parent.as_deref(),
        )
        .await;
        // Only a missing parent, on either side, is worth a full send:
        // anything else fails the copy and it's tried again later.
        let (checked, sent_against) = match (received, parent.as_deref()) {
            (Ok(checked), parent) => (checked, parent.map(str::to_string)),
            (Err(ReceiveFailure::ParentMissing(error)), Some(_)) => {
                crate::diag!(
                    "standby: {}'s incremental send of {volume} failed ({error}); sending it whole",
                    order.app
                );
                let checked = receive_volume(
                    client,
                    authed,
                    base,
                    volumes_dir,
                    order,
                    volume,
                    &taken.name,
                    None,
                )
                .await
                .map_err(|error| error.to_string())?;
                (checked, None)
            }
            (Err(error), _) => return Err(error.to_string()),
        };
        volumes.push(ReceivedVolume {
            volume: volume.clone(),
            sha256: hex::encode(checked.digest),
            bytes: checked.bytes,
            parent: sent_against,
            identity,
            owner: taken.volume_owners.get(volume).copied(),
        });
    }
    let receipt = HeldReceipt {
        schema: RECEIPT_SCHEMA,
        name: taken.name.clone(),
        generation: order.generation,
        sequence: taken.sequence,
        taken_at_unix_ms: taken.taken_at_unix_ms,
        epoch: taken.epoch,
        home: order.home.0.clone(),
        volumes,
    };
    let held = HeldCuts::new(volumes_dir);
    let written = receipt.clone();
    tokio::task::spawn_blocking(move || held.write_receipt(&namespace, &app, &written))
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())?;
    Ok(receipt)
}

/// The cut an incremental send to this node, the standby of `order`, may
/// go against: the recorded cut, received here whole, or (before any is
/// recorded) the failover's base, which this node took as the home and
/// still holds in every volume. `None`: a full send.
pub(crate) fn parent_held(
    volumes_dir: &std::path::Path,
    namespace: &str,
    app: &str,
    order: &StandbyOrder,
) -> Result<Option<String>, super::copy::CopyError> {
    if let Some(last) = &order.last_cut {
        // Every volume of it on disk, checked here, not left to `btrfs
        // receive` to report, so a missing local parent never hangs on the
        // wording of its error.
        let held = HeldCuts::new(volumes_dir);
        let whole = held.whole(namespace, app)?;
        let here = whole.iter().any(|receipt| receipt.name == last.name)
            && order.volumes.iter().all(|volume| {
                held.path(namespace, app, volume, &last.name)
                    .is_ok_and(|path| path.is_dir())
            });
        return Ok(here.then(|| last.name.clone()));
    }
    let Some(base) = &order.base else {
        return Ok(None);
    };
    // The same standby kept through a cancelled move received the base
    // itself; after a failover, the old home took it as the home.
    let held = HeldCuts::new(volumes_dir);
    let received = held
        .whole(namespace, app)?
        .iter()
        .any(|receipt| receipt.name == base.name)
        && order.volumes.iter().all(|volume| {
            held.path(namespace, app, volume, &base.name)
                .is_ok_and(|path| path.is_dir())
        });
    if received {
        return Ok(Some(base.name.clone()));
    }
    let home = HomeCuts::new(volumes_dir);
    let held_everywhere = order.volumes.iter().all(|volume| {
        home.path(namespace, app, volume, &base.name)
            .is_ok_and(|path| path.is_dir())
    });
    Ok(held_everywhere.then(|| base.name.clone()))
}

/// Stream one volume's copy in cut `name` from the home into this node.
#[allow(clippy::too_many_arguments)]
async fn receive_volume(
    client: &reqwest::Client,
    authed: &impl Fn(reqwest::RequestBuilder) -> reqwest::RequestBuilder,
    base: &str,
    volumes_dir: &std::path::Path,
    order: &StandbyOrder,
    volume: &str,
    name: &str,
    parent: Option<&str>,
) -> Result<super::frame::Checked, ReceiveFailure> {
    let other = ReceiveFailure::Other;
    let (namespace, app) = (&order.app.namespace, &order.app.name);
    let mut query = vec![
        ("namespace", namespace.clone()),
        ("app", app.clone()),
        ("cut", name.to_string()),
        ("volume", volume.to_string()),
    ];
    if let Some(parent) = parent {
        query.push(("parent", parent.to_string()));
    }
    let request = authed(
        client
            .get(format!("{base}/v1/standby/stream"))
            .query(&query),
    );
    let response = tokio::time::timeout(STREAM_IDLE, request.send())
        .await
        .map_err(|_| other(format!("{} didn't start sending {volume}", order.home)))?
        .map_err(|error| other(format!("asking {} for {volume}: {error}", order.home)))?;
    if response.status() == reqwest::StatusCode::NOT_FOUND
        && response
            .headers()
            .get(MISSING_HEADER)
            .is_some_and(|value| value == "parent")
    {
        return Err(ReceiveFailure::ParentMissing(format!(
            "{} no longer holds the parent cut of {volume}",
            order.home
        )));
    }
    let response = response
        .error_for_status()
        .map_err(|error| other(format!("asking {} for {volume}: {error}", order.home)))?;
    let (sender, chunks) = std::sync::mpsc::sync_channel::<io::Result<Vec<u8>>>(16);
    let held = HeldCuts::new(volumes_dir);
    let (namespace, app, volume_owned, name_owned) = (
        namespace.clone(),
        app.clone(),
        volume.to_string(),
        name.to_string(),
    );
    let receiving = tokio::task::spawn_blocking(move || {
        held.receive(
            &namespace,
            &app,
            &volume_owned,
            &name_owned,
            ChannelReader {
                chunks,
                current: Vec::new(),
                offset: 0,
            },
        )
    });
    let mut body = response.bytes_stream();
    loop {
        let next = tokio::time::timeout(STREAM_IDLE, body.next()).await;
        let chunk = match next {
            Ok(Some(Ok(chunk))) => Ok(chunk.to_vec()),
            Ok(Some(Err(error))) => Err(io::Error::other(error)),
            Ok(None) => break,
            Err(_) => Err(io::Error::other(format!(
                "nothing arrived for {}s",
                STREAM_IDLE.as_secs()
            ))),
        };
        let failed = chunk.is_err();
        // The receiver hangs up when the receive fails; its error says why.
        let sent = {
            let sender = sender.clone();
            tokio::task::spawn_blocking(move || sender.send(chunk).is_ok())
                .await
                .unwrap_or(false)
        };
        if failed || !sent {
            break;
        }
    }
    drop(sender);
    match receiving.await.map_err(|error| other(error.to_string()))? {
        Ok(checked) => Ok(checked),
        Err(error) => {
            let error = format!("receiving {volume}: {error}");
            Err(if says_parent_missing(&error) {
                ReceiveFailure::ParentMissing(error)
            } else {
                ReceiveFailure::Other(error)
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meat::NodeId;

    fn order(node: &str, home: &str, last: Option<u64>) -> StandbyOrder {
        StandbyOrder {
            app: AppId::new("db", "default"),
            home: NodeId::new(home),
            node: NodeId::new(node),
            generation: 1,
            interval_ms: 1_000,
            max_loss_ms: 2_000,
            epoch: 0,
            volumes: vec!["/data".into()],
            last_cut: last.map(|taken| StandbyCut {
                name: format!("g1-{taken}"),
                sequence: taken,
                recorded_at_unix_ms: taken,
                taken_at_unix_ms: taken,
                epoch: 0,
                bytes: 1,
                volume_ids: Default::default(),
            }),
            base: None,
            keep_cut: None,
            held_back: false,
        }
    }

    fn asked(start: Instant, secs: u64) -> Asked {
        Asked {
            at: start + Duration::from_secs(secs),
            unix_ms: 1_000_000 + secs * 1000,
        }
    }

    /// #3385: the copies start an interval apart, however long each takes to
    /// send, so a copy's age never counts a sending time twice. A failed
    /// try counts from the first, since the home hands the retry the same
    /// cut.
    #[test]
    fn the_next_copy_counts_from_when_the_last_was_asked_for() {
        let app = AppId::new("db", "default");
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        let mut schedule = CopySchedule::default();
        assert_eq!(schedule.since_asked(&app, at(0)), None);
        schedule.ask(&app, 1, asked(start, 0));
        assert_eq!(schedule.since_asked(&app, at(5)), None);
        schedule.answered(&app, "g1-1");
        assert_eq!(schedule.received(&app, "g1-1"), Some(1_000_000));
        assert_eq!(
            schedule.since_asked(&app, at(90)),
            Some(Duration::from_secs(90))
        );
        schedule.ask(&app, 1, asked(start, 90));
        // The first try's send failed; the second arrives.
        schedule.answered(&app, "g1-2");
        schedule.ask(&app, 1, asked(start, 120));
        schedule.answered(&app, "g1-2");
        assert_eq!(schedule.received(&app, "g1-2"), Some(1_090_000));
        assert_eq!(
            schedule.since_asked(&app, at(180)),
            Some(Duration::from_secs(90))
        );
    }

    /// Review of #3385: a home that took a newer cut, because the one it
    /// answered with grew too old to hand out again, took it after that
    /// answer. So the newer cut counts from the first ask since, not from
    /// the old cut's. An ask nobody answered may still have been the one it
    /// was taken for.
    #[test]
    fn a_newer_cut_counts_from_the_first_ask_since_the_older_ones_answer() {
        let app = AppId::new("db", "default");
        let start = Instant::now();
        let mut schedule = CopySchedule::default();
        schedule.ask(&app, 1, asked(start, 0));
        schedule.answered(&app, "g1-1");
        schedule.ask(&app, 1, asked(start, 200));
        schedule.ask(&app, 1, asked(start, 230));
        schedule.answered(&app, "g1-2");
        assert_eq!(schedule.received(&app, "g1-2"), Some(1_200_000));
    }

    /// Review of #3385: once the order goes, or its generation changes, the
    /// old asks say nothing of the next copy.
    #[test]
    fn the_asks_go_with_the_order() {
        let app = AppId::new("db", "default");
        let start = Instant::now();
        let current = order("b", "a", None);
        let mut next = current.clone();
        next.generation = 2;
        for orders in [vec![], vec![next], vec![order("a", "b", None)]] {
            let mut schedule = CopySchedule::default();
            schedule.ask(&app, 1, asked(start, 0));
            schedule.keep("b", std::slice::from_ref(&current), &|_| false);
            assert!(schedule.apps.contains_key(&app));
            schedule.keep("b", &orders, &|_| false);
            schedule.ask(&app, 2, asked(start, 500));
            schedule.answered(&app, "g2-1");
            assert_eq!(schedule.received(&app, "g2-1"), Some(1_500_000));
        }
    }

    /// Review of #3385: a home whose clock is ten minutes ahead stamps its
    /// cut ten minutes late. The standby reports the time it first asked
    /// instead, and keeps the home's stamp in its own receipt. A home whose
    /// clock is behind, or a Bun that lost its first ask, leaves the stamp.
    #[tokio::test]
    async fn a_cut_is_reported_no_later_than_it_was_first_asked_for() {
        let app = AppId::new("db", "default");
        let now = Asked::now();
        let ahead = now.unix_ms + 600_000;
        let behind = now.unix_ms - 600_000;
        for (stamp, first_ask, reported) in [
            (ahead, Some(now), now.unix_ms),
            (behind, Some(now), behind),
            (ahead, None, ahead),
        ] {
            let mut worker = StandbyWorker::default();
            if let Some(first_ask) = first_ask {
                worker.schedule.ask(&app, 1, first_ask);
            }
            let receipt = HeldReceipt {
                schema: RECEIPT_SCHEMA,
                name: "g1-1".into(),
                generation: 1,
                sequence: 1,
                taken_at_unix_ms: stamp,
                epoch: 0,
                home: "a".into(),
                volumes: Vec::new(),
            };
            let copy = tokio::spawn(async move { Ok(receipt) });
            while !copy.is_finished() {
                tokio::task::yield_now().await;
            }
            worker.copies.insert(app.clone(), copy);
            worker.reap().await;
            assert_eq!(worker.unreported[&app].1.taken_at_unix_ms, reported);
        }
    }

    /// Follow-up to #3288: a held-back order copies nothing, however due.
    #[test]
    fn a_held_back_order_copies_nothing() {
        let mut held = order("b", "a", None);
        held.held_back = true;
        let none = |_: &AppId| false;
        let never = |_: &AppId| None;
        assert!(due_copies("b", std::slice::from_ref(&held), &none, &none, &never).is_empty());
        held.held_back = false;
        assert_eq!(due_copies("b", &[held], &none, &none, &never).len(), 1);
    }

    #[test]
    fn only_the_standby_copies_and_only_when_due_and_idle() {
        let orders = vec![order("b", "a", Some(5_000))];
        let none = |_: &AppId| false;
        let all = |_: &AppId| true;
        let ago = |millis: u64| move |_: &AppId| Some(Duration::from_millis(millis));
        assert!(due_copies("a", &orders, &none, &none, &ago(10_000)).is_empty());
        assert!(due_copies("b", &orders, &none, &none, &ago(500)).is_empty());
        assert_eq!(due_copies("b", &orders, &none, &none, &ago(1_000)).len(), 1);
        assert!(due_copies("b", &orders, &all, &none, &ago(1_000)).is_empty());
        assert!(due_copies("b", &orders, &none, &all, &ago(1_000)).is_empty());
        let seeding = vec![order("b", "a", None)];
        assert_eq!(due_copies("b", &seeding, &none, &none, &ago(0)).len(), 1);
    }

    /// Review of #3268: a prune that runs while a cut is being received
    /// leaves it alone. Without a receipt yet it would look like a
    /// leftover, and any copy longer than a minute would never finish.
    #[test]
    fn a_prune_during_a_receive_keeps_the_cut_in_flight() {
        let root = tempfile::tempdir().unwrap();
        let held = HeldCuts::new(root.path());
        let in_flight = held.path("default", "db", "/data", "g1-2").unwrap();
        std::fs::create_dir_all(&in_flight).unwrap();
        let orders = vec![order("b", "a", Some(1))];
        let copying = std::collections::BTreeSet::from([AppId::new("db", "default")]);
        let skipped = prune_now("b", &orders, root.path(), &copying);
        assert_eq!(skipped, PruneReport::default());
        assert!(in_flight.exists());
        let pruned = prune_now("b", &orders, root.path(), &Default::default());
        assert!(pruned.failures.is_empty());
        assert_eq!(
            pruned.received,
            BTreeMap::from([(AppId::new("db", "default"), None)])
        );
        assert!(!in_flight.exists());
    }

    /// A receipt the node can't decode holds the app's prune back, and the
    /// report says which file and why, so the log can name it.
    #[test]
    fn a_prune_held_back_by_a_receipt_reports_the_file_and_the_reason() {
        let root = tempfile::tempdir().unwrap();
        let held = HeldCuts::new(root.path());
        let volume = held.path("default", "db", "/data", "g1-1").unwrap();
        std::fs::create_dir_all(&volume).unwrap();
        let receipt = root.path().join(".standby/default/db/g1-1.receipt.json");
        std::fs::write(&receipt, br#"{"schema": 2, "name": "g1-1"}"#).unwrap();
        let orders = [order("b", "a", Some(1))];

        let report = prune_now("b", &orders, root.path(), &Default::default());
        assert!(report.failures.is_empty());
        let cause = report.received[&AppId::new("db", "default")]
            .clone()
            .expect("the prune was held back");
        assert!(cause.contains(&receipt.display().to_string()), "{cause}");
        assert!(
            cause.contains("its schema is 2, this Bun reads 1"),
            "{cause}"
        );
        assert!(volume.is_dir());
    }

    /// The prune runs every minute, and a receipt can stay unreadable for
    /// days: the log says so once, again only if the cause changes, and once
    /// more when the prune is back. A pass that skips the app (it's being
    /// copied) says nothing and forgets nothing.
    #[test]
    fn a_held_back_prune_is_logged_once_per_cause_and_once_when_it_clears() {
        let app = AppId::new("db", "default");
        let pass = |cause: Option<&str>| BTreeMap::from([(app.clone(), cause.map(str::to_string))]);
        let mut said = BTreeMap::new();

        assert!(held_back_lines(&mut said, pass(None)).is_empty());
        let first = held_back_lines(&mut said, pass(Some("g1-1.receipt.json can't be read")));
        assert_eq!(first.len(), 1);
        assert!(first[0].contains("default/db"), "{first:?}");
        assert!(first[0].contains("g1-1.receipt.json can't be read"));
        for _ in 0..3 {
            assert!(
                held_back_lines(&mut said, pass(Some("g1-1.receipt.json can't be read")))
                    .is_empty()
            );
        }
        assert!(held_back_lines(&mut said, BTreeMap::new()).is_empty());
        assert!(
            held_back_lines(&mut said, pass(Some("g1-1.receipt.json can't be read"))).is_empty()
        );
        let changed = held_back_lines(&mut said, pass(Some("g1-2.receipt.json doesn't decode")));
        assert_eq!(changed.len(), 1);
        let cleared = held_back_lines(&mut said, pass(None));
        assert_eq!(
            cleared,
            ["standby: pruning default/db's received cuts again"]
        );
        assert!(held_back_lines(&mut said, pass(None)).is_empty());
    }

    /// Review of #3268: only a missing parent falls back to a full send.
    #[test]
    fn only_a_missing_parent_is_worth_a_full_send() {
        assert!(says_parent_missing(
            "receiving /data: btrfs: btrfs receive failed: ERROR: cannot find parent subvolume"
        ));
        assert!(says_parent_missing(
            "ERROR: could not find parent subvolume"
        ));
        assert!(!says_parent_missing(
            "btrfs receive failed: No space left on device"
        ));
        assert!(!says_parent_missing(
            "the stream's SHA-256 doesn't match its trailer"
        ));
    }

    fn db_on(side: Side) -> SideApp {
        (side, ("default".to_string(), "db".to_string()))
    }

    fn unsettled() -> StandbyStanding {
        StandbyStanding {
            unsettled: vec![AppId::new("db", "default")],
            homes: Vec::new(),
        }
    }

    /// Run `orphans_due` for node `b` at `at`.
    fn due_on_b(
        found: &[SideApp],
        orders: &[StandbyOrder],
        standing: &StandbyStanding,
        since: &mut HashMap<SideApp, Instant>,
        at: Instant,
    ) -> Vec<SideApp> {
        orphans_due(
            found,
            |side, app| keeps(side, "b", app, orders, standing),
            since,
            at,
        )
    }

    /// A plain directory standing in for a cut of db received on this
    /// node, under `volumes`.
    fn held_cut_of_db(volumes: &std::path::Path) -> PathBuf {
        let cut = volumes
            .join(super::super::copy::HELD_DIR)
            .join("default/db/data/g1-4/g1-4");
        std::fs::create_dir_all(&cut).unwrap();
        cut
    }

    /// #3368: b held db's standby, the standby moved to c, and b restarted
    /// (a power cut) after its last order went. No order names b now, yet
    /// it still finds the copy it received, and the sweep deletes it once
    /// the leader has released it and the grace has passed.
    #[tokio::test]
    async fn a_former_standby_that_restarted_with_no_orders_still_sweeps_its_copy() {
        let volumes = tempfile::tempdir().unwrap();
        let cut = held_cut_of_db(volumes.path());
        let mut worker = StandbyWorker::default();
        worker
            .look_on_disk(Some(volumes.path().to_path_buf()))
            .await;
        assert!(worker.had_orders, "a node holding cuts has work to do");
        let replaced = vec![order("c", "a", Some(4))];
        let released = StandbyStanding::default();
        let start = Instant::now();
        worker
            .prune_orphans("b", &replaced, &released, volumes.path(), start)
            .await;
        assert!(cut.exists(), "kept for the grace");
        worker
            .prune_orphans(
                "b",
                &replaced,
                &released,
                volumes.path(),
                start + ORPHAN_AFTER,
            )
            .await;
        assert!(!cut.exists(), "the moved standby's old copy is gone");
        assert!(
            !volumes
                .path()
                .join(super::super::copy::HELD_DIR)
                .join("default/db")
                .exists()
        );
    }

    /// #3368 through `pass` itself: a node with no orders since it started
    /// (a restarted former standby) still asks its agent where its volumes
    /// are, finds the copy it received, and starts the copy's grace.
    #[tokio::test]
    async fn a_pass_with_no_orders_finds_a_restarted_standby_s_copy() {
        let volumes = tempfile::tempdir().unwrap();
        held_cut_of_db(volumes.path());
        let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::channel(4);
        let answer = volumes.path().to_path_buf();
        let agent = tokio::spawn(async move {
            while let Some(command) = cmd_rx.recv().await {
                if let crate::bun::agent::AgentCommand::VolumesDir { response } = command {
                    let _ = response.send(answer.clone());
                }
            }
        });
        let http = crate::cluster::ClusterHttp::plaintext();
        let (_directory_tx, directory) =
            tokio::sync::watch::channel(crate::mustard::directory::NodeDirectory::default());
        let links = VolumeLinks {
            cmd_tx: &cmd_tx,
            cluster_http: &http,
            service_token: &None,
            directory: &directory,
            node_name: "b",
            policy: Default::default(),
        };
        let mut worker = StandbyWorker::default();
        worker
            .pass(
                &links,
                &[],
                &StandbyStanding::default(),
                "http://127.0.0.1:9",
                Duration::from_secs(1),
            )
            .await;
        assert!(
            worker.orphaned_since.contains_key(&db_on(Side::Held)),
            "the sweep ran and started the copy's grace: {:?}",
            worker.orphaned_since
        );
        agent.abort();
    }

    /// Review of #3385: an order missing from one poll doesn't make the node
    /// forget when it asked for the copy it's still receiving, so a home with
    /// a fast clock can't get its own stamp reported that way.
    #[tokio::test]
    async fn a_copy_in_flight_keeps_its_ask_while_its_order_is_away() {
        let volumes = tempfile::tempdir().unwrap();
        let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::channel(4);
        let answer = volumes.path().to_path_buf();
        let agent = tokio::spawn(async move {
            while let Some(command) = cmd_rx.recv().await {
                if let crate::bun::agent::AgentCommand::VolumesDir { response } = command {
                    let _ = response.send(answer.clone());
                }
            }
        });
        let http = crate::cluster::ClusterHttp::plaintext();
        let (_directory_tx, directory) =
            tokio::sync::watch::channel(crate::mustard::directory::NodeDirectory::default());
        let links = VolumeLinks {
            cmd_tx: &cmd_tx,
            cluster_http: &http,
            service_token: &None,
            directory: &directory,
            node_name: "b",
            policy: Default::default(),
        };
        let app = AppId::new("db", "default");
        let asked = Asked::now();
        let mut worker = StandbyWorker {
            had_orders: true,
            ..Default::default()
        };
        worker.schedule.ask(&app, 1, asked);
        let (finish, finished) = tokio::sync::oneshot::channel::<HeldReceipt>();
        worker.copies.insert(
            app.clone(),
            tokio::spawn(async move { Ok(finished.await.unwrap()) }),
        );
        for orders in [vec![], vec![order("b", "a", None)]] {
            worker
                .pass(
                    &links,
                    &orders,
                    &StandbyStanding::default(),
                    "http://127.0.0.1:9",
                    Duration::from_secs(1),
                )
                .await;
        }
        finish
            .send(HeldReceipt {
                schema: RECEIPT_SCHEMA,
                name: "g1-1".into(),
                generation: 1,
                sequence: 1,
                taken_at_unix_ms: asked.unix_ms + 600_000,
                epoch: 0,
                home: "a".into(),
                volumes: Vec::new(),
            })
            .unwrap();
        while !worker.copies[&app].is_finished() {
            tokio::task::yield_now().await;
        }
        worker.reap().await;
        assert_eq!(worker.unreported[&app].1.taken_at_unix_ms, asked.unix_ms);
        agent.abort();
    }

    /// A node that never held a cut doesn't wake for the standby, and a
    /// node whose agent hasn't named its volumes yet looks again.
    #[tokio::test]
    async fn a_node_with_no_cuts_stays_idle_and_looks_once() {
        let mut worker = StandbyWorker::default();
        worker.look_on_disk(None).await;
        assert!(!worker.looked_on_disk, "no directory yet: look again");
        let volumes = tempfile::tempdir().unwrap();
        worker
            .look_on_disk(Some(volumes.path().to_path_buf()))
            .await;
        assert!(worker.looked_on_disk);
        assert!(!worker.had_orders, "nothing here, nothing to do");
        // An empty side (a namespace with no apps) is no cut either.
        std::fs::create_dir_all(
            volumes
                .path()
                .join(super::super::copy::HELD_DIR)
                .join("default"),
        )
        .unwrap();
        let mut worker = StandbyWorker::default();
        worker
            .look_on_disk(Some(volumes.path().to_path_buf()))
            .await;
        assert!(!worker.had_orders);
    }

    /// Review of #3288: b held db's standby and was replaced (c seeds a
    /// new generation) or lost: it's in no order, but the leader lists db
    /// as unsettled, so b keeps its copy however long that lasts. Once c
    /// holds a recorded whole cut the leader stops listing it, and b
    /// deletes its copy after the grace.
    #[test]
    fn a_received_copy_waits_for_the_leader_s_release() {
        let found = vec![db_on(Side::Held)];
        let mut since = HashMap::new();
        let start = Instant::now();
        let replaced = vec![order("c", "a", None)];
        for at in [start, start + ORPHAN_AFTER * 10] {
            assert!(due_on_b(&found, &replaced, &unsettled(), &mut since, at).is_empty());
            assert!(due_on_b(&found, &[], &unsettled(), &mut since, at).is_empty());
        }
        assert!(since.is_empty());
        let released = StandbyStanding::default();
        let later = start + ORPHAN_AFTER * 11;
        assert!(due_on_b(&found, &replaced, &released, &mut since, later).is_empty());
        assert_eq!(
            due_on_b(
                &found,
                &replaced,
                &released,
                &mut since,
                later + ORPHAN_AFTER
            ),
            found
        );
    }

    /// A home's own cuts go 10 minutes after it stops being the home,
    /// whatever the leader lists; being named again restarts the count.
    #[test]
    fn a_home_s_cuts_go_after_the_grace_once_it_is_no_longer_the_home() {
        let found = vec![db_on(Side::Home)];
        let mut since = HashMap::new();
        let start = Instant::now();
        let home = vec![order("c", "b", None)];
        assert!(due_on_b(&found, &home, &unsettled(), &mut since, start).is_empty());
        assert!(since.is_empty());
        assert!(due_on_b(&found, &[], &unsettled(), &mut since, start).is_empty());
        let almost = start + ORPHAN_AFTER - Duration::from_secs(1);
        assert!(due_on_b(&found, &[], &unsettled(), &mut since, almost).is_empty());
        assert!(
            due_on_b(
                &found,
                &home,
                &unsettled(),
                &mut since,
                start + ORPHAN_AFTER
            )
            .is_empty()
        );
        let later = start + ORPHAN_AFTER * 2;
        assert!(due_on_b(&found, &[], &unsettled(), &mut since, later).is_empty());
        assert_eq!(
            due_on_b(&found, &[], &unsettled(), &mut since, later + ORPHAN_AFTER),
            found
        );
        assert!(since.is_empty());
    }

    /// After a role change each side is judged on its own: b, now db's home
    /// (a failover onto it), keeps the copies it received while db is
    /// unsettled and loses them once released; a, now the standby, drops
    /// the cuts it took as home after the grace.
    #[test]
    fn after_a_role_change_each_side_is_judged_on_its_own() {
        let now_home = vec![order("a", "b", None)];
        assert!(keeps(
            Side::Held,
            "b",
            &db_on(Side::Held).1,
            &now_home,
            &unsettled()
        ));
        assert!(!keeps(
            Side::Held,
            "b",
            &db_on(Side::Held).1,
            &now_home,
            &StandbyStanding::default()
        ));
        assert!(keeps(
            Side::Home,
            "b",
            &db_on(Side::Home).1,
            &now_home,
            &unsettled()
        ));
        assert!(!keeps(
            Side::Home,
            "a",
            &db_on(Side::Home).1,
            &now_home,
            &unsettled()
        ));
        assert!(keeps(
            Side::Held,
            "a",
            &db_on(Side::Held).1,
            &now_home,
            &unsettled()
        ));
    }

    /// #2114: after a failover, the old home (now the standby) keeps the
    /// cuts it took as home while its first copy still goes against the
    /// base, whatever the leader says of the app; once a cut of the new
    /// generation is recorded, they go.
    #[test]
    fn the_old_home_keeps_its_cuts_while_the_base_is_still_needed() {
        let mut after_failover = order("a", "b", None);
        after_failover.base = Some(StandbyCut {
            name: "g1-7".into(),
            sequence: 7,
            taken_at_unix_ms: 7,
            recorded_at_unix_ms: 7,
            epoch: 0,
            bytes: 1,
            volume_ids: Default::default(),
        });
        let settled = StandbyStanding::default();
        assert!(keeps(
            Side::Home,
            "a",
            &db_on(Side::Home).1,
            std::slice::from_ref(&after_failover),
            &settled
        ));
        let mut copied = after_failover.clone();
        copied.last_cut = order("a", "b", Some(9)).last_cut;
        assert!(!keeps(
            Side::Home,
            "a",
            &db_on(Side::Home).1,
            &[copied],
            &settled
        ));
        // The new home's received cut, which the base is, stays while the
        // app is unsettled (no cut of the new generation yet).
        assert!(keeps(
            Side::Held,
            "b",
            &db_on(Side::Held).1,
            &[after_failover],
            &unsettled()
        ));
    }

    #[test]
    fn a_channel_reader_yields_every_chunk_then_ends() {
        let (sender, chunks) = std::sync::mpsc::sync_channel(4);
        sender.send(Ok(b"abc".to_vec())).unwrap();
        sender.send(Ok(Vec::new())).unwrap();
        sender.send(Ok(b"de".to_vec())).unwrap();
        drop(sender);
        let mut reader = ChannelReader {
            chunks,
            current: Vec::new(),
            offset: 0,
        };
        let mut out = Vec::new();
        reader.read_to_end(&mut out).unwrap();
        assert_eq!(out, b"abcde");
    }

    #[test]
    fn a_channel_reader_passes_on_a_failure() {
        let (sender, chunks) = std::sync::mpsc::sync_channel(4);
        sender.send(Err(io::Error::other("cut off"))).unwrap();
        let mut reader = ChannelReader {
            chunks,
            current: Vec::new(),
            offset: 0,
        };
        let mut out = Vec::new();
        assert!(reader.read_to_end(&mut out).is_err());
    }
}
