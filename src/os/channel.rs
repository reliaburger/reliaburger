//! `os-channel.json`, its signature, and a release's `SHA256SUMS`.

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::compatibility::Compatibility;
use crate::upgrade::signing::{PublicKey, sha256_hex, verify_detached};

/// Why an OS channel or release was refused.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum OsError {
    #[error("the OS channel's signature doesn't match a release key")]
    ChannelSignature,
    #[error("the OS channel isn't valid: {0}")]
    ChannelFormat(String),
    #[error("OS release {version} has no build for {arch}")]
    NoArchitecture { version: String, arch: String },
    #[error("{name} doesn't match the digest the OS channel names")]
    SumsDigest { name: String },
    #[error("{name}'s signature doesn't match a trusted key")]
    SumsSignature { name: String },
    #[error("{name} isn't a valid SHA256SUMS: {reason}")]
    SumsFormat { name: String, reason: String },
    #[error("{asset} isn't listed in {sums}")]
    NotListed { asset: String, sums: String },
    #[error("{asset} doesn't match its SHA-256 in {sums}")]
    AssetDigest { asset: String, sums: String },
    #[error("OS version must be YYYY.WW.N, not {0:?}")]
    Version(String),
    #[error("the release's cluster formats file isn't valid: {0}")]
    FormatsFile(String),
}

/// An OS build's version: ISO year, ISO week, and the build within that
/// week (`2026.41.0`). Orders by those three numbers, so `2026.40.10` is
/// newer than `2026.40.9`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct OsVersion {
    pub year: u16,
    pub week: u8,
    pub build: u32,
}

impl FromStr for OsVersion {
    type Err = OsError;

    fn from_str(input: &str) -> Result<Self, OsError> {
        let invalid = || OsError::Version(input.to_string());
        let mut parts = input.split('.');
        let (Some(year), Some(week), Some(build), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(invalid());
        };
        if year.len() != 4 || week.len() != 2 {
            return Err(invalid());
        }
        let week: u8 = week.parse().map_err(|_| invalid())?;
        if !(1..=53).contains(&week) {
            return Err(invalid());
        }
        Ok(OsVersion {
            year: year.parse().map_err(|_| invalid())?,
            week,
            build: build.parse().map_err(|_| invalid())?,
        })
    }
}

impl fmt::Display for OsVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{:02}.{}", self.year, self.week, self.build)
    }
}

/// The oldest `os-channel.json` this binary reads. There has only ever
/// been schema 1, so anything below it is no channel file we wrote.
///
/// There's no newest. Every node from 1.0 on reads whatever a later release
/// publishes under this file's name, so raising `schema` keeps no old node
/// out. A release whose channel an older node must not act on publishes it
/// under a new file name, which the old one never asks for.
const OLDEST_READABLE_CHANNEL_SCHEMA: u32 = 1;

/// One architecture's entry in the channel: its GitHub release, the
/// release's `SHA256SUMS` and that file's digest.
///
/// Unknown fields are ignored, here and in [`OsChannel`]: the file is
/// written by the newest release's tooling and read by every node still
/// running, so a later release may add to it. The signature is checked
/// before a byte is parsed, so only a release key can add anything.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelArch {
    /// `os-<version>-<arch>`: one release per architecture, because both
    /// builds name their files the same.
    pub tag: String,
    pub sums: String,
    pub sums_sha256: String,
}

/// The newest OS release, as `os-channel.json` names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OsChannel {
    /// The schema the writer used. Never compared for equality: a node on
    /// an older release has to read the channel a later one publishes, or
    /// it could never be offered the OS that upgrades it (#3404). Any file
    /// that decodes is read, from [`OLDEST_READABLE_CHANNEL_SCHEMA`] up.
    pub schema: u32,
    pub version: String,
    pub architectures: BTreeMap<String, ChannelArch>,
}

/// One line of a `SHA256SUMS`: a digest and a file name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SumsEntry {
    pub sha256: String,
    pub name: String,
}

impl OsChannel {
    /// Parse `bytes` only if `signature` (raw, 64 bytes) is a release key's
    /// signature over exactly those bytes.
    pub fn verified(bytes: &[u8], signature: &[u8], keys: &[PublicKey]) -> Result<Self, OsError> {
        if !verify_detached(keys, bytes, signature) {
            return Err(OsError::ChannelSignature);
        }
        let channel: OsChannel =
            serde_json::from_slice(bytes).map_err(|e| OsError::ChannelFormat(e.to_string()))?;
        if channel.schema < OLDEST_READABLE_CHANNEL_SCHEMA {
            return Err(OsError::ChannelFormat(format!(
                "schema {} is older than {OLDEST_READABLE_CHANNEL_SCHEMA}, the oldest this \
                 binary reads",
                channel.schema
            )));
        }
        let version = channel.os_version()?;
        for (arch, entry) in &channel.architectures {
            if entry.tag != format!("os-{version}-{arch}") {
                return Err(OsError::ChannelFormat(format!(
                    "{arch}'s tag {} doesn't belong to version {version}",
                    entry.tag
                )));
            }
            if entry.sums != format!("reliaburger-os_{version}.SHA256SUMS") {
                return Err(OsError::ChannelFormat(format!(
                    "{arch} names {}, not version {version}'s SHA256SUMS",
                    entry.sums
                )));
            }
            if !is_sha256(&entry.sums_sha256) {
                return Err(OsError::ChannelFormat(format!(
                    "{arch} has an invalid digest"
                )));
            }
        }
        Ok(channel)
    }

    /// The channel's version, parsed.
    pub fn os_version(&self) -> Result<OsVersion, OsError> {
        self.version.parse()
    }

    /// Check `sums` (the downloaded `SHA256SUMS` for `arch`) against the
    /// digest the channel names, and return its entries.
    pub fn verified_sums(&self, arch: &str, sums: &[u8]) -> Result<Vec<SumsEntry>, OsError> {
        let entry = self
            .architectures
            .get(arch)
            .ok_or_else(|| OsError::NoArchitecture {
                version: self.version.clone(),
                arch: arch.to_string(),
            })?;
        if sha256_hex(sums) != entry.sums_sha256 {
            return Err(OsError::SumsDigest {
                name: entry.sums.clone(),
            });
        }
        parse_sums(&entry.sums, sums)
    }
}

/// Parse a release's `SHA256SUMS` only if `signature` (raw, 64 bytes) is
/// one of `keys`' signatures over exactly `bytes`. For when no channel
/// vouches for it: a directory `relish image download` wrote, or a lab
/// build signed with its own key.
pub fn signed_sums(
    name: &str,
    bytes: &[u8],
    signature: &[u8],
    keys: &[PublicKey],
) -> Result<Vec<SumsEntry>, OsError> {
    if !verify_detached(keys, bytes, signature) {
        return Err(OsError::SumsSignature {
            name: name.to_string(),
        });
    }
    parse_sums(name, bytes)
}

/// Check one downloaded artefact against the `SHA256SUMS` entries.
pub fn check_asset(
    entries: &[SumsEntry],
    sums_name: &str,
    asset: &str,
    bytes_sha256: &str,
) -> Result<(), OsError> {
    let entry = entries
        .iter()
        .find(|e| e.name == asset)
        .ok_or_else(|| OsError::NotListed {
            asset: asset.to_string(),
            sums: sums_name.to_string(),
        })?;
    if !entry.sha256.eq_ignore_ascii_case(bytes_sha256) {
        return Err(OsError::AssetDigest {
            asset: asset.to_string(),
            sums: sums_name.to_string(),
        });
    }
    Ok(())
}

/// The file a release lists in its `SHA256SUMS` to say which cluster
/// formats the bun inside its image speaks: that bun's answer to
/// `bun --compatibility`, written at build time (`os_release.py
/// compatibility`). The signed sums vouch for it like any other artefact.
/// Releases built before 0.3.5 don't have one (#2566).
pub fn formats_file(version: &str) -> String {
    format!("reliaburger-os_{version}.compatibility.json")
}

/// The formats in a release's [`formats_file`].
pub fn image_formats(bytes: &[u8]) -> Result<Compatibility, OsError> {
    // Not `Compatibility` itself, which refuses unknown fields: bun's answer
    // carries its version too, and a later bun may add more.
    #[derive(Deserialize)]
    struct Answer {
        protocol: u32,
        state: u32,
    }
    let answer: Answer =
        serde_json::from_slice(bytes).map_err(|e| OsError::FormatsFile(e.to_string()))?;
    Ok(Compatibility {
        protocol: answer.protocol,
        state: answer.state,
    })
}

/// Why OS `version`, whose bun speaks `image` formats, can't roll onto a
/// cluster speaking `running`, if it can't. `None` for either means it
/// isn't known, which is refused too: before 1.0 any change of formats
/// needs a fresh cluster, so unknown can't be taken for "the same".
///
/// The nodes would take the new image one at a time; the first one back
/// would refuse its own state and its peers, so the rollout could never
/// finish. A fresh cluster is the way across.
pub fn format_refusal(
    version: &str,
    running: Option<Compatibility>,
    image: Option<Compatibility>,
) -> Option<String> {
    const FRESH: &str = "install it on a fresh cluster instead: `relish netboot` and \
                         `relish machines claim`";
    let policy = crate::compatibility::POLICY_URL;
    let Some(running) = running else {
        return Some(format!(
            "the cluster doesn't report which formats it speaks, so OS {version} can't be \
             checked against them; {FRESH} (see {policy})"
        ));
    };
    let Some(image) = image else {
        return Some(format!(
            "OS {version} doesn't say which cluster formats its bun speaks (its SHA256SUMS \
             lists no {}; releases built before 0.3.5 don't), so it can't roll onto a \
             running cluster; {FRESH} (see {policy})",
            formats_file(version)
        ));
    };
    crate::upgrade::compatibility::format_jump(running, image).map(|jump| {
        format!(
            "OS {version}'s bun changes the cluster formats ({jump}), so it needs a fresh \
             cluster, not `relish os upgrade`; {FRESH} (see {policy})"
        )
    })
}

/// Parse `sha256sum` output: `<64 hex>  <name>` per line, `*` before the
/// name in binary mode. Names may not contain a slash: every artefact sits
/// beside its `SHA256SUMS`.
fn parse_sums(name: &str, bytes: &[u8]) -> Result<Vec<SumsEntry>, OsError> {
    let bad = |reason: String| OsError::SumsFormat {
        name: name.to_string(),
        reason,
    };
    let text = std::str::from_utf8(bytes).map_err(|_| bad("not UTF-8".to_string()))?;
    let mut entries = Vec::new();
    for (number, line) in text.lines().enumerate() {
        if line.is_empty() {
            continue;
        }
        let (digest, rest) = line
            .split_once(' ')
            .ok_or_else(|| bad(format!("line {} has no file name", number + 1)))?;
        let file = rest.trim_start_matches([' ', '*']);
        if !is_sha256(digest) || file.is_empty() || file.contains('/') {
            return Err(bad(format!("line {} isn't `<sha256>  <file>`", number + 1)));
        }
        entries.push(SumsEntry {
            sha256: digest.to_ascii_lowercase(),
            name: file.to_string(),
        });
    }
    if entries.is_empty() {
        return Err(bad("it lists no files".to_string()));
    }
    Ok(entries)
}

fn is_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::upgrade::signing::{generate_keypair, sign};
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD as BASE64;

    const SUMS: &[u8] =
        b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa  reliaburger-os_2026.41.0.raw.zst\n\
bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb *reliaburger-os_2026.41.0.efi\n";

    fn channel_bytes(version: &str, sums: &[u8]) -> Vec<u8> {
        format!(
            "{{\"architectures\":{{\"aarch64\":{{\"sums\":\"reliaburger-os_{version}.SHA256SUMS\",\"sums_sha256\":\"{}\",\"tag\":\"os-{version}-aarch64\"}}}},\"schema\":1,\"version\":\"{version}\"}}\n",
            sha256_hex(sums)
        )
        .into_bytes()
    }

    fn signed(bytes: &[u8]) -> (Vec<u8>, PublicKey) {
        let (pkcs8, public) = generate_keypair().unwrap();
        let signature = BASE64.decode(sign(&pkcs8, bytes).unwrap()).unwrap();
        (signature, public)
    }

    #[test]
    fn a_channel_signed_by_a_release_key_is_accepted() {
        let bytes = channel_bytes("2026.41.0", SUMS);
        let (signature, key) = signed(&bytes);
        let channel = OsChannel::verified(&bytes, &signature, &[key]).unwrap();
        assert_eq!(channel.os_version().unwrap(), "2026.41.0".parse().unwrap());
        assert_eq!(channel.architectures["aarch64"].tag, "os-2026.41.0-aarch64");
    }

    /// `scripts/release/os_release.py` signed `testdata/os-channel.json`
    /// with a throwaway key, so this checks the Python signer and the Rust
    /// verifier agree on the bytes.
    #[test]
    fn a_channel_from_the_release_script_verifies() {
        let key: PublicKey = BASE64
            .decode(include_str!("testdata/fixture-key.b64").trim())
            .unwrap()
            .try_into()
            .unwrap();
        let channel = OsChannel::verified(
            include_bytes!("testdata/os-channel.json"),
            include_bytes!("testdata/os-channel.json.sig"),
            &[key],
        )
        .unwrap();
        let entries = channel
            .verified_sums(
                "aarch64",
                include_bytes!("testdata/reliaburger-os_2026.41.0.SHA256SUMS"),
            )
            .unwrap();
        assert_eq!(entries[0].name, "reliaburger-os_2026.41.0.raw.zst");
    }

    /// A CI lab build's channel (`os_release.py lab-channel`, in
    /// `testdata/lab/`): the run's next version, signed with the run's
    /// throwaway key. It passes every rule a published channel does, so the
    /// lab exercises the same checks, but only that run's key vouches for it.
    #[test]
    fn a_lab_channel_verifies_against_its_runs_key_and_no_release_key() {
        let bytes = include_bytes!("testdata/lab/os-channel.json");
        let signature = include_bytes!("testdata/lab/os-channel.json.sig");
        let lab_key: PublicKey = BASE64
            .decode(include_str!("testdata/lab/lab-key.b64").trim())
            .unwrap()
            .try_into()
            .unwrap();
        let channel = OsChannel::verified(bytes, signature, &[lab_key]).unwrap();
        assert_eq!(channel.os_version().unwrap(), "2026.41.8".parse().unwrap());
        assert_eq!(channel.architectures["x86_64"].tag, "os-2026.41.8-x86_64");
        let entries = channel
            .verified_sums(
                "x86_64",
                include_bytes!("testdata/lab/reliaburger-os_2026.41.8.SHA256SUMS"),
            )
            .unwrap();
        // What bun stages for an update: the UKI and both /usr images.
        assert_eq!(
            crate::os::slot::wanted(&entries, &channel.version)
                .unwrap()
                .len(),
            3
        );

        let release_keys = crate::upgrade::keys::release_keys(&Default::default()).unwrap();
        assert_eq!(
            OsChannel::verified(bytes, signature, &release_keys),
            Err(OsError::ChannelSignature)
        );
    }

    /// A channel file as a later release's tooling might write it: a
    /// raised number, and a field this binary has never heard of at each
    /// level.
    fn later_channel_bytes(schema: u32, version: &str) -> Vec<u8> {
        let mut document: serde_json::Value =
            serde_json::from_slice(&channel_bytes(version, SUMS)).unwrap();
        document["schema"] = schema.into();
        document["added_by_a_later_release"] = serde_json::json!({ "anything": true });
        document["architectures"]["aarch64"]["added_later"] = "too".into();
        serde_json::to_vec(&document).unwrap()
    }

    /// A 1.0 node has to read the channel a later release publishes, or it
    /// could never be offered the OS that would upgrade it (#3404).
    #[test]
    fn a_channel_with_a_later_schema_and_fields_this_binary_doesnt_know_is_read() {
        for schema in [OLDEST_READABLE_CHANNEL_SCHEMA + 1, u32::MAX] {
            let bytes = later_channel_bytes(schema, "2026.41.0");
            let (signature, key) = signed(&bytes);
            let channel = OsChannel::verified(&bytes, &signature, &[key]).unwrap();
            assert_eq!(channel.schema, schema);
            assert_eq!(channel.os_version().unwrap(), "2026.41.0".parse().unwrap());
            assert_eq!(channel.architectures["aarch64"].tag, "os-2026.41.0-aarch64");
            assert!(channel.verified_sums("aarch64", SUMS).is_ok());
        }
    }

    #[test]
    fn a_channel_below_the_oldest_schema_is_refused_by_name() {
        let bytes = later_channel_bytes(OLDEST_READABLE_CHANNEL_SCHEMA - 1, "2026.41.0");
        let (signature, key) = signed(&bytes);
        assert_eq!(
            OsChannel::verified(&bytes, &signature, &[key]),
            Err(OsError::ChannelFormat(
                "schema 0 is older than 1, the oldest this binary reads".to_string()
            ))
        );
    }

    /// A later schema still has to carry what this binary needs.
    #[test]
    fn a_later_channel_that_lacks_a_field_this_binary_needs_is_refused() {
        let mut document: serde_json::Value =
            serde_json::from_slice(&later_channel_bytes(2, "2026.41.0")).unwrap();
        document.as_object_mut().unwrap().remove("version");
        let bytes = serde_json::to_vec(&document).unwrap();
        let (signature, key) = signed(&bytes);
        match OsChannel::verified(&bytes, &signature, &[key]) {
            Err(OsError::ChannelFormat(reason)) => {
                assert!(reason.contains("missing field `version`"), "{reason}")
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_channel_signed_by_another_key_is_refused() {
        let bytes = channel_bytes("2026.41.0", SUMS);
        let (signature, _) = signed(&bytes);
        let (_, other) = generate_keypair().unwrap();
        assert_eq!(
            OsChannel::verified(&bytes, &signature, &[other]),
            Err(OsError::ChannelSignature)
        );
    }

    #[test]
    fn a_channel_edited_after_signing_is_refused() {
        let bytes = channel_bytes("2026.41.0", SUMS);
        let (signature, key) = signed(&bytes);
        let edited = channel_bytes("2026.41.1", SUMS);
        assert_eq!(
            OsChannel::verified(&edited, &signature, &[key]),
            Err(OsError::ChannelSignature)
        );
    }

    #[test]
    fn a_signed_channel_whose_tag_or_sums_name_another_version_is_refused() {
        let text = String::from_utf8(channel_bytes("2026.41.0", SUMS))
            .unwrap()
            .replace(
                "\"tag\":\"os-2026.41.0-aarch64\"",
                "\"tag\":\"os-2026.40.0-aarch64\"",
            );
        let (signature, key) = signed(text.as_bytes());
        assert!(matches!(
            OsChannel::verified(text.as_bytes(), &signature, &[key]),
            Err(OsError::ChannelFormat(_))
        ));
    }

    #[test]
    fn sums_must_match_the_channel_digest() {
        let bytes = channel_bytes("2026.41.0", SUMS);
        let (signature, key) = signed(&bytes);
        let channel = OsChannel::verified(&bytes, &signature, &[key]).unwrap();
        let entries = channel.verified_sums("aarch64", SUMS).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1].name, "reliaburger-os_2026.41.0.efi");
        let mut tampered = SUMS.to_vec();
        tampered[0] = b'c';
        assert!(matches!(
            channel.verified_sums("aarch64", &tampered),
            Err(OsError::SumsDigest { .. })
        ));
        assert!(matches!(
            channel.verified_sums("x86_64", SUMS),
            Err(OsError::NoArchitecture { .. })
        ));
    }

    #[test]
    fn assets_are_checked_against_their_listed_digest() {
        let entries = parse_sums("s", SUMS).unwrap();
        let good = "a".repeat(64);
        check_asset(&entries, "s", "reliaburger-os_2026.41.0.raw.zst", &good).unwrap();
        assert!(matches!(
            check_asset(
                &entries,
                "s",
                "reliaburger-os_2026.41.0.raw.zst",
                &"c".repeat(64)
            ),
            Err(OsError::AssetDigest { .. })
        ));
        assert!(matches!(
            check_asset(&entries, "s", "other.raw", &good),
            Err(OsError::NotListed { .. })
        ));
    }

    #[test]
    fn signed_sums_need_a_trusted_signature_over_the_exact_bytes() {
        let (signature, key) = signed(SUMS);
        assert_eq!(signed_sums("s", SUMS, &signature, &[key]).unwrap().len(), 2);
        let (_, other) = generate_keypair().unwrap();
        assert_eq!(
            signed_sums("s", SUMS, &signature, &[other]),
            Err(OsError::SumsSignature { name: "s".into() })
        );
        let mut edited = SUMS.to_vec();
        edited[0] = b'c';
        assert!(signed_sums("s", &edited, &signature, &[key]).is_err());
    }

    #[test]
    fn malformed_sums_are_refused() {
        for bad in [&b""[..], b"zz  file\n", b"aaaa\n", b"\xff\xfe"] {
            assert!(parse_sums("s", bad).is_err(), "{bad:?}");
        }
        let path = format!("{}  ../etc/passwd\n", "a".repeat(64));
        assert!(parse_sums("s", path.as_bytes()).is_err());
    }

    const CLUSTER: Compatibility = Compatibility {
        protocol: 61,
        state: 76,
    };

    #[test]
    fn the_formats_file_is_named_for_its_version() {
        assert_eq!(
            formats_file("2026.48.0"),
            "reliaburger-os_2026.48.0.compatibility.json"
        );
    }

    #[test]
    fn the_formats_file_is_bun_s_compatibility_answer() {
        let formats = image_formats(br#"{"protocol":62,"state":77,"version":"0.3.5"}"#).unwrap();
        assert_eq!(
            formats,
            Compatibility {
                protocol: 62,
                state: 77
            }
        );
        // A later bun may say more; the two numbers are what count.
        assert!(image_formats(br#"{"protocol":62,"state":77,"commit":"abc"}"#).is_ok());
        for bad in [
            &b""[..],
            b"{}",
            br#"{"protocol":62}"#,
            br#"{"protocol":-1,"state":77}"#,
        ] {
            assert!(
                matches!(image_formats(bad), Err(OsError::FormatsFile(_))),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn an_image_whose_bun_speaks_the_cluster_s_formats_may_roll() {
        assert_eq!(
            format_refusal("2026.48.0", Some(CLUSTER), Some(CLUSTER)),
            None
        );
    }

    #[test]
    fn an_image_whose_bun_changes_the_formats_is_refused_naming_both_pairs() {
        let image = Compatibility {
            protocol: 62,
            state: 77,
        };
        let refusal = format_refusal("2026.48.0", Some(CLUSTER), Some(image)).unwrap();
        assert!(refusal.contains("2026.48.0"), "{refusal}");
        assert!(refusal.contains("protocol 61 -> 62"), "{refusal}");
        assert!(refusal.contains("state 76 -> 77"), "{refusal}");
        assert!(refusal.contains("relish netboot"), "{refusal}");
        assert!(refusal.contains("relish machines claim"), "{refusal}");
    }

    /// Before 1.0 there's no compatibility between formats, so a release
    /// that doesn't say which it speaks (every one built before 0.3.5) may
    /// be a jump: unknown is refused, not taken for "the same".
    #[test]
    fn an_image_that_doesn_t_say_its_formats_is_refused() {
        let refusal = format_refusal("2026.45.0", Some(CLUSTER), None).unwrap();
        assert!(
            refusal.contains("reliaburger-os_2026.45.0.compatibility.json"),
            "{refusal}"
        );
        assert!(refusal.contains("relish netboot"), "{refusal}");
        let refusal = format_refusal("2026.45.0", None, Some(CLUSTER)).unwrap();
        assert!(refusal.contains("doesn't report"), "{refusal}");
    }

    #[test]
    fn versions_order_numerically_and_round_trip() {
        let a: OsVersion = "2026.40.9".parse().unwrap();
        let b: OsVersion = "2026.40.10".parse().unwrap();
        let c: OsVersion = "2027.01.0".parse().unwrap();
        assert!(a < b && b < c);
        assert_eq!(b.to_string(), "2026.40.10");
        assert_eq!(c.to_string(), "2027.01.0");
        for bad in [
            "2026.4.0",
            "26.40.0",
            "2026.40",
            "2026.40.0.1",
            "2026.54.0",
            "v0.1.0",
        ] {
            assert!(bad.parse::<OsVersion>().is_err(), "{bad}");
        }
    }
}
