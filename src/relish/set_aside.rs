//! `relish upgrade set-aside` and `relish os set-aside`: move a record a
//! node's Bun can't read out of its way (#3491, #3492).
//!
//! A node keeps its upgrade in flight in `upgrade/marker.json` and its OS
//! update in `os-update.json`. When Bun can't read one, it leaves the file
//! as it is and takes no upgrade (or OS update) while it's there. These
//! commands are the way out that needs no shell on the node: Bun moves the
//! file to a new name beside it, deletes nothing, and says where it went.

use std::fmt;

use serde::Serialize;

use crate::relish::RelishError;
use crate::relish::client::BunClient;
use crate::relish::output::{OutputFormat, print_output};
use crate::relish::volumes_cmd::{confirm, must_ask};

/// Which of a node's records to set aside.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Record {
    /// The self-upgrade marker, `upgrade/marker.json` in the data directory.
    UpgradeMarker,
    /// An appliance's saved OS update state, `os-update.json`.
    OsUpdateState,
}

impl Record {
    /// The record in words, as the prompt and the errors name it.
    fn words(self) -> &'static str {
        match self {
            Record::UpgradeMarker => "upgrade marker",
            Record::OsUpdateState => "saved OS update state",
        }
    }

    /// What the node takes again once the record is out of the way.
    fn takes_again(self) -> &'static str {
        match self {
            Record::UpgradeMarker => "upgrades",
            Record::OsUpdateState => "OS updates",
        }
    }
}

/// The set-aside as the confirmation's errors name it.
fn action(record: Record, node: &str) -> String {
    format!("set {node}'s {} aside", record.words())
}

/// The question asked before anything is moved.
pub fn prompt(record: Record, node: &str) -> String {
    let lost = match record {
        Record::UpgradeMarker => "Bun stops acting on whatever upgrade the file recorded",
        Record::OsUpdateState => {
            "if an OS update fell back on this node, only that file recorded it"
        }
    };
    format!(
        "Set aside the {} that {node} can't read? Bun moves the file to a new name beside it \
         and deletes nothing; {node} then takes {} again, and {lost}. [y/N] ",
        record.words(),
        record.takes_again()
    )
}

/// What the node did with the request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// It couldn't read the file, and moved it aside.
    Moved,
    /// It can read the file now, so it moved nothing and judged it.
    Reread,
}

/// What a set-aside did, as the node answered it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SetAsideReport {
    /// The node asked.
    pub node: String,
    /// Which record.
    pub record: Record,
    /// What the node did.
    pub outcome: Outcome,
    /// The file, as it was named.
    pub file: String,
    /// Where it is now, if it was moved; `null` if it wasn't.
    pub moved_to: Option<String>,
    /// Why Bun couldn't read it, if it was moved.
    pub reason: Option<String>,
    /// What the node reports now, after a re-read.
    pub state: Option<String>,
}

impl SetAsideReport {
    /// Read the node's answer: `{"outcome":"moved","file","moved_to",
    /// "reason"}`, or `{"outcome":"reread","file","state"}` with
    /// `moved_to` and `reason` `null`. An answer with no `outcome` is a
    /// move, and must name where the file went. Any other outcome is one
    /// this relish doesn't know, and is an error: relish can't say whether
    /// anything was moved, so it doesn't report a success.
    pub fn from_answer(
        node: &str,
        record: Record,
        answer: &serde_json::Value,
    ) -> Result<Self, RelishError> {
        let field = |name: &str| {
            answer[name].as_str().map(str::to_string).ok_or_else(|| {
                RelishError::Os(format!(
                    "{node} answered the set-aside without saying `{name}`, so relish can't \
                     tell what was moved: {answer}"
                ))
            })
        };
        let outcome = match &answer["outcome"] {
            serde_json::Value::Null => Outcome::Moved,
            serde_json::Value::String(outcome) if outcome == "moved" => Outcome::Moved,
            serde_json::Value::String(outcome) if outcome == "reread" => Outcome::Reread,
            other => {
                return Err(RelishError::Os(format!(
                    "{node} answered the set-aside with an outcome this relish doesn't know \
                     ({other}), so it can't tell whether anything was moved: {answer}"
                )));
            }
        };
        let (moved_to, reason, state) = match outcome {
            Outcome::Moved => (Some(field("moved_to")?), Some(field("reason")?), None),
            Outcome::Reread => (None, None, Some(field("state")?)),
        };
        Ok(Self {
            node: node.to_string(),
            record,
            outcome,
            file: field("file")?,
            moved_to,
            reason,
            state,
        })
    }
}

impl fmt::Display for SetAsideReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.outcome == Outcome::Reread {
            writeln!(
                f,
                "{}: nothing was moved. Bun can read {} now.",
                self.node, self.file
            )?;
            writeln!(
                f,
                "  It has judged the file as it does when it starts, and {} now reports {}.",
                self.node,
                self.state.as_deref().unwrap_or("?")
            )?;
            return writeln!(f, "  That is in the audit log as os.state_reread.");
        }
        writeln!(f, "{}: moved {}", self.node, self.file)?;
        writeln!(f, "  to {}", self.moved_to.as_deref().unwrap_or("?"))?;
        writeln!(
            f,
            "  Bun couldn't read it: {}",
            self.reason.as_deref().unwrap_or("?")
        )?;
        let next = match self.record {
            Record::UpgradeMarker => String::new(),
            Record::OsUpdateState => {
                " `relish os resume` carries on a rollout that paused there.".to_string()
            }
        };
        writeln!(
            f,
            "Nothing was deleted, and the move is in the audit log. {} takes {} again.{next}",
            self.node,
            self.record.takes_again()
        )
    }
}

/// `relish upgrade set-aside --node NODE` and `relish os set-aside --node
/// NODE`: ask `node` itself to move the record it can't read aside. The
/// node refuses if it can read the record, or has none.
pub async fn set_aside(
    record: Record,
    node: &str,
    yes: bool,
    output: OutputFormat,
) -> Result<(), RelishError> {
    use std::io::IsTerminal;
    let terminal = std::io::stdin().is_terminal();
    // Refuse before any request when there's no one to ask.
    let ask = must_ask(yes, output, terminal, &action(record, node))?;
    let client = BunClient::default_local();
    let nodes = client.nodes().await?;
    let Some(status) = nodes.iter().find(|status| status.node_id == node) else {
        return Err(RelishError::Os(format!("no node {node} in this cluster")));
    };
    // The node itself, as `relish os boot-logs --node` reaches it: the
    // file is on its disk, and the relay forwards no such request.
    let node_client = client.for_node(status)?;
    if ask {
        let (prompt, action) = (prompt(record, node), action(record, node));
        tokio::task::spawn_blocking(move || {
            confirm(&prompt, &action, std::io::stdin().lock(), std::io::stdout())
        })
        .await
        .map_err(|error| RelishError::Io(std::io::Error::other(error)))??;
    }
    let answer = match record {
        Record::UpgradeMarker => node_client.upgrade_marker_set_aside().await?,
        Record::OsUpdateState => node_client.os_state_set_aside().await?,
    };
    print_output(&SetAsideReport::from_answer(node, record, &answer)?, output)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer() -> serde_json::Value {
        serde_json::json!({
            "file": "/var/lib/reliaburger/os-update.json",
            "moved_to": "/var/lib/reliaburger/os-update.json.set-aside-20270102T101500Z",
            "reason": "no schema number (this Bun reads schema 1)",
        })
    }

    #[test]
    fn the_report_says_what_was_moved_where_and_why() {
        let report = SetAsideReport::from_answer("home-2", Record::OsUpdateState, &answer());
        assert_eq!(
            report.unwrap().to_string(),
            "home-2: moved /var/lib/reliaburger/os-update.json\n  \
             to /var/lib/reliaburger/os-update.json.set-aside-20270102T101500Z\n  \
             Bun couldn't read it: no schema number (this Bun reads schema 1)\n\
             Nothing was deleted, and the move is in the audit log. home-2 takes OS updates \
             again. `relish os resume` carries on a rollout that paused there.\n"
        );
        let marker = serde_json::json!({
            "file": "/var/lib/reliaburger/upgrade/marker.json",
            "moved_to": "/var/lib/reliaburger/upgrade/marker.json.set-aside-20270102T101500Z",
            "reason": "schema 2 (this Bun reads schema 1): unknown variant `Draining`",
        });
        let report = SetAsideReport::from_answer("w1", Record::UpgradeMarker, &marker);
        assert_eq!(
            report.unwrap().to_string(),
            "w1: moved /var/lib/reliaburger/upgrade/marker.json\n  \
             to /var/lib/reliaburger/upgrade/marker.json.set-aside-20270102T101500Z\n  \
             Bun couldn't read it: schema 2 (this Bun reads schema 1): unknown variant \
             `Draining`\n\
             Nothing was deleted, and the move is in the audit log. w1 takes upgrades again.\n"
        );
    }

    #[test]
    fn the_report_as_data_names_the_node_the_record_and_both_paths() {
        let report =
            SetAsideReport::from_answer("home-2", Record::OsUpdateState, &answer()).unwrap();
        assert_eq!(
            serde_json::to_value(&report).unwrap(),
            serde_json::json!({
                "node": "home-2",
                "record": "os_update_state",
                "outcome": "moved",
                "file": "/var/lib/reliaburger/os-update.json",
                "moved_to": "/var/lib/reliaburger/os-update.json.set-aside-20270102T101500Z",
                "reason": "no schema number (this Bun reads schema 1)",
                "state": null,
            })
        );
    }

    /// An answer that doesn't say where the file went is an error, never a
    /// "moved" with blanks in it.
    #[test]
    fn an_answer_without_the_new_name_is_an_error() {
        let error = SetAsideReport::from_answer(
            "w1",
            Record::UpgradeMarker,
            &serde_json::json!({ "file": "/x", "reason": "y" }),
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("without saying `moved_to`"),
            "{error}"
        );
    }

    fn reread() -> serde_json::Value {
        serde_json::json!({
            "outcome": "reread",
            "file": "/var/lib/reliaburger/os-update.json",
            "moved_to": null,
            "reason": null,
            "state": "failed",
        })
    }

    /// The node could read the file after all: the command succeeded, and
    /// says plainly that nothing was moved and what the node reports now.
    #[test]
    fn a_reread_is_reported_as_nothing_moved_with_the_state_now() {
        let report =
            SetAsideReport::from_answer("home-2", Record::OsUpdateState, &reread()).unwrap();
        assert_eq!(report.outcome, Outcome::Reread);
        assert_eq!(
            report.to_string(),
            "home-2: nothing was moved. Bun can read /var/lib/reliaburger/os-update.json now.\n  \
             It has judged the file as it does when it starts, and home-2 now reports failed.\n  \
             That is in the audit log as os.state_reread.\n"
        );
        assert_eq!(
            serde_json::to_value(&report).unwrap(),
            serde_json::json!({
                "node": "home-2",
                "record": "os_update_state",
                "outcome": "reread",
                "file": "/var/lib/reliaburger/os-update.json",
                "moved_to": null,
                "reason": null,
                "state": "failed",
            })
        );
    }

    /// An outcome this relish doesn't know is an error, never a success:
    /// it can't say whether anything was moved. An answer with no outcome
    /// at all is a move, and still needs its new name.
    #[test]
    fn an_outcome_this_relish_does_not_know_is_never_a_success() {
        let mut later = reread();
        later["outcome"] = serde_json::json!("quarantined");
        let error =
            SetAsideReport::from_answer("home-2", Record::OsUpdateState, &later).unwrap_err();
        assert!(
            error.to_string().starts_with(
                "home-2 answered the set-aside with an outcome this relish doesn't know \
                 (\"quarantined\"), so it can't tell whether anything was moved: "
            ),
            "{error}"
        );
        let mut unsaid = answer();
        assert!(unsaid.get("outcome").is_none());
        let report = SetAsideReport::from_answer("home-2", Record::OsUpdateState, &unsaid).unwrap();
        assert_eq!(report.outcome, Outcome::Moved);
        unsaid["outcome"] = serde_json::json!("moved");
        unsaid["moved_to"] = serde_json::Value::Null;
        assert!(SetAsideReport::from_answer("home-2", Record::OsUpdateState, &unsaid).is_err());
        let mut stateless = reread();
        stateless["state"] = serde_json::Value::Null;
        assert!(SetAsideReport::from_answer("home-2", Record::OsUpdateState, &stateless).is_err());
    }

    #[test]
    fn the_prompt_says_nothing_is_deleted_and_what_is_given_up() {
        assert_eq!(
            prompt(Record::UpgradeMarker, "w1"),
            "Set aside the upgrade marker that w1 can't read? Bun moves the file to a new name \
             beside it and deletes nothing; w1 then takes upgrades again, and Bun stops acting \
             on whatever upgrade the file recorded. [y/N] "
        );
        assert_eq!(
            prompt(Record::OsUpdateState, "home-2"),
            "Set aside the saved OS update state that home-2 can't read? Bun moves the file to \
             a new name beside it and deletes nothing; home-2 then takes OS updates again, and \
             if an OS update fell back on this node, only that file recorded it. [y/N] "
        );
    }

    /// With `-o json`, or no terminal, nobody can be asked: the command
    /// stops before any request unless `--yes` was passed.
    #[test]
    fn without_a_terminal_or_with_json_it_needs_yes() {
        let needs = must_ask(
            false,
            OutputFormat::Json,
            true,
            &action(Record::UpgradeMarker, "w1"),
        )
        .unwrap_err();
        assert_eq!(
            needs.to_string(),
            "set w1's upgrade marker aside needs confirming, and -o json and -o yaml ask no \
             questions: pass --yes to set w1's upgrade marker aside"
        );
        assert!(!must_ask(true, OutputFormat::Json, false, "x").unwrap());
    }
}
