//! The sealed envelope a volume archive travels in (#2115, decided
//! question 9 of the 0.4.2 plan).
//!
//! Council backups are one JSON document sealed in one AES-256-GCM call,
//! which is fine for a few megabytes of desired state. A volume archive can
//! be tens of gigabytes, and Bun holds one 8 MiB part of it in memory at a
//! time, so the archive is sealed as a stream of 64 KiB chunks, each one
//! its own AES-256-GCM message:
//!
//! ```text
//! header:  "RBVOLARC" | version (1 byte) | salt (32) | key check (32)
//!          | cluster length (2, big-endian) | cluster (UTF-8)
//! chunk:   nonce (12) | ciphertext | tag (16)        (repeated)
//! ```
//!
//! Every key comes from the cluster master key through HKDF, under this
//! module's own info strings, as council backups derive theirs: one for the
//! cipher, one for nonces and one for a key check. The key check lets a
//! reader tell "sealed under another master key" from "damaged" before it
//! decrypts a byte.
//!
//! Each chunk's associated data is the header's SHA-256, the chunk's index
//! and whether it is the last one. That binds every chunk to its archive
//! and its place: chunks can't be reordered, dropped, or moved between
//! archives without failing their tag, and a stream cut after a whole chunk
//! is told apart from one that ended properly, because only the last chunk
//! was sealed as last. This is the STREAM construction of Hoang, Reyhanitabar,
//! Rogaway and Vizár, "Online Authenticated-Encryption and its Nonce-Reuse
//! Misuse-Resistance" (<https://eprint.iacr.org/2015/189>).
//!
//! The nonces are synthetic: each is an HMAC of the chunk's position and
//! plaintext, so the same snapshot always seals to the same bytes. That
//! keeps archives content-addressed (a retried export lands on the same
//! key and is recognised as already there), and it means a nonce can only
//! repeat for an identical chunk in an identical place, which reveals that
//! the two are equal and nothing more. A random salt per archive would make
//! every retry a new object; a counter nonce under a key derived from the
//! snapshot's name would repeat a nonce for different data if the same
//! snapshot ever archived to different bytes, which breaks AES-GCM.

use std::io::{self, Read, Write};

use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use ring::hmac;
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::sesame::crypto;

/// The first eight bytes of every sealed archive.
pub const MAGIC: &[u8; 8] = b"RBVOLARC";
/// The envelope version this release writes and reads.
pub const SEAL_VERSION: u8 = 1;
/// Plaintext bytes per chunk.
pub const CHUNK_BYTES: usize = 64 * 1024;
const NONCE_BYTES: usize = 12;
const TAG_BYTES: usize = 16;
/// The largest frame a chunk takes on the wire.
const FRAME_BYTES: usize = NONCE_BYTES + CHUNK_BYTES + TAG_BYTES;
/// The longest cluster identity a header carries (a `sha256:` fingerprint is
/// 71 bytes).
const MAX_CLUSTER_BYTES: usize = 256;

/// The most bytes a sealed archive's header takes: its fixed part and the
/// longest cluster name. A reader can check an archive's key, cluster and
/// snapshot from this many bytes, before it fetches the rest.
pub const MAX_HEADER_BYTES: usize = 8 + 1 + 32 + 32 + 2 + MAX_CLUSTER_BYTES;

/// HKDF info strings: each scopes one key to one purpose, so none can be
/// mistaken for a council backup's, a secret's or a CA's.
const CIPHER_INFO: &str = "reliaburger-volume-archive-cipher-v1";
const NONCE_INFO: &str = "reliaburger-volume-archive-nonce-v1";
const CHECK_INFO: &str = "reliaburger-volume-archive-key-check-v1";
const MANIFEST_INFO: &str = "reliaburger-volume-archive-manifest-v1";
/// What the key check's HMAC is over. The header publishes the HMAC, never
/// a raw HKDF output: a raw one is exactly the key a blob forged with this
/// salt and info would unwrap with.
const CHECK_MESSAGE: &[u8] = b"reliaburger-volume-archive-key-check";

/// Why a sealed archive can't be opened.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SealError {
    #[error("not a sealed Reliaburger volume archive")]
    NotAnArchive,
    #[error("sealed in envelope version {found}; this release reads version {SEAL_VERSION}")]
    UnsupportedVersion { found: u8 },
    #[error("sealed by cluster {found}, not this cluster ({expected})")]
    OtherCluster { found: String, expected: String },
    #[error("sealed for another snapshot than the one its manifest names")]
    OtherSnapshot,
    #[error("sealed under another master key")]
    WrongKey,
    #[error("truncated: the archive ends before its last chunk")]
    Truncated,
    #[error("corrupted: chunk {chunk} fails authentication")]
    Corrupted { chunk: u64 },
    #[error("crypto: {0}")]
    Crypto(String),
}

/// The keys one archive is sealed under.
struct ArchiveKeys {
    cipher: LessSafeKey,
    nonce: hmac::Key,
    check: [u8; 32],
}

/// One HKDF output, wiped from memory when dropped.
fn derive_key(
    master_key: &[u8; 32],
    salt: &[u8; 32],
    info: &str,
) -> Result<Zeroizing<[u8; 32]>, SealError> {
    crypto::hkdf_derive_key(master_key, salt, info)
        .map(Zeroizing::new)
        .map_err(|e| SealError::Crypto(e.to_string()))
}

impl ArchiveKeys {
    fn derive(master_key: &[u8; 32], salt: &[u8; 32]) -> Result<Self, SealError> {
        let cipher = derive_key(master_key, salt, CIPHER_INFO)?;
        let nonce = derive_key(master_key, salt, NONCE_INFO)?;
        let check_key = derive_key(master_key, salt, CHECK_INFO)?;
        let mut check = [0u8; 32];
        check.copy_from_slice(
            hmac::sign(
                &hmac::Key::new(hmac::HMAC_SHA256, &*check_key),
                CHECK_MESSAGE,
            )
            .as_ref(),
        );
        let cipher = UnboundKey::new(&AES_256_GCM, &*cipher)
            .map_err(|_| SealError::Crypto("cipher key".to_string()))?;
        Ok(Self {
            cipher: LessSafeKey::new(cipher),
            nonce: hmac::Key::new(hmac::HMAC_SHA256, &*nonce),
            check,
        })
    }
}

/// The tag that authenticates an archive's manifest: an HMAC of its
/// canonical bytes under a key derived from the master key and the
/// archive's salt. Listing reads manifests without a key; a restore checks
/// this before it trusts a field.
pub fn manifest_tag(
    master_key: &[u8; 32],
    salt: &[u8; 32],
    canonical: &[u8],
) -> Result<[u8; 32], SealError> {
    let key = derive_key(master_key, salt, MANIFEST_INFO)?;
    let mut tag = [0u8; 32];
    tag.copy_from_slice(hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, &*key), canonical).as_ref());
    Ok(tag)
}

/// Whether `tag` is [`manifest_tag`]'s answer, compared in constant time.
pub fn manifest_tag_matches(
    master_key: &[u8; 32],
    salt: &[u8; 32],
    canonical: &[u8],
    tag: &[u8],
) -> Result<bool, SealError> {
    let key = derive_key(master_key, salt, MANIFEST_INFO)?;
    Ok(hmac::verify(&hmac::Key::new(hmac::HMAC_SHA256, &*key), canonical, tag).is_ok())
}

/// The associated data of chunk `index`: the header it belongs to, where
/// it sits, and whether the stream ends with it.
fn chunk_aad(header_digest: &[u8; 32], index: u64, last: bool) -> [u8; 41] {
    let mut aad = [0u8; 41];
    aad[..32].copy_from_slice(header_digest);
    aad[32..40].copy_from_slice(&index.to_be_bytes());
    aad[40] = u8::from(last);
    aad
}

fn encode_header(salt: &[u8; 32], check: &[u8; 32], cluster: &str) -> io::Result<Vec<u8>> {
    let length = u16::try_from(cluster.len())
        .ok()
        .filter(|&length| usize::from(length) <= MAX_CLUSTER_BYTES)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("cluster identity is longer than {MAX_CLUSTER_BYTES} bytes"),
            )
        })?;
    let mut header = Vec::with_capacity(8 + 1 + 32 + 32 + 2 + cluster.len());
    header.extend_from_slice(MAGIC);
    header.push(SEAL_VERSION);
    header.extend_from_slice(salt);
    header.extend_from_slice(check);
    header.extend_from_slice(&length.to_be_bytes());
    header.extend_from_slice(cluster.as_bytes());
    Ok(header)
}

/// Seals everything written to it, chunk by chunk, into `inner`.
///
/// Call [`SealWriter::finish`] at the end: it seals the last chunk, and an
/// archive without one reads back as truncated.
pub struct SealWriter<W: Write> {
    inner: W,
    keys: ArchiveKeys,
    header_digest: [u8; 32],
    buffer: Vec<u8>,
    index: u64,
    /// A chunk failed to go out. The stream has a hole in it, so nothing
    /// more is written (gzip's and tar's `Drop`s still try).
    failed: bool,
}

impl<W: Write> SealWriter<W> {
    /// Write the header for `cluster` to `inner` and start sealing.
    ///
    /// `salt` must be unique to the archive's identity (see
    /// [`super::archive_salt`]); the same salt and plaintext always give
    /// the same bytes.
    pub fn new(
        mut inner: W,
        master_key: &[u8; 32],
        salt: [u8; 32],
        cluster: &str,
    ) -> io::Result<Self> {
        let keys = ArchiveKeys::derive(master_key, &salt).map_err(io::Error::other)?;
        let header = encode_header(&salt, &keys.check, cluster)?;
        inner.write_all(&header)?;
        Ok(Self {
            inner,
            keys,
            header_digest: Sha256::digest(&header).into(),
            buffer: Vec::with_capacity(CHUNK_BYTES),
            index: 0,
            failed: false,
        })
    }

    fn seal_chunk(&mut self, last: bool) -> io::Result<()> {
        if self.failed {
            return Err(io::Error::other("an earlier chunk failed to write"));
        }
        self.failed = true;
        let aad = chunk_aad(&self.header_digest, self.index, last);
        // The synthetic nonce: an HMAC of where the chunk is and what it
        // holds, under a key nothing else uses.
        let mut context = hmac::Context::with_key(&self.keys.nonce);
        context.update(&aad);
        context.update(&self.buffer);
        let tag = context.sign();
        let mut nonce = [0u8; NONCE_BYTES];
        nonce.copy_from_slice(&tag.as_ref()[..NONCE_BYTES]);

        self.keys
            .cipher
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(aad),
                &mut self.buffer,
            )
            .map_err(|_| io::Error::other("sealing a chunk failed"))?;
        self.inner.write_all(&nonce)?;
        self.inner.write_all(&self.buffer)?;
        self.buffer.clear();
        self.index += 1;
        self.failed = false;
        Ok(())
    }

    /// Seal the last chunk and hand back the inner writer.
    pub fn finish(mut self) -> io::Result<W> {
        self.seal_chunk(true)?;
        Ok(self.inner)
    }
}

impl<W: Write> Write for SealWriter<W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.is_empty() {
            return Ok(0);
        }
        if self.failed {
            return Err(io::Error::other("an earlier chunk failed to write"));
        }
        // A full chunk is sealed only once more data arrives, so the chunk
        // `finish` seals as last is never an empty one after a full one.
        if self.buffer.len() == CHUNK_BYTES {
            self.seal_chunk(false)?;
        }
        let taken = data.len().min(CHUNK_BYTES - self.buffer.len());
        self.buffer.extend_from_slice(&data[..taken]);
        Ok(taken)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Reads a sealed archive back as its plaintext.
///
/// A read that fails because the archive is damaged returns an
/// `InvalidData` error, and [`OpenReader::failure`] says which
/// [`SealError`] it was, since the `tar` and gzip readers stacked on top
/// keep only the message.
pub struct OpenReader<R: Read> {
    inner: R,
    keys: ArchiveKeys,
    header_digest: [u8; 32],
    cluster: String,
    index: u64,
    /// Bytes read from `inner` and not yet opened.
    raw: Vec<u8>,
    /// The opened chunk being served, and how much of it has gone.
    plain: Vec<u8>,
    served: usize,
    /// The last chunk has been opened.
    done: bool,
    failure: Option<SealError>,
}

impl<R: Read> OpenReader<R> {
    /// Read and check the header: an archive of this format, sealed by
    /// `cluster` (when given), for the snapshot `salt` names (when given;
    /// see [`super::archive_salt`]), under `master_key`, in that order.
    pub fn new(
        mut inner: R,
        master_key: &[u8; 32],
        cluster: Option<&str>,
        salt: Option<&[u8; 32]>,
    ) -> Result<Self, OpenError> {
        let expected_salt = salt;
        let mut fixed = [0u8; 8 + 1 + 32 + 32 + 2];
        // The magic first, so a short file of something else isn't called
        // a truncated archive.
        read_header_part(&mut inner, &mut fixed[..8])?;
        if &fixed[..8] != MAGIC {
            return Err(SealError::NotAnArchive.into());
        }
        read_header_part(&mut inner, &mut fixed[8..])?;
        if fixed[8] != SEAL_VERSION {
            return Err(SealError::UnsupportedVersion { found: fixed[8] }.into());
        }
        let mut salt = [0u8; 32];
        salt.copy_from_slice(&fixed[9..41]);
        let mut check = [0u8; 32];
        check.copy_from_slice(&fixed[41..73]);
        let length = usize::from(u16::from_be_bytes([fixed[73], fixed[74]]));
        if length > MAX_CLUSTER_BYTES {
            return Err(SealError::NotAnArchive.into());
        }
        let mut found = vec![0u8; length];
        read_header_part(&mut inner, &mut found)?;
        let found = String::from_utf8(found).map_err(|_| SealError::NotAnArchive)?;
        if let Some(expected) = cluster
            && found != expected
        {
            return Err(SealError::OtherCluster {
                found,
                expected: expected.to_string(),
            }
            .into());
        }
        if expected_salt.is_some_and(|expected| *expected != salt) {
            return Err(SealError::OtherSnapshot.into());
        }
        let keys = ArchiveKeys::derive(master_key, &salt)?;
        if !ring_constant_time_eq(&keys.check, &check) {
            return Err(SealError::WrongKey.into());
        }
        let mut header = fixed.to_vec();
        header.extend_from_slice(found.as_bytes());
        Ok(Self {
            inner,
            keys,
            header_digest: Sha256::digest(&header).into(),
            cluster: found,
            index: 0,
            raw: Vec::with_capacity(FRAME_BYTES + 1),
            plain: Vec::new(),
            served: 0,
            done: false,
            failure: None,
        })
    }

    /// The cluster the header names.
    pub fn cluster(&self) -> &str {
        &self.cluster
    }

    /// Why the last read failed, when the archive was at fault.
    pub fn failure(&self) -> Option<&SealError> {
        self.failure.as_ref()
    }

    /// Whether the last chunk has been opened: the archive was whole.
    pub fn finished(&self) -> bool {
        self.done && self.served == self.plain.len()
    }

    /// Fill `raw` to one frame and a byte, or to the end of the stream.
    /// The extra byte is how a full frame is known not to be the last.
    fn fill(&mut self) -> io::Result<()> {
        let mut scratch = [0u8; 16 * 1024];
        while self.raw.len() <= FRAME_BYTES {
            let wanted = (FRAME_BYTES + 1 - self.raw.len()).min(scratch.len());
            let read = match self.inner.read(&mut scratch[..wanted]) {
                Ok(read) => read,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            if read == 0 {
                break;
            }
            self.raw.extend_from_slice(&scratch[..read]);
        }
        Ok(())
    }

    fn open_frame(&self, frame: &[u8], last: bool) -> Option<Vec<u8>> {
        if frame.len() < NONCE_BYTES + TAG_BYTES {
            return None;
        }
        let mut nonce = [0u8; NONCE_BYTES];
        nonce.copy_from_slice(&frame[..NONCE_BYTES]);
        let mut sealed = frame[NONCE_BYTES..].to_vec();
        let aad = chunk_aad(&self.header_digest, self.index, last);
        let length = self
            .keys
            .cipher
            .open_in_place(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(aad),
                &mut sealed,
            )
            .ok()?
            .len();
        sealed.truncate(length);
        Some(sealed)
    }

    /// Open the next chunk into `plain`.
    fn next_chunk(&mut self) -> Result<(), ReadFailure> {
        self.fill().map_err(ReadFailure::Io)?;
        if self.raw.is_empty() {
            // The stream ended after a chunk that wasn't sealed as the last.
            return Err(ReadFailure::Archive(SealError::Truncated));
        }
        let last = self.raw.len() <= FRAME_BYTES;
        let frame_length = self.raw.len().min(FRAME_BYTES);
        let opened = self.open_frame(&self.raw[..frame_length], last);
        let Some(plain) = opened else {
            // A whole frame that opens as a middle chunk, at the end of the
            // stream, means the chunks after it are missing.
            let cut = last
                && frame_length == FRAME_BYTES
                && self.open_frame(&self.raw[..frame_length], false).is_some();
            return Err(ReadFailure::Archive(if cut {
                SealError::Truncated
            } else {
                SealError::Corrupted { chunk: self.index }
            }));
        };
        self.raw.drain(..frame_length);
        self.plain = plain;
        self.served = 0;
        self.index += 1;
        self.done = last;
        Ok(())
    }
}

/// Equality that takes the same time wherever the inputs differ.
fn ring_constant_time_eq(a: &[u8; 32], b: &[u8; 32]) -> bool {
    a.iter()
        .zip(b)
        .fold(0u8, |difference, (x, y)| difference | (x ^ y))
        == 0
}

/// Why opening the next chunk failed.
enum ReadFailure {
    Io(io::Error),
    Archive(SealError),
}

impl<R: Read> Read for OpenReader<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if let Some(failure) = &self.failure {
            return Err(io::Error::new(io::ErrorKind::InvalidData, failure.clone()));
        }
        while self.served == self.plain.len() {
            if self.done || out.is_empty() {
                return Ok(0);
            }
            match self.next_chunk() {
                Ok(()) => {}
                Err(ReadFailure::Io(e)) => return Err(e),
                Err(ReadFailure::Archive(failure)) => {
                    self.failure = Some(failure.clone());
                    return Err(io::Error::new(io::ErrorKind::InvalidData, failure));
                }
            }
        }
        let count = out.len().min(self.plain.len() - self.served);
        out[..count].copy_from_slice(&self.plain[self.served..self.served + count]);
        self.served += count;
        Ok(count)
    }
}

/// Why an archive's header couldn't be opened.
#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    #[error(transparent)]
    Archive(#[from] SealError),
    #[error("read")]
    Io(#[from] io::Error),
}

/// Read exactly `buffer.len()` bytes of the header; a stream that ends
/// first is truncated.
fn read_header_part<R: Read>(inner: &mut R, buffer: &mut [u8]) -> Result<(), OpenError> {
    match inner.read_exact(buffer) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Err(SealError::Truncated.into()),
        Err(e) => Err(OpenError::Io(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: [u8; 32] = [7; 32];
    const OTHER_KEY: [u8; 32] = [8; 32];
    const SALT: [u8; 32] = [1; 32];
    const CLUSTER: &str = "sha256:aaaa";

    fn seal(plaintext: &[u8]) -> Vec<u8> {
        seal_with(plaintext, SALT)
    }

    fn seal_with(plaintext: &[u8], salt: [u8; 32]) -> Vec<u8> {
        let mut writer = SealWriter::new(Vec::new(), &KEY, salt, CLUSTER).unwrap();
        // Odd-sized writes, so chunk boundaries fall mid-write.
        for piece in plaintext.chunks(10_007) {
            writer.write_all(piece).unwrap();
        }
        writer.finish().unwrap()
    }

    fn open(sealed: &[u8], key: &[u8; 32], cluster: Option<&str>) -> Result<Vec<u8>, SealError> {
        let mut reader = match OpenReader::new(sealed, key, cluster, None) {
            Ok(reader) => reader,
            Err(OpenError::Archive(e)) => return Err(e),
            Err(OpenError::Io(e)) => panic!("io: {e}"),
        };
        let mut out = Vec::new();
        match reader.read_to_end(&mut out) {
            Ok(_) => {
                assert!(reader.finished());
                Ok(out)
            }
            Err(e) => Err(reader
                .failure()
                .cloned()
                .unwrap_or_else(|| panic!("io: {e}"))),
        }
    }

    fn pattern(length: usize) -> Vec<u8> {
        (0..length).map(|i| (i * 31 % 251) as u8).collect()
    }

    fn header_length() -> usize {
        8 + 1 + 32 + 32 + 2 + CLUSTER.len()
    }

    #[test]
    fn a_sealed_stream_opens_to_its_plaintext_at_every_size() {
        for length in [
            0,
            1,
            CHUNK_BYTES - 1,
            CHUNK_BYTES,
            CHUNK_BYTES + 1,
            3 * CHUNK_BYTES,
            3 * CHUNK_BYTES + 17,
        ] {
            let plaintext = pattern(length);
            assert_eq!(
                open(&seal(&plaintext), &KEY, Some(CLUSTER)),
                Ok(plaintext),
                "{length}"
            );
        }
    }

    #[test]
    fn the_same_plaintext_seals_to_the_same_bytes() {
        let plaintext = pattern(2 * CHUNK_BYTES + 5);
        assert_eq!(seal(&plaintext), seal(&plaintext));
        let mut changed = plaintext.clone();
        changed[CHUNK_BYTES + 3] ^= 1;
        let (a, b) = (seal(&plaintext), seal(&changed));
        // Only the chunk that differs (and nothing before it) changes.
        let second = header_length() + FRAME_BYTES;
        assert_eq!(a[..second], b[..second]);
        assert_ne!(a[second..], b[second..]);
    }

    #[test]
    fn sealed_bytes_never_hold_the_plaintext() {
        let plaintext = b"PLAINTEXT-MARKER-3e81".repeat(100);
        let sealed = seal(&plaintext);
        assert!(
            !sealed
                .windows(21)
                .any(|window| window == b"PLAINTEXT-MARKER-3e81")
        );
    }

    #[test]
    fn another_master_key_is_named_as_such() {
        assert_eq!(
            open(&seal(&pattern(100)), &OTHER_KEY, Some(CLUSTER)),
            Err(SealError::WrongKey)
        );
    }

    #[test]
    fn another_cluster_is_named_before_the_key_is_tried() {
        assert_eq!(
            open(&seal(&pattern(100)), &OTHER_KEY, Some("sha256:bbbb")),
            Err(SealError::OtherCluster {
                found: CLUSTER.to_string(),
                expected: "sha256:bbbb".to_string(),
            })
        );
    }

    #[test]
    fn a_flipped_byte_is_corruption_in_its_chunk() {
        let mut sealed = seal(&pattern(3 * CHUNK_BYTES));
        let in_second_chunk = header_length() + FRAME_BYTES + 100;
        sealed[in_second_chunk] ^= 0x40;
        assert_eq!(
            open(&sealed, &KEY, Some(CLUSTER)),
            Err(SealError::Corrupted { chunk: 1 })
        );
    }

    #[test]
    fn a_stream_cut_at_a_chunk_boundary_is_truncated() {
        let sealed = seal(&pattern(3 * CHUNK_BYTES));
        let cut = header_length() + 2 * FRAME_BYTES;
        assert_eq!(
            open(&sealed[..cut], &KEY, Some(CLUSTER)),
            Err(SealError::Truncated)
        );
    }

    #[test]
    fn a_stream_cut_mid_chunk_fails() {
        let sealed = seal(&pattern(3 * CHUNK_BYTES));
        let cut = header_length() + FRAME_BYTES + 500;
        assert_eq!(
            open(&sealed[..cut], &KEY, Some(CLUSTER)),
            Err(SealError::Corrupted { chunk: 1 })
        );
    }

    #[test]
    fn a_stream_cut_inside_the_header_is_truncated() {
        let sealed = seal(&pattern(10));
        assert_eq!(open(&sealed[..20], &KEY, None), Err(SealError::Truncated));
    }

    #[test]
    fn chunks_swapped_between_places_fail() {
        let plaintext = pattern(3 * CHUNK_BYTES);
        let sealed = seal(&plaintext);
        let start = header_length();
        let mut swapped = sealed[..start].to_vec();
        swapped.extend_from_slice(&sealed[start + FRAME_BYTES..start + 2 * FRAME_BYTES]);
        swapped.extend_from_slice(&sealed[start..start + FRAME_BYTES]);
        swapped.extend_from_slice(&sealed[start + 2 * FRAME_BYTES..]);
        assert_eq!(
            open(&swapped, &KEY, Some(CLUSTER)),
            Err(SealError::Corrupted { chunk: 0 })
        );
    }

    /// A full disk fails a chunk's write. Every write after it must fail
    /// too, never panic: gzip's and tar's `Drop`s write again while the
    /// error unwinds (a panic there aborts the process).
    #[test]
    fn a_failed_chunk_write_fails_every_later_write() {
        struct FullAfter(usize);
        impl Write for FullAfter {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                if self.0 < data.len() {
                    return Err(io::Error::new(io::ErrorKind::StorageFull, "full"));
                }
                self.0 -= data.len();
                Ok(data.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut writer = SealWriter::new(FullAfter(200), &KEY, SALT, CLUSTER).unwrap();
        let data = pattern(3 * CHUNK_BYTES);
        let error = writer.write_all(&data).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::StorageFull);
        assert!(writer.write(b"more").is_err());
        assert!(writer.finish().is_err());
    }

    fn frame(sealed: &[u8], index: usize) -> &[u8] {
        let start = header_length() + index * FRAME_BYTES;
        &sealed[start..(start + FRAME_BYTES).min(sealed.len())]
    }

    #[test]
    fn a_chunk_spliced_from_another_archive_fails() {
        let a = seal(&pattern(3 * CHUNK_BYTES));
        let b = seal_with(&pattern(3 * CHUNK_BYTES), [2; 32]);
        let mut spliced = a[..header_length() + FRAME_BYTES].to_vec();
        spliced.extend_from_slice(frame(&b, 1));
        spliced.extend_from_slice(frame(&a, 2));
        assert_eq!(
            open(&spliced, &KEY, Some(CLUSTER)),
            Err(SealError::Corrupted { chunk: 1 })
        );
    }

    #[test]
    fn a_header_on_another_archive_chunks_fails() {
        let a = seal(&pattern(2 * CHUNK_BYTES));
        let b = seal_with(&pattern(2 * CHUNK_BYTES), [2; 32]);
        let mut mixed = a[..header_length()].to_vec();
        mixed.extend_from_slice(&b[header_length()..]);
        assert_eq!(
            open(&mixed, &KEY, Some(CLUSTER)),
            Err(SealError::Corrupted { chunk: 0 })
        );
    }

    #[test]
    fn a_duplicated_chunk_fails() {
        let a = seal(&pattern(3 * CHUNK_BYTES));
        let mut doubled = a[..header_length() + FRAME_BYTES].to_vec();
        doubled.extend_from_slice(frame(&a, 0));
        doubled.extend_from_slice(&a[header_length() + FRAME_BYTES..]);
        assert_eq!(
            open(&doubled, &KEY, Some(CLUSTER)),
            Err(SealError::Corrupted { chunk: 1 })
        );
    }

    #[test]
    fn trailing_bytes_after_the_last_chunk_fail() {
        let mut sealed = seal(&pattern(CHUNK_BYTES + 100));
        sealed.extend_from_slice(b"appended");
        assert!(matches!(
            open(&sealed, &KEY, Some(CLUSTER)),
            Err(SealError::Corrupted { .. })
        ));
    }

    #[test]
    fn a_dropped_short_final_chunk_is_truncated() {
        let sealed = seal(&pattern(2 * CHUNK_BYTES + 100));
        let without_last = &sealed[..header_length() + 2 * FRAME_BYTES];
        assert_eq!(
            open(without_last, &KEY, Some(CLUSTER)),
            Err(SealError::Truncated)
        );
    }

    #[test]
    fn an_archive_for_another_snapshot_is_named_before_the_key_is_tried() {
        let sealed = seal(&pattern(100));
        let refused =
            match OpenReader::new(sealed.as_slice(), &OTHER_KEY, Some(CLUSTER), Some(&[9; 32])) {
                Err(OpenError::Archive(e)) => e,
                _ => panic!("expected a refusal"),
            };
        assert_eq!(refused, SealError::OtherSnapshot);
        assert!(OpenReader::new(sealed.as_slice(), &KEY, Some(CLUSTER), Some(&SALT)).is_ok());
    }

    /// The header publishes an HMAC of a derived key, never the key: a raw
    /// HKDF output here is what a wrapped blob forged with this salt and
    /// info would unwrap with.
    #[test]
    fn the_key_check_is_not_a_derived_key() {
        let sealed = seal(&pattern(10));
        let check = &sealed[8 + 1 + 32..8 + 1 + 32 + 32];
        for info in [CIPHER_INFO, NONCE_INFO, CHECK_INFO, MANIFEST_INFO] {
            let derived = crypto::hkdf_derive_key(&KEY, &SALT, info).unwrap();
            assert_ne!(check, derived.as_slice(), "{info}");
        }
    }

    #[test]
    fn a_manifest_tag_checks_its_bytes_salt_and_key() {
        let tag = manifest_tag(&KEY, &SALT, b"manifest").unwrap();
        assert!(manifest_tag_matches(&KEY, &SALT, b"manifest", &tag).unwrap());
        assert!(!manifest_tag_matches(&KEY, &SALT, b"manifesT", &tag).unwrap());
        assert!(!manifest_tag_matches(&KEY, &[2; 32], b"manifest", &tag).unwrap());
        assert!(!manifest_tag_matches(&OTHER_KEY, &SALT, b"manifest", &tag).unwrap());
    }

    #[test]
    fn other_bytes_are_not_an_archive() {
        assert_eq!(
            open(
                b"\x1f\x8b\x08\0 a gzip stream, say, from before 0.4.2 ......................",
                &KEY,
                None
            ),
            Err(SealError::NotAnArchive)
        );
        let mut newer = seal(&pattern(10));
        newer[8] = SEAL_VERSION + 1;
        assert_eq!(
            open(&newer, &KEY, None),
            Err(SealError::UnsupportedVersion {
                found: SEAL_VERSION + 1
            })
        );
    }
}
