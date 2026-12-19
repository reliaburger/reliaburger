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

    fn pins(&self, name: &str) -> PathBuf {
        self.root.path().join("bpf").join(name)
    }

    fn state(&self) -> PathBuf {
        self.root.path().join("data/kernel-policy")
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
        drop(claim_record(&self.records(), &pins, &self.state()).unwrap());
        pins
    }

    fn write_manifest(&self, pins: &Path) {
        std::fs::write(
            self.state().join("owner.json"),
            serde_json::json!({ "version": 3, "pin_directory": pins, "phase": "Active" })
                .to_string(),
        )
        .unwrap();
    }

    fn data(&self) -> PathBuf {
        self.root.path().join("data")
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
fn a_claimed_record_names_its_pins_and_state_directory() {
    let host = Host::new();
    let pins = host.pins("reliaburger-a");
    let _record = claim_record(&host.records(), &pins, &host.state()).unwrap();
    let written: Record =
        serde_json::from_slice(&std::fs::read(host.records().join("reliaburger-a")).unwrap())
            .unwrap();
    assert_eq!(
        written,
        Record {
            version: RECORD_VERSION,
            pin_directory: pins,
            state_directory: host.state(),
        }
    );
}

#[test]
fn a_second_claim_is_refused_while_the_first_holds_the_record() {
    let host = Host::new();
    let pins = host.pins("reliaburger-a");
    let _first = claim_record(&host.records(), &pins, &host.state()).unwrap();
    let error = claim_record(&host.records(), &pins, &host.state()).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
}

#[test]
fn a_held_record_is_live() {
    let host = Host::new();
    let pins = host.stopped_owner("reliaburger-a");
    let _held = claim_record(&host.records(), &pins, &host.state()).unwrap();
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
fn an_unreadable_manifest_keeps_the_pins_as_stopped() {
    let host = Host::new();
    let pins = host.stopped_owner("reliaburger-a");
    std::fs::write(host.state().join("owner.json"), "not json").unwrap();
    assert!(matches!(
        classify(&host.records(), &pins).unwrap(),
        PinOwner::Stopped { .. }
    ));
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
    std::fs::create_dir_all(host.records()).unwrap();
    std::fs::write(host.records().join("reliaburger-a"), "garbage").unwrap();
    assert_eq!(
        classify(&host.records(), &pins).unwrap(),
        PinOwner::Unrecorded
    );
    // A record that names some other pin directory isn't this one's.
    drop(claim_record(&host.records(), &host.pins("reliaburger-b"), &host.state()).unwrap());
    std::fs::rename(
        host.records().join("reliaburger-b"),
        host.records().join("reliaburger-a"),
    )
    .unwrap();
    assert_eq!(
        classify(&host.records(), &pins).unwrap(),
        PinOwner::Unrecorded
    );
}

#[test]
fn removing_an_orphan_unpins_it_and_drops_its_record() {
    let host = Host::new();
    let pins = host.stopped_owner("reliaburger-a");
    std::fs::remove_dir_all(host.data()).unwrap();
    let found = remove_orphan(&host.records(), &pins).unwrap();
    assert!(matches!(found, PinOwner::Orphaned { .. }));
    assert!(!pins.exists());
    assert!(!host.records().join("reliaburger-a").exists());
    // Its name is free again for a new owner.
    drop(claim_record(&host.records(), &pins, &host.state()).unwrap());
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

    let held = claim_record(&host.records(), &pins, &host.state()).unwrap();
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
    claim_record(&host.records(), &pins, &host.state())
        .unwrap()
        .remove()
        .unwrap();
    assert!(!host.records().join("reliaburger-a").exists());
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

#[test]
fn removing_pins_refuses_a_directory_among_them() {
    let host = Host::new();
    let pins = host.pins("reliaburger-a");
    std::fs::create_dir_all(pins.join("nested")).unwrap();
    assert!(remove_pins(&pins).is_err());
    assert!(pins.join("nested").exists());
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
            data_directory: data,
            reason: OrphanReason::DataDirectoryGone,
        }
        .to_string(),
        PinOwner::Unrecorded.to_string(),
    ];
    assert!(lines[0].starts_with("live"));
    assert!(lines[1].starts_with("stopped") && lines[1].contains("bun retire"));
    assert_eq!(
        lines[2],
        "orphaned: its data directory is gone (/var/lib/reliaburger)"
    );
    assert!(lines[3].starts_with("unrecorded"));
}
