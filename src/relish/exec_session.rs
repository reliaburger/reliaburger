//! The client side of a streaming exec: `relish exec` with output as it
//! comes, `-i` for stdin and `-t` for a terminal (#710).
//!
//! [`drive`] copies between a session's WebSocket and local streams until
//! the remote command exits. It's generic over the socket and the streams,
//! so tests drive it with in-memory ones. [`run`] wires it to the real
//! terminal: raw mode for `-t`, window-size changes, and Ctrl-C.

use std::future::Future;

use futures_util::{Sink, SinkExt, Stream, StreamExt};
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};

use super::RelishError;
use crate::bun::exec_wire::{
    self, ClientControl, STDERR, STDIN, STDIN_CHUNK, STDOUT, ServerControl,
};
use crate::grill::exec_stream::TerminalSize;

/// How a session ended, as far as the client is concerned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionOutcome {
    /// The remote command exited with this code, or a signal killed it.
    Exited(Option<i32>),
    /// The person interrupted `relish` (Ctrl-C without a terminal), which
    /// ended the session and killed the command.
    Interrupted,
    /// The node couldn't start the command at all: nothing of it ran
    /// (#2830).
    NotStarted(crate::grill::StartFailure),
}

impl SessionOutcome {
    /// The exit code `relish` exits with: the command's own, 130 after an
    /// interrupt (as a shell reports SIGINT), 1 for a command a signal
    /// killed, whose signal the node doesn't report, and 127 or 126 for a
    /// command that couldn't start, as a shell says "not found" and "can't
    /// run".
    pub fn exit_code(&self) -> u8 {
        match self {
            SessionOutcome::Exited(Some(code)) => u8::try_from(*code).unwrap_or(1),
            SessionOutcome::Exited(None) => 1,
            SessionOutcome::Interrupted => 130,
            SessionOutcome::NotStarted(failure) => failure.shell_exit_code(),
        }
    }
}

/// Copy between `socket` and the local streams until the session ends.
///
/// `stdin` carries local input, and is `None` when the person didn't ask
/// for `-i`; its end is the end of input. `terminal` says
/// the session has one: end of local input then isn't sent on, as the
/// terminal's own Ctrl-D byte is how a person ends input there. `resizes`
/// carries the local terminal's new sizes. `interrupt` resolving ends the
/// session from this side.
pub async fn drive<S, O, E>(
    socket: S,
    stdin: Option<mpsc::Receiver<Vec<u8>>>,
    terminal: bool,
    mut stdout: O,
    mut stderr: E,
    mut resizes: mpsc::Receiver<TerminalSize>,
    interrupt: impl Future<Output = ()>,
) -> Result<SessionOutcome, RelishError>
where
    S: Stream<Item = Result<Message, WsError>> + Sink<Message, Error = WsError> + Unpin,
    O: AsyncWrite + Unpin,
    E: AsyncWrite + Unpin,
{
    let (sink, mut messages) = socket.split();
    // Stdin and control messages go out from their own future, so a send
    // the node isn't taking yet (it's waiting for the command to read)
    // never stops this loop reading the command's output. Otherwise a big
    // input through a filter (`cat`) would wait on output nobody reads.
    let (controls, control_queue) = mpsc::channel::<Message>(4);
    let writer = write_input(sink, stdin, control_queue, terminal);
    tokio::pin!(writer);
    let mut writing = true;
    tokio::pin!(interrupt);
    let failure = |error: WsError| RelishError::WebSocket(error.to_string());
    let outcome = loop {
        tokio::select! {
            message = messages.next() => {
                let message = match message {
                    None => break Err(ended_without_exit()),
                    Some(Err(error)) => break Err(failure(error)),
                    Some(Ok(message)) => message,
                };
                match message {
                    Message::Binary(bytes) => match exec_wire::split_data(&bytes) {
                        Some((STDOUT, data)) => write_out(&mut stdout, data).await?,
                        Some((STDERR, data)) => write_out(&mut stderr, data).await?,
                        _ => {}
                    },
                    Message::Text(text) => match serde_json::from_str::<ServerControl>(&text) {
                        Ok(ServerControl::Started { .. }) => {}
                        Ok(ServerControl::Exit { code }) => break Ok(SessionOutcome::Exited(code)),
                        Ok(ServerControl::NotStarted(failure)) => {
                            break Ok(SessionOutcome::NotStarted(failure));
                        }
                        Ok(ServerControl::Error { message }) => {
                            break Err(RelishError::WebSocket(message));
                        }
                        Err(error) => {
                            break Err(RelishError::WebSocket(format!(
                                "the node sent a control message relish can't read: {error}"
                            )));
                        }
                    },
                    Message::Close(_) => break Err(ended_without_exit()),
                    _ => {}
                }
            }
            written = &mut writer, if writing => {
                writing = false;
                if let Err(error) = written {
                    break Err(failure(error));
                }
            }
            size = resizes.recv() => {
                if let Some(TerminalSize { rows, cols }) = size {
                    // A full queue drops this size; the next one wins.
                    let _ = controls.try_send(control(&ClientControl::Resize { rows, cols }));
                }
            }
            () = &mut interrupt => {
                // The writer sends the close ahead of any stdin, then stops.
                if controls.try_send(Message::Close(None)).is_ok() && writing {
                    let _ = tokio::time::timeout(CLOSE_TIMEOUT, &mut writer).await;
                }
                break Ok(SessionOutcome::Interrupted);
            }
        }
    };
    let _ = stdout.flush().await;
    let _ = stderr.flush().await;
    outcome
}

/// How long an interrupted session waits for its close to go out.
const CLOSE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// Send local stdin, then its end, and control messages to the node until
/// a close goes out or the node goes. Control messages go first.
async fn write_input<K>(
    mut sink: K,
    mut stdin: Option<mpsc::Receiver<Vec<u8>>>,
    mut controls: mpsc::Receiver<Message>,
    terminal: bool,
) -> Result<(), WsError>
where
    K: Sink<Message, Error = WsError> + Unpin,
{
    loop {
        let chunk = async {
            match stdin.as_mut() {
                Some(input) => input.recv().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            message = controls.recv() => {
                let Some(message) = message else { return Ok(()) };
                let closing = matches!(message, Message::Close(_));
                sink.send(message).await?;
                if closing {
                    return Ok(());
                }
            }
            chunk = chunk => match chunk {
                Some(bytes) => {
                    sink.send(Message::Binary(exec_wire::data_message(STDIN, &bytes).into())).await?;
                }
                None => {
                    stdin = None;
                    if !terminal {
                        sink.send(control(&ClientControl::StdinEof)).await?;
                    }
                }
            },
        }
    }
}

async fn write_out<W: AsyncWrite + Unpin>(out: &mut W, data: &[u8]) -> Result<(), RelishError> {
    out.write_all(data)
        .await
        .and(out.flush().await)
        .map_err(|error| {
            RelishError::WebSocket(format!("can't write the command's output: {error}"))
        })
}

fn control(message: &ClientControl) -> Message {
    Message::Text(serde_json::to_string(message).unwrap_or_default().into())
}

fn ended_without_exit() -> RelishError {
    RelishError::WebSocket("the node ended the session without the command's exit code".to_string())
}

/// Puts the local terminal in raw mode and restores it when dropped, on
/// every way out: a return, an error or a panic. In raw mode every key
/// press, Ctrl-C and Ctrl-D included, goes to the remote terminal as a
/// byte, and the remote one does the echoing and line editing.
pub struct RawTerminal(());

impl RawTerminal {
    /// Switch the local terminal to raw mode.
    pub fn enable() -> Result<RawTerminal, RelishError> {
        crossterm::terminal::enable_raw_mode().map_err(|error| RelishError::InvalidFlag {
            flag: "tty".to_string(),
            reason: format!("can't put the terminal in raw mode: {error}"),
        })?;
        Ok(RawTerminal(()))
    }
}

impl Drop for RawTerminal {
    fn drop(&mut self) {
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

/// The local terminal's size, or 24 by 80 when it can't be read.
pub fn local_terminal_size() -> TerminalSize {
    terminal_size_or_default(crossterm::terminal::size())
}

/// `crossterm`'s `(cols, rows)` as a [`TerminalSize`]. A terminal that
/// reports a zero dimension hasn't been given a size (a pseudo-terminal
/// opened by a script, a serial console), and a 1-by-1 remote terminal is
/// no use to anyone, so that's 24 by 80 too.
fn terminal_size_or_default(size: std::io::Result<(u16, u16)>) -> TerminalSize {
    match size {
        Ok((cols, rows)) if cols > 0 && rows > 0 => TerminalSize { rows, cols },
        Ok(_) | Err(_) => TerminalSize::DEFAULT,
    }
}

/// Run one session against the real terminal.
///
/// With `terminal`, size changes of the local terminal are sent on, and
/// with `stdin` as well it goes into raw mode for the session's life.
/// Otherwise Ctrl-C ends the session (and the remote command) and
/// `relish` exits 130.
pub async fn run<S>(socket: S, stdin: bool, terminal: bool) -> Result<SessionOutcome, RelishError>
where
    S: Stream<Item = Result<Message, WsError>> + Sink<Message, Error = WsError> + Unpin,
{
    let (resize_tx, resizes) = mpsc::channel(4);
    // Raw mode only when keys go to the remote terminal: with `-t` alone,
    // Ctrl-C must still reach `relish` to end the session.
    let raw = terminal && stdin;
    let _raw = if raw {
        Some(RawTerminal::enable()?)
    } else {
        None
    };
    let watcher = terminal.then(|| tokio::spawn(watch_window_size(resize_tx)));
    let interrupt = async move {
        if raw {
            // Raw mode turns Ctrl-C into a byte for the remote terminal;
            // only a signal from outside ends the session here.
            let _ = wait_for_termination().await;
        } else {
            let _ = tokio::signal::ctrl_c().await;
        }
    };
    let outcome = drive(
        socket,
        stdin.then(read_stdin),
        terminal,
        tokio::io::stdout(),
        tokio::io::stderr(),
        resizes,
        interrupt,
    )
    .await;
    if let Some(watcher) = watcher {
        watcher.abort();
    }
    outcome
}

/// Read local stdin on a thread of its own, in chunks.
///
/// Not Tokio's `stdin`, which reads on the runtime's blocking pool: the
/// runtime waits for that read when `relish` exits, and a person at a
/// terminal who isn't typing never finishes it. A plain thread doesn't
/// hold the process up.
fn read_stdin() -> mpsc::Receiver<Vec<u8>> {
    use std::io::Read;
    let (chunks, receiver) = mpsc::channel(4);
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        let mut buffer = vec![0u8; STDIN_CHUNK];
        loop {
            match stdin.read(&mut buffer) {
                Ok(0) => return,
                Ok(read) => {
                    if chunks.blocking_send(buffer[..read].to_vec()).is_err() {
                        return;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => return,
            }
        }
    });
    receiver
}

/// Send the terminal's size whenever it changes.
async fn watch_window_size(sizes: mpsc::Sender<TerminalSize>) {
    use tokio::signal::unix::{SignalKind, signal};
    let Ok(mut changes) = signal(SignalKind::window_change()) else {
        return;
    };
    while changes.recv().await.is_some() {
        if sizes.send(local_terminal_size()).await.is_err() {
            return;
        }
    }
}

/// Wait for SIGTERM or SIGHUP: someone closing the terminal or killing
/// `relish`. Ending the session then restores the terminal on the way out.
async fn wait_for_termination() -> std::io::Result<()> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut terminate = signal(SignalKind::terminate())?;
    let mut hangup = signal(SignalKind::hangup())?;
    tokio::select! {
        _ = terminate.recv() => {}
        _ = hangup.recv() => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A pseudo-terminal nobody sized reports 0 by 0, which reached the
    /// remote shell as a 1-by-1 terminal (`stty size` said `1 1`).
    #[test]
    fn an_unsized_terminal_counts_as_24_by_80() {
        assert_eq!(terminal_size_or_default(Ok((0, 0))), TerminalSize::DEFAULT);
        assert_eq!(
            terminal_size_or_default(Ok((120, 0))),
            TerminalSize::DEFAULT
        );
        assert_eq!(
            terminal_size_or_default(Err(std::io::Error::other("no tty"))),
            TerminalSize::DEFAULT
        );
        assert_eq!(
            terminal_size_or_default(Ok((120, 40))),
            TerminalSize {
                rows: 40,
                cols: 120
            }
        );
    }

    #[test]
    fn exit_codes_pass_through_and_the_rest_are_named() {
        assert_eq!(SessionOutcome::Exited(Some(0)).exit_code(), 0);
        assert_eq!(SessionOutcome::Exited(Some(42)).exit_code(), 42);
        assert_eq!(SessionOutcome::Exited(Some(300)).exit_code(), 1);
        assert_eq!(SessionOutcome::Exited(None).exit_code(), 1);
        assert_eq!(SessionOutcome::Interrupted.exit_code(), 130);
    }

    type ServerSocket = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;

    /// A fake node: accepts one session and hands its socket to the test.
    async fn fake_node() -> (
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        ServerSocket,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let accept = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            tokio_tungstenite::accept_async(stream).await.unwrap()
        });
        let (client, _) = tokio_tungstenite::connect_async(format!("ws://{address}/"))
            .await
            .unwrap();
        (client, accept.await.unwrap())
    }

    fn server_control(control: &ServerControl) -> Message {
        Message::Text(serde_json::to_string(control).unwrap().into())
    }

    async fn next_client_message(server: &mut ServerSocket) -> Message {
        tokio::time::timeout(std::time::Duration::from_secs(10), server.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
    }

    #[tokio::test]
    async fn output_is_split_onto_stdout_and_stderr_and_the_exit_code_ends_it() {
        let (client, mut server) = fake_node().await;
        let (_resize_tx, resizes) = mpsc::channel(1);
        let node = tokio::spawn(async move {
            server
                .send(server_control(&ServerControl::Started {
                    instance: "default__web-0".into(),
                    node: "node-1".into(),
                }))
                .await
                .unwrap();
            server
                .send(Message::Binary(
                    exec_wire::data_message(STDOUT, b"out\n").into(),
                ))
                .await
                .unwrap();
            server
                .send(Message::Binary(
                    exec_wire::data_message(STDERR, b"err\n").into(),
                ))
                .await
                .unwrap();
            server
                .send(server_control(&ServerControl::Exit { code: Some(3) }))
                .await
                .unwrap();
            server
        });
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let outcome = drive(
            client,
            None,
            false,
            &mut stdout,
            &mut stderr,
            resizes,
            std::future::pending(),
        )
        .await
        .unwrap();
        assert_eq!(outcome, SessionOutcome::Exited(Some(3)));
        assert_eq!(stdout, b"out\n");
        assert_eq!(stderr, b"err\n");
        node.await.unwrap();
    }

    #[tokio::test]
    async fn piped_stdin_is_sent_then_its_end() {
        let (client, mut server) = fake_node().await;
        let (_resize_tx, resizes) = mpsc::channel(1);
        let node = tokio::spawn(async move {
            let mut received = Vec::new();
            loop {
                match next_client_message(&mut server).await {
                    Message::Binary(bytes) => {
                        let (stream, data) = exec_wire::split_data(&bytes).unwrap();
                        assert_eq!(stream, STDIN);
                        received.extend_from_slice(data);
                    }
                    Message::Text(text) => {
                        assert_eq!(
                            serde_json::from_str::<ClientControl>(&text).unwrap(),
                            ClientControl::StdinEof
                        );
                        break;
                    }
                    other => panic!("unexpected {other:?}"),
                }
            }
            server
                .send(server_control(&ServerControl::Exit { code: Some(0) }))
                .await
                .unwrap();
            received
        });
        let (input_tx, input) = mpsc::channel(1);
        input_tx.send(b"piped input".to_vec()).await.unwrap();
        drop(input_tx);
        let outcome = drive(
            client,
            Some(input),
            false,
            Vec::new(),
            Vec::new(),
            resizes,
            std::future::pending(),
        )
        .await
        .unwrap();
        assert_eq!(outcome, SessionOutcome::Exited(Some(0)));
        assert_eq!(node.await.unwrap(), b"piped input");
    }

    #[tokio::test]
    async fn a_terminal_sends_resizes_and_never_an_end_of_input() {
        let (client, mut server) = fake_node().await;
        let (resize_tx, resizes) = mpsc::channel(1);
        resize_tx
            .send(TerminalSize {
                rows: 40,
                cols: 120,
            })
            .await
            .unwrap();
        let node = tokio::spawn(async move {
            let mut seen = Vec::new();
            loop {
                match next_client_message(&mut server).await {
                    Message::Text(text) => {
                        let control: ClientControl = serde_json::from_str(&text).unwrap();
                        let resized = matches!(control, ClientControl::Resize { .. });
                        seen.push(control);
                        if resized {
                            break;
                        }
                    }
                    Message::Binary(_) => {}
                    other => panic!("unexpected {other:?}"),
                }
            }
            // Give a stray end-of-input the time to arrive before exiting.
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            server
                .send(server_control(&ServerControl::Exit { code: Some(0) }))
                .await
                .unwrap();
            while let Some(Ok(message)) = server.next().await {
                if let Message::Text(text) = message {
                    seen.push(serde_json::from_str(&text).unwrap());
                }
            }
            seen
        });
        let (input_tx, input) = mpsc::channel(1);
        input_tx.send(b"ls\r".to_vec()).await.unwrap();
        drop(input_tx);
        let outcome = drive(
            client,
            Some(input),
            true,
            Vec::new(),
            Vec::new(),
            resizes,
            std::future::pending(),
        )
        .await
        .unwrap();
        assert_eq!(outcome, SessionOutcome::Exited(Some(0)));
        let seen = node.await.unwrap();
        assert!(seen.contains(&ClientControl::Resize {
            rows: 40,
            cols: 120
        }));
        assert!(!seen.contains(&ClientControl::StdinEof), "{seen:?}");
    }

    /// The node writes a lot of output before it reads any stdin, as a
    /// filter does once its pipes are full. The client must keep reading
    /// output while its own stdin waits, or both ends wait for ever.
    #[tokio::test]
    async fn output_keeps_flowing_while_stdin_waits_for_the_node() {
        const SIZE: usize = 32 * 1024 * 1024;
        let (client, mut server) = fake_node().await;
        let (_resize_tx, resizes) = mpsc::channel(1);
        let node = tokio::spawn(async move {
            let chunk = vec![b'o'; 64 * 1024];
            for _ in 0..SIZE / chunk.len() {
                server
                    .send(Message::Binary(
                        exec_wire::data_message(STDOUT, &chunk).into(),
                    ))
                    .await
                    .unwrap();
            }
            let mut received = 0;
            loop {
                match next_client_message(&mut server).await {
                    Message::Binary(bytes) => received += bytes.len() - 1,
                    Message::Text(_) => break,
                    other => panic!("unexpected {other:?}"),
                }
            }
            server
                .send(server_control(&ServerControl::Exit { code: Some(0) }))
                .await
                .unwrap();
            received
        });
        let (input_tx, input) = mpsc::channel(4);
        tokio::spawn(async move {
            let chunk = vec![b'i'; STDIN_CHUNK];
            for _ in 0..SIZE / STDIN_CHUNK {
                if input_tx.send(chunk.clone()).await.is_err() {
                    return;
                }
            }
        });
        let mut stdout = Vec::new();
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            drive(
                client,
                Some(input),
                false,
                &mut stdout,
                Vec::new(),
                resizes,
                std::future::pending(),
            ),
        )
        .await
        .expect("the client and the node waited for each other")
        .unwrap();
        assert_eq!(outcome, SessionOutcome::Exited(Some(0)));
        assert_eq!(stdout.len(), SIZE);
        assert_eq!(node.await.unwrap(), SIZE);
    }

    #[tokio::test]
    async fn an_interrupt_closes_the_session() {
        let (client, mut server) = fake_node().await;
        let (_resize_tx, resizes) = mpsc::channel(1);
        let outcome = drive(
            client,
            None,
            false,
            Vec::new(),
            Vec::new(),
            resizes,
            std::future::ready(()),
        )
        .await
        .unwrap();
        assert_eq!(outcome, SessionOutcome::Interrupted);
        assert!(matches!(
            next_client_message(&mut server).await,
            Message::Close(_)
        ));
    }

    /// A command the node couldn't start ends the session as not started,
    /// with the errno, and relish exits as a shell would: 127 for a
    /// command that isn't there, 126 for one it can't run (#2830, #2816).
    #[tokio::test]
    async fn a_command_the_node_could_not_start_is_not_started_and_exits_like_a_shell() {
        let (client, mut server) = fake_node().await;
        let (_resize_tx, resizes) = mpsc::channel(1);
        let missing = crate::grill::StartFailure::from_errno(nix::libc::ENOENT);
        server
            .send(server_control(&ServerControl::NotStarted(missing.clone())))
            .await
            .unwrap();
        let outcome = drive(
            client,
            None,
            false,
            Vec::new(),
            Vec::new(),
            resizes,
            std::future::pending(),
        )
        .await
        .unwrap();
        assert_eq!(outcome, SessionOutcome::NotStarted(missing.clone()));
        assert_eq!(outcome.exit_code(), 127);
        let unexecutable = crate::grill::StartFailure::from_errno(nix::libc::EACCES);
        assert_eq!(SessionOutcome::NotStarted(unexecutable).exit_code(), 126);
    }

    #[tokio::test]
    async fn a_node_error_is_an_error() {
        let (client, mut server) = fake_node().await;
        let (_resize_tx, resizes) = mpsc::channel(1);
        server
            .send(server_control(&ServerControl::Error {
                message: "exec session idle for 30 minutes".into(),
            }))
            .await
            .unwrap();
        let error = drive(
            client,
            None,
            false,
            Vec::new(),
            Vec::new(),
            resizes,
            std::future::pending(),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("idle"), "{error}");
    }
}
