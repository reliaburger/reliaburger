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
//! 2. write the move's receipt, durably, naming the move and its epoch;
//! 3. switch: an earlier copy at the live path moves aside, labelled with
//!    the move, and the staging takes the live name;
//! 4. record the volume as provisioned, so the next deploy takes it.
//!
//! A replica whose cut can't be made live is left out of the pass's
//! assignment by the caller: it must never start on an empty volume.

use std::io::Write;
use std::path::{Path, PathBuf};

use super::copy::HeldCuts;
use crate::moves::MoveId;
use crate::moves::volume::{MovePaths, Receipt, read_receipt};

/// What a failover's receipt names in place of a manifest digest: the cut
/// it came from.
pub fn receipt_source(cut: &str) -> String {
    format!("standby-cut:{cut}")
}

/// Make cut `cut` of the app's `volumes`, held here as its standby, the
/// live volumes of failover `id` at `epoch`. `sizes` gives each volume's
/// size limit, which the live copy takes. Runs again after a crash at any
/// point and finishes the job; a volume already switched is left alone.
/// Blocking.
pub fn activate(
    volumes_dir: &Path,
    namespace: &str,
    app: &str,
    volumes: &[(String, Option<u64>)],
    cut: &str,
    id: MoveId,
    epoch: u64,
) -> Result<(), String> {
    let held = HeldCuts::new(volumes_dir);
    for (volume, size_bytes) in volumes {
        let live =
            crate::grill::volume::managed_host_path(volumes_dir, namespace, app, Path::new(volume))
                .map_err(|error| error.to_string())?;
        let paths = MovePaths::of(&live, id);
        let receipt = read_receipt(&paths.receipt)
            .map_err(|error| error.to_string())?
            .filter(|receipt| receipt.move_id == id);
        if receipt.is_none() {
            let source = held
                .path(namespace, app, volume, cut)
                .map_err(|error| error.to_string())?;
            if !source.is_dir() {
                return Err(format!(
                    "the standby's cut {cut} of {volume} isn't on this node"
                ));
            }
            stage(&source, &paths.staged, *size_bytes, volumes_dir)?;
            write_receipt(&paths, id, epoch, cut, *size_bytes)?;
        }
        if !crate::cluster::move_guard::switch_volume(&live, id)? {
            return Err(format!("{volume}'s copy from cut {cut} isn't in place"));
        }
    }
    Ok(())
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
) -> Result<(), String> {
    let receipt = Receipt {
        move_id: id,
        epoch,
        manifest_digest: receipt_source(cut),
        size_bytes,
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

    const CUT: &str = "g4-2";

    fn held_cut(root: &Path, contents: &[u8]) {
        let held = HeldCuts::new(root);
        let cut = held.path("default", "db", "/data", CUT).unwrap();
        std::fs::create_dir_all(&cut).unwrap();
        std::fs::write(cut.join("table"), contents).unwrap();
    }

    fn live(root: &Path) -> PathBuf {
        crate::grill::volume::managed_host_path(root, "default", "db", Path::new("/data")).unwrap()
    }

    fn data() -> Vec<(String, Option<u64>)> {
        vec![("/data".to_string(), None)]
    }

    /// #2114: the new home starts the app on the standby's cut, and the
    /// cut itself stays as it was, for the old home's incremental send.
    #[test]
    fn the_cut_becomes_the_live_volume_and_stays_as_the_base() {
        let root = tempfile::tempdir().unwrap();
        held_cut(root.path(), b"rows up to the cut");
        activate(root.path(), "default", "db", &data(), CUT, MoveId(9), 3).unwrap();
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
        // Recorded as provisioned: the next deploy takes it as it is.
        let mut sidecar = live.clone().into_os_string();
        sidecar.push(".volume.json");
        assert!(Path::new(&sidecar).exists());
        // Again, as the next pass runs it: nothing changes.
        activate(root.path(), "default", "db", &data(), CUT, MoveId(9), 3).unwrap();
        assert_eq!(std::fs::read(live.join("table")).unwrap(), b"new writes");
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
        activate(root.path(), "default", "db", &data(), CUT, MoveId(9), 3).unwrap();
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
        activate(root.path(), "default", "db", &data(), CUT, MoveId(9), 3).unwrap();
        assert_eq!(
            std::fs::read(live(root.path()).join("table")).unwrap(),
            b"cut"
        );
    }

    /// A crash after the receipt, before the switch: the switch finishes.
    #[test]
    fn a_receipt_without_its_switch_is_finished() {
        let root = tempfile::tempdir().unwrap();
        held_cut(root.path(), b"cut");
        let paths = MovePaths::of(&live(root.path()), MoveId(9));
        let cut = HeldCuts::new(root.path())
            .path("default", "db", "/data", CUT)
            .unwrap();
        stage(&cut, &paths.staged, None, root.path()).unwrap();
        write_receipt(&paths, MoveId(9), 3, CUT, None).unwrap();
        // The cut itself is gone (pruned): the staged copy is enough.
        std::fs::remove_dir_all(&cut).unwrap();
        activate(root.path(), "default", "db", &data(), CUT, MoveId(9), 3).unwrap();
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
        let error = activate(root.path(), "default", "db", &data(), CUT, MoveId(9), 3).unwrap_err();
        assert!(error.contains("isn't on this node"), "{error}");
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
        let receipt =
            |name: &str, parent: Option<&str>, checked: crate::standby::frame::Checked| {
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
            .write_receipt("default", "db", &receipt("g1-1", None, checked))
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
            .write_receipt("default", "db", &receipt("g1-2", Some("g1-1"), checked))
            .unwrap();
        // Writes the old home took after its last cut: the failover loses them.
        std::fs::write(live.join("wal"), b"v3, lost").unwrap();

        // The failover: g1-2 becomes node-2's live volume.
        let sized = vec![("/data".to_string(), None)];
        activate(
            &new_home.mount,
            "default",
            "db",
            &sized,
            "g1-2",
            MoveId(7),
            1,
        )
        .unwrap();
        let new_live = live_of(&new_home.mount);
        assert_eq!(std::fs::read(new_live.join("wal")).unwrap(), b"v2");
        assert_eq!(std::fs::read(new_live.join("table")).unwrap(), big);
        std::fs::write(new_live.join("wal"), b"v4 on the new home").unwrap();
        let cut = held_on_new.path("default", "db", "/data", "g1-2").unwrap();
        assert_eq!(std::fs::read(cut.join("wal")).unwrap(), b"v2");
        // Again, as the next pass runs it: nothing changes.
        activate(
            &new_home.mount,
            "default",
            "db",
            &sized,
            "g1-2",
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
            .write_receipt("default", "db", &receipt("g2-1", Some("g1-2"), checked))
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
