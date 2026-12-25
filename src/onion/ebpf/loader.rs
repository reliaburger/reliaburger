/// eBPF program loader and lifecycle management.
///
/// When the `ebpf` feature is enabled, loads compiled BPF object
/// files via aya, attaches programs to cgroup hooks, and provides
/// handles for the BPF maps. Without the feature, provides stubs
/// that always report "not attached".
use std::path::{Path, PathBuf};

use super::super::types::OnionError;

/// Every map the loaded `onion_connect.bpf.o` object must define. A
/// missing map used to surface as a panic at first use, deep inside the
/// agent (NET8); now the load fails up front with the full list.
pub const REQUIRED_MAPS: [&str; 12] = [
    "backend_map",
    "firewall_map",
    "cgroup_namespace_map",
    "cgroup_source_map",
    "destination_map",
    "egress_map",
    "egress6_map",
    "egress_cidr4_map",
    "egress_cidr6_map",
    "egress_enabled_map",
    "fault_connect_map",
    "view_lease_map",
];

/// Every program the object must define.
pub const REQUIRED_PROGRAMS: [&str; 4] = [
    "onion_connect",
    "onion_connect6",
    "onion_sendmsg4",
    "onion_sendmsg6",
];

/// The name prefix of every Bun's kernel ownership pin directory under
/// bpffs: `reliaburger-` and the SHA-256 of its data directory.
pub const PIN_DIRECTORY_PREFIX: &str = "reliaburger-";

/// Pin directories under `bpffs` that another Bun made: named with
/// [`PIN_DIRECTORY_PREFIX`] but not `own`, in name order.
///
/// Bun keeps its hooks pinned when it stops, so a restart finds the kernel
/// policy it left. A Bun whose data directory was then deleted leaves pins
/// that nothing owns, and their hooks keep acting on every connect under
/// the cgroup they were attached to (#3025). The name is a one-way hash, so
/// whether another Bun on this host still owns them can't be told from here.
pub fn foreign_pin_directories(bpffs: &Path, own: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut foreign = Vec::new();
    for entry in std::fs::read_dir(bpffs)? {
        let entry = entry?;
        let path = entry.path();
        let ours = entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(PIN_DIRECTORY_PREFIX));
        if ours && path != own && entry.file_type()?.is_dir() {
            foreign.push(path);
        }
    }
    foreign.sort();
    Ok(foreign)
}

/// Which required names are absent from the loaded object? Pure, so the
/// validation logic is testable without a kernel.
pub fn missing_names(required: &[&'static str], present: &[String]) -> Vec<&'static str> {
    required
        .iter()
        .filter(|name| !present.iter().any(|p| p == *name))
        .copied()
        .collect()
}

#[cfg(feature = "ebpf")]
#[path = "ownership.rs"]
mod ownership;

/// Handle to loaded eBPF programs.
pub struct OnionEbpf {
    #[cfg(feature = "ebpf")]
    ownership: Option<ownership::Ownership>,
    _cgroup_path: PathBuf,
    #[cfg(feature = "ebpf")]
    _connect_link_id: Option<aya::programs::cgroup_sock_addr::CgroupSockAddrLinkId>,
    #[cfg(feature = "ebpf")]
    _connect6_link_id: Option<aya::programs::cgroup_sock_addr::CgroupSockAddrLinkId>,
    #[cfg(feature = "ebpf")]
    _sendmsg4_link_id: Option<aya::programs::cgroup_sock_addr::CgroupSockAddrLinkId>,
    #[cfg(feature = "ebpf")]
    _sendmsg6_link_id: Option<aya::programs::cgroup_sock_addr::CgroupSockAddrLinkId>,
    #[cfg(feature = "ebpf")]
    pub bpf: aya::Ebpf,
    attached: bool,
    connect6_attached: bool,
    sendmsg4_attached: bool,
    sendmsg6_attached: bool,
}

impl OnionEbpf {
    /// Open persistent maps and cgroup links under an exclusive recovery claim.
    /// Dropping this handle preserves enforcement. Both ownership directories
    /// must have existing parents; the pin directory must reside on bpffs.
    #[cfg(feature = "ebpf")]
    pub fn load_owned(
        program_directory: Option<&Path>,
        cgroup_path: &Path,
        state_directory: &Path,
        pin_directory: &Path,
    ) -> Result<Self, OnionError> {
        ownership::load(
            program_directory,
            cgroup_path,
            state_directory,
            pin_directory,
        )
        .map_err(|error| OnionError::EbpfLoadFailed {
            reason: error.to_string(),
        })
    }

    /// Load and attach the connect eBPF programs.
    ///
    /// Loads `onion_connect.bpf.o` from `program_dir`, validates that
    /// every required map and program exists in the object, and attaches
    /// the TCP connect and unconnected UDP sendmsg programs for both
    /// address families to the root cgroup v2. A missing optional attach
    /// is reported as a false capability, so allowlisted workloads fail
    /// closed while workloads without a policy can still run.
    #[cfg(feature = "ebpf")]
    pub fn load(program_dir: &Path, cgroup_path: &Path) -> Result<Self, OnionError> {
        check_prerequisites()?;

        let obj_path = program_dir.join("onion_connect.bpf.o");
        if !obj_path.exists() {
            return Err(OnionError::EbpfLoadFailed {
                reason: format!("onion_connect.bpf.o not found in {}", program_dir.display()),
            });
        }

        let bpf = aya::Ebpf::load_file(&obj_path).map_err(|e| OnionError::EbpfLoadFailed {
            reason: format!("failed to load eBPF program: {e}"),
        })?;

        Self::attach(bpf, cgroup_path)
    }

    /// The `onion_connect.bpf.o` bytes this build compiled and embedded.
    /// [`OnionEbpf::load_embedded`] loads exactly these bytes.
    #[cfg(feature = "ebpf")]
    pub fn embedded_object() -> &'static [u8] {
        aya::include_bytes_aligned!(concat!(env!("OUT_DIR"), "/onion_connect.bpf.o"))
    }

    /// Load the version-matched object embedded in this executable.
    /// No build tree or installed `.bpf.o` files are needed at runtime.
    #[cfg(feature = "ebpf")]
    pub fn load_embedded(cgroup_path: &Path) -> Result<Self, OnionError> {
        check_prerequisites()?;
        let bpf = aya::Ebpf::load(Self::embedded_object()).map_err(|error| {
            OnionError::EbpfLoadFailed {
                reason: format!("failed to load embedded eBPF program: {error}"),
            }
        })?;
        Self::attach(bpf, cgroup_path)
    }

    #[cfg(feature = "ebpf")]
    fn attach(mut bpf: aya::Ebpf, cgroup_path: &Path) -> Result<Self, OnionError> {
        // Validate the object in one place instead of panicking at first
        // map use later (NET8).
        let map_names: Vec<String> = bpf.maps().map(|(name, _)| name.to_string()).collect();
        let program_names: Vec<String> = bpf.programs().map(|(name, _)| name.to_string()).collect();
        let mut missing = missing_names(&REQUIRED_MAPS, &map_names);
        missing.extend(missing_names(&REQUIRED_PROGRAMS, &program_names));
        if !missing.is_empty() {
            return Err(OnionError::EbpfLoadFailed {
                reason: format!(
                    "loaded object is missing required maps/programs: {}",
                    missing.join(", ")
                ),
            });
        }

        // Clear any stale fault-map entries a departed run left behind (M21):
        // on a hot restart the pinned maps can survive, so a fault a previous
        // process installed would otherwise still be active.
        crate::smoker::bpf_maps::cleanup_all_fault_maps(&mut bpf);

        let cgroup_fd =
            std::fs::File::open(cgroup_path).map_err(|e| OnionError::EbpfLoadFailed {
                reason: format!("failed to open cgroup {}: {e}", cgroup_path.display()),
            })?;

        // Attach the connect4 program to the root cgroup.
        let link_id = Self::attach_connect_program(&mut bpf, "onion_connect", &cgroup_fd)?;

        // Attach connect6 wherever connect4 attaches. An old kernel
        // refusing the hook keeps the log-and-continue load policy; the
        // agent then refuses deploys that need egress enforcement.
        let (connect6_link_id, connect6_attached) =
            match Self::attach_connect_program(&mut bpf, "onion_connect6", &cgroup_fd) {
                Ok(id) => (Some(id), true),
                Err(e) => {
                    crate::diag!(
                        "onion: connect6 attach failed ({e}); IPv6 egress policy unavailable \
                         — deploys with an egress allowlist will be refused"
                    );
                    (None, false)
                }
            };
        let (sendmsg4_link_id, sendmsg4_attached) =
            match Self::attach_connect_program(&mut bpf, "onion_sendmsg4", &cgroup_fd) {
                Ok(id) => (Some(id), true),
                Err(e) => {
                    crate::diag!(
                        "onion: sendmsg4 attach failed ({e}); UDP egress policy unavailable"
                    );
                    (None, false)
                }
            };
        let (sendmsg6_link_id, sendmsg6_attached) =
            match Self::attach_connect_program(&mut bpf, "onion_sendmsg6", &cgroup_fd) {
                Ok(id) => (Some(id), true),
                Err(e) => {
                    crate::diag!(
                        "onion: sendmsg6 attach failed ({e}); IPv6 UDP egress policy unavailable"
                    );
                    (None, false)
                }
            };

        Ok(Self {
            _cgroup_path: cgroup_path.to_path_buf(),
            _connect_link_id: Some(link_id),
            _connect6_link_id: connect6_link_id,
            _sendmsg4_link_id: sendmsg4_link_id,
            _sendmsg6_link_id: sendmsg6_link_id,
            bpf,
            ownership: None,
            attached: true,
            connect6_attached,
            sendmsg4_attached,
            sendmsg6_attached,
        })
    }

    /// Load and attach one `cgroup/connect*` program by name.
    #[cfg(feature = "ebpf")]
    fn attach_connect_program(
        bpf: &mut aya::Ebpf,
        name: &str,
        cgroup_fd: &std::fs::File,
    ) -> Result<aya::programs::cgroup_sock_addr::CgroupSockAddrLinkId, OnionError> {
        use aya::programs::CgroupSockAddr;

        let prog: &mut CgroupSockAddr = bpf
            .program_mut(name)
            .ok_or_else(|| OnionError::EbpfLoadFailed {
                reason: format!("{name} program not found in object file"),
            })?
            .try_into()
            .map_err(|e| OnionError::EbpfLoadFailed {
                reason: format!("wrong program type for {name}: {e}"),
            })?;

        prog.load().map_err(|e| OnionError::EbpfLoadFailed {
            reason: format!("failed to load {name} into kernel: {e}"),
        })?;

        prog.attach(cgroup_fd, aya::programs::CgroupAttachMode::Single)
            .map_err(|e| OnionError::EbpfLoadFailed {
                reason: format!("failed to attach {name} to cgroup: {e}"),
            })
    }

    /// Stub loader when eBPF feature is not enabled.
    #[cfg(not(feature = "ebpf"))]
    pub fn load(program_dir: &Path, cgroup_path: &Path) -> Result<Self, OnionError> {
        check_prerequisites()?;

        if !program_dir.join("onion_connect.bpf.o").exists() {
            return Err(OnionError::EbpfLoadFailed {
                reason: format!("onion_connect.bpf.o not found in {}", program_dir.display()),
            });
        }

        Ok(Self {
            _cgroup_path: cgroup_path.to_path_buf(),
            attached: false,
            connect6_attached: false,
            sendmsg4_attached: false,
            sendmsg6_attached: false,
        })
    }

    /// Check if eBPF programs are currently attached.
    pub fn is_attached(&self) -> bool {
        #[cfg(feature = "ebpf")]
        if let Some(owner) = &self.ownership {
            return owner.attached(0);
        }
        self.attached
    }

    /// Whether the IPv6 connect hook is attached. Without it, an egress
    /// allowlist is decorative — anything dual-stack bypasses it.
    pub fn connect6_attached(&self) -> bool {
        #[cfg(feature = "ebpf")]
        if let Some(owner) = &self.ownership {
            return owner.attached(1);
        }
        self.connect6_attached
    }

    /// Whether unconnected IPv4 UDP sends are covered by policy.
    pub fn sendmsg4_attached(&self) -> bool {
        #[cfg(feature = "ebpf")]
        if let Some(owner) = &self.ownership {
            return owner.attached(2);
        }
        self.sendmsg4_attached
    }

    /// Whether unconnected IPv6 UDP sends are covered by policy.
    pub fn sendmsg6_attached(&self) -> bool {
        #[cfg(feature = "ebpf")]
        if let Some(owner) = &self.ownership {
            return owner.attached(3);
        }
        self.sendmsg6_attached
    }

    /// Explicitly remove this owner's persistent links and maps.
    /// The caller must first retire workloads using the data path. Failures
    /// retain the manifest and any remaining pins for diagnosis and retry.
    #[cfg(feature = "ebpf")]
    pub fn retire_owned(&mut self) -> Result<(), OnionError> {
        self.ownership
            .as_mut()
            .ok_or_else(|| OnionError::EbpfLoadFailed {
                reason: "kernel data path has no persistent owner".into(),
            })?
            .detach()
            .map_err(|error| OnionError::EbpfLoadFailed {
                reason: error.to_string(),
            })
    }

    /// Resume explicit terminal removal after an interrupted owner retirement.
    /// The caller must first stop or isolate every workload using this path.
    /// A retired ownership directory cannot be used to load new programs.
    #[cfg(feature = "ebpf")]
    pub fn retire_owned_state(
        cgroup_path: &Path,
        state_directory: &Path,
        pin_directory: &Path,
    ) -> Result<(), OnionError> {
        ownership::retire(cgroup_path, state_directory, pin_directory).map_err(|error| {
            OnionError::EbpfLoadFailed {
                reason: error.to_string(),
            }
        })
    }

    /// Detach ephemeral eBPF programs from the cgroup.
    /// Persistent paths require explicit, fallible `retire_owned` instead.
    pub fn detach(&mut self) -> Result<(), OnionError> {
        #[cfg(feature = "ebpf")]
        if self.ownership.is_some() {
            return Err(OnionError::EbpfLoadFailed {
                reason: "persistent kernel ownership requires explicit retirement".into(),
            });
        }
        #[cfg(feature = "ebpf")]
        {
            Self::detach_program(&mut self.bpf, "onion_connect", self._connect_link_id.take());
            Self::detach_program(
                &mut self.bpf,
                "onion_connect6",
                self._connect6_link_id.take(),
            );
            Self::detach_program(
                &mut self.bpf,
                "onion_sendmsg4",
                self._sendmsg4_link_id.take(),
            );
            Self::detach_program(
                &mut self.bpf,
                "onion_sendmsg6",
                self._sendmsg6_link_id.take(),
            );
        }
        self.attached = false;
        self.connect6_attached = false;
        self.sendmsg4_attached = false;
        self.sendmsg6_attached = false;
        Ok(())
    }

    #[cfg(feature = "ebpf")]
    fn detach_program(
        bpf: &mut aya::Ebpf,
        name: &str,
        link_id: Option<aya::programs::cgroup_sock_addr::CgroupSockAddrLinkId>,
    ) {
        use aya::programs::CgroupSockAddr;

        let Some(link_id) = link_id else { return };
        let Some(program) = bpf.program_mut(name) else {
            return;
        };
        let Ok(program) = <&mut CgroupSockAddr>::try_from(program) else {
            return;
        };
        if let Ok(link) = program.take_link(link_id) {
            drop(link);
        }
    }
}

/// Check kernel prerequisites for eBPF.
fn check_prerequisites() -> Result<(), OnionError> {
    check_kernel_version()?;
    check_cgroup_v2()?;
    Ok(())
}

/// Verify the kernel version is 5.8+: cgroup socket hooks arrived in 5.7, and
/// the view lease check reads `bpf_ktime_get_boot_ns()`, which arrived in 5.8.
fn check_kernel_version() -> Result<(), OnionError> {
    let version =
        std::fs::read_to_string("/proc/version").map_err(|e| OnionError::EbpfLoadFailed {
            reason: format!("failed to read /proc/version: {e}"),
        })?;

    let parts: Vec<&str> = version.split_whitespace().collect();
    if parts.len() < 3 {
        return Err(OnionError::EbpfLoadFailed {
            reason: "cannot parse kernel version".to_string(),
        });
    }

    let version_str = parts[2];
    let nums: Vec<u32> = version_str
        .split('.')
        .take(2)
        .filter_map(|s| s.parse().ok())
        .collect();

    if nums.len() >= 2 && (nums[0] > 5 || (nums[0] == 5 && nums[1] >= 8)) {
        Ok(())
    } else {
        Err(OnionError::EbpfLoadFailed {
            reason: format!("kernel {version_str} is too old; Onion requires 5.8+"),
        })
    }
}

/// Verify cgroup v2 is mounted at `/sys/fs/cgroup`.
fn check_cgroup_v2() -> Result<(), OnionError> {
    check_cgroup_v2_at(Path::new("/sys/fs/cgroup"))
}

/// Verify the unified (v2) hierarchy is mounted at `cgroup_root`. Only v2
/// exposes `cgroup.controllers` at the root; a v1 mount has one directory
/// per controller instead.
fn check_cgroup_v2_at(cgroup_root: &Path) -> Result<(), OnionError> {
    if !cgroup_root.exists() {
        return Err(OnionError::EbpfLoadFailed {
            reason: format!("{} does not exist", cgroup_root.display()),
        });
    }

    if !cgroup_root.join("cgroup.controllers").is_file() {
        return Err(OnionError::EbpfLoadFailed {
            reason: format!(
                "cgroup v2 not mounted (no cgroup.controllers at {})",
                cgroup_root.display()
            ),
        });
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_names_reports_absent_maps() {
        let present = vec!["backend_map".to_string(), "egress_map".to_string()];
        let missing = missing_names(&REQUIRED_MAPS, &present);
        assert!(missing.contains(&"egress6_map"));
        assert!(missing.contains(&"egress_cidr4_map"));
        assert!(missing.contains(&"egress_cidr6_map"));
        assert!(!missing.contains(&"backend_map"));
    }

    #[test]
    fn missing_names_empty_when_all_present() {
        let present: Vec<String> = REQUIRED_MAPS.iter().map(|s| s.to_string()).collect();
        assert!(missing_names(&REQUIRED_MAPS, &present).is_empty());
    }

    #[test]
    fn required_programs_cover_tcp_and_unconnected_udp_in_both_families() {
        assert!(REQUIRED_PROGRAMS.contains(&"onion_connect"));
        assert!(REQUIRED_PROGRAMS.contains(&"onion_connect6"));
        assert!(REQUIRED_PROGRAMS.contains(&"onion_sendmsg4"));
        assert!(REQUIRED_PROGRAMS.contains(&"onion_sendmsg6"));
    }

    #[test]
    fn check_kernel_version_on_test_host() {
        let result = check_kernel_version();
        if cfg!(target_os = "linux") {
            assert!(result.is_ok(), "kernel version check failed: {result:?}");
        } else {
            assert!(result.is_err());
        }
    }

    #[test]
    fn cgroup_v2_detected_when_controllers_file_present() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("cgroup.controllers"), "cpu memory pids\n").unwrap();
        assert!(check_cgroup_v2_at(root.path()).is_ok());
    }

    #[test]
    fn cgroup_v1_tree_without_controllers_file_is_refused() {
        // A v1 host mounts a tmpfs at the root with one directory per
        // controller and no unified cgroup.controllers file.
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("memory")).unwrap();
        let err = check_cgroup_v2_at(root.path()).unwrap_err();
        assert!(err.to_string().contains("cgroup v2 not mounted"), "{err}");
    }

    #[test]
    fn missing_cgroup_mount_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let err = check_cgroup_v2_at(&root.path().join("absent")).unwrap_err();
        assert!(err.to_string().contains("does not exist"), "{err}");
    }

    #[test]
    fn another_data_directorys_pins_are_foreign_and_our_own_are_not() {
        // #3025: pins a Bun left behind after its data directory was deleted
        // keep their hooks attached to the cgroup, and nothing owns them.
        let bpffs = tempfile::tempdir().unwrap();
        let own = bpffs.path().join("reliaburger-aaaa");
        for name in [
            "reliaburger-aaaa",
            "reliaburger-bbbb",
            "reliaburger-cccc",
            "other-tool",
        ] {
            std::fs::create_dir(bpffs.path().join(name)).unwrap();
        }
        std::fs::write(bpffs.path().join("reliaburger-file"), b"").unwrap();
        let foreign = foreign_pin_directories(bpffs.path(), &own).unwrap();
        assert_eq!(
            foreign,
            vec![
                bpffs.path().join("reliaburger-bbbb"),
                bpffs.path().join("reliaburger-cccc"),
            ]
        );
    }

    #[test]
    fn a_bpffs_with_only_our_pins_has_nothing_foreign() {
        let bpffs = tempfile::tempdir().unwrap();
        let own = bpffs.path().join("reliaburger-aaaa");
        std::fs::create_dir(&own).unwrap();
        assert!(
            foreign_pin_directories(bpffs.path(), &own)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn check_cgroup_v2_on_test_host() {
        // The module is Linux-only, and every Linux host that runs this
        // suite (CI runners, the Lima guest) has the unified hierarchy.
        let result = check_cgroup_v2();
        assert!(result.is_ok(), "cgroup v2 check failed: {result:?}");
    }
}
