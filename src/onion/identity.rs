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

/// How many bytes an identity has: all of the hash.
///
/// Half of it would be enough against somebody who wants to match a given
/// name. But two names that match each other would take only about 2^64 tries,
/// which money can buy, and then it's enough to get a victim to use one of
/// them.
pub const IDENTITY_BYTES: usize = 32;

/// The identity of a namespace, of a source of grants, or of a destination.
///
/// The kernel reads it as four 64-bit words, so it's aligned like them. It's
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

    /// As the kernel's words, in this machine's byte order. They never leave
    /// the node: files and set names hold the bytes in hex.
    pub fn words(self) -> [u64; IDENTITY_BYTES / 8] {
        let word = |at: usize| {
            let mut bytes = [0; 8];
            bytes.copy_from_slice(&self.0[at..at + 8]);
            u64::from_ne_bytes(bytes)
        };
        std::array::from_fn(|index| word(index * 8))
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
        Self(hash.finalize().into())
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
#[error("not a firewall identity of {} lower-case hex digits: {text:?}", IDENTITY_BYTES * 2)]
pub struct InvalidIdentity {
    text: String,
}

impl TryFrom<String> for KernelIdentity {
    type Error = InvalidIdentity;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        let mut bytes = [0; IDENTITY_BYTES];
        match hex::decode_to_slice(&text, &mut bytes) {
            // One identity has one spelling.
            Ok(()) if Self(bytes).to_string() == text => Ok(Self(bytes)),
            _ => Err(InvalidIdentity { text }),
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
                "5045a19d72c8579af228cd41f60ffd4aff50e6abfca1a32f9c4472aae20672c4",
            ),
            (
                KernelIdentity::of_source("reports", "nightly"),
                "a2a10cd1d95af4b20511c8e71d335403986fd8cead04fcad471b4ccd512f20c6",
            ),
            (
                KernelIdentity::of_destination("reports", "nightly"),
                "1caf4c92060240afad82f7d71b537af617bcbcbd5c56072ae0c61eac56abaf2b",
            ),
            (
                KernelIdentity::of_service(VirtualIP([127, 128, 0, 3].into())),
                "4c203eba19de786710ed42a92190a657fd841f454e955eec064a8eea58f2bfda",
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
    fn a_stored_identity_reads_back_in_its_one_spelling_and_an_old_number_doesnt() {
        let identity = KernelIdentity::of_namespace("shop");
        let json = serde_json::to_string(&identity).unwrap();
        assert_eq!(
            serde_json::from_str::<KernelIdentity>(&json).unwrap(),
            identity
        );
        let upper_case = json.to_uppercase();
        for other in ["267642263", "\"0ff3e597\"", "\"\"", "null", &upper_case] {
            assert!(
                serde_json::from_str::<KernelIdentity>(other).is_err(),
                "{other}"
            );
        }
    }

    /// As the C side declares it: four 64-bit words.
    #[test]
    fn the_kernel_sees_four_aligned_words() {
        assert_eq!(size_of::<KernelIdentity>(), 32);
        assert_eq!(align_of::<KernelIdentity>(), 8);
    }
}
