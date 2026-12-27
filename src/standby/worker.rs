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

use std::collections::HashMap;
use std::io::{self, Read};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use tokio::task::JoinHandle;

use super::copy::{HeldCuts, HeldReceipt, HomeCuts, RECEIPT_SCHEMA, ReceivedVolume};
use super::node::StandbyOrder;
use super::types::StandbyCut;
use crate::cluster::move_guard::VolumeLinks;
use crate::meat::types::AppId;

/// How long a copy that failed waits before the next try.
pub const RETRY_AFTER: Duration = Duration::from_secs(30);

/// How often each side prunes what the record no longer needs.
pub const PRUNE_EVERY: Duration = Duration::from_secs(60);

/// How long a node keeps the cuts of an app it's no longer home or
/// standby of, counted from the first prune that found it in no order. A
/// leader that briefly hands out a short list, or a reassignment that's
/// undone, shouldn't cost a full copy.
pub const ORPHAN_AFTER: Duration = Duration::from_secs(600);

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

/// A node's standby work across passes.
#[derive(Debug, Default)]
pub struct StandbyWorker {
    copies: HashMap<AppId, JoinHandle<Result<HeldReceipt, String>>>,
    /// Whole cuts this node holds that the leader hasn't recorded yet.
    unreported: HashMap<AppId, (u64, StandbyCut)>,
    retry_at: HashMap<AppId, Instant>,
    pruned_at: Option<Instant>,
    volumes_dir: Option<PathBuf>,
    /// When this node last received each app's cut whole, on its own
    /// monotonic clock: what schedules the next copy.
    received_at: HashMap<AppId, Instant>,
    /// Whether this node has taken part in a standby since it started, so
    /// it may hold cuts to prune after its last order goes.
    had_orders: bool,
    /// When each app with cuts here was first found in no order.
    orphaned_since: HashMap<(String, String), Instant>,
}

fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or_default()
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
    since_last_received: &dyn Fn(&AppId) -> Option<Duration>,
) -> Vec<&'a StandbyOrder> {
    orders
        .iter()
        .filter(|order| order.node.0 == node)
        .filter(|order| !running(&order.app) && !waiting(&order.app))
        .filter(|order| order.due(since_last_received(&order.app)))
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
        leader_url: &str,
        io_timeout: Duration,
    ) {
        super::node::record(links.node_name, orders);
        super::gauge::record(links.node_name, orders, now_unix_ms());
        self.had_orders |= !orders.is_empty();
        // A node that has taken part in no standby since it started has
        // nothing to do, and nothing to ask its agent.
        if !self.had_orders {
            return;
        }
        let Some(volumes_dir) = self.volumes_dir(links).await else {
            return;
        };
        self.reap().await;
        self.report(links, orders, leader_url, io_timeout).await;
        self.start_due(links, orders, &volumes_dir);
        if self.pruned_at.is_none_or(|at| at.elapsed() >= PRUNE_EVERY) {
            self.pruned_at = Some(Instant::now());
            let copying = self.copies.keys().cloned().collect();
            prune(links.node_name, orders, &volumes_dir, copying).await;
            self.prune_orphans(orders, &volumes_dir, Instant::now())
                .await;
        }
    }

    /// Delete the cuts of apps this node has been in no order of for
    /// [`ORPHAN_AFTER`], as home or standby.
    async fn prune_orphans(
        &mut self,
        orders: &[StandbyOrder],
        volumes_dir: &std::path::Path,
        now: Instant,
    ) {
        let dir = volumes_dir.to_path_buf();
        let found = tokio::task::spawn_blocking(move || {
            let mut apps = HomeCuts::new(&dir).apps().unwrap_or_default();
            apps.extend(HeldCuts::new(&dir).apps().unwrap_or_default());
            apps.sort();
            apps.dedup();
            apps
        })
        .await
        .unwrap_or_default();
        let due = orphans_due(&found, orders, &mut self.orphaned_since, now);
        if due.is_empty() {
            return;
        }
        let dir = volumes_dir.to_path_buf();
        let forgotten = tokio::task::spawn_blocking(move || {
            due.into_iter()
                .map(|(namespace, app)| {
                    let home = HomeCuts::new(&dir).forget(&namespace, &app);
                    let held = HeldCuts::new(&dir).forget(&namespace, &app);
                    (namespace, app, home.and(held))
                })
                .collect::<Vec<_>>()
        })
        .await
        .unwrap_or_default();
        for (namespace, app, result) in forgotten {
            match result {
                Ok(()) => crate::diag!(
                    "standby: removed {namespace}/{app}'s cuts: this node has been in no standby \
                     of it for {}s",
                    ORPHAN_AFTER.as_secs()
                ),
                Err(error) => {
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
                    self.received_at.insert(app.clone(), Instant::now());
                    self.unreported
                        .insert(app, (receipt.generation, cut_of(&receipt)));
                }
                Ok(Err(reason)) => {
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
            &|app| {
                self.received_at
                    .get(app)
                    .map(|at| now.saturating_duration_since(*at))
            },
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
            let app = order.app.clone();
            let task =
                tokio::spawn(
                    async move { copy_cut(client, token, base, volumes_dir, order).await },
                );
            self.copies.insert(app, task);
        }
    }
}

/// Prune each side's cuts to what the record needs: the blocking half of
/// [`prune`]. A standby never prunes an app it's copying: its cut in flight
/// has no receipt yet, and to the prune that looks like a leftover.
pub(crate) fn prune_now(
    node: &str,
    orders: &[StandbyOrder],
    volumes_dir: &std::path::Path,
    copying: &std::collections::BTreeSet<AppId>,
) -> Vec<String> {
    let home = HomeCuts::new(volumes_dir);
    let held = HeldCuts::new(volumes_dir);
    let mut failures = Vec::new();
    for order in orders {
        let (namespace, app) = (&order.app.namespace, &order.app.name);
        let recorded = order.last_cut.as_ref().map(|cut| cut.name.as_str());
        let result = if order.home.0 == node {
            home.prune(namespace, app, &order.volumes, recorded)
        } else if order.node.0 == node && !copying.contains(&order.app) {
            held.prune(namespace, app, &order.volumes, recorded, order.generation)
        } else {
            continue;
        };
        if let Err(error) = result {
            failures.push(format!("{}: {error}", order.app));
        }
    }
    failures
}

/// The apps in `found` (with cuts on this node) that no order names and
/// that have been so for [`ORPHAN_AFTER`]; `since` keeps when each was
/// first found orphaned, and forgets the ones an order names again.
pub fn orphans_due(
    found: &[(String, String)],
    orders: &[StandbyOrder],
    since: &mut HashMap<(String, String), Instant>,
    now: Instant,
) -> Vec<(String, String)> {
    let named = |(namespace, app): &(String, String)| {
        orders
            .iter()
            .any(|order| &order.app.namespace == namespace && &order.app.name == app)
    };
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
) {
    let node = node.to_string();
    let orders = orders.to_vec();
    let volumes_dir = volumes_dir.to_path_buf();
    let pruned =
        tokio::task::spawn_blocking(move || prune_now(&node, &orders, &volumes_dir, &copying))
            .await;
    match pruned {
        Ok(failures) => {
            for failure in failures {
                crate::diag!("standby: pruning {failure}");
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
) -> Result<HeldReceipt, String> {
    let (namespace, app) = (order.app.namespace.clone(), order.app.name.clone());
    let authed = |request: reqwest::RequestBuilder| match &token {
        Some(token) => request.bearer_auth(token),
        None => request,
    };
    // A standby that would fill its disk receives nothing; it tries again
    // after the usual wait.
    let floor_dir = volumes_dir.clone();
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
    // The parent both sides hold: the cut the leader recorded, if this node
    // still holds it whole, every volume of it on disk. Checked here, not
    // left to `btrfs receive` to report, so a missing local parent never
    // hangs on the wording of its error.
    let parent = match &order.last_cut {
        Some(last) => {
            let held = HeldCuts::new(&volumes_dir);
            let (namespace, app, name) = (namespace.clone(), app.clone(), last.name.clone());
            let volumes = order.volumes.clone();
            tokio::task::spawn_blocking(move || {
                held.whole(&namespace, &app).map(|whole| {
                    whole.iter().any(|receipt| receipt.name == name)
                        && volumes.iter().all(|volume| {
                            held.path(&namespace, &app, volume, &name)
                                .is_ok_and(|path| path.is_dir())
                        })
                })
            })
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())?
            .then(|| last.name.clone())
        }
        None => None,
    };
    let mut volumes = Vec::new();
    for volume in &order.volumes {
        let received = receive_volume(
            &client,
            &authed,
            &base,
            &volumes_dir,
            &order,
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
                    &client,
                    &authed,
                    &base,
                    &volumes_dir,
                    &order,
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
    let held = HeldCuts::new(&volumes_dir);
    let written = receipt.clone();
    tokio::task::spawn_blocking(move || held.write_receipt(&namespace, &app, &written))
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())?;
    Ok(receipt)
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
            }),
        }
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
        assert!(prune_now("b", &orders, root.path(), &copying).is_empty());
        assert!(in_flight.exists());
        assert!(prune_now("b", &orders, root.path(), &Default::default()).is_empty());
        assert!(!in_flight.exists());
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

    #[test]
    fn an_app_in_no_order_is_pruned_only_after_the_grace() {
        let found = vec![("default".to_string(), "db".to_string())];
        let mut since = HashMap::new();
        let start = Instant::now();
        let ordered = vec![order("b", "a", None)];
        assert!(orphans_due(&found, &ordered, &mut since, start).is_empty());
        assert!(since.is_empty());
        assert!(orphans_due(&found, &[], &mut since, start).is_empty());
        assert!(
            orphans_due(
                &found,
                &[],
                &mut since,
                start + ORPHAN_AFTER - Duration::from_secs(1)
            )
            .is_empty()
        );
        // Named again: the count starts over.
        assert!(orphans_due(&found, &ordered, &mut since, start + ORPHAN_AFTER).is_empty());
        let later = start + ORPHAN_AFTER * 2;
        assert!(orphans_due(&found, &[], &mut since, later).is_empty());
        assert_eq!(
            orphans_due(&found, &[], &mut since, later + ORPHAN_AFTER),
            found
        );
        assert!(since.is_empty());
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
