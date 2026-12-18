//! `relish addresses`: the cluster's failover addresses, who holds each,
//! and the commands that move or remove one (#2109).

use crate::address::status::{AddressListing, AddressStatus};

use super::RelishError;
use super::client::BunClient;
use super::output::OutputFormat;

/// `relish addresses`: each address, its holder, generation, last move and
/// why, eligible nodes, and any conflict.
pub async fn addresses_list(output: OutputFormat) -> Result<(), RelishError> {
    let listing = BunClient::default_local().addresses().await?;
    match output {
        OutputFormat::Human => print!("{}", render_addresses(&listing, now_unix_ms())),
        OutputFormat::Json => println!(
            "{}",
            serde_json::to_string_pretty(&listing).map_err(RelishError::SerialiseJson)?
        ),
        OutputFormat::Yaml => print!(
            "{}",
            yaml_serde::to_string(&listing).map_err(RelishError::SerialiseYaml)?
        ),
    }
    Ok(())
}

/// `relish addresses move NAME [--to NODE]`: ask the holder to hand the
/// address over, to `to` if it's eligible.
pub async fn addresses_move(
    name: &str,
    to: Option<&str>,
    output: OutputFormat,
) -> Result<(), RelishError> {
    BunClient::default_local().address_move(name, to).await?;
    super::output::print_output(
        &Changed {
            address: name,
            change: match to {
                Some(node) => format!("asked its holder to hand it over to {node}"),
                None => "asked its holder to hand it over".to_string(),
            },
        },
        output,
    )
}

/// `relish addresses remove NAME`: remove an address. A held one is handed
/// back first.
pub async fn addresses_remove(name: &str, output: OutputFormat) -> Result<(), RelishError> {
    BunClient::default_local().address_remove(name).await?;
    super::output::print_output(
        &Changed {
            address: name,
            change: "removed; a holder gives it up first".to_string(),
        },
        output,
    )
}

/// What a change command did.
#[derive(Debug, serde::Serialize)]
pub struct Changed<'a> {
    /// The address.
    pub address: &'a str,
    /// What happened.
    pub change: String,
}

impl std::fmt::Display for Changed<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "address {}: {}", self.address, self.change)
    }
}

fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or_default()
}

/// A duration in the largest whole unit: `45s`, `12m`, `3h`, `2d`.
fn ago(from_unix_ms: u64, now_unix_ms: u64) -> String {
    let seconds = now_unix_ms.saturating_sub(from_unix_ms) / 1000;
    match seconds {
        0..60 => format!("{seconds}s"),
        60..3600 => format!("{}m", seconds / 60),
        3600..86400 => format!("{}h", seconds / 3600),
        _ => format!("{}d", seconds / 86400),
    }
}

/// The human view of `relish addresses`.
pub fn render_addresses(listing: &AddressListing, now_unix_ms: u64) -> String {
    if listing.addresses.is_empty() {
        return "No failover addresses. Declare one with an [address.NAME] table and relish apply.\n"
            .to_string();
    }
    let mut out = String::new();
    for address in &listing.addresses {
        out.push_str(&render_one(address, now_unix_ms));
    }
    if !listing.from_leader {
        out.push_str("(the leader didn't answer: eligibility unknown)\n");
    }
    out
}

fn render_one(address: &AddressStatus, now_unix_ms: u64) -> String {
    let mut out = format!(
        "{}  {}  serves {}  generation {}\n",
        address.name, address.network, address.purpose, address.generation
    );
    match (&address.holder, address.held_since_unix_ms) {
        (Some(holder), Some(since)) => out.push_str(&format!(
            "  held by {holder} for {}\n",
            ago(since, now_unix_ms)
        )),
        (Some(holder), None) => out.push_str(&format!("  held by {holder}\n")),
        (None, _) => out.push_str(&format!(
            "  NOT HELD: {}\n",
            address.unheld.as_deref().unwrap_or("no holder yet")
        )),
    }
    if let Some(last) = &address.last_move
        && let Some(reason) = &last.reason
    {
        let from = last
            .from
            .as_ref()
            .map(|node| node.0.as_str())
            .unwrap_or("-");
        out.push_str(&format!(
            "  last move: left {from} {} ago ({reason})\n",
            ago(last.at_unix_ms, now_unix_ms)
        ));
    }
    if !address.eligible.is_empty() {
        let nodes: Vec<&str> = address
            .eligible
            .iter()
            .map(|node| node.0.as_str())
            .collect();
        out.push_str(&format!("  eligible: {}\n", nodes.join(", ")));
    }
    if let Some(conflict) = &address.conflict {
        out.push_str(&format!(
            "  conflict: {} answered {}'s probe {} ago\n",
            conflict.mac,
            conflict.seen_by,
            ago(conflict.at_unix_ms, now_unix_ms)
        ));
    }
    if let Some(to) = &address.move_requested {
        match to {
            Some(node) => out.push_str(&format!("  moving to {node}\n")),
            None => out.push_str("  moving\n"),
        }
    }
    if address.removing {
        out.push_str("  being removed\n");
    }
    out
}

/// `relish status`'s line: `Front door: 192.168.1.50 on wyse-1`, and a
/// warning when an address has no holder. `None` when nothing is declared.
pub fn status_line(listing: &AddressListing) -> Option<(String, bool)> {
    if listing.addresses.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    let mut critical = false;
    for address in &listing.addresses {
        match &address.holder {
            Some(holder) => parts.push(format!("{} on {holder}", address.network.address)),
            None => {
                critical = true;
                parts.push(format!("{} on NO NODE", address.network.address));
            }
        }
    }
    Some((format!("Front door: {}", parts.join(", ")), critical))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::address::types::{AddressConflict, AddressMove, ReleaseReason};
    use crate::meat::NodeId;

    const NOW: u64 = 1_800_000_000_000;

    fn listing() -> AddressListing {
        AddressListing {
            from_leader: true,
            addresses: vec![
                AddressStatus {
                    name: "front".parse().unwrap(),
                    network: "192.168.1.50/24".parse().unwrap(),
                    purpose: crate::address::AddressPurpose::Ingress,
                    holder: Some(NodeId("wyse-2".into())),
                    generation: 7,
                    held_since_unix_ms: Some(NOW - 3 * 3600 * 1000),
                    last_move: Some(AddressMove {
                        from: Some(NodeId("wyse-1".into())),
                        to: Some(NodeId("wyse-2".into())),
                        reason: None,
                        at_unix_ms: NOW - 3 * 3600 * 1000,
                    }),
                    conflict: None,
                    removing: false,
                    move_requested: None,
                    eligible: vec![NodeId("wyse-2".into()), NodeId("wyse-3".into())],
                    unheld: None,
                    intruders: Vec::new(),
                    reachability: Vec::new(),
                },
                AddressStatus {
                    name: "front6".parse().unwrap(),
                    network: "2001:db8::50/64".parse().unwrap(),
                    purpose: crate::address::AddressPurpose::Ingress,
                    holder: None,
                    generation: 4,
                    held_since_unix_ms: None,
                    last_move: Some(AddressMove {
                        from: Some(NodeId("wyse-3".into())),
                        to: None,
                        reason: Some(ReleaseReason::Conflict {
                            mac: "aa:bb:cc:dd:ee:ff".into(),
                        }),
                        at_unix_ms: NOW - 20_000,
                    }),
                    conflict: Some(AddressConflict {
                        seen_by: NodeId("wyse-3".into()),
                        mac: "aa:bb:cc:dd:ee:ff".into(),
                        at_unix_ms: NOW - 20_000,
                    }),
                    removing: false,
                    move_requested: None,
                    eligible: vec![],
                    unheld: Some(
                        "another device (aa:bb:cc:dd:ee:ff) answers for it; trying again shortly"
                            .into(),
                    ),
                    intruders: Vec::new(),
                    reachability: Vec::new(),
                },
            ],
        }
    }

    #[test]
    fn addresses_render_holder_moves_and_conflicts() {
        insta::assert_snapshot!(render_addresses(&listing(), NOW));
    }

    #[test]
    fn nothing_declared_says_how_to_declare_one() {
        insta::assert_snapshot!(render_addresses(&AddressListing::default(), NOW));
    }

    #[test]
    fn the_status_line_names_each_holder_and_flags_an_unheld_address() {
        let (line, critical) = status_line(&listing()).unwrap();
        assert_eq!(
            line,
            "Front door: 192.168.1.50 on wyse-2, 2001:db8::50 on NO NODE"
        );
        assert!(critical);
        assert_eq!(status_line(&AddressListing::default()), None);
    }
}
