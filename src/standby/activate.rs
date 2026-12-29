//! The new home's side of a failover (#2114): make the standby's cut the
//! app's live volume, before anything starts.
//!
//! The cut the standby received is read-only, and it must stay as it is:
//! it's the `base` the old home is later brought up to date against. So
//! each volume's live copy is a writable Btrfs snapshot of it, which costs
//! nothing until the app writes. The steps reuse a cold move's switch
//! ([`crate::moves::volume::switch`]), so a crash at any point is finished
//! by the next pass:
//!
//! 1. snapshot the cut to the move's staging name beside the live volume
//!    (a snapshot is atomic: it's there whole or not at all);
//! 2. write the move's receipt, durably, naming the move and its epoch and
//!    the container user the home had handed the volume to;
//! 3. switch: an earlier copy at the live path moves aside, labelled with
//!    the move, and the staging takes the live name;
//! 4. record the volume as provisioned, so the next deploy takes it, as
//!    handed to that container user: the receive kept every file's owner,
//!    and the first start keeps them rather than handing the whole tree
//!    over as it does a new volume.
//!
//! A replica whose cut can't be made live is left out of the pass's
//! assignment by the caller: it must never start on an empty volume.

use std::io::Write;
use std::path::{Path, PathBuf};

use super::copy::{HeldCuts, HeldReceipt};
use super::types::StandbyCut;
use crate::moves::MoveId;
use crate::moves::volume::{MovePaths, Receipt, read_receipt};

/// What a failover's receipt names in place of a manifest digest: the cut
/// it came from.
pub fn receipt_source(cut: &str) -> String {
    format!("standby-cut:{cut}")
}

/// Make the standby's cut a failover named, `cut`, held here, the live
/// volumes of failover `id` at `epoch`. `volumes` gives each volume's size
/// limit, which the live copy takes. Returns the name of the cut it made
/// live.
///
/// The cut named is the newest whole one the council recorded, but this
/// node may no longer hold it: a standby keeps the newest cut it received,
/// which can be newer than the one recorded. Then the newest whole cut
/// here that's no older than the one named, of the same volumes (their
/// identities match), will do: it loses less. Runs again after a crash at
/// any point and finishes the job with the cut it started with; a volume
/// already switched is left alone. Blocking.
// Each argument is a separate fact of the failover's order; a struct would
// only rename them.
#[allow(clippy::too_many_arguments)]
pub fn activate(
    volumes_dir: &Path,
    namespace: &str,
    app: &str,
    volumes: &[(String, Option<u64>)],
    cut: &StandbyCut,
    home: &str,
    id: MoveId,
    epoch: u64,
) -> Result<String, String> {
    let held = HeldCuts::new(volumes_dir);
    let lives = volumes
        .iter()
        .map(|(volume, _)| {
            crate::grill::volume::managed_host_path(volumes_dir, namespace, app, Path::new(volume))
                .map_err(|error| error.to_string())
        })
        .collect::<Result<Vec<PathBuf>, String>>()?;
    // A cut an earlier run started with is the one to finish with.
    let mut started = None;
    for live in &lives {
        if let Some(receipt) = read_receipt(&MovePaths::of(live, id).receipt)
            .map_err(|error| error.to_string())?
            .filter(|receipt| receipt.move_id == id)
            && let Some(name) = receipt.manifest_digest.strip_prefix("standby-cut:")
        {
            started = Some(name.to_string());
            break;
        }
    }
    let whole = held
        .whole(namespace, app)
        .map_err(|error| error.to_string())?;
    let receipt = match &started {
        Some(name) => whole.into_iter().find(|receipt| &receipt.name == name),
        None => choose(&whole, cut, home),
    };
    // The cut may be gone once every volume was made live from it: the
    // switch below finishes from the staged copies alone.
    let Some(name) = receipt
        .as_ref()
        .map(|receipt| receipt.name.clone())
        .or(started)
    else {
        return Err(format!(
            "no whole cut of {namespace}/{app} as new as {} is on this node",
            cut.name
        ));
    };
    for ((volume, size_bytes), live) in volumes.iter().zip(&lives) {
        let paths = MovePaths::of(live, id);
        let done = read_receipt(&paths.receipt)
            .map_err(|error| error.to_string())?
            .is_some_and(|receipt| receipt.move_id == id);
        if !done {
            let source = held
                .path(namespace, app, volume, &name)
                .map_err(|error| error.to_string())?;
            if !source.is_dir() {
                return Err(format!(
                    "the standby's cut {name} of {volume} isn't on this node"
                ));
            }
            stage(&source, &paths.staged, *size_bytes, volumes_dir)?;
            let owner = receipt.as_ref().and_then(|receipt| {
                receipt
                    .volumes
                    .iter()
                    .find(|held| &held.volume == volume)
                    .and_then(|held| held.owner)
            });
            write_receipt(&paths, id, epoch, &name, *size_bytes, owner)?;
        }
        if !crate::cluster::move_guard::switch_volume(live, id)? {
            return Err(format!("{volume}'s copy from cut {name} isn't in place"));
        }
        // The new home's volume is the one the standby copied: its cuts go
        // on naming it.
        if let Some(identity) = receipt.as_ref().and_then(|receipt| {
            receipt
                .volumes
                .iter()
                .find(|held| &held.volume == volume)
                .map(|held| held.identity.clone())
        }) {
            crate::grill::volume::adopt_identity(live, &identity)
                .map_err(|error| error.to_string())?;
        }
    }
    Ok(name)
}

/// The whole cut to activate for `named`: itself, if it's here; otherwise
/// the newest here that's no older, taken on the same home at the same
/// epoch, and copies the same volumes.
fn choose(whole: &[HeldReceipt], named: &StandbyCut, home: &str) -> Option<HeldReceipt> {
    if let Some(receipt) = whole.iter().find(|receipt| receipt.name == named.name) {
        return Some(receipt.clone());
    }
    let floor = super::copy::parse_cut_name(&named.name)?;
    whole
        .iter()
        .filter(|receipt| super::copy::parse_cut_name(&receipt.name).is_some_and(|at| at >= floor))
        .filter(|receipt| receipt.epoch == named.epoch && receipt.home == home)
        .filter(|receipt| {
            receipt.volumes.iter().all(|volume| {
                named
                    .volume_ids
                    .get(&volume.volume)
                    .is_none_or(|identity| identity == &volume.identity)
            })
        })
        .max_by_key(|receipt| super::copy::parse_cut_name(&receipt.name))
        .cloned()
}

/// Put a writable copy of the cut at `staged`, replacing whatever an
/// interrupted run left there.
fn stage(
    source: &Path,
    staged: &Path,
    size_bytes: Option<u64>,
    volumes_dir: &Path,
) -> Result<(), String> {
    if staged.exists() {
        crate::grill::volume::discard_move_staging(staged).map_err(|error| error.to_string())?;
    }
    if let Some(parent) = staged.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    if is_subvolume(source) {
        crate::grill::btrfs::run_btrfs(&crate::grill::snapshot::snapshot_create_args(
            source, staged, false,
        ))?;
        if let Some(bytes) = size_bytes {
            crate::grill::btrfs::run_btrfs(&crate::grill::btrfs::quota_enable_args(volumes_dir))?;
            crate::grill::btrfs::run_btrfs(&crate::grill::btrfs::qgroup_limit_args(bytes, staged))?;
        }
    } else {
        // A plain directory a test stands in for a received subvolume, as
        // the copy's own tests do: a real cut is always a subvolume.
        copy_tree(source, staged).map_err(|error| error.to_string())?;
    }
    sync_dir(staged.parent().unwrap_or(Path::new(".")))
}

fn write_receipt(
    paths: &MovePaths,
    id: MoveId,
    epoch: u64,
    cut: &str,
    size_bytes: Option<u64>,
    owner: Option<crate::grill::volume::VolumeOwner>,
) -> Result<(), String> {
    let receipt = Receipt {
        move_id: id,
        epoch,
        manifest_digest: receipt_source(cut),
        size_bytes,
        owner,
    };
    let bytes = serde_json::to_vec(&receipt).map_err(|error| error.to_string())?;
    let parent = paths.receipt.parent().unwrap_or(Path::new("."));
    let mut temporary =
        tempfile::NamedTempFile::new_in(parent).map_err(|error| error.to_string())?;
    temporary
        .write_all(&bytes)
        .and_then(|()| temporary.as_file().sync_all())
        .map_err(|error| error.to_string())?;
    temporary
        .persist(&paths.receipt)
        .map_err(|error| error.error.to_string())?;
    sync_dir(parent)
}

fn sync_dir(path: &Path) -> Result<(), String> {
    std::fs::File::open(path)
        .and_then(|dir| dir.sync_all())
        .map_err(|error| format!("sync {}: {error}", path.display()))
}

/// Whether `path` is a Btrfs subvolume: its inode is 256.
fn is_subvolume(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    crate::grill::btrfs::is_btrfs(path)
        && std::fs::metadata(path).is_ok_and(|meta| meta.ino() == 256)
}

/// Copy a directory tree, files, directories and links, keeping modes.
fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir(to)?;
    std::fs::set_permissions(to, std::fs::metadata(from)?.permissions())?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let target: PathBuf = to.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else if kind.is_symlink() {
            std::os::unix::fs::symlink(std::fs::read_link(entry.path())?, &target)?;
        } else {
            std::fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::standby::copy::{RECEIPT_SCHEMA, ReceivedVolume};

    const CUT: &str = "g4-2";

    /// The cut the council recorded: `name`, of the volume `/data` whose
    /// identity is `vol-a`.
    fn named(name: &str) -> StandbyCut {
        let (_, sequence) = crate::standby::copy::parse_cut_name(name).unwrap();
        StandbyCut {
            name: name.to_string(),
            sequence,
            taken_at_unix_ms: 1_000,
            recorded_at_unix_ms: 1_000,
            epoch: 3,
            bytes: 1,
            volume_ids: [("/data".to_string(), "vol-a".to_string())].into(),
        }
    }

    /// A whole cut `name` here, as the standby received it.
    fn held(root: &Path, name: &str, identity: &str, contents: &[u8]) {
        held_owned(root, name, identity, contents, None);
    }

    /// [`held`], of a volume the home had last handed to `owner`.
    fn held_owned(
        root: &Path,
        name: &str,
        identity: &str,
        contents: &[u8],
        owner: Option<crate::grill::volume::VolumeOwner>,
    ) {
        let cuts = HeldCuts::new(root);
        let cut = cuts.path("default", "db", "/data", name).unwrap();
        std::fs::create_dir_all(&cut).unwrap();
        std::fs::write(cut.join("table"), contents).unwrap();
        let (generation, sequence) = crate::standby::copy::parse_cut_name(name).unwrap();
        cuts.write_receipt(
            "default",
            "db",
            &HeldReceipt {
                schema: RECEIPT_SCHEMA,
                name: name.to_string(),
                generation,
                sequence,
                taken_at_unix_ms: sequence * 1000,
                epoch: 3,
                home: "home".into(),
                volumes: vec![ReceivedVolume {
                    volume: "/data".into(),
                    sha256: String::new(),
                    bytes: 1,
                    parent: None,
                    identity: identity.to_string(),
                    owner,
                }],
            },
        )
        .unwrap();
    }

    fn held_cut(root: &Path, contents: &[u8]) {
        held(root, CUT, "vol-a", contents);
    }

    fn live(root: &Path) -> PathBuf {
        crate::grill::volume::managed_host_path(root, "default", "db", Path::new("/data")).unwrap()
    }

    fn data() -> Vec<(String, Option<u64>)> {
        vec![("/data".to_string(), None)]
    }

    fn run(root: &Path) -> Result<String, String> {
        activate(
            root,
            "default",
            "db",
            &data(),
            &named(CUT),
            "home",
            MoveId(9),
            3,
        )
    }

    /// #2114: the new home starts the app on the standby's cut, and the
    /// cut itself stays as it was, for the old home's incremental send. The
    /// live volume keeps the identity of the volume the standby copied.
    #[test]
    fn the_cut_becomes_the_live_volume_and_stays_as_the_base() {
        let root = tempfile::tempdir().unwrap();
        held_cut(root.path(), b"rows up to the cut");
        assert_eq!(run(root.path()).unwrap(), CUT);
        let live = live(root.path());
        assert_eq!(
            std::fs::read(live.join("table")).unwrap(),
            b"rows up to the cut"
        );
        std::fs::write(live.join("table"), b"new writes").unwrap();
        let cut = HeldCuts::new(root.path())
            .path("default", "db", "/data", CUT)
            .unwrap();
        assert_eq!(
            std::fs::read(cut.join("table")).unwrap(),
            b"rows up to the cut"
        );
        // Recorded as provisioned, as the same volume: the next deploy
        // takes it as it is, and the next cut names the volume the council
        // knows.
        assert_eq!(
            crate::grill::volume::VolumeManager::new(root.path())
                .identity_of(&live)
                .unwrap(),
            "vol-a"
        );
        // Again, as the next pass runs it: nothing changes.
        assert_eq!(run(root.path()).unwrap(), CUT);
        assert_eq!(std::fs::read(live.join("table")).unwrap(), b"new writes");
    }

    /// #2114: the live volume's record names the container user the home
    /// had handed it to, so its first start here keeps the files' owners
    /// (a Btrfs receive kept them) instead of handing the whole tree over.
    /// A volume the home never handed over is recorded with nobody, and its
    /// first start hands it over.
    #[test]
    fn the_live_volume_records_the_container_user_the_home_handed_it_to() {
        let owner = crate::grill::volume::VolumeOwner {
            uid: 2_000_000_999,
            gid: 2_000_000_999,
        };
        for recorded in [Some(owner), None] {
            let root = tempfile::tempdir().unwrap();
            held_owned(root.path(), CUT, "vol-a", b"rows", recorded);
            run(root.path()).unwrap();
            let live = live(root.path());
            let manager = crate::grill::volume::VolumeManager::new(root.path());
            assert_eq!(manager.owner_of(&live).unwrap(), recorded);
            let receipt = read_receipt(&MovePaths::of(&live, MoveId(9)).receipt)
                .unwrap()
                .unwrap();
            assert_eq!(receipt.owner, recorded);
        }
    }

    /// The cut the council recorded was pruned here, a newer one of the
    /// same volume kept: that one is activated, and it's the one reported.
    /// One of another volume, or an older one, never is.
    #[test]
    fn a_pruned_cut_gives_way_to_a_newer_one_of_the_same_volume() {
        let root = tempfile::tempdir().unwrap();
        held(root.path(), "g4-1", "vol-a", b"older");
        held(root.path(), "g5-1", "vol-a", b"newer, same volume");
        assert_eq!(run(root.path()).unwrap(), "g5-1");
        assert_eq!(
            std::fs::read(live(root.path()).join("table")).unwrap(),
            b"newer, same volume"
        );

        // One of another epoch or another home is another volume too.
        let elsewhere = tempfile::tempdir().unwrap();
        held(elsewhere.path(), "g5-1", "vol-a", b"newer, same volume");
        let mut receipt = HeldCuts::new(elsewhere.path())
            .whole("default", "db")
            .unwrap()
            .remove(0);
        receipt.home = "another".into();
        HeldCuts::new(elsewhere.path())
            .write_receipt("default", "db", &receipt)
            .unwrap();
        assert!(run(elsewhere.path()).is_err());
        receipt.home = "home".into();
        receipt.epoch = 4;
        HeldCuts::new(elsewhere.path())
            .write_receipt("default", "db", &receipt)
            .unwrap();
        assert!(run(elsewhere.path()).is_err());

        let other = tempfile::tempdir().unwrap();
        held(other.path(), "g4-1", "vol-a", b"older");
        held(other.path(), "g5-1", "vol-b", b"another volume");
        let error = run(other.path()).unwrap_err();
        assert!(error.contains("as new as g4-2"), "{error}");
        assert!(!live(other.path()).exists());
    }

    /// An older copy at the live path (this node ran the app once) moves
    /// aside, labelled with the failover, rather than being written over.
    #[test]
    fn an_older_copy_at_the_live_path_moves_aside() {
        let root = tempfile::tempdir().unwrap();
        held_cut(root.path(), b"cut");
        let live = live(root.path());
        std::fs::create_dir_all(&live).unwrap();
        std::fs::write(live.join("table"), b"long ago").unwrap();
        run(root.path()).unwrap();
        assert_eq!(std::fs::read(live.join("table")).unwrap(), b"cut");
        let displaced = MovePaths::of(&live, MoveId(9)).displaced;
        assert_eq!(std::fs::read(displaced.join("table")).unwrap(), b"long ago");
    }

    /// A crash after the copy was staged, before its receipt: the staging
    /// is no copy, and the next run makes it again from the cut.
    #[test]
    fn a_staging_without_its_receipt_is_made_again() {
        let root = tempfile::tempdir().unwrap();
        held_cut(root.path(), b"cut");
        let paths = MovePaths::of(&live(root.path()), MoveId(9));
        std::fs::create_dir_all(&paths.staged).unwrap();
        std::fs::write(paths.staged.join("table"), b"half").unwrap();
        run(root.path()).unwrap();
        assert_eq!(
            std::fs::read(live(root.path()).join("table")).unwrap(),
            b"cut"
        );
    }

    /// A crash after the receipt, before the switch: the switch finishes,
    /// with the cut it started from, even once that cut is gone.
    #[test]
    fn a_receipt_without_its_switch_is_finished() {
        let root = tempfile::tempdir().unwrap();
        held_cut(root.path(), b"cut");
        let paths = MovePaths::of(&live(root.path()), MoveId(9));
        let cut = HeldCuts::new(root.path())
            .path("default", "db", "/data", CUT)
            .unwrap();
        stage(&cut, &paths.staged, None, root.path()).unwrap();
        write_receipt(&paths, MoveId(9), 3, CUT, None, None).unwrap();
        std::fs::remove_dir_all(&cut).unwrap();
        assert_eq!(run(root.path()).unwrap(), CUT);
        assert_eq!(
            std::fs::read(live(root.path()).join("table")).unwrap(),
            b"cut"
        );
    }

    /// No cut here: nothing is made, and the caller keeps the replica from
    /// starting on an empty volume.
    #[test]
    fn without_the_cut_nothing_is_made() {
        let root = tempfile::tempdir().unwrap();
        let error = run(root.path()).unwrap_err();
        assert!(error.contains("no whole cut"), "{error}");
        assert!(!live(root.path()).exists());
    }

    /// #2114 on real Btrfs, end to end between two filesystems: node-3 (the
    /// home) seeds node-2 and sends it an increment; the failover makes
    /// node-2's received cut its live volume, which takes writes while the
    /// cut stays as it was; and node-2, the new home, brings node-3 back up
    /// to date as its standby with an incremental send against that cut,
    /// which node-3 receives against the cut it took itself.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires Linux root, Btrfs tools, and RELIABURGER_BTRFS_TESTS=1; run with make test-linux"]
    fn btrfs_failover_activates_the_received_cut_and_sends_back_against_it() {
        use crate::standby::copy::tests::BtrfsMount;
        use crate::standby::copy::{HeldReceipt, HomeCuts, RECEIPT_SCHEMA, ReceivedVolume};

        let send = |args: &[String]| -> Vec<u8> {
            let output = std::process::Command::new("btrfs")
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "btrfs {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            crate::standby::frame::frame_all(&output.stdout[..]).unwrap()
        };
        let receipt = |name: &str,
                       parent: Option<&str>,
                       checked: crate::standby::frame::Checked,
                       identity: &str| {
            let (generation, sequence) = crate::standby::copy::parse_cut_name(name).unwrap();
            HeldReceipt {
                schema: RECEIPT_SCHEMA,
                name: name.to_string(),
                generation,
                sequence,
                taken_at_unix_ms: sequence * 1000,
                epoch: 0,
                home: "home".into(),
                volumes: vec![ReceivedVolume {
                    volume: "/data".into(),
                    sha256: hex::encode(checked.digest),
                    bytes: checked.bytes,
                    parent: parent.map(str::to_string),
                    identity: identity.to_string(),
                    owner: None,
                }],
            }
        };
        let old_home = BtrfsMount::new();
        let new_home = BtrfsMount::new();
        let volumes = vec!["/data".to_string()];
        let live = crate::grill::volume::VolumeManager::new(&old_home.mount)
            .create_managed_volume("default", "db", Path::new("/data"), None)
            .unwrap();
        let big = vec![3u8; 4 << 20];
        std::fs::write(live.join("table"), &big).unwrap();
        std::fs::write(live.join("wal"), b"v1").unwrap();
        let identity = crate::grill::volume::VolumeManager::new(&old_home.mount)
            .identity_of(&live)
            .unwrap();
        let old_cuts = HomeCuts::new(&old_home.mount);
        let held_on_new = HeldCuts::new(&new_home.mount);
        old_cuts.take("default", "db", &volumes, "g1-1").unwrap();
        let seed = send(
            &old_cuts
                .send_args("default", "db", "/data", "g1-1", None)
                .unwrap(),
        );
        let checked = held_on_new
            .receive("default", "db", "/data", "g1-1", &seed[..])
            .unwrap();
        held_on_new
            .write_receipt("default", "db", &receipt("g1-1", None, checked, &identity))
            .unwrap();
        std::fs::write(live.join("wal"), b"v2").unwrap();
        old_cuts.take("default", "db", &volumes, "g1-2").unwrap();
        let increment = send(
            &old_cuts
                .send_args("default", "db", "/data", "g1-2", Some("g1-1"))
                .unwrap(),
        );
        let checked = held_on_new
            .receive("default", "db", "/data", "g1-2", &increment[..])
            .unwrap();
        held_on_new
            .write_receipt(
                "default",
                "db",
                &receipt("g1-2", Some("g1-1"), checked, &identity),
            )
            .unwrap();
        // Writes the old home took after its last cut: the failover loses them.
        std::fs::write(live.join("wal"), b"v3, lost").unwrap();

        // The failover: g1-2 becomes node-2's live volume, the same volume.
        let recorded = StandbyCut {
            name: "g1-2".into(),
            sequence: 2,
            taken_at_unix_ms: 2_000,
            recorded_at_unix_ms: 2_000,
            epoch: 0,
            bytes: 1,
            volume_ids: [("/data".to_string(), identity.clone())].into(),
        };
        let sized = vec![("/data".to_string(), None)];
        activate(
            &new_home.mount,
            "default",
            "db",
            &sized,
            &recorded,
            "home",
            MoveId(7),
            1,
        )
        .unwrap();
        let new_live = live_of(&new_home.mount);
        assert_eq!(std::fs::read(new_live.join("wal")).unwrap(), b"v2");
        assert_eq!(std::fs::read(new_live.join("table")).unwrap(), big);
        assert_eq!(
            crate::grill::volume::VolumeManager::new(&new_home.mount)
                .identity_of(&new_live)
                .unwrap(),
            identity
        );
        std::fs::write(new_live.join("wal"), b"v4 on the new home").unwrap();
        let cut = held_on_new.path("default", "db", "/data", "g1-2").unwrap();
        assert_eq!(std::fs::read(cut.join("wal")).unwrap(), b"v2");
        // Again, as the next pass runs it: nothing changes.
        activate(
            &new_home.mount,
            "default",
            "db",
            &sized,
            &recorded,
            "home",
            MoveId(7),
            1,
        )
        .unwrap();
        assert_eq!(
            std::fs::read(new_live.join("wal")).unwrap(),
            b"v4 on the new home"
        );

        // node-2 is the home of generation 2 now; node-3 its standby, with
        // g1-2 the base both hold.
        let new_cuts = HomeCuts::new(&new_home.mount);
        new_cuts.take("default", "db", &volumes, "g2-1").unwrap();
        let back = send(
            &new_cuts
                .send_args_against("default", "db", "/data", "g2-1", &cut)
                .unwrap(),
        );
        assert!(
            back.len() * 10 < seed.len(),
            "the send back of {} bytes against the base, a seed of {}",
            back.len(),
            seed.len()
        );
        let held_on_old = HeldCuts::new(&old_home.mount);
        let checked = held_on_old
            .receive("default", "db", "/data", "g2-1", &back[..])
            .unwrap();
        held_on_old
            .write_receipt(
                "default",
                "db",
                &receipt("g2-1", Some("g1-2"), checked, &identity),
            )
            .unwrap();
        let copy = held_on_old.path("default", "db", "/data", "g2-1").unwrap();
        assert_eq!(
            std::fs::read(copy.join("wal")).unwrap(),
            b"v4 on the new home"
        );
        assert_eq!(std::fs::read(copy.join("table")).unwrap(), big);
    }

    #[cfg(target_os = "linux")]
    fn live_of(root: &Path) -> PathBuf {
        live(root)
    }
}
