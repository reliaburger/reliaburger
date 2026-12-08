//! `relish port-forward`: reach one instance's port from this machine
//! (#2111).
//!
//! The command finds the instance, asks the node that runs it whether the
//! port can be reached, and listens on a local port. Each connection to the
//! local port gets its own WebSocket to that node, through the entry node's
//! relay when the node can't be reached directly, and
//! [`crate::bun::port_forward::bridge`] copies bytes both ways. Every few
//! seconds the command checks that the instance still runs; when it stops or
//! is replaced, the forward ends and says so.

use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use crate::bun::port_forward::{
    BridgeEnd, CLOSE_INSTANCE_GONE, CLOSE_NORMAL, ForwardQuery, ForwardTarget, Stop, names_instance,
};

use super::client::BunClient;
use super::output::print_output;
use super::{CommandOutcome, OutputFormat, RelishError};

/// How long finding the instance may take before the command gives up.
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(10);

/// How often the command checks that its instance still runs.
const WATCH_INTERVAL: Duration = Duration::from_secs(2);

/// How long open connections get to close cleanly when the forward ends.
const TEARDOWN_TIMEOUT: Duration = Duration::from_secs(3);

/// `<namespace>/<app>[:instance]`, parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardTargetSpec {
    pub namespace: String,
    pub app: String,
    /// The instance asked for: its id, its id without the namespace, or its
    /// ordinal.
    pub instance: Option<String>,
}

impl ForwardTargetSpec {
    /// Parse `<namespace>/<app>[:instance]`. Without a `/`, the app is in
    /// `default_namespace`.
    pub fn parse(text: &str, default_namespace: &str) -> Result<Self, RelishError> {
        let invalid = |reason: &str| RelishError::InvalidArgument {
            argument: "TARGET".to_string(),
            reason: format!("{text:?}: {reason}; expected <namespace>/<app>[:instance]"),
        };
        let (namespace, rest) = match text.split_once('/') {
            Some((namespace, rest)) => (namespace, rest),
            None => (default_namespace, text),
        };
        let (app, instance) = match rest.split_once(':') {
            Some((app, instance)) => (app, Some(instance)),
            None => (rest, None),
        };
        if namespace.is_empty() {
            return Err(invalid("the namespace is empty"));
        }
        if app.is_empty() {
            return Err(invalid("the app is empty"));
        }
        if instance.is_some_and(str::is_empty) {
            return Err(invalid("the instance after ':' is empty"));
        }
        if app.contains('/') || namespace.contains(':') {
            return Err(invalid("too many parts"));
        }
        Ok(Self {
            namespace: namespace.to_string(),
            app: app.to_string(),
            instance: instance.map(str::to_string),
        })
    }
}

/// `<local>:<remote>`, `<port>` (the same on both ends), or `:<remote>` (any
/// free local port), parsed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ForwardPorts {
    /// The local port; `0` asks the system for a free one.
    pub local: u16,
    /// The port inside the instance.
    pub remote: u16,
}

impl ForwardPorts {
    /// Parse a port pair.
    pub fn parse(text: &str) -> Result<Self, RelishError> {
        let invalid = |reason: &str| RelishError::InvalidArgument {
            argument: "PORTS".to_string(),
            reason: format!("{text:?}: {reason}; expected <local>:<remote>, <port> or :<remote>"),
        };
        let port = |part: &str| -> Result<u16, RelishError> {
            part.parse::<u16>()
                .map_err(|_| invalid(&format!("{part:?} isn't a port number")))
        };
        let (local, remote) = match text.split_once(':') {
            Some(("", remote)) => (0, port(remote)?),
            Some((local, remote)) => (port(local)?, port(remote)?),
            None => {
                let both = port(text)?;
                (both, both)
            }
        };
        if remote == 0 {
            return Err(invalid("the remote port can't be 0"));
        }
        Ok(Self { local, remote })
    }
}

/// The instance a forward reaches, and the client that reaches its node.
#[derive(Clone)]
pub struct Located {
    /// The node that runs the instance, as the cluster names it (`local`
    /// for a single node).
    pub node: String,
    /// A client whose requests reach that node.
    pub client: BunClient,
    /// What the node answered: the instance, its port and its start.
    pub target: ForwardTarget,
}

/// Find the instance to forward to, and ask its node whether `port` can be
/// reached.
///
/// With an instance named, the node that runs it. Without, the running
/// instance with the lowest id across the cluster, on the lowest-named node
/// that has it, so the same command reaches the same instance every time.
/// The tunnel then goes to that node, not to whichever node answered first.
pub async fn locate(
    entry: &BunClient,
    spec: &ForwardTargetSpec,
    port: u16,
) -> Result<Located, RelishError> {
    let nodes = tokio::time::timeout(DISCOVERY_TIMEOUT, entry.nodes())
        .await
        .map_err(|_| RelishError::RequestTimeout)??;
    let candidates: Vec<(String, BunClient)> = if nodes.is_empty() {
        vec![("local".to_string(), entry.clone())]
    } else {
        nodes
            .into_iter()
            .filter(|node| node.state == "alive")
            .filter_map(|node| {
                super::wtf::node_client(entry, &node)
                    .ok()
                    .map(|client| (node.node_id, client))
            })
            .collect()
    };
    let statuses =
        futures_util::future::join_all(candidates.into_iter().map(|(node, client)| async move {
            let result = tokio::time::timeout(DISCOVERY_TIMEOUT, client.status()).await;
            (node, client, result)
        }))
        .await;
    let mut running: Vec<(String, String, BunClient)> = Vec::new();
    for (node, client, result) in statuses {
        let Ok(Ok(instances)) = result else { continue };
        for instance in instances {
            let wanted = spec.instance.as_deref().is_none_or(|wanted| {
                names_instance(&instance.id, &spec.app, &spec.namespace, wanted)
            });
            if instance.app_name == spec.app
                && instance.namespace == spec.namespace
                && instance.state == "running"
                && wanted
            {
                running.push((instance.id, node.clone(), client.clone()));
            }
        }
    }
    let Some((instance, node, client)) = running
        .into_iter()
        .min_by(|left, right| (&left.0, &left.1).cmp(&(&right.0, &right.1)))
    else {
        let what = match &spec.instance {
            Some(instance) => format!(
                "instance {instance:?} of {}/{} isn't running on any reachable node",
                spec.namespace, spec.app
            ),
            None => format!(
                "no running instance of {}/{} was found on a reachable node",
                spec.namespace, spec.app
            ),
        };
        return Err(RelishError::ApiError {
            status: 404,
            body: what,
        });
    };
    let target = client
        .port_forward_target(
            &spec.app,
            &spec.namespace,
            &ForwardQuery {
                port: Some(port),
                instance: Some(instance),
                generation: None,
            },
        )
        .await
        .map_err(readable_refusal)?;
    Ok(Located {
        node,
        client,
        target,
    })
}

/// What `relish port-forward` prints once it listens.
#[derive(Debug, serde::Serialize)]
pub struct ForwardReady {
    pub local_address: SocketAddr,
    pub namespace: String,
    pub app: String,
    pub instance: String,
    pub node: String,
    pub port: u16,
}

impl std::fmt::Display for ForwardReady {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(
            f,
            "Forwarding {} -> {}/{} instance {} port {} (node {})",
            self.local_address, self.namespace, self.app, self.instance, self.port, self.node
        )?;
        writeln!(f, "Press Ctrl-C to stop.")
    }
}

/// Why a forward ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForwardEnd {
    /// The caller stopped it (Ctrl-C, or the `stop` future).
    Stopped,
    /// The instance stopped or was replaced; the node's reason.
    InstanceGone(String),
}

/// Serve `listener`, tunnelling each connection to `located`'s instance,
/// until `stop` resolves or the instance goes.
///
/// On the way out every open connection is closed, so nothing is left on
/// the node: each node-side tunnel ends with its WebSocket.
pub async fn serve(
    listener: tokio::net::TcpListener,
    spec: &ForwardTargetSpec,
    located: &Located,
    stop: impl Future<Output = ()>,
) -> ForwardEnd {
    let ending = tokio_util::sync::CancellationToken::new();
    let (gone_tx, mut gone_rx) = tokio::sync::mpsc::channel::<String>(4);
    let query = ForwardQuery {
        port: Some(located.target.port),
        instance: Some(located.target.instance.clone()),
        generation: Some(located.target.generation),
    };
    let mut connections = tokio::task::JoinSet::new();
    connections.spawn(watch_instance(
        located.client.clone(),
        spec.clone(),
        query.clone(),
        gone_tx.clone(),
        ending.clone(),
    ));
    tokio::pin!(stop);
    let end = loop {
        tokio::select! {
            () = &mut stop => break ForwardEnd::Stopped,
            Some(reason) = gone_rx.recv() => break ForwardEnd::InstanceGone(reason),
            accepted = listener.accept() => {
                let tcp = match accepted {
                    Ok((tcp, _)) => tcp,
                    Err(error) => {
                        eprintln!("port-forward: accepting a connection failed: {error}");
                        continue;
                    }
                };
                let _ = tcp.set_nodelay(true);
                connections.spawn(tunnel_connection(
                    tcp,
                    located.client.clone(),
                    spec.clone(),
                    query.clone(),
                    gone_tx.clone(),
                    ending.clone(),
                ));
            }
            // Reap finished connections, so a long forward doesn't keep one
            // entry per connection it ever served.
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
        }
    };
    drop(listener);
    ending.cancel();
    let drained = tokio::time::timeout(TEARDOWN_TIMEOUT, async {
        while connections.join_next().await.is_some() {}
    })
    .await;
    if drained.is_err() {
        connections.abort_all();
    }
    end
}

/// Check every [`WATCH_INTERVAL`] that the instance still runs, and say why
/// when it doesn't. A node that doesn't answer isn't an instance gone.
async fn watch_instance(
    client: BunClient,
    spec: ForwardTargetSpec,
    query: ForwardQuery,
    gone: tokio::sync::mpsc::Sender<String>,
    ending: tokio_util::sync::CancellationToken,
) {
    loop {
        tokio::select! {
            () = ending.cancelled() => return,
            () = tokio::time::sleep(WATCH_INTERVAL) => {}
        }
        let answer = client
            .port_forward_target(&spec.app, &spec.namespace, &query)
            .await;
        if let Err(RelishError::ApiError {
            status: 404 | 410,
            body,
        }) = answer
        {
            let _ = gone.send(refusal_reason(&body)).await;
            return;
        }
    }
}

/// An API refusal with the node's JSON reduced to its `error` text, so the
/// person reads the reason, not `{"error":…}`.
fn readable_refusal(error: RelishError) -> RelishError {
    match error {
        RelishError::ApiError { status, body } => RelishError::ApiError {
            status,
            body: refusal_reason(&body),
        },
        other => other,
    }
}

/// Listen on `address` at the local port, saying what to do when it's taken.
async fn listen(
    address: IpAddr,
    ports: ForwardPorts,
) -> Result<tokio::net::TcpListener, RelishError> {
    tokio::net::TcpListener::bind(SocketAddr::new(address, ports.local))
        .await
        .map_err(|error| {
            let hint = if error.kind() == std::io::ErrorKind::AddrInUse {
                format!(
                    "; pick another local port, or :{} for any free one",
                    ports.remote
                )
            } else {
                String::new()
            };
            RelishError::InvalidArgument {
                argument: "PORTS".to_string(),
                reason: format!("can't listen on {address}:{}: {error}{hint}", ports.local),
            }
        })
}

/// The `error` of a node's JSON refusal, or the body as it came.
fn refusal_reason(body: &str) -> String {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|value| value.get("error")?.as_str().map(str::to_string))
        .unwrap_or_else(|| body.trim().to_string())
}

/// Tunnel one accepted connection until either side is done or the forward
/// ends.
async fn tunnel_connection(
    tcp: tokio::net::TcpStream,
    client: BunClient,
    spec: ForwardTargetSpec,
    query: ForwardQuery,
    gone: tokio::sync::mpsc::Sender<String>,
    ending: tokio_util::sync::CancellationToken,
) {
    let socket = match client
        .ws_port_forward(&spec.app, &spec.namespace, &query)
        .await
    {
        Ok(socket) => socket,
        Err(RelishError::ApiError {
            status: 404 | 410,
            body,
        }) => {
            let _ = gone.send(refusal_reason(&body)).await;
            return;
        }
        Err(RelishError::ApiError { status, body }) => {
            eprintln!(
                "port-forward: the node refused a connection ({status}): {}",
                refusal_reason(&body)
            );
            return;
        }
        Err(error) => {
            eprintln!("port-forward: opening a connection failed: {error}");
            return;
        }
    };
    let stop = async move {
        ending.cancelled().await;
        Stop {
            code: CLOSE_NORMAL,
            reason: "the forward ended".to_string(),
        }
    };
    match crate::bun::port_forward::bridge(tcp, socket, stop).await {
        BridgeEnd::PeerClosed {
            code: CLOSE_INSTANCE_GONE,
            reason,
        } => {
            let _ = gone.send(reason).await;
        }
        BridgeEnd::PeerClosed { code, reason } if code != CLOSE_NORMAL => {
            eprintln!("port-forward: the node closed a connection ({code}): {reason}");
        }
        BridgeEnd::Failed(reason) => {
            eprintln!("port-forward: a connection broke: {reason}");
        }
        BridgeEnd::PeerClosed { .. } | BridgeEnd::Finished | BridgeEnd::Stopped(_) => {}
    }
}

/// `relish port-forward <namespace>/<app>[:instance] <local>:<remote>`.
pub async fn port_forward(
    target: &str,
    ports: &str,
    address: IpAddr,
    namespace: &str,
    output: OutputFormat,
) -> Result<CommandOutcome, RelishError> {
    let spec = ForwardTargetSpec::parse(target, namespace)?;
    let ports = ForwardPorts::parse(ports)?;
    let entry = BunClient::default_local();
    let located = locate(&entry, &spec, ports.remote).await?;
    let listener = listen(address, ports).await?;
    let local_address = listener
        .local_addr()
        .map_err(|error| RelishError::WebSocket(error.to_string()))?;
    print_output(
        &ForwardReady {
            local_address,
            namespace: spec.namespace.clone(),
            app: spec.app.clone(),
            instance: located.target.instance.clone(),
            node: located.node.clone(),
            port: located.target.port,
        },
        output,
    )?;
    let stop = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    match serve(listener, &spec, &located, stop).await {
        ForwardEnd::Stopped => Ok(CommandOutcome::Clean),
        ForwardEnd::InstanceGone(reason) => Err(RelishError::PortForwardClosed { reason }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_target_names_namespace_app_and_instance() {
        assert_eq!(
            ForwardTargetSpec::parse("team/web:1", "default").unwrap(),
            ForwardTargetSpec {
                namespace: "team".into(),
                app: "web".into(),
                instance: Some("1".into())
            }
        );
        assert_eq!(
            ForwardTargetSpec::parse("team/web", "default").unwrap(),
            ForwardTargetSpec {
                namespace: "team".into(),
                app: "web".into(),
                instance: None
            }
        );
        // Without a namespace, the app is in --namespace's.
        assert_eq!(
            ForwardTargetSpec::parse("web:team__web-0", "staging").unwrap(),
            ForwardTargetSpec {
                namespace: "staging".into(),
                app: "web".into(),
                instance: Some("team__web-0".into())
            }
        );
    }

    #[test]
    fn a_malformed_target_is_refused() {
        for text in ["", "/web", "team/", "team/web:", "a/b/c", "team:x/web"] {
            assert!(
                matches!(
                    ForwardTargetSpec::parse(text, "default"),
                    Err(RelishError::InvalidArgument { .. })
                ),
                "{text:?}"
            );
        }
    }

    #[test]
    fn ports_take_three_forms() {
        assert_eq!(
            ForwardPorts::parse("8080:80").unwrap(),
            ForwardPorts {
                local: 8080,
                remote: 80
            }
        );
        assert_eq!(
            ForwardPorts::parse("5432").unwrap(),
            ForwardPorts {
                local: 5432,
                remote: 5432
            }
        );
        assert_eq!(
            ForwardPorts::parse(":80").unwrap(),
            ForwardPorts {
                local: 0,
                remote: 80
            }
        );
    }

    #[test]
    fn malformed_ports_are_refused() {
        for text in [
            "",
            "http",
            "8080:",
            "8080:http",
            "70000:80",
            "80:0",
            "0",
            "1:2:3",
        ] {
            assert!(
                matches!(
                    ForwardPorts::parse(text),
                    Err(RelishError::InvalidArgument { .. })
                ),
                "{text:?}"
            );
        }
    }

    #[test]
    fn a_refusal_reads_as_the_nodes_error() {
        assert_eq!(
            refusal_reason(r#"{"error":"instance default__web-0 was replaced"}"#),
            "instance default__web-0 was replaced"
        );
        assert_eq!(refusal_reason("plain text\n"), "plain text");
    }

    /// A node's 400 used to reach the terminal as `{"error":"…"}`.
    #[test]
    fn a_refused_target_reads_without_its_json() {
        let error = readable_refusal(RelishError::ApiError {
            status: 400,
            body: r#"{"error":"only its own port can be forwarded (18080)"}"#.into(),
        });
        assert_eq!(
            error.to_string(),
            "API error (status 400): only its own port can be forwarded (18080)"
        );
    }

    #[test]
    fn a_bad_ports_argument_is_named_as_the_argument_not_a_flag() {
        let error = ForwardPorts::parse("80:").unwrap_err().to_string();
        assert!(error.starts_with("invalid PORTS: "), "{error}");
        assert!(!error.contains("--ports"), "{error}");
    }

    #[tokio::test]
    async fn a_taken_local_port_says_how_to_pick_another() {
        let taken = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ports = ForwardPorts {
            local: taken.local_addr().unwrap().port(),
            remote: 80,
        };
        let error = listen("127.0.0.1".parse().unwrap(), ports)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("pick another local port, or :80"), "{error}");
    }
}
