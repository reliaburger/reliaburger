use std::os::unix::fs::PermissionsExt;

use super::*;

/// A host in a temporary directory: `bpf` stands in for bpffs, `run` for
/// the record directory, `data` for a Bun's data directory.
struct Host {
    root: tempfile::TempDir,
}

impl Host {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("bpf")).unwrap();
        Self { root }
    }

    fn records(&self) -> PathBuf {
        self.root.path().join("run/kernel-owners")
    }

    fn record(&self, name: &str) -> PathBuf {
        self.records().join(name)
    }

    fn pins(&self, name: &str) -> PathBuf {
        self.root.path().join("bpf").join(name)
    }

    fn state(&self) -> PathBuf {
        self.root.path().join("data/kernel-policy")
    }

    fn data(&self) -> PathBuf {
        self.root.path().join("data")
    }

    fn claim(&self, pins: &Path) -> io::Result<OwnerRecord> {
        std::fs::create_dir_all(self.state()).unwrap();
        claim_record_within(
            &self.records(),
            pins,
            &self.state(),
            Duration::from_millis(50),
        )
    }

    /// Pins and a manifest as a stopped Bun leaves them, its record claimed
    /// and then released.
    fn stopped_owner(&self, name: &str) -> PathBuf {
        let pins = self.pins(name);
        std::fs::create_dir(&pins).unwrap();
        for pin in ["backend_map", "onion_connect_link"] {
            std::fs::write(pins.join(pin), "pin").unwrap();
        }
        std::fs::create_dir_all(self.state()).unwrap();
        self.write_manifest(&pins);
        drop(self.claim(&pins).unwrap());
        pins
    }

    fn write_manifest(&self, pins: &Path) {
        std::fs::write(
            self.state().join("owner.json"),
            serde_json::json!({
                "version": MAPS_VERSION,
                "pin_directory": pins,
                "cgroup_path": "/sys/fs/cgroup/private",
                "phase": "Active",
            })
            .to_string(),
        )
        .unwrap();
    }

    fn read_record(&self, name: &str) -> Record {
        serde_json::from_slice(&std::fs::read(self.record(name)).unwrap()).unwrap()
    }

    /// Rewrite a record in place, keeping its file, mode and lock.
    fn edit_record(&self, name: &str, edit: impl FnOnce(&mut Record)) {
        let mut record = self.read_record(name);
        edit(&mut record);
        std::fs::write(self.record(name), serde_json::to_vec(&record).unwrap()).unwrap();
    }
}

#[test]
fn pin_directory_is_named_by_the_hash_of_the_data_directory() {
    let pins = pin_directory_for(Path::new("/var/lib/reliaburger"));
    let name = pins.file_name().unwrap().to_str().unwrap();
    assert_eq!(pins.parent().unwrap(), Path::new("/sys/fs/bpf"));
    let hash = name.strip_prefix("reliaburger-").unwrap();
    assert_eq!(hash.len(), 64);
    assert!(hash.chars().all(|c| c.is_ascii_hexdigit()));
    assert_ne!(pins, pin_directory_for(Path::new("/var/lib/other")));
}

#[test]
fn a_claimed_record_names_its_pins_state_directory_and_devices() {
    let host = Host::new();
    let pins = host.pins("reliaburger-a");
    let _record = host.claim(&pins).unwrap();
    let device = std::fs::metadata(host.state()).unwrap().dev();
    assert_eq!(
        host.read_record("reliaburger-a"),
        Record {
            version: RECORD_VERSION,
            pin_directory: pins,
            state_directory: host.state(),
            devices: [device; 3],
            mounts: mounts_of(&host.state()).unwrap(),
        }
    );
    let mode = std::fs::metadata(host.records()).unwrap().mode() & 0o777;
    assert_eq!(mode, 0o700);
}

#[test]
fn a_second_claim_is_refused_while_the_first_holds_the_record() {
    let host = Host::new();
    let pins = host.pins("reliaburger-a");
    let _first = host.claim(&pins).unwrap();
    let error = host.claim(&pins).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
}

/// A cleanup holds a record only for a moment: a Bun starting then waits
/// for it instead of failing its start.
#[test]
fn a_claim_waits_for_a_record_held_briefly() {
    let host = Host::new();
    let pins = host.pins("reliaburger-a");
    let held = host.claim(&pins).unwrap();
    let releaser = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        drop(held);
    });
    std::fs::create_dir_all(host.state()).unwrap();
    claim_record_within(
        &host.records(),
        &pins,
        &host.state(),
        Duration::from_secs(5),
    )
    .unwrap();
    releaser.join().unwrap();
}

#[test]
fn a_held_record_is_live() {
    let host = Host::new();
    let pins = host.stopped_owner("reliaburger-a");
    let _held = host.claim(&pins).unwrap();
    assert_eq!(classify(&host.records(), &pins).unwrap(), PinOwner::Live);
}

#[test]
fn a_released_record_whose_data_still_claims_the_pins_is_stopped() {
    let host = Host::new();
    let pins = host.stopped_owner("reliaburger-a");
    assert_eq!(
        classify(&host.records(), &pins).unwrap(),
        PinOwner::Stopped {
            data_directory: host.data()
        }
    );
}

#[test]
fn deleting_the_data_directory_orphans_the_pins() {
    let host = Host::new();
    let pins = host.stopped_owner("reliaburger-a");
    std::fs::remove_dir_all(host.data()).unwrap();
    assert_eq!(
        classify(&host.records(), &pins).unwrap(),
        PinOwner::Orphaned {
            data_directory: host.data(),
            reason: OrphanReason::DataDirectoryGone,
        }
    );
}

#[test]
fn deleting_only_the_state_directory_orphans_the_pins() {
    let host = Host::new();
    let pins = host.stopped_owner("reliaburger-a");
    std::fs::remove_dir_all(host.state()).unwrap();
    assert!(matches!(
        classify(&host.records(), &pins).unwrap(),
        PinOwner::Orphaned {
            reason: OrphanReason::DataDirectoryGone,
            ..
        }
    ));
}

/// A data directory that was its own filesystem and can't be seen now may
/// just be unmounted: that's no proof it was deleted.
#[test]
fn a_missing_data_directory_that_was_a_mount_point_is_unverifiable() {
    let host = Host::new();
    let pins = host.stopped_owner("reliaburger-a");
    host.edit_record("reliaburger-a", |record| {
        record.devices[1] += 1;
        record.devices[2] += 1;
    });
    std::fs::remove_dir_all(host.data()).unwrap();
    assert_eq!(
        remove_orphan(&host.records(), &pins).unwrap(),
        PinOwner::Unverifiable {
            data_directory: host.data()
        }
    );
    assert!(pins.join("onion_connect_link").exists());
}

/// The empty mount point left behind by an unmounted data volume is on the
/// parent's filesystem, not the one the claim saw.
#[test]
fn an_empty_mount_point_where_the_data_was_is_unverifiable() {
    let host = Host::new();
    let pins = host.stopped_owner("reliaburger-a");
    host.edit_record("reliaburger-a", |record| {
        record.devices[1] += 1;
        record.devices[2] += 1;
    });
    std::fs::remove_dir_all(host.state()).unwrap();
    assert!(matches!(
        classify(&host.records(), &pins).unwrap(),
        PinOwner::Unverifiable { .. }
    ));
}

#[test]
fn a_parent_on_another_device_than_recorded_is_unverifiable() {
    let host = Host::new();
    let pins = host.stopped_owner("reliaburger-a");
    host.edit_record("reliaburger-a", |record| record.devices = [7, 7, 7]);
    std::fs::remove_dir_all(host.data()).unwrap();
    assert!(matches!(
        classify(&host.records(), &pins).unwrap(),
        PinOwner::Unverifiable { .. }
    ));
}

#[test]
fn a_state_directory_on_another_device_than_recorded_is_unverifiable() {
    let host = Host::new();
    let pins = host.stopped_owner("reliaburger-a");
    std::fs::remove_file(host.state().join("owner.json")).unwrap();
    host.edit_record("reliaburger-a", |record| record.devices[2] += 1);
    assert!(matches!(
        classify(&host.records(), &pins).unwrap(),
        PinOwner::Unverifiable { .. }
    ));
}

#[test]
fn deletion_is_proven_only_on_the_recorded_device_below_no_mount_point() {
    // Nothing was a mount point, and the parent is where it was.
    assert!(provably_deleted([1, 1, 1], 0, 1));
    assert!(provably_deleted([1, 1, 1], 1, 1));
    // The parent is now on another filesystem.
    assert!(!provably_deleted([1, 1, 1], 0, 2));
    // The data directory was a mount point.
    assert!(!provably_deleted([1, 2, 2], 0, 1));
    assert!(!provably_deleted([1, 2, 2], 1, 1));
    // Only the state directory was: its own deletion can't be proven.
    assert!(!provably_deleted([1, 1, 2], 1, 1));
    // The data directory was a mount point and is still mounted.
    assert!(provably_deleted([1, 2, 2], 1, 2));
}

fn record_with(devices: [u64; 3], mounts: Option<[u64; 3]>) -> Record {
    Record {
        version: RECORD_VERSION,
        pin_directory: PathBuf::from("/sys/fs/bpf/reliaburger-a"),
        state_directory: PathBuf::from("/var/lib/reliaburger/data/kernel-policy"),
        devices,
        mounts,
    }
}

/// A data directory bind-mounted from the same filesystem has its source's
/// device, so only its mount ID shows it was a mount point (#3055).
#[test]
fn a_same_filesystem_bind_mount_proves_nothing_once_unmounted() {
    // Devices alone say "deleted"; the mounts show data was its own mount.
    let bind = record_with([1, 1, 1], Some([10, 11, 11]));
    assert!(!deletion_proven(&bind, 0, 1, Some(10)));
    assert!(
        !deletion_proven(&bind, 1, 1, Some(10)),
        "the empty mount point"
    );
    // No mount point anywhere: a plain `rm -r`.
    let plain = record_with([1, 1, 1], Some([10, 10, 10]));
    assert!(deletion_proven(&plain, 0, 1, Some(10)));
    assert!(deletion_proven(&plain, 1, 1, Some(10)));
    // The parent is on another mount than it was.
    assert!(!deletion_proven(&plain, 0, 1, Some(12)));
    // Mount IDs were recorded but can't be read now: no proof.
    assert!(!deletion_proven(&plain, 0, 1, None));
    // A kernel that never reported them: devices decide, as before.
    let unknown = record_with([1, 1, 1], None);
    assert!(deletion_proven(&unknown, 0, 1, None));
    assert!(!deletion_proven(&record_with([1, 2, 2], None), 0, 1, None));
}

/// The same thing through the files: a record whose mounts say the data
/// directory was a mount point keeps the pins once it's gone.
#[test]
fn a_missing_data_directory_recorded_as_its_own_mount_is_unverifiable() {
    let host = Host::new();
    let pins = host.stopped_owner("reliaburger-a");
    host.edit_record("reliaburger-a", |record| {
        record.mounts = Some([10, 11, 11]);
    });
    std::fs::remove_dir_all(host.data()).unwrap();
    assert!(matches!(
        remove_orphan(&host.records(), &pins).unwrap(),
        PinOwner::Unverifiable { .. }
    ));
    assert!(pins.join("onion_connect_link").exists());
}

#[cfg(target_os = "linux")]
#[test]
fn mount_ids_tell_mounts_apart() {
    let root = mount_id(Path::new("/")).expect("Linux 5.8+ reports mount IDs");
    let proc = mount_id(Path::new("/proc")).expect("/proc is mounted");
    assert_ne!(root, proc);
    assert_eq!(mount_id(Path::new("/proc/self")), Some(proc));
    assert_eq!(mount_id(Path::new("/no/such/path")), None);
}

#[test]
fn a_missing_manifest_orphans_the_pins() {
    let host = Host::new();
    let pins = host.stopped_owner("reliaburger-a");
    std::fs::remove_file(host.state().join("owner.json")).unwrap();
    assert!(matches!(
        classify(&host.records(), &pins).unwrap(),
        PinOwner::Orphaned {
            reason: OrphanReason::ManifestMissing,
            ..
        }
    ));
}

#[test]
fn a_manifest_naming_other_pins_orphans_these() {
    let host = Host::new();
    let pins = host.stopped_owner("reliaburger-a");
    host.write_manifest(&host.pins("reliaburger-b"));
    assert!(matches!(
        classify(&host.records(), &pins).unwrap(),
        PinOwner::Orphaned {
            reason: OrphanReason::ManifestNamesAnotherPinDirectory,
            ..
        }
    ));
}

#[test]
fn an_unparsable_manifest_is_unreadable_and_kept() {
    let host = Host::new();
    let pins = host.stopped_owner("reliaburger-a");
    std::fs::write(host.state().join("owner.json"), "not json").unwrap();
    assert!(classify(&host.records(), &pins).is_err());
    assert!(matches!(
        survey_directories(&host.records(), vec![pins.clone()])[0].1,
        PinOwner::Unreadable { .. }
    ));
    assert!(pins.join("onion_connect_link").exists());
}

/// A symlinked or FIFO manifest is never followed or waited on.
#[test]
fn a_manifest_that_isnt_a_regular_file_is_unreadable_and_kept() {
    let host = Host::new();
    let pins = host.stopped_owner("reliaburger-a");
    let manifest = host.state().join("owner.json");
    std::fs::rename(&manifest, host.root.path().join("elsewhere.json")).unwrap();
    std::os::unix::fs::symlink(host.root.path().join("elsewhere.json"), &manifest).unwrap();
    assert!(remove_orphan(&host.records(), &pins).is_err());
    std::fs::remove_file(&manifest).unwrap();
    nix::unistd::mkfifo(&manifest, nix::sys::stat::Mode::from_bits_truncate(0o600)).unwrap();
    assert!(classify(&host.records(), &pins).is_err());
    assert!(pins.join("onion_connect_link").exists());
}

#[test]
fn pins_with_no_record_or_a_bad_one_are_unrecorded() {
    let host = Host::new();
    let pins = host.pins("reliaburger-a");
    std::fs::create_dir(&pins).unwrap();
    assert_eq!(
        classify(&host.records(), &pins).unwrap(),
        PinOwner::Unrecorded
    );
    drop(host.claim(&host.pins("reliaburger-b")).unwrap());
    std::fs::write(host.record("reliaburger-a"), "garbage").unwrap();
    std::fs::set_permissions(
        host.record("reliaburger-a"),
        std::fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    assert_eq!(
        classify(&host.records(), &pins).unwrap(),
        PinOwner::Unrecorded
    );
    // A record that names some other pin directory isn't this one's.
    std::fs::rename(host.record("reliaburger-b"), host.record("reliaburger-a")).unwrap();
    assert_eq!(
        classify(&host.records(), &pins).unwrap(),
        PinOwner::Unrecorded
    );
}

#[test]
fn a_symlinked_record_is_refused_and_unrecorded() {
    let host = Host::new();
    let pins = host.stopped_owner("reliaburger-a");
    std::fs::remove_dir_all(host.data()).unwrap();
    let elsewhere = host.root.path().join("planted");
    std::fs::rename(host.record("reliaburger-a"), &elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, host.record("reliaburger-a")).unwrap();
    assert_eq!(
        remove_orphan(&host.records(), &pins).unwrap(),
        PinOwner::Unrecorded
    );
    assert!(pins.join("onion_connect_link").exists());
    assert!(host.claim(&pins).is_err());
}

#[test]
fn a_hard_linked_record_is_refused_and_unrecorded() {
    let host = Host::new();
    let pins = host.stopped_owner("reliaburger-a");
    std::fs::hard_link(
        host.record("reliaburger-a"),
        host.root.path().join("another-name"),
    )
    .unwrap();
    assert_eq!(
        classify(&host.records(), &pins).unwrap(),
        PinOwner::Unrecorded
    );
    let error = host.claim(&pins).unwrap_err().to_string();
    assert!(
        error.contains(&host.record("reliaburger-a").display().to_string()),
        "{error}"
    );
    // The other name's contents were never truncated.
    assert!(
        !std::fs::read(host.root.path().join("another-name"))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn a_record_others_could_write_is_unrecorded() {
    let host = Host::new();
    let pins = host.stopped_owner("reliaburger-a");
    std::fs::remove_dir_all(host.data()).unwrap();
    std::fs::set_permissions(
        host.record("reliaburger-a"),
        std::fs::Permissions::from_mode(0o666),
    )
    .unwrap();
    assert_eq!(
        remove_orphan(&host.records(), &pins).unwrap(),
        PinOwner::Unrecorded
    );
    assert!(pins.exists());
}

#[test]
fn a_record_directory_others_could_write_refuses_claims_and_records() {
    let host = Host::new();
    let pins = host.stopped_owner("reliaburger-a");
    std::fs::set_permissions(host.records(), std::fs::Permissions::from_mode(0o777)).unwrap();
    assert!(host.claim(&pins).is_err());
    assert_eq!(
        classify(&host.records(), &pins).unwrap(),
        PinOwner::Unrecorded
    );
}

#[test]
fn a_symlinked_record_directory_refuses_claims_and_records() {
    let host = Host::new();
    let real = host.root.path().join("real-records");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&real)
        .unwrap();
    std::fs::create_dir_all(host.root.path().join("run")).unwrap();
    std::os::unix::fs::symlink(&real, host.records()).unwrap();
    let pins = host.pins("reliaburger-a");
    assert!(host.claim(&pins).is_err());
    assert_eq!(
        classify(&host.records(), &pins).unwrap(),
        PinOwner::Unrecorded
    );
}

/// A record replaced while an owner holds the old file: the old owner's
/// lock is on a file nobody can find, so the new file is judged on its own
/// and a new claim takes it.
#[test]
fn a_replaced_record_is_judged_by_the_file_now_at_its_name() {
    let host = Host::new();
    let pins = host.stopped_owner("reliaburger-a");
    let held = host.claim(&pins).unwrap();
    let replacement = host.root.path().join("replacement");
    std::fs::copy(host.record("reliaburger-a"), &replacement).unwrap();
    std::fs::set_permissions(&replacement, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::rename(&replacement, host.record("reliaburger-a")).unwrap();
    assert!(!held.lock.still_names(held.path()).unwrap());
    assert!(matches!(
        classify(&host.records(), &pins).unwrap(),
        PinOwner::Stopped { .. }
    ));
    let again = host.claim(&pins).unwrap();
    assert!(again.lock.still_names(again.path()).unwrap());
}

#[test]
fn removing_an_orphan_unpins_it_and_drops_its_record() {
    let host = Host::new();
    let pins = host.stopped_owner("reliaburger-a");
    std::fs::remove_dir_all(host.data()).unwrap();
    let found = remove_orphan(&host.records(), &pins).unwrap();
    assert!(matches!(found, PinOwner::Orphaned { .. }));
    assert!(!pins.exists());
    assert!(!host.record("reliaburger-a").exists());
    // Its name is free again for a new owner.
    drop(host.claim(&pins).unwrap());
}

#[test]
fn orphan_removal_leaves_live_stopped_and_unrecorded_pins_alone() {
    let host = Host::new();
    let pins = host.stopped_owner("reliaburger-a");
    assert!(matches!(
        remove_orphan(&host.records(), &pins).unwrap(),
        PinOwner::Stopped { .. }
    ));
    assert!(pins.join("onion_connect_link").exists());

    let held = host.claim(&pins).unwrap();
    std::fs::remove_dir_all(host.data()).unwrap();
    // The data is gone, but a running Bun still holds the record.
    assert_eq!(
        remove_orphan(&host.records(), &pins).unwrap(),
        PinOwner::Live
    );
    assert!(pins.join("onion_connect_link").exists());
    drop(held);

    let unrecorded = host.pins("reliaburger-b");
    std::fs::create_dir(&unrecorded).unwrap();
    std::fs::write(unrecorded.join("onion_connect_link"), "pin").unwrap();
    assert_eq!(
        remove_orphan(&host.records(), &unrecorded).unwrap(),
        PinOwner::Unrecorded
    );
    assert!(unrecorded.join("onion_connect_link").exists());
}

#[test]
fn a_record_removed_by_its_owner_leaves_nothing_behind() {
    let host = Host::new();
    let pins = host.pins("reliaburger-a");
    host.claim(&pins).unwrap().remove().unwrap();
    assert!(!host.record("reliaburger-a").exists());
}

#[test]
fn the_survey_lists_only_reliaburger_pin_directories_in_order() {
    let host = Host::new();
    let b = host.stopped_owner("reliaburger-b");
    let a = host.pins("reliaburger-a");
    std::fs::create_dir(&a).unwrap();
    std::fs::create_dir(host.pins("someone-else")).unwrap();
    std::fs::write(host.pins("reliaburger-file"), "").unwrap();
    let found = survey(&host.root.path().join("bpf"), PIN_PREFIX, &host.records()).unwrap();
    assert_eq!(
        found,
        vec![
            (a, PinOwner::Unrecorded),
            (
                b,
                PinOwner::Stopped {
                    data_directory: host.data()
                }
            ),
        ]
    );
    assert!(
        survey(&host.root.path().join("none"), PIN_PREFIX, &host.records())
            .unwrap()
            .is_empty()
    );
}

/// One record whose state directory can't be read is reported on its own
/// line; the rest of the survey goes on.
#[test]
fn one_unreadable_record_doesnt_hide_the_others() {
    let host = Host::new();
    let a = host.stopped_owner("reliaburger-a");
    let b = host.pins("reliaburger-b");
    std::fs::create_dir(&b).unwrap();
    drop(host.claim(&b).unwrap());
    // The state path now runs through a file: ENOTDIR, not "gone".
    let blocker = host.root.path().join("blocker");
    std::fs::write(&blocker, "").unwrap();
    host.edit_record("reliaburger-b", |record| {
        record.state_directory = blocker.join("data/kernel-policy");
    });
    let found = survey(&host.root.path().join("bpf"), PIN_PREFIX, &host.records()).unwrap();
    assert_eq!(found[0].0, a);
    assert!(matches!(found[0].1, PinOwner::Stopped { .. }), "{found:?}");
    assert!(
        matches!(found[1].1, PinOwner::Unreadable { .. }),
        "{found:?}"
    );
}

/// A pin directory replaced by a symlink is never followed: removing it
/// would unlink the files the link points at (#3055).
#[test]
fn removing_pins_refuses_a_symlinked_pin_directory() {
    let host = Host::new();
    let target = host.root.path().join("precious");
    std::fs::create_dir(&target).unwrap();
    std::fs::write(target.join("file"), "keep").unwrap();
    let pins = host.pins("reliaburger-a");
    std::os::unix::fs::symlink(&target, &pins).unwrap();
    assert!(remove_pins(&pins).is_err());
    assert!(target.join("file").exists());
    // An orphan's record naming the symlink gets no further either.
    std::fs::create_dir_all(host.state()).unwrap();
    drop(host.claim(&pins).unwrap());
    std::fs::remove_dir_all(host.data()).unwrap();
    assert!(remove_orphan(&host.records(), &pins).is_err());
    assert!(target.join("file").exists());
}

#[test]
fn retirement_is_finished_only_when_the_manifest_says_retired() {
    let host = Host::new();
    host.stopped_owner("reliaburger-a");
    assert!(!retirement_finished(&host.state()));
    std::fs::write(
        host.state().join("owner.json"),
        serde_json::json!({ "phase": "Retired" }).to_string(),
    )
    .unwrap();
    assert!(retirement_finished(&host.state()));
    std::fs::remove_file(host.state().join("owner.json")).unwrap();
    assert!(!retirement_finished(&host.state()));
}

#[test]
fn removing_pins_refuses_a_directory_among_them() {
    let host = Host::new();
    let pins = host.pins("reliaburger-a");
    std::fs::create_dir_all(pins.join("nested")).unwrap();
    assert!(remove_pins(&pins).is_err());
    assert!(pins.join("nested").exists());
}

#[test]
fn the_manifest_names_the_cgroup_to_retire_from() {
    let host = Host::new();
    host.stopped_owner("reliaburger-a");
    assert_eq!(
        recorded_cgroup(&host.state()).unwrap(),
        PathBuf::from("/sys/fs/cgroup/private")
    );
    std::fs::remove_file(host.state().join("owner.json")).unwrap();
    assert!(recorded_cgroup(&host.state()).is_err());
}

#[test]
fn a_held_owner_lock_says_a_bun_runs() {
    let host = Host::new();
    std::fs::create_dir_all(host.state()).unwrap();
    assert!(!owner_lock_held(&host.state()).unwrap());
    let lock_path = host.state().join("owner.lock");
    std::fs::write(&lock_path, "").unwrap();
    assert!(!owner_lock_held(&host.state()).unwrap());
    let held = FileLock::try_lock(File::open(&lock_path).unwrap()).unwrap();
    assert!(owner_lock_held(&host.state()).unwrap());
    drop(held);
    assert!(!owner_lock_held(&host.state()).unwrap());
}

#[test]
fn every_kind_of_owner_says_what_it_is() {
    let data = PathBuf::from("/var/lib/reliaburger");
    let lines = [
        PinOwner::Live.to_string(),
        PinOwner::Stopped {
            data_directory: data.clone(),
        }
        .to_string(),
        PinOwner::Orphaned {
            data_directory: data.clone(),
            reason: OrphanReason::DataDirectoryGone,
        }
        .to_string(),
        PinOwner::Unrecorded.to_string(),
        PinOwner::Unverifiable {
            data_directory: data,
        }
        .to_string(),
        PinOwner::Unreadable {
            error: "permission denied".into(),
        }
        .to_string(),
    ];
    assert!(lines[0].starts_with("live"));
    assert!(lines[1].starts_with("stopped") && lines[1].contains("bun retire"));
    assert_eq!(
        lines[2],
        "orphaned: its data directory is gone (/var/lib/reliaburger)"
    );
    assert!(lines[3].starts_with("unrecorded"));
    assert!(lines[4].starts_with("unverifiable") && lines[4].contains("kept"));
    assert_eq!(lines[5], "unknown, kept: permission denied");
}

#[test]
fn a_new_node_and_a_bun_with_its_own_rules_may_start() {
    let host = Host::new();
    refuse_foreign_rules(&host.state(), &host.pins("reliaburger-new")).unwrap();

    let pins = host.stopped_owner("reliaburger-a");
    refuse_foreign_rules(&host.state(), &pins).unwrap();
}

#[test]
fn another_releases_rules_are_refused_with_both_formats() {
    let host = Host::new();
    let pins = host.stopped_owner("reliaburger-a");
    let manifest = host.state().join("owner.json");
    for other in [MAPS_VERSION - 1, MAPS_VERSION + 1] {
        std::fs::write(
            &manifest,
            serde_json::json!({ "version": other }).to_string(),
        )
        .unwrap();
        assert_eq!(
            refuse_foreign_rules(&host.state(), &pins)
                .unwrap_err()
                .to_string(),
            format!(
                "another release of Bun left its firewall rules here (format {other}, this one \
                 uses {MAPS_VERSION}), and this one can't take them over: reboot this machine \
                 and set it up in a new cluster"
            )
        );
    }
}

#[test]
fn rules_whose_data_directory_was_emptied_are_refused_until_a_reboot() {
    let host = Host::new();
    let pins = host.stopped_owner("reliaburger-a");
    std::fs::remove_dir_all(host.data()).unwrap();
    assert_eq!(
        refuse_foreign_rules(&host.state(), &pins)
            .unwrap_err()
            .to_string(),
        format!(
            "an earlier Bun left its firewall rules in the kernel ({}), and its data directory \
             is gone: reboot this machine to clear them, then start Bun again",
            pins.display()
        )
    );
    assert!(!host.data().exists(), "asking wrote something");

    // A reboot clears bpffs.
    std::fs::remove_dir_all(&pins).unwrap();
    refuse_foreign_rules(&host.state(), &pins).unwrap();
}
