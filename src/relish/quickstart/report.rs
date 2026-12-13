//! What `relish setup --quickstart` and `relish setup --ssh` built, as they
//! print it when they finish.
//!
//! People get a few lines: how long it took, where the app answers, what to
//! run next. `-o json` prints the same facts as one document, so an agent
//! that ran setup can quote what it built (the nodes, the API, the app, how
//! to take it down) instead of scraping the progress lines, which go to
//! standard error then. Over SSH that document is the `relish.agent`
//! envelope, as the removal's is (#2557): [`SetupData`] is its `data`, and
//! the report's `next` and `warnings` are the envelope's.

use std::{fmt, net::Ipv4Addr, path::PathBuf};

use super::{
    progress::{StageTiming, Timings},
    security::RootBackupFiles,
    ssh::HostKey,
    state::Operation,
};
use crate::relish::agent::{BuildInfo, CommandName, Envelope, NextStep};

/// Which kind of cluster setup built.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ClusterKind {
    /// Lima VMs on this machine (`--quickstart`).
    Laptop,
    /// Linux machines reached over SSH (`--ssh`).
    Servers,
}

/// One node setup built.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
pub struct BuiltNode {
    /// The node's name in the cluster.
    pub name: String,
    /// The address peers reach it on, when setup learned one.
    pub address: Option<Ipv4Addr>,
    /// The SSH destination setup used, for a cluster built over SSH.
    pub ssh: Option<String>,
    /// The machine's SSH host key, for a cluster built over SSH: compare a
    /// newly accepted one with the machine's console (#2557, gap 1).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_key: Option<HostKey>,
}

/// How to take the cluster down again.
///
/// A tagged enum with one variant, so the JSON keeps its `kind`: an agent
/// matches `"kind": "command"`, and another kind would be a deliberate change.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Teardown {
    /// One command removes the cluster and its credentials.
    Command {
        /// The command line.
        run: String,
    },
}

/// Everything a finished setup built, as `-o json` prints it: the facts,
/// then what to run next and what to deal with first.
#[derive(Debug, Clone, serde::Serialize)]
pub struct SetupReport {
    /// What setup built.
    #[serde(flatten)]
    pub data: SetupData,
    /// Commands worth running next. All of them only read.
    pub next: Vec<NextStep>,
    /// Things to deal with before the `next` commands work.
    pub warnings: Vec<String>,
}

/// What a finished setup built: the report without its `next` and
/// `warnings`, and over SSH the envelope's `data`.
#[derive(Debug, Clone, serde::Serialize, schemars::JsonSchema)]
pub struct SetupData {
    /// The cluster's name.
    pub cluster: String,
    /// Laptop VMs or machines over SSH.
    pub kind: ClusterKind,
    /// The Reliaburger version every node runs.
    pub version: String,
    /// Wall-clock seconds this run took, downloads included.
    pub seconds: f64,
    /// Where the time went, stage by stage.
    pub stages: Vec<StageTiming>,
    /// Every node, in the order setup made them.
    pub nodes: Vec<BuiltNode>,
    /// The HTTPS API `relish` talks to, from the saved context.
    pub api: Option<String>,
    /// The file holding the admin credential every `relish` on this machine
    /// uses. The credential itself is never printed.
    pub context: PathBuf,
    /// Where the demo app answers.
    pub app: String,
    /// The directory holding setup's checkpoints and the cluster's state.
    pub state_directory: PathBuf,
    /// Every step's timing, for a laptop cluster.
    pub timings_file: Option<PathBuf>,
    /// The directory to back up, with the master key, for a cluster built
    /// over SSH.
    pub back_up: Option<PathBuf>,
    /// The only copy of the root CA's key and the identity that opens it,
    /// on this machine, to move offline (#709).
    pub root_backup: Option<RootBackupFiles>,
    /// How to take the cluster down.
    pub teardown: Teardown,
}

/// What a laptop setup knows when it finishes.
pub struct LaptopFacts<'a> {
    /// The finished operation.
    pub operation: &'a Operation,
    /// The run's timings.
    pub timings: &'a Timings,
    /// The saved context's API endpoint, when it could be read.
    pub api: Option<String>,
    /// The context file.
    pub context: PathBuf,
    /// Where `timings.json` went.
    pub timings_file: PathBuf,
    /// How to invoke this `relish` (`relish`, or a path when it isn't on
    /// `PATH` yet).
    pub relish: &'a str,
    /// The root CA backup and its identity.
    pub root_backup: Option<RootBackupFiles>,
}

/// What a setup over SSH knows when it finishes.
pub struct ServerFacts<'a> {
    /// The finished operation.
    pub operation: &'a Operation,
    /// The run's timings.
    pub timings: &'a Timings,
    /// The saved context's API endpoint, when it could be read.
    pub api: Option<String>,
    /// The context file.
    pub context: PathBuf,
    /// The security directory to back up.
    pub back_up: PathBuf,
    /// What to deal with first: why `relish` can't reach the API yet, when
    /// it can't, then anything else setup noticed.
    pub warnings: Vec<String>,
    /// Each machine's SSH host key, in `--ssh` order.
    pub host_keys: Vec<HostKey>,
    /// How to invoke this `relish`.
    pub relish: &'a str,
    /// The root CA backup and its identity.
    pub root_backup: Option<RootBackupFiles>,
}

fn nodes(operation: &Operation, host_keys: &[HostKey]) -> Vec<BuiltNode> {
    let targets = &operation.state.spec.ssh;
    operation
        .state
        .nodes
        .iter()
        .enumerate()
        .map(|(index, node)| BuiltNode {
            name: node.name.clone(),
            address: node.address,
            ssh: targets.get(index).map(ToString::to_string),
            host_key: host_keys.get(index).cloned(),
        })
        .collect()
}

/// `0.2.7`, as `relish --version` shows it, rather than the tag `v0.2.7`.
fn version(operation: &Operation) -> String {
    let version = operation.state.spec.version.to_string();
    version.trim_start_matches('v').to_string()
}

/// A next step; every one setup suggests only reads.
fn step(run: String, why: &str) -> NextStep {
    NextStep {
        run,
        why: why.to_string(),
        read_only: true,
    }
}

impl SetupReport {
    /// The report for a laptop cluster.
    pub fn laptop(facts: LaptopFacts<'_>) -> Self {
        let spec = &facts.operation.state.spec;
        let relish = facts.relish;
        Self {
            data: SetupData {
                cluster: spec.name.clone(),
                kind: ClusterKind::Laptop,
                version: version(facts.operation),
                seconds: facts.timings.total_seconds,
                stages: facts.timings.stages(),
                nodes: nodes(facts.operation, &[]),
                api: facts.api,
                context: facts.context,
                app: format!("http://localhost:{}", spec.ingress_port),
                state_directory: facts.operation.directory.clone(),
                timings_file: Some(facts.timings_file),
                back_up: None,
                root_backup: facts.root_backup,
                teardown: Teardown::Command {
                    run: format!("{relish} local destroy --name {} --yes", spec.name),
                },
            },
            next: vec![
                step(
                    format!("{relish} manual tour"),
                    "the five-minute tour of this cluster",
                ),
                step(format!("{relish} status"), "every app and node"),
                step(format!("{relish} logs hello"), "the demo app's logs"),
                step(
                    format!("{relish} local status --name {}", spec.name),
                    "each VM and its API",
                ),
            ],
            warnings: Vec::new(),
        }
    }

    /// The report for a cluster built over SSH.
    pub fn servers(facts: ServerFacts<'_>) -> Self {
        let spec = &facts.operation.state.spec;
        let relish = facts.relish;
        let app = spec
            .ssh
            .first()
            .map(|target| format!("http://{}", target.host))
            .unwrap_or_default();
        Self {
            data: SetupData {
                cluster: spec.name.clone(),
                kind: ClusterKind::Servers,
                version: version(facts.operation),
                seconds: facts.timings.total_seconds,
                stages: facts.timings.stages(),
                nodes: nodes(facts.operation, &facts.host_keys),
                api: facts.api,
                context: facts.context,
                app,
                state_directory: facts.operation.directory.clone(),
                timings_file: None,
                back_up: Some(facts.back_up),
                root_backup: facts.root_backup,
                teardown: Teardown::Command {
                    run: super::server_removal::command_line(relish, &spec.name, &spec.ssh),
                },
            },
            next: vec![
                step(format!("{relish} status"), "every app and node"),
                step(format!("{relish} logs hello"), "the demo app's logs"),
                step(format!("{relish} wtf"), "anything that needs attention"),
            ],
            warnings: facts.warnings,
        }
    }

    /// The report as the `relish.agent` envelope `setup --ssh -o json`
    /// prints: [`SetupData`] as `data`, and the report's `next` and
    /// `warnings` as the envelope's.
    pub fn into_envelope(self) -> Envelope<SetupData> {
        let mut envelope =
            Envelope::answered(CommandName::SetupSsh, BuildInfo::current(), self.data);
        for step in self.next {
            envelope = envelope.with_next(step);
        }
        for warning in self.warnings {
            envelope = envelope.with_warning(warning);
        }
        envelope
    }
}

impl SetupReport {
    /// Add `warning`, about `RELIABURGER_*` variables that override the
    /// context setup saved (#2595), for JSON and YAML. The caller prints it
    /// on stderr in every format, so the human summary leaves it out rather
    /// than say it twice.
    pub fn with_override_warning(
        mut self,
        warning: Option<String>,
        output: crate::relish::output::OutputFormat,
    ) -> Self {
        if output != crate::relish::output::OutputFormat::Human {
            self.warnings.extend(warning);
        }
        self
    }
}

impl fmt::Display for SetupReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let data = &self.data;
        writeln!(f, "cluster {} ready in {:.1}s", data.cluster, data.seconds)?;
        writeln!(f, "  app: {}", data.app)?;
        for next in &self.next {
            writeln!(f, "  next: {:<36} ({})", next.run, next.why)?;
        }
        let Teardown::Command { run } = &data.teardown;
        writeln!(f, "  remove it: {run}")?;
        for node in &data.nodes {
            let (Some(ssh), Some(key)) = (&node.ssh, &node.host_key) else {
                continue;
            };
            let accepted = if key.newly_accepted {
                ", accepted now: compare it with the machine's console"
            } else {
                ""
            };
            let fingerprints = if key.fingerprints.is_empty() {
                "not recorded".to_string()
            } else {
                key.fingerprints.join(", ")
            };
            writeln!(f, "  host key of {ssh}: {fingerprints}{accepted}")?;
        }
        if let Some(directory) = &data.back_up {
            writeln!(
                f,
                "  back up {}: it holds the cluster's master key",
                directory.display()
            )?;
        }
        if let Some(root) = &data.root_backup {
            writeln!(
                f,
                "  root CA: only in {}, which {} opens; move both offline, apart from each other",
                root.backup.display(),
                root.identity.display()
            )?;
            if data.kind == ClusterKind::Laptop {
                writeln!(
                    f,
                    "  (on a laptop cluster the root is offline only in name: this machine \
                     is both the operator and the nodes)"
                )?;
            }
        }
        // Last, so it isn't lost above the timings: until it's dealt with,
        // the `next` commands above all fail.
        for warning in &self.warnings {
            writeln!(f, "\nwarning: {warning}")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relish::output::{OutputFormat, format_output};
    use crate::relish::quickstart::{
        progress::{Outcome, Stage, StepTiming},
        state::{ClusterSpec, NodePhase},
    };
    use std::{collections::BTreeSet, path::Path};

    fn timings() -> Timings {
        let timing = |label: &str, stage, start_seconds, seconds, bytes| StepTiming {
            label: label.to_string(),
            stage,
            start_seconds,
            seconds,
            outcome: Outcome::Done,
            bytes,
            note: None,
        };
        Timings {
            total_seconds: 187.25,
            steps: vec![
                timing("check host", Stage::Host, 0.0, 0.5, None),
                timing(
                    "download image",
                    Stage::Download,
                    0.5,
                    60.0,
                    Some(600 << 20),
                ),
                timing("boot VM 1", Stage::Boot, 61.0, 50.0, None),
                timing("configure node 1", Stage::Configure, 111.0, 40.0, None),
                timing("demo answers", Stage::Verify, 151.0, 36.25, None),
            ],
        }
    }

    /// An operation as setup leaves it, in a fixed directory so the
    /// snapshot doesn't depend on a temporary path.
    fn operation(root: &Path, ssh: &[&str]) -> Operation {
        let spec = ClusterSpec {
            name: if ssh.is_empty() { "laptop" } else { "servers" }.to_string(),
            nodes: 3,
            version: "0.2.7".parse().unwrap(),
            api_port: 19117,
            ingress_port: 18080,
            registry_port: 15050,
            ssh: ssh.iter().map(|target| target.parse().unwrap()).collect(),
            profile: crate::config::node::NodeProfile::Standard,
        };
        let mut operation = Operation::open(root, &spec).unwrap();
        // Real names carry the operation's random identifier.
        for (index, node) in operation.state.nodes.iter_mut().enumerate() {
            node.name = format!("rb-{}-{}", spec.name, index + 1);
            node.address = Some(Ipv4Addr::new(10, 0, 0, index as u8 + 1));
            node.phase = NodePhase::Started;
        }
        operation.directory = PathBuf::from("/home/me/.reliaburger/clusters/laptop");
        operation
    }

    fn laptop_report() -> SetupReport {
        let root = tempfile::tempdir().unwrap();
        let operation = operation(root.path(), &[]);
        let timings = timings();
        SetupReport::laptop(LaptopFacts {
            operation: &operation,
            timings: &timings,
            api: Some("https://127.0.0.1:19117".to_string()),
            context: PathBuf::from("/home/me/.reliaburger/context.json"),
            timings_file: PathBuf::from("/home/me/.reliaburger/clusters/laptop/timings.json"),
            relish: "relish",
            root_backup: Some(RootBackupFiles {
                backup: PathBuf::from(
                    "/home/me/.reliaburger/clusters/laptop/security/root-ca-backup.age",
                ),
                identity: PathBuf::from(
                    "/home/me/.reliaburger/root-backup-keys/root-0123456789abcdef.age-identity",
                ),
            }),
        })
    }

    fn servers_report(warnings: Vec<String>) -> SetupReport {
        let root = tempfile::tempdir().unwrap();
        let mut operation = operation(
            root.path(),
            &["ubuntu@10.0.0.1", "ubuntu@10.0.0.2", "ubuntu@10.0.0.3:2222"],
        );
        operation.directory = PathBuf::from("/home/me/.reliaburger/clusters/servers");
        let timings = timings();
        SetupReport::servers(ServerFacts {
            operation: &operation,
            timings: &timings,
            api: Some("https://10.0.0.1:9117".to_string()),
            context: PathBuf::from("/home/me/.reliaburger/context.json"),
            back_up: PathBuf::from("/home/me/.reliaburger/clusters/servers/security"),
            warnings,
            host_keys: vec![
                HostKey {
                    fingerprints: vec![
                        "SHA256:6addbOnt1wmoU22a0tQG+yNQKb0Rey3yNAOlkmABOac (ED25519)".to_string(),
                    ],
                    newly_accepted: true,
                },
                HostKey {
                    fingerprints: vec![
                        "SHA256:T1XxOa/XjghwiYulCM59lr3MuWBVBkV66URyYCaFj40 (ED25519)".to_string(),
                    ],
                    newly_accepted: false,
                },
                HostKey {
                    fingerprints: Vec::new(),
                    newly_accepted: false,
                },
            ],
            relish: "relish",
            root_backup: Some(RootBackupFiles {
                backup: PathBuf::from(
                    "/home/me/.reliaburger/clusters/servers/security/root-ca-backup.age",
                ),
                identity: PathBuf::from(
                    "/home/me/.reliaburger/root-backup-keys/root-fedcba9876543210.age-identity",
                ),
            }),
        })
    }

    #[test]
    fn variables_overriding_the_new_context_are_a_json_warning() {
        let warning = Some("RELIABURGER_TOKEN is set".to_string());
        let json = laptop_report().with_override_warning(warning.clone(), OutputFormat::Json);
        assert_eq!(json.warnings, vec!["RELIABURGER_TOKEN is set".to_string()]);
        // People read it on stderr, so the summary doesn't repeat it.
        let human = laptop_report().with_override_warning(warning, OutputFormat::Human);
        assert!(human.warnings.is_empty());
        assert!(!human.to_string().contains("RELIABURGER_TOKEN"));
    }

    #[test]
    fn snapshot_of_a_laptop_setup_as_json() {
        insta::assert_snapshot!(format_output(&laptop_report(), OutputFormat::Json).unwrap());
    }

    #[test]
    fn snapshot_of_a_setup_over_ssh_as_json() {
        let envelope = servers_report(Vec::new()).into_envelope();
        let mut json = serde_json::to_value(&envelope).unwrap();
        // The build changes with every commit; the rest is the contract.
        json["relish"] = serde_json::json!({"version": "0.0.0"});
        insta::assert_snapshot!(serde_json::to_string_pretty(&json).unwrap());
    }

    /// `setup --ssh -o json` is the envelope the agent guide tells agents
    /// to read: `ok`, `schema`, the report as `data`, and `next` steps that
    /// say they only read (#2557, gap 3).
    #[test]
    fn a_setup_over_ssh_answers_in_the_agent_envelope() {
        let report = servers_report(vec!["open port 9117".to_string()]);
        let json = serde_json::to_value(report.into_envelope()).unwrap();
        assert_eq!(json["ok"], true);
        assert_eq!(json["schema"], "relish.agent/v2");
        assert_eq!(json["command"], "setup ssh");
        assert_eq!(json["data"]["kind"], "servers");
        assert_eq!(json["data"]["app"], "http://10.0.0.1");
        assert!(json["data"]["teardown"]["run"].is_string(), "{json}");
        assert!(json["data"].get("next").is_none(), "{json}");
        assert_eq!(json["warnings"], serde_json::json!(["open port 9117"]));
        let next = json["next"].as_array().unwrap();
        assert!(!next.is_empty());
        assert!(next.iter().all(|step| step["read_only"] == true), "{json}");
    }

    /// Each machine's host key fingerprint is in the report, and whether
    /// this run accepted it, so the human can compare a new one with the
    /// machine's console (#2557, gap 1).
    #[test]
    fn a_setup_over_ssh_lists_each_machines_host_key_and_whether_it_is_new() {
        let report = servers_report(Vec::new());
        let json = serde_json::to_value(report.clone().into_envelope()).unwrap();
        let first = &json["data"]["nodes"][0]["host_key"];
        assert_eq!(
            first["fingerprints"],
            serde_json::json!(["SHA256:6addbOnt1wmoU22a0tQG+yNQKb0Rey3yNAOlkmABOac (ED25519)"])
        );
        assert_eq!(first["newly_accepted"], true);
        assert_eq!(
            json["data"]["nodes"][1]["host_key"]["newly_accepted"],
            false
        );

        let human = report.to_string();
        assert!(
            human.contains(
                "host key of ubuntu@10.0.0.1: SHA256:6addbOnt1wmoU22a0tQG+yNQKb0Rey3yNAOlkmABOac \
                 (ED25519), accepted now: compare it with the machine's console"
            ),
            "{human}"
        );
        assert!(
            human.contains(
                "host key of ubuntu@10.0.0.2: SHA256:T1XxOa/XjghwiYulCM59lr3MuWBVBkV66URyYCaFj40 \
                 (ED25519)\n"
            ),
            "{human}"
        );
        assert!(
            human.contains("host key of ubuntu@10.0.0.3:2222: not recorded\n"),
            "{human}"
        );
        assert!(!laptop_report().to_string().contains("host key"));
    }

    #[test]
    fn the_json_never_carries_the_admin_credential() {
        let json = format_output(&laptop_report(), OutputFormat::Json).unwrap();
        assert!(!json.contains("token"), "{json}");
        assert!(!json.contains("rbrg_"), "{json}");
    }

    /// #709: both setups say where the root backup and its identity are,
    /// to move offline, and a laptop setup says that's only nominal there.
    #[test]
    fn setup_says_where_the_root_backup_is_and_to_move_it_offline() {
        let servers = servers_report(Vec::new()).to_string();
        assert!(servers.contains("root-ca-backup.age"), "{servers}");
        assert!(
            servers.contains("root-fedcba9876543210.age-identity"),
            "{servers}"
        );
        assert!(servers.contains("move both offline"), "{servers}");
        assert!(!servers.contains("offline only in name"), "{servers}");
        let laptop = laptop_report().to_string();
        assert!(laptop.contains("move both offline"), "{laptop}");
        assert!(laptop.contains("offline only in name"), "{laptop}");
    }

    #[test]
    fn a_laptop_cluster_is_removed_by_one_command() {
        let report = laptop_report();
        assert_eq!(
            report.data.teardown,
            Teardown::Command {
                run: "relish local destroy --name laptop --yes".to_string()
            }
        );
        assert!(report.data.back_up.is_none());
    }

    #[test]
    fn a_cluster_over_ssh_names_its_machines_and_what_to_back_up() {
        let report = servers_report(Vec::new());
        let ssh: Vec<_> = report
            .data
            .nodes
            .iter()
            .map(|node| node.ssh.clone())
            .collect();
        assert_eq!(
            ssh,
            [
                Some("ubuntu@10.0.0.1".to_string()),
                Some("ubuntu@10.0.0.2".to_string()),
                Some("ubuntu@10.0.0.3:2222".to_string()),
            ]
        );
        assert_eq!(report.data.app, "http://10.0.0.1");
    }

    /// #2574: a cluster over SSH comes off its machines with one command,
    /// which names them all, as the laptop's does its VMs.
    #[test]
    fn a_cluster_over_ssh_is_removed_by_one_command_naming_its_machines() {
        let report = servers_report(Vec::new());
        assert_eq!(
            report.data.teardown,
            Teardown::Command {
                run: "relish setup --ssh ubuntu@10.0.0.1,ubuntu@10.0.0.2,ubuntu@10.0.0.3:2222 \
                      --name servers --remove --yes"
                    .to_string()
            }
        );
        let text = report.to_string();
        assert!(
            text.contains("remove it: relish setup --ssh ubuntu@10.0.0.1,"),
            "{text}"
        );
    }

    #[test]
    fn people_see_where_the_app_is_what_to_run_and_how_to_remove_it() {
        let text = laptop_report().to_string();
        assert!(
            text.starts_with("cluster laptop ready in 187.2s\n  app: http://localhost:18080\n"),
            "{text}"
        );
        assert!(text.contains("next: relish manual tour"), "{text}");
        assert!(
            text.contains("remove it: relish local destroy --name laptop --yes"),
            "{text}"
        );
    }

    /// The agent chapter's "Setting up a cluster for your human" playbook,
    /// as `relish` ships it.
    fn playbook() -> String {
        let chapters = crate::relish::manual::assets::chapters();
        let chapter = chapters
            .iter()
            .find(|chapter| chapter.file == "16_working-with-an-ai-agent.md")
            .expect("the agent chapter is in the manual");
        let start = chapter
            .markdown
            .find("## Setting up a cluster for your human")
            .expect("the agent chapter has the setup playbook");
        let section = &chapter.markdown[start..];
        let end = section[3..]
            .find("\n## ")
            .map_or(section.len(), |end| end + 3);
        section[..end].to_string()
    }

    /// Every word in backticks in `text`.
    fn quoted(text: &str) -> Vec<String> {
        text.split('`')
            .skip(1)
            .step_by(2)
            .map(str::to_string)
            .collect()
    }

    /// The report fields the playbook names: the list after "one JSON
    /// document to stdout:" in step 4, up to the end of that sentence, and
    /// every "the report's `field`" elsewhere.
    fn fields_the_playbook_names() -> BTreeSet<String> {
        let playbook = playbook();
        let anchor = "one JSON document to stdout:";
        let list = playbook.split_once(anchor).map(|(_, rest)| rest).expect(
            "step 4 still lists the report's fields after \"one JSON document to stdout:\"",
        );
        let sentence = list.split_once(". ").map_or(list, |(sentence, _)| sentence);
        let mut fields: BTreeSet<String> = quoted(sentence).into_iter().collect();
        for (at, _) in playbook.match_indices("the report's `") {
            fields.extend(quoted(&playbook[at..]).into_iter().take(1));
        }
        assert!(!fields.is_empty(), "the playbook names no report fields");
        fields
    }

    /// The top-level fields of a report's JSON.
    fn json_fields(report: &SetupReport) -> BTreeSet<String> {
        match serde_json::to_value(report).unwrap() {
            serde_json::Value::Object(map) => map.keys().cloned().collect(),
            other => panic!("a report is a JSON object, not {other}"),
        }
    }

    /// Fields the playbook leaves out on purpose: facts about the run, not
    /// things an agent tells its human.
    const UNNAMED_BY_THE_PLAYBOOK: [&str; 7] = [
        "cluster",
        "kind",
        "version",
        "seconds",
        "stages",
        "state_directory",
        "timings_file",
    ];

    /// #2557: an agent quotes the fields the manual's playbook names, so a
    /// field renamed on either side would leave it quoting nothing.
    #[test]
    fn the_playbook_names_only_fields_both_setups_report() {
        let named = fields_the_playbook_names();
        for (shape, report) in [
            ("laptop", laptop_report()),
            ("ssh", servers_report(Vec::new())),
        ] {
            let reported = json_fields(&report);
            let missing: Vec<_> = named.difference(&reported).collect();
            assert!(
                missing.is_empty(),
                "the playbook names {missing:?}, which a {shape} report lacks"
            );
        }
    }

    /// #2557: a field added to the report is either named by the playbook or
    /// left out on purpose here, so nobody adds one an agent never hears of.
    #[test]
    fn every_report_field_is_named_by_the_playbook_or_left_out_on_purpose() {
        let named = fields_the_playbook_names();
        let unnamed: BTreeSet<String> = UNNAMED_BY_THE_PLAYBOOK
            .iter()
            .map(ToString::to_string)
            .collect();
        assert!(named.is_disjoint(&unnamed), "{named:?} {unnamed:?}");
        for (shape, report) in [
            ("laptop", laptop_report()),
            ("ssh", servers_report(Vec::new())),
        ] {
            let unaccounted: Vec<_> = json_fields(&report)
                .into_iter()
                .filter(|field| !named.contains(field) && !unnamed.contains(field))
                .collect();
            assert!(
                unaccounted.is_empty(),
                "a {shape} report has {unaccounted:?}, which the playbook doesn't name"
            );
        }
    }

    /// #2557, #2574: the playbook's step 6 sends the agent to the report's
    /// `teardown` command for either kind of cluster, and no longer to a
    /// chapter of manual steps.
    #[test]
    fn the_playbook_quotes_the_teardown_command_for_both_kinds() {
        for report in [laptop_report(), servers_report(Vec::new())] {
            let Teardown::Command { run } = report.data.teardown;
            assert!(run.ends_with(" --yes"), "{run}");
        }
        let playbook = playbook();
        let step = playbook
            .split_once("### 6.")
            .map(|(_, step)| step)
            .expect("the playbook has a step 6");
        assert!(
            step.contains("the report's `teardown`") && step.contains("its `run`"),
            "step 6 doesn't tell the agent to quote the teardown's `run`"
        );
        assert!(
            !step.contains("\"kind\": \"manual\""),
            "step 6 still describes a manual teardown"
        );
    }

    #[test]
    fn an_unreachable_api_is_the_last_thing_people_read() {
        let text = servers_report(vec!["open port 9117".to_string()]).to_string();
        assert!(text.ends_with("\nwarning: open port 9117\n"), "{text}");
        assert!(text.contains("back up /home/me/.reliaburger/clusters/servers/security"));
    }
}
