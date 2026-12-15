//! Interactive Relish terminal UI.

pub mod app;
pub mod data;
pub mod fixtures;
mod impact;
mod input;
pub mod keys;
mod matching;
pub mod msg;
mod navigation;
pub mod palette;
mod scale;
mod state;
mod stream;
pub mod terminal;
pub mod theme;
pub mod views;

use std::sync::Arc;
use std::time::Duration;

use crossterm::event::{Event, EventStream, KeyEventKind};
use futures_util::StreamExt;
use ratatui::{Terminal, backend::Backend};
use tokio::sync::{Notify, mpsc, watch};
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;

use self::app::{DetailTab, Effect, TuiApp, View};
use self::data::{DataProvider, HttpDataProvider, spawn_refresh};
use self::msg::{DataUpdate, Msg};
use self::terminal::TerminalGuard;
use crate::relish::RelishError;
use crate::relish::client::BunClient;

/// Launch the interactive terminal UI against the local Bun agent.
pub async fn run() -> Result<(), RelishError> {
    crate::relish::FullScreen::Tui.require_terminal()?;
    let provider = Arc::new(HttpDataProvider {
        client: BunClient::default_local(),
    });
    let mut guard = TerminalGuard::new()?;
    let result = event_loop(provider, guard.terminal_mut()).await;
    drop(guard);
    result
}

async fn event_loop<P: DataProvider, B: Backend>(
    provider: Arc<P>,
    terminal: &mut Terminal<B>,
) -> Result<(), RelishError> {
    let (tx, mut rx) = mpsc::channel::<Msg>(256);
    let cancel = CancellationToken::new();
    let refresh = Arc::new(Notify::new());
    spawn_list_poller(
        Arc::clone(&provider),
        tx.clone(),
        Arc::clone(&refresh),
        cancel.clone(),
    );
    let (metrics_tx, metrics_rx) = watch::channel::<Option<(String, String)>>(None);
    spawn_metrics_poller(
        Arc::clone(&provider),
        tx.clone(),
        metrics_rx,
        cancel.clone(),
    );
    tokio::spawn({
        let provider = Arc::clone(&provider);
        let tx = tx.clone();
        let cancel = cancel.clone();
        async move {
            provider
                .follow_events(tx_for_stream(tx, None), cancel)
                .await;
        }
    });

    let mut input = EventStream::new();
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut app = TuiApp::new();
    let mut log_cancel: Option<CancellationToken> = None;

    loop {
        tokio::select! {
            _ = tick.tick() => {
                app.now_epoch = unix_now();
                // ratatui 0.30 made `draw` return the backend's associated
                // error type rather than `io::Error`; fold it back into one.
                terminal
                    .draw(|frame| views::render(frame, &app))
                    .map_err(|e| std::io::Error::other(e.to_string()))?;
            }
            Some(message) = rx.recv() => app.update(message),
            Some(Ok(event)) = input.next() => match event {
                Event::Key(key) if key.kind == KeyEventKind::Press => app.update(Msg::Key(key)),
                Event::Resize(width, height) => app.update(Msg::Resize(width, height)),
                _ => {}
            },
        }

        let metrics_target = match app.view() {
            View::AppDetail {
                app,
                namespace,
                tab: DetailTab::Metrics,
            } => Some((app.clone(), namespace.clone())),
            _ => None,
        };
        metrics_tx.send_replace(metrics_target);

        for effect in std::mem::take(&mut app.pending) {
            match effect {
                Effect::RefreshAll => refresh.notify_one(),
                Effect::OpenLogStream {
                    app: name,
                    namespace,
                } => {
                    if let Some(previous) = log_cancel.take() {
                        previous.cancel();
                    }
                    let stream_cancel = cancel.child_token();
                    log_cancel = Some(stream_cancel.clone());
                    let provider = Arc::clone(&provider);
                    let generation = app.reset_log_stream();
                    let stream_tx = tx_for_stream(tx.clone(), Some(generation));
                    tokio::spawn(async move {
                        provider
                            .follow_logs(name, namespace, 100, stream_tx, stream_cancel)
                            .await;
                    });
                }
                Effect::CloseLogStream => {
                    app.reset_log_stream();
                    if let Some(previous) = log_cancel.take() {
                        previous.cancel();
                    }
                }
                Effect::FetchDeployHistory { app, namespace } => {
                    let provider = Arc::clone(&provider);
                    let tx = tx.clone();
                    tokio::spawn(async move {
                        let result = provider.deploy_history(&app, &namespace).await;
                        let _ = tx
                            .send(Msg::Data(DataUpdate::DeployHistory {
                                app,
                                namespace,
                                result,
                            }))
                            .await;
                    });
                }
                Effect::Scale {
                    app,
                    namespace,
                    from,
                    to,
                } => {
                    let provider = Arc::clone(&provider);
                    let tx = tx.clone();
                    tokio::spawn(async move {
                        let result = provider.scale(&app, &namespace, from, to).await;
                        let _ = tx
                            .send(Msg::Data(DataUpdate::Scaled { app, to, result }))
                            .await;
                    });
                }
                Effect::KillInstance(target) => {
                    let provider = Arc::clone(&provider);
                    let tx = tx.clone();
                    tokio::spawn(async move {
                        let result = provider.kill_instance(&target).await.map(Box::new);
                        let _ = tx
                            .send(Msg::Data(DataUpdate::InstanceKilled { target, result }))
                            .await;
                    });
                }
                Effect::FetchAppMetrics { app, namespace } => {
                    let provider = Arc::clone(&provider);
                    let tx = tx.clone();
                    tokio::spawn(async move {
                        let result = provider.app_metrics(&app, &namespace).await;
                        let _ = tx.send(Msg::Data(DataUpdate::AppMetrics(result))).await;
                    });
                }
                Effect::FetchAppSpec { app, namespace } => {
                    let provider = Arc::clone(&provider);
                    let tx = tx.clone();
                    tokio::spawn(async move {
                        let result = provider.app_spec(&app, &namespace).await.map(Box::new);
                        let _ = tx
                            .send(Msg::Data(DataUpdate::AppSpec {
                                app,
                                namespace,
                                result,
                            }))
                            .await;
                    });
                }
            }
        }
        if app.should_quit {
            cancel.cancel();
            return Ok(());
        }
    }
}

fn tx_for_stream(tx: mpsc::Sender<Msg>, generation: Option<u64>) -> mpsc::Sender<msg::StreamItem> {
    let (stream_tx, mut stream_rx) = mpsc::channel(256);
    tokio::spawn(async move {
        while let Some(item) = stream_rx.recv().await {
            let message = match generation {
                Some(generation) => Msg::LogStream { generation, item },
                None => Msg::Stream(item),
            };
            if tx.send(message).await.is_err() {
                return;
            }
        }
    });
    stream_tx
}

fn spawn_list_poller<P: DataProvider>(
    provider: Arc<P>,
    tx: mpsc::Sender<Msg>,
    refresh: Arc<Notify>,
    cancel: CancellationToken,
) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(5));
        interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = interval.tick() => spawn_refresh(Arc::clone(&provider), tx.clone()),
                _ = refresh.notified() => spawn_refresh(Arc::clone(&provider), tx.clone()),
            }
        }
    });
}

fn spawn_metrics_poller<P: DataProvider>(
    provider: Arc<P>,
    tx: mpsc::Sender<Msg>,
    mut target: watch::Receiver<Option<(String, String)>>,
    cancel: CancellationToken,
) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(2));
        interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = interval.tick() => {
                    let current = target.borrow().clone();
                    if let Some((app, namespace)) = current {
                        let result = provider.app_metrics(&app, &namespace).await;
                        if tx.send(Msg::Data(DataUpdate::AppMetrics(result))).await.is_err() {
                            return;
                        }
                    }
                }
                changed = target.changed() => if changed.is_err() { return; },
            }
        }
    });
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
