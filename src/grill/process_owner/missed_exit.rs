//! An exec helper's watch for a `runc exec` that missed its command's exit
//! (#2881).
//!
//! `runc exec` (without `-d`) is its command's parent and reaps it when
//! `SIGCHLD` arrives. runc 1.3.0 to 1.3.5 and 1.4.0 to 1.4.1 register for
//! `SIGCHLD` on a background goroutine, so a command that exits before that
//! registration lands loses its `SIGCHLD`, and runc waits for it for ever
//! ([runc#5208](https://github.com/opencontainers/runc/issues/5208), fixed in
//! 1.3.6 and 1.4.2). Ubuntu 24.04 ships 1.3.4. The command is left a zombie
//! under a live, idle runc, and the exec never answers.
//!
//! The exec helper owns runc as its child, so it can see that: a direct child
//! of runc that stays a zombie for [`GRACE`] has exited and runc missed it.
//! The kernel keeps a zombie's wait status in `/proc/<pid>/stat`, so the
//! helper reads the command's exit code there, kills runc, and answers with
//! that code and the output runc had already copied.
//!
//! The helper's own log goes when its directory does, so it also leaves a
//! [`MARKER`] there. The workload's owner sees it as the exec retires and
//! tells Bun in its answer, and Bun logs a line, so how often a node's runc
//! misses an exit shows in Bun's log (#2897).

use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

/// How long a command may stay a zombie under a live runc before the helper
/// decides runc missed its exit. runc reaps at once when it sees the signal,
/// so this only has to cover a busy host delaying runc's next turn.
pub(super) const GRACE: Duration = Duration::from_secs(2);

/// How often a helper watching `runc exec` looks at runc's children.
pub(super) const TICK: Duration = Duration::from_millis(250);

/// Exit statuses for a signal death are 128 plus the signal, as runc's own.
const SIGNAL_EXIT_OFFSET: i32 = 128;

/// Whether `command` is a foreground `runc exec`, the only command whose
/// zombie children the helper acts on. Any other program may leave a child
/// unreaped on purpose.
pub(super) fn is_runc_exec(command: &[String]) -> bool {
    let Some(program) = command.first() else {
        return false;
    };
    std::path::Path::new(program)
        .file_name()
        .is_some_and(|name| name == "runc")
        && command.iter().skip(1).any(|argument| argument == "exec")
        && !command
            .iter()
            .skip(1)
            .any(|argument| argument == "-d" || argument == "--detach")
}

/// One process as `/proc/<pid>/stat` describes it: the parts the watch uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Stat {
    /// The process's name, `comm`.
    pub(super) name: String,
    /// Its scheduler state: `Z` for a zombie.
    pub(super) state: char,
    /// Its wait status, as `waitpid` would report it: field 52, which the
    /// kernel fills in once the process has exited.
    pub(super) wait_status: Option<i32>,
}

/// Parse `/proc/<pid>/stat`. The name sits in parentheses and may hold spaces
/// or parentheses itself, so it ends at the last `)`.
// Only Linux has procfs to read; elsewhere just the tests use it.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(super) fn parse_stat(text: &str) -> Option<Stat> {
    let open = text.find('(')?;
    let close = text.rfind(')')?;
    let name = text.get(open + 1..close)?.to_string();
    // Fields from 3 (the state) on; the wait status is field 52.
    let fields: Vec<&str> = text.get(close + 1..)?.split_whitespace().collect();
    let state = fields.first()?.chars().next()?;
    let wait_status = fields.get(52 - 3).and_then(|value| value.parse().ok());
    Some(Stat {
        name,
        state,
        wait_status,
    })
}

/// The exit code a wait status stands for, as runc reports it: the code
/// for a normal exit, and 128 plus the signal for a signal death.
pub(super) fn exit_code(wait_status: i32) -> i32 {
    let signal = wait_status & 0x7f;
    if signal == 0 {
        (wait_status >> 8) & 0xff
    } else {
        SIGNAL_EXIT_OFFSET + signal
    }
}

/// Whether `stat` is the exec's command, exited and unreaped: a zombie that
/// isn't one of runc's own `runc:[N:…]` set-up stages.
fn exited_command(stat: &Stat) -> Option<i32> {
    (stat.state == 'Z' && !stat.name.starts_with("runc:["))
        .then_some(stat.wait_status)
        .flatten()
        .map(exit_code)
}

/// What the watch has seen of runc's command.
#[derive(Debug, Default)]
pub(super) struct Watch {
    /// The zombie, its exit code, and when it was first seen.
    seen: Option<(u32, i32, Instant)>,
    /// The exit code to record once the helper has killed runc for it.
    missed: Option<i32>,
}

/// What the helper should do after a look.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Verdict {
    /// Nothing is wrong yet.
    Wait,
    /// runc missed the exit of command `pid`, which exited with `exit_code`:
    /// kill runc.
    Missed { pid: u32, exit_code: i32 },
}

impl Watch {
    /// Look at runc's zombie children, given as `(pid, stat)`, at `now`.
    /// Says [`Verdict::Missed`] once, when the same zombie has stayed for
    /// [`GRACE`].
    pub(super) fn look(&mut self, zombies: &[(u32, Stat)], now: Instant) -> Verdict {
        if self.missed.is_some() {
            return Verdict::Wait;
        }
        let found = zombies
            .iter()
            .find_map(|(pid, stat)| exited_command(stat).map(|code| (*pid, code)));
        let Some((pid, code)) = found else {
            self.seen = None;
            return Verdict::Wait;
        };
        match self.seen {
            Some((seen, _, since)) if seen == pid => {
                if now.duration_since(since) < GRACE {
                    return Verdict::Wait;
                }
                self.missed = Some(code);
                Verdict::Missed {
                    pid,
                    exit_code: code,
                }
            }
            _ => {
                self.seen = Some((pid, code, now));
                Verdict::Wait
            }
        }
    }

    /// The command's exit code, once the helper has killed runc for missing
    /// it. It stands in for runc's own, which is the kill.
    pub(super) fn missed_exit(&self) -> Option<i32> {
        self.missed
    }
}

/// The file an exec helper leaves in its directory once it has answered for
/// a command runc missed.
const MARKER: &str = "runc-missed-exit";

/// Leave the [`MARKER`] in the helper's `directory`.
pub(super) fn record(directory: &Path) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(nix::libc::O_NOFOLLOW)
        .open(directory.join(MARKER))
        .map(drop)
}

/// Whether the helper that ran in `directory` answered for a command runc
/// missed.
pub(super) fn recorded(directory: &Path) -> bool {
    directory.join(MARKER).symlink_metadata().is_ok()
}

/// runc's direct children as procfs shows them now. A child that has gone
/// since the listing is skipped.
#[cfg(target_os = "linux")]
pub(super) fn children(runc: u32) -> Vec<(u32, Stat)> {
    super::exec::child_processes(runc)
        .into_iter()
        .filter_map(|pid| {
            let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
            Some((pid, parse_stat(&text)?))
        })
        .collect()
}

/// Without procfs there are no children to look at, and runc only runs on
/// Linux.
#[cfg(not(target_os = "linux"))]
pub(super) fn children(_runc: u32) -> Vec<(u32, Stat)> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(arguments: &[&str]) -> Vec<String> {
        arguments.iter().map(|value| value.to_string()).collect()
    }

    /// A `/proc/<pid>/stat` line for `name` in `state`, with `wait_status`
    /// as field 52.
    fn stat_line(pid: u32, name: &str, state: char, wait_status: i32) -> String {
        // Fields 4 to 51 are zeros; only their count matters here.
        let middle = vec!["0"; 51 - 3].join(" ");
        format!("{pid} ({name}) {state} {middle} {wait_status}\n")
    }

    #[test]
    fn a_recorded_missed_exit_is_seen_in_the_helpers_directory() {
        let directory = tempfile::tempdir().unwrap();
        assert!(!recorded(directory.path()));
        record(directory.path()).unwrap();
        assert!(recorded(directory.path()));
        // Recording twice is harmless.
        record(directory.path()).unwrap();
        assert!(recorded(directory.path()));
    }

    fn zombie(name: &str, wait_status: i32) -> Stat {
        Stat {
            name: name.to_string(),
            state: 'Z',
            wait_status: Some(wait_status),
        }
    }

    #[test]
    fn a_foreground_runc_exec_is_watched_and_other_commands_are_not() {
        assert!(is_runc_exec(&command(&[
            "runc", "--root", "/state", "exec", "--", "app", "true"
        ])));
        assert!(is_runc_exec(&command(&[
            "/usr/bin/runc",
            "exec",
            "--tty",
            "--",
            "app",
            "sh"
        ])));
        assert!(!is_runc_exec(&command(&[
            "runc", "exec", "-d", "app", "true"
        ])));
        assert!(!is_runc_exec(&command(&["runc", "run", "app"])));
        assert!(!is_runc_exec(&command(&["/bin/sh", "-c", "runc exec x"])));
        assert!(!is_runc_exec(&command(&["crun", "exec", "app", "true"])));
        assert!(!is_runc_exec(&[]));
    }

    #[test]
    fn a_stat_line_gives_the_name_state_and_wait_status() {
        let parsed = parse_stat(&stat_line(43756, "sh", 'Z', 3 << 8)).unwrap();
        assert_eq!(parsed, zombie("sh", 3 << 8));
        // A name may hold spaces and parentheses.
        let parsed = parse_stat(&stat_line(7, "a (b) c", 'S', 0)).unwrap();
        assert_eq!(parsed.name, "a (b) c");
        assert_eq!(parsed.state, 'S');
        // An old kernel's shorter line has no wait status.
        assert_eq!(
            parse_stat("7 (sh) Z 1 7 7").unwrap().wait_status,
            None,
            "a missing field 52 is no status, not a zero exit"
        );
        assert_eq!(parse_stat("garbage"), None);
    }

    #[test]
    fn a_wait_status_becomes_runcs_exit_code() {
        assert_eq!(exit_code(0), 0);
        assert_eq!(exit_code(3 << 8), 3);
        assert_eq!(exit_code(255 << 8), 255);
        // Killed by SIGKILL (9), and by SIGSEGV (11) with a core dump.
        assert_eq!(exit_code(9), 137);
        assert_eq!(exit_code(11 | 0x80), 139);
    }

    #[test]
    fn a_zombie_that_stays_for_the_grace_is_a_missed_exit() {
        let start = Instant::now();
        let mut watch = Watch::default();
        let zombies = [(43756, zombie("sh", 3 << 8))];
        assert_eq!(watch.look(&zombies, start), Verdict::Wait);
        assert_eq!(watch.look(&zombies, start + GRACE / 2), Verdict::Wait);
        assert_eq!(watch.missed_exit(), None);
        assert_eq!(
            watch.look(&zombies, start + GRACE),
            Verdict::Missed {
                pid: 43756,
                exit_code: 3
            }
        );
        assert_eq!(watch.missed_exit(), Some(3));
        // It says so once: runc is killed once.
        assert_eq!(watch.look(&zombies, start + GRACE * 2), Verdict::Wait);
        assert_eq!(watch.missed_exit(), Some(3));
    }

    #[test]
    fn a_zombie_runc_reaps_in_time_is_not_a_missed_exit() {
        let start = Instant::now();
        let mut watch = Watch::default();
        assert_eq!(watch.look(&[(10, zombie("sh", 0))], start), Verdict::Wait);
        // runc reaped it; a later zombie starts its own grace.
        assert_eq!(watch.look(&[], start + GRACE / 2), Verdict::Wait);
        assert_eq!(
            watch.look(&[(11, zombie("sh", 0))], start + GRACE),
            Verdict::Wait
        );
        assert_eq!(watch.missed_exit(), None);
    }

    #[test]
    fn runcs_own_set_up_stages_and_live_children_are_not_the_command() {
        let start = Instant::now();
        let mut watch = Watch::default();
        let children = [
            (5, zombie("runc:[1:CHILD]", 0)),
            (
                6,
                Stat {
                    name: "sh".into(),
                    state: 'S',
                    wait_status: Some(0),
                },
            ),
        ];
        assert_eq!(watch.look(&children, start), Verdict::Wait);
        assert_eq!(watch.look(&children, start + GRACE * 3), Verdict::Wait);
        assert_eq!(watch.missed_exit(), None);
    }
}
