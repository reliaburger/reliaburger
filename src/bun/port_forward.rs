//! `relish port-forward`: one local TCP connection, tunnelled to one port of
//! one instance over a WebSocket on the API connection (#2111).
//!
//! Each connection a person makes to the local port becomes its own
//! WebSocket to `/v1/ws/port-forward/{app}/{namespace}` on the node that
//! runs the instance. The node checks the caller's token exactly as it does
//! for `relish exec`, connects to the instance's port, and the two ends copy
//! bytes until either side is done. Nothing is published and nothing is left
//! on the node: the node's half of a tunnel is a task and a socket, and both
//! end with the WebSocket.
//!
//! This module holds what both ends share: the framing ([`Frame`]), the close
//! codes, the target the node resolves ([`ForwardTarget`]) and the rules it
//! resolves by ([`choose_target`]), and [`bridge`], which copies one TCP
//! stream to and from one WebSocket. `relish` runs [`bridge`] over a
//! `tokio-tungstenite` socket and the node over an axum one; [`TunnelMessage`]
//! is the small trait that lets one function drive both.

use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use axum::body::Bytes;
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// The most bytes one data frame carries. Small enough that a slow reader
/// holds back a fast writer within a frame or two, large enough that a bulk
/// copy isn't all frame headers.
pub const MAX_FRAME_BYTES: usize = 64 * 1024;

/// Close code: both sides finished, the ordinary WebSocket "normal closure".
pub const CLOSE_NORMAL: u16 = 1000;

/// Close code: the instance the tunnel reached stopped or was replaced. The
/// whole forward ends with it, not just the one connection.
pub const CLOSE_INSTANCE_GONE: u16 = 4410;

/// Close code: the connection broke on the far side (the instance reset it,
/// or a read or write failed). Only this connection ends.
pub const CLOSE_BROKEN: u16 = 4502;

/// Close code: the node is shutting down, or the caller's credential stopped
/// authenticating. Matches the log stream's credential close
/// (`1008`, policy violation).
pub const CLOSE_POLICY: u16 = 1008;

/// One tunnel message, whichever direction it goes.
///
/// Data travels in binary frames, exactly as read from the socket. The one
/// control message is a text frame, `{"type":"eof"}`: this side read
/// end-of-file, so the other side shuts down its socket's write half and
/// keeps reading. A protocol that half-closes (a client that sends its
/// request, shuts down writing, then reads the answer) works through the
/// tunnel as it would directly. A WebSocket has no half-close of its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    /// Bytes for the other side's socket.
    Data(Bytes),
    /// This side's socket has nothing more to send.
    Eof,
}

/// The JSON a control frame carries.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Control {
    Eof,
}

/// Why a text frame isn't a tunnel control message.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FrameError {
    /// A text frame that isn't one of the control messages.
    #[error("unknown control frame {0:?}")]
    UnknownControl(String),
}

impl Frame {
    /// The control text an [`Frame::Eof`] is sent as.
    pub fn eof_text() -> String {
        // Serialising a unit variant of a tagged enum can't fail.
        serde_json::to_string(&Control::Eof).unwrap_or_else(|_| r#"{"type":"eof"}"#.to_string())
    }

    /// Read a text frame as a control message.
    pub fn from_text(text: &str) -> Result<Frame, FrameError> {
        match serde_json::from_str::<Control>(text) {
            Ok(Control::Eof) => Ok(Frame::Eof),
            Err(_) => Err(FrameError::UnknownControl(text.chars().take(64).collect())),
        }
    }
}

/// What one received WebSocket message means to a tunnel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Incoming {
    /// Data or an end-of-file.
    Frame(Frame),
    /// A text frame that isn't a control message.
    Malformed(FrameError),
    /// The other side closed, with its code and reason when it gave one.
    Close(Option<(u16, String)>),
    /// A ping or pong: the WebSocket library answers pings itself.
    Ignore,
}

/// A WebSocket message type a tunnel can be bridged over: axum's on the
/// node, `tokio-tungstenite`'s in `relish`. The two libraries share a wire
/// format but not their Rust types, so each gets this small adapter.
pub trait TunnelMessage: Sized + Send {
    /// A binary frame holding `bytes`.
    fn binary(bytes: Bytes) -> Self;
    /// A text frame holding `text`.
    fn text(text: String) -> Self;
    /// A close frame with `code` and `reason`.
    fn close(code: u16, reason: &str) -> Self;
    /// Sort a received message.
    fn classify(self) -> Incoming;

    /// The message a [`Frame`] is sent as.
    fn from_frame(frame: Frame) -> Self {
        match frame {
            Frame::Data(bytes) => Self::binary(bytes),
            Frame::Eof => Self::text(Frame::eof_text()),
        }
    }
}

/// Sort a text frame: an end-of-file, or nonsense.
fn classify_text(text: &str) -> Incoming {
    match Frame::from_text(text) {
        Ok(frame) => Incoming::Frame(frame),
        Err(error) => Incoming::Malformed(error),
    }
}

impl TunnelMessage for axum::extract::ws::Message {
    fn binary(bytes: Bytes) -> Self {
        Self::Binary(bytes)
    }
    fn text(text: String) -> Self {
        Self::Text(text.into())
    }
    fn close(code: u16, reason: &str) -> Self {
        Self::Close(Some(axum::extract::ws::CloseFrame {
            code,
            reason: reason.into(),
        }))
    }
    fn classify(self) -> Incoming {
        match self {
            Self::Binary(bytes) => Incoming::Frame(Frame::Data(bytes)),
            Self::Text(text) => classify_text(text.as_str()),
            Self::Close(frame) => {
                Incoming::Close(frame.map(|frame| (frame.code, frame.reason.as_str().to_string())))
            }
            Self::Ping(_) | Self::Pong(_) => Incoming::Ignore,
        }
    }
}

impl TunnelMessage for tokio_tungstenite::tungstenite::Message {
    fn binary(bytes: Bytes) -> Self {
        Self::Binary(bytes)
    }
    fn text(text: String) -> Self {
        Self::Text(text.into())
    }
    fn close(code: u16, reason: &str) -> Self {
        Self::Close(Some(tokio_tungstenite::tungstenite::protocol::CloseFrame {
            code: code.into(),
            reason: reason.into(),
        }))
    }
    fn classify(self) -> Incoming {
        match self {
            Self::Binary(bytes) => Incoming::Frame(Frame::Data(bytes)),
            Self::Text(text) => classify_text(text.as_str()),
            Self::Close(frame) => Incoming::Close(
                frame.map(|frame| (u16::from(frame.code), frame.reason.as_str().to_string())),
            ),
            Self::Ping(_) | Self::Pong(_) | Self::Frame(_) => Incoming::Ignore,
        }
    }
}

/// Why a [`bridge`] was told to stop early, and the close frame it sends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stop {
    /// The close code the other side receives.
    pub code: u16,
    /// What the other side shows the person.
    pub reason: String,
}

/// How one bridged connection ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BridgeEnd {
    /// Both sides sent everything and said end-of-file.
    Finished,
    /// The other side of the WebSocket closed it, with this code and reason.
    PeerClosed { code: u16, reason: String },
    /// The `stop` future fired; its close frame was sent.
    Stopped(Stop),
    /// A socket or the WebSocket failed.
    Failed(String),
}

/// What ended one direction of a bridge before both finished.
enum Interrupted {
    PeerClosed(u16, String),
    Failed(String),
}

/// Copy `tcp` to and from `socket` until both sides have finished, either
/// side fails or closes, or `stop` resolves.
///
/// The two directions run side by side: a writer blocked on a slow reader
/// in one direction never stops the other direction from draining, which
/// would deadlock a transfer that fills both buffers at once. Each
/// direction waits for its write before it reads again, so a slow reader
/// slows the writer down to its own pace through the WebSocket's and the
/// sockets' own flow control, and no more than one frame per direction is
/// held in memory.
///
/// On the way out it sends a close frame: normal when both sides finished,
/// [`CLOSE_BROKEN`] when a socket failed, and `stop`'s own code when it
/// fired. A close from the other side is answered by the WebSocket library.
pub async fn bridge<S, M, E>(
    tcp: tokio::net::TcpStream,
    socket: S,
    stop: impl Future<Output = Stop>,
) -> BridgeEnd
where
    S: futures_util::Stream<Item = Result<M, E>> + futures_util::Sink<M, Error = E> + Unpin,
    M: TunnelMessage,
    E: std::fmt::Display,
{
    let (mut sink, mut stream) = socket.split();
    let (mut tcp_read, mut tcp_write) = tcp.into_split();
    let outcome = {
        let upstream = async {
            let mut buffer = vec![0u8; MAX_FRAME_BYTES];
            loop {
                let read = tcp_read
                    .read(&mut buffer)
                    .await
                    .map_err(|error| Interrupted::Failed(format!("read: {error}")))?;
                let frame = if read == 0 {
                    Frame::Eof
                } else {
                    Frame::Data(Bytes::copy_from_slice(&buffer[..read]))
                };
                let done = frame == Frame::Eof;
                sink.send(M::from_frame(frame))
                    .await
                    .map_err(|error| Interrupted::Failed(format!("send: {error}")))?;
                if done {
                    return Ok::<(), Interrupted>(());
                }
            }
        };
        let downstream = async {
            loop {
                let Some(message) = stream.next().await else {
                    return Err(Interrupted::Failed(
                        "the tunnel ended without a close".into(),
                    ));
                };
                let message =
                    message.map_err(|error| Interrupted::Failed(format!("receive: {error}")))?;
                match message.classify() {
                    Incoming::Frame(Frame::Data(bytes)) => tcp_write
                        .write_all(&bytes)
                        .await
                        .map_err(|error| Interrupted::Failed(format!("write: {error}")))?,
                    Incoming::Frame(Frame::Eof) => {
                        // The socket may already be gone; its reader sees
                        // the end either way.
                        let _ = tcp_write.shutdown().await;
                        return Ok::<(), Interrupted>(());
                    }
                    Incoming::Close(frame) => {
                        let (code, reason) = frame.unwrap_or((CLOSE_NORMAL, String::new()));
                        return Err(Interrupted::PeerClosed(code, reason));
                    }
                    Incoming::Malformed(error) => {
                        return Err(Interrupted::Failed(error.to_string()));
                    }
                    Incoming::Ignore => {}
                }
            }
        };
        tokio::select! {
            result = async { tokio::try_join!(upstream, downstream) } => match result {
                Ok(_) => BridgeEnd::Finished,
                Err(Interrupted::PeerClosed(code, reason)) => BridgeEnd::PeerClosed { code, reason },
                Err(Interrupted::Failed(reason)) => BridgeEnd::Failed(reason),
            },
            stop = stop => BridgeEnd::Stopped(stop),
        }
    };
    let close = match &outcome {
        BridgeEnd::Finished => Some(M::close(CLOSE_NORMAL, "")),
        BridgeEnd::Stopped(stop) => Some(M::close(stop.code, &truncate_reason(&stop.reason))),
        BridgeEnd::Failed(reason) => Some(M::close(CLOSE_BROKEN, &truncate_reason(reason))),
        // The library has already answered the peer's close.
        BridgeEnd::PeerClosed { .. } => None,
    };
    if let Some(close) = close {
        // A peer that's gone can't take its close frame; the outcome stands.
        let _ = tokio::time::timeout(CLOSE_TIMEOUT, async {
            if sink.send(close).await.is_ok() {
                // Wait for the peer's own close, so neither side reads a
                // reset as an error.
                while let Some(Ok(message)) = stream.next().await {
                    if matches!(message.classify(), Incoming::Close(_)) {
                        break;
                    }
                }
            }
        })
        .await;
    }
    outcome
}

/// How long a bridge waits for the other side to answer its close frame.
const CLOSE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// A close frame's reason may hold at most 123 bytes.
fn truncate_reason(reason: &str) -> String {
    let mut end = reason.len().min(120);
    while !reason.is_char_boundary(end) {
        end -= 1;
    }
    reason[..end].to_string()
}

/// What `GET /v1/port-forward/{app}/{namespace}` answers: the instance a
/// tunnel to `port` would reach on this node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForwardTarget {
    /// The instance's id, such as `default__web-0`.
    pub instance: String,
    /// The port asked for, inside the instance.
    pub port: u16,
    /// When the instance started, in milliseconds since the Unix epoch, by
    /// the node's clock ([`generation_of`]). A later answer with another
    /// start is another instance under the same id.
    pub generation: u64,
}

/// An instance's start, created at `created` on this node's monotonic
/// clock, in milliseconds since the Unix epoch.
///
/// The wall clock is read once per process, and every start is placed
/// against that one reading, so the same instance gets the same answer every
/// time it's asked, even if the wall clock steps in between. A Bun restart
/// takes a new reading, but it ends every tunnel anyway.
pub fn generation_of(created: std::time::Instant) -> u64 {
    static EPOCH: std::sync::OnceLock<(std::time::Instant, std::time::Duration)> =
        std::sync::OnceLock::new();
    let (epoch, epoch_wall) = *EPOCH.get_or_init(|| {
        let wall = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        (std::time::Instant::now(), wall)
    });
    let wall = match created.checked_duration_since(epoch) {
        Some(after) => epoch_wall.saturating_add(after),
        None => epoch_wall.saturating_sub(epoch.duration_since(created)),
    };
    u64::try_from(wall.as_millis()).unwrap_or(u64::MAX)
}

/// One running or stopped instance, as [`choose_target`] needs it.
#[derive(Debug, Clone)]
pub struct Candidate {
    pub instance: String,
    pub running: bool,
    /// The instance's own address, when it has its own network namespace.
    pub container_ip: Option<Ipv4Addr>,
    /// The port the instance is published on, when it shares the node's
    /// network.
    pub host_port: Option<u16>,
    /// When the instance started, in milliseconds since the Unix epoch.
    pub generation: u64,
}

/// Why a node won't open a tunnel.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    /// Port 0 can't be connected to.
    #[error("port 0 can't be forwarded: name a port between 1 and 65535")]
    PortZero,
    /// Nothing of the app runs here.
    #[error("no running instance of {namespace}/{app} on this node")]
    NoRunningInstance { app: String, namespace: String },
    /// The instance named isn't one of this app's on this node, or isn't
    /// running.
    #[error("instance {instance:?} of {namespace}/{app} isn't running on this node")]
    InstanceNotRunning {
        app: String,
        namespace: String,
        instance: String,
    },
    /// The instance named is running, but it isn't the one the forward
    /// started with: it was replaced.
    #[error("instance {instance} was replaced since the forward started")]
    Replaced { instance: String },
    /// The instance shares the node's network, so the only port of its that
    /// can be reached is its own: anything else would be some other process
    /// on the node.
    #[error(
        "instance {instance} shares the node's network, so only its own port can be forwarded{}",
        app_port.map(|port| format!(" ({port})")).unwrap_or_else(|| ": the app declares none".to_string())
    )]
    HostNetworkPort {
        instance: String,
        app_port: Option<u16>,
    },
}

impl Refusal {
    /// The HTTP status a node answers this refusal with.
    pub fn status(&self) -> u16 {
        match self {
            Refusal::PortZero | Refusal::HostNetworkPort { .. } => 400,
            Refusal::NoRunningInstance { .. } | Refusal::InstanceNotRunning { .. } => 404,
            Refusal::Replaced { .. } => 410,
        }
    }
}

/// What a tunnel's node connects to: the instance, and the socket address
/// of the port asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    pub target: ForwardTarget,
    pub address: SocketAddr,
}

/// Whether `wanted` names `instance`, an instance of `app` in `namespace`.
/// A person may give the whole id (`default__web-0`), the id without its
/// namespace (`web-0`), or just the ordinal (`0`).
pub fn names_instance(instance: &str, app: &str, namespace: &str, wanted: &str) -> bool {
    instance == wanted
        || instance == format!("{namespace}__{wanted}")
        || instance == format!("{namespace}__{app}-{wanted}")
}

/// Pick the instance of `app` a tunnel to `port` reaches, and the address
/// to connect to.
///
/// With `wanted`, only that instance will do; with `generation` too, only
/// the same start of it. Without `wanted`, the running instance with the
/// lowest id, so the same command picks the same instance every time.
///
/// An instance with its own network namespace (runc) is reached at its own
/// address on any port: the namespace is the instance's, as it is for
/// `relish exec`. One that shares the node's network (a host app, or an
/// image app on a runtime without per-instance networking) is reached on
/// loopback, and only on its own `port`, mapped to the port it's published
/// on: any other loopback port is some other process on the node.
pub fn choose_target(
    candidates: &[Candidate],
    app: &str,
    namespace: &str,
    app_port: Option<u16>,
    wanted: Option<&str>,
    generation: Option<u64>,
    port: u16,
) -> Result<Resolved, Refusal> {
    if port == 0 {
        return Err(Refusal::PortZero);
    }
    let chosen = match wanted {
        Some(wanted) => candidates
            .iter()
            .find(|candidate| {
                candidate.running && names_instance(&candidate.instance, app, namespace, wanted)
            })
            .ok_or_else(|| Refusal::InstanceNotRunning {
                app: app.to_string(),
                namespace: namespace.to_string(),
                instance: wanted.to_string(),
            })?,
        None => candidates
            .iter()
            .filter(|candidate| candidate.running)
            .min_by(|left, right| left.instance.cmp(&right.instance))
            .ok_or_else(|| Refusal::NoRunningInstance {
                app: app.to_string(),
                namespace: namespace.to_string(),
            })?,
    };
    if let Some(generation) = generation
        && chosen.generation != generation
    {
        return Err(Refusal::Replaced {
            instance: chosen.instance.clone(),
        });
    }
    let address = match chosen.container_ip {
        Some(ip) => SocketAddr::new(IpAddr::V4(ip), port),
        None => match (app_port, chosen.host_port) {
            (Some(declared), Some(published)) if declared == port => {
                SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), published)
            }
            _ => {
                return Err(Refusal::HostNetworkPort {
                    instance: chosen.instance.clone(),
                    app_port,
                });
            }
        },
    };
    Ok(Resolved {
        target: ForwardTarget {
            instance: chosen.instance.clone(),
            port,
            generation: chosen.generation,
        },
        address,
    })
}

/// The query string of a tunnel or target request.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForwardQuery {
    /// The port inside the instance.
    pub port: Option<u16>,
    /// The instance to reach; any running one when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance: Option<String>,
    /// The start the instance must still have, from an earlier
    /// [`ForwardTarget`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eof_round_trips_as_a_text_frame() {
        let text = Frame::eof_text();
        assert_eq!(text, r#"{"type":"eof"}"#);
        assert_eq!(Frame::from_text(&text), Ok(Frame::Eof));
    }

    #[test]
    fn an_unknown_control_frame_is_refused() {
        for text in ["", "eof", r#"{"type":"close"}"#, r#"{"kind":"eof"}"#] {
            assert!(
                matches!(Frame::from_text(text), Err(FrameError::UnknownControl(_))),
                "{text:?}"
            );
        }
    }

    #[test]
    fn data_travels_as_binary_and_eof_as_text_in_both_libraries() {
        use axum::extract::ws::Message as Axum;
        use tokio_tungstenite::tungstenite::Message as Tungstenite;

        let data = Frame::Data(Bytes::from_static(b"\x00hello\xff"));
        let axum_data = Axum::from_frame(data.clone());
        assert!(matches!(&axum_data, Axum::Binary(bytes) if bytes.as_ref() == b"\x00hello\xff"));
        assert_eq!(axum_data.classify(), Incoming::Frame(data.clone()));
        let tungstenite_data = Tungstenite::from_frame(data.clone());
        assert!(tungstenite_data.is_binary());
        assert_eq!(tungstenite_data.classify(), Incoming::Frame(data));

        assert!(matches!(Axum::from_frame(Frame::Eof), Axum::Text(_)));
        assert_eq!(
            Axum::from_frame(Frame::Eof).classify(),
            Incoming::Frame(Frame::Eof)
        );
        assert!(Tungstenite::from_frame(Frame::Eof).is_text());
        assert_eq!(
            Tungstenite::from_frame(Frame::Eof).classify(),
            Incoming::Frame(Frame::Eof)
        );
    }

    #[test]
    fn close_frames_keep_their_code_and_reason() {
        use axum::extract::ws::Message as Axum;
        use tokio_tungstenite::tungstenite::Message as Tungstenite;

        assert_eq!(
            Axum::close(CLOSE_INSTANCE_GONE, "replaced").classify(),
            Incoming::Close(Some((CLOSE_INSTANCE_GONE, "replaced".into())))
        );
        assert_eq!(
            Tungstenite::close(CLOSE_INSTANCE_GONE, "replaced").classify(),
            Incoming::Close(Some((CLOSE_INSTANCE_GONE, "replaced".into())))
        );
        assert_eq!(Tungstenite::Close(None).classify(), Incoming::Close(None));
        assert_eq!(Tungstenite::Ping(Bytes::new()).classify(), Incoming::Ignore);
    }

    #[test]
    fn a_close_reason_fits_a_close_frame() {
        let long = "é".repeat(200);
        let reason = truncate_reason(&long);
        assert!(reason.len() <= 123);
        assert!(long.starts_with(&reason));
    }

    fn candidate(instance: &str, ip: Option<Ipv4Addr>, host_port: Option<u16>) -> Candidate {
        Candidate {
            instance: instance.to_string(),
            running: true,
            container_ip: ip,
            host_port,
            generation: 1_000_000,
        }
    }

    #[test]
    fn an_instance_with_its_own_network_is_reached_on_any_port() {
        let ip = Ipv4Addr::new(10, 0, 0, 7);
        let candidates = [candidate("default__web-0", Some(ip), Some(31000))];
        let resolved =
            choose_target(&candidates, "web", "default", Some(80), None, None, 9090).unwrap();
        assert_eq!(resolved.address, "10.0.0.7:9090".parse().unwrap());
        assert_eq!(resolved.target.instance, "default__web-0");
        assert_eq!(resolved.target.port, 9090);
    }

    #[test]
    fn a_host_network_instance_is_reached_only_on_its_own_port() {
        let candidates = [candidate("default__web-0", None, Some(31000))];
        let resolved =
            choose_target(&candidates, "web", "default", Some(80), None, None, 80).unwrap();
        assert_eq!(resolved.address, "127.0.0.1:31000".parse().unwrap());

        let refused = choose_target(&candidates, "web", "default", Some(80), None, None, 22);
        assert_eq!(
            refused,
            Err(Refusal::HostNetworkPort {
                instance: "default__web-0".into(),
                app_port: Some(80)
            })
        );
        assert_eq!(refused.unwrap_err().status(), 400);
        // Not even the published port by its own number: that is a node
        // port, not the app's.
        assert!(choose_target(&candidates, "web", "default", Some(80), None, None, 31000).is_err());
        // An app that declares no port has nothing to reach.
        assert!(matches!(
            choose_target(&candidates, "web", "default", None, None, None, 80),
            Err(Refusal::HostNetworkPort { app_port: None, .. })
        ));
    }

    #[test]
    fn without_a_name_the_lowest_running_instance_is_chosen() {
        let mut stopped = candidate("default__web-0", None, Some(1));
        stopped.running = false;
        let candidates = [
            candidate("default__web-2", None, Some(3)),
            stopped,
            candidate("default__web-1", None, Some(2)),
        ];
        let resolved =
            choose_target(&candidates, "web", "default", Some(80), None, None, 80).unwrap();
        assert_eq!(resolved.target.instance, "default__web-1");
    }

    #[test]
    fn an_instance_is_named_by_id_short_id_or_ordinal() {
        let candidates = [
            candidate("team__web-0", None, Some(1)),
            candidate("team__web-1", None, Some(2)),
        ];
        for wanted in ["team__web-1", "web-1", "1"] {
            let resolved =
                choose_target(&candidates, "web", "team", Some(80), Some(wanted), None, 80)
                    .unwrap();
            assert_eq!(resolved.target.instance, "team__web-1", "{wanted}");
        }
        let missing = choose_target(&candidates, "web", "team", Some(80), Some("7"), None, 80);
        assert!(matches!(missing, Err(Refusal::InstanceNotRunning { .. })));
        assert_eq!(missing.unwrap_err().status(), 404);
    }

    #[test]
    fn nothing_running_is_a_not_found() {
        let refused = choose_target(&[], "web", "default", Some(80), None, None, 80);
        assert!(matches!(refused, Err(Refusal::NoRunningInstance { .. })));
        assert_eq!(refused.unwrap_err().status(), 404);
        assert_eq!(
            choose_target(&[], "web", "default", Some(80), None, None, 0),
            Err(Refusal::PortZero)
        );
    }

    #[test]
    fn a_new_start_under_the_same_id_is_a_replacement() {
        let candidates = [candidate("default__web-0", None, Some(1))];
        let same = choose_target(
            &candidates,
            "web",
            "default",
            Some(80),
            Some("0"),
            Some(1_000_000),
            80,
        );
        assert!(same.is_ok());
        let replaced = choose_target(
            &candidates,
            "web",
            "default",
            Some(80),
            Some("0"),
            Some(999_000),
            80,
        );
        assert_eq!(
            replaced,
            Err(Refusal::Replaced {
                instance: "default__web-0".into()
            })
        );
        assert_eq!(replaced.unwrap_err().status(), 410);
    }

    #[test]
    fn an_instance_keeps_its_generation_however_often_it_is_asked() {
        let created = std::time::Instant::now() - std::time::Duration::from_secs(5);
        let first = generation_of(created);
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert_eq!(generation_of(created), first);
        let later = created + std::time::Duration::from_secs(3);
        assert_eq!(generation_of(later), first + 3_000);
    }

    /// A connected TCP pair on loopback.
    async fn tcp_pair() -> (tokio::net::TcpStream, tokio::net::TcpStream) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (client, accepted) =
            tokio::join!(tokio::net::TcpStream::connect(address), listener.accept());
        (client.unwrap(), accepted.unwrap().0)
    }

    /// A connected WebSocket pair on loopback, `tokio-tungstenite` on both
    /// ends.
    async fn websocket_pair() -> (
        tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
        tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
    ) {
        let (left, right) = tcp_pair().await;
        let (client, server) = tokio::join!(
            tokio_tungstenite::client_async("ws://tunnel/", left),
            tokio_tungstenite::accept_async(right)
        );
        (client.unwrap().0, server.unwrap())
    }

    /// Two bridges back to back: `local` ↔ bridge ↔ WebSocket ↔ bridge ↔
    /// `remote`. Returns the two application ends and the bridges' tasks.
    async fn tunnel() -> (
        tokio::net::TcpStream,
        tokio::net::TcpStream,
        tokio::task::JoinHandle<BridgeEnd>,
        tokio::task::JoinHandle<BridgeEnd>,
    ) {
        let (local, local_bridge) = tcp_pair().await;
        let (remote_bridge, remote) = tcp_pair().await;
        let (left, right) = websocket_pair().await;
        let near = tokio::spawn(bridge(local_bridge, left, std::future::pending()));
        let far = tokio::spawn(bridge(remote_bridge, right, std::future::pending()));
        (local, remote, near, far)
    }

    #[tokio::test]
    async fn a_half_close_carries_through_and_the_answer_still_arrives() {
        let (mut local, mut remote, near, far) = tunnel().await;
        local.write_all(b"request").await.unwrap();
        local.shutdown().await.unwrap();

        let mut request = Vec::new();
        remote.read_to_end(&mut request).await.unwrap();
        assert_eq!(request, b"request");
        remote.write_all(b"answer").await.unwrap();
        remote.shutdown().await.unwrap();

        let mut answer = Vec::new();
        local.read_to_end(&mut answer).await.unwrap();
        assert_eq!(answer, b"answer");
        assert_eq!(near.await.unwrap(), BridgeEnd::Finished);
        assert_eq!(far.await.unwrap(), BridgeEnd::Finished);
    }

    #[tokio::test]
    async fn both_directions_flow_at_once_without_deadlock() {
        let (local, remote, near, far) = tunnel().await;
        // Each side writes far more than any buffer holds before it reads,
        // so a bridge that served one direction at a time would stall.
        const SIZE: usize = 8 * 1024 * 1024;
        let pattern = |seed: u8| (0..SIZE).map(move |i| (i as u8).wrapping_mul(seed));
        let exchange = |mut stream: tokio::net::TcpStream, seed: u8| async move {
            let outgoing: Vec<u8> = pattern(seed).collect();
            let (mut read, mut write) = stream.split();
            let send = async {
                write.write_all(&outgoing).await.unwrap();
                write.shutdown().await.unwrap();
            };
            let receive = async {
                let mut incoming = Vec::new();
                read.read_to_end(&mut incoming).await.unwrap();
                incoming
            };
            tokio::join!(send, receive).1
        };
        let (from_remote, from_local) =
            tokio::time::timeout(std::time::Duration::from_secs(60), async {
                tokio::join!(exchange(local, 3), exchange(remote, 7))
            })
            .await
            .expect("a bidirectional transfer stalled");
        assert!(from_remote == pattern(7).collect::<Vec<_>>());
        assert!(from_local == pattern(3).collect::<Vec<_>>());
        assert_eq!(near.await.unwrap(), BridgeEnd::Finished);
        assert_eq!(far.await.unwrap(), BridgeEnd::Finished);
    }

    #[tokio::test]
    async fn a_stop_closes_the_tunnel_with_its_code_and_reason() {
        let (local, local_bridge) = tcp_pair().await;
        let (remote_bridge, _remote) = tcp_pair().await;
        let (left, right) = websocket_pair().await;
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let near = tokio::spawn(bridge(local_bridge, left, std::future::pending()));
        let far = tokio::spawn(bridge(remote_bridge, right, async move {
            let _ = stop_rx.await;
            Stop {
                code: CLOSE_INSTANCE_GONE,
                reason: "instance default__web-0 was replaced".into(),
            }
        }));
        stop_tx.send(()).unwrap();
        assert_eq!(
            near.await.unwrap(),
            BridgeEnd::PeerClosed {
                code: CLOSE_INSTANCE_GONE,
                reason: "instance default__web-0 was replaced".into()
            }
        );
        assert!(matches!(far.await.unwrap(), BridgeEnd::Stopped(_)));
        // The local application sees its connection end.
        let mut local = local;
        let mut rest = Vec::new();
        let _ = local.read_to_end(&mut rest).await;
        assert!(rest.is_empty());
    }

    #[tokio::test]
    async fn a_reset_on_the_far_side_ends_the_connection_on_both() {
        let (mut local, remote, near, far) = tunnel().await;
        // Close with unread data pending sends a reset.
        remote.set_zero_linger().unwrap();
        drop(remote);
        let mut rest = Vec::new();
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            local.read_to_end(&mut rest),
        )
        .await
        .expect("the local end never saw the far side go");
        // Both bridges end: neither task outlives its connection.
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            near.await.unwrap();
            far.await.unwrap();
        })
        .await
        .expect("a bridge outlived its connection");
    }
}
