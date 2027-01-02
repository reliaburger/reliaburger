//! Who the firewall thinks a workload is: a hash of its name.
//!
//! The kernel can't compare names of any length, so its maps hold an identity
//! in their place. It has to be wide. With 32 bits, as it was up to 0.4.3,
//! anybody could search for a job name that had the same number as another
//! namespace's job, and use the grant that job was given.
//!
//! Nodes keep these in kernel maps that outlive Bun, and in files of their
//! own. So the function is part of what a node stores: another hash, width or
//! encoding is another format.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::vip::VirtualIP;

/// How many bytes of the hash an identity keeps.
///
/// Matching a given name takes about 2^128 tries, and finding any two names
/// that match about 2^64. In the second case one person has to get both names
/// accepted, and gains access only to what's theirs.
pub const IDENTITY_BYTES: usize = 16;

/// The identity of a namespace, of a source of grants, or of a destination.
///
/// The kernel reads it as two 64-bit words, so it's aligned like them. It's
/// never a reserved value: where a map needs "nobody" or "contested", that's a
/// field of its own.
#[repr(C, align(8))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct KernelIdentity([u8; IDENTITY_BYTES]);

/// What an identity is of. Two kinds never share one, whatever the names.
#[derive(Debug, Clone, Copy)]
enum Kind {
    Namespace = 1,
    Source = 2,
    Destination = 3,
    Service = 4,
}

impl KernelIdentity {
    /// A namespace.
    pub fn of_namespace(namespace: &str) -> Self {
        Self::of(Kind::Namespace, &[namespace])
    }

    /// An app or a job as `allow_from` names it: who a grant is for.
    pub fn of_source(namespace: &str, name: &str) -> Self {
        Self::of(Kind::Source, &[namespace, name])
    }

    /// A workload without a service of its own, such as a job, that grants lead
    /// to.
    pub fn of_destination(namespace: &str, name: &str) -> Self {
        Self::of(Kind::Destination, &[namespace, name])
    }

    /// A service that grants lead to, by its virtual address. Going by address
    /// keeps an app apart from a job with the same name.
    pub fn of_service(vip: VirtualIP) -> Self {
        Self::of(Kind::Service, &[&vip.0.to_string()])
    }

    /// As the kernel's two words.
    pub fn words(self) -> [u64; 2] {
        let word = |at: usize| {
            let mut bytes = [0; 8];
            bytes.copy_from_slice(&self.0[at..at + 8]);
            u64::from_ne_bytes(bytes)
        };
        [word(0), word(8)]
    }

    /// Each part goes in with its length first, so `a/b` and `c` are never
    /// `a` and `b/c`.
    fn of(kind: Kind, parts: &[&str]) -> Self {
        let mut hash = Sha256::new();
        hash.update([kind as u8]);
        for part in parts {
            hash.update((part.len() as u64).to_le_bytes());
            hash.update(part.as_bytes());
        }
        let digest = hash.finalize();
        let mut bytes = [0; IDENTITY_BYTES];
        bytes.copy_from_slice(&digest[..IDENTITY_BYTES]);
        Self(bytes)
    }
}

/// In hex, as in Bun's files and the nftables set names.
impl std::fmt::Display for KernelIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&hex::encode(self.0))
    }
}

impl From<KernelIdentity> for String {
    fn from(identity: KernelIdentity) -> Self {
        identity.to_string()
    }
}

/// The text isn't an identity.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("not a firewall identity of {} hex digits: {text:?}", IDENTITY_BYTES * 2)]
pub struct InvalidIdentity {
    text: String,
}

impl TryFrom<String> for KernelIdentity {
    type Error = InvalidIdentity;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        let mut bytes = [0; IDENTITY_BYTES];
        match hex::decode_to_slice(&text, &mut bytes) {
            Ok(()) => Ok(Self(bytes)),
            Err(_) => Err(InvalidIdentity { text }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Worked out apart from this code (Python's `hashlib`). If one changes,
    /// nodes can't read what they stored: that's a new format, not a fix.
    #[test]
    fn identities_are_these_forever() {
        for (identity, expected) in [
            (
                KernelIdentity::of_namespace("shop"),
                "5045a19d72c8579af228cd41f60ffd4a",
            ),
            (
                KernelIdentity::of_source("reports", "nightly"),
                "a2a10cd1d95af4b20511c8e71d335403",
            ),
            (
                KernelIdentity::of_destination("reports", "nightly"),
                "1caf4c92060240afad82f7d71b537af6",
            ),
            (
                KernelIdentity::of_service(VirtualIP([127, 128, 0, 3].into())),
                "4c203eba19de786710ed42a92190a657",
            ),
        ] {
            assert_eq!(identity.to_string(), expected);
        }
    }

    #[test]
    fn names_that_shared_a_32_bit_number_no_longer_do() {
        assert_ne!(
            KernelIdentity::of_source("reports", "nightly"),
            KernelIdentity::of_source("guest", "ja05bd40a")
        );
        assert_ne!(
            KernelIdentity::of_namespace("team-44124"),
            KernelIdentity::of_namespace("team-87375")
        );
    }

    #[test]
    fn parts_and_kinds_cant_be_mixed_up() {
        let all = [
            KernelIdentity::of_source("a/b", "c"),
            KernelIdentity::of_source("a", "b/c"),
            KernelIdentity::of_source("ab", "c"),
            KernelIdentity::of_source("a", "bc"),
            KernelIdentity::of_destination("a", "bc"),
            KernelIdentity::of_namespace("abc"),
            KernelIdentity::of_namespace("127.128.0.3"),
            KernelIdentity::of_service(VirtualIP([127, 128, 0, 3].into())),
        ];
        let distinct: std::collections::BTreeSet<_> = all.iter().collect();
        assert_eq!(distinct.len(), all.len());
    }

    #[test]
    fn a_stored_identity_reads_back_and_an_old_number_doesnt() {
        let identity = KernelIdentity::of_namespace("shop");
        let json = serde_json::to_string(&identity).unwrap();
        assert_eq!(
            serde_json::from_str::<KernelIdentity>(&json).unwrap(),
            identity
        );
        for old in ["267642263", "\"0ff3e597\"", "\"\"", "null"] {
            assert!(
                serde_json::from_str::<KernelIdentity>(old).is_err(),
                "{old}"
            );
        }
    }

    /// As the C side declares it: two 64-bit words.
    #[test]
    fn the_kernel_sees_two_aligned_words() {
        assert_eq!(size_of::<KernelIdentity>(), 16);
        assert_eq!(align_of::<KernelIdentity>(), 8);
    }
}
