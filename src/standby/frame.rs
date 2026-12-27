//! The framing a standby copy travels in (#2114): a `btrfs send` stream cut
//! into length-prefixed chunks, ending with the SHA-256 and length of every
//! byte before it.
//!
//! ```text
//! [u32 len > 0][len bytes] ... [u32 0][32-byte SHA-256][u64 total bytes]
//! ```
//!
//! Integers are big-endian. HTTP has no reliable way to send a digest after
//! a body it streams, and a connection that drops mid-body can look like a
//! body that ended; the trailer makes both impossible to miss. The standby
//! pipes the chunks into `btrfs receive` as they arrive and checks the
//! trailer at the end ([`Deframer`]): a stream that's cut short, altered or
//! padded never counts, and the receive it fed is thrown away.

use std::io::{self, Read, Write};

use sha2::{Digest, Sha256};

/// The largest chunk a sender writes, and a receiver accepts.
pub const MAX_CHUNK: usize = 1 << 20;

/// Why a framed stream was refused.
#[derive(Debug, thiserror::Error)]
pub enum FrameError {
    /// It ended before its trailer.
    #[error("the stream ended after {0} bytes, before its trailer")]
    Truncated(u64),
    /// A chunk longer than [`MAX_CHUNK`].
    #[error("a chunk of {0} bytes is longer than the most a sender writes")]
    Oversized(u32),
    /// The trailer's digest doesn't match the bytes.
    #[error("the stream's SHA-256 doesn't match its trailer")]
    Digest,
    /// The trailer's length doesn't match the bytes.
    #[error("the trailer says {expected} bytes and {received} arrived")]
    Length {
        /// What the trailer says.
        expected: u64,
        /// What arrived.
        received: u64,
    },
    /// Reading or writing failed.
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// Frames a stream one piece at a time, for a sender that hands each
/// piece on as it goes (an HTTP body).
#[derive(Default)]
pub struct FrameEncoder {
    hasher: Sha256,
    total: u64,
}

impl FrameEncoder {
    /// A new stream.
    pub fn new() -> Self {
        Self::default()
    }

    /// `bytes` as frames of at most [`MAX_CHUNK`]. An empty slice frames
    /// to nothing: a zero length is the trailer's mark.
    pub fn frame(&mut self, bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(bytes.len() + 4 * bytes.len().div_ceil(MAX_CHUNK));
        for chunk in bytes.chunks(MAX_CHUNK) {
            // `chunks` never yields more than MAX_CHUNK (1 MiB), which fits
            // a u32.
            let len = chunk.len() as u32;
            out.extend_from_slice(&len.to_be_bytes());
            out.extend_from_slice(chunk);
            self.hasher.update(chunk);
            self.total += chunk.len() as u64;
        }
        out
    }

    /// The trailer, with the digest and length it carries.
    pub fn trailer(self) -> (Vec<u8>, [u8; 32], u64) {
        let digest: [u8; 32] = self.hasher.finalize().into();
        let mut out = Vec::with_capacity(4 + 32 + 8);
        out.extend_from_slice(&0u32.to_be_bytes());
        out.extend_from_slice(&digest);
        out.extend_from_slice(&self.total.to_be_bytes());
        (out, digest, self.total)
    }
}

/// Writes a stream as frames.
pub struct Framer<W: Write> {
    out: W,
    encoder: FrameEncoder,
}

impl<W: Write> Framer<W> {
    /// Frames written to `out`.
    pub fn new(out: W) -> Self {
        Self {
            out,
            encoder: FrameEncoder::new(),
        }
    }

    /// Frame `bytes`, in chunks of at most [`MAX_CHUNK`].
    pub fn write_chunk(&mut self, bytes: &[u8]) -> io::Result<()> {
        let framed = self.encoder.frame(bytes);
        self.out.write_all(&framed)
    }

    /// Write the trailer, and hand back the writer, the digest and the
    /// length.
    pub fn finish(mut self) -> io::Result<(W, [u8; 32], u64)> {
        let (trailer, digest, total) = self.encoder.trailer();
        self.out.write_all(&trailer)?;
        self.out.flush()?;
        Ok((self.out, digest, total))
    }
}

/// Frame everything `input` yields into a new buffer: for tests, and for
/// senders whose whole stream is small.
pub fn frame_all(mut input: impl Read) -> io::Result<Vec<u8>> {
    let mut framer = Framer::new(Vec::new());
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let read = input.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        framer.write_chunk(&buffer[..read])?;
    }
    Ok(framer.finish()?.0)
}

/// What a finished, checked stream held.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Checked {
    /// Its SHA-256.
    pub digest: [u8; 32],
    /// Its length.
    pub bytes: u64,
}

/// Reads frames from `input` and yields the stream's bytes, as a
/// [`Read`], so it can be copied straight into `btrfs receive`. It hands
/// out each chunk's bytes before the trailer can be checked: the caller
/// must call [`Deframer::finish`] and throw away whatever it fed on an
/// error.
pub struct Deframer<R: Read> {
    input: R,
    hasher: Sha256,
    total: u64,
    /// Bytes of the current chunk not handed out yet.
    left: usize,
    /// The trailer, once read.
    trailer: Option<([u8; 32], u64)>,
}

impl<R: Read> Deframer<R> {
    /// Frames read from `input`.
    pub fn new(input: R) -> Self {
        Self {
            input,
            hasher: Sha256::new(),
            total: 0,
            left: 0,
            trailer: None,
        }
    }

    fn read_exact_or_truncated(&mut self, buffer: &mut [u8]) -> io::Result<()> {
        let total = self.total;
        self.input.read_exact(buffer).map_err(|error| {
            if error.kind() == io::ErrorKind::UnexpectedEof {
                io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    FrameError::Truncated(total).to_string(),
                )
            } else {
                error
            }
        })
    }

    /// Read the stream to its end without keeping it, then check it.
    pub fn finish(mut self) -> Result<Checked, FrameError> {
        io::copy(&mut self, &mut io::sink()).map_err(|error| {
            if error.kind() == io::ErrorKind::UnexpectedEof {
                FrameError::Truncated(self.total)
            } else {
                FrameError::Io(error)
            }
        })?;
        let Some((digest, expected)) = self.trailer else {
            return Err(FrameError::Truncated(self.total));
        };
        if expected != self.total {
            return Err(FrameError::Length {
                expected,
                received: self.total,
            });
        }
        let actual: [u8; 32] = self.hasher.finalize().into();
        if actual != digest {
            return Err(FrameError::Digest);
        }
        Ok(Checked {
            digest,
            bytes: expected,
        })
    }
}

impl<R: Read> Read for Deframer<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.trailer.is_some() || buffer.is_empty() {
            return Ok(0);
        }
        if self.left == 0 {
            let mut len = [0u8; 4];
            self.read_exact_or_truncated(&mut len)?;
            let len = u32::from_be_bytes(len);
            if len == 0 {
                let mut digest = [0u8; 32];
                let mut total = [0u8; 8];
                self.read_exact_or_truncated(&mut digest)?;
                self.read_exact_or_truncated(&mut total)?;
                self.trailer = Some((digest, u64::from_be_bytes(total)));
                return Ok(0);
            }
            if len as usize > MAX_CHUNK {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    FrameError::Oversized(len).to_string(),
                ));
            }
            self.left = len as usize;
        }
        let want = buffer.len().min(self.left);
        let read = self.input.read(&mut buffer[..want])?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                FrameError::Truncated(self.total).to_string(),
            ));
        }
        self.hasher.update(&buffer[..read]);
        self.total += read as u64;
        self.left -= read;
        Ok(read)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn deframe(framed: &[u8]) -> Result<(Vec<u8>, Checked), FrameError> {
        let mut deframer = Deframer::new(framed);
        let mut out = Vec::new();
        deframer.read_to_end(&mut out)?;
        let checked = deframer.finish()?;
        Ok((out, checked))
    }

    #[test]
    fn an_empty_stream_is_just_a_trailer() {
        let framed = frame_all(&b""[..]).unwrap();
        assert_eq!(framed.len(), 4 + 32 + 8);
        let (out, checked) = deframe(&framed).unwrap();
        assert!(out.is_empty());
        assert_eq!(checked.bytes, 0);
    }

    #[test]
    fn a_stream_cut_anywhere_is_refused() {
        let framed = frame_all(&[7u8; 3000][..]).unwrap();
        for cut in 0..framed.len() {
            let result = deframe(&framed[..cut]);
            assert!(result.is_err(), "cut at {cut} of {}", framed.len());
        }
    }

    #[test]
    fn a_changed_byte_or_a_wrong_length_is_refused() {
        let framed = frame_all(&[1u8, 2, 3, 4][..]).unwrap();
        let mut altered = framed.clone();
        altered[5] ^= 0xff;
        assert!(matches!(deframe(&altered), Err(FrameError::Digest)));
        let mut long = framed.clone();
        let end = long.len();
        long[end - 1] = 9;
        assert!(matches!(
            deframe(&long),
            Err(FrameError::Length {
                expected: 9,
                received: 4
            })
        ));
    }

    #[test]
    fn an_oversized_chunk_is_refused_before_it_is_read() {
        let mut framed = Vec::new();
        framed.extend_from_slice(&(MAX_CHUNK as u32 + 1).to_be_bytes());
        let error = deframe(&framed).unwrap_err().to_string();
        assert!(error.contains("longer than"), "{error}");
    }

    proptest! {
        /// Whatever the bytes and however the writer splits them, the
        /// reader gets them back whole, with their digest.
        #[test]
        fn frames_round_trip(
            parts in proptest::collection::vec(proptest::collection::vec(any::<u8>(), 0..5000), 0..8),
        ) {
            let mut framer = Framer::new(Vec::new());
            for part in &parts {
                framer.write_chunk(part).unwrap();
            }
            let (framed, digest, total) = framer.finish().unwrap();
            let whole: Vec<u8> = parts.concat();
            let (out, checked) = deframe(&framed).unwrap();
            prop_assert_eq!(&out, &whole);
            prop_assert_eq!(checked.bytes, total);
            prop_assert_eq!(checked.digest, digest);
            let expected: [u8; 32] = Sha256::digest(&whole).into();
            prop_assert_eq!(digest, expected);
        }
    }
}
