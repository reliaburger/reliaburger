//! WebSocket stream reconnect loops.

use futures_util::StreamExt;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::bun::events::{ClusterEvent, FOLLOW_IDLE, FOLLOW_KEEP_ALIVE};
use crate::ketchup::follow::LogFrame;
use crate::relish::client::BunClient;

use super::app::LogLine;
use super::msg::{StreamItem, StreamKind};

async fn retry_delay(cancel: &CancellationToken) -> bool {
    tokio::select! {
        _ = cancel.cancelled() => false,
        _ = tokio::time::sleep(std::time::Duration::from_secs(5)) => true,
    }
}

pub(super) async fn reconnect_logs(
    client: &BunClient,
    app: String,
    namespace: String,
    tail: usize,
    tx: mpsc::Sender<StreamItem>,
    cancel: CancellationToken,
) {
    loop {
        if cancel.is_cancelled() {
            return;
        }
        match client.ws_logs(&app, &namespace, tail).await {
            Ok(mut socket) => {
                if tx
                    .send(StreamItem::StreamUp {
                        what: StreamKind::Logs,
                    })
                    .await
                    .is_err()
                {
                    return;
                }
                let follow = SocketFollow {
                    keep_alive: FOLLOW_KEEP_ALIVE,
                    idle: FOLLOW_IDLE,
                };
                if !read_logs(&follow, &mut socket, &app, &tx, &cancel).await {
                    return;
                }
            }
            Err(error) => {
                if tx
                    .send(StreamItem::StreamDown {
                        what: StreamKind::Logs,
                        error: error.to_string(),
                    })
                    .await
                    .is_err()
                {
                    return;
                }
            }
        }
        if !retry_delay(&cancel).await {
            return;
        }
    }
}

/// Pass one log socket's lines to `tx`; see [`SocketFollow::read`].
async fn read_logs<S>(
    follow: &SocketFollow,
    socket: &mut tokio_tungstenite::WebSocketStream<S>,
    app: &str,
    tx: &mpsc::Sender<StreamItem>,
    cancel: &CancellationToken,
) -> bool
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    follow
        .read(socket, StreamKind::Logs, tx, cancel, |text| {
            log_stream_item(app, text)
        })
        .await
}

/// Turn one WebSocket text frame into what the reducer shows.
///
/// A frame that isn't a [`LogFrame`] is kept as a raw line rather than
/// dropped: a log line is better shown oddly than lost.
fn log_stream_item(app: &str, text: &str) -> StreamItem {
    match serde_json::from_str::<LogFrame>(text) {
        Ok(LogFrame::Warning(warning)) => StreamItem::LogWarning(warning),
        Ok(LogFrame::Line(line)) => StreamItem::LogLine(LogLine {
            instance: app.to_string(),
            line,
        }),
        Err(_) => StreamItem::LogLine(LogLine {
            instance: app.to_string(),
            line: text.to_string(),
        }),
    }
}

pub(super) async fn reconnect_events(
    client: &BunClient,
    tx: mpsc::Sender<StreamItem>,
    cancel: CancellationToken,
) {
    loop {
        if cancel.is_cancelled() {
            return;
        }
        match client.ws_events().await {
            Ok(mut socket) => {
                if tx
                    .send(StreamItem::StreamUp {
                        what: StreamKind::Events,
                    })
                    .await
                    .is_err()
                {
                    return;
                }
                let follow = SocketFollow {
                    keep_alive: FOLLOW_KEEP_ALIVE,
                    idle: FOLLOW_IDLE,
                };
                if !read_events(&follow, &mut socket, &tx, &cancel).await {
                    return;
                }
            }
            Err(error) => {
                if tx
                    .send(StreamItem::StreamDown {
                        what: StreamKind::Events,
                        error: error.to_string(),
                    })
                    .await
                    .is_err()
                {
                    return;
                }
            }
        }
        if !retry_delay(&cancel).await {
            return;
        }
    }
}

/// How the TUI reads one of its WebSockets.
struct SocketFollow {
    /// How often to ping the node.
    keep_alive: std::time::Duration,
    /// How long the socket may stay silent before it counts as dead.
    idle: std::time::Duration,
}

impl SocketFollow {
    /// Pass what `on_text` makes of each text frame to `tx` until the socket
    /// ends, which is reported as a [`StreamItem::StreamDown`] of `kind`.
    /// `false` when the caller should stop altogether: cancelled, or
    /// nobody's listening.
    async fn read<S>(
        &self,
        socket: &mut tokio_tungstenite::WebSocketStream<S>,
        kind: StreamKind,
        tx: &mpsc::Sender<StreamItem>,
        cancel: &CancellationToken,
        mut on_text: impl FnMut(&str) -> StreamItem,
    ) -> bool
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        let down = |error: String| async move {
            tx.send(StreamItem::StreamDown { what: kind, error })
                .await
                .is_ok()
        };
        // The node's WebSockets send nothing while nothing happens, so the
        // TUI pings: a live node answers with a pong, and anything that
        // arrives, pong or text, resets the bound.
        let mut ping = tokio::time::interval_at(
            tokio::time::Instant::now() + self.keep_alive,
            self.keep_alive,
        );
        let mut heard = tokio::time::Instant::now();
        loop {
            tokio::select! {
                _ = cancel.cancelled() => return false,
                _ = ping.tick() => {
                    if heard.elapsed() >= self.idle {
                        let error = format!(
                            "silent for {}s, not even a pong; reconnecting",
                            self.idle.as_secs_f64()
                        );
                        return down(error).await;
                    }
                    let ping = tokio_tungstenite::tungstenite::Message::Ping(Vec::new().into());
                    if let Err(error) = futures_util::SinkExt::send(socket, ping).await {
                        return down(error.to_string()).await;
                    }
                }
                frame = socket.next() => match frame.inspect(|_| heard = tokio::time::Instant::now()) {
                    Some(Ok(tokio_tungstenite::tungstenite::Message::Text(text))) => {
                        if tx.send(on_text(&text)).await.is_err() {
                            return false;
                        }
                    }
                    Some(Ok(_)) => {}
                    Some(Err(error)) => return down(error.to_string()).await,
                    None => return down("connection closed".to_string()).await,
                }
            }
        }
    }
}

/// Pass one event socket's events to `tx`; see [`SocketFollow::read`]. A
/// frame that isn't an event is reported, and the socket kept.
async fn read_events<S>(
    follow: &SocketFollow,
    socket: &mut tokio_tungstenite::WebSocketStream<S>,
    tx: &mpsc::Sender<StreamItem>,
    cancel: &CancellationToken,
) -> bool
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    follow
        .read(
            socket,
            StreamKind::Events,
            tx,
            cancel,
            |json| match serde_json::from_str::<ClusterEvent>(json) {
                Ok(event) => StreamItem::Event(event),
                Err(error) => StreamItem::StreamDown {
                    what: StreamKind::Events,
                    error: error.to_string(),
                },
            },
        )
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_warning_frame_becomes_a_log_warning() {
        let item = log_stream_item("web", r#"{"warning":"node n2 left the cluster"}"#);
        assert!(
            matches!(item, StreamItem::LogWarning(warning) if warning == "node n2 left the cluster")
        );
    }

    #[test]
    fn a_line_frame_keeps_its_node_label() {
        let item = log_stream_item("web", r#"{"line":"[n1 web-0] ready"}"#);
        assert!(matches!(item, StreamItem::LogLine(line) if line.line == "[n1 web-0] ready"));
    }

    #[test]
    fn an_unframed_text_message_is_shown_rather_than_dropped() {
        let item = log_stream_item("web", "plain text");
        assert!(matches!(item, StreamItem::LogLine(line) if line.line == "plain text"));
    }

    /// A WebSocket server on a loopback port: it accepts one connection,
    /// completes the handshake, then runs `serve` on it.
    async fn websocket_server<F, Fut>(serve: F) -> std::net::SocketAddr
    where
        F: FnOnce(tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>) -> Fut
            + Send
            + 'static,
        Fut: std::future::Future<Output = ()> + Send,
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            serve(socket).await;
        });
        address
    }

    async fn connect(
        address: std::net::SocketAddr,
    ) -> tokio_tungstenite::WebSocketStream<tokio::net::TcpStream> {
        let stream = tokio::net::TcpStream::connect(address).await.unwrap();
        let (socket, _) = tokio_tungstenite::client_async(format!("ws://{address}/"), stream)
            .await
            .unwrap();
        socket
    }

    const TEST_FOLLOW: SocketFollow = SocketFollow {
        keep_alive: std::time::Duration::from_millis(100),
        idle: std::time::Duration::from_millis(400),
    };

    /// #3220: a node that lost power never closes the socket, and the TUI
    /// waited on it for good, showing a live stream that carried nothing.
    /// A socket silent past its bound is reported down, so the TUI opens a
    /// new one.
    #[tokio::test]
    async fn a_silent_event_socket_is_reported_down() {
        // The peer never reads, so it never answers a ping.
        let address = websocket_server(|socket| async move {
            tokio::time::sleep(std::time::Duration::from_secs(600)).await;
            drop(socket);
        })
        .await;
        let mut socket = connect(address).await;
        let (tx, mut rx) = mpsc::channel(8);
        let cancel = CancellationToken::new();
        let carry_on = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            read_events(&TEST_FOLLOW, &mut socket, &tx, &cancel),
        )
        .await
        .expect("a silent socket must be given up");
        assert!(carry_on, "the TUI should reconnect, not stop");
        match rx.try_recv() {
            Ok(StreamItem::StreamDown { error, .. }) => {
                assert!(error.contains("silent"), "{error}")
            }
            other => panic!("expected the stream reported down, got {other:?}"),
        }
    }

    /// A quiet node is alive: it answers the TUI's pings, and each pong
    /// resets the bound, so a cluster with no events keeps its stream.
    #[tokio::test]
    async fn a_quiet_node_that_answers_pings_keeps_its_socket() {
        let address = websocket_server(|mut socket| async move {
            // Reading answers each ping with a pong; after a while, close.
            let reading = async { while let Some(Ok(_)) = socket.next().await {} };
            let _ = tokio::time::timeout(std::time::Duration::from_millis(1500), reading).await;
            let _ = futures_util::SinkExt::close(&mut socket).await;
        })
        .await;
        let mut socket = connect(address).await;
        let (tx, mut rx) = mpsc::channel(8);
        let cancel = CancellationToken::new();
        let started = tokio::time::Instant::now();
        read_events(&TEST_FOLLOW, &mut socket, &tx, &cancel).await;
        assert!(
            started.elapsed() >= std::time::Duration::from_millis(1400),
            "gave up a live socket after {:?}",
            started.elapsed()
        );
        match rx.try_recv() {
            Ok(StreamItem::StreamDown { error, .. }) => {
                assert!(!error.contains("silent"), "{error}")
            }
            other => panic!("expected the close reported, got {other:?}"),
        }
    }

    /// #3220: the log view had the same hole as the events view. A log
    /// socket silent past its bound is reported down, so the TUI reconnects.
    #[tokio::test]
    async fn a_silent_log_socket_is_reported_down() {
        let address = websocket_server(|socket| async move {
            tokio::time::sleep(std::time::Duration::from_secs(600)).await;
            drop(socket);
        })
        .await;
        let mut socket = connect(address).await;
        let (tx, mut rx) = mpsc::channel(8);
        let cancel = CancellationToken::new();
        let carry_on = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            read_logs(&TEST_FOLLOW, &mut socket, "web", &tx, &cancel),
        )
        .await
        .expect("a silent log socket must be given up");
        assert!(carry_on, "the TUI should reconnect, not stop");
        match rx.try_recv() {
            Ok(StreamItem::StreamDown {
                what: StreamKind::Logs,
                error,
            }) => assert!(error.contains("silent"), "{error}"),
            other => panic!("expected the log stream reported down, got {other:?}"),
        }
    }
}
