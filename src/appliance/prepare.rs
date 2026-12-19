//! `bun appliance prepare`: from a seed to a node that bun can start.
//!
//! The steps are a pure function of the seed and what's already on disk
//! ([`next_step`]), so every transition is a unit test, and a node that
//! reboots halfway (after enrolling, say, but before it had the master
//! key) carries on from where it stopped instead of enrolling again with a
//! token that's already spent. `node.toml` is always written last.

use std::collections::BTreeMap;
use std::io::Write;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::seed::{Seed, SeedConfig, SeedError, SeedRole};

/// Where prepare reads and writes. [`Paths::system`] in production; tests
/// point it at a temporary directory.
#[derive(Debug, Clone)]
pub struct Paths {
    /// `/etc/reliaburger`: node.toml, the identity, the master key, and a
    /// copy of the seed's `seed.toml` for the steps after enrolling.
    pub config_dir: PathBuf,
    /// systemd's `$CREDENTIALS_DIRECTORY`, holding `reliaburger.seed`.
    pub credentials_dir: Option<PathBuf>,
    /// The `RBSEED` stick's device node.
    pub stick_device: PathBuf,
    /// Where the stick is mounted while it's read.
    pub stick_mount: PathBuf,
    /// How long to wait for the stick to appear: USB storage can take a few
    /// seconds after boot. Every unseeded boot pays it.
    pub stick_wait: Duration,
    /// `/sys/class/net`, for this machine's MAC addresses.
    pub net_dir: PathBuf,
    /// Where an unclaimed machine keeps its claim key and a claimed seed
    /// (`super::claim`). `None` runs no claim server: no seed then means
    /// bun runs standalone.
    pub claim_dir: Option<PathBuf>,
    /// `/etc/hostname`: a prepared node is named after its node (#2604).
    pub hostname_file: PathBuf,
    /// The node's data volume, which [`mark_node_disk`] labels once the
    /// node is prepared. `None` leaves every volume alone.
    pub data_volume: Option<DataVolume>,
}

/// The btrfs filesystem label of a prepared node's data volume. The image
/// ships the data partition as `reliaburger-data`; [`mark_node_disk`]
/// relabels its filesystem to this once `node.toml` is in place. The
/// netboot installer reports every filesystem label on a disk it would
/// overwrite, so `relish netboot` sees this one without mounting anything
/// and never wipes the disk unless the operator says yes at its terminal,
/// even when `--wipe` lists the machine (#2885). The GPT partition name
/// stays `reliaburger-data`.
pub const NODE_DATA_LABEL: &str = "reliaburger-node";

/// Where the data volume is mounted, and the `btrfs` program that labels
/// it.
#[derive(Debug, Clone)]
pub struct DataVolume {
    /// `btrfs`, from btrfs-progs.
    pub btrfs: PathBuf,
    /// `/`: the data partition is the appliance's root filesystem.
    pub mount: PathBuf,
}

impl Paths {
    pub fn system() -> Self {
        Paths {
            config_dir: PathBuf::from(super::seed::CONFIG_DIR),
            credentials_dir: std::env::var_os("CREDENTIALS_DIRECTORY").map(PathBuf::from),
            stick_device: PathBuf::from("/dev/disk/by-label/RBSEED"),
            stick_mount: PathBuf::from("/run/reliaburger-seed-stick"),
            stick_wait: Duration::from_secs(10),
            net_dir: PathBuf::from("/sys/class/net"),
            claim_dir: Some(PathBuf::from("/var/lib/reliaburger/claim")),
            hostname_file: PathBuf::from("/etc/hostname"),
            data_volume: Some(DataVolume {
                btrfs: PathBuf::from("btrfs"),
                mount: PathBuf::from("/"),
            }),
        }
    }

    fn node_toml(&self) -> PathBuf {
        self.config_dir.join("node.toml")
    }
    fn identity_dir(&self) -> PathBuf {
        self.config_dir.join("identity")
    }
    fn master_key(&self) -> PathBuf {
        self.config_dir.join("master.key")
    }
    fn kept_seed(&self) -> PathBuf {
        self.config_dir.join("seed.toml")
    }
}

/// What's on the node's disk already.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Disk {
    pub node_toml: bool,
    pub identity: bool,
    pub master_key: bool,
}

impl Disk {
    pub fn read(paths: &Paths) -> Self {
        Disk {
            node_toml: paths.node_toml().is_file(),
            identity: paths.identity_dir().join("bundle.committed").is_file(),
            master_key: paths.master_key().is_file(),
        }
    }
}

/// The next thing prepare does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// node.toml exists: bun can start.
    Done,
    /// No seed and nothing on disk: bun runs standalone.
    NoSeed,
    /// A spike seed: install its files as they are.
    InstallLegacy,
    /// A create seed: install the bootstrap material.
    InstallBootstrap,
    /// A join seed and no identity yet: enrol with the token.
    Enrol,
    /// Enrolled, no master key yet: fetch it with the new certificate.
    FetchMasterKey,
    /// Everything but node.toml: write it.
    WriteConfig,
}

/// The step to take, given the seed (if any) and the disk.
pub fn next_step(seed: Option<&Seed>, disk: Disk) -> Step {
    if disk.node_toml {
        return Step::Done;
    }
    match seed {
        None => Step::NoSeed,
        Some(Seed::Legacy { .. }) => Step::InstallLegacy,
        Some(Seed::V1 { config, .. }) => match (config.role, disk.identity, disk.master_key) {
            (SeedRole::Create, true, true) => Step::WriteConfig,
            (SeedRole::Create, _, _) => Step::InstallBootstrap,
            (SeedRole::Join, false, _) => Step::Enrol,
            (SeedRole::Join, true, false) => Step::FetchMasterKey,
            (SeedRole::Join, true, true) => Step::WriteConfig,
        },
    }
}

/// Why prepare stopped.
#[derive(Debug, thiserror::Error)]
pub enum PrepareError {
    #[error(transparent)]
    Seed(#[from] SeedError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("enrolling as {node} failed for good: {reason}")]
    Enrol { node: String, reason: String },
    #[error("this node has no address on its default route yet")]
    NoAddress,
    #[error("{0}")]
    Config(String),
}

/// Where the seed came from, for the log and for wiping a create seed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// Posted by `relish machines claim`.
    Claim,
    Credential,
    Stick {
        file: String,
    },
    /// The copy of `seed.toml` kept from an earlier boot.
    Kept,
}

impl std::fmt::Display for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Source::Claim => write!(f, "a claim over the LAN"),
            Source::Credential => write!(f, "the reliaburger.seed credential"),
            Source::Stick { file } => write!(f, "the RBSEED stick ({file})"),
            Source::Kept => write!(f, "the seed kept from an earlier boot"),
        }
    }
}

/// Run every step until the node is ready (or has no seed). Retries what
/// the network can fix; stops on what it can't, such as a spent token.
pub async fn run(paths: &Paths) -> Result<Step, PrepareError> {
    if Disk::read(paths).node_toml {
        say("node.toml is in place");
        // BLOCKING-OK: appliance prepare: its own process, one step at a time before bun starts, with nothing else on its runtime
        name_host(paths);
        // BLOCKING-OK: appliance prepare: its own process, one step at a time before bun starts, with nothing else on its runtime
        mark_node_disk(paths);
        // A power cut can land between writing node.toml and clearing the
        // claimed seed below, so clear it here too.
        clear_claimed_seed(paths).await;
        return Ok(Step::Done);
    }
    // BLOCKING-OK: appliance prepare: its own process, one step at a time before bun starts, with nothing else on its runtime
    let mut found = find_seed(paths)?;
    if found.is_none()
        && let Some(claim_dir) = &paths.claim_dir
    {
        wait_for_claim(paths, claim_dir).await?;
        // BLOCKING-OK: appliance prepare: its own process, one step at a time before bun starts, with nothing else on its runtime
        found = find_seed(paths)?;
    }
    let (seed, source) = match found {
        Some((seed, source)) => (Some(seed), Some(source)),
        None => (None, None),
    };
    if let Some(source) = &source {
        say(&format!("seed from {source}"));
    }
    loop {
        let step = next_step(seed.as_ref(), Disk::read(paths));
        match (step, &seed) {
            (Step::Done, _) => {
                say("node.toml is in place");
                // BLOCKING-OK: appliance prepare: its own process, one step at a time before bun starts, with nothing else on its runtime
                name_host(paths);
                // BLOCKING-OK: appliance prepare: its own process, one step at a time before bun starts, with nothing else on its runtime
                mark_node_disk(paths);
                clear_claimed_seed(paths).await;
                if let (Some(Source::Stick { file }), Some(Seed::V1 { config, .. })) =
                    (&source, &seed)
                    && config.role == SeedRole::Create
                {
                    // BLOCKING-OK: appliance prepare: its own process, one step at a time before bun starts, with nothing else on its runtime
                    wipe_from_stick(paths, file);
                }
                return Ok(Step::Done);
            }
            (Step::NoSeed, _) => {
                say("no seed; bun runs standalone");
                return Ok(Step::NoSeed);
            }
            (Step::InstallLegacy, Some(Seed::Legacy { files })) => {
                // BLOCKING-OK: appliance prepare: its own process, one step at a time before bun starts, with nothing else on its runtime
                install_files(paths, files)?;
                // BLOCKING-OK: appliance prepare: its own process, one step at a time before bun starts, with nothing else on its runtime
                install_ssh_key(paths);
            }
            (Step::InstallBootstrap, Some(Seed::V1 { config, files })) => {
                if super::seed::CREATE_FILES
                    .iter()
                    .any(|file| !files.contains_key(*file))
                {
                    // Only the kept seed.toml is left (the stick was wiped or
                    // removed before the files landed): nothing to install.
                    return Err(PrepareError::Config(
                        "the create seed's bootstrap files are gone; seed this node again".into(),
                    ));
                }
                // BLOCKING-OK: appliance prepare: its own process, one step at a time before bun starts, with nothing else on its runtime
                keep_seed(paths, config)?;
                // BLOCKING-OK: appliance prepare: its own process, one step at a time before bun starts, with nothing else on its runtime
                install_files(paths, files)?;
                // BLOCKING-OK: appliance prepare: its own process, one step at a time before bun starts, with nothing else on its runtime
                install_ssh_key(paths);
            }
            (Step::Enrol, Some(Seed::V1 { config, files })) => {
                // BLOCKING-OK: appliance prepare: its own process, one step at a time before bun starts, with nothing else on its runtime
                keep_seed(paths, config)?;
                // BLOCKING-OK: appliance prepare: its own process, one step at a time before bun starts, with nothing else on its runtime
                write_private(
                    &paths.config_dir.join("authorized_keys"),
                    files.get("authorized_keys"),
                )?;
                // BLOCKING-OK: appliance prepare: its own process, one step at a time before bun starts, with nothing else on its runtime
                install_ssh_key(paths);
                enrol(paths, config).await?;
            }
            (Step::FetchMasterKey, Some(Seed::V1 { config, .. })) => {
                fetch_master_key(paths, config).await?;
            }
            (Step::WriteConfig, Some(Seed::V1 { config, .. })) => {
                let advertise = advertise_address(config).await?;
                let node = config.node_config(advertise);
                node.validate()
                    .map_err(|e| PrepareError::Config(e.to_string()))?;
                let text = toml::to_string_pretty(&node)
                    .map_err(|e| PrepareError::Config(e.to_string()))?;
                // BLOCKING-OK: appliance prepare: its own process, one step at a time before bun starts, with nothing else on its runtime
                write_atomic(&paths.node_toml(), text.as_bytes(), 0o600)?;
                say(&format!(
                    "{} is ready to {} {} as {} on {advertise}",
                    paths.node_toml().display(),
                    if config.role == SeedRole::Create {
                        "create"
                    } else {
                        "join"
                    },
                    config.cluster,
                    config.node,
                ));
            }
            (step, _) => unreachable!("next_step returned {step:?} for this seed"),
        }
    }
}

/// The seed, from (in order) the credential, the stick, or the copy kept
/// from an earlier boot.
fn find_seed(paths: &Paths) -> Result<Option<(Seed, Source)>, PrepareError> {
    if let Some(claim_dir) = &paths.claim_dir {
        let path = claim_dir.join("claimed.seed");
        if path.is_file() {
            return Ok(Some((
                Seed::from_tar_gz(&std::fs::read(path)?)?,
                Source::Claim,
            )));
        }
    }
    if let Some(dir) = &paths.credentials_dir {
        let path = dir.join("reliaburger.seed");
        if path.is_file() {
            return Ok(Some((
                Seed::from_tar_gz(&std::fs::read(path)?)?,
                Source::Credential,
            )));
        }
    }
    if let Some((bytes, file)) = read_stick(paths) {
        return Ok(Some((Seed::from_tar_gz(&bytes)?, Source::Stick { file })));
    }
    let kept = paths.kept_seed();
    if kept.is_file() {
        let text = std::fs::read_to_string(kept)?;
        let config: SeedConfig =
            toml::from_str(&text).map_err(|e| SeedError::Config(e.to_string()))?;
        return Ok(Some((
            Seed::V1 {
                config: Box::new(config),
                files: BTreeMap::new(),
            },
            Source::Kept,
        )));
    }
    Ok(None)
}

/// No seed anywhere: become unclaimed until `relish machines claim` posts one.
async fn wait_for_claim(paths: &Paths, claim_dir: &Path) -> Result<(), PrepareError> {
    // BLOCKING-OK: appliance prepare: its own process, one step at a time before bun starts, with nothing else on its runtime
    if make_claim_dir(claim_dir)? == CopyOnWrite::Unsupported {
        say(&format!(
            "{} can't turn copy-on-write off; on a copy-on-write filesystem a claimed seed's zeroing won't reach its blocks",
            claim_dir.display()
        ));
    }
    // BLOCKING-OK: appliance prepare: its own process, one step at a time before bun starts, with nothing else on its runtime
    let key = super::claim::ClaimKey::load_or_create(claim_dir)?;
    let info = super::claim::MachineInfo {
        // BLOCKING-OK: appliance prepare: its own process, one step at a time before bun starts, with nothing else on its runtime
        macs: stick_names(&paths.net_dir)
            .into_iter()
            .map(|name| name.replace('-', ":"))
            .collect(),
        arch: std::env::consts::ARCH.to_string(),
        os_version: tokio::fs::read_to_string("/usr/lib/os-release")
            .await
            .ok()
            .and_then(|text| {
                text.lines()
                    .find_map(|line| line.strip_prefix("IMAGE_VERSION="))
                    .map(|v| v.trim_matches('"').to_string())
            }),
        fingerprint: key.fingerprint(),
    };
    say(&format!(
        "no seed: unclaimed, claim key {} on port {}",
        super::claim::short_fingerprint(&info.fingerprint),
        super::claim::CLAIM_PORT
    ));
    super::claim::serve_until_claimed(&key, info, claim_dir.join("claimed.seed")).await?;
    say("claimed");
    Ok(())
}

/// This machine's MAC addresses as the stick names them (`aa-bb-…`).
pub fn stick_names(net_dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(net_dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| std::fs::read_to_string(entry.path().join("address")).ok())
        .map(|mac| mac.trim().to_ascii_lowercase().replace(':', "-"))
        .filter(|mac| !mac.is_empty() && mac != "00-00-00-00-00-00")
        .collect();
    names.sort();
    names.dedup();
    names
}

/// Mount the stick read-only (waiting [`Paths::stick_wait`] for it to appear) and read
/// `seeds/<mac>.seed` for one of this machine's NICs, or `reliaburger.seed`.
fn read_stick(paths: &Paths) -> Option<(Vec<u8>, String)> {
    let deadline = std::time::Instant::now() + paths.stick_wait;
    while !paths.stick_device.exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(250));
    }
    if !paths.stick_device.exists() {
        return None;
    }
    let mount = &paths.stick_mount;
    std::fs::create_dir_all(mount).ok()?;
    if !run_command(
        "mount",
        &[
            "-o",
            "ro",
            &paths.stick_device.to_string_lossy(),
            &mount.to_string_lossy(),
        ],
    ) {
        say("couldn't mount the RBSEED stick");
        return None;
    }
    let mut found = None;
    for name in stick_names(&paths.net_dir) {
        let file = format!("seeds/{name}.seed");
        if let Ok(bytes) = std::fs::read(mount.join(&file)) {
            found = Some((bytes, file));
            break;
        }
    }
    if found.is_none()
        && let Ok(bytes) = std::fs::read(mount.join("reliaburger.seed"))
    {
        found = Some((bytes, "reliaburger.seed".to_string()));
    }
    if found.is_none() {
        say("the RBSEED stick has no seed for this machine's MAC addresses");
    }
    run_command("umount", &[&mount.to_string_lossy()]);
    found
}

/// Zero and remove the seed a claim delivered, if there is one: it may
/// hold the master key, and its files are installed now.
async fn clear_claimed_seed(paths: &Paths) {
    let Some(claim_dir) = &paths.claim_dir else {
        return;
    };
    let path = claim_dir.join("claimed.seed");
    let shown = path.display().to_string();
    let cleared = tokio::task::spawn_blocking(move || match zero_and_remove(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        outcome => outcome,
    })
    .await;
    if !matches!(cleared, Ok(Ok(()))) {
        say(&format!("couldn't clear {shown}; remove it by hand"));
    }
}

/// Whether a directory's new files are written in place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CopyOnWrite {
    /// Copy-on-write is off: an overwrite reaches the file's own blocks.
    // Only Linux has the switch.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Off,
    /// The filesystem has no such switch (tmpfs, ext4, APFS). Ext4 and
    /// tmpfs overwrite in place anyway; only a copy-on-write filesystem
    /// without the flag keeps the old blocks.
    Unsupported,
}

/// Btrfs's no-copy-on-write inode flag (`FS_NOCOW_FL` in `linux/fs.h`,
/// what `chattr +C` sets). libc doesn't export it.
#[cfg(target_os = "linux")]
const FS_NOCOW_FL: libc::c_int = 0x0080_0000;

/// Make the claim directory, private, with copy-on-write off where the
/// filesystem has the switch. It must happen before the claim writes a
/// seed into it: Btrfs only lets a file take the flag while it's empty,
/// and a new file takes it from its directory. Without it, the zeros
/// [`zero_and_remove`] writes over a claimed seed land in new blocks, and
/// the master key stays in the old ones.
pub(crate) fn make_claim_dir(dir: &Path) -> std::io::Result<CopyOnWrite> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    disable_copy_on_write(dir)
}

#[cfg(target_os = "linux")]
fn disable_copy_on_write(dir: &Path) -> std::io::Result<CopyOnWrite> {
    use std::os::fd::AsRawFd;
    let handle = std::fs::File::open(dir)?;
    let read_flags = || {
        let mut flags: libc::c_int = 0;
        // SAFETY: `handle` keeps the descriptor open through the call, and
        // FS_IOC_GETFLAGS writes one int into `flags`, which outlives it.
        let result = unsafe { libc::ioctl(handle.as_raw_fd(), libc::FS_IOC_GETFLAGS, &mut flags) };
        if result == 0 {
            Ok(flags)
        } else {
            Err(std::io::Error::last_os_error())
        }
    };
    let flags = match read_flags() {
        Ok(flags) => flags,
        Err(error) => return unsupported_or(error),
    };
    if flags & FS_NOCOW_FL != 0 {
        return Ok(CopyOnWrite::Off);
    }
    let wanted = flags | FS_NOCOW_FL;
    // SAFETY: as above; FS_IOC_SETFLAGS reads one int from `wanted`, which
    // outlives the call.
    let result = unsafe { libc::ioctl(handle.as_raw_fd(), libc::FS_IOC_SETFLAGS, &wanted) };
    if result != 0 {
        return unsupported_or(std::io::Error::last_os_error());
    }
    // An older ext4 accepts flags it doesn't keep, so believe the flag
    // only once it reads back.
    match read_flags() {
        Ok(flags) if flags & FS_NOCOW_FL != 0 => Ok(CopyOnWrite::Off),
        Ok(_) => Ok(CopyOnWrite::Unsupported),
        Err(error) => unsupported_or(error),
    }
}

/// A filesystem that has no inode flags, or not this one, isn't an error.
#[cfg(target_os = "linux")]
fn unsupported_or(error: std::io::Error) -> std::io::Result<CopyOnWrite> {
    match error.raw_os_error() {
        Some(libc::ENOTTY | libc::EOPNOTSUPP | libc::ENOSYS | libc::EINVAL) => {
            Ok(CopyOnWrite::Unsupported)
        }
        _ => Err(error),
    }
}

#[cfg(not(target_os = "linux"))]
fn disable_copy_on_write(dir: &Path) -> std::io::Result<CopyOnWrite> {
    std::fs::metadata(dir)?;
    Ok(CopyOnWrite::Unsupported)
}

/// Overwrite `path` with zeros, flush them, then remove it: a seed that may
/// hold the master key shouldn't stay readable in the blocks an unlink
/// leaves behind. On Btrfs that holds only for a file made with
/// copy-on-write off ([`make_claim_dir`]); a stick's FAT overwrites in
/// place.
fn zero_and_remove(path: &Path) -> std::io::Result<()> {
    let len = std::fs::metadata(path)?.len();
    let mut handle = std::fs::OpenOptions::new().write(true).open(path)?;
    handle.write_all(&vec![0u8; len as usize])?;
    handle.sync_all()?;
    std::fs::remove_file(path)
}

/// Overwrite a create seed on the stick and delete it: it carries the
/// cluster's master key, which mustn't outlive its job on removable media.
fn wipe_from_stick(paths: &Paths, file: &str) {
    let mount = &paths.stick_mount;
    if !paths.stick_device.exists()
        || !run_command(
            "mount",
            &[
                "-o",
                "rw",
                &paths.stick_device.to_string_lossy(),
                &mount.to_string_lossy(),
            ],
        )
    {
        say(&format!(
            "couldn't remount the RBSEED stick to wipe {file}; remove it by hand"
        ));
        return;
    }
    let wiped = zero_and_remove(&mount.join(file)).is_ok();
    run_command("sync", &[]);
    run_command("umount", &[&mount.to_string_lossy()]);
    say(&if wiped {
        format!("wiped {file} from the RBSEED stick: it held the master key")
    } else {
        format!("couldn't wipe {file} from the RBSEED stick; remove it by hand")
    });
}

/// Enrol with the seed's token through each member in turn, until one
/// answers. A refusal (a spent, expired or mismatched token, another CA)
/// won't change by retrying, so it ends prepare.
async fn enrol(paths: &Paths, config: &SeedConfig) -> Result<(), PrepareError> {
    let join = config
        .join
        .as_ref()
        .ok_or_else(|| PrepareError::Config("no [join]".into()))?;
    let mut delay = Duration::from_secs(2);
    loop {
        for member in &join.members {
            let base = format!("https://{}", std::net::SocketAddr::new(*member, 9117));
            match crate::sesame::join::enrol(
                &base,
                &join.token,
                &config.node,
                Some(&join.ca_fingerprint),
            )
            .await
            {
                Ok(enrolment) => {
                    // BLOCKING-OK: appliance prepare: its own process, one step at a time before bun starts, with nothing else on its runtime
                    crate::sesame::identity_store::save(&paths.identity_dir(), &enrolment.identity)
                        .map_err(|e| PrepareError::Config(format!("saving the identity: {e}")))?;
                    // BLOCKING-OK: appliance prepare, as above
                    crate::council::admission::ExpectedCouncil::save(
                        &paths.identity_dir(),
                        &enrolment.council,
                    )
                    .map_err(|e| {
                        PrepareError::Config(format!("saving the expected council: {e}"))
                    })?;
                    say(&format!("enrolled as {} through {member}", config.node));
                    return Ok(());
                }
                Err(error) if is_final(&error) => {
                    return Err(PrepareError::Enrol {
                        node: config.node.clone(),
                        reason: error.to_string(),
                    });
                }
                Err(error) => say(&format!(
                    "enrolling through {member}: {error}; trying again"
                )),
            }
        }
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(Duration::from_secs(30));
    }
}

/// A refusal that retrying can't fix. A member that isn't ready yet (no
/// council, a follower that can't write) answers 503 or 400 with a
/// "leader" hint, and is worth asking again.
fn is_final(error: &crate::sesame::join::JoinClientError) -> bool {
    use crate::sesame::join::JoinClientError;
    match error {
        JoinClientError::FingerprintMismatch { .. }
        | JoinClientError::Incompatible(_)
        | JoinClientError::InvalidNodeId { .. } => true,
        JoinClientError::Rejected(reason) => {
            let reason = reason.to_ascii_lowercase();
            [
                "consumed",
                "expired",
                "invalid join token",
                "different node id",
                "invalid node id",
                "retired",
            ]
            .iter()
            .any(|word| reason.contains(word))
        }
        JoinClientError::Transport(_) | JoinClientError::Malformed(_) => false,
    }
}

/// Fetch the master key with the identity just enrolled (G1), retrying
/// until a member answers. Only the council leader does (a follower answers
/// 503, as for enrolment and renewal), so each member is asked in turn.
async fn fetch_master_key(paths: &Paths, config: &SeedConfig) -> Result<(), PrepareError> {
    let join = config
        .join
        .as_ref()
        .ok_or_else(|| PrepareError::Config("no [join]".into()))?;
    // BLOCKING-OK: appliance prepare: its own process, one step at a time before bun starts, with nothing else on its runtime
    let identity = crate::sesame::identity_store::load(&paths.identity_dir())
        .map_err(|e| PrepareError::Config(format!("loading the identity: {e}")))?
        .ok_or_else(|| PrepareError::Config("the identity vanished".into()))?;
    let mut delay = Duration::from_secs(2);
    loop {
        for member in &join.members {
            let base = format!("https://{}", std::net::SocketAddr::new(*member, 9117));
            match crate::sesame::join::fetch_master_key(&base, &identity).await {
                Ok(key) => {
                    // BLOCKING-OK: appliance prepare: its own process, one step at a time before bun starts, with nothing else on its runtime
                    write_atomic(&paths.master_key(), hex::encode(key).as_bytes(), 0o600)?;
                    say(&format!("fetched the master key from {member}"));
                    return Ok(());
                }
                Err(error) => say(&format!(
                    "fetching the master key from {member}: {error}; trying again"
                )),
            }
        }
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(Duration::from_secs(30));
    }
}

/// The seed's address, or the default route's, waiting up to a minute for
/// DHCP.
async fn advertise_address(config: &SeedConfig) -> Result<IpAddr, PrepareError> {
    if let Some(address) = config.advertise {
        return Ok(address);
    }
    for _ in 0..30 {
        // BLOCKING-OK: appliance prepare: its own process, one step at a time before bun starts, with nothing else on its runtime
        if let Some(address) = super::address::detect() {
            return Ok(address);
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    Err(PrepareError::NoAddress)
}

/// Keep `seed.toml` (with its now-spent token) for the steps after enrol,
/// which may run on a later boot without the stick.
fn keep_seed(paths: &Paths, config: &SeedConfig) -> Result<(), PrepareError> {
    let text = toml::to_string_pretty(config).map_err(|e| PrepareError::Config(e.to_string()))?;
    write_atomic(&paths.kept_seed(), text.as_bytes(), 0o600)?;
    Ok(())
}

/// Write the seed's files under the config directory, node.toml last.
fn install_files(paths: &Paths, files: &BTreeMap<String, Vec<u8>>) -> Result<(), PrepareError> {
    let mut ordered: Vec<(&String, &Vec<u8>)> = files.iter().collect();
    // node.toml, then bundle.committed, last: each marks a step as done.
    ordered.sort_by_key(|(name, _)| match name.as_str() {
        "node.toml" => 2,
        "identity/bundle.committed" => 1,
        _ => 0,
    });
    for (name, data) in ordered {
        write_atomic(&paths.config_dir.join(name), data, 0o600)?;
    }
    Ok(())
}

fn write_private(path: &Path, data: Option<&Vec<u8>>) -> Result<(), PrepareError> {
    if let Some(data) = data {
        write_atomic(path, data, 0o600)?;
    }
    Ok(())
}

/// Write beside the target and rename into place, with owner-only modes.
pub(crate) fn write_atomic(path: &Path, data: &[u8], mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)?;
    let temporary = parent.join(format!(
        ".{}.tmp",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("file")
    ));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(mode)
        .open(&temporary)?;
    file.write_all(data)?;
    file.sync_all()?;
    std::fs::rename(&temporary, path)
}

/// `node` as a host name: a DNS label of 1–63 letters, digits and
/// hyphens, with no hyphen at either end, in lower case. `None` if it
/// isn't one.
fn host_name(node: &str) -> Option<String> {
    let valid = (1..=63).contains(&node.len())
        && node.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && !node.starts_with('-')
        && !node.ends_with('-');
    valid.then(|| node.to_ascii_lowercase())
}

/// Name the machine after its node, from `node.toml`, instead of the
/// image's `reliaburger`, so SSH prompts, logs and DHCP leases say which
/// node it is (#2604). `/etc/hostname` keeps it for the boots after;
/// on the machine itself the running kernel takes it now too. Best effort:
/// a node that can't be renamed still starts. Prepare runs it when it
/// writes `node.toml`, and bun on every start on an appliance, so nodes
/// claimed before this get their names too. Blocking.
pub fn name_host(paths: &Paths) {
    let node = std::fs::read_to_string(paths.node_toml())
        .ok()
        .and_then(|text| crate::config::node::NodeConfig::parse(&text).ok())
        .and_then(|config| config.node.name);
    let Some(node) = node else {
        return;
    };
    let Some(name) = host_name(&node) else {
        say(&format!(
            "node name {node:?} isn't a valid host name; keeping this one"
        ));
        return;
    };
    let line = format!("{name}\n");
    if std::fs::read_to_string(&paths.hostname_file)
        .ok()
        .as_deref()
        != Some(line.as_str())
    {
        if let Err(error) = write_atomic(&paths.hostname_file, line.as_bytes(), 0o644) {
            say(&format!(
                "can't write {}: {error}",
                paths.hostname_file.display()
            ));
            return;
        }
        say(&format!("host name is now {name}"));
    }
    if paths.config_dir == Path::new(super::seed::CONFIG_DIR)
        && let Err(error) = nix::unistd::sethostname(&name)
    {
        say(&format!("can't set the host name to {name}: {error}"));
    }
}

/// Label a prepared node's data volume [`NODE_DATA_LABEL`], so the
/// netboot installer's disk report shows `relish netboot` that wiping
/// this disk loses a node (#2885). Only once `node.toml` is in place, and
/// only if the label isn't there yet. Best effort: a node whose disk
/// can't be labelled still starts. Prepare runs it, and bun on every start
/// on an appliance, so nodes prepared before this get the label too.
/// Blocking.
pub fn mark_node_disk(paths: &Paths) {
    let Some(volume) = &paths.data_volume else {
        return;
    };
    if !paths.node_toml().is_file() {
        return;
    }
    let label = |new: Option<&str>| {
        let mut command = std::process::Command::new(&volume.btrfs);
        command.args(["filesystem", "label"]).arg(&volume.mount);
        command.args(new);
        command.output()
    };
    let current = label(None);
    if let Ok(output) = &current
        && output.status.success()
        && String::from_utf8_lossy(&output.stdout).trim() == NODE_DATA_LABEL
    {
        return;
    }
    match label(Some(NODE_DATA_LABEL)) {
        Ok(output) if output.status.success() => say(&format!(
            "labelled the data volume {NODE_DATA_LABEL}: relish netboot asks before it wipes this disk"
        )),
        Ok(output) => say(&format!(
            "can't label the data volume {NODE_DATA_LABEL}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )),
        Err(error) => say(&format!(
            "can't label the data volume {NODE_DATA_LABEL}: {error}"
        )),
    }
}

/// A seed's `authorized_keys` (the lab image only: it has sshd) becomes
/// root's, and starts sshd.
fn install_ssh_key(paths: &Paths) {
    let keys = paths.config_dir.join("authorized_keys");
    if !keys.is_file() || paths.config_dir != Path::new(super::seed::CONFIG_DIR) {
        return;
    }
    if std::fs::create_dir_all("/root/.ssh").is_ok()
        && std::fs::copy(&keys, "/root/.ssh/authorized_keys").is_ok()
    {
        run_command("systemctl", &["--no-block", "start", "ssh.socket"]);
        say("seed installed root's SSH key");
    }
}

fn run_command(program: &str, args: &[&str]) -> bool {
    std::process::Command::new(program)
        .args(args)
        .status()
        .is_ok_and(|status| status.success())
}

/// Console lines carry the prefix the boot test and the lab grep for.
fn say(message: &str) {
    crate::diag_stdout!("reliaburger: {message}");
}

#[cfg(test)]
mod tests {
    use super::super::seed::tests::{JOIN_TOML, tarball};
    use super::*;

    fn join_seed() -> Seed {
        Seed::from_tar_gz(&tarball(&[("seed.toml", JOIN_TOML.as_bytes())])).unwrap()
    }

    fn create_seed() -> Seed {
        let toml = "schema = 1\ncluster = \"home\"\nnode = \"home-1\"\nrole = \"create\"\n";
        Seed::from_tar_gz(&tarball(&[
            ("seed.toml", toml.as_bytes()),
            ("master.key", b"00"),
            ("security-bootstrap.json", b"{}"),
            ("identity/bundle.committed", b""),
        ]))
        .unwrap()
    }

    fn disk(node_toml: bool, identity: bool, master_key: bool) -> Disk {
        Disk {
            node_toml,
            identity,
            master_key,
        }
    }

    #[test]
    fn a_prepared_node_is_done_whatever_the_seed() {
        for seed in [None, Some(join_seed()), Some(create_seed())] {
            assert_eq!(
                next_step(seed.as_ref(), disk(true, false, false)),
                Step::Done
            );
        }
    }

    #[test]
    fn no_seed_runs_standalone() {
        assert_eq!(next_step(None, Disk::default()), Step::NoSeed);
    }

    #[test]
    fn a_joiner_enrols_then_fetches_the_key_then_writes_its_config() {
        let seed = join_seed();
        assert_eq!(
            next_step(Some(&seed), disk(false, false, false)),
            Step::Enrol
        );
        assert_eq!(
            next_step(Some(&seed), disk(false, true, false)),
            Step::FetchMasterKey
        );
        assert_eq!(
            next_step(Some(&seed), disk(false, true, true)),
            Step::WriteConfig
        );
    }

    #[test]
    fn a_creator_installs_its_bootstrap_then_writes_its_config() {
        let seed = create_seed();
        assert_eq!(
            next_step(Some(&seed), disk(false, false, false)),
            Step::InstallBootstrap
        );
        assert_eq!(
            next_step(Some(&seed), disk(false, true, false)),
            Step::InstallBootstrap
        );
        assert_eq!(
            next_step(Some(&seed), disk(false, true, true)),
            Step::WriteConfig
        );
    }

    #[test]
    fn a_spike_seed_is_installed_as_is() {
        let seed = Seed::from_tar_gz(&tarball(&[("node.toml", b"[node]\n")])).unwrap();
        assert_eq!(next_step(Some(&seed), Disk::default()), Step::InstallLegacy);
    }

    fn paths(dir: &Path) -> Paths {
        Paths {
            config_dir: dir.join("etc"),
            credentials_dir: Some(dir.join("creds")),
            stick_device: dir.join("no-stick"),
            stick_mount: dir.join("mnt"),
            stick_wait: Duration::ZERO,
            net_dir: dir.join("net"),
            claim_dir: None,
            hostname_file: dir.join("hostname"),
            data_volume: None,
        }
    }

    /// Every appliance image is named `reliaburger`, which made SSH
    /// prompts, logs and DHCP leases useless for telling nodes apart
    /// (#2604). A node takes its name from its config, on the boot that
    /// writes it and on every boot after.
    #[tokio::test]
    async fn a_prepared_node_is_named_after_its_node() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        std::fs::create_dir_all(&paths.config_dir).unwrap();
        std::fs::write(&paths.hostname_file, "reliaburger\n").unwrap();
        std::fs::write(
            paths.config_dir.join("node.toml"),
            "[node]\nname = \"wyse-2\"\n",
        )
        .unwrap();
        assert_eq!(run(&paths).await.unwrap(), Step::Done);
        assert_eq!(
            std::fs::read_to_string(&paths.hostname_file).unwrap(),
            "wyse-2\n"
        );
    }

    /// A fake `btrfs` that keeps the label in `<dir>/label` and logs each
    /// call to `<dir>/calls`. Written beside and renamed into place, so no
    /// test execs a file that's still open for writing (ETXTBSY).
    fn fake_btrfs(dir: &Path, label: &str) -> DataVolume {
        use std::os::unix::fs::PermissionsExt;
        let state = dir.join("btrfs-state");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(state.join("label"), format!("{label}\n")).unwrap();
        let script = format!(
            "#!/bin/sh\n\
             echo \"$*\" >>'{state}/calls'\n\
             if [ $# -eq 4 ]; then printf '%s\\n' \"$4\" >'{state}/label'; else cat '{state}/label'; fi\n",
            state = state.display()
        );
        let staged = dir.join("btrfs.staged");
        std::fs::write(&staged, script).unwrap();
        std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755)).unwrap();
        let btrfs = dir.join("btrfs");
        std::fs::rename(&staged, &btrfs).unwrap();
        DataVolume {
            btrfs,
            mount: dir.join("root"),
        }
    }

    fn btrfs_calls(dir: &Path) -> Vec<String> {
        std::fs::read_to_string(dir.join("btrfs-state/calls"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn btrfs_label(dir: &Path) -> String {
        std::fs::read_to_string(dir.join("btrfs-state/label"))
            .unwrap()
            .trim()
            .to_string()
    }

    /// #2885: `relish netboot --reinstall --wipe` wiped the cluster's
    /// leader. A prepared node's data volume carries its own label, which
    /// the installer's disk report shows relish, so `--wipe` alone can't
    /// wipe it.
    #[tokio::test]
    async fn a_prepared_node_labels_its_data_volume() {
        let dir = tempfile::tempdir().unwrap();
        let mut paths = paths(dir.path());
        paths.data_volume = Some(fake_btrfs(dir.path(), "reliaburger-data"));
        std::fs::create_dir_all(&paths.config_dir).unwrap();
        std::fs::write(
            paths.config_dir.join("node.toml"),
            "[node]\nname = \"wyse-2\"\n",
        )
        .unwrap();
        assert_eq!(run(&paths).await.unwrap(), Step::Done);
        assert_eq!(btrfs_label(dir.path()), NODE_DATA_LABEL);
        let root = dir.path().join("root");
        assert_eq!(
            btrfs_calls(dir.path()),
            [
                format!("filesystem label {}", root.display()),
                format!("filesystem label {} {NODE_DATA_LABEL}", root.display()),
            ]
        );
    }

    #[test]
    fn a_data_volume_labelled_already_is_not_written_again() {
        let dir = tempfile::tempdir().unwrap();
        let mut paths = paths(dir.path());
        paths.data_volume = Some(fake_btrfs(dir.path(), NODE_DATA_LABEL));
        std::fs::create_dir_all(&paths.config_dir).unwrap();
        std::fs::write(paths.config_dir.join("node.toml"), "[node]\n").unwrap();
        mark_node_disk(&paths);
        let calls = btrfs_calls(dir.path());
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert_eq!(btrfs_label(dir.path()), NODE_DATA_LABEL);
    }

    /// Until `node.toml` is written the node holds nothing a reinstall
    /// would lose, so its disk stays as the image shipped it.
    #[test]
    fn a_node_not_yet_prepared_leaves_its_data_volume_alone() {
        let dir = tempfile::tempdir().unwrap();
        let mut paths = paths(dir.path());
        paths.data_volume = Some(fake_btrfs(dir.path(), "reliaburger-data"));
        mark_node_disk(&paths);
        assert_eq!(btrfs_calls(dir.path()), Vec::<String>::new());
        assert_eq!(btrfs_label(dir.path()), "reliaburger-data");
    }

    #[test]
    fn only_a_valid_host_name_is_taken() {
        assert_eq!(host_name("wyse-2").as_deref(), Some("wyse-2"));
        assert_eq!(host_name("Wyse-2").as_deref(), Some("wyse-2"));
        for bad in ["", "-wyse", "wyse-", "wyse_2", "wyse.lab", &"a".repeat(64)] {
            assert_eq!(host_name(bad), None, "{bad:?}");
        }
    }

    #[tokio::test]
    async fn a_create_seed_becomes_a_node_ready_to_bootstrap() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        let toml = "schema = 1\ncluster = \"home\"\nnode = \"home-1\"\nrole = \"create\"\nadvertise = \"10.0.0.5\"\n";
        std::fs::create_dir_all(paths.credentials_dir.as_ref().unwrap()).unwrap();
        std::fs::write(
            paths
                .credentials_dir
                .as_ref()
                .unwrap()
                .join("reliaburger.seed"),
            tarball(&[
                ("seed.toml", toml.as_bytes()),
                ("master.key", b"ab"),
                ("security-bootstrap.json", b"{}"),
                ("identity/node.crt", b"c"),
                ("identity/bundle.committed", b""),
            ]),
        )
        .unwrap();
        assert_eq!(run(&paths).await.unwrap(), Step::Done);
        let node: crate::config::node::NodeConfig =
            toml::from_str(&std::fs::read_to_string(paths.config_dir.join("node.toml")).unwrap())
                .unwrap();
        assert_eq!(node.network.advertise_address.as_deref(), Some("10.0.0.5"));
        assert!(node.security.bootstrap_path.is_some());
        assert_eq!(
            std::fs::read(paths.config_dir.join("master.key")).unwrap(),
            b"ab"
        );
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(paths.config_dir.join("master.key"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(
            std::fs::read_to_string(&paths.hostname_file).unwrap(),
            "home-1\n"
        );
        // A second boot changes nothing.
        assert_eq!(run(&paths).await.unwrap(), Step::Done);
    }

    /// Every byte of the file behind `link` is zero, and there are `len`.
    fn assert_zeroed(link: &Path, len: usize) {
        let bytes = std::fs::read(link).unwrap();
        assert_eq!(bytes.len(), len);
        assert!(
            bytes.iter().all(|byte| *byte == 0),
            "the seed's bytes survived"
        );
    }

    #[test]
    fn a_seed_file_is_zeroed_before_it_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("seed");
        std::fs::write(&path, b"master key bytes").unwrap();
        // A hard link sees the same blocks after the name is gone.
        let link = dir.path().join("link");
        std::fs::hard_link(&path, &link).unwrap();
        zero_and_remove(&path).unwrap();
        assert!(!path.exists());
        assert_zeroed(&link, b"master key bytes".len());
    }

    /// Whether `dir` carries `FS_NOCOW_FL`, read back with `FS_IOC_GETFLAGS`.
    #[cfg(target_os = "linux")]
    fn has_nocow_flag(dir: &Path) -> bool {
        use std::os::fd::AsRawFd;
        let handle = std::fs::File::open(dir).unwrap();
        let mut flags: libc::c_int = 0;
        // SAFETY: `handle` keeps the descriptor open through the call, and
        // FS_IOC_GETFLAGS writes one int into `flags`, which outlives it.
        let result = unsafe { libc::ioctl(handle.as_raw_fd(), libc::FS_IOC_GETFLAGS, &mut flags) };
        result == 0 && flags & FS_NOCOW_FL != 0
    }

    #[test]
    fn the_claim_directory_is_private_with_copy_on_write_off_where_the_filesystem_has_it() {
        let dir = tempfile::tempdir().unwrap();
        let claim_dir = dir.path().join("lib/claim");
        let copy_on_write = make_claim_dir(&claim_dir).unwrap();
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&claim_dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        // Btrfs takes the flag; tmpfs, ext4 and APFS say they can't, and
        // the claim carries on.
        #[cfg(target_os = "linux")]
        assert_eq!(
            copy_on_write == CopyOnWrite::Off,
            has_nocow_flag(&claim_dir),
            "{copy_on_write:?}"
        );
        #[cfg(not(target_os = "linux"))]
        assert_eq!(copy_on_write, CopyOnWrite::Unsupported);
        // A second boot finds the directory and keeps the flag.
        assert_eq!(make_claim_dir(&claim_dir).unwrap(), copy_on_write);
    }

    #[test]
    fn a_claim_directory_that_cannot_be_made_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("not-a-directory");
        std::fs::write(&file, b"").unwrap();
        assert!(make_claim_dir(&file.join("claim")).is_err());
    }

    fn claimed_create_seed(paths: &Paths) -> (PathBuf, PathBuf, usize) {
        let toml = "schema = 1\ncluster = \"home\"\nnode = \"home-1\"\nrole = \"create\"\nadvertise = \"10.0.0.5\"\n";
        let tarball = tarball(&[
            ("seed.toml", toml.as_bytes()),
            ("master.key", b"ab"),
            ("security-bootstrap.json", b"{}"),
            ("identity/node.crt", b"c"),
            ("identity/bundle.committed", b""),
        ]);
        let claim_dir = paths.claim_dir.clone().unwrap();
        std::fs::create_dir_all(&claim_dir).unwrap();
        let seed = claim_dir.join("claimed.seed");
        std::fs::write(&seed, &tarball).unwrap();
        let link = claim_dir.join("observer");
        std::fs::hard_link(&seed, &link).unwrap();
        (seed, link, tarball.len())
    }

    #[tokio::test]
    async fn a_claimed_seed_is_zeroed_once_its_files_are_installed() {
        let dir = tempfile::tempdir().unwrap();
        let mut paths = paths(dir.path());
        paths.claim_dir = Some(dir.path().join("claim"));
        let (seed, link, len) = claimed_create_seed(&paths);
        assert_eq!(run(&paths).await.unwrap(), Step::Done);
        assert!(!seed.exists());
        assert_zeroed(&link, len);
    }

    #[tokio::test]
    async fn a_claimed_seed_a_power_cut_left_behind_is_zeroed_on_the_next_boot() {
        // node.toml landed but the seed's removal didn't: the next boot
        // stops at "node.toml is in place", and must still clear the seed.
        let dir = tempfile::tempdir().unwrap();
        let mut paths = paths(dir.path());
        paths.claim_dir = Some(dir.path().join("claim"));
        let (seed, link, len) = claimed_create_seed(&paths);
        std::fs::create_dir_all(&paths.config_dir).unwrap();
        std::fs::write(paths.node_toml(), "[node]\n").unwrap();
        assert_eq!(run(&paths).await.unwrap(), Step::Done);
        assert!(!seed.exists());
        assert_zeroed(&link, len);
    }

    #[tokio::test]
    async fn without_a_seed_nothing_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        assert_eq!(run(&paths).await.unwrap(), Step::NoSeed);
        assert!(!paths.config_dir.exists());
    }

    #[test]
    fn stick_names_are_this_machine_s_macs_with_dashes() {
        let dir = tempfile::tempdir().unwrap();
        for (iface, mac) in [
            ("lo", "00:00:00:00:00:00"),
            ("enp1s0", "D8:9E:F3:12:34:56"),
            ("wlan0", "aa:bb:cc:dd:ee:ff"),
        ] {
            std::fs::create_dir_all(dir.path().join(iface)).unwrap();
            std::fs::write(dir.path().join(iface).join("address"), format!("{mac}\n")).unwrap();
        }
        assert_eq!(
            stick_names(dir.path()),
            vec!["aa-bb-cc-dd-ee-ff", "d8-9e-f3-12-34-56"]
        );
    }

    #[test]
    fn spent_or_foreign_tokens_are_final_but_a_busy_member_is_not() {
        use crate::sesame::join::JoinClientError;
        assert!(is_final(&JoinClientError::Rejected(
            "400: join token has already been consumed".into()
        )));
        assert!(is_final(&JoinClientError::Rejected(
            "400: invalid join token".into()
        )));
        assert!(is_final(&JoinClientError::FingerprintMismatch {
            offered: "a".into(),
            expected: "b".into()
        }));
        assert!(!is_final(&JoinClientError::Rejected(
            "503: no council available".into()
        )));
        assert!(!is_final(&JoinClientError::Transport(
            "connection refused".into()
        )));
    }
}
