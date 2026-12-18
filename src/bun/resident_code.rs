//! Keep the code Bun runs in memory (#2726).
//!
//! A program's machine code is a file mapping like any other: the kernel
//! reads a page of the executable in the first time it runs, and may drop it
//! again under memory pressure, because it can always read it back. On a
//! busy 2 GiB node with no swap, the kernel did exactly that to Bun. Bun's
//! file-backed memory fell from about 80 MiB to 45 MiB, and both tokio
//! workers then sat in a page fault on an instruction fetch, waiting for a
//! page of Bun's own code to come back from a disk queued behind journal
//! commits. No timer could fire meanwhile, so an agent-loop turn overran its
//! deadline by more than half a second.
//!
//! So at startup Bun locks its executable's code (`r-xp`) and read-only data
//! (`r--p`) mappings, and the code of the shared libraries it links, with
//! plain `mlock2`. That reads every page in at once, about 120 MiB, and
//! keeps it. A first version used `MLOCK_ONFAULT`, which locks a page only
//! once it has run. It held about 85 MiB and kept used code from being
//! evicted, but a restarted Bun still read each page of cold code from the
//! disk the first time it ran it, and on a busy node that first touch
//! stalled a runtime worker just the same (the 0.3.6 gate). The read runs
//! on a thread of its own, so startup doesn't wait for it. Heap, stacks and
//! other anonymous memory aren't locked: on a node without swap the kernel
//! can't page them out anyway. corosync and keepalived lock their memory for
//! the same reason: a heartbeat mustn't wait on the disk to run.
//!
//! Locking needs `CAP_IPC_LOCK` or a large enough `RLIMIT_MEMLOCK`. Bun runs
//! as root on a node, which has the capability, so the limit doesn't apply.
//! Run unprivileged, the lock fails; Bun says so once and carries on with
//! its code pageable, as before.
//!
//! The lock pins about 120 MiB, which the kernel can't reclaim. A small node
//! can turn it off with `[node] lock_code_in_memory = false` and accept slow
//! turns under memory pressure instead (#2757).
//!
//! A lock holds only while the kernel leaves locked pages where they are
//! (#3012). With `vm.compact_unevictable_allowed = 1`, the kernel's default,
//! memory compaction may move locked pages too. The page cache holds Bun's
//! code in large folios, up to 1 MiB each, and a folio that compaction can't
//! move whole it splits, and the split unmaps the pieces despite the lock.
//! Reclaim then takes them, and the next instruction fetch waits for the
//! disk, as if there had been no lock at all. So the appliance image and the
//! quickstart VM set it to 0, and Bun warns at startup when it's still on.
//! Bun is also linked with 2 MiB-aligned segments, so no large folio of its
//! code straddles a 2 MiB boundary, where the kernel doesn't count it as
//! locked.

/// One line of `/proc/<pid>/maps`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mapping {
    /// The first address of the mapping.
    pub start: u64,
    /// One past the last address.
    pub end: u64,
    /// The four permission letters, such as `r-xp`.
    pub permissions: String,
    /// The mapped file, or a pseudo-name such as `[heap]`; `None` for
    /// anonymous memory.
    pub path: Option<String>,
}

impl Mapping {
    /// The mapping's size in bytes.
    pub fn len(&self) -> u64 {
        self.end.saturating_sub(self.start)
    }

    /// Whether the mapping covers no bytes.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Every well-formed line of a `/proc/<pid>/maps` file. A line that doesn't
/// parse is skipped.
///
/// A line is `start-end perms offset dev inode [path]`, with addresses in
/// hex. The path is the rest of the line and may itself hold spaces, as in
/// the kernel's ` (deleted)` mark for an executable replaced on disk.
pub fn parse_maps(maps: &str) -> Vec<Mapping> {
    maps.lines().filter_map(parse_line).collect()
}

fn parse_line(line: &str) -> Option<Mapping> {
    let mut rest = line;
    let mut fields = [""; 5];
    for field in &mut fields {
        let trimmed = rest.trim_start();
        let end = trimmed.find(char::is_whitespace).unwrap_or(trimmed.len());
        *field = &trimmed[..end];
        rest = &trimmed[end..];
    }
    let [range, permissions, _offset, _device, _inode] = fields;
    let (start, end) = range.split_once('-')?;
    let start = u64::from_str_radix(start, 16).ok()?;
    let end = u64::from_str_radix(end, 16).ok()?;
    if permissions.len() != 4 || end < start {
        return None;
    }
    let path = rest.trim();
    Some(Mapping {
        start,
        end,
        permissions: permissions.to_string(),
        path: (!path.is_empty()).then(|| path.to_string()),
    })
}

/// The mappings to lock: `executable`'s code (`r-xp`) and read-only data
/// (`r--p`), and the code (`r-xp`) of every other file mapped, which is the
/// shared libraries Bun links (libc, libm, libgcc_s, the dynamic loader).
/// Writable data, the libraries' read-only data, shared mappings,
/// pseudo-mappings such as `[vdso]` and anonymous memory are left out.
pub fn code_mappings(mappings: &[Mapping], executable: &str) -> Vec<Mapping> {
    mappings
        .iter()
        .filter(|mapping| match mapping.path.as_deref() {
            Some(path) if path == executable => {
                matches!(mapping.permissions.as_str(), "r-xp" | "r--p")
            }
            Some(path) if path.starts_with('/') => mapping.permissions == "r-xp",
            _ => false,
        })
        .filter(|mapping| !mapping.is_empty())
        .cloned()
        .collect()
}

/// What [`lock_code`] locked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LockedCode {
    /// How many mappings were locked.
    pub mappings: usize,
    /// Their total size, all of it read in and held.
    pub bytes: u64,
}

/// Why Bun's code couldn't be locked.
#[derive(Debug, thiserror::Error)]
pub enum LockError {
    /// This platform has no `mlock2`.
    #[error("locking code in memory needs Linux")]
    Unsupported,
    /// `/proc/self/maps` or `/proc/self/exe` couldn't be read.
    #[error("reading {what}: {error}")]
    Read {
        /// Which file.
        what: &'static str,
        /// The error.
        error: std::io::Error,
    },
    /// The executable has no code mappings, which shouldn't happen.
    #[error("no code mappings of {executable} in /proc/self/maps")]
    NoMappings {
        /// The executable's path, as the kernel names it.
        executable: String,
    },
    /// `mlock2` refused a range. `ENOMEM` or `EPERM` here usually means
    /// the process has neither `CAP_IPC_LOCK` nor a large enough
    /// `RLIMIT_MEMLOCK`.
    #[error("mlock2 of {length} bytes at {start:#x}: {error}")]
    Lock {
        /// The range's first address.
        start: u64,
        /// The range's size.
        length: u64,
        /// The error.
        error: std::io::Error,
    },
}

/// Read in and lock this process's executable code and read-only data, and
/// its shared libraries' code, so no page of code ever has to come from the
/// disk again. Mappings locked before a failure stay locked.
///
/// This reads every page of those mappings that isn't already in memory,
/// about 120 MB, so it blocks; call it before the runtime is built or from
/// a thread of its own, never on a runtime worker.
pub fn lock_code() -> Result<LockedCode, LockError> {
    let maps = std::fs::read_to_string("/proc/self/maps").map_err(|error| LockError::Read {
        what: "/proc/self/maps",
        error,
    })?;
    let executable = std::fs::read_link("/proc/self/exe").map_err(|error| LockError::Read {
        what: "/proc/self/exe",
        error,
    })?;
    let executable = executable.display().to_string();
    let mappings = code_mappings(&parse_maps(&maps), &executable);
    if mappings.is_empty() {
        return Err(LockError::NoMappings { executable });
    }
    for mapping in &mappings {
        lock_mapping(mapping)?;
    }
    Ok(LockedCode {
        mappings: mappings.len(),
        bytes: mappings.iter().map(Mapping::len).sum(),
    })
}

#[cfg(target_os = "linux")]
fn lock_mapping(mapping: &Mapping) -> Result<(), LockError> {
    let refused = |error| LockError::Lock {
        start: mapping.start,
        length: mapping.len(),
        error,
    };
    let length = usize::try_from(mapping.len())
        .map_err(|_| refused(std::io::Error::other("range larger than the address space")))?;
    let start = usize::try_from(mapping.start)
        .map_err(|_| refused(std::io::Error::other("address beyond the address space")))?;
    // No MLOCK_ONFAULT: that flag locks a page only once it has run, so
    // the first run of cold code after a restart still read it from the
    // disk, and stalled a worker on a busy node (#2726). Without it the
    // kernel reads every page of the range in now and keeps it.
    //
    // SAFETY: mlock2 reads and writes no user memory. It only faults in
    // the pages of [start, start + length) and marks them to stay
    // resident. The range is one of this process's own mappings, read
    // from /proc/self/maps just now; if it had been unmapped since, the
    // kernel returns ENOMEM rather than touching anything.
    let result = unsafe { libc::mlock2(start as *const libc::c_void, length, 0) };
    if result != 0 {
        return Err(refused(std::io::Error::last_os_error()));
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn lock_mapping(_mapping: &Mapping) -> Result<(), LockError> {
    Err(LockError::Unsupported)
}

/// Whether the node config at `config` wants Bun's code locked:
/// `[node] lock_code_in_memory`, true unless it says otherwise (#2757). With
/// no config, or one that can't be read or parsed, the default holds; Bun
/// refuses a bad config with its real error moments later.
pub fn wanted_by(config: Option<&std::path::Path>) -> bool {
    config
        .and_then(|path| crate::config::node::NodeConfig::from_file(path).ok())
        .map(|config| config.node.lock_code_in_memory)
        .unwrap_or(true)
}

/// What became of the lock at startup.
#[derive(Debug)]
pub enum Residency {
    /// `[node] lock_code_in_memory = false`: no lock was attempted.
    TurnedOff,
    /// This platform has no `mlock2`; nothing was attempted or said.
    Unsupported,
    /// The code is locked.
    Locked(LockedCode),
    /// The lock was refused; the code stays pageable.
    Failed(LockError),
}

impl Residency {
    /// The line Bun writes about it at startup, if any.
    pub fn message(&self) -> Option<String> {
        match self {
            Self::TurnedOff => Some(
                "bun: not locking its code in memory: [node] lock_code_in_memory = false; \
                 under memory pressure the kernel can page it out, which can stall the agent loop"
                    .to_string(),
            ),
            Self::Unsupported => None,
            Self::Locked(locked) => Some(format!(
                "bun: keeping its code resident: {} mapping(s), {} MiB, all read in and locked",
                locked.mappings,
                locked.bytes / (1024 * 1024)
            )),
            Self::Failed(error) => Some(format!(
                "bun: warning: its code can be paged out under memory pressure, which can stall the agent loop: {error}"
            )),
        }
    }
}

/// Decide whether to lock, and call `lock` only if so: never when `wanted`
/// is false, and never off Linux.
pub fn decide(wanted: bool, lock: impl FnOnce() -> Result<LockedCode, LockError>) -> Residency {
    if !wanted {
        return Residency::TurnedOff;
    }
    if !cfg!(target_os = "linux") {
        return Residency::Unsupported;
    }
    match lock() {
        Ok(locked) => Residency::Locked(locked),
        Err(error) => Residency::Failed(error),
    }
}

/// Lock Bun's code at startup unless `wanted` is false, and say once on
/// stderr what happened. A failure never stops Bun: its code just stays
/// pageable.
///
/// The lock reads about 120 MB from the disk, so it runs on a thread of its
/// own and Bun's startup doesn't wait for it; should that thread fail to
/// start, the lock runs here instead.
pub fn keep_code_resident(wanted: bool) {
    let spawned = std::thread::Builder::new()
        .name("bun-code-lock".to_string())
        .spawn(move || lock_and_say(wanted));
    if spawned.is_err() {
        lock_and_say(wanted);
    }
}

fn lock_and_say(wanted: bool) {
    let residency = decide(wanted, lock_code);
    if let Some(message) = residency.message() {
        crate::diag!("{message}");
    }
    if matches!(residency, Residency::Locked(_)) {
        let setting = std::fs::read_to_string(COMPACT_UNEVICTABLE_ALLOWED).ok();
        if let Some(warning) = compaction_warning(setting.as_deref()) {
            crate::diag!("{warning}");
        }
    }
}

/// The kernel setting that says whether memory compaction may move locked
/// pages: `1` (the default) or `0`.
pub const COMPACT_UNEVICTABLE_ALLOWED: &str = "/proc/sys/vm/compact_unevictable_allowed";

/// The warning Bun writes after locking its code, given the contents of
/// [`COMPACT_UNEVICTABLE_ALLOWED`]: one when compaction may move locked
/// pages, since that can unmap the code the lock was meant to keep (#3012),
/// and none when it may not. A kernel without compaction has no such file,
/// and an unreadable or unexpected value says nothing either.
pub fn compaction_warning(setting: Option<&str>) -> Option<String> {
    (setting?.trim() == "1").then(|| {
        "bun: warning: vm.compact_unevictable_allowed = 1 lets memory compaction unmap \
         its locked code under memory pressure, which can stall the agent loop; \
         set vm.compact_unevictable_allowed = 0 in /etc/sysctl.d/"
            .to_string()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The value of `field` (such as `Locked` or `VmFlags`) in the
    /// `/proc/<pid>/smaps` block for the mapping that starts at `start`, or
    /// `None` if there's no such block or field.
    fn smaps_field<'a>(smaps: &'a str, start: u64, field: &str) -> Option<&'a str> {
        let mut in_block = false;
        for line in smaps.lines() {
            if let Some(mapping) = parse_line(line) {
                in_block = mapping.start == start;
                continue;
            }
            if !in_block {
                continue;
            }
            let Some((name, value)) = line.split_once(':') else {
                continue;
            };
            if name == field {
                return Some(value.trim());
            }
        }
        None
    }

    /// A `smaps` size field, such as `Rss`, in KiB.
    fn smaps_kib(smaps: &str, start: u64, field: &str) -> Option<u64> {
        smaps_field(smaps, start, field)?
            .trim_end_matches("kB")
            .trim()
            .parse()
            .ok()
    }

    #[test]
    fn turned_off_no_lock_is_attempted_and_bun_says_so_once() {
        let residency = decide(false, || panic!("no lock may be attempted"));
        assert!(matches!(residency, Residency::TurnedOff));
        let message = residency.message().unwrap();
        assert!(
            message.contains("[node] lock_code_in_memory = false"),
            "{message}"
        );
    }

    #[test]
    fn wanted_the_lock_is_attempted_on_linux_only() {
        let mut attempted = false;
        let residency = decide(true, || {
            attempted = true;
            Ok(LockedCode {
                mappings: 2,
                bytes: 80 * 1024 * 1024,
            })
        });
        assert_eq!(attempted, cfg!(target_os = "linux"));
        if cfg!(target_os = "linux") {
            assert_eq!(
                residency.message().unwrap(),
                "bun: keeping its code resident: 2 mapping(s), 80 MiB, all read in and locked"
            );
        } else {
            assert!(matches!(residency, Residency::Unsupported));
            assert!(residency.message().is_none());
        }
    }

    #[test]
    fn the_node_config_decides_whether_the_lock_is_wanted() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, body: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, body).unwrap();
            path
        };
        assert!(wanted_by(None));
        assert!(wanted_by(Some(&write("empty.toml", ""))));
        assert!(!wanted_by(Some(&write(
            "off.toml",
            "[node]\nlock_code_in_memory = false\n"
        ))));
        assert!(wanted_by(Some(&write(
            "on.toml",
            "[node]\nlock_code_in_memory = true\n"
        ))));
        // A config Bun will refuse anyway doesn't turn the lock off.
        assert!(wanted_by(Some(&write("bad.toml", "[node\n"))));
        assert!(wanted_by(Some(&dir.path().join("absent.toml"))));
    }

    #[test]
    fn bun_warns_when_compaction_may_move_its_locked_code() {
        let warning = compaction_warning(Some("1\n")).unwrap();
        assert!(
            warning.contains("vm.compact_unevictable_allowed = 0"),
            "{warning}"
        );
        assert!(warning.starts_with("bun: warning: "), "{warning}");
    }

    #[test]
    fn bun_says_nothing_when_compaction_leaves_locked_pages_alone() {
        assert_eq!(compaction_warning(Some("0\n")), None);
        // A kernel built without compaction has no such file.
        assert_eq!(compaction_warning(None), None);
        assert_eq!(compaction_warning(Some("")), None);
        assert_eq!(compaction_warning(Some("garbage")), None);
    }

    const MAPS: &str = "\
aaaab0000000-aaaab4c00000 r-xp 00000000 fd:01 1048601                    /usr/local/bin/bun
aaaab4c00000-aaaab5600000 r--p 04c00000 fd:01 1048601                    /usr/local/bin/bun
aaaab5600000-aaaab5680000 rw-p 05600000 fd:01 1048601                    /usr/local/bin/bun
aaaab5680000-aaaab5700000 rw-p 00000000 00:00 0
aaaac0000000-aaaac2000000 rw-p 00000000 00:00 0                          [heap]
ffff80000000-ffff80200000 r-xp 00000000 fd:01 2097300                    /usr/lib/aarch64-linux-gnu/libc.so.6
ffff80200000-ffff80210000 r--p 00200000 fd:01 2097300                    /usr/lib/aarch64-linux-gnu/libc.so.6
ffffb0000000-ffffb0030000 r-xp 00000000 fd:01 2097311                    /usr/lib/aarch64-linux-gnu/ld-linux-aarch64.so.1
ffff90000000-ffff90001000 r--s 00000000 fd:01 1048601                    /usr/local/bin/bun
ffffa0000000-ffffa0021000 rw-p 00000000 00:00 0                          [stack]
";

    #[test]
    fn a_maps_line_is_parsed_with_and_without_a_path() {
        let mappings = parse_maps(MAPS);
        assert_eq!(mappings.len(), 10);
        assert_eq!(
            mappings[0],
            Mapping {
                start: 0xaaaa_b000_0000,
                end: 0xaaaa_b4c0_0000,
                permissions: "r-xp".to_string(),
                path: Some("/usr/local/bin/bun".to_string()),
            }
        );
        assert_eq!(mappings[3].path, None);
        assert_eq!(mappings[4].path.as_deref(), Some("[heap]"));
    }

    #[test]
    fn the_executables_code_and_read_only_data_and_the_libraries_code_are_locked() {
        let locked = code_mappings(&parse_maps(MAPS), "/usr/local/bin/bun");
        let ranges: Vec<(u64, &str)> = locked
            .iter()
            .map(|mapping| (mapping.start, mapping.permissions.as_str()))
            .collect();
        // Bun's code and read-only data, then libc's code. Not Bun's
        // writable data, not libc's read-only data, not the shared mapping,
        // not the heap, stack, vDSO or anonymous memory.
        assert_eq!(
            ranges,
            vec![
                (0xaaaa_b000_0000, "r-xp"),
                (0xaaaa_b4c0_0000, "r--p"),
                (0xffff_8000_0000, "r-xp"),
                (0xffff_b000_0000, "r-xp"),
            ]
        );
    }

    #[test]
    fn a_pseudo_mapping_with_code_is_never_locked() {
        let maps = "\
ffffb8000000-ffffb8002000 r-xp 00000000 00:00 0                          [vdso]
ffffffffff600000-ffffffffff601000 --xp 00000000 00:00 0                  [vsyscall]
00400000-00800000 r-xp 00000000 fd:01 77 /usr/local/bin/bun
";
        let locked = code_mappings(&parse_maps(maps), "/usr/local/bin/bun");
        assert_eq!(locked.len(), 1);
        assert_eq!(locked[0].start, 0x40_0000);
    }

    #[test]
    fn a_replaced_executable_keeps_the_kernels_deleted_mark_in_its_path() {
        // After a self-upgrade renames a new binary into place, the running
        // one is "(deleted)" in maps and in /proc/self/exe alike.
        let maps = "00400000-00800000 r-xp 00000000 fd:01 77 /usr/local/bin/bun (deleted)\n";
        let locked = code_mappings(&parse_maps(maps), "/usr/local/bin/bun (deleted)");
        assert_eq!(locked.len(), 1);
        assert_eq!(locked[0].len(), 0x40_0000);
    }

    #[test]
    fn malformed_maps_lines_are_skipped() {
        let maps = "\
not a mapping
zz-10 r-xp 0 0 0 /bin/x
20-10 r-xp 0 0 0 /bin/x
10-20 r-x 0 0 0 /bin/x

10-20 r-xp 0 0 0 /bin/x
";
        let mappings = parse_maps(maps);
        assert_eq!(mappings.len(), 1);
        assert_eq!((mappings[0].start, mappings[0].end), (0x10, 0x20));
    }

    #[test]
    fn a_smaps_total_is_read_from_the_mappings_own_block() {
        let smaps = "\
00400000-00800000 r-xp 00000000 fd:01 77 /usr/local/bin/bun
Size:               4096 kB
Rss:                2048 kB
Locked:             2040 kB
VmFlags: rd ex mr mw me lo dw
00800000-00900000 rw-p 00400000 fd:01 77 /usr/local/bin/bun
Size:               1024 kB
Locked:                0 kB
";
        assert_eq!(smaps_kib(smaps, 0x40_0000, "Locked"), Some(2040));
        assert_eq!(smaps_kib(smaps, 0x40_0000, "Rss"), Some(2048));
        assert_eq!(smaps_kib(smaps, 0x40_0000, "Size"), Some(4096));
        assert_eq!(smaps_kib(smaps, 0x80_0000, "Locked"), Some(0));
        assert_eq!(smaps_kib(smaps, 0x80_0000, "Rss"), None);
        assert_eq!(smaps_kib(smaps, 0x90_0000, "Locked"), None);
        assert_eq!(
            smaps_field(smaps, 0x40_0000, "VmFlags"),
            Some("rd ex mr mw me lo dw")
        );
    }

    /// The real thing, in this test process: lock the test binary's code,
    /// then read `/proc/self/smaps` and find every page of its text mapping
    /// resident and locked, not just the pages that have run (#2726). Needs
    /// root (or `CAP_IPC_LOCK`), like Bun on a node.
    ///
    /// `Locked:` in smaps is proportional, like `Pss:`: a page shared with
    /// another process (libc, or this binary while nextest runs another test
    /// from it) counts in part. So "every page locked" is `Locked:` equal to
    /// `Pss:` with `lo` in `VmFlags`, and "every page resident" is `Rss:`
    /// equal to `Size:`.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires root for mlock2; run with make test-linux"]
    fn every_page_of_the_code_is_locked_from_the_start() {
        let locked = lock_code().unwrap();
        assert!(locked.mappings >= 2, "{locked:?}");
        let executable = std::fs::read_link("/proc/self/exe").unwrap();
        let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
        let mappings = parse_maps(&maps);
        let text = mappings
            .iter()
            .find(|mapping| {
                mapping.permissions == "r-xp"
                    && mapping.path.as_deref() == Some(&*executable.to_string_lossy())
            })
            .unwrap();
        // And libc's code, which every test binary links.
        let libc = mappings
            .iter()
            .find(|mapping| {
                mapping.permissions == "r-xp"
                    && mapping
                        .path
                        .as_deref()
                        .is_some_and(|path| path.contains("libc.so"))
            })
            .unwrap();
        let smaps = std::fs::read_to_string("/proc/self/smaps").unwrap();
        for (what, mapping) in [("text", text), ("libc", libc)] {
            let kib = |name| smaps_kib(&smaps, mapping.start, name).unwrap();
            let (size, rss, pss, locked_kib) = (kib("Size"), kib("Rss"), kib("Pss"), kib("Locked"));
            eprintln!(
                "{what} mapping at {:#x}: Size {size} kB, Rss {rss} kB, Pss {pss} kB, Locked {locked_kib} kB",
                mapping.start
            );
            let flags = smaps_field(&smaps, mapping.start, "VmFlags").unwrap();
            assert!(
                flags.split_whitespace().any(|flag| flag == "lo"),
                "{what}: VmFlags {flags}"
            );
            assert_eq!(rss, size, "{what}: not every page is resident");
            assert_eq!(locked_kib, pss, "{what}: not every resident page is locked");
        }
    }
}
