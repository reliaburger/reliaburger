//! A home's `btrfs send`, framed as it streams (#2114).
//!
//! The process's stdout is read in pieces and each piece framed
//! ([`super::frame::FrameEncoder`]); the trailer goes out only once the
//! process has exited cleanly. A send that fails, or a body the standby
//! stops reading, ends without a trailer, and the process dies with the
//! stream (`kill_on_drop`).

use std::io;
use std::process::Stdio;

use futures_util::Stream;
use futures_util::StreamExt;
use tokio::process::{Child, Command};
use tokio_util::io::ReaderStream;

use super::frame::FrameEncoder;

/// A send under way: the process, its stdout and the framing so far.
struct Streaming {
    child: Child,
    stdout: ReaderStream<tokio::process::ChildStdout>,
    encoder: FrameEncoder,
}

enum Sending {
    // Boxed: the process and its reader are far larger than `Done`.
    Streaming(Box<Streaming>),
    Done,
}

/// Run `btrfs` with `args` (a `send`) and stream its output framed.
pub fn framed_send(args: &[String]) -> io::Result<impl Stream<Item = io::Result<Vec<u8>>> + use<>> {
    framed_output("btrfs", args)
}

/// Run `program` with `args` and stream its stdout framed, ending with the
/// trailer only if it exits cleanly.
pub fn framed_output(
    program: &str,
    args: &[String],
) -> io::Result<impl Stream<Item = io::Result<Vec<u8>>> + use<>> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("the send has no stdout"))?;
    let start = Sending::Streaming(Box::new(Streaming {
        child,
        stdout: ReaderStream::new(stdout),
        encoder: FrameEncoder::new(),
    }));
    Ok(futures_util::stream::unfold(start, |sending| async move {
        let Sending::Streaming(mut streaming) = sending else {
            return None;
        };
        match streaming.stdout.next().await {
            Some(Ok(piece)) => {
                let framed = streaming.encoder.frame(&piece);
                Some((Ok(framed), Sending::Streaming(streaming)))
            }
            Some(Err(error)) => Some((Err(error), Sending::Done)),
            None => {
                let Streaming { child, encoder, .. } = *streaming;
                let finished = child.wait_with_output().await;
                let ended = match finished {
                    Ok(output) if output.status.success() => Ok(encoder.trailer().0),
                    Ok(output) => Err(io::Error::other(format!(
                        "the send failed: {}",
                        String::from_utf8_lossy(&output.stderr).trim()
                    ))),
                    Err(error) => Err(error),
                };
                Some((ended, Sending::Done))
            }
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::standby::frame::Deframer;
    use std::io::Read;

    async fn collect(
        stream: impl Stream<Item = io::Result<Vec<u8>>>,
    ) -> (Vec<u8>, Option<io::Error>) {
        let mut stream = std::pin::pin!(stream);
        let mut bytes = Vec::new();
        while let Some(piece) = stream.next().await {
            match piece {
                Ok(piece) => bytes.extend(piece),
                Err(error) => return (bytes, Some(error)),
            }
        }
        (bytes, None)
    }

    #[tokio::test]
    async fn a_clean_exit_ends_with_the_trailer() {
        let stream = framed_output("sh", &["-c".into(), "printf hello".into()]).unwrap();
        let (framed, error) = collect(stream).await;
        assert!(error.is_none());
        let mut deframer = Deframer::new(&framed[..]);
        let mut out = Vec::new();
        deframer.read_to_end(&mut out).unwrap();
        assert_eq!(out, b"hello");
        assert_eq!(deframer.finish().unwrap().bytes, 5);
    }

    #[tokio::test]
    async fn a_failed_send_ends_without_a_trailer() {
        let stream = framed_output(
            "sh",
            &["-c".into(), "printf part; echo broke >&2; exit 3".into()],
        )
        .unwrap();
        let (framed, error) = collect(stream).await;
        let error = error.unwrap().to_string();
        assert!(error.contains("broke"), "{error}");
        let mut deframer = Deframer::new(&framed[..]);
        let mut out = Vec::new();
        let _ = deframer.read_to_end(&mut out);
        assert!(deframer.finish().is_err());
    }
}
