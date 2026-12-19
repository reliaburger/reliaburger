//! The lock file stays free of crates whose advisories we used to excuse.

/// RUSTSEC-2026-0235: rkyv 0.7. Cargo used to lock it as rust_decimal's
/// optional dependency without building it, and the audit carried an
/// exception guarded by an empty `cargo tree -i rkyv`. The #1026 refresh
/// dropped it from the lock file, so the exception and its guard went too, and
/// it mustn't come back unnoticed.
#[test]
fn lock_file_has_no_rkyv_and_audit_needs_no_exception_for_it() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let lock = std::fs::read_to_string(root.join("Cargo.lock")).unwrap();
    assert!(
        !lock.contains("name = \"rkyv\""),
        "Cargo.lock contains rkyv again"
    );
    let audit = std::fs::read_to_string(root.join(".cargo/audit.toml")).unwrap();
    assert!(
        !audit.contains("\"RUSTSEC-2026-0235\""),
        ".cargo/audit.toml still ignores RUSTSEC-2026-0235"
    );
    let makefile = std::fs::read_to_string(root.join("Makefile")).unwrap();
    assert!(
        !makefile.contains("-i rkyv"),
        "make audit still asks Cargo for the rkyv graph"
    );
}

/// RUSTSEC-2024-0449: unsafe-libyaml is unmaintained. relish reads and writes
/// YAML through yaml_serde, which uses the maintained libyaml-rs port, so the
/// lock file must not pull unsafe-libyaml (or the deprecated serde_yaml) back
/// in, and the audit must not need an exception for it (#817).
#[test]
fn lock_file_has_no_unsafe_libyaml_and_audit_needs_no_exception_for_it() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let lock = std::fs::read_to_string(root.join("Cargo.lock")).unwrap();
    for banned in ["unsafe-libyaml", "serde_yaml"] {
        assert!(
            !lock.contains(&format!("name = \"{banned}\"")),
            "Cargo.lock still contains {banned}"
        );
    }
    let audit = std::fs::read_to_string(root.join(".cargo/audit.toml")).unwrap();
    assert!(
        !audit.contains("\"RUSTSEC-2024-0449\""),
        ".cargo/audit.toml still ignores RUSTSEC-2024-0449"
    );
}

/// RUSTSEC-2025-0141: bincode is unmaintained, and its final release (3.0.0)
/// is a `compile_error!` tombstone, so there was nothing to upgrade to.
/// Gossip, reporting frames and the Raft metadata moved to postcard instead
/// (#1026), so the lock file must not pull bincode back in and the audit must
/// not need an exception for it.
#[test]
fn lock_file_has_no_bincode_and_audit_needs_no_exception_for_it() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let lock = std::fs::read_to_string(root.join("Cargo.lock")).unwrap();
    assert!(
        !lock.contains("name = \"bincode\""),
        "Cargo.lock still contains bincode"
    );
    let audit = std::fs::read_to_string(root.join(".cargo/audit.toml")).unwrap();
    assert!(
        !audit.contains("\"RUSTSEC-2025-0141\""),
        ".cargo/audit.toml still ignores RUSTSEC-2025-0141"
    );
}

/// RUSTSEC-2024-0370: proc-macro-error is unmaintained. It came in at build
/// time through age 0.10's i18n-embed-fl 0.7. Later age releases (#1026,
/// #2568) moved to newer i18n-embed-fl releases that use its successors, so
/// the lock file must not pull it back in and the audit needs no exception for
/// it.
#[test]
fn lock_file_has_no_proc_macro_error_and_audit_needs_no_exception_for_it() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let lock = std::fs::read_to_string(root.join("Cargo.lock")).unwrap();
    assert!(
        !lock.contains("name = \"proc-macro-error\""),
        "Cargo.lock contains proc-macro-error again"
    );
    let audit = std::fs::read_to_string(root.join(".cargo/audit.toml")).unwrap();
    assert!(
        !audit.contains("\"RUSTSEC-2024-0370\""),
        ".cargo/audit.toml still ignores RUSTSEC-2024-0370"
    );
}

/// RUSTSEC-2026-0381, -0382 and -0383: older rustls-webpki accepts paths
/// through the distrusted emSign intermediates, whose private keys are public,
/// and older webpki-roots and webpki-root-certs bundle the root they chain to.
/// Every locked copy must be a patched release (#1269), and the audit must not
/// need an exception for any of them.
#[test]
fn lock_file_has_only_webpki_releases_that_distrust_emsign() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let lock = std::fs::read_to_string(root.join("Cargo.lock")).unwrap();
    // The first patched release of each. webpki-roots 0.26.x is a shim that
    // re-exports the 1.x roots (`pub use parent::TLS_SERVER_ROOTS`), so 1.x
    // decides. RustSec's advisory lists the 0.26.11 shim as unaffected on the
    // same basis, provided the 1.x it resolves to is patched.
    let patched = [
        ("rustls-webpki", [0, 103, 16]),
        ("webpki-roots", [1, 0, 10]),
        ("webpki-root-certs", [1, 0, 10]),
    ];
    for (name, first_patched) in patched {
        let versions: Vec<Vec<u64>> = lock
            .split("[[package]]")
            .filter(|package| package.contains(&format!("\nname = \"{name}\"\n")))
            .filter_map(|package| package.split("\nversion = \"").nth(1))
            .filter_map(|rest| rest.split('"').next())
            .map(|version| {
                version
                    .split('.')
                    .map(|part| part.parse().unwrap())
                    .collect()
            })
            .collect();
        assert!(!versions.is_empty(), "Cargo.lock has no {name}");
        for version in versions {
            let shim = name == "webpki-roots" && version[0] == 0;
            assert!(
                shim || version.as_slice() >= first_patched.as_slice(),
                "Cargo.lock locks {name} {version:?}"
            );
        }
    }
    let audit = std::fs::read_to_string(root.join(".cargo/audit.toml")).unwrap();
    for id in [
        "RUSTSEC-2026-0381",
        "RUSTSEC-2026-0382",
        "RUSTSEC-2026-0383",
    ] {
        assert!(
            !audit.contains(&format!("\"{id}\"")),
            ".cargo/audit.toml ignores {id}"
        );
    }
}

/// RUSTSEC-2026-0387: crypto-bigint before 0.7.6 has secret-dependent branches
/// in operations meant to be constant-time. age 0.12 compiled it in through
/// its P-256 hardware-token recipients, which we never use, so age went back
/// to 0.11.5, which has none of that code. No vulnerable copy may come back,
/// and the audit must not need an exception for it.
#[test]
fn lock_file_has_no_crypto_bigint_with_timing_leaks_and_audit_needs_no_exception_for_it() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let lock = std::fs::read_to_string(root.join("Cargo.lock")).unwrap();
    for package in lock.split("[[package]]") {
        if !package.contains("\nname = \"crypto-bigint\"\n") {
            continue;
        }
        let version: Vec<u64> = package
            .split("\nversion = \"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .unwrap()
            .split('.')
            .map(|part| part.parse().unwrap())
            .collect();
        assert!(
            version.as_slice() >= [0, 7, 6].as_slice(),
            "Cargo.lock locks crypto-bigint {version:?}"
        );
    }
    let audit = std::fs::read_to_string(root.join(".cargo/audit.toml")).unwrap();
    assert!(
        !audit.contains("\"RUSTSEC-2026-0387\""),
        ".cargo/audit.toml ignores RUSTSEC-2026-0387"
    );
}

/// RUSTSEC-2026-0391 and 0395 to 0406: 13 advisories against zstd 0.13.3
/// and zstd-safe 7.3.0. Since DataFusion 56 moved Arrow and Parquet to zstd
/// 0.14 (#1366), Cargo.lock holds one zstd line, every locked copy must be
/// zstd 0.14.3 or zstd-safe 8.2.0 or newer, the releases that fix all 13, and
/// the audit must not need an exception for any of them.
#[test]
fn lock_file_has_only_zstd_0_14_3_and_audit_needs_no_exception_for_it() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let lock = std::fs::read_to_string(root.join("Cargo.lock")).unwrap();
    let first_patched = [("zstd", [0, 14, 3]), ("zstd-safe", [8, 2, 0])];
    let mut checked = 0;
    for package in lock.split("[[package]]") {
        for (name, first_patched) in first_patched {
            if !package.contains(&format!("\nname = \"{name}\"\n")) {
                continue;
            }
            let version: Vec<u64> = package
                .split("\nversion = \"")
                .nth(1)
                .and_then(|rest| rest.split('"').next())
                .unwrap()
                .split('.')
                .map(|part| part.parse().unwrap())
                .collect();
            // Ordering compares 0.13.9 below 0.14.3, so an old line fails too.
            assert!(
                version.as_slice() >= first_patched.as_slice(),
                "Cargo.lock locks {name} {version:?}, older than {first_patched:?}"
            );
            checked += 1;
        }
    }
    // One copy of each: a second line would mean something pulls an old one
    // back in, and none at all would let the test pass on nothing.
    assert_eq!(
        checked,
        first_patched.len(),
        "Cargo.lock holds {checked} zstd packages"
    );
    let ours = lock
        .split("[[package]]")
        .find(|package| package.contains("\nname = \"reliaburger\"\n"))
        .unwrap();
    assert!(
        ours.contains("\n \"zstd\",\n"),
        "reliaburger no longer depends on zstd"
    );
    let audit = std::fs::read_to_string(root.join(".cargo/audit.toml")).unwrap();
    for id in [
        "0391", "0395", "0396", "0397", "0398", "0399", "0400", "0401", "0402", "0403", "0404",
        "0405", "0406",
    ] {
        assert!(
            !audit.contains(&format!("RUSTSEC-2026-{id}\"")),
            ".cargo/audit.toml ignores RUSTSEC-2026-{id}"
        );
    }
}

/// RUSTSEC-2026-0542, -0543 and -0555: humantime, chrono and chrono-tz are
/// unmaintained, with no release to move to. `.cargo/audit.toml` excuses them
/// because only other crates (Arrow, Parquet, DataFusion, object_store,
/// openraft and more) depend on them. Reliaburger's own code must not start
/// depending on them, and once none is locked any more the exceptions must go.
#[test]
fn only_dependencies_lock_the_unmaintained_time_crates_and_audit_excuses_only_those_locked() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let lock = std::fs::read_to_string(root.join("Cargo.lock")).unwrap();
    let audit = std::fs::read_to_string(root.join(".cargo/audit.toml")).unwrap();
    let ours = lock
        .split("[[package]]")
        .find(|package| package.contains("\nname = \"reliaburger\"\n"))
        .unwrap();
    let excused = [
        ("humantime", "RUSTSEC-2026-0542"),
        ("chrono", "RUSTSEC-2026-0543"),
        ("chrono-tz", "RUSTSEC-2026-0555"),
    ];
    for (name, advisory) in excused {
        assert!(
            !ours.contains(&format!("\n \"{name}\",\n"))
                && !ours.contains(&format!("\n \"{name} ")),
            "reliaburger depends on {name} directly"
        );
        let locked = lock.contains(&format!("\nname = \"{name}\"\n"));
        let ignored = audit.contains(&format!("\"{advisory}\""));
        assert!(
            locked || !ignored,
            ".cargo/audit.toml ignores {advisory} but Cargo.lock no longer locks {name}"
        );
    }
}

/// chrono (RUSTSEC-2026-0543) stays excused only while crates we can't
/// replace without a rewrite still need it: Arrow, Parquet, DataFusion,
/// object_store, oci-client and openraft 0.9. rmcp 3.13, schemars and
/// prometheus-parse 0.3 moved to jiff or dropped it (#2036), so a crate
/// outside this list that brings chrono back fails here, and the exception
/// can't quietly gain new users.
#[test]
fn only_known_dependencies_lock_chrono() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let lock = std::fs::read_to_string(root.join("Cargo.lock")).unwrap();
    let allowed_prefixes = ["arrow-", "datafusion", "openraft"];
    let allowed = ["chrono-tz", "object_store", "oci-client", "parquet"];
    for package in lock.split("[[package]]") {
        if !package.contains("\n \"chrono\",\n") && !package.contains("\n \"chrono ") {
            continue;
        }
        let name = package
            .split("\nname = \"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .unwrap();
        assert!(
            allowed.contains(&name) || allowed_prefixes.iter().any(|p| name.starts_with(p)),
            "{name} depends on chrono, which is unmaintained (RUSTSEC-2026-0543)"
        );
    }
}

/// RUSTSEC-2026-0620: curve25519-dalek before 5.1.0 can compute a wrong scalar
/// multiplication on its AVX-512 backend. Only x25519-dalek 2, through age
/// 0.11.5, locked 4.1.3, and the audit excused it while it was locked. age
/// 0.13 moved to x25519-dalek 3 and curve25519-dalek 5 (#2568), so no
/// vulnerable release may come back and the exception must stay gone.
#[test]
fn lock_file_has_no_curve25519_dalek_before_5_1_and_audit_needs_no_exception_for_it() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let lock = std::fs::read_to_string(root.join("Cargo.lock")).unwrap();
    for package in lock.split("[[package]]") {
        if !package.contains("\nname = \"curve25519-dalek\"\n") {
            continue;
        }
        let version: Vec<u64> = package
            .split("\nversion = \"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .unwrap()
            .split('.')
            .map(|part| part.parse().unwrap())
            .collect();
        assert!(
            version.as_slice() >= [5, 1, 0].as_slice(),
            "Cargo.lock locks curve25519-dalek {version:?}"
        );
    }
    let audit = std::fs::read_to_string(root.join(".cargo/audit.toml")).unwrap();
    assert!(
        !audit.contains("\"RUSTSEC-2026-0620\""),
        ".cargo/audit.toml ignores RUSTSEC-2026-0620"
    );
}

/// RUSTSEC-2026-0173: proc-macro-error2 is unmaintained. It came in at build
/// time through age 0.11.5's i18n-embed-fl 0.9.4. age 0.13 takes
/// i18n-embed-fl 0.10, which uses proc-macro-error3 (#2568), so the lock file
/// must not pull it back in and the audit needs no exception for it.
#[test]
fn lock_file_has_no_proc_macro_error2_and_audit_needs_no_exception_for_it() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let lock = std::fs::read_to_string(root.join("Cargo.lock")).unwrap();
    assert!(
        !lock.contains("name = \"proc-macro-error2\""),
        "Cargo.lock contains proc-macro-error2 again"
    );
    let audit = std::fs::read_to_string(root.join(".cargo/audit.toml")).unwrap();
    assert!(
        !audit.contains("\"RUSTSEC-2026-0173\""),
        ".cargo/audit.toml still ignores RUSTSEC-2026-0173"
    );
}

/// Every exception in `.cargo/audit.toml` carries one review date. The
/// `Makefile` holds it once, as `AUDIT_REVIEW_DUE`, and `make audit` fails
/// after it. The `Next review:` line in `.cargo/audit.toml` must name the same
/// date, so a review that moves one can't forget the other.
#[test]
fn audit_review_date_is_one_date_in_the_makefile_and_audit_toml() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let makefile = std::fs::read_to_string(root.join("Makefile")).unwrap();
    let due = makefile
        .lines()
        .find_map(|line| line.strip_prefix("AUDIT_REVIEW_DUE := "))
        .expect("the Makefile sets AUDIT_REVIEW_DUE")
        .trim();
    let parts: Vec<&str> = due.split('-').collect();
    assert!(
        parts.len() == 3
            && [4, 2, 2]
                .iter()
                .zip(&parts)
                .all(|(len, part)| part.len() == *len && part.bytes().all(|b| b.is_ascii_digit())),
        "AUDIT_REVIEW_DUE is {due:?}, not a YYYY-MM-DD date"
    );
    assert!(
        !makefile.contains("expiry=20"),
        "make audit hard-codes its expiry instead of reading AUDIT_REVIEW_DUE"
    );
    let audit = std::fs::read_to_string(root.join(".cargo/audit.toml")).unwrap();
    let next = audit
        .lines()
        .find(|line| line.starts_with("# Next review:"))
        .expect(".cargo/audit.toml has a Next review line");
    assert!(
        next.contains(due),
        ".cargo/audit.toml says {next:?}, but the Makefile's AUDIT_REVIEW_DUE is {due}"
    );
}
