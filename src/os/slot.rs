//! Staging an OS update on an appliance node (W6): what `os-stage` did by
//! hand, now done by bun when the leader says so.
//!
//! The node fetches the target release's `SHA256SUMS` and its signature
//! from the release beside the channel (`…/os-<version>-<arch>/`), checks
//! the signature against the release keys, refuses a release whose bun
//! speaks other cluster formats than this one's (or doesn't say which, as
//! the release's `.compatibility.json` would, #2566), downloads the UKI and the two
//! `/usr` images into a root-only staging directory, checking each against
//! `SHA256SUMS`, and lets `systemd-sysupdate` copy them into the spare slot
//! and onto the ESP. Then it reboots. systemd-boot gives the new version
//! two tries; if neither reaches `boot-complete.target`, it falls back.
//!
//! What it's doing is kept in `os-update.json`, so after the reboot bun can
//! tell whether it came up on the version it staged or fell back, and say
//! so in `/v1/version`. The leader reads that, not a guess from a timeout.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

use super::rollout::{OsDirective, OsUpdateState};
use super::{
    OsError, SumsEntry, check_asset, format_refusal, formats_file, image_formats, signed_sums,
};
use crate::schema_floor::{SchemaFloor, SetAside};
use crate::upgrade::signing::{PublicKey, sha256_hex};

/// Where the appliance's sysupdate definitions live: only an appliance has
/// them, so they're also how bun knows it's running on one.
pub const DEFINITIONS: &str = "/usr/lib/reliaburger/sysupdate.d";

/// This machine's slot, once bun has looked. A machine runs one OS, so
/// the slot is process-wide: bun installs it at start-up (an appliance
/// only), and the API's handlers read it.
static INSTALLED: std::sync::OnceLock<Arc<OsSlot>> = std::sync::OnceLock::new();

/// Make `slot` this process's slot. Only the first call counts.
pub fn install(slot: Arc<OsSlot>) {
    let _ = INSTALLED.set(slot);
}

/// This process's slot, if it runs on an appliance.
pub fn installed() -> Option<Arc<OsSlot>> {
    INSTALLED.get().cloned()
}

/// The OS signing key baked into the image.
pub const IMAGE_KEY: &str = "/usr/lib/reliaburger/os-signing-key.pub.pem";

/// The version of the running image, from `os-release`'s `IMAGE_VERSION`.
pub fn image_version(os_release: &str) -> Option<String> {
    os_release
        .lines()
        .find_map(|line| line.strip_prefix("IMAGE_VERSION="))
        .map(|v| v.trim_matches('"').to_string())
        .filter(|v| !v.is_empty())
}

/// The files sysupdate needs from a release's `SHA256SUMS`: the UKI and the
/// two `/usr` images (whose names carry their partition UUIDs).
pub fn wanted(entries: &[SumsEntry], version: &str) -> Result<Vec<String>, String> {
    let prefix = format!("reliaburger-os_{version}.");
    let is_image = |rest: &str, kind: &str| {
        rest.strip_prefix(kind)
            .and_then(|r| r.strip_suffix(".raw.zst"))
            .is_some_and(|uuid| {
                !uuid.is_empty() && uuid.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
            })
    };
    let files: Vec<String> = entries
        .iter()
        .map(|e| e.name.clone())
        .filter(|name| {
            name.strip_prefix(&prefix).is_some_and(|rest| {
                rest == "efi" || is_image(rest, "usr.") || is_image(rest, "usr-verity.")
            })
        })
        .collect();
    if files.len() != 3 {
        return Err(format!(
            "the release doesn't list a UKI and both /usr images for {version}"
        ));
    }
    Ok(files)
}

/// The URL of `file` in the release `os-<version>-<arch>`, beside the
/// channel at `channel_url` (`…/releases/download/os-channel/os-channel.json`).
pub fn asset_url(
    channel_url: &str,
    version: &str,
    arch: &str,
    file: &str,
) -> Result<String, String> {
    let base = channel_url
        .rsplit_once("/os-channel/")
        .map(|(base, _)| base)
        .ok_or_else(|| format!("{channel_url} isn't …/os-channel/os-channel.json"))?;
    Ok(format!("{base}/os-{version}-{arch}/{file}"))
}

/// How much of the UKI [`OsSlot`] reads to find its PE header. The DOS
/// stub in front of it is a few hundred bytes in every UKI we build.
const PE_HEAD_BYTES: u64 = 4096;

/// The architecture a PE image (the UKI) is built for, by Rust's name for
/// it (`std::env::consts::ARCH`), from the first bytes of the file.
///
/// The DOS header starts `MZ` and holds the PE header's offset at 0x3c; the
/// PE header is `PE\0\0` followed by the machine type.
pub fn pe_architecture(head: &[u8]) -> Result<&'static str, String> {
    if !head.starts_with(b"MZ") {
        return Err("it isn't a PE image (no MZ header)".to_string());
    }
    let truncated = || "its PE header is cut short".to_string();
    let offset = head.get(0x3c..0x40).ok_or_else(truncated)?;
    let offset = u32::from_le_bytes([offset[0], offset[1], offset[2], offset[3]]) as usize;
    let header = offset
        .checked_add(6)
        .and_then(|end| head.get(offset..end))
        .ok_or_else(truncated)?;
    if &header[..4] != b"PE\0\0" {
        return Err("it isn't a PE image (no PE signature)".to_string());
    }
    match u16::from_le_bytes([header[4], header[5]]) {
        0x8664 => Ok("x86_64"),
        0xAA64 => Ok("aarch64"),
        other => Err(format!(
            "its PE machine type 0x{other:04x} is neither x86_64 nor aarch64"
        )),
    }
}

/// How systemd-boot counted this boot, from its `LoaderBootCountPath` EFI
/// variable and the entries beside it on the ESP.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootCount {
    /// Not counted: the entry has been blessed, or never had a counter.
    Uncounted,
    /// A try of an entry with tries left, or the last try with another
    /// entry to fall back to: an update on trial.
    Trial,
    /// An entry with no tries left, and no other entry systemd-boot could
    /// have booted instead. It boots one then, and counts it too (#2581).
    /// The boot check marks such a boot failed and doesn't reboot, since a
    /// reboot would only boot it again.
    OutOfTries,
}

impl BootCount {
    /// Reads the variable's contents as efivarfs shows them (four bytes of
    /// attributes, then the renamed entry's path in UTF-16), or `None` when
    /// it isn't set, with the names in the ESP's `EFI/Linux`, or `None`
    /// when they can't be listed.
    ///
    /// A boot is out of tries when its entry has none left (`+0-N`) and no
    /// other entry is blessed or has tries left: systemd-boot sorts
    /// entries with none left last, so it boots this one only then. It
    /// doesn't depend on how many tries this image gives an update, since
    /// the version that staged the entry chose them (0.3.0 to 0.3.2 gave
    /// three, so their third try reads `+0-3`), and the last try reads
    /// `+0-2` like an entry with none left. A count that can't be read, or
    /// an ESP that can't be listed, is a [`BootCount::Trial`], as the boot
    /// check takes it: a failed try then reboots, and systemd-boot falls
    /// back if it can.
    pub fn from_variable(contents: Option<&[u8]>, esp_entries: Option<&[String]>) -> Self {
        let Some(contents) = contents else {
            return Self::Uncounted;
        };
        let units: Vec<u16> = contents
            .get(4..)
            .unwrap_or_default()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .collect();
        let path = String::from_utf16_lossy(&units);
        let path = path.trim_end_matches('\0');
        let booted = path.rsplit('\\').next().unwrap_or(path);
        if !has_no_tries_left(booted) {
            return Self::Trial;
        }
        let Some(entries) = esp_entries else {
            return Self::Trial;
        };
        let another = entries
            .iter()
            .any(|name| name != booted && name.ends_with(".efi") && !has_no_tries_left(name));
        if another {
            Self::Trial
        } else {
            Self::OutOfTries
        }
    }
}

/// Whether an entry's file name says it has no tries left: `+0` or
/// `+0-<done>` before `.efi`, read from the last `+` as systemd-boot reads
/// its counter.
fn has_no_tries_left(name: &str) -> bool {
    let Some((_, counter)) = name
        .strip_suffix(".efi")
        .and_then(|stem| stem.rsplit_once('+'))
    else {
        return false;
    };
    let (left, done) = match counter.split_once('-') {
        Some((left, done)) => (left, Some(done)),
        None => (counter, None),
    };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    digits(left) && done.is_none_or(digits) && left.bytes().all(|b| b == b'0')
}

/// The tries counter of `version`'s entry `name` (`2-0` in
/// `reliaburger-os_<version>+2-0.efi`), if `name` is one of its counted
/// entries.
fn counter_of<'a>(name: &'a str, version: &str) -> Option<&'a str> {
    let counter = name
        .strip_prefix("reliaburger-os_")?
        .strip_prefix(version)?
        .strip_prefix('+')?
        .strip_suffix(".efi")?;
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let valid = match counter.split_once('-') {
        Some((left, done)) => digits(left) && digits(done),
        None => digits(counter),
    };
    valid.then_some(counter)
}

/// `version`'s entries among the ESP's `names` that have no tries left
/// (`+0-2`). systemd-boot skips them, while systemd-sysupdate counts the
/// version installed and writes no fresh entry, so the version could never
/// be staged again (#2602).
pub fn spent_entries(names: &[String], version: &str) -> Vec<String> {
    names
        .iter()
        .filter(|name| counter_of(name, version).is_some() && has_no_tries_left(name))
        .cloned()
        .collect()
}

/// Whether the ESP's `names` hold an entry of `version` systemd-boot
/// would boot: blessed, or with tries left.
pub fn has_bootable_entry(names: &[String], version: &str) -> bool {
    let blessed = format!("reliaburger-os_{version}.efi");
    names.iter().any(|name| {
        *name == blessed || (counter_of(name, version).is_some() && !has_no_tries_left(name))
    })
}

/// Remove `version`'s spent entries from the ESP's `EFI/Linux`, so
/// systemd-sysupdate sees the version as incomplete and writes it a fresh
/// entry, with fresh tries, from the files just checked. Its `/usr`
/// partitions stay: sysupdate keeps a version it's installing, and its
/// UKI pins them by their verity hash. Blocking: run it off the runtime.
fn remove_spent_entries(directory: &Path, version: &str) -> Result<(), String> {
    let names = esp_entries(directory)
        .ok_or_else(|| format!("can't list the ESP's {}", directory.display()))?;
    for name in spent_entries(&names, version) {
        crate::diag!(
            "bun: os update: removing {name}: it has no tries left, so systemd-sysupdate \
             wouldn't write {version} a fresh entry"
        );
        std::fs::remove_file(directory.join(&name)).map_err(|e| {
            format!(
                "{version}'s entry on the ESP, {name}, has no tries left, \
                 and removing it failed: {e}"
            )
        })?;
    }
    Ok(())
}

/// Refuse to reboot unless the ESP has an entry of `version` that
/// systemd-boot would boot. Otherwise it would boot the running version
/// again, and the update would look like a fallback from a version that
/// never booted. Blocking: run it off the runtime.
fn check_bootable(directory: &Path, version: &str) -> Result<(), String> {
    let names = esp_entries(directory)
        .ok_or_else(|| format!("can't list the ESP's {}", directory.display()))?;
    if has_bootable_entry(&names, version) {
        return Ok(());
    }
    match spent_entries(&names, version).first() {
        Some(name) => Err(format!(
            "{version}'s entry on the ESP, {name}, has no tries left, \
             so systemd-boot wouldn't boot it; not rebooting"
        )),
        None => Err(format!(
            "systemd-sysupdate left no entry for {version} on the ESP; not rebooting"
        )),
    }
}

/// The entries in the ESP's `EFI/Linux` directory, or `None` if it can't
/// be listed.
fn esp_entries(directory: &Path) -> Option<Vec<String>> {
    let names = std::fs::read_dir(directory)
        .ok()?
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .collect();
    Some(names)
}

/// What the saved state means once the node is up again on `running`: a
/// reboot into the target that left us on another version was a fallback.
///
/// `count` says how systemd-boot counted this boot. (It sets
/// `LoaderBootCountPath` at boot, and the variable stays for the whole
/// boot, blessed or not.) bun starts before the boot check passes, so a
/// trial boot of the target can still fail and fall back. It keeps
/// `Rebooting`, so that a fallback reads as one on the next start, until
/// [`OsSlot`] sees this boot blessed or a later boot of the target isn't
/// counted. A boot of the target with no tries left has failed: there was
/// nothing to fall back to.
pub fn after_boot(saved: OsUpdateState, running: Option<&str>, count: BootCount) -> OsUpdateState {
    match saved {
        OsUpdateState::Rebooting { target } if running == Some(target.as_str()) => match count {
            BootCount::Trial => OsUpdateState::Rebooting { target },
            BootCount::Uncounted => OsUpdateState::Idle,
            BootCount::OutOfTries => OsUpdateState::Failed {
                reason: format!(
                    "{target} failed its boot checks and is out of tries, but systemd-boot \
                     had no other version to boot, so the node runs it on a failed boot"
                ),
                target,
            },
        },
        OsUpdateState::Rebooting { target } => OsUpdateState::Failed {
            reason: format!(
                "booted {} instead: {target} failed its boot checks, so systemd-boot fell back",
                running.unwrap_or("an unknown version")
            ),
            target,
        },
        OsUpdateState::Staging { target } => OsUpdateState::Failed {
            target,
            reason: "bun restarted while staging the update".to_string(),
        },
        // Saved when the reboot command failed or bun restarted, after
        // sysupdate had put the target on the ESP: a later reboot booted
        // it after all. That boot is judged as any boot of a staged
        // target, so a stale failure doesn't outlive a blessed boot and
        // pause every resumed rollout.
        OsUpdateState::Failed { target, .. } if running == Some(target.as_str()) => {
            after_boot(OsUpdateState::Rebooting { target }, running, count)
        }
        other => other,
    }
}

/// What [`OsSlot::set_unreadable_state_aside`] did for a slot that
/// reported `unreadable`. Either way the slot reports something else now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StateSetAside {
    /// The file still couldn't be read, and was moved aside.
    Moved(SetAside),
    /// The file reads now (the read failed only when Bun started), so
    /// nothing was moved: the slot judged it as at start-up, and `state`
    /// is what it reports now.
    Reread { file: String, state: &'static str },
}

impl std::fmt::Display for StateSetAside {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StateSetAside::Moved(moved) => write!(
                f,
                "an admin set the saved state aside: {} is now {} (it couldn't be read: {}); \
                 this node takes OS updates again",
                moved.file, moved.moved_to, moved.reason
            ),
            StateSetAside::Reread { file, state } => write!(
                f,
                "the saved OS update state {file} can be read now, so nothing was moved: Bun \
                 has judged it as it does when it starts, and this node now reports {state}"
            ),
        }
    }
}

/// Why [`OsSlot::set_unreadable_state_aside`] did nothing of the kind.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SetAsideError {
    /// The slot read its saved state when Bun started, or there was none.
    #[error(
        "this node's saved OS update state can be read (it is {state}), so there is nothing \
         to set aside"
    )]
    Readable { state: &'static str },
    /// The file has gone since Bun started. No file is idle.
    #[error(
        "there is no saved OS update state at {file} any more, so there is nothing to set \
         aside; this node reports idle again"
    )]
    Gone { file: String },
    /// The move itself failed. The file is where it was.
    #[error("cannot move {file} aside: {error}")]
    Move { file: String, error: String },
}

/// A state's name, as `os-update.json` and `/v1/version` spell it.
fn state_name(state: &OsUpdateState) -> &'static str {
    match state {
        OsUpdateState::Idle => "idle",
        OsUpdateState::Staging { .. } => "staging",
        OsUpdateState::Rebooting { .. } => "rebooting",
        OsUpdateState::Failed { .. } => "failed",
        OsUpdateState::Unreadable { .. } => "unreadable",
        OsUpdateState::Unknown => "unknown",
    }
}

/// How the slot's log line and its refusal of an update end, for a saved
/// state it can't read: the command that ends it. Bun doesn't know its
/// node's name here, so the text asks for it.
const SET_ASIDE_HINT: &str =
    "`relish os set-aside --node NODE`, with this node's name, moves the file aside";

/// Judge `saved`, the state read from `os-update.json`, for a Bun running
/// `running`: what the slot reports, and whether this is a trial boot of
/// the update. The verdict is saved, as every start saves it.
///
/// This is the one place a saved state is judged: [`OsSlot::new`] at
/// start-up, and [`OsSlot::set_unreadable_state_aside`] for a file whose
/// read failed then and works now. It counts nothing itself. systemd-boot
/// counted the boot, and its count stays in the EFI variable for the whole
/// boot, so the verdict is the same whenever in this boot it is reached.
/// What must not happen is judging a state twice: a saved `rebooting` that
/// became `failed` would be judged again as a fresh failure. The slot's
/// state guards that, since only a slot still reporting `unreadable` gets
/// here after start-up. Blocking: run it off the runtime.
fn judge_saved(
    paths: &SlotPaths,
    running: Option<&str>,
    saved: OsUpdateState,
) -> (OsUpdateState, bool) {
    let count = BootCount::from_variable(
        std::fs::read(&paths.boot_count).ok().as_deref(),
        esp_entries(&paths.esp_entries).as_deref(),
    );
    let saved = after_boot(saved, running, count);
    let _ = save(&paths.state_file, &saved);
    // On a trial boot of the target, `Rebooting` stays on disk for the
    // next start to judge, but the reboot is done: nothing is under way.
    let trial = matches!(
        &saved,
        OsUpdateState::Rebooting { target } if running == Some(target.as_str())
    );
    let state = if trial { OsUpdateState::Idle } else { saved };
    (state, trial)
}

/// What [`OsSlot::set_unreadable_state_aside`] found on disk.
enum Reread {
    /// Still unreadable, and moved aside.
    Moved(SetAside),
    /// Readable now: the verdict [`judge_saved`] reached, and the trial.
    Judged(OsUpdateState, bool),
    /// No file any more.
    Gone,
    /// Still unreadable, and the move failed.
    MoveFailed(String),
}

/// What [`OsSlot::begin`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Begun {
    /// Staging started; the node reboots when it's done.
    Started,
    /// This version is staging or rebooting already.
    InProgress,
    /// The node runs this version already.
    Running,
}

/// Paths and commands, overridable for tests.
#[derive(Debug, Clone)]
pub struct SlotPaths {
    /// `os-update.json`.
    pub state_file: PathBuf,
    /// Where verified files wait for sysupdate.
    pub staging: PathBuf,
    /// `systemd-sysupdate --definitions=… update <version>`, as argv.
    pub sysupdate: Vec<String>,
    /// The reboot, as argv.
    pub reboot: Vec<String>,
    /// systemd-boot's `LoaderBootCountPath` EFI variable: present for the
    /// whole of a boot that started counted, even once it's blessed, and
    /// on one with no tries left too ([`BootCount`]).
    pub boot_count: PathBuf,
    /// The ESP's `EFI/Linux`, where systemd-boot found the entries it
    /// could boot.
    pub esp_entries: PathBuf,
    /// Succeeds once this boot is blessed (`boot-complete.target` reached),
    /// as argv.
    pub boot_complete: Vec<String>,
    /// How long staging waits on the network and on its commands.
    pub timeouts: StagingTimeouts,
}

/// How long staging waits before it gives up and reports `Failed`, so a
/// stalled download or a hung command ends the update instead of leaving
/// the node in `Staging` until bun restarts.
#[derive(Debug, Clone, Copy)]
pub struct StagingTimeouts {
    /// To connect to the release's host.
    pub connect: std::time::Duration,
    /// Between two reads of a download. There's no limit on a whole
    /// download: a gigabyte over a slow link takes many minutes.
    pub idle: std::time::Duration,
    /// For `systemd-sysupdate` to write the slot.
    pub sysupdate: std::time::Duration,
    /// For the reboot command to return.
    pub reboot: std::time::Duration,
}

impl Default for StagingTimeouts {
    fn default() -> Self {
        Self {
            connect: std::time::Duration::from_secs(30),
            idle: std::time::Duration::from_secs(60),
            sysupdate: std::time::Duration::from_secs(20 * 60),
            reboot: std::time::Duration::from_secs(2 * 60),
        }
    }
}

impl Default for SlotPaths {
    fn default() -> Self {
        Self {
            state_file: PathBuf::from("/var/lib/reliaburger/os-update.json"),
            staging: PathBuf::from("/var/lib/reliaburger/os-staging"),
            sysupdate: vec![
                "/usr/lib/systemd/systemd-sysupdate".into(),
                format!("--definitions={DEFINITIONS}"),
                "update".into(),
            ],
            reboot: vec!["systemctl".into(), "reboot".into()],
            boot_count: PathBuf::from(
                "/sys/firmware/efi/efivars/LoaderBootCountPath-4a67b082-0a4c-41cf-b6c7-440b29bb8c4f",
            ),
            // systemd-gpt-auto-generator mounts the ESP at /boot.
            esp_entries: PathBuf::from("/boot/EFI/Linux"),
            boot_complete: vec![
                "systemctl".into(),
                "is-active".into(),
                "-q".into(),
                "boot-complete.target".into(),
            ],
            timeouts: StagingTimeouts::default(),
        }
    }
}

/// An appliance node's OS slots: the running version, and the update in
/// progress.
pub struct OsSlot {
    paths: SlotPaths,
    arch: String,
    keys: Vec<PublicKey>,
    running: Option<String>,
    state: tokio::sync::Mutex<OsUpdateState>,
    /// On a trial boot of the update: a counted boot of the target that
    /// isn't blessed yet. Cleared, for good, once it is.
    trial: tokio::sync::Mutex<bool>,
}

impl OsSlot {
    /// The slot on this machine, or `None` if it isn't an appliance.
    ///
    /// It trusts `keys` (the release keys) and the OS signing key the
    /// running image carries. dm-verity guards that key as it guards the
    /// rest of `/usr`, so an image vouches for its successors: a published
    /// image names the release key, a lab build the lab key (#2967).
    pub fn detect(mut keys: Vec<PublicKey>) -> Option<Arc<Self>> {
        if !Path::new(DEFINITIONS).is_dir() {
            return None;
        }
        match std::fs::read_to_string(IMAGE_KEY)
            .map_err(|e| e.to_string())
            .and_then(|pem| crate::upgrade::signing::parse_pem_public_key(&pem))
        {
            Ok(key) if !keys.contains(&key) => keys.push(key),
            Ok(_) => {}
            Err(error) => crate::diag!("bun: OS updates: {IMAGE_KEY}: {error}"),
        }
        let running = image_version(&std::fs::read_to_string("/usr/lib/os-release").ok()?);
        Some(Self::new(
            SlotPaths::default(),
            std::env::consts::ARCH,
            keys,
            running,
        ))
    }

    /// A slot with explicit paths, reading the saved state from them.
    pub fn new(
        paths: SlotPaths,
        arch: &str,
        keys: Vec<PublicKey>,
        running: Option<String>,
    ) -> Arc<Self> {
        let saved = match load(&paths.state_file) {
            // No file: no update has run on this node.
            Ok(saved) => saved.unwrap_or_default(),
            Err(reason) => {
                // Not idle, and not saved: the file may hold the only
                // record that an update fell back, and the Bun that can
                // read it must still find it (#3492).
                let file = paths.state_file.display().to_string();
                crate::diag!(
                    "bun: os update: cannot read the saved state {file}: {reason}; it is \
                     left as it is, and this node takes no OS update while it is there; \
                     {SET_ASIDE_HINT}"
                );
                return Arc::new(Self {
                    paths,
                    arch: arch.to_string(),
                    keys,
                    running,
                    state: tokio::sync::Mutex::new(OsUpdateState::Unreadable { file, reason }),
                    trial: tokio::sync::Mutex::new(false),
                });
            }
        };
        let (state, trial) = judge_saved(&paths, running.as_deref(), saved);
        Arc::new(Self {
            paths,
            arch: arch.to_string(),
            keys,
            running,
            state: tokio::sync::Mutex::new(state),
            trial: tokio::sync::Mutex::new(trial),
        })
    }

    /// Whether this node runs a trial boot of an update: the target, on a
    /// counted boot nobody has blessed yet. Such a boot can still fail its
    /// boot check and fall back, so the leader doesn't count the node done,
    /// and the node takes no other update. Once the boot is blessed, the
    /// saved `Rebooting` becomes `Idle`.
    pub async fn on_trial(&self) -> bool {
        let mut trial = self.trial.lock().await;
        if !*trial {
            return false;
        }
        let blessed = run(
            &self.paths.boot_complete,
            &[],
            std::time::Duration::from_secs(5),
        )
        .await
        .is_ok();
        if !blessed {
            return true;
        }
        *trial = false;
        if let Err(error) = save_off_runtime(&self.paths.state_file, &OsUpdateState::Idle).await {
            crate::diag!("bun: os update: saving its state: {error}");
        }
        false
    }

    /// The running image version.
    pub fn running(&self) -> Option<&str> {
        self.running.as_deref()
    }

    /// The update in progress, or how the last one ended.
    pub async fn state(&self) -> OsUpdateState {
        self.state.lock().await.clone()
    }

    /// Start updating to `directive.version`, unless it's running or under
    /// way already. Staging carries on in the background and ends in a
    /// reboot, or in [`OsUpdateState::Failed`].
    pub async fn begin(self: &Arc<Self>, directive: &OsDirective) -> Result<Begun, String> {
        if self.running.as_deref() == Some(directive.version.as_str()) {
            return Ok(Begun::Running);
        }
        // Staging now would overwrite the `Rebooting` that tells a fallback
        // from this boot apart.
        if self.on_trial().await {
            return Err(format!(
                "{} is still on its trial boot; it takes another update once the boot is blessed",
                self.running.as_deref().unwrap_or("this version")
            ));
        }
        let mut state = self.state.lock().await;
        match &*state {
            OsUpdateState::Staging { target } | OsUpdateState::Rebooting { target } => {
                return if *target == directive.version {
                    Ok(Begun::InProgress)
                } else {
                    Err(format!("already updating to {target}"))
                };
            }
            // Staging would save over a file this Bun couldn't read.
            OsUpdateState::Unreadable { file, reason } => {
                return Err(format!(
                    "this node can't read its saved OS update state ({file}: {reason}), so \
                     it takes no update; {SET_ASIDE_HINT}"
                ));
            }
            // Only a reader of another node's answer holds this.
            OsUpdateState::Unknown => {
                return Err("this node's OS update state is unknown".to_string());
            }
            OsUpdateState::Idle | OsUpdateState::Failed { .. } => {}
        }
        *state = OsUpdateState::Staging {
            target: directive.version.clone(),
        };
        save_off_runtime(&self.paths.state_file, &state)
            .await
            .map_err(|e| e.to_string())?;
        drop(state);
        let slot = Arc::clone(self);
        let directive = directive.clone();
        tokio::spawn(async move { slot.update(directive).await });
        Ok(Begun::Started)
    }

    /// Move the saved state aside, at an admin's explicit request, if this
    /// Bun couldn't read it: `POST /v1/os/state/set-aside`. The file goes
    /// to a new name beside it with its bytes as they were, the slot
    /// reports idle (no file is idle), and the node takes updates again,
    /// with no restart. Bun never calls this by itself (#3492).
    ///
    /// The file is read again first. If it reads now (the failure at
    /// start-up was a passing one), nothing is moved: it is judged as at
    /// start-up ([`judge_saved`]), the slot reports the verdict in place of
    /// `unreadable`, and the answer is [`StateSetAside::Reread`]. That
    /// happens once: afterwards the slot's state is one it read, and a
    /// request is refused as [`SetAsideError::Readable`] before any file
    /// is opened. A file that has gone is idle, as no file is.
    pub async fn set_unreadable_state_aside(&self) -> Result<StateSetAside, SetAsideError> {
        // Held across the re-read and the move, so no update begins, and
        // no second request judges the file, in between.
        let mut state = self.state.lock().await;
        let OsUpdateState::Unreadable { file, .. } = &*state else {
            return Err(SetAsideError::Readable {
                state: state_name(&state),
            });
        };
        let file = file.clone();
        let paths = self.paths.clone();
        let running = self.running.clone();
        let named = file.clone();
        let found = tokio::task::spawn_blocking(move || {
            let reason = match load(&paths.state_file) {
                Ok(Some(saved)) => {
                    let (judged, trial) = judge_saved(&paths, running.as_deref(), saved);
                    return Reread::Judged(judged, trial);
                }
                Ok(None) => return Reread::Gone,
                Err(reason) => reason,
            };
            match crate::schema_floor::set_aside(&paths.state_file, std::time::SystemTime::now()) {
                Ok(moved_to) => Reread::Moved(SetAside {
                    file: named,
                    moved_to: moved_to.display().to_string(),
                    reason,
                }),
                Err(error) => Reread::MoveFailed(error.to_string()),
            }
        })
        .await
        .unwrap_or_else(|error| Reread::MoveFailed(error.to_string()));
        match found {
            Reread::Moved(moved) => {
                let moved = StateSetAside::Moved(moved);
                crate::diag!("bun: os update: {moved}");
                *state = OsUpdateState::Idle;
                Ok(moved)
            }
            Reread::Judged(judged, trial) => {
                let reread = StateSetAside::Reread {
                    file,
                    state: state_name(&judged),
                };
                crate::diag!("bun: os update: {reread}");
                // Nothing holds `trial` while it waits for `state`, so the
                // order can't deadlock.
                *self.trial.lock().await = trial;
                *state = judged;
                Ok(reread)
            }
            Reread::Gone => {
                *state = OsUpdateState::Idle;
                Err(SetAsideError::Gone { file })
            }
            Reread::MoveFailed(error) => Err(SetAsideError::Move { file, error }),
        }
    }

    async fn update(&self, directive: OsDirective) {
        let target = directive.version.clone();
        let next = match self.stage(&directive).await {
            Ok(()) => OsUpdateState::Rebooting {
                target: target.clone(),
            },
            Err(reason) => OsUpdateState::Failed {
                target: target.clone(),
                reason,
            },
        };
        let rebooting = matches!(next, OsUpdateState::Rebooting { .. });
        // Saved before it's reported, under the lock, as `begin` does: a
        // caller that reads the new state finds it on disk too, and no
        // save is still in flight behind it (#3039).
        let mut state = self.state.lock().await;
        if let Err(error) = save_off_runtime(&self.paths.state_file, &next).await {
            crate::diag!("bun: os update: saving its state: {error}");
        }
        *state = next;
        drop(state);
        if rebooting {
            crate::diag!("bun: os update: {target} staged; rebooting into it");
            if let Err(error) = run(&self.paths.reboot, &[], self.paths.timeouts.reboot).await {
                let failed = OsUpdateState::Failed {
                    target,
                    reason: format!("rebooting: {error}"),
                };
                let mut state = self.state.lock().await;
                let _ = save_off_runtime(&self.paths.state_file, &failed).await;
                *state = failed;
            }
        }
    }

    /// Download, check and hand `directive.version` to sysupdate.
    async fn stage(&self, directive: &OsDirective) -> Result<(), String> {
        let version = &directive.version;
        let url = |file: &str| asset_url(&directive.channel_url, version, &self.arch, file);
        let timeouts = self.paths.timeouts;
        let client = staging_client(&timeouts)?;
        let sums_name = format!("reliaburger-os_{version}.SHA256SUMS");
        let sums = fetch(&client, &url(&sums_name)?, timeouts.idle).await?;
        let signature = fetch(&client, &url(&format!("{sums_name}.sig"))?, timeouts.idle).await?;
        let entries = signed_sums(&sums_name, &sums, &signature, &self.keys)
            .map_err(|e: OsError| e.to_string())?;
        let files = wanted(&entries, version)?;
        self.check_formats(
            &client,
            &entries,
            &sums_name,
            version,
            &url(&formats_file(version))?,
        )
        .await?;

        let staging = self.paths.staging.clone();
        let incoming = tokio::task::spawn_blocking(move || empty_incoming(&staging))
            .await
            .map_err(|e| e.to_string())??;
        for file in &files {
            crate::diag!("bun: os update: fetching {file}");
            let digest =
                download(&client, &url(file)?, &incoming.join(file), timeouts.idle).await?;
            check_asset(&entries, &sums_name, file, &digest).map_err(|e| e.to_string())?;
        }
        // The signed sums name no architecture, and both builds name their
        // files the same, so the UKI's own header is what says whose it is.
        let uki = files
            .iter()
            .find(|file| file.ends_with(".efi"))
            .ok_or_else(|| "the release has no UKI".to_string())?;
        self.check_architecture(&incoming.join(uki)).await?;
        let staging = self.paths.staging.clone();
        tokio::task::spawn_blocking(move || promote_incoming(&staging, &incoming, &files))
            .await
            .map_err(|e| e.to_string())??;
        let esp = self.paths.esp_entries.clone();
        let target = version.clone();
        tokio::task::spawn_blocking(move || remove_spent_entries(&esp, &target))
            .await
            .map_err(|e| e.to_string())??;
        crate::diag!("bun: os update: {version} checked; running systemd-sysupdate");
        run(
            &self.paths.sysupdate,
            &[version.as_str()],
            timeouts.sysupdate,
        )
        .await?;
        let esp = self.paths.esp_entries.clone();
        let target = version.clone();
        tokio::task::spawn_blocking(move || check_bootable(&esp, &target))
            .await
            .map_err(|e| e.to_string())?
    }
}

impl OsSlot {
    /// Refuse a release whose bun speaks other cluster formats than this
    /// one, or doesn't say which (#2566), before any image is downloaded.
    /// `relish os upgrade` checks the same first; this holds when that's
    /// bypassed, and it's the only check against this node's own bun.
    async fn check_formats(
        &self,
        client: &reqwest::Client,
        entries: &[SumsEntry],
        sums_name: &str,
        version: &str,
        url: &str,
    ) -> Result<(), String> {
        let name = formats_file(version);
        let image = if entries.iter().any(|entry| entry.name == name) {
            let bytes = fetch(client, url, self.paths.timeouts.idle).await?;
            check_asset(entries, sums_name, &name, &sha256_hex(&bytes))
                .map_err(|e| e.to_string())?;
            Some(image_formats(&bytes).map_err(|e| e.to_string())?)
        } else {
            None
        };
        match format_refusal(version, Some(crate::compatibility::CURRENT), image) {
            Some(refusal) => Err(refusal),
            None => Ok(()),
        }
    }

    /// Refuse a UKI built for another architecture than this node's.
    async fn check_architecture(&self, uki: &Path) -> Result<(), String> {
        use tokio::io::AsyncReadExt;
        let mut head = Vec::new();
        crate::off_runtime_drop::open(uki)
            .await
            .map_err(|e| format!("{}: {e}", uki.display()))?
            .take(PE_HEAD_BYTES)
            .read_to_end(&mut head)
            .await
            .map_err(|e| format!("{}: {e}", uki.display()))?;
        let built_for = pe_architecture(&head).map_err(|e| format!("the release's UKI: {e}"))?;
        if built_for != self.arch {
            return Err(format!(
                "the release's UKI is for {built_for}, this node is {}",
                self.arch
            ));
        }
        Ok(())
    }
}

/// The HTTP client staging downloads with. No total timeout: a gigabyte
/// over a slow link takes many minutes. `read_timeout` is reqwest's idle
/// timeout between reads.
fn staging_client(timeouts: &StagingTimeouts) -> Result<reqwest::Client, String> {
    crate::http_client::builder()
        .user_agent("bun")
        .connect_timeout(timeouts.connect)
        .read_timeout(timeouts.idle)
        .build()
        .map_err(|e| e.to_string())
}

/// Make the private staging directory and an empty `.incoming` inside it,
/// where downloads land until they're checked. Blocking: run it off the
/// runtime.
fn empty_incoming(staging: &Path) -> Result<std::path::PathBuf, String> {
    std::fs::create_dir_all(staging).map_err(|e| e.to_string())?;
    set_private(staging)?;
    let incoming = staging.join(".incoming");
    let _ = std::fs::remove_dir_all(&incoming);
    std::fs::create_dir_all(&incoming).map_err(|e| e.to_string())?;
    Ok(incoming)
}

/// Replace what `staging` holds with the checked `files` from `incoming`, so
/// only verified files, and only this version's, reach sysupdate. Blocking:
/// run it off the runtime.
fn promote_incoming(staging: &Path, incoming: &Path, files: &[String]) -> Result<(), String> {
    for entry in std::fs::read_dir(staging).map_err(|e| e.to_string())? {
        let path = entry.map_err(|e| e.to_string())?.path();
        if path.is_file() {
            std::fs::remove_file(&path).map_err(|e| e.to_string())?;
        }
    }
    for file in files {
        std::fs::rename(incoming.join(file), staging.join(file)).map_err(|e| e.to_string())?;
    }
    let _ = std::fs::remove_dir_all(incoming);
    Ok(())
}

fn save(path: &Path, state: &OsUpdateState) -> std::io::Result<()> {
    let bytes = encode(state).map_err(std::io::Error::other)?;
    crate::appliance::prepare::write_atomic(path, &bytes, 0o600)
}

/// The `schema` numbers of `os-update.json` this binary reads, and the one
/// it writes. The file crosses OS releases in both directions (the new
/// image's Bun reads the old one's, and after a fallback the old one reads
/// the new one's), so the number is a floor: see [`crate::schema_floor`].
pub const STATE_SCHEMA: SchemaFloor = SchemaFloor {
    oldest: 1,
    current: 1,
};

/// `os-update.json`: the state, with the file's `schema` beside its
/// fields (`{"schema":1,"state":"rebooting","target":"…"}`).
#[derive(Serialize, Deserialize)]
struct SavedState {
    schema: u32,
    #[serde(flatten)]
    state: OsUpdateState,
}

/// The bytes [`save`] writes for `state`.
pub(super) fn encode(state: &OsUpdateState) -> serde_json::Result<Vec<u8>> {
    serde_json::to_vec(&SavedState {
        schema: STATE_SCHEMA.current,
        state: state.clone(),
    })
}

/// Read the saved state: `Ok(None)` if there is no file, and the reason if
/// there is one this binary can't read. A read error, a `schema` below the
/// floor, a shape that doesn't decode and a state name this binary doesn't
/// have are all reasons, and none of them is idle.
fn load(path: &Path) -> Result<Option<OsUpdateState>, String> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("cannot read it: {error}")),
    };
    let saved: SavedState = STATE_SCHEMA.decode(&bytes)?;
    match saved.state {
        // Nothing saves these two, so a file that names one isn't ours to
        // judge either.
        OsUpdateState::Unknown | OsUpdateState::Unreadable { .. } => {
            let name = serde_json::from_slice::<serde_json::Value>(&bytes)
                .ok()
                .and_then(|document| document.get("state").cloned())
                .unwrap_or_default();
            Err(format!(
                "schema {} (this Bun reads {STATE_SCHEMA}): unknown state {name}",
                saved.schema
            ))
        }
        state => Ok(Some(state)),
    }
}

/// [`save`] on the blocking pool: bun's API answers the stage request while
/// the state file is written and flushed.
async fn save_off_runtime(path: &Path, state: &OsUpdateState) -> std::io::Result<()> {
    let (path, state) = (path.to_path_buf(), state.clone());
    tokio::task::spawn_blocking(move || save(&path, &state))
        .await
        .map_err(std::io::Error::other)?
}

#[cfg(unix)]
fn set_private(dir: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())
}

#[cfg(not(unix))]
fn set_private(_dir: &Path) -> Result<(), String> {
    Ok(())
}

/// The most [`fetch`] reads: `SHA256SUMS` and its signature are a few KiB.
const MAX_FETCH_BYTES: usize = 1024 * 1024;

/// Run `argv` with `extra` arguments, giving up after `limit`. The child is
/// killed when it's given up on, so a hung `systemd-sysupdate` doesn't
/// outlive the update it belonged to.
async fn run(argv: &[String], extra: &[&str], limit: std::time::Duration) -> Result<(), String> {
    let (program, args) = argv.split_first().ok_or_else(|| "no command".to_string())?;
    let output = tokio::process::Command::new(program)
        .args(args)
        .args(extra)
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(limit, output)
        .await
        .map_err(|_| format!("{program} didn't finish within {} s", limit.as_secs_f32()))?
        .map_err(|e| format!("{program}: {e}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "{program} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

/// How far a download got: what a stall reports, so its timing can be
/// checked against the log (#2418).
struct Progress {
    started: std::time::Instant,
    received: u64,
}

impl Progress {
    fn new() -> Self {
        Self {
            started: std::time::Instant::now(),
            received: 0,
        }
    }

    fn stalled(&self, url: &str, idle: std::time::Duration) -> String {
        format!(
            "{url}: download stalled for {} s, after {} bytes in {:.0} s",
            idle.as_secs_f32(),
            self.received,
            self.started.elapsed().as_secs_f32()
        )
    }
}

/// The next chunk of a download, or an error once none has arrived for
/// `idle`: time without a byte, not since the download began. The
/// client's own read timeout, reset by every read, should fire first; this
/// holds the bound whatever the client does.
async fn next_chunk<S, Chunk>(
    stream: &mut S,
    url: &str,
    idle: std::time::Duration,
    progress: &mut Progress,
) -> Result<Option<Chunk>, String>
where
    S: futures_util::Stream<Item = reqwest::Result<Chunk>> + Unpin,
    Chunk: AsRef<[u8]>,
{
    match tokio::time::timeout(idle, stream.next()).await {
        Err(_) => Err(progress.stalled(url, idle)),
        Ok(None) => Ok(None),
        Ok(Some(Ok(chunk))) => {
            progress.received += chunk.as_ref().len() as u64;
            Ok(Some(chunk))
        }
        Ok(Some(Err(e))) if e.is_timeout() => Err(progress.stalled(url, idle)),
        Ok(Some(Err(e))) => Err(format!("{url}: {e}")),
    }
}

/// A small file, whole: at most [`MAX_FETCH_BYTES`].
async fn fetch(
    client: &reqwest::Client,
    url: &str,
    idle: std::time::Duration,
) -> Result<Vec<u8>, String> {
    let mut progress = Progress::new();
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("{url}: {e}"))?;
    if !response.status().is_success() {
        return Err(format!("{url}: {}", response.status()));
    }
    let mut body = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = next_chunk(&mut stream, url, idle, &mut progress).await? {
        if body.len() + chunk.len() > MAX_FETCH_BYTES {
            return Err(format!("{url}: larger than {MAX_FETCH_BYTES} bytes"));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Stream `url` into `path`, returning its SHA-256.
async fn download(
    client: &reqwest::Client,
    url: &str,
    path: &Path,
    idle: std::time::Duration,
) -> Result<String, String> {
    let mut progress = Progress::new();
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("{url}: {e}"))?;
    if !response.status().is_success() {
        return Err(format!("{url}: {}", response.status()));
    }
    let mut file = crate::off_runtime_drop::create(path)
        .await
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = next_chunk(&mut stream, url, idle, &mut progress).await? {
        hasher.update(&chunk);
        file.write_all(&chunk)
            .await
            .map_err(|e| format!("{}: {e}", path.display()))?;
    }
    file.sync_all()
        .await
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(hex::encode(hasher.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh Ed25519 key: a function that signs with it (raw signature),
    /// and its public half.
    fn keypair() -> (impl Fn(&[u8]) -> Vec<u8> + Clone, PublicKey) {
        use base64::Engine as _;
        let (pkcs8, public) = crate::upgrade::signing::generate_keypair().unwrap();
        let sign = move |bytes: &[u8]| {
            base64::engine::general_purpose::STANDARD
                .decode(crate::upgrade::signing::sign(&pkcs8, bytes).unwrap())
                .unwrap()
        };
        (sign, public)
    }

    fn entry(name: &str) -> SumsEntry {
        SumsEntry {
            sha256: "a".repeat(64),
            name: name.into(),
        }
    }

    #[test]
    fn the_image_version_comes_from_os_release() {
        assert_eq!(
            image_version("ID=ubuntu\nIMAGE_VERSION=\"2026.41.0\"\n").as_deref(),
            Some("2026.41.0")
        );
        assert_eq!(image_version("ID=ubuntu\n"), None);
    }

    #[test]
    fn sysupdate_gets_the_uki_and_both_usr_images_and_nothing_else() {
        let entries = [
            entry("reliaburger-os_2026.42.0.raw.zst"),
            entry("reliaburger-os_2026.42.0.efi"),
            entry("reliaburger-os_2026.42.0.usr.0a1b-2c.raw.zst"),
            entry("reliaburger-os_2026.42.0.usr-verity.3d4e.raw.zst"),
            entry("reliaburger-os_2026.41.0.efi"),
            entry("reliaburger-os-installer_2026.42.0.efi"),
            entry("boot.ipxe"),
        ];
        assert_eq!(
            wanted(&entries, "2026.42.0").unwrap(),
            [
                "reliaburger-os_2026.42.0.efi",
                "reliaburger-os_2026.42.0.usr.0a1b-2c.raw.zst",
                "reliaburger-os_2026.42.0.usr-verity.3d4e.raw.zst"
            ]
        );
        assert!(wanted(&entries[..2], "2026.42.0").is_err());
    }

    #[test]
    fn the_uki_s_pe_header_names_its_architecture() {
        assert_eq!(pe_architecture(&pe_header(0x8664)), Ok("x86_64"));
        assert_eq!(pe_architecture(&pe_header(0xAA64)), Ok("aarch64"));
        assert!(
            pe_architecture(&pe_header(0x014c))
                .unwrap_err()
                .contains("0x014c")
        );
    }

    #[test]
    fn a_file_that_is_not_a_whole_pe_header_names_no_architecture() {
        let whole = pe_header(0x8664);
        assert!(pe_architecture(b"uki").is_err(), "no MZ");
        assert!(pe_architecture(&whole[..0x3e]).is_err(), "no offset");
        assert!(pe_architecture(&whole[..0x44]).is_err(), "no machine");
        let mut far = whole.clone();
        far[0x3c..0x40].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(pe_architecture(&far).is_err(), "offset past the end");
        let mut unsigned = whole;
        unsigned[0x40] = b'X';
        assert!(pe_architecture(&unsigned).is_err(), "no PE signature");
    }

    #[test]
    fn the_release_sits_beside_the_channel() {
        assert_eq!(
            asset_url(
                "https://github.com/r/r/releases/download/os-channel/os-channel.json",
                "2026.42.0",
                "x86_64",
                "f"
            )
            .unwrap(),
            "https://github.com/r/r/releases/download/os-2026.42.0-x86_64/f"
        );
        assert!(asset_url("https://example/channel.json", "v", "a", "f").is_err());
    }

    #[test]
    fn a_reboot_that_lands_elsewhere_is_a_fallback() {
        let rebooting = OsUpdateState::Rebooting {
            target: "2026.42.0".into(),
        };
        assert_eq!(
            after_boot(rebooting.clone(), Some("2026.42.0"), BootCount::Uncounted),
            OsUpdateState::Idle
        );
        assert!(matches!(
            after_boot(rebooting, Some("2026.41.0"), BootCount::Uncounted),
            OsUpdateState::Failed { reason, .. } if reason.starts_with("booted 2026.41.0 instead")
        ));
        assert!(matches!(
            after_boot(
                OsUpdateState::Staging { target: "x".into() },
                Some("y"),
                BootCount::Uncounted
            ),
            OsUpdateState::Failed { .. }
        ));
        assert_eq!(
            after_boot(OsUpdateState::Idle, Some("y"), BootCount::Uncounted),
            OsUpdateState::Idle
        );
    }

    /// bun starts on the target's first, counted boot, before the boot
    /// check has passed. If that boot then fails its checks and
    /// systemd-boot falls back, the next start must still see a fallback.
    #[test]
    fn a_fallback_after_bun_started_on_the_trial_boot_is_still_a_failure() {
        let rebooting = OsUpdateState::Rebooting {
            target: "2026.42.0".into(),
        };
        let on_trial = after_boot(rebooting.clone(), Some("2026.42.0"), BootCount::Trial);
        assert_eq!(on_trial, rebooting, "a counted boot isn't blessed yet");
        // bun restarts within the trial: still on trial.
        let on_trial = after_boot(on_trial, Some("2026.42.0"), BootCount::Trial);
        assert!(matches!(
            after_boot(on_trial.clone(), Some("2026.41.0"), BootCount::Uncounted),
            OsUpdateState::Failed { target, .. } if target == "2026.42.0"
        ));
        // Blessed: the next boot of the target isn't counted.
        assert_eq!(
            after_boot(on_trial, Some("2026.42.0"), BootCount::Uncounted),
            OsUpdateState::Idle
        );
    }

    /// `LoaderBootCountPath` as efivarfs shows it: four bytes of
    /// attributes, then the entry's path in UTF-16, NUL-terminated.
    fn boot_count_variable(entry: &str) -> Vec<u8> {
        let mut bytes = vec![6, 0, 0, 0];
        for unit in format!("\\EFI\\Linux\\{entry}\0").encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        bytes
    }

    /// What systemd-boot found on the ESP's `EFI/Linux` at this boot.
    fn entries(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    /// A boot is out of tries when its entry has none left and the ESP
    /// has no other entry systemd-boot could have booted instead: a
    /// blessed one, or one with tries left. The last try reads `+0-2`, and
    /// with the previous version still there it's a real try (#2581).
    #[test]
    fn a_boot_is_out_of_tries_only_when_systemd_boot_had_nothing_else() {
        let previous = "reliaburger-os_2026.48.0.efi";
        for (entry, others, expected) in [
            ("reliaburger-os_2026.49.0+1-1.efi", vec![], BootCount::Trial),
            (
                "reliaburger-os_2026.49.0+0-2.efi",
                vec![previous],
                BootCount::Trial,
            ),
            (
                "reliaburger-os_2026.49.0+0-2.efi",
                vec![],
                BootCount::OutOfTries,
            ),
            (
                "reliaburger-os_2026.49.0+0-3.efi",
                vec![],
                BootCount::OutOfTries,
            ),
            (
                "reliaburger-os_2026.49.0+0-11.efi",
                vec![],
                BootCount::OutOfTries,
            ),
            ("rb+0-3.efi", vec![], BootCount::OutOfTries),
            // The other entry has used up its tries too: both versions bad.
            (
                "reliaburger-os_2026.49.0+0-3.efi",
                vec!["reliaburger-os_2026.48.0+0-2.efi"],
                BootCount::OutOfTries,
            ),
            (
                "reliaburger-os_2026.49.0+0-3.efi",
                vec!["reliaburger-os_2026.48.0+0.efi"],
                BootCount::OutOfTries,
            ),
            // Another with tries left, or blessed, is what systemd-boot
            // picks next.
            (
                "reliaburger-os_2026.49.0+0-3.efi",
                vec!["reliaburger-os_2026.50.0+1-1.efi"],
                BootCount::Trial,
            ),
            (
                "reliaburger-os_2026.49.0+0-3.efi",
                vec![previous],
                BootCount::Trial,
            ),
        ] {
            let mut on_esp = entries(&others);
            on_esp.push(entry.to_string());
            assert_eq!(
                BootCount::from_variable(Some(&boot_count_variable(entry)), Some(&on_esp)),
                expected,
                "{entry} beside {others:?}"
            );
        }
        assert_eq!(
            BootCount::from_variable(None, Some(&[])),
            BootCount::Uncounted
        );
    }

    /// A node that updates from 0.3.0–0.3.2 gets the tries that version's
    /// `10-uki.transfer` gave (`TriesLeft=3`), not this image's: its third
    /// try reads `+0-3`. With the old version still on the ESP that's a
    /// real try, which falls back if it fails. And an entry staged with
    /// more tries than this image gives, with nothing beside it, is out of
    /// tries once it has none left, however many it had.
    #[test]
    fn the_count_doesnt_depend_on_the_tries_this_image_gives() {
        let old = "reliaburger-os_2026.47.0.efi";
        let third_try = "reliaburger-os_2026.50.0+0-3.efi";
        assert_eq!(
            BootCount::from_variable(
                Some(&boot_count_variable(third_try)),
                Some(&entries(&[old, third_try]))
            ),
            BootCount::Trial
        );
        for entry in [
            "reliaburger-os_2026.50.0+0-5.efi",
            "reliaburger-os_2026.50.0+0-6.efi",
        ] {
            assert_eq!(
                BootCount::from_variable(
                    Some(&boot_count_variable(entry)),
                    Some(&entries(&[entry]))
                ),
                BootCount::OutOfTries,
                "{entry}"
            );
        }
    }

    /// Falling back is the safe side: a count bun can't read is a trial,
    /// as the boot check takes it, and so is a boot with no tries left
    /// when bun can't list the ESP to see what else systemd-boot had.
    #[test]
    fn a_count_that_can_t_be_read_is_a_trial() {
        let lone = entries(&["rb+0-3.efi"]);
        for bytes in [
            Vec::new(),
            vec![6, 0, 0, 0],
            vec![6, 0, 0, 0, 0xd8],
            boot_count_variable("rb.efi"),
            boot_count_variable("rb+0-x.efi"),
        ] {
            assert_eq!(
                BootCount::from_variable(Some(&bytes), Some(&lone)),
                BootCount::Trial,
                "{bytes:?}"
            );
        }
        assert_eq!(
            BootCount::from_variable(Some(&boot_count_variable("rb+0-3.efi")), None),
            BootCount::Trial
        );
    }

    /// Both versions bad, or the target the only one on the ESP:
    /// systemd-boot boots it with no tries left, and the boot check marks
    /// the boot failed instead of rebooting. bun says the update failed,
    /// rather than holding it on trial for a blessing that never comes.
    #[test]
    fn a_target_booted_with_no_tries_left_failed() {
        let rebooting = OsUpdateState::Rebooting {
            target: "2026.42.0".into(),
        };
        let state = after_boot(rebooting, Some("2026.42.0"), BootCount::OutOfTries);
        assert!(
            matches!(
                &state,
                OsUpdateState::Failed { target, reason }
                    if target == "2026.42.0" && reason.contains("out of tries")
            ),
            "{state:?}"
        );
        // Every boot after that is out of tries too, and stays failed.
        assert_eq!(
            after_boot(state.clone(), Some("2026.42.0"), BootCount::OutOfTries),
            state
        );
    }

    #[tokio::test]
    async fn a_slot_booted_with_no_tries_left_is_not_on_trial() {
        let dir = tempfile::tempdir().unwrap();
        let state_file = dir.path().join("os-update.json");
        let boot_count = dir.path().join("LoaderBootCountPath");
        let rebooting = OsUpdateState::Rebooting {
            target: "2026.42.0".into(),
        };
        std::fs::write(&state_file, encode(&rebooting).unwrap()).unwrap();
        std::fs::write(
            &boot_count,
            boot_count_variable("reliaburger-os_2026.42.0+0-3.efi"),
        )
        .unwrap();
        // The ESP has nothing else for systemd-boot to boot.
        let esp_entries = dir.path().join("EFI-Linux");
        std::fs::create_dir(&esp_entries).unwrap();
        std::fs::write(esp_entries.join("reliaburger-os_2026.42.0+0-3.efi"), b"").unwrap();
        let paths = SlotPaths {
            state_file: state_file.clone(),
            boot_count,
            esp_entries,
            boot_complete: vec!["false".into()],
            ..SlotPaths::default()
        };
        let slot = OsSlot::new(paths, "x86_64", Vec::new(), Some("2026.42.0".into()));
        assert!(!slot.on_trial().await);
        assert!(matches!(
            slot.state().await,
            OsUpdateState::Failed { target, .. } if target == "2026.42.0"
        ));
        let saved: OsUpdateState =
            serde_json::from_slice(&std::fs::read(&state_file).unwrap()).unwrap();
        assert!(matches!(saved, OsUpdateState::Failed { .. }), "{saved:?}");
    }

    /// A node can save `Failed` for a target it then runs: the reboot
    /// command errored or ran past its timeout after sysupdate had put the
    /// target on the ESP, or bun restarted once sysupdate had installed it.
    /// The next boot of the target is a trial like any other. Once a boot
    /// of it is blessed (the next one isn't counted), the stale failure
    /// goes, or every `relish os resume` would pause on it again.
    #[test]
    fn a_target_running_blessed_clears_a_stale_failure() {
        let failed = OsUpdateState::Failed {
            target: "2026.42.0".into(),
            reason: "rebooting: timed out".into(),
        };
        assert_eq!(
            after_boot(failed.clone(), Some("2026.42.0"), BootCount::Uncounted),
            OsUpdateState::Idle
        );
        // On its trial boot it's on trial, as after any staged reboot.
        assert_eq!(
            after_boot(failed.clone(), Some("2026.42.0"), BootCount::Trial),
            OsUpdateState::Rebooting {
                target: "2026.42.0".into()
            }
        );
        // With no tries left it has failed, for its own reason.
        assert!(matches!(
            after_boot(failed.clone(), Some("2026.42.0"), BootCount::OutOfTries),
            OsUpdateState::Failed { reason, .. } if reason.contains("out of tries")
        ));
        // On another version, the failure stands.
        assert_eq!(
            after_boot(failed.clone(), Some("2026.41.0"), BootCount::Uncounted),
            failed
        );
    }

    /// The same through [`OsSlot::new`] and [`OsSlot::begin`]: a resumed
    /// rollout directs the node to the version it runs, and the node
    /// reports nothing failed.
    #[tokio::test]
    async fn a_slot_running_its_failed_target_blessed_reports_idle() {
        let dir = tempfile::tempdir().unwrap();
        let state_file = dir.path().join("os-update.json");
        let failed = OsUpdateState::Failed {
            target: "2026.42.0".into(),
            reason: "bun restarted while staging the update".into(),
        };
        std::fs::write(&state_file, encode(&failed).unwrap()).unwrap();
        let paths = SlotPaths {
            state_file: state_file.clone(),
            boot_count: dir.path().join("LoaderBootCountPath"),
            boot_complete: vec!["true".into()],
            ..SlotPaths::default()
        };
        let slot = OsSlot::new(paths, "x86_64", Vec::new(), Some("2026.42.0".into()));
        let directive = OsDirective {
            rollout_id: "r1-retry".into(),
            version: "2026.42.0".into(),
            channel_url: "https://example/os-channel/os-channel.json".into(),
        };
        assert_eq!(slot.begin(&directive).await.unwrap(), Begun::Running);
        assert_eq!(slot.state().await, OsUpdateState::Idle);
        assert!(!slot.on_trial().await);
        let saved: OsUpdateState =
            serde_json::from_slice(&std::fs::read(&state_file).unwrap()).unwrap();
        assert_eq!(saved, OsUpdateState::Idle);
    }

    /// The same through [`OsSlot::new`]: on the trial boot the node reports
    /// nothing under way, so the leader can mark it done and a new update
    /// can start, but `os-update.json` keeps `Rebooting` until a boot of the
    /// target is blessed.
    #[tokio::test]
    async fn a_slot_on_a_trial_boot_reports_idle_and_remembers_the_trial() {
        let dir = tempfile::tempdir().unwrap();
        let state_file = dir.path().join("os-update.json");
        let boot_count = dir.path().join("LoaderBootCountPath");
        let rebooting = OsUpdateState::Rebooting {
            target: "2026.42.0".into(),
        };
        std::fs::write(&state_file, encode(&rebooting).unwrap()).unwrap();
        std::fs::write(&boot_count, b"").unwrap();
        let paths = SlotPaths {
            state_file: state_file.clone(),
            boot_count: boot_count.clone(),
            boot_complete: vec!["false".into()],
            ..SlotPaths::default()
        };

        let trial = OsSlot::new(
            paths.clone(),
            "x86_64",
            Vec::new(),
            Some("2026.42.0".into()),
        );
        assert_eq!(trial.state().await, OsUpdateState::Idle);
        assert!(trial.on_trial().await);
        // Another update would overwrite the marker, so it waits.
        let next = OsDirective {
            rollout_id: "r2".into(),
            version: "2026.43.0".into(),
            channel_url: "https://example/os-channel/os-channel.json".into(),
        };
        assert!(trial.begin(&next).await.is_err());
        let saved: OsUpdateState =
            serde_json::from_slice(&std::fs::read(&state_file).unwrap()).unwrap();
        assert_eq!(saved, rebooting);

        // The trial failed and systemd-boot fell back to the old version.
        std::fs::remove_file(&boot_count).unwrap();
        let fallen_back = OsSlot::new(paths, "x86_64", Vec::new(), Some("2026.41.0".into()));
        assert!(matches!(
            fallen_back.state().await,
            OsUpdateState::Failed { target, .. } if target == "2026.42.0"
        ));
    }

    // -- A saved state this Bun can't read (#3492) ------------------------

    /// A slot on 2026.41.0 over a state file holding `bytes`.
    fn slot_over(dir: &Path, bytes: &[u8]) -> (Arc<OsSlot>, PathBuf) {
        let state_file = dir.join("os-update.json");
        std::fs::write(&state_file, bytes).unwrap();
        let paths = SlotPaths {
            state_file: state_file.clone(),
            boot_count: dir.join("LoaderBootCountPath"),
            ..SlotPaths::default()
        };
        let slot = OsSlot::new(paths, "x86_64", Vec::new(), Some("2026.41.0".into()));
        (slot, state_file)
    }

    /// A saved `rebooting` in a shape this binary doesn't decode, as a
    /// later release's Bun would leave it before systemd-boot fell back to
    /// this one; the slot that then starts on the old version, and the
    /// bytes that were on disk.
    fn slot_over_a_state_it_cannot_decode(dir: &Path) -> (Arc<OsSlot>, PathBuf, Vec<u8>) {
        let bytes = br#"{"state":"rebooting","target":{"version":"2026.42.0","tries":3}}"#.to_vec();
        assert!(serde_json::from_slice::<OsUpdateState>(&bytes).is_err());
        let (slot, state_file) = slot_over(dir, &bytes);
        (slot, state_file, bytes)
    }

    /// The file is the state with a `schema` beside its fields, and a
    /// reader of the state alone still reads it.
    #[test]
    fn the_saved_state_carries_its_schema_number() {
        let rebooting = OsUpdateState::Rebooting {
            target: "2026.42.0".into(),
        };
        let bytes = encode(&rebooting).unwrap();
        assert_eq!(
            String::from_utf8(bytes.clone()).unwrap(),
            r#"{"schema":1,"state":"rebooting","target":"2026.42.0"}"#
        );
        assert_eq!(
            serde_json::from_slice::<OsUpdateState>(&bytes).unwrap(),
            rebooting
        );
    }

    /// Each kind of file the slot can't read: what it reports names the
    /// file and says why, with the number found and the numbers read, and
    /// the bytes stay as they were.
    #[tokio::test]
    async fn an_unreadable_saved_state_is_reported_with_its_file_and_reason() {
        for (saved, expected) in [
            (
                r#"{"state":"rebooting","target":"2026.42.0"}"#,
                "no schema number (this Bun reads schema 1)",
            ),
            (
                r#"{"schema":0,"state":"rebooting","target":"2026.42.0"}"#,
                "schema 0 is older than this Bun reads (schema 1)",
            ),
            (
                r#"{"schema":2,"state":"verifying","target":"2026.42.0"}"#,
                "schema 2 (this Bun reads schema 1): unknown state \"verifying\"",
            ),
            (
                r#"{"schema":2,"state":"rebooting","target":{"version":"2026.42.0"}}"#,
                "schema 2 (this Bun reads schema 1): invalid type: map, expected a string",
            ),
            ("\0\0\0\0", "not JSON: expected value at line 1 column 1"),
            ("", "not JSON: EOF while parsing a value at line 1 column 0"),
        ] {
            let bytes = saved.as_bytes();
            let dir = tempfile::tempdir().unwrap();
            let (slot, state_file) = slot_over(dir.path(), bytes);
            let OsUpdateState::Unreadable { file, reason } = slot.state().await else {
                panic!("{expected}: reported {:?}", slot.state().await);
            };
            assert_eq!(file, state_file.display().to_string());
            assert!(reason.starts_with(expected), "{reason}");
            assert!(!slot.on_trial().await);
            assert_eq!(std::fs::read(&state_file).unwrap(), bytes);
        }
    }

    /// A state from a later release that only adds fields is read, and
    /// judged as this release's own: here a fallback.
    #[tokio::test]
    async fn a_saved_state_with_a_higher_schema_that_decodes_is_judged() {
        let dir = tempfile::tempdir().unwrap();
        let (slot, _) = slot_over(
            dir.path(),
            br#"{"schema":2,"state":"rebooting","target":"2026.42.0","added_later":{"x":1}}"#,
        );
        assert!(matches!(
            slot.state().await,
            OsUpdateState::Failed { target, .. } if target == "2026.42.0"
        ));
    }

    /// A node that can't read its saved state takes no update: staging
    /// would save over the file. The refusal names it, and it stays.
    #[tokio::test]
    async fn a_slot_that_cannot_read_its_state_refuses_an_update_and_keeps_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let (slot, state_file, bytes) = slot_over_a_state_it_cannot_decode(dir.path());
        let directive = OsDirective {
            rollout_id: "r1".into(),
            version: "2026.42.0".into(),
            channel_url: "http://127.0.0.1:1/os-channel.json".into(),
        };
        let refused = slot.begin(&directive).await.unwrap_err();
        assert!(
            refused.starts_with(&format!(
                "this node can't read its saved OS update state ({}: no schema number",
                state_file.display()
            )) && refused.ends_with(
                "so it takes no update; `relish os set-aside --node NODE`, with this node's \
                 name, moves the file aside"
            ),
            "{refused}"
        );
        assert_eq!(std::fs::read(&state_file).unwrap(), bytes);

        // Someone looked, and removed it: the next start is idle again.
        std::fs::remove_file(&state_file).unwrap();
        let paths = SlotPaths {
            state_file,
            boot_count: dir.path().join("LoaderBootCountPath"),
            ..SlotPaths::default()
        };
        let slot = OsSlot::new(paths, "x86_64", Vec::new(), Some("2026.41.0".into()));
        assert_eq!(slot.state().await, OsUpdateState::Idle);
    }

    #[test]
    fn a_saved_state_that_does_not_decode_is_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let (_slot, state_file, bytes) = slot_over_a_state_it_cannot_decode(dir.path());
        let on_disk = std::fs::read(&state_file).unwrap();
        assert_eq!(
            String::from_utf8_lossy(&on_disk),
            String::from_utf8_lossy(&bytes),
            "starting the slot rewrote a state file it couldn't read"
        );
    }

    /// Whatever the slot reports for a file it can't read, it isn't "no
    /// update in progress, none failed": the leader would count the node
    /// ready for the next step of a rollout.
    #[tokio::test]
    async fn a_saved_state_that_does_not_decode_is_not_reported_as_idle() {
        let dir = tempfile::tempdir().unwrap();
        let (slot, _, _) = slot_over_a_state_it_cannot_decode(dir.path());
        assert_ne!(slot.state().await, OsUpdateState::Idle);
    }

    /// A sound `rebooting` that can't be read at this start (a permission
    /// error stands in for any passing read error) is not replaced with
    /// `idle` either: the next start could still have judged the boot.
    #[test]
    fn a_saved_state_whose_read_fails_is_not_overwritten() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let state_file = dir.path().join("os-update.json");
        let rebooting = encode(&OsUpdateState::Rebooting {
            target: "2026.42.0".into(),
        })
        .unwrap();
        std::fs::write(&state_file, &rebooting).unwrap();
        std::fs::set_permissions(&state_file, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(&state_file).is_ok() {
            eprintln!("skipped: root reads a file of mode 000");
            return;
        }
        let paths = SlotPaths {
            state_file: state_file.clone(),
            boot_count: dir.path().join("LoaderBootCountPath"),
            ..SlotPaths::default()
        };
        let _slot = OsSlot::new(paths, "x86_64", Vec::new(), Some("2026.41.0".into()));
        std::fs::set_permissions(&state_file, std::fs::Permissions::from_mode(0o600)).unwrap();
        let on_disk = std::fs::read(&state_file).unwrap();
        assert_eq!(
            String::from_utf8_lossy(&on_disk),
            String::from_utf8_lossy(&rebooting),
            "starting the slot rewrote a state file it couldn't read"
        );
    }

    // -- Setting an unreadable state aside, on request (#3492) ------------

    /// The way out that needs no shell on the node: an admin's set-aside
    /// moves the file to a dated name beside it with its bytes as they
    /// were, and the slot is idle and stages an update, with no restart.
    #[tokio::test]
    async fn an_unreadable_state_set_aside_keeps_its_bytes_and_the_slot_takes_updates() {
        let dir = tempfile::tempdir().unwrap();
        let bytes = br#"{"schema":2,"state":"verifying","target":"2026.42.0"}"#;
        std::fs::write(dir.path().join("os-update.json"), bytes).unwrap();
        let paths = recording_paths(dir.path());
        let state_file = paths.state_file.clone();
        let slot = OsSlot::new(paths, "x86_64", Vec::new(), Some("2026.41.0".into()));
        let update = directive(
            "2026.42.0",
            "http://127.0.0.1:1/os-channel/os-channel.json".into(),
        );
        assert!(slot.begin(&update).await.is_err());

        let StateSetAside::Moved(moved) = slot.set_unreadable_state_aside().await.unwrap() else {
            panic!("nothing was moved");
        };

        assert_eq!(moved.file, state_file.display().to_string());
        let moved_to = PathBuf::from(&moved.moved_to);
        assert_eq!(moved_to.parent(), state_file.parent());
        let name = moved_to.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with("os-update.json.set-aside-2"), "{name}");
        assert_eq!(
            moved.reason,
            "schema 2 (this Bun reads schema 1): unknown state \"verifying\""
        );
        assert_eq!(std::fs::read(&moved_to).unwrap(), bytes);
        assert!(!state_file.exists(), "no file is idle");
        assert_eq!(slot.state().await, OsUpdateState::Idle);

        assert_eq!(slot.begin(&update).await.unwrap(), Begun::Started);
        // What it saves from here is its own, and the file set aside is
        // never read or written again.
        let saved: OsUpdateState =
            serde_json::from_slice(&std::fs::read(&state_file).unwrap()).unwrap();
        assert!(
            matches!(
                saved,
                OsUpdateState::Staging { .. } | OsUpdateState::Failed { .. }
            ),
            "{saved:?}"
        );
        assert_eq!(std::fs::read(&moved_to).unwrap(), bytes);
        // A slot started afterwards reads the new file, not the old one.
        settled(&slot, &dir.path().join("commands.log")).await;
        let again = OsSlot::new(
            recording_paths(dir.path()),
            "x86_64",
            Vec::new(),
            Some("2026.41.0".into()),
        );
        assert!(
            !matches!(again.state().await, OsUpdateState::Unreadable { .. }),
            "{:?}",
            again.state().await
        );
    }

    /// A state the slot read is the record of the last update: it is never
    /// set aside, whatever it says, and neither is "no file".
    #[tokio::test]
    async fn a_readable_state_is_not_set_aside() {
        let failed = OsUpdateState::Failed {
            target: "2026.42.0".into(),
            reason: "booted 2026.41.0 instead".into(),
        };
        for (saved, name) in [(None, "idle"), (Some(failed), "failed")] {
            let dir = tempfile::tempdir().unwrap();
            let state_file = dir.path().join("os-update.json");
            if let Some(saved) = &saved {
                std::fs::write(&state_file, encode(saved).unwrap()).unwrap();
            }
            let paths = SlotPaths {
                state_file: state_file.clone(),
                boot_count: dir.path().join("LoaderBootCountPath"),
                ..SlotPaths::default()
            };
            let slot = OsSlot::new(paths, "x86_64", Vec::new(), Some("2026.41.0".into()));
            let before = std::fs::read(&state_file).unwrap();

            let refused = slot.set_unreadable_state_aside().await.unwrap_err();

            assert_eq!(
                refused.to_string(),
                format!(
                    "this node's saved OS update state can be read (it is {name}), so there is \
                     nothing to set aside"
                )
            );
            assert_eq!(std::fs::read(&state_file).unwrap(), before);
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        }
    }

    /// A slot whose read failed when Bun started (the file didn't decode)
    /// and whose file reads now, as after a passing I/O error: the slot,
    /// and the paths it was made with. `running` is the image it runs, and
    /// `counted` says whether systemd-boot counted this boot.
    fn slot_whose_state_reads_again(
        dir: &Path,
        saved: &OsUpdateState,
        running: &str,
        counted: bool,
    ) -> (Arc<OsSlot>, SlotPaths) {
        let state_file = dir.join("os-update.json");
        std::fs::write(&state_file, b"\0\0\0").unwrap();
        let boot_count = dir.join("LoaderBootCountPath");
        if counted {
            std::fs::write(&boot_count, b"").unwrap();
        }
        let paths = SlotPaths {
            state_file: state_file.clone(),
            boot_count,
            boot_complete: vec!["false".into()],
            ..SlotPaths::default()
        };
        let slot = OsSlot::new(paths.clone(), "x86_64", Vec::new(), Some(running.into()));
        std::fs::write(&state_file, encode(saved).unwrap()).unwrap();
        (slot, paths)
    }

    fn rebooting_into(target: &str) -> OsUpdateState {
        OsUpdateState::Rebooting {
            target: target.into(),
        }
    }

    /// The read failed when Bun started and works now. The file is the
    /// record of the last update, so it isn't moved: the slot judges it as
    /// start-up does (here a fallback), reports the verdict in place of
    /// `unreadable`, and saves it, exactly as a slot started on the same
    /// file would. The answer says that nothing was moved.
    #[tokio::test]
    async fn a_state_that_reads_now_is_judged_as_at_start_up_and_nothing_is_moved() {
        let dir = tempfile::tempdir().unwrap();
        let (slot, paths) = slot_whose_state_reads_again(
            dir.path(),
            &rebooting_into("2026.42.0"),
            "2026.41.0",
            false,
        );

        let answer = slot.set_unreadable_state_aside().await.unwrap();

        assert!(matches!(
            &answer,
            StateSetAside::Reread {
                state: "failed",
                ..
            }
        ));
        assert_eq!(
            answer.to_string(),
            format!(
                "the saved OS update state {} can be read now, so nothing was moved: Bun has \
                 judged it as it does when it starts, and this node now reports failed",
                paths.state_file.display()
            )
        );
        let judged = slot.state().await;
        assert!(
            matches!(&judged, OsUpdateState::Failed { target, reason }
                if target == "2026.42.0" && reason.starts_with("booted 2026.41.0 instead")),
            "{judged:?}"
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1, "moved");
        let on_disk = std::fs::read(&paths.state_file).unwrap();
        assert_eq!(on_disk, encode(&judged).unwrap());
        // A slot started on the file as it was would have said the same.
        let other = tempfile::tempdir().unwrap();
        let state_file = other.path().join("os-update.json");
        std::fs::write(&state_file, encode(&rebooting_into("2026.42.0")).unwrap()).unwrap();
        let started = OsSlot::new(
            SlotPaths {
                state_file,
                boot_count: other.path().join("LoaderBootCountPath"),
                ..SlotPaths::default()
            },
            "x86_64",
            Vec::new(),
            Some("2026.41.0".into()),
        );
        assert_eq!(started.state().await, judged);
    }

    /// The verdict is reached once. A second request finds a state the
    /// slot can read and does nothing: it can't judge the saved state
    /// again, so a trial boot isn't taken for a fallback or a blessed boot,
    /// and a failure isn't judged as if it had just been saved.
    #[tokio::test]
    async fn a_state_that_reads_now_is_never_judged_a_second_time() {
        // A counted boot of the target: on trial, with `rebooting` kept on
        // disk for the next start to judge.
        let dir = tempfile::tempdir().unwrap();
        let rebooting = rebooting_into("2026.42.0");
        let (slot, paths) = slot_whose_state_reads_again(dir.path(), &rebooting, "2026.42.0", true);
        let first = slot.set_unreadable_state_aside().await.unwrap();
        assert_eq!(
            first,
            StateSetAside::Reread {
                file: paths.state_file.display().to_string(),
                state: "idle",
            }
        );
        assert_eq!(slot.state().await, OsUpdateState::Idle);
        assert!(slot.on_trial().await, "the trial was lost");
        let kept = encode(&rebooting).unwrap();
        assert_eq!(std::fs::read(&paths.state_file).unwrap(), kept);
        for _again in 0..2 {
            assert_eq!(
                slot.set_unreadable_state_aside().await.unwrap_err(),
                SetAsideError::Readable { state: "idle" }
            );
            assert!(slot.on_trial().await);
            assert_eq!(std::fs::read(&paths.state_file).unwrap(), kept);
        }
        let update = directive(
            "2026.43.0",
            "http://127.0.0.1:1/os-channel/os-channel.json".into(),
        );
        assert!(
            slot.begin(&update).await.is_err(),
            "a trial boot took an update"
        );

        // A fallback: failed once, and the saved failure isn't touched by
        // a second request (judged again on the target it would go idle).
        let dir = tempfile::tempdir().unwrap();
        let (slot, paths) =
            slot_whose_state_reads_again(dir.path(), &rebooting, "2026.41.0", false);
        assert!(matches!(
            slot.set_unreadable_state_aside().await.unwrap(),
            StateSetAside::Reread {
                state: "failed",
                ..
            }
        ));
        let failed = std::fs::read(&paths.state_file).unwrap();
        let state = slot.state().await;
        assert_eq!(
            slot.set_unreadable_state_aside().await.unwrap_err(),
            SetAsideError::Readable { state: "failed" }
        );
        assert_eq!(std::fs::read(&paths.state_file).unwrap(), failed);
        assert_eq!(slot.state().await, state);
    }

    /// A file that has gone since Bun started is idle again, as no file is.
    #[tokio::test]
    async fn a_state_that_has_gone_is_idle() {
        let dir = tempfile::tempdir().unwrap();
        let (slot, state_file, _) = slot_over_a_state_it_cannot_decode(dir.path());
        std::fs::remove_file(&state_file).unwrap();
        let gone = slot.set_unreadable_state_aside().await.unwrap_err();
        assert_eq!(
            gone.to_string(),
            format!(
                "there is no saved OS update state at {} any more, so there is nothing to set \
                 aside; this node reports idle again",
                state_file.display()
            )
        );
        assert_eq!(slot.state().await, OsUpdateState::Idle);
    }

    /// Once `boot-complete.target` is reached, the trial is over in this
    /// very boot: the node is no longer on trial, and the marker becomes
    /// `Idle`, though `LoaderBootCountPath` stays set until the next boot.
    #[tokio::test]
    async fn a_blessed_trial_boot_ends_the_trial_and_clears_the_marker() {
        let dir = tempfile::tempdir().unwrap();
        let state_file = dir.path().join("os-update.json");
        let boot_count = dir.path().join("LoaderBootCountPath");
        let rebooting = OsUpdateState::Rebooting {
            target: "2026.42.0".into(),
        };
        std::fs::write(&state_file, encode(&rebooting).unwrap()).unwrap();
        std::fs::write(&boot_count, b"").unwrap();
        let paths = SlotPaths {
            state_file: state_file.clone(),
            boot_count,
            boot_complete: vec!["true".into()],
            ..SlotPaths::default()
        };
        let slot = OsSlot::new(paths, "x86_64", Vec::new(), Some("2026.42.0".into()));
        assert!(!slot.on_trial().await);
        let saved: OsUpdateState =
            serde_json::from_slice(&std::fs::read(&state_file).unwrap()).unwrap();
        assert_eq!(saved, OsUpdateState::Idle);
    }

    /// Stage a signed release from a local server, through to sysupdate and
    /// the reboot (both stand-ins that record what they were given).
    #[test]
    fn staging_keeps_only_the_checked_files_of_this_version() {
        let dir = tempfile::tempdir().unwrap();
        let staging = dir.path().join("staging");
        let incoming = empty_incoming(&staging).unwrap();
        std::fs::write(staging.join("reliaburger-os_1.usr.raw"), b"old").unwrap();
        std::fs::write(incoming.join("reliaburger-os_2.usr.raw"), b"new").unwrap();

        promote_incoming(
            &staging,
            &incoming,
            &["reliaburger-os_2.usr.raw".to_string()],
        )
        .unwrap();

        let names: Vec<String> = std::fs::read_dir(&staging)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["reliaburger-os_2.usr.raw"]);
        assert_eq!(
            std::fs::read(staging.join("reliaburger-os_2.usr.raw")).unwrap(),
            b"new"
        );
    }

    /// The first bytes of a PE image (a UKI) built for `machine`: the DOS
    /// header's `MZ`, the offset of the PE header at 0x3c, and the PE
    /// signature followed by the machine field.
    fn pe_header(machine: u16) -> Vec<u8> {
        let mut bytes = vec![0u8; 0x40];
        bytes[..2].copy_from_slice(b"MZ");
        bytes[0x3c..0x40].copy_from_slice(&0x40u32.to_le_bytes());
        bytes.extend_from_slice(b"PE\0\0");
        bytes.extend_from_slice(&machine.to_le_bytes());
        bytes.extend_from_slice(&[0u8; 18]);
        bytes
    }

    /// The files of release `version`, with `uki` as its UKI: the three
    /// sysupdate takes, then the formats file saying its bun speaks this
    /// build's formats.
    fn release_files(version: &str, uki: Vec<u8>) -> Vec<(String, Vec<u8>)> {
        vec![
            (format!("reliaburger-os_{version}.efi"), uki),
            (
                format!("reliaburger-os_{version}.usr.0a1b.raw.zst"),
                b"usr".to_vec(),
            ),
            (
                format!("reliaburger-os_{version}.usr-verity.2c3d.raw.zst"),
                b"verity".to_vec(),
            ),
            (
                crate::os::formats_file(version),
                serde_json::to_vec(&crate::compatibility::CURRENT).unwrap(),
            ),
        ]
    }

    /// Serve `files` and their signed `SHA256SUMS` as the x86_64 release
    /// `version`, on a loopback port. A file named in `stall` sends its
    /// first chunk and then nothing, without closing. Returns the channel
    /// URL a directive carries.
    async fn serve_release(
        version: &str,
        files: &[(String, Vec<u8>)],
        signing: impl Fn(&[u8]) -> Vec<u8>,
        stall: Option<&str>,
    ) -> String {
        let sums: String = files
            .iter()
            .map(|(name, bytes)| format!("{}  {name}\n", hex::encode(Sha256::digest(bytes))))
            .collect();
        let sums_name = format!("reliaburger-os_{version}.SHA256SUMS");
        let mut served: std::collections::HashMap<String, Vec<u8>> =
            files.iter().cloned().collect();
        served.insert(format!("{sums_name}.sig"), signing(sums.as_bytes()));
        served.insert(sums_name, sums.into_bytes());
        let served = Arc::new(served);
        let stall = stall.map(str::to_string);
        let app = axum::Router::new().route(
            &format!("/releases/download/os-{version}-x86_64/{{file}}"),
            axum::routing::get(
                move |axum::extract::Path(file): axum::extract::Path<String>| {
                    let served = Arc::clone(&served);
                    let stall = stall.clone();
                    async move {
                        let bytes = served
                            .get(&file)
                            .cloned()
                            .ok_or(axum::http::StatusCode::NOT_FOUND)?;
                        if stall.as_deref() != Some(file.as_str()) {
                            return Ok(axum::body::Body::from(bytes));
                        }
                        let first = futures_util::stream::once(async move {
                            Ok::<_, std::io::Error>(axum::body::Bytes::from(bytes))
                        });
                        Ok::<_, axum::http::StatusCode>(axum::body::Body::from_stream(
                            first.chain(futures_util::stream::pending()),
                        ))
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        format!("http://{address}/releases/download/os-channel/os-channel.json")
    }

    /// Paths in `dir` whose sysupdate and reboot only append their name and
    /// arguments to `commands.log`.
    fn recording_paths(dir: &Path) -> SlotPaths {
        let log = dir.join("commands.log");
        let record = |name: &str| {
            vec![
                "sh".to_string(),
                "-c".to_string(),
                format!("echo {name} \"$@\" >> {}", log.display()),
                "sh".to_string(),
            ]
        };
        // Like systemd-sysupdate: a version with any entry on the ESP is
        // installed already, and gets no fresh one.
        let esp = dir.join("EFI-Linux");
        std::fs::create_dir_all(&esp).unwrap();
        let mut sysupdate = record("sysupdate");
        sysupdate[2] = format!(
            "{}; ls {esp} | grep -qF \"reliaburger-os_$1+\" || ls {esp} | grep -qxF \"reliaburger-os_$1.efi\" \
             || touch \"{esp}/reliaburger-os_$1+2-0.efi\"",
            sysupdate[2],
            esp = esp.display()
        );
        SlotPaths {
            state_file: dir.join("os-update.json"),
            staging: dir.join("staging"),
            sysupdate,
            reboot: record("reboot"),
            boot_count: dir.join("LoaderBootCountPath"),
            esp_entries: esp,
            boot_complete: vec!["true".into()],
            ..SlotPaths::default()
        }
    }

    /// The slot's state once staging has failed or asked for its reboot.
    /// Up to 60 s: a hang guard, since a busy host can take more than the
    /// 5 s this once allowed to download, verify and stage (#2955).
    async fn settled(slot: &OsSlot, log: &Path) -> OsUpdateState {
        for _ in 0..1200 {
            match slot.state().await {
                OsUpdateState::Failed { .. } => break,
                OsUpdateState::Rebooting { .. }
                    if std::fs::read_to_string(log).is_ok_and(|l| l.contains("reboot")) =>
                {
                    break;
                }
                _ => {}
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        slot.state().await
    }

    fn directive(version: &str, channel_url: String) -> OsDirective {
        OsDirective {
            rollout_id: "r1".into(),
            version: version.into(),
            channel_url,
        }
    }

    #[tokio::test]
    async fn staging_checks_the_release_then_runs_sysupdate_and_reboots() {
        let dir = tempfile::tempdir().unwrap();
        let (signing, public) = keypair();
        let version = "2026.42.0";
        let files = release_files(version, pe_header(0x8664));
        let channel_url = serve_release(version, &files, signing, None).await;
        let log = dir.path().join("commands.log");
        let slot = OsSlot::new(
            recording_paths(dir.path()),
            "x86_64",
            vec![public],
            Some("2026.41.0".into()),
        );
        let directive = directive(version, channel_url);
        assert_eq!(slot.begin(&directive).await.unwrap(), Begun::Started);
        assert_eq!(slot.begin(&directive).await.unwrap(), Begun::InProgress);
        let mut other = directive.clone();
        other.version = "2026.43.0".into();
        assert!(slot.begin(&other).await.is_err(), "one update at a time");

        assert_eq!(
            settled(&slot, &log).await,
            OsUpdateState::Rebooting {
                target: version.into()
            }
        );
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            format!("sysupdate {version}\nreboot\n")
        );
        for (name, bytes) in &files[..3] {
            assert_eq!(
                &std::fs::read(dir.path().join("staging").join(name)).unwrap(),
                bytes
            );
        }

        // After the reboot, on the old version: a fallback.
        let paths = SlotPaths {
            state_file: dir.path().join("os-update.json"),
            ..SlotPaths::default()
        };
        let again = OsSlot::new(paths, "x86_64", Vec::new(), Some("2026.41.0".into()));
        assert!(matches!(again.state().await, OsUpdateState::Failed { .. }));
    }

    /// A version whose tries ran out (`+0-2`) is installed as far as
    /// systemd-sysupdate is concerned, so it writes no fresh entry, and
    /// systemd-boot skips the spent one. Staging removes it first, and
    /// sysupdate repairs the version with a fresh entry and two tries
    /// (#2602). Spent entries of other versions, and entries with tries
    /// left, stay.
    #[tokio::test]
    async fn staging_a_version_whose_tries_ran_out_gives_it_fresh_tries() {
        let dir = tempfile::tempdir().unwrap();
        let (signing, public) = keypair();
        let version = "2026.42.0";
        let files = release_files(version, pe_header(0x8664));
        let channel_url = serve_release(version, &files, signing, None).await;
        let log = dir.path().join("commands.log");
        let paths = recording_paths(dir.path());
        let esp = paths.esp_entries.clone();
        for name in [
            "reliaburger-os_2026.41.0.efi",
            "reliaburger-os_2026.42.0+0-2.efi",
            "reliaburger-os_2026.42.0.1+0-2.efi",
            "reliaburger-os_2026.40.0+0-2.efi",
        ] {
            std::fs::write(esp.join(name), b"").unwrap();
        }
        let slot = OsSlot::new(paths, "x86_64", vec![public], Some("2026.41.0".into()));
        slot.begin(&directive(version, channel_url)).await.unwrap();

        assert_eq!(
            settled(&slot, &log).await,
            OsUpdateState::Rebooting {
                target: version.into()
            }
        );
        let mut left = esp_entries(&esp).unwrap();
        left.sort();
        assert_eq!(
            left,
            [
                "reliaburger-os_2026.40.0+0-2.efi",
                "reliaburger-os_2026.41.0.efi",
                "reliaburger-os_2026.42.0+2-0.efi",
                "reliaburger-os_2026.42.0.1+0-2.efi",
            ]
        );
    }

    /// If the target still has no entry with tries left once sysupdate is
    /// done, systemd-boot would boot the old version again. The node
    /// doesn't reboot, and says why, rather than reporting a fallback from
    /// a version that never booted.
    #[tokio::test]
    async fn a_target_left_with_no_tries_is_not_rebooted_into() {
        let dir = tempfile::tempdir().unwrap();
        let (signing, public) = keypair();
        let version = "2026.42.0";
        let files = release_files(version, pe_header(0x8664));
        let channel_url = serve_release(version, &files, signing, None).await;
        let log = dir.path().join("commands.log");
        let mut paths = recording_paths(dir.path());
        paths.sysupdate = vec![
            "sh".into(),
            "-c".into(),
            format!(
                "touch \"{}/reliaburger-os_$1+0-2.efi\"",
                paths.esp_entries.display()
            ),
            "sh".into(),
        ];
        let slot = OsSlot::new(paths, "x86_64", vec![public], Some("2026.41.0".into()));
        slot.begin(&directive(version, channel_url)).await.unwrap();

        let state = settled(&slot, &log).await;
        assert!(
            matches!(&state, OsUpdateState::Failed { reason, .. }
                if reason.contains("no tries left") && !reason.contains("boot checks")),
            "{state:?}"
        );
        assert!(!log.exists(), "the node didn't reboot");

        // And with no entry of the target at all.
        let dir = tempfile::tempdir().unwrap();
        let (signing, public) = keypair();
        let channel_url = serve_release(version, &files, signing, None).await;
        let mut paths = recording_paths(dir.path());
        paths.sysupdate = vec!["true".into()];
        let slot = OsSlot::new(paths, "x86_64", vec![public], Some("2026.41.0".into()));
        slot.begin(&directive(version, channel_url)).await.unwrap();
        let state = settled(&slot, &dir.path().join("commands.log")).await;
        assert!(
            matches!(&state, OsUpdateState::Failed { reason, .. }
                if reason.contains("no entry for 2026.42.0")),
            "{state:?}"
        );
    }

    #[test]
    fn the_target_s_spent_entries_are_the_ones_with_no_tries_left() {
        let on_esp = entries(&[
            "reliaburger-os_2026.42.0+0-2.efi",
            "reliaburger-os_2026.42.0+0.efi",
            "reliaburger-os_2026.42.0+0-11.efi",
            "reliaburger-os_2026.42.0+1-1.efi",
            "reliaburger-os_2026.42.0.efi",
            "reliaburger-os_2026.42.0.1+0-2.efi",
            "reliaburger-os_2026.42.01+0-2.efi",
            "reliaburger-os_2026.41.0+0-2.efi",
            "reliaburger-os_2026.42.0+0-2.efi.tmp",
        ]);
        assert_eq!(
            spent_entries(&on_esp, "2026.42.0"),
            [
                "reliaburger-os_2026.42.0+0-2.efi",
                "reliaburger-os_2026.42.0+0.efi",
                "reliaburger-os_2026.42.0+0-11.efi",
            ]
        );
        for (names, bootable) in [
            (vec!["reliaburger-os_2026.42.0+2-0.efi"], true),
            (vec!["reliaburger-os_2026.42.0+1-1.efi"], true),
            (vec!["reliaburger-os_2026.42.0.efi"], true),
            (vec!["reliaburger-os_2026.42.0+0-2.efi"], false),
            (vec!["reliaburger-os_2026.42.0.1+2-0.efi"], false),
            (vec!["reliaburger-os_2026.41.0.efi"], false),
            (vec![], false),
        ] {
            assert_eq!(
                has_bootable_entry(&entries(&names), "2026.42.0"),
                bootable,
                "{names:?}"
            );
        }
    }

    /// The signed sums name no architecture, and both builds name their
    /// files the same, so an aarch64 release served at an x86_64 node's URL
    /// passes the signature and sum checks. The UKI's PE header doesn't.
    #[tokio::test]
    async fn a_release_built_for_another_architecture_is_never_staged() {
        let dir = tempfile::tempdir().unwrap();
        let (signing, public) = keypair();
        let version = "2026.42.0";
        let files = release_files(version, pe_header(0xAA64));
        let channel_url = serve_release(version, &files, signing, None).await;
        let log = dir.path().join("commands.log");
        let slot = OsSlot::new(
            recording_paths(dir.path()),
            "x86_64",
            vec![public],
            Some("2026.41.0".into()),
        );
        slot.begin(&directive(version, channel_url)).await.unwrap();

        let state = settled(&slot, &log).await;
        assert!(
            matches!(&state, OsUpdateState::Failed { reason, .. }
                if reason.contains("aarch64") && reason.contains("x86_64")),
            "{state:?}"
        );
        assert!(!log.exists(), "neither sysupdate nor the reboot ran");
    }

    /// The state a caller reads is already on disk. When the in-memory
    /// state moved first, a test that saw `Failed` and dropped its
    /// temporary directory raced the save still in flight, which recreated
    /// the directory to write `os-update.json` and leaked it (#3039).
    #[tokio::test]
    async fn a_failed_update_is_saved_before_it_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let (signing, public) = keypair();
        let version = "2026.42.0";
        let files = release_files(version, pe_header(0xAA64));
        let channel_url = serve_release(version, &files, signing, None).await;
        let paths = recording_paths(dir.path());
        let state_file = paths.state_file.clone();
        let slot = OsSlot::new(paths, "x86_64", vec![public], Some("2026.41.0".into()));
        slot.begin(&directive(version, channel_url)).await.unwrap();

        // Poll without sleeping, so a report that runs ahead of the save
        // is seen in the gap. The deadline is only a hang guard.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while !matches!(slot.state().await, OsUpdateState::Failed { .. }) {
            assert!(std::time::Instant::now() < deadline, "never failed");
            tokio::task::yield_now().await;
        }
        let saved: OsUpdateState =
            serde_json::from_slice(&std::fs::read(&state_file).unwrap()).unwrap();
        assert!(matches!(saved, OsUpdateState::Failed { .. }), "{saved:?}");
    }

    /// An OS image whose bun speaks other cluster formats would come back
    /// refusing its own state and its peers (#2566). The node checks before
    /// it downloads an image, so nothing is half-applied, and the rollout
    /// sees the update fail with both pairs named.
    #[tokio::test]
    async fn a_release_whose_bun_changes_the_cluster_formats_is_never_staged() {
        let dir = tempfile::tempdir().unwrap();
        let (signing, public) = keypair();
        let version = "2026.42.0";
        let mut files = release_files(version, pe_header(0x8664));
        let current = crate::compatibility::CURRENT;
        files[3].1 = format!(
            "{{\"protocol\":{},\"state\":{},\"version\":\"9.9.9\"}}",
            current.protocol + 1,
            current.state + 1
        )
        .into_bytes();
        let channel_url = serve_release(version, &files, signing, None).await;
        let log = dir.path().join("commands.log");
        let slot = OsSlot::new(
            recording_paths(dir.path()),
            "x86_64",
            vec![public],
            Some("2026.41.0".into()),
        );
        slot.begin(&directive(version, channel_url)).await.unwrap();

        let state = settled(&slot, &log).await;
        let protocol = format!("protocol {} -> {}", current.protocol, current.protocol + 1);
        let state_jump = format!("state {} -> {}", current.state, current.state + 1);
        assert!(
            matches!(&state, OsUpdateState::Failed { reason, .. }
                if reason.contains(&protocol) && reason.contains(&state_jump)
                    && reason.contains("relish netboot")),
            "{state:?}"
        );
        assert!(!log.exists(), "neither sysupdate nor the reboot ran");
        assert!(
            !dir.path().join("staging").join(&files[0].0).exists(),
            "no image was staged"
        );
    }

    /// Every release built before 0.3.5 lists no formats file. Unknown
    /// isn't "the same" before 1.0, so the node refuses it.
    #[tokio::test]
    async fn a_release_that_doesnt_say_its_cluster_formats_is_never_staged() {
        let dir = tempfile::tempdir().unwrap();
        let (signing, public) = keypair();
        let version = "2026.42.0";
        let mut files = release_files(version, pe_header(0x8664));
        files.truncate(3);
        let channel_url = serve_release(version, &files, signing, None).await;
        let log = dir.path().join("commands.log");
        let slot = OsSlot::new(
            recording_paths(dir.path()),
            "x86_64",
            vec![public],
            Some("2026.41.0".into()),
        );
        slot.begin(&directive(version, channel_url)).await.unwrap();

        let state = settled(&slot, &log).await;
        assert!(
            matches!(&state, OsUpdateState::Failed { reason, .. }
                if reason.contains("compatibility.json")),
            "{state:?}"
        );
        assert!(!log.exists(), "neither sysupdate nor the reboot ran");
    }

    /// A connection that stops delivering bytes without closing (a
    /// middlebox dropped the flow) used to leave the node in `Staging` for
    /// good, answering every retry with "in progress".
    #[tokio::test]
    async fn a_stalled_download_fails_the_update_instead_of_hanging() {
        let dir = tempfile::tempdir().unwrap();
        let (signing, public) = keypair();
        let version = "2026.42.0";
        let files = release_files(version, pe_header(0x8664));
        let stalled = files[1].0.clone();
        let channel_url = serve_release(version, &files, signing, Some(&stalled)).await;
        let log = dir.path().join("commands.log");
        let mut paths = recording_paths(dir.path());
        paths.timeouts.idle = std::time::Duration::from_millis(200);
        let slot = OsSlot::new(paths, "x86_64", vec![public], Some("2026.41.0".into()));
        slot.begin(&directive(version, channel_url)).await.unwrap();

        let state = settled(&slot, &log).await;
        assert!(
            matches!(&state, OsUpdateState::Failed { reason, .. } if reason.contains("stalled")),
            "{state:?}"
        );
        assert!(!log.exists(), "neither sysupdate nor the reboot ran");
    }

    /// The idle timeout is time without a byte, not time since the
    /// download began. In the 0.3.5 lab, "download stalled for 60 s"
    /// showed about 10 s after the server froze, 16 s after the fetch
    /// began, which looked like neither (#2418). A server that sends a
    /// chunk every 300 ms for longer than the idle timeout, then stops,
    /// must be read to its last chunk, and called stalled only an idle
    /// timeout after it.
    #[tokio::test]
    async fn the_stall_timer_counts_from_the_last_byte_not_the_start() {
        const CHUNKS: u64 = 8;
        const GAP: std::time::Duration = std::time::Duration::from_millis(300);
        let idle = std::time::Duration::from_secs(1);
        let app = axum::Router::new().route(
            "/trickle",
            axum::routing::get(|| async {
                let trickle = futures_util::stream::unfold(0u64, |sent| async move {
                    if sent == CHUNKS {
                        return None;
                    }
                    if sent > 0 {
                        tokio::time::sleep(GAP).await;
                    }
                    Some((
                        Ok::<_, std::io::Error>(axum::body::Bytes::from(vec![b'x'; 1000])),
                        sent + 1,
                    ))
                });
                axum::body::Body::from_stream(trickle.chain(futures_util::stream::pending()))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        let timeouts = StagingTimeouts {
            idle,
            ..StagingTimeouts::default()
        };
        let client = staging_client(&timeouts).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let started = std::time::Instant::now();
        let error = download(
            &client,
            &format!("http://{address}/trickle"),
            &dir.path().join("image"),
            idle,
        )
        .await
        .unwrap_err();
        let took = started.elapsed();
        let trickled = GAP * (CHUNKS as u32 - 1);
        assert!(
            took >= trickled + idle - std::time::Duration::from_millis(100),
            "called stalled {took:?} in, while bytes still came for {trickled:?}: {error}"
        );
        assert!(took < trickled + idle * 3, "{took:?}");
        assert!(error.contains("stalled for 1 s"), "{error}");
        assert!(
            error.contains(&format!("after {} bytes", CHUNKS * 1000)),
            "every chunk sent before the stall was read: {error}"
        );
    }

    #[tokio::test]
    async fn a_sysupdate_that_never_exits_fails_the_update() {
        let dir = tempfile::tempdir().unwrap();
        let (signing, public) = keypair();
        let version = "2026.42.0";
        let files = release_files(version, pe_header(0x8664));
        let channel_url = serve_release(version, &files, signing, None).await;
        let log = dir.path().join("commands.log");
        let mut paths = recording_paths(dir.path());
        paths.sysupdate = vec!["sh".into(), "-c".into(), "sleep 3600".into(), "sh".into()];
        paths.timeouts.sysupdate = std::time::Duration::from_millis(300);
        let slot = OsSlot::new(paths, "x86_64", vec![public], Some("2026.41.0".into()));
        slot.begin(&directive(version, channel_url)).await.unwrap();

        let state = settled(&slot, &log).await;
        assert!(
            matches!(&state, OsUpdateState::Failed { reason, .. } if reason.contains("didn't finish")),
            "{state:?}"
        );
        assert!(!log.exists(), "the node didn't reboot");
    }

    /// `SHA256SUMS` and its signature are a few KiB; a host that answers
    /// with an endless body is refused, not read into memory.
    #[tokio::test]
    async fn an_oversized_sums_file_is_refused() {
        let app = axum::Router::new().route(
            "/big",
            axum::routing::get(|| async { vec![b'x'; 2 * 1024 * 1024] }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        let client = reqwest::Client::new();
        let error = fetch(
            &client,
            &format!("http://{address}/big"),
            std::time::Duration::from_secs(5),
        )
        .await
        .unwrap_err();
        assert!(error.contains("larger than"), "{error}");
    }

    #[tokio::test]
    async fn a_release_signed_by_another_key_is_never_staged() {
        let dir = tempfile::tempdir().unwrap();
        let (signing, _) = keypair();
        let (_, other_public) = keypair();
        let sums = b"0000000000000000000000000000000000000000000000000000000000000000  reliaburger-os_1.efi\n".to_vec();
        let signature = signing(&sums);
        let app = axum::Router::new()
            .route(
                "/d/os-1-x86_64/reliaburger-os_1.SHA256SUMS",
                axum::routing::get(move || async move { sums }),
            )
            .route(
                "/d/os-1-x86_64/reliaburger-os_1.SHA256SUMS.sig",
                axum::routing::get(move || async move { signature }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        let paths = SlotPaths {
            state_file: dir.path().join("os-update.json"),
            staging: dir.path().join("staging"),
            sysupdate: vec!["false".into()],
            reboot: vec!["false".into()],
            boot_count: dir.path().join("LoaderBootCountPath"),
            esp_entries: dir.path().join("EFI-Linux"),
            boot_complete: vec!["true".into()],
            timeouts: StagingTimeouts::default(),
        };
        let slot = OsSlot::new(paths, "x86_64", vec![other_public], Some("0".into()));
        let directive = OsDirective {
            rollout_id: "r".into(),
            version: "1".into(),
            channel_url: format!("http://{address}/d/os-channel/os-channel.json"),
        };
        slot.begin(&directive).await.unwrap();
        // Up to 60 s, as in `settled` (#2955).
        for _ in 0..3000 {
            if matches!(slot.state().await, OsUpdateState::Failed { .. }) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(
            matches!(slot.state().await, OsUpdateState::Failed { reason, .. } if reason.contains("signature")),
            "{:?}",
            slot.state().await
        );
        assert!(!dir.path().join("staging").exists());
    }
}
