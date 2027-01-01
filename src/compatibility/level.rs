//! One format level, the range of levels a binary speaks, and the rules
//! that decide who may talk to whom and which data a binary may open.
//!
//! This is the replacement for the `protocol` and `state` pair in
//! [`super::CURRENT`] (#3404). Nothing calls it yet: the pair still guards
//! every channel, and the checks move over one channel at a time.
//!
//! Every rule here takes the binary's range as an argument. There is no
//! global to read it from, so a test can run a node that speaks level 1
//! beside one that speaks 1 and 2, and no flag can talk a release build
//! into claiming a level it can't speak.
// TODO(#3404): wire these rules into the checks that compare the pair today.

use std::fmt;

use super::POLICY_URL;

/// A format level: one number for everything a release sends between nodes
/// or writes to disk. A release that changes any of those formats raises it
/// by one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct FormatLevel(u32);

impl FormatLevel {
    /// The level numbered `level`.
    pub const fn new(level: u32) -> Self {
        Self(level)
    }

    /// The level's number.
    pub const fn get(self) -> u32 {
        self.0
    }
}

impl fmt::Display for FormatLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// The levels *this* binary speaks: its own and, at most, the one before.
///
/// Two is the limit because an upgrade goes one release at a time: a binary
/// reads what the previous release wrote, and nothing older. The limit is
/// ours to keep, not ours to enforce on others: what another side says it
/// speaks is a [`StatedRange`], which may be any width.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FormatRange {
    oldest: FormatLevel,
    newest: FormatLevel,
}

/// A range that can't be built.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum FormatRangeError {
    /// The oldest level is above the newest.
    #[error("format range is backwards: oldest level {oldest} is above newest level {newest}")]
    Backwards {
        /// The level given as the oldest.
        oldest: FormatLevel,
        /// The level given as the newest.
        newest: FormatLevel,
    },
    /// This binary's own range holds more than [`FormatRange::MAX_LEVELS`]
    /// levels. A [`StatedRange`] is never refused for this.
    #[error(
        "format range {oldest} to {newest} is wider than {} levels: \
         a binary speaks its own level and the one before",
        FormatRange::MAX_LEVELS
    )]
    TooWide {
        /// The level given as the oldest.
        oldest: FormatLevel,
        /// The level given as the newest.
        newest: FormatLevel,
    },
}

impl FormatRange {
    /// The most levels this binary may speak.
    pub const MAX_LEVELS: u32 = 2;

    /// The range of a binary that speaks `level` and nothing else.
    pub const fn only(level: FormatLevel) -> Self {
        Self {
            oldest: level,
            newest: level,
        }
    }

    /// The range from `oldest` to `newest`, both included. Refuses a range
    /// that runs backwards or holds more than [`Self::MAX_LEVELS`] levels.
    pub fn new(oldest: FormatLevel, newest: FormatLevel) -> Result<Self, FormatRangeError> {
        if oldest > newest {
            return Err(FormatRangeError::Backwards { oldest, newest });
        }
        // No underflow: `newest` is at least `oldest` by now.
        if newest.get() - oldest.get() >= Self::MAX_LEVELS {
            return Err(FormatRangeError::TooWide { oldest, newest });
        }
        Ok(Self { oldest, newest })
    }

    /// The oldest level this range reads.
    pub const fn oldest(self) -> FormatLevel {
        self.oldest
    }

    /// The newest level this range reads and writes.
    pub const fn newest(self) -> FormatLevel {
        self.newest
    }

    /// Whether a binary with this range speaks `level`.
    pub fn contains(self, level: FormatLevel) -> bool {
        self.oldest <= level && level <= self.newest
    }

    /// Whether this range and `other` have a level in common.
    pub fn overlaps(self, other: impl Into<StatedRange>) -> bool {
        StatedRange::from(self).overlaps(other.into())
    }
}

impl fmt::Display for FormatRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        StatedRange::from(*self).fmt(f)
    }
}

/// The levels another side says it speaks, as read from a message or a
/// candidate binary's answer.
///
/// It's a separate type from [`FormatRange`] so the two can't be mixed up:
/// our own range is held to two levels, and a stated one isn't. A later
/// release may choose to read three levels back. If a 1.0 node refused it
/// for saying so, no later release could put that right, because the
/// refusing is done by the old binary. So the only stated range that's
/// refused is one that runs backwards, which no honest binary sends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatedRange {
    oldest: FormatLevel,
    newest: FormatLevel,
}

impl StatedRange {
    /// The range from `oldest` to `newest`, both included, however many
    /// levels that is. Refuses only a range that runs backwards.
    pub fn new(oldest: FormatLevel, newest: FormatLevel) -> Result<Self, FormatRangeError> {
        if oldest > newest {
            return Err(FormatRangeError::Backwards { oldest, newest });
        }
        Ok(Self { oldest, newest })
    }

    /// The oldest level the other side reads.
    pub const fn oldest(self) -> FormatLevel {
        self.oldest
    }

    /// The newest level the other side reads and writes.
    pub const fn newest(self) -> FormatLevel {
        self.newest
    }

    /// Whether the other side speaks `level`.
    pub fn contains(self, level: FormatLevel) -> bool {
        self.oldest <= level && level <= self.newest
    }

    /// Whether this range and `other` have a level in common.
    pub fn overlaps(self, other: Self) -> bool {
        self.oldest <= other.newest && other.oldest <= self.newest
    }
}

/// What this binary speaks is also what it states to others.
impl From<FormatRange> for StatedRange {
    fn from(range: FormatRange) -> Self {
        Self {
            oldest: range.oldest,
            newest: range.newest,
        }
    }
}

impl fmt::Display for StatedRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.oldest == self.newest {
            write!(f, "level {}", self.oldest)
        } else {
            write!(f, "levels {} to {}", self.oldest, self.newest)
        }
    }
}

/// A side of a refused exchange, as the remedy names it.
#[derive(Clone, Copy)]
enum Side {
    Ours,
    Theirs,
}

impl Side {
    fn name(self) -> &'static str {
        match self {
            Side::Ours => "this node",
            Side::Theirs => "the other side",
        }
    }
}

/// What the side that speaks `range` has to do about a cluster at level
/// `active`, or `None` if it speaks that level.
fn remedy_for(side: Side, range: StatedRange, active: FormatLevel) -> Option<String> {
    let name = side.name();
    if range.newest() < active {
        Some(format!(
            "upgrade {name} to a release that speaks level {active}"
        ))
    } else if range.oldest() > active {
        Some(format!(
            "{name} skipped a release, so run one that speaks level {active} there and \
             upgrade one release at a time"
        ))
    } else {
        None
    }
}

/// What to do when a side doesn't speak the active level: the other side's
/// part first, then this node's.
fn active_remedy(ours: FormatRange, theirs: StatedRange, active: FormatLevel) -> String {
    let remedies: Vec<String> = [(Side::Theirs, theirs), (Side::Ours, ours.into())]
        .into_iter()
        .filter_map(|(side, range)| remedy_for(side, range, active))
        .collect();
    remedies.join(", and ")
}

/// Which side is behind when two ranges share no level.
fn behind(ours: FormatRange, theirs: StatedRange) -> Side {
    if theirs.newest() < ours.oldest() {
        Side::Theirs
    } else {
        Side::Ours
    }
}

/// What to do about a data directory stamped at a level outside `ours`.
fn stamp_remedy(ours: FormatRange, found: FormatLevel) -> String {
    if found < ours.oldest() {
        format!(
            "this binary is too new for this data, so start from a release that speaks \
             level {found} and upgrade one release at a time"
        )
    } else {
        "this binary is too old for this data, so run the release that wrote it, or a newer one"
            .to_string()
    }
}

/// Why two sides may not talk, or why a binary may not open some data.
///
/// Like [`super::CompatibilityError`], every message leads with what was
/// found and what this binary speaks, then says what to do, then links the
/// policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum FormatRefusal {
    /// The cluster's active level is known, and a side doesn't speak it.
    #[error(
        "incompatible format levels: the other side speaks {theirs}, this binary speaks {ours}, \
         and the cluster is at level {active}: {}. See {POLICY_URL}",
        active_remedy(*.ours, *.theirs, *.active)
    )]
    OutsideActive {
        /// The range this binary speaks.
        ours: FormatRange,
        /// The range the other side stated.
        theirs: StatedRange,
        /// The level the council has activated.
        active: FormatLevel,
    },
    /// The active level isn't known yet, and the sides share no level.
    #[error(
        "no format level in common: the other side speaks {theirs}, this binary speaks {ours}: \
         {} is too far behind, so upgrade it one release at a time. See {POLICY_URL}",
        behind(*.ours, *.theirs).name()
    )]
    NoLevelInCommon {
        /// The range this binary speaks.
        ours: FormatRange,
        /// The range the other side stated.
        theirs: StatedRange,
    },
    /// The other side stated no levels at all: a release from before 1.0.
    #[error(
        "no format levels stated: the other side is a release from before 1.0, this binary \
         speaks {ours}: releases before 1.0 don't upgrade in place, so move its apps to a \
         cluster on this release. See {POLICY_URL}"
    )]
    NoLevelsStated {
        /// The range this binary speaks.
        ours: FormatRange,
    },
    /// A data directory's stamp records a level this binary doesn't speak.
    #[error(
        "incompatible state format: found level {found}, this binary speaks {ours}: {}. \
         See {POLICY_URL}",
        stamp_remedy(*.ours, *.found)
    )]
    StampOutside {
        /// The range this binary speaks.
        ours: FormatRange,
        /// The level the stamp records.
        found: FormatLevel,
    },
    /// A council backup was written at a level this binary doesn't speak.
    #[error(
        "incompatible council backup: found level {found}, this binary speaks {ours}: \
         restore it with a release that speaks level {found}, and upgrade from there one \
         release at a time. See {POLICY_URL}"
    )]
    BackupOutside {
        /// The range this binary speaks.
        ours: FormatRange,
        /// The level the backup records.
        found: FormatLevel,
    },
}

/// Whether a binary that speaks `ours` may talk to a side that says it
/// speaks `theirs`.
///
/// The other side's range may be any width: only the levels in it matter,
/// never how many there are.
///
/// With the cluster's `active` level known, both ranges must contain it:
/// that's the level both sides write. Before a node knows it (a join, a
/// first contact), pass `None`, and a level in common is enough.
pub fn accept_peer(
    ours: FormatRange,
    theirs: StatedRange,
    active: Option<FormatLevel>,
) -> Result<(), FormatRefusal> {
    match active {
        Some(active) if ours.contains(active) && theirs.contains(active) => Ok(()),
        Some(active) => Err(FormatRefusal::OutsideActive {
            ours,
            theirs,
            active,
        }),
        None if ours.overlaps(theirs) => Ok(()),
        None => Err(FormatRefusal::NoLevelInCommon { ours, theirs }),
    }
}

/// Whether a binary that speaks `ours` may open a data directory stamped
/// at level `found`: only a level inside its range.
///
/// The stamp is the highest level anything in the directory may have been
/// written at. A node raises it before it writes the first byte at a new
/// level and never lowers it, so a binary that speaks the stamp's level can
/// read everything there.
pub fn accept_stamp(ours: FormatRange, found: FormatLevel) -> Result<(), FormatRefusal> {
    if ours.contains(found) {
        Ok(())
    } else {
        Err(FormatRefusal::StampOutside { ours, found })
    }
}

/// Whether a binary that speaks `ours` may restore a council backup written
/// at level `found`: only a level inside its range.
pub fn accept_backup(ours: FormatRange, found: FormatLevel) -> Result<(), FormatRefusal> {
    if ours.contains(found) {
        Ok(())
    } else {
        Err(FormatRefusal::BackupOutside { ours, found })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn level(number: u32) -> FormatLevel {
        FormatLevel::new(number)
    }

    fn range(oldest: u32, newest: u32) -> FormatRange {
        FormatRange::new(level(oldest), level(newest)).unwrap()
    }

    /// A range another side stated, which may be any width.
    fn stated(oldest: u32, newest: u32) -> StatedRange {
        StatedRange::new(level(oldest), level(newest)).unwrap()
    }

    const ONE: FormatRange = FormatRange::only(FormatLevel::new(1));

    #[test]
    fn a_range_holds_one_level_or_two() {
        assert_eq!(range(1, 1), ONE);
        let both = range(1, 2);
        assert_eq!(both.oldest(), level(1));
        assert_eq!(both.newest(), level(2));
        assert!(both.contains(level(1)));
        assert!(both.contains(level(2)));
        assert!(!both.contains(level(0)));
        assert!(!both.contains(level(3)));
    }

    #[test]
    fn a_range_wider_than_two_levels_is_refused() {
        assert_eq!(
            FormatRange::new(level(1), level(3)),
            Err(FormatRangeError::TooWide {
                oldest: level(1),
                newest: level(3),
            })
        );
        assert_eq!(
            FormatRange::new(level(0), level(u32::MAX)),
            Err(FormatRangeError::TooWide {
                oldest: level(0),
                newest: level(u32::MAX),
            })
        );
    }

    /// The two-level limit is this binary's own. What another side states
    /// is its business: a later release may read further back, and a 1.0
    /// node that refused it for that could never be repaired.
    #[test]
    fn a_stated_range_may_be_any_width() {
        let wide = stated(1, 3);
        assert_eq!(wide.oldest(), level(1));
        assert_eq!(wide.newest(), level(3));
        for inside in 1..=3 {
            assert!(wide.contains(level(inside)));
        }
        assert!(!wide.contains(level(0)));
        assert!(!wide.contains(level(4)));
        let everything = stated(0, u32::MAX);
        assert!(everything.contains(level(0)));
        assert!(everything.contains(level(u32::MAX)));
        assert_eq!(wide.to_string(), "levels 1 to 3");
        assert_eq!(stated(2, 2).to_string(), "level 2");
    }

    #[test]
    fn a_stated_range_is_refused_only_when_backwards() {
        assert_eq!(
            StatedRange::new(level(3), level(1)),
            Err(FormatRangeError::Backwards {
                oldest: level(3),
                newest: level(1),
            })
        );
    }

    #[test]
    fn this_binary_s_range_reads_the_same_when_stated() {
        let ours = StatedRange::from(range(1, 2));
        assert_eq!(ours, stated(1, 2));
        assert_eq!(StatedRange::from(ONE), stated(1, 1));
    }

    #[test]
    fn a_backwards_range_is_refused() {
        assert_eq!(
            FormatRange::new(level(2), level(1)),
            Err(FormatRangeError::Backwards {
                oldest: level(2),
                newest: level(1),
            })
        );
    }

    #[test]
    fn the_last_level_there_is_still_makes_a_range() {
        let last = range(u32::MAX - 1, u32::MAX);
        assert!(last.contains(level(u32::MAX)));
        assert!(last.overlaps(FormatRange::only(level(u32::MAX))));
        assert!(!last.overlaps(range(0, 1)));
    }

    #[test]
    fn ranges_overlap_when_they_share_a_level() {
        assert!(range(1, 2).overlaps(range(2, 3)));
        assert!(range(2, 3).overlaps(range(1, 2)));
        assert!(range(1, 2).overlaps(ONE));
        assert!(!range(1, 2).overlaps(range(3, 4)));
        assert!(!range(3, 4).overlaps(range(1, 2)));
    }

    #[test]
    fn a_range_reads_as_its_levels() {
        assert_eq!(ONE.to_string(), "level 1");
        assert_eq!(range(1, 2).to_string(), "levels 1 to 2");
        assert_eq!(level(7).to_string(), "7");
    }

    /// The issue's first case: during an upgrade, before activation, the
    /// new binary and the old one work together.
    #[test]
    fn a_node_that_speaks_1_to_2_and_one_that_speaks_1_accept_each_other_at_active_1() {
        assert_eq!(accept_peer(range(1, 2), ONE.into(), Some(level(1))), Ok(()));
        assert_eq!(accept_peer(ONE, range(1, 2).into(), Some(level(1))), Ok(()));
    }

    /// The issue's second case: after activation, a node left on the old
    /// release is refused, whichever side does the checking.
    #[test]
    fn at_active_2_a_node_that_speaks_only_1_is_refused() {
        assert_eq!(
            accept_peer(range(1, 2), ONE.into(), Some(level(2))),
            Err(FormatRefusal::OutsideActive {
                ours: range(1, 2),
                theirs: ONE.into(),
                active: level(2),
            })
        );
        assert_eq!(
            accept_peer(ONE, range(1, 2).into(), Some(level(2))),
            Err(FormatRefusal::OutsideActive {
                ours: ONE,
                theirs: range(1, 2).into(),
                active: level(2),
            })
        );
    }

    /// A later release that reads three levels back still speaks the
    /// cluster's level. Its width is no reason to refuse it.
    #[test]
    fn a_peer_that_states_three_levels_is_accepted_at_an_active_level_both_speak() {
        assert_eq!(accept_peer(ONE, stated(1, 3), Some(level(1))), Ok(()));
        assert_eq!(
            accept_peer(range(1, 2), stated(1, 3), Some(level(2))),
            Ok(())
        );
        assert_eq!(
            accept_peer(range(2, 3), stated(0, 9), Some(level(3))),
            Ok(())
        );
    }

    #[test]
    fn a_wide_peer_is_still_refused_at_an_active_level_one_side_cannot_speak() {
        // It speaks 2, 3 and 4; the cluster still writes 1.
        assert_eq!(
            accept_peer(range(1, 2), stated(2, 4), Some(level(1))),
            Err(FormatRefusal::OutsideActive {
                ours: range(1, 2),
                theirs: stated(2, 4),
                active: level(1),
            })
        );
        // It speaks the cluster's level 3, and this binary doesn't.
        let message = accept_peer(ONE, stated(1, 3), Some(level(3)))
            .unwrap_err()
            .to_string();
        assert_eq!(
            body(&message),
            "incompatible format levels: the other side speaks levels 1 to 3, this binary \
             speaks level 1, and the cluster is at level 3: upgrade this node to a release \
             that speaks level 3"
        );
    }

    #[test]
    fn before_the_active_level_is_known_a_wide_peer_needs_only_a_level_in_common() {
        assert_eq!(accept_peer(ONE, stated(1, 3), None), Ok(()));
        assert_eq!(accept_peer(range(2, 3), stated(0, 2), None), Ok(()));
        assert_eq!(accept_peer(ONE, stated(0, u32::MAX), None), Ok(()));
        assert_eq!(
            accept_peer(ONE, stated(2, 5), None),
            Err(FormatRefusal::NoLevelInCommon {
                ours: ONE,
                theirs: stated(2, 5),
            })
        );
    }

    #[test]
    fn a_level_in_common_is_not_enough_once_the_active_level_is_known() {
        // They share level 2, but the cluster still writes level 1, which
        // the other side can't read.
        assert_eq!(
            accept_peer(range(1, 2), range(2, 3).into(), Some(level(1))),
            Err(FormatRefusal::OutsideActive {
                ours: range(1, 2),
                theirs: range(2, 3).into(),
                active: level(1),
            })
        );
    }

    #[test]
    fn before_the_active_level_is_known_a_level_in_common_is_enough() {
        assert_eq!(accept_peer(range(1, 2), ONE.into(), None), Ok(()));
        assert_eq!(accept_peer(ONE, range(1, 2).into(), None), Ok(()));
        assert_eq!(accept_peer(range(1, 2), range(2, 3).into(), None), Ok(()));
    }

    #[test]
    fn before_the_active_level_is_known_no_level_in_common_is_refused() {
        assert_eq!(
            accept_peer(range(3, 4), range(1, 2).into(), None),
            Err(FormatRefusal::NoLevelInCommon {
                ours: range(3, 4),
                theirs: range(1, 2).into(),
            })
        );
        assert_eq!(
            accept_peer(ONE, range(2, 3).into(), None),
            Err(FormatRefusal::NoLevelInCommon {
                ours: ONE,
                theirs: range(2, 3).into(),
            })
        );
    }

    /// The issue's third case.
    #[test]
    fn a_stamp_inside_the_range_opens_and_one_outside_is_refused() {
        assert_eq!(accept_stamp(range(2, 3), level(2)), Ok(()));
        assert_eq!(accept_stamp(range(2, 3), level(3)), Ok(()));
        assert_eq!(
            accept_stamp(range(2, 3), level(1)),
            Err(FormatRefusal::StampOutside {
                ours: range(2, 3),
                found: level(1),
            })
        );
        assert_eq!(
            accept_stamp(range(2, 3), level(4)),
            Err(FormatRefusal::StampOutside {
                ours: range(2, 3),
                found: level(4),
            })
        );
    }

    #[test]
    fn a_backup_inside_the_range_restores_and_one_outside_is_refused() {
        assert_eq!(accept_backup(range(2, 3), level(2)), Ok(()));
        assert_eq!(accept_backup(range(2, 3), level(3)), Ok(()));
        for outside in [1, 4] {
            assert_eq!(
                accept_backup(range(2, 3), level(outside)),
                Err(FormatRefusal::BackupOutside {
                    ours: range(2, 3),
                    found: level(outside),
                })
            );
        }
    }

    /// One lowercase line that ends with the policy link, as the pair's
    /// refusals do. The caller adds where it happened.
    fn assert_reads_as_a_refusal(message: &str) {
        assert!(
            message.starts_with(|first: char| first.is_ascii_lowercase()),
            "{message}"
        );
        assert!(!message.contains('\n'), "{message}");
        assert!(
            message.ends_with(&format!(". See {POLICY_URL}")),
            "{message}"
        );
    }

    /// The message without the policy link.
    fn body(message: &str) -> &str {
        message
            .strip_suffix(&format!(". See {POLICY_URL}"))
            .unwrap_or_else(|| panic!("no policy link in {message:?}"))
    }

    #[test]
    fn a_peer_behind_the_active_level_is_told_to_upgrade() {
        let message = accept_peer(range(1, 2), ONE.into(), Some(level(2)))
            .unwrap_err()
            .to_string();
        assert_eq!(
            body(&message),
            "incompatible format levels: the other side speaks level 1, this binary speaks \
             levels 1 to 2, and the cluster is at level 2: upgrade the other side to a \
             release that speaks level 2"
        );
        assert_reads_as_a_refusal(&message);
    }

    #[test]
    fn this_binary_behind_the_active_level_is_told_to_upgrade() {
        let message = accept_peer(ONE, range(1, 2).into(), Some(level(2)))
            .unwrap_err()
            .to_string();
        assert_eq!(
            body(&message),
            "incompatible format levels: the other side speaks levels 1 to 2, this binary \
             speaks level 1, and the cluster is at level 2: upgrade this node to a release \
             that speaks level 2"
        );
        assert_reads_as_a_refusal(&message);
    }

    #[test]
    fn a_side_ahead_of_the_active_level_is_told_to_go_one_release_at_a_time() {
        let message = accept_peer(range(1, 2), range(2, 3).into(), Some(level(1)))
            .unwrap_err()
            .to_string();
        assert_eq!(
            body(&message),
            "incompatible format levels: the other side speaks levels 2 to 3, this binary \
             speaks levels 1 to 2, and the cluster is at level 1: the other side skipped a \
             release, so run one that speaks level 1 there and upgrade one release at a time"
        );
        assert_reads_as_a_refusal(&message);

        let message = accept_peer(range(2, 3), range(1, 2).into(), Some(level(1)))
            .unwrap_err()
            .to_string();
        assert!(
            body(&message).ends_with(
                ": this node skipped a release, so run one that speaks level 1 there and \
                 upgrade one release at a time"
            ),
            "{message}"
        );
    }

    #[test]
    fn when_neither_side_speaks_the_active_level_both_are_told() {
        let message = accept_peer(ONE, ONE.into(), Some(level(2)))
            .unwrap_err()
            .to_string();
        assert!(
            body(&message).ends_with(
                ": upgrade the other side to a release that speaks level 2, and upgrade this \
                 node to a release that speaks level 2"
            ),
            "{message}"
        );
        assert_reads_as_a_refusal(&message);
    }

    #[test]
    fn no_level_in_common_names_both_ranges_and_the_side_to_upgrade() {
        let message = accept_peer(range(3, 4), range(1, 2).into(), None)
            .unwrap_err()
            .to_string();
        assert_eq!(
            body(&message),
            "no format level in common: the other side speaks levels 1 to 2, this binary \
             speaks levels 3 to 4: the other side is too far behind, so upgrade it one \
             release at a time"
        );
        assert_reads_as_a_refusal(&message);

        let message = accept_peer(range(1, 2), range(3, 4).into(), None)
            .unwrap_err()
            .to_string();
        assert!(
            body(&message)
                .ends_with(": this node is too far behind, so upgrade it one release at a time"),
            "{message}"
        );
    }

    #[test]
    fn a_side_that_states_no_levels_is_named_as_older_than_1_0() {
        let message = FormatRefusal::NoLevelsStated { ours: ONE }.to_string();
        assert_eq!(
            body(&message),
            "no format levels stated: the other side is a release from before 1.0, this \
             binary speaks level 1: releases before 1.0 don't upgrade in place, so move its \
             apps to a cluster on this release"
        );
        assert_reads_as_a_refusal(&message);
    }

    #[test]
    fn a_stamp_refusal_names_the_level_found_the_range_and_the_way_out() {
        let older = accept_stamp(range(3, 4), level(1)).unwrap_err().to_string();
        assert_eq!(
            body(&older),
            "incompatible state format: found level 1, this binary speaks levels 3 to 4: \
             this binary is too new for this data, so start from a release that speaks \
             level 1 and upgrade one release at a time"
        );
        assert_reads_as_a_refusal(&older);

        let newer = accept_stamp(ONE, level(2)).unwrap_err().to_string();
        assert_eq!(
            body(&newer),
            "incompatible state format: found level 2, this binary speaks level 1: this \
             binary is too old for this data, so run the release that wrote it, or a newer one"
        );
        assert_reads_as_a_refusal(&newer);
    }

    #[test]
    fn a_backup_refusal_names_the_level_found_the_range_and_the_way_out() {
        let message = accept_backup(range(3, 4), level(2))
            .unwrap_err()
            .to_string();
        assert_eq!(
            body(&message),
            "incompatible council backup: found level 2, this binary speaks levels 3 to 4: \
             restore it with a release that speaks level 2, and upgrade from there one \
             release at a time"
        );
        assert_reads_as_a_refusal(&message);
    }

    #[test]
    fn a_refused_range_says_why() {
        assert_eq!(
            FormatRange::new(level(1), level(3))
                .unwrap_err()
                .to_string(),
            "format range 1 to 3 is wider than 2 levels: a binary speaks its own level and \
             the one before"
        );
        assert_eq!(
            FormatRange::new(level(2), level(1))
                .unwrap_err()
                .to_string(),
            "format range is backwards: oldest level 2 is above newest level 1"
        );
    }

    mod properties {
        use proptest::prelude::*;

        use super::*;

        /// Levels near each other, so ranges meet often, and the top of
        /// `u32`, where the arithmetic could wrap.
        fn any_level() -> impl Strategy<Value = FormatLevel> {
            prop_oneof![
                8 => 0u32..8,
                1 => (u32::MAX - 3)..=u32::MAX,
            ]
            .prop_map(FormatLevel::new)
        }

        /// A range a binary may claim: one level, or two next to each other.
        fn any_range() -> impl Strategy<Value = FormatRange> {
            (any_level(), any::<bool>()).prop_map(|(oldest, two)| {
                let newest = if two {
                    FormatLevel::new(oldest.get().saturating_add(1))
                } else {
                    oldest
                };
                FormatRange::new(oldest, newest).unwrap()
            })
        }

        /// A range another side may state: any number of levels.
        fn any_stated() -> impl Strategy<Value = StatedRange> {
            (any_level(), 0u32..6).prop_map(|(oldest, more)| {
                let newest = FormatLevel::new(oldest.get().saturating_add(more));
                StatedRange::new(oldest, newest).unwrap()
            })
        }

        proptest! {
            /// A stated range is built from any two numbers that don't run
            /// backwards, however far apart.
            #[test]
            fn a_stated_range_is_built_from_any_forward_pair(oldest: u32, newest: u32) {
                let built = StatedRange::new(FormatLevel::new(oldest), FormatLevel::new(newest));
                prop_assert_eq!(built.is_ok(), oldest <= newest);
            }

            /// The constructor takes exactly the ranges of one or two
            /// levels, for any pair of numbers.
            #[test]
            fn a_range_is_built_only_from_one_or_two_levels(oldest: u32, newest: u32) {
                let built = FormatRange::new(FormatLevel::new(oldest), FormatLevel::new(newest));
                let levels = u64::from(newest)
                    .checked_sub(u64::from(oldest))
                    .map(|gap| gap + 1);
                prop_assert_eq!(
                    built.is_ok(),
                    matches!(levels, Some(count) if count <= u64::from(FormatRange::MAX_LEVELS))
                );
            }

            /// The same, where it matters: numbers next to each other.
            #[test]
            fn a_range_is_built_only_from_one_or_two_levels_nearby(
                oldest in any_level(),
                gap in 0u32..4,
                backwards: bool,
            ) {
                let other = FormatLevel::new(oldest.get().saturating_add(gap));
                let wanted = other.get() - oldest.get();
                let built = if backwards {
                    FormatRange::new(other, oldest)
                } else {
                    FormatRange::new(oldest, other)
                };
                let allowed = if backwards { wanted == 0 } else { wanted < FormatRange::MAX_LEVELS };
                prop_assert_eq!(built.is_ok(), allowed);
            }

            /// Both sides run the same rule on the same facts. If they
            /// could disagree, one would keep sending to a peer that drops
            /// everything it says.
            #[test]
            fn acceptance_is_symmetric(
                a in any_range(),
                b in any_range(),
                active in proptest::option::of(any_level()),
            ) {
                prop_assert_eq!(
                    accept_peer(a, b.into(), active).is_ok(),
                    accept_peer(b, a.into(), active).is_ok()
                );
            }

            /// Two nodes on one release always work together: before the
            /// active level is known, and at any level they speak.
            #[test]
            fn a_range_accepts_itself(a in any_range()) {
                prop_assert_eq!(accept_peer(a, a.into(), None), Ok(()));
                prop_assert_eq!(accept_peer(a, a.into(), Some(a.oldest())), Ok(()));
                prop_assert_eq!(accept_peer(a, a.into(), Some(a.newest())), Ok(()));
            }

            /// With the active level known, acceptance is exactly "both
            /// speak it", so a level outside either range always refuses.
            #[test]
            fn an_active_level_outside_either_range_refuses(
                a in any_range(),
                b in any_stated(),
                active in any_level(),
            ) {
                prop_assert_eq!(
                    accept_peer(a, b, Some(active)).is_ok(),
                    a.contains(active) && b.contains(active)
                );
            }

            /// Learning the active level can only narrow what was accepted
            /// before: a pair accepted at some level was accepted at first
            /// contact too, so no node is let in by knowing more.
            #[test]
            fn knowing_the_active_level_never_admits_more(
                a in any_range(),
                b in any_stated(),
                active in any_level(),
            ) {
                if accept_peer(a, b, Some(active)).is_ok() {
                    prop_assert_eq!(accept_peer(a, b, None), Ok(()));
                }
            }

            /// Before the active level is known, acceptance is exactly "a
            /// level in common".
            #[test]
            fn first_contact_needs_exactly_a_level_in_common(a in any_range(), b in any_stated()) {
                // `a` holds one level or two, so one of its ends is in `b`
                // exactly when they share a level, however wide `b` is.
                let shared = [a.oldest(), a.newest()]
                    .into_iter()
                    .any(|level| b.contains(level));
                prop_assert_eq!(b.overlaps(a.into()), shared);
                prop_assert_eq!(StatedRange::from(a).overlaps(b), shared);
                prop_assert_eq!(accept_peer(a, b, None).is_ok(), shared);
            }

            /// A stamp opens, and a backup restores, exactly when its level
            /// is in the range.
            #[test]
            fn stored_data_opens_exactly_inside_the_range(a in any_range(), found in any_level()) {
                let inside = a.oldest() <= found && found <= a.newest();
                prop_assert_eq!(a.contains(found), inside);
                prop_assert_eq!(accept_stamp(a, found).is_ok(), inside);
                prop_assert_eq!(accept_backup(a, found).is_ok(), inside);
            }

            /// Every refusal between two sides names the ranges it was
            /// given, says what to do and ends with the policy link.
            #[test]
            fn every_refusal_names_both_ranges(
                a in any_range(),
                b in any_stated(),
                active in proptest::option::of(any_level()),
            ) {
                if let Err(refusal) = accept_peer(a, b, active) {
                    let message = refusal.to_string();
                    prop_assert!(
                        message.contains(&format!("the other side speaks {b}, this binary speaks {a}")),
                        "{}", message
                    );
                    prop_assert!(message.contains("upgrade"), "{}", message);
                    prop_assert!(message.ends_with(&format!(". See {POLICY_URL}")), "{}", message);
                }
            }
        }
    }
}
