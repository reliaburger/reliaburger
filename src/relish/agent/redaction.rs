//! Addresses in the text an agent answer carries, replaced (#2810).
//!
//! `relish agent logs`, `timeline`, `context` and `diagnose` carry text an
//! app wrote: log lines, and event messages that can quote them. Wrapping it
//! in [`Untrusted`](super::untrusted::Untrusted) already redacts its secrets.
//! A [`Redactor`] then replaces its IPv4 and IPv6 addresses, the way `relish
//! agent report` does, so an address an app logged doesn't travel on to
//! whatever the agent writes next:
//!
//! - an address of one of the cluster's own nodes becomes that node's name,
//!   which the answer already carries in its `node` fields, so the agent can
//!   still tell that `web` timed out calling `node-3`;
//! - any other address becomes an alias, `ipv4-1` or `ipv6-1`. One redactor
//!   serves one answer, so the same address has the same alias on every
//!   line of it, and lines stay comparable. The next call starts again at
//!   `ipv4-1`.
//!
//! Loopback and unspecified addresses (`127.0.0.1`, `::`) stay: they say
//! nothing about where the cluster runs. An address the same as two nodes'
//! (nodes behind one address, on different ports) is aliased, not named,
//! since either name could be wrong.
//!
//! The answer's `redactions` summary counts what was replaced, so the agent
//! knows an `ipv4-1` or a `[redacted]` is Reliaburger's doing, not the app's.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::LazyLock;
use std::time::Duration;

use regex::{Captures, Regex};
use schemars::JsonSchema;
use serde::Serialize;

use crate::bun::agent::NodeStatus;
use crate::redact::RedactionCounts;
use crate::relish::client::BunClient;

/// How long an answer waits for the node list before it aliases every
/// address instead.
const NODES_TIMEOUT: Duration = Duration::from_secs(5);

/// A run of numbers joined by dots; an IPv4 address when it has exactly
/// four parts that fit in a byte, which `Ipv4Addr::from_str` checks. Taking
/// the whole run means `1.2.3.4.5` is left alone rather than half-aliased.
static DOTTED_NUMBERS: LazyLock<Regex> = LazyLock::new(|| pattern(r"\b[0-9]+(?:\.[0-9]+)+\b"));

/// Hex digits, colons and dots (for `::ffff:10.0.0.1`), as long as an
/// IPv6 address can be; `Ipv6Addr::from_str` decides.
static IPV6_CANDIDATE: LazyLock<Regex> = LazyLock::new(|| pattern(r"[0-9A-Fa-f:.]{2,45}"));

/// Compile one of this module's patterns.
///
/// Each is a literal the tests below compile, so a typo fails `cargo test`,
/// never an answer; the `expect` can't fire in a binary that passed them.
fn pattern(source: &str) -> Regex {
    Regex::new(source).expect("the address patterns are valid regexes")
}

/// `text` with every IPv4 address that isn't loopback or unspecified
/// replaced by what `replace` returns for it. `relish agent report` and the
/// agent answers share it, so they agree on what an address is.
pub(crate) fn replace_ipv4(
    text: &str,
    mut replace: impl FnMut(&str, Ipv4Addr) -> String,
) -> String {
    DOTTED_NUMBERS
        .replace_all(text, |captures: &Captures| {
            let candidate = &captures[0];
            match candidate.parse::<Ipv4Addr>() {
                Ok(address) if !(address.is_loopback() || address.is_unspecified()) => {
                    replace(candidate, address)
                }
                _ => candidate.to_string(),
            }
        })
        .into_owned()
}

/// `text` with every IPv6 address that isn't loopback or unspecified
/// replaced by what `replace` returns for it.
pub(crate) fn replace_ipv6(
    text: &str,
    mut replace: impl FnMut(&str, Ipv6Addr) -> String,
) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for found in IPV6_CANDIDATE.find_iter(text) {
        let candidate = found.as_str();
        // A hex run glued to a word (`Self::dead`) is code, not an address;
        // the regex crate has no lookbehind, so check here.
        let glued_before = text[..found.start()]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_alphanumeric() || c == '_');
        let glued_after = text[found.end()..]
            .chars()
            .next()
            .is_some_and(|c| c.is_alphanumeric() || c == '_');
        if candidate.matches(':').count() < 2 || glued_before || glued_after {
            continue;
        }
        let Ok(address) = candidate.parse::<Ipv6Addr>() else {
            continue;
        };
        if address.is_loopback() || address.is_unspecified() {
            continue;
        }
        out.push_str(&text[last..found.start()]);
        out.push_str(&replace(candidate, address));
        last = found.end();
    }
    out.push_str(&text[last..]);
    out
}

/// The cluster's nodes by address, so an address of one reads as its name.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NodeAddresses {
    by_address: BTreeMap<IpAddr, String>,
}

impl NodeAddresses {
    /// The addresses `nodes` gossip and serve their API on.
    pub fn from_nodes(nodes: &[NodeStatus]) -> Self {
        Self::from_pairs(nodes.iter().flat_map(|node| {
            let api = node.api_address.map(|address| address.to_string());
            std::iter::once((node.node_id.clone(), node.address.clone()))
                .chain(api.map(|address| (node.node_id.clone(), address)))
        }))
    }

    /// From `(node, address)` pairs; an address is `ip` or `ip:port`, and
    /// anything else (a host name) is skipped.
    pub fn from_pairs(pairs: impl IntoIterator<Item = (String, String)>) -> Self {
        let mut named: BTreeMap<IpAddr, BTreeSet<String>> = BTreeMap::new();
        for (node, address) in pairs {
            if let Some(ip) = ip_of(&address) {
                named.entry(ip).or_default().insert(node);
            }
        }
        let by_address = named
            .into_iter()
            .filter(|(ip, _)| !(ip.is_loopback() || ip.is_unspecified()))
            .filter_map(|(ip, nodes)| {
                // Two nodes behind one address: naming either could be wrong.
                let mut nodes = nodes.into_iter();
                match (nodes.next(), nodes.next()) {
                    (Some(node), None) => Some((ip, node)),
                    _ => None,
                }
            })
            .collect();
        NodeAddresses { by_address }
    }

    /// The cluster's nodes, or none when the list can't be read in time:
    /// then every address is aliased, which gives nothing away.
    pub async fn fetch(client: &BunClient) -> Self {
        match tokio::time::timeout(NODES_TIMEOUT, client.nodes()).await {
            Ok(Ok(nodes)) => Self::from_nodes(&nodes),
            _ => Self::default(),
        }
    }
}

/// The IP address in `ip` or `ip:port` (`[ip]:port` for IPv6).
fn ip_of(address: &str) -> Option<IpAddr> {
    address
        .parse::<SocketAddr>()
        .map(|socket| socket.ip())
        .or_else(|_| address.parse::<IpAddr>())
        .ok()
}

/// The rule name for an IPv4 address replaced with an alias such as
/// `ipv4-1`, as `relish agent report`'s manifest names it.
pub const IPV4_ADDRESS: &str = "ipv4_address";
/// The rule name for an IPv6 address replaced with an alias such as `ipv6-1`.
pub const IPV6_ADDRESS: &str = "ipv6_address";
/// The rule name for a cluster node's address replaced with its name.
pub const NODE_ADDRESS: &str = "node_address";

/// How many times each rule replaced something in an answer's text: the
/// secret rules (`reliaburger_token`, `jwt` and so on) and `ipv4_address`,
/// `ipv6_address` and `node_address`. A rule that never fired is absent.
// For the Rust reader: `transparent` serialises the struct as the one map
// it wraps, the way `relish agent report`'s manifest lists rules. A map
// rather than a field per rule keeps the schema every agent answer carries
// small (#2810).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(transparent)]
pub struct RedactionSummary(BTreeMap<String, usize>);

impl RedactionSummary {
    /// How many times `rule` fired.
    pub fn count(&self, rule: &str) -> usize {
        self.0.get(rule).copied().unwrap_or(0)
    }

    fn add(&mut self, rule: &str, count: usize) {
        *self.0.entry(rule.to_string()).or_insert(0) += count;
    }
}

/// Replaces the addresses in one answer's text and counts what it, and the
/// secret rules before it, replaced.
#[derive(Debug, Clone, Default)]
pub struct Redactor {
    nodes: NodeAddresses,
    aliases: BTreeMap<IpAddr, String>,
    issued_ipv4: usize,
    issued_ipv6: usize,
    summary: RedactionSummary,
}

impl Redactor {
    /// A redactor for one answer, naming `nodes`' addresses.
    pub fn new(nodes: NodeAddresses) -> Self {
        Redactor {
            nodes,
            ..Redactor::default()
        }
    }

    /// `text` with its addresses replaced.
    ///
    /// ```
    /// use reliaburger::relish::agent::redaction::{NodeAddresses, Redactor};
    ///
    /// let nodes = NodeAddresses::from_pairs([("node-3".to_string(), "10.0.0.3:9443".to_string())]);
    /// let mut redactor = Redactor::new(nodes);
    /// assert_eq!(
    ///     redactor.addresses("10.0.0.3 timed out; retrying 192.168.1.7, then 192.168.1.7"),
    ///     "node-3 timed out; retrying ipv4-1, then ipv4-1"
    /// );
    /// assert_eq!(redactor.summary().count("ipv4_address"), 2);
    /// assert_eq!(redactor.summary().count("node_address"), 1);
    /// ```
    pub fn addresses(&mut self, text: &str) -> String {
        let text = replace_ipv4(text, |_, address| self.replacement(IpAddr::V4(address)));
        replace_ipv6(&text, |_, address| self.replacement(IpAddr::V6(address)))
    }

    /// Count the secrets the rules redacted from a text this answer carries.
    pub(crate) fn count_secrets(&mut self, counts: &RedactionCounts) {
        for (rule, count) in counts.iter() {
            self.summary.add(rule.name(), count);
        }
    }

    /// What has been replaced so far.
    pub fn summary(&self) -> RedactionSummary {
        self.summary.clone()
    }

    /// The node's name for `address`, or its alias, handing out the next
    /// one the first time it's seen.
    fn replacement(&mut self, address: IpAddr) -> String {
        if let Some(node) = self.nodes.by_address.get(&address) {
            self.summary.add(NODE_ADDRESS, 1);
            return node.clone();
        }
        match address {
            IpAddr::V4(_) => self.summary.add(IPV4_ADDRESS, 1),
            IpAddr::V6(_) => self.summary.add(IPV6_ADDRESS, 1),
        }
        if let Some(alias) = self.aliases.get(&address) {
            return alias.clone();
        }
        let alias = match address {
            IpAddr::V4(_) => {
                self.issued_ipv4 += 1;
                format!("ipv4-{}", self.issued_ipv4)
            }
            IpAddr::V6(_) => {
                self.issued_ipv6 += 1;
                format!("ipv6-{}", self.issued_ipv6)
            }
        };
        self.aliases.insert(address, alias.clone());
        alias
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn redactor(nodes: &[(&str, &str)]) -> Redactor {
        Redactor::new(NodeAddresses::from_pairs(
            nodes
                .iter()
                .map(|(node, address)| (node.to_string(), address.to_string())),
        ))
    }

    #[test]
    fn the_patterns_compile() {
        assert!(DOTTED_NUMBERS.is_match("10.0.0.1"));
        assert!(IPV6_CANDIDATE.is_match("fd00::1"));
    }

    #[test]
    fn the_same_address_keeps_its_alias_and_each_new_one_gets_the_next() {
        let mut redactor = redactor(&[]);
        let first = redactor.addresses("dial 10.1.2.3:5432: refused; dial 10.9.9.9 ok");
        let second = redactor.addresses("dial 10.1.2.3:5432 again, fd00::7 and [fd00:0::7]:80");
        assert_eq!(first, "dial ipv4-1:5432: refused; dial ipv4-2 ok");
        assert_eq!(second, "dial ipv4-1:5432 again, ipv6-1 and [ipv6-1]:80");
        let summary = redactor.summary();
        assert_eq!(summary.count(IPV4_ADDRESS), 3);
        assert_eq!(summary.count(IPV6_ADDRESS), 2);
        assert_eq!(summary.count(NODE_ADDRESS), 0);
    }

    #[test]
    fn a_nodes_address_becomes_its_name() {
        let mut redactor = redactor(&[("node-2", "10.0.0.2:9443"), ("node-6", "[fd00::6]:9443")]);
        assert_eq!(
            redactor.addresses("GET http://10.0.0.2:8080/prices from fd00::6 timed out"),
            "GET http://node-2:8080/prices from node-6 timed out"
        );
        assert_eq!(redactor.summary().count(NODE_ADDRESS), 2);
    }

    #[test]
    fn an_address_two_nodes_share_is_aliased_not_named() {
        let mut redactor = redactor(&[("node-1", "10.0.0.9:9443"), ("node-2", "10.0.0.9:9444")]);
        assert_eq!(redactor.addresses("10.0.0.9"), "ipv4-1");
    }

    #[test]
    fn loopback_unspecified_versions_and_code_are_left_alone() {
        let mut redactor = redactor(&[]);
        let text = "bound 127.0.0.1:80 and [::1]:80 and 0.0.0.0, v1.2.3, 1.2.3.4.5, \
                    12:34:56, Self::dead";
        assert_eq!(redactor.addresses(text), text);
        assert_eq!(redactor.summary(), RedactionSummary::default());
    }

    /// #2826's `replicas-unknown` lines name the node and a time, never an
    /// address, and the time isn't taken for one.
    #[test]
    fn a_state_unknown_since_line_is_left_alone() {
        let mut redactor = redactor(&[("gym-3", "10.0.0.3:9443")]);
        let text = "ledger: 1 replica on gym-3, state unknown since 2026-12-08T13:41:40Z \
                    (node unreachable)";
        assert_eq!(redactor.addresses(text), text);
        assert_eq!(redactor.summary(), RedactionSummary::default());
    }

    #[test]
    fn host_names_in_the_node_list_are_skipped() {
        let nodes =
            NodeAddresses::from_pairs([("node-1".to_string(), "wolf4.lan:9443".to_string())]);
        assert_eq!(nodes, NodeAddresses::default());
    }

    #[test]
    fn secrets_are_counted_by_rule() {
        let mut counts = RedactionCounts::default();
        let redacted = crate::redact::redact("keys rbrg_0123abcd and rbrg_4567efgh", &mut counts);
        assert_eq!(redacted, "keys rbrg_[redacted] and rbrg_[redacted]");
        let mut redactor = redactor(&[]);
        redactor.count_secrets(&counts);
        assert_eq!(
            serde_json::to_value(redactor.summary()).unwrap(),
            serde_json::json!({"reliaburger_token": 2})
        );
    }
}
