//! Cross-node log query coordination.
//!
//! When an app runs on multiple nodes, the leader fans out the log query
//! to each node's `/v1/logs/entries` API and merges the results in ingest
//! order. Failure modes earlier versions got wrong:
//!
//! - **Silent failures (OBS6).** A node that was unreachable, returned
//!   non-2xx, sent unparseable JSON, or whose task panicked was folded into
//!   an empty success, so "no logs" and "half the cluster is down" looked
//!   identical. Fan-out now reports which nodes failed alongside the entries
//!   it did collect (a partial result).
//! - **Content-based dedup (OBS6, V02).** Merging first deduped adjacent
//!   `(timestamp, line)` pairs, then any `(node, timestamp, stream, line)`.
//!   Both collapse a line an app really did print twice in one second. Each
//!   node now stamps every row with a unique, rising `sequence`, so dedup is
//!   keyed on `(node, sequence)`: the same row reported twice collapses and
//!   nothing else does.
//! - **One-second ordering (V02).** Sorting on the one-second timestamp left
//!   rows within a second in whatever order they arrived. Rows now sort on
//!   `sequence` (nanoseconds, rising strictly per node), so each instance's
//!   lines come back in the order it wrote them.

use std::collections::HashSet;

use super::types::{KetchupError, LogEntry, LogQuery, LogQueryWarning, NodeFailureReason};
use crate::mustard::state::NodeState;

/// One node's contribution to a fan-out: its id and the entries it returned.
pub struct NodeLogs {
    /// Stable node identity, used as the dedup key alongside the row's sequence.
    pub node_id: String,
    /// Entries this node returned.
    pub entries: Vec<LogEntry>,
}

/// A node that failed to answer a fan-out query, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeFailure {
    /// Which node failed.
    pub node_id: String,
    /// What went wrong, kept all the way to the caller's warning.
    pub reason: NodeFailureReason,
}

impl From<NodeFailure> for LogQueryWarning {
    fn from(failure: NodeFailure) -> Self {
        LogQueryWarning::NodeFailed {
            node_id: failure.node_id,
            reason: failure.reason,
            suspect: false,
        }
    }
}

/// How many nodes one log query asks at the same time (#2453). The rest
/// wait for a slot; each node's deadline starts when its request does.
pub const MAX_CONCURRENT_NODE_QUERIES: usize = 16;

/// Most of an error body a warning repeats. A node's error bodies are short
/// messages; anything longer is noise on a terminal.
const MAX_ERROR_BODY_CHARS: usize = 200;

/// The outcome of a fan-out: merged entries plus any per-node failures.
///
/// A partial result — `entries` holds what the reachable nodes returned and
/// `failures` names the ones that didn't, so the caller can tell "no logs"
/// apart from "some replicas were down".
pub struct FanOutResult {
    /// Merged, sorted, deduplicated entries from the nodes that answered.
    pub entries: Vec<LogEntry>,
    /// Nodes that failed to answer.
    pub failures: Vec<NodeFailure>,
}

/// A gossip member a cluster-wide log query might ask.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryMember {
    /// The member's node id.
    pub node_id: String,
    /// The member's API base URL.
    pub address: String,
    /// What gossip last said about it.
    pub state: NodeState,
}

/// Which nodes a cluster-wide log query asks, and which it can't reach.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryTargets {
    /// `(node id, API address)` for every node to ask.
    pub reachable: Vec<(String, String)>,
    /// The asked nodes gossip marks suspect.
    pub suspect: HashSet<String>,
    /// Nodes the query should ask but can't: gossip marks them dead or
    /// left, or has no entry for them.
    pub unreachable: Vec<NodeFailure>,
}

impl QueryTargets {
    /// The warning for a node that failed to answer, saying whether gossip
    /// marked it suspect.
    pub fn warning(&self, failure: NodeFailure) -> LogQueryWarning {
        let suspect = self.suspect.contains(&failure.node_id);
        LogQueryWarning::NodeFailed {
            node_id: failure.node_id,
            reason: failure.reason,
            suspect,
        }
    }
}

/// Pick the nodes a log query fans out to: every member gossip calls alive
/// or suspect.
///
/// A node stores the lines of the instances it ran, and keeps them after the
/// app moves on. So an app's history is spread over every node it ever ran
/// on, which placement (where it runs *now*) doesn't record. Asking only the
/// placed nodes returned whatever those nodes last stored as "the tail",
/// however old. A node that never ran the app answers with nothing.
///
/// `placed` is where the scheduler runs the app now; a placed node that
/// isn't asked is reported unreachable, because its lines are certainly
/// wanted.
pub fn query_targets(placed: &[String], members: &[QueryMember]) -> QueryTargets {
    let asked: Vec<&QueryMember> = members
        .iter()
        .filter(|member| matches!(member.state, NodeState::Alive | NodeState::Suspect))
        .collect();
    QueryTargets {
        reachable: asked
            .iter()
            .map(|member| (member.node_id.clone(), member.address.clone()))
            .collect(),
        suspect: asked
            .iter()
            .filter(|member| member.state == NodeState::Suspect)
            .map(|member| member.node_id.clone())
            .collect(),
        unreachable: placed
            .iter()
            .filter(|node| !asked.iter().any(|member| &member.node_id == *node))
            .map(|node| NodeFailure {
                node_id: node.clone(),
                reason: match members.iter().find(|member| &member.node_id == node) {
                    Some(member) => NodeFailureReason::MemberDown {
                        state: member.state,
                    },
                    None => NodeFailureReason::NotInMembership,
                },
            })
            .collect(),
    }
}

/// Merge entries from multiple nodes in ingest order, deduplicating by
/// `(node, sequence)`.
///
/// Each node's sequence rises strictly, so a node's own rows keep their
/// order. Rows from different nodes interleave by their nanosecond
/// sequences, with the node id breaking an exact tie so the result is
/// deterministic. That interleaving is only as good as the nodes' clocks
/// and ingest delays, so it orders one node's lines, not two nodes' lines
/// against each other; each entry names its node so a reader can tell the
/// two apart.
pub fn merge_node_logs(sources: Vec<NodeLogs>) -> Vec<LogEntry> {
    let mut seen: HashSet<(String, u64)> = HashSet::new();
    let mut merged: Vec<(String, LogEntry)> = Vec::new();

    for source in sources {
        for entry in source.entries {
            if seen.insert((source.node_id.clone(), entry.sequence)) {
                let entry = LogEntry {
                    node: Some(source.node_id.clone()),
                    ..entry
                };
                merged.push((source.node_id.clone(), entry));
            }
        }
    }

    merged.sort_by(|(left_node, left), (right_node, right)| {
        (left.sequence, left_node).cmp(&(right.sequence, right_node))
    });
    merged.into_iter().map(|(_, entry)| entry).collect()
}

/// Build `{base}/v1/logs/entries/{app}/{namespace}` with the app and
/// namespace percent-encoded as path segments.
fn build_entries_url(base: &str, app: &str, namespace: &str) -> Result<url::Url, url::ParseError> {
    let mut url = url::Url::parse(base)?;
    {
        let mut segments = url
            .path_segments_mut()
            .map_err(|_| url::ParseError::RelativeUrlWithoutBase)?;
        // Keep any existing base path, then append our fixed segments. `push`
        // percent-encodes each segment, so a slash or space in `app` stays
        // within one segment.
        segments.extend(["v1", "logs", "entries", app, namespace]);
    }
    Ok(url)
}

/// Fan out a log query to multiple nodes, collect results, merge.
///
/// `nodes` pairs each node's stable id with its base URL (e.g.
/// `http://10.0.1.5:9117`). The query is sent to
/// `GET /v1/logs/entries/{app}/{namespace}` with URL-encoded parameters, so
/// a `grep` value containing `&` or `?` is transmitted intact rather than
/// splitting into extra query parameters. Each node's deadline includes headers
/// and the complete response body. Dropping this query aborts its owned requests;
/// a timed-out node is reported alongside results from responsive nodes.
pub async fn fan_out_query(
    query: &LogQuery,
    nodes: &[(String, String)],
    client: &reqwest::Client,
    timeout: std::time::Duration,
    service_token: Option<&str>,
) -> Result<FanOutResult, KetchupError> {
    let mut handles = tokio::task::JoinSet::new();
    // A task that panics returns no node id, so remember whose task it was.
    let mut owners = std::collections::HashMap::new();
    // Every node gets a task, but only this many send at once (#2453).
    let slots = std::sync::Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_NODE_QUERIES));

    for (node_id, url) in nodes {
        let node_id = node_id.clone();
        let base = url.clone();
        let app = query.app.clone();
        let namespace = query.namespace.clone();
        let grep = query.grep.clone();
        let instance = query.instance.clone();
        let stream = query.stream;
        let token = service_token.map(str::to_string);
        let tail = query.tail;
        let start = query.start;
        let end = query.end;
        let client = client.clone();

        let owner = node_id.clone();
        let slots = std::sync::Arc::clone(&slots);
        let handle = handles.spawn(async move {
            // Wait for a slot before the deadline starts, so a node queued
            // behind slow ones isn't reported as timed out. The semaphore is
            // never closed, so `acquire_owned` can't fail; the permit is held
            // until this task ends.
            let _permit = slots.acquire_owned().await.ok();
            // Build the target URL through `url::Url` so `app`/`namespace`
            // path segments are percent-encoded, and hand the query pairs to
            // reqwest's `.query()`, which encodes each value. A `grep` value
            // with `&` or `?` therefore travels as one parameter's data, not
            // as extra query syntax.
            let outcome = tokio::time::timeout(timeout, async {
                let req_url = build_entries_url(&base, &app, &namespace).map_err(|e| {
                    NodeFailureReason::Internal {
                        detail: format!("bad node url {base:?}: {e}"),
                    }
                })?;

                let mut params: Vec<(&str, String)> = Vec::new();
                if let Some(t) = tail {
                    params.push(("tail", t.to_string()));
                }
                if let Some(ref g) = grep {
                    params.push(("grep", g.clone()));
                }
                if let Some(ref i) = instance {
                    params.push(("instance", i.clone()));
                }
                if let Some(s) = stream {
                    params.push(("stream", s.as_str().to_string()));
                }
                if let Some(s) = start {
                    params.push(("start", s.to_string()));
                }
                if let Some(e) = end {
                    params.push(("end", e.to_string()));
                }

                let request =
                    crate::sesame::auth::bearer_get(&client, req_url.as_str(), token.as_deref())
                        .query(&params);

                let response =
                    request
                        .send()
                        .await
                        .map_err(|error| NodeFailureReason::Transport {
                            // reqwest's own message is "error sending request for url (...)";
                            // the part that says why is further down the chain.
                            detail: crate::error_chain::joined(&error),
                        })?;
                let status = response.status();
                if !status.is_success() {
                    // The body usually says why (a scope refusal, a store
                    // error); a body that won't arrive leaves just the status.
                    let body = response.text().await.unwrap_or_default();
                    return Err(NodeFailureReason::HttpStatus {
                        status: status.as_u16(),
                        body: body.trim().chars().take(MAX_ERROR_BODY_CHARS).collect(),
                    });
                }
                response.json::<Vec<LogEntry>>().await.map_err(|error| {
                    // A body that parses badly is the node's fault; one that
                    // stops arriving is the connection's.
                    if error.is_decode() {
                        NodeFailureReason::BadBody {
                            detail: crate::error_chain::joined(&error),
                        }
                    } else {
                        NodeFailureReason::Transport {
                            detail: crate::error_chain::joined(&error),
                        }
                    }
                })
            })
            .await
            .unwrap_or_else(|_| {
                Err(NodeFailureReason::TimedOut {
                    after_ms: u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
                })
            });
            (node_id, outcome)
        });
        owners.insert(handle.id(), owner);
    }

    let mut sources = Vec::new();
    let mut failures = Vec::new();
    while let Some(result) = handles.join_next().await {
        match result {
            Ok((node_id, Ok(entries))) => sources.push(NodeLogs { node_id, entries }),
            Ok((node_id, Err(reason))) => failures.push(NodeFailure { node_id, reason }),
            Err(e) => failures.push(NodeFailure {
                node_id: owners
                    .remove(&e.id())
                    .unwrap_or_else(|| "unknown".to_string()),
                reason: NodeFailureReason::Internal {
                    detail: e.to_string(),
                },
            }),
        }
    }

    Ok(FanOutResult {
        entries: merge_node_logs(sources),
        failures,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ketchup::types::LogStream;

    fn entry(sequence: u64, line: &str) -> LogEntry {
        LogEntry {
            timestamp: sequence,
            sequence,
            instance: None,
            node: None,
            stream: LogStream::Stdout,
            line: line.to_string(),
        }
    }

    fn node(id: &str, entries: Vec<LogEntry>) -> NodeLogs {
        NodeLogs {
            node_id: id.to_string(),
            entries,
        }
    }

    async fn stalled_body_server() -> (
        String,
        tokio::sync::oneshot::Receiver<()>,
        tokio::task::JoinHandle<()>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (headers, ready) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buffer = [0; 1024];
            while !request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
                let count = socket.read(&mut buffer).await.unwrap();
                assert!(count > 0);
                request.extend_from_slice(&buffer[..count]);
            }
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n[").await.unwrap();
            headers.send(()).unwrap();
            // Cancelling a body with unread response bytes may reset TCP rather
            // than send FIN. Both prove closure; other errors remain failures.
            match socket.read(&mut buffer).await {
                Ok(0) => {}
                Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => {}
                other => panic!("query did not close its socket: {other:?}"),
            }
        });
        (url, ready, task)
    }

    /// A 500-node cluster used to open 500 requests at once for one
    /// `relish logs` (#2453).
    #[tokio::test]
    async fn a_fan_out_runs_at_most_the_concurrency_limit_at_once() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let in_flight = Arc::new(AtomicUsize::new(0));
        let most = Arc::new(AtomicUsize::new(0));
        let handler = {
            let in_flight = Arc::clone(&in_flight);
            let most = Arc::clone(&most);
            axum::routing::get(move || {
                let in_flight = Arc::clone(&in_flight);
                let most = Arc::clone(&most);
                async move {
                    let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                    most.fetch_max(now, Ordering::SeqCst);
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    in_flight.fetch_sub(1, Ordering::SeqCst);
                    axum::Json(Vec::<LogEntry>::new())
                }
            })
        };
        let router = axum::Router::new().route("/v1/logs/entries/{app}/{namespace}", handler);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });

        let nodes: Vec<(String, String)> =
            (0..64).map(|n| (format!("n{n}"), url.clone())).collect();
        let result = fan_out_query(
            &log_query(None),
            &nodes,
            &reqwest::Client::new(),
            std::time::Duration::from_secs(10),
            None,
        )
        .await
        .unwrap();
        server.abort();

        assert!(result.failures.is_empty(), "{:?}", result.failures);
        let most = most.load(Ordering::SeqCst);
        assert!(
            most <= MAX_CONCURRENT_NODE_QUERIES,
            "{most} requests in flight at once"
        );
        assert!(most > 1, "the fan-out should still run nodes in parallel");
    }

    #[tokio::test]
    async fn node_deadline_includes_a_stalled_response_body() {
        let (url, _ready, mut server) = stalled_body_server().await;
        let client = reqwest::Client::new();
        // The body never finishes, so a query the node deadline didn't bound
        // never returns: the outer bound only catches that hang (#2955).
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            fan_out_query(
                &log_query(None),
                &[("stalled".into(), url)],
                &client,
                std::time::Duration::from_millis(100),
                None,
            ),
        )
        .await;
        server.abort();
        let _ = (&mut server).await;
        let result = result.expect("headers escaped the query deadline").unwrap();
        assert!(result.entries.is_empty());
        assert_eq!(result.failures.len(), 1);
        assert_eq!(result.failures[0].node_id, "stalled");
        assert_eq!(
            result.failures[0].reason,
            NodeFailureReason::TimedOut { after_ms: 100 }
        );
    }

    #[tokio::test]
    async fn cancelling_fan_out_releases_inflight_body_reads() {
        let (url, ready, mut server) = stalled_body_server().await;
        let task = tokio::spawn(async move {
            fan_out_query(
                &log_query(None),
                &[("stalled".into(), url)],
                &reqwest::Client::new(),
                std::time::Duration::from_secs(30),
                None,
            )
            .await
        });
        // Hang guards: the headers arrive and the socket closes, or never
        // do (#2955).
        tokio::time::timeout(std::time::Duration::from_secs(30), ready)
            .await
            .unwrap()
            .unwrap();
        task.abort();
        assert!(matches!(task.await, Err(error) if error.is_cancelled()));
        let closed = tokio::time::timeout(std::time::Duration::from_secs(30), &mut server).await;
        server.abort();
        closed
            .expect("cancelled query left a detached request")
            .unwrap();
    }

    fn members(ids: &[&str]) -> Vec<QueryMember> {
        ids.iter().map(|id| member(id, NodeState::Alive)).collect()
    }

    fn member(id: &str, state: NodeState) -> QueryMember {
        QueryMember {
            node_id: id.to_string(),
            address: format!("https://{id}:9117"),
            state,
        }
    }

    fn reachable_ids(targets: &QueryTargets) -> Vec<&str> {
        targets
            .reachable
            .iter()
            .map(|(id, _)| id.as_str())
            .collect()
    }

    /// V02 soak: soak-redis-client ran on node 1, then node 3, then node 2
    /// for half an hour. After a whole-cluster restart it was placed on node
    /// 1 again, the query asked node 1 alone, and node 1's newest stored lines
    /// were half an hour old. Every live member holds some of an app's
    /// history, so every live member is asked.
    #[test]
    fn a_query_asks_every_live_member_not_just_where_the_app_runs_now() {
        let targets = query_targets(&["n1".to_string()], &members(&["n1", "n2", "n3"]));
        assert_eq!(reachable_ids(&targets), vec!["n1", "n2", "n3"]);
        assert!(targets.unreachable.is_empty());
    }

    /// Right after a restart nothing may be placed yet; the history is still
    /// on disk and the query still answers from it.
    #[test]
    fn an_unplaced_app_is_still_queried_everywhere() {
        let targets = query_targets(&[], &members(&["n1", "n2"]));
        assert_eq!(reachable_ids(&targets), vec!["n1", "n2"]);
    }

    /// A placed node gossip no longer lists can't be asked, and the answer
    /// says so rather than looking complete.
    #[test]
    fn a_placed_node_missing_from_membership_is_reported_unreachable() {
        let targets = query_targets(&["n4".to_string()], &members(&["n1"]));
        assert_eq!(reachable_ids(&targets), vec!["n1"]);
        assert_eq!(
            targets.unreachable,
            vec![NodeFailure {
                node_id: "n4".to_string(),
                reason: NodeFailureReason::NotInMembership,
            }]
        );
    }

    /// #2926: a node gossip marked suspect for a moment, 1 s after a fault
    /// window closed, was left out, and `relish logs --tail` returned another
    /// node's half-hour-old lines as the tail. A suspect node usually
    /// answers, so it's asked; the per-node deadline bounds the cost when it
    /// doesn't.
    #[test]
    fn a_suspect_member_is_still_asked() {
        let targets = query_targets(
            &["n2".to_string()],
            &[
                member("n1", NodeState::Alive),
                member("n2", NodeState::Suspect),
            ],
        );
        assert_eq!(reachable_ids(&targets), vec!["n1", "n2"]);
        assert!(targets.unreachable.is_empty());
        assert_eq!(targets.suspect, HashSet::from(["n2".to_string()]));
    }

    /// A dead or departed member isn't asked, and a placed one is named
    /// with the state gossip gives it, not as missing from the table.
    #[test]
    fn a_placed_dead_or_departed_member_is_named_with_its_state() {
        let targets = query_targets(
            &["n2".to_string(), "n3".to_string(), "n4".to_string()],
            &[
                member("n1", NodeState::Alive),
                member("n2", NodeState::Dead),
                member("n3", NodeState::Left),
            ],
        );
        assert_eq!(reachable_ids(&targets), vec!["n1"]);
        assert_eq!(
            targets.unreachable,
            vec![
                NodeFailure {
                    node_id: "n2".to_string(),
                    reason: NodeFailureReason::MemberDown {
                        state: NodeState::Dead
                    },
                },
                NodeFailure {
                    node_id: "n3".to_string(),
                    reason: NodeFailureReason::MemberDown {
                        state: NodeState::Left
                    },
                },
                NodeFailure {
                    node_id: "n4".to_string(),
                    reason: NodeFailureReason::NotInMembership,
                },
            ]
        );
    }

    /// A suspect node that fails to answer is flagged as suspect in its
    /// warning; an alive one isn't.
    #[test]
    fn a_failure_warning_says_whether_gossip_suspected_the_node() {
        let targets = query_targets(
            &[],
            &[
                member("n1", NodeState::Alive),
                member("n2", NodeState::Suspect),
            ],
        );
        let timed_out = |node: &str| NodeFailure {
            node_id: node.to_string(),
            reason: NodeFailureReason::TimedOut { after_ms: 10_000 },
        };
        assert_eq!(
            targets.warning(timed_out("n2")),
            LogQueryWarning::NodeFailed {
                node_id: "n2".to_string(),
                reason: NodeFailureReason::TimedOut { after_ms: 10_000 },
                suspect: true,
            }
        );
        assert_eq!(
            targets.warning(timed_out("n1")),
            LogQueryWarning::NodeFailed {
                node_id: "n1".to_string(),
                reason: NodeFailureReason::TimedOut { after_ms: 10_000 },
                suspect: false,
            }
        );
    }

    #[test]
    fn merge_empty_sources() {
        assert!(merge_node_logs(vec![]).is_empty());
    }

    #[test]
    fn merge_single_source_sorted() {
        let result = merge_node_logs(vec![node("n1", vec![entry(2, "b"), entry(1, "a")])]);
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].sequence, 1);
        assert_eq!(result[1].sequence, 2);
    }

    #[test]
    fn merge_multiple_sources_sorted() {
        let result = merge_node_logs(vec![
            node("n1", vec![entry(1, "a"), entry(3, "c")]),
            node("n2", vec![entry(2, "b"), entry(4, "d")]),
        ]);
        assert_eq!(result.len(), 4);
        let sequences: Vec<u64> = result.iter().map(|e| e.sequence).collect();
        assert_eq!(sequences, vec![1, 2, 3, 4]);
    }

    /// V02 soak regression: ten lines a second share one `timestamp`. The
    /// merge must keep them in the order the node sequenced them, not in
    /// whatever order they arrived.
    #[test]
    fn lines_sharing_a_second_come_back_in_sequence_order() {
        let mut shuffled: Vec<LogEntry> = (0..10)
            .map(|i| LogEntry {
                timestamp: 1_790_368_624,
                sequence: 1_790_368_624_000_000_000 + i * 100_000_000,
                instance: Some("soak-writer-0".to_string()),
                node: None,
                stream: LogStream::Stdout,
                line: format!("ACK {}", 968 + i),
            })
            .collect();
        shuffled.swap(1, 6);
        shuffled.swap(3, 7);

        let lines: Vec<String> = merge_node_logs(vec![node("n2", shuffled)])
            .into_iter()
            .map(|entry| entry.line)
            .collect();
        let expected: Vec<String> = (968..978).map(|n| format!("ACK {n}")).collect();
        assert_eq!(lines, expected);
    }

    /// An app that prints the same line twice in one second printed two
    /// lines; content-based dedup used to collapse them into one.
    #[test]
    fn repeated_identical_lines_from_one_node_both_survive() {
        let result = merge_node_logs(vec![node(
            "n1",
            vec![entry(1, "dup"), entry(2, "other"), entry(3, "dup")],
        )]);
        let lines: Vec<&str> = result.iter().map(|e| e.line.as_str()).collect();
        assert_eq!(lines, vec!["dup", "other", "dup"]);
    }

    /// The M4 case: two replicas each report the SAME line at the SAME
    /// instant. These are DISTINCT events (one per replica) and both must
    /// survive, because the dedup key includes the node identity.
    #[test]
    fn identical_lines_from_two_replicas_both_survive() {
        let result = merge_node_logs(vec![
            node("n1", vec![entry(5, "request handled")]),
            node("n2", vec![entry(5, "request handled")]),
        ]);
        assert_eq!(
            result.len(),
            2,
            "distinct per-replica events were merged away"
        );
    }

    /// Two nodes whose sequences tie exactly come back in node order, so the
    /// same query always renders the same way.
    #[test]
    fn exact_sequence_ties_break_on_node_id() {
        let result = merge_node_logs(vec![
            node("n2", vec![entry(5, "from n2")]),
            node("n1", vec![entry(5, "from n1")]),
        ]);
        let lines: Vec<&str> = result.iter().map(|e| e.line.as_str()).collect();
        assert_eq!(lines, vec!["from n1", "from n2"]);
    }

    /// V02 soak, 28 Sep 2026: an upgrade walk moved `soak-redis-client-0`
    /// from one node to another under the same name, and the merged tail
    /// showed `INCR 11632` before `INCR 11631` with nothing to say two runs
    /// on two clocks wrote them. Every merged line names its node.
    #[test]
    fn merged_entries_name_the_node_that_stored_them() {
        let result = merge_node_logs(vec![
            node("node-2", vec![entry(20, "INCR 11631")]),
            node("node-3", vec![entry(10, "INCR 11632")]),
        ]);
        let stored: Vec<(Option<&str>, &str)> = result
            .iter()
            .map(|e| (e.node.as_deref(), e.line.as_str()))
            .collect();
        assert_eq!(
            stored,
            vec![
                (Some("node-3"), "INCR 11632"),
                (Some("node-2"), "INCR 11631")
            ]
        );
    }

    /// A node whose response is duplicated across the wire (retransmit) still
    /// dedups within that node.
    #[test]
    fn cross_source_duplicates_from_same_node_dedup() {
        let result = merge_node_logs(vec![
            node("n1", vec![entry(1, "x")]),
            node("n1", vec![entry(1, "x")]),
        ]);
        assert_eq!(result.len(), 1);
    }

    #[test]
    fn entries_url_encodes_path_segments() {
        let url = build_entries_url("http://10.0.1.5:9117", "my app", "team/ns").unwrap();
        // Space and slash inside a segment must be percent-encoded, not
        // treated as a path separator.
        assert_eq!(
            url.as_str(),
            "http://10.0.1.5:9117/v1/logs/entries/my%20app/team%2Fns"
        );
    }

    // -- fan-out over a real local HTTP server (deterministic) --------------

    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::Mutex;

    fn log_query(grep: Option<&str>) -> LogQuery {
        LogQuery {
            app: "web".to_string(),
            namespace: "default".to_string(),
            grep: grep.map(str::to_string),
            ..Default::default()
        }
    }

    /// A `grep` value containing `&` and `?` must reach the node as one
    /// parameter's data, not split into extra query parameters (OBS6).
    #[tokio::test]
    async fn grep_value_with_ampersand_and_question_mark_transmitted_intact() {
        use axum::Router;
        use axum::extract::{Path, Query};
        use axum::routing::get;
        use std::collections::HashMap;

        let received: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let received_clone = Arc::clone(&received);
        let app = Router::new().route(
            "/v1/logs/entries/{app}/{namespace}",
            get(
                move |Path((_a, _n)): Path<(String, String)>,
                      Query(params): Query<HashMap<String, String>>| {
                    let received = Arc::clone(&received_clone);
                    async move {
                        *received.lock().await = params.get("grep").cloned();
                        axum::Json(Vec::<LogEntry>::new())
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });

        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let nodes = vec![("n1".to_string(), format!("http://{addr}"))];

        let tricky = "err&code?x=1";
        let result = fan_out_query(
            &log_query(Some(tricky)),
            &nodes,
            &client,
            Duration::from_secs(5),
            None,
        )
        .await
        .unwrap();
        assert!(
            result.failures.is_empty(),
            "unexpected failures: {:?}",
            result.failures
        );

        // Poll for the captured value rather than sleeping.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let got = loop {
            if let Some(g) = received.lock().await.clone() {
                break g;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!("node never received the request");
            }
            tokio::task::yield_now().await;
        };
        assert_eq!(got, tricky, "grep value mangled in transit");
    }

    /// F07 part 2: every node applies the instance and end-time filters too,
    /// so they travel with the fan-out.
    #[tokio::test]
    async fn instance_and_end_reach_every_node() {
        use axum::Router;
        use axum::extract::{Path, Query};
        use axum::routing::get;
        use std::collections::HashMap;

        let received: Arc<Mutex<Option<HashMap<String, String>>>> = Arc::new(Mutex::new(None));
        let captured = Arc::clone(&received);
        let app = Router::new().route(
            "/v1/logs/entries/{app}/{namespace}",
            get(
                move |Path((_a, _n)): Path<(String, String)>,
                      Query(params): Query<HashMap<String, String>>| {
                    let captured = Arc::clone(&captured);
                    async move {
                        *captured.lock().await = Some(params);
                        axum::Json(Vec::<LogEntry>::new())
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        let client = reqwest::Client::new();
        let nodes = vec![("n1".to_string(), format!("http://{addr}"))];
        let query = LogQuery {
            instance: Some("default__web-2".into()),
            end: Some(1_700_000_000),
            stream: Some(crate::ketchup::types::LogStream::Stderr),
            ..log_query(None)
        };

        fan_out_query(&query, &nodes, &client, Duration::from_secs(5), None)
            .await
            .unwrap();

        let params = received.lock().await.clone().expect("node never asked");
        assert_eq!(
            params.get("instance").map(String::as_str),
            Some("default__web-2")
        );
        assert_eq!(params.get("end").map(String::as_str), Some("1700000000"));
        assert_eq!(params.get("stream").map(String::as_str), Some("stderr"));
    }

    /// An unreachable node is reported as a partial failure, not folded into
    /// a silent empty success (OBS6).
    #[tokio::test]
    async fn unreachable_node_is_a_partial_failure() {
        // Generous timeouts: the refusal is immediate, and 200-500 ms turned
        // a busy host's slow refusal into a timeout instead (#2955).
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap();
        // Port 1 on loopback refuses connections immediately.
        let nodes = vec![("dead-node".to_string(), "http://127.0.0.1:1".to_string())];

        let result = fan_out_query(
            &log_query(None),
            &nodes,
            &client,
            Duration::from_secs(20),
            None,
        )
        .await
        .unwrap();

        assert!(result.entries.is_empty());
        assert_eq!(
            result.failures.len(),
            1,
            "failure was swallowed as empty success"
        );
        assert_eq!(result.failures[0].node_id, "dead-node");
        // The cause from deep in reqwest's error chain survives, not just
        // "error sending request".
        match &result.failures[0].reason {
            NodeFailureReason::Transport { detail } => assert!(
                detail.to_lowercase().contains("refused")
                    || detail.to_lowercase().contains("connect"),
                "{detail}"
            ),
            other => panic!("expected a transport failure, got {other:?}"),
        }
    }

    /// A node returning a non-2xx status is a failure, not empty success.
    #[tokio::test]
    async fn error_status_node_is_a_partial_failure() {
        use axum::Router;
        use axum::http::StatusCode;
        use axum::routing::get;

        let app = Router::new().route(
            "/v1/logs/entries/{app}/{namespace}",
            get(|| async { (StatusCode::INTERNAL_SERVER_ERROR, "log store unavailable") }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });

        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let nodes = vec![("n1".to_string(), format!("http://{addr}"))];

        let result = fan_out_query(
            &log_query(None),
            &nodes,
            &client,
            Duration::from_secs(5),
            None,
        )
        .await
        .unwrap();
        assert_eq!(result.failures.len(), 1);
        assert_eq!(
            result.failures[0].reason,
            NodeFailureReason::HttpStatus {
                status: 500,
                body: "log store unavailable".to_string(),
            }
        );
    }

    /// A 2xx answer that isn't a list of entries is the node's fault, and
    /// says so, rather than passing for a network problem.
    #[tokio::test]
    async fn unparseable_body_is_a_bad_body_failure() {
        use axum::Router;
        use axum::routing::get;

        let app = Router::new().route(
            "/v1/logs/entries/{app}/{namespace}",
            get(|| async { "not json" }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });

        let result = fan_out_query(
            &log_query(None),
            &[("n1".to_string(), format!("http://{addr}"))],
            &reqwest::Client::new(),
            Duration::from_secs(5),
            None,
        )
        .await
        .unwrap();
        assert_eq!(result.failures.len(), 1);
        assert!(
            matches!(result.failures[0].reason, NodeFailureReason::BadBody { .. }),
            "{:?}",
            result.failures[0].reason
        );
    }
}
