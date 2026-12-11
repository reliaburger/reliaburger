//! Which runc a node runs, and whether that runc can miss a fast `runc exec`
//! command's exit (#2897).
//!
//! runc 1.3.0 to 1.3.5 and 1.4.0 to 1.4.1 register for `SIGCHLD` on a
//! background goroutine, so a `runc exec` command that exits before that
//! registration lands loses its `SIGCHLD`, and runc waits for it for ever
//! ([runc#5208](https://github.com/opencontainers/runc/issues/5208), fixed in
//! 1.3.6 and 1.4.2). The exec helper works around it (#2881); this module
//! lets Bun's log and `relish wtf` say when a node's runc is one of those.
//!
//! Everything here is plain parsing, so it builds on every platform: `relish`
//! on a Mac reads a Linux node's version too.

use std::fmt;

/// The runc issue a fast exec's lost exit is tracked under.
pub const FAST_EXEC_EXIT_ISSUE_URL: &str = "https://github.com/opencontainers/runc/issues/5208";

/// A runc release number, without any distribution suffix: `1.3.4` for
/// Ubuntu's `1.3.4-0ubuntu1~24.04.1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct RuncVersion {
    /// The major release, `1` for every runc so far.
    pub major: u32,
    /// The minor release.
    pub minor: u32,
    /// The patch release.
    pub patch: u32,
}

impl RuncVersion {
    /// Read the version out of `runc --version`'s output, or just its first
    /// line (`runc version 1.3.4`), which is what Bun keeps. `None` when the
    /// text isn't runc's.
    pub fn parse(output: &str) -> Option<Self> {
        let first = output.lines().find(|line| !line.trim().is_empty())?;
        let number = first.trim().strip_prefix("runc version ")?.trim();
        let number = number.strip_prefix('v').unwrap_or(number);
        let mut parts = number.splitn(3, '.');
        let major = parts.next()?.parse().ok()?;
        let minor = parts.next()?.parse().ok()?;
        // The patch ends where a distribution's or a pre-release's suffix
        // starts: `3+ds1-2ubuntu1`, `4-0ubuntu1~24.04.1`, `0-rc.1`.
        let patch = parts.next()?;
        let digits = patch
            .find(|character: char| !character.is_ascii_digit())
            .unwrap_or(patch.len());
        let patch = patch.get(..digits)?.parse().ok()?;
        Some(Self {
            major,
            minor,
            patch,
        })
    }

    /// Whether this runc can lose a fast `runc exec` command's exit
    /// (runc#5208): 1.3.0 to 1.3.5 and 1.4.0 to 1.4.1.
    pub fn misses_fast_exec_exits(self) -> bool {
        match (self.major, self.minor) {
            (1, 3) => self.patch <= 5,
            (1, 4) => self.patch <= 1,
            _ => false,
        }
    }
}

impl fmt::Display for RuncVersion {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// What to tell an operator whose runc can miss a fast exec's exit; `None`
/// for any other runc, or output that isn't runc's.
pub fn fast_exec_exit_note(output: &str) -> Option<String> {
    let version = RuncVersion::parse(output)?;
    version.misses_fast_exec_exits().then(|| {
        format!(
            "runc {version} can miss a fast exec's exit (runc#5208, {FAST_EXEC_EXIT_ISSUE_URL}); \
             Reliaburger works around it; upgrade to runc 1.3.6 or 1.4.2 (or later) when your \
             distro ships it"
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn version(major: u32, minor: u32, patch: u32) -> RuncVersion {
        RuncVersion {
            major,
            minor,
            patch,
        }
    }

    // `runc --version` as each build prints it: upstream's static builds
    // name their commit, Ubuntu's packages don't. The commit hashes here
    // stand in for the real ones, which the parser never reads.
    const UBUNTU_NOBLE_1_1_12: &str = "runc version 1.1.12-0ubuntu3.1\nspec: 1.0.2-dev\n\
                                       go: go1.22.2\nlibseccomp: 2.5.5\n";
    const UPSTREAM_1_3_4: &str = "runc version 1.3.4\ncommit: v1.3.4-0-g0123abcd\n\
                                  spec: 1.2.1\ngo: go1.24.10\nlibseccomp: 2.5.6\n";
    const UBUNTU_NOBLE_1_3_4: &str = "runc version 1.3.4-0ubuntu1~24.04.1\nspec: 1.2.1\n\
                                      go: go1.23.1\nlibseccomp: 2.5.5\n";
    const UPSTREAM_1_3_6: &str = "runc version 1.3.6\ncommit: v1.3.6-0-g0123abcd\n\
                                  spec: 1.2.1\ngo: go1.24.11\nlibseccomp: 2.5.6\n";
    const UPSTREAM_1_4_1: &str = "runc version 1.4.1\ncommit: v1.4.1-0-g0123abcd\n\
                                  spec: 1.3.0\ngo: go1.25.5\nlibseccomp: 2.6.0\n";
    const UPSTREAM_1_4_2: &str = "runc version 1.4.2\ncommit: v1.4.2-0-g0123abcd\n\
                                  spec: 1.3.0\ngo: go1.25.6\nlibseccomp: 2.6.0\n";

    #[test]
    fn parses_real_runc_version_output() {
        assert_eq!(
            RuncVersion::parse(UBUNTU_NOBLE_1_1_12),
            Some(version(1, 1, 12))
        );
        assert_eq!(RuncVersion::parse(UPSTREAM_1_3_4), Some(version(1, 3, 4)));
        assert_eq!(
            RuncVersion::parse(UBUNTU_NOBLE_1_3_4),
            Some(version(1, 3, 4))
        );
        assert_eq!(RuncVersion::parse(UPSTREAM_1_3_6), Some(version(1, 3, 6)));
        assert_eq!(RuncVersion::parse(UPSTREAM_1_4_1), Some(version(1, 4, 1)));
        assert_eq!(RuncVersion::parse(UPSTREAM_1_4_2), Some(version(1, 4, 2)));
    }

    #[test]
    fn parses_the_first_line_bun_keeps_and_distribution_suffixes() {
        assert_eq!(
            RuncVersion::parse("runc version 1.3.4"),
            Some(version(1, 3, 4))
        );
        assert_eq!(
            RuncVersion::parse("runc version 1.3.3+ds1-2ubuntu1"),
            Some(version(1, 3, 3))
        );
        assert_eq!(
            RuncVersion::parse("runc version 1.4.0-rc.3"),
            Some(version(1, 4, 0))
        );
        assert_eq!(
            RuncVersion::parse("\n  runc version 1.4.0\n"),
            Some(version(1, 4, 0))
        );
    }

    #[test]
    fn refuses_output_that_is_not_runcs() {
        for garbage in [
            "",
            "\n\n",
            "crun version 1.19",
            "container CLI version 0.6.0",
            "runc version",
            "runc version 1.3",
            "runc version one.two.three",
            "runc version 1.x.4",
            "runc version 1.3.x",
            "spec: 1.2.1\nrunc version 1.3.4",
        ] {
            assert_eq!(RuncVersion::parse(garbage), None, "{garbage:?}");
        }
    }

    #[test]
    fn only_1_3_0_to_1_3_5_and_1_4_0_to_1_4_1_miss_fast_exec_exits() {
        for affected in [
            version(1, 3, 0),
            version(1, 3, 4),
            version(1, 3, 5),
            version(1, 4, 0),
            version(1, 4, 1),
        ] {
            assert!(affected.misses_fast_exec_exits(), "{affected}");
        }
        for fixed in [
            version(1, 1, 12),
            version(1, 2, 8),
            version(1, 3, 6),
            version(1, 3, 7),
            version(1, 4, 2),
            version(1, 5, 0),
            version(2, 3, 0),
            version(0, 3, 4),
        ] {
            assert!(!fixed.misses_fast_exec_exits(), "{fixed}");
        }
    }

    #[test]
    fn the_note_names_the_version_the_issue_and_the_fixed_releases() {
        assert_eq!(
            fast_exec_exit_note(UBUNTU_NOBLE_1_3_4).as_deref(),
            Some(
                "runc 1.3.4 can miss a fast exec's exit (runc#5208, \
                 https://github.com/opencontainers/runc/issues/5208); Reliaburger works \
                 around it; upgrade to runc 1.3.6 or 1.4.2 (or later) when your distro ships it"
            )
        );
        assert!(
            fast_exec_exit_note("runc version 1.4.1")
                .is_some_and(|note| note.starts_with("runc 1.4.1 can miss"))
        );
    }

    /// The runc the appliance image builds (#2909): `RUNC_VERSION=` in the
    /// image's `mkosi.conf`.
    fn appliance_runc_pin() -> &'static str {
        include_str!("../../image/mkosi.conf")
            .lines()
            .find_map(|line| line.trim().strip_prefix("RUNC_VERSION="))
            .expect("image/mkosi.conf pins RUNC_VERSION")
    }

    #[test]
    fn the_appliance_s_own_runc_parses_as_its_pin_and_needs_no_note() {
        let pin = appliance_runc_pin();
        // `runc --version` as image/mkosi.build.chroot builds it: the tag
        // as its commit, Ubuntu's Go and the image's libseccomp.
        let built = format!(
            "runc version {pin}\ncommit: v{pin}\nspec: 1.3.0\ngo: go1.26.0\nlibseccomp: 2.6.0\n"
        );
        let version = RuncVersion::parse(&built).expect("the appliance's runc parses");
        assert_eq!(version.to_string(), pin);
        // What Bun keeps and `relish wtf` reads is the first line.
        assert_eq!(
            RuncVersion::parse(&format!("runc version {pin}")),
            Some(version)
        );
        assert!(!version.misses_fast_exec_exits(), "{pin}");
        assert_eq!(fast_exec_exit_note(&built), None);
    }

    #[test]
    fn no_note_for_a_fixed_or_unknown_runc() {
        assert_eq!(fast_exec_exit_note(UPSTREAM_1_3_6), None);
        assert_eq!(fast_exec_exit_note(UPSTREAM_1_4_2), None);
        assert_eq!(fast_exec_exit_note(UBUNTU_NOBLE_1_1_12), None);
        assert_eq!(fast_exec_exit_note("not runc at all"), None);
    }
}
