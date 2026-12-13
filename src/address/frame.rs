//! The frames that claim and probe a failover address on the wire (#2109).
//!
//! Each is a fixed-layout Ethernet frame built byte by byte, as the RFCs
//! draw them:
//!
//! - an ARP probe ([RFC 5227 §2.1.1](https://datatracker.ietf.org/doc/html/rfc5227#section-2.1.1)):
//!   "who has this address?", sent from `0.0.0.0` so nobody's cache learns
//!   from it;
//! - an ARP announcement (§2.3): sender and target are both the address, so
//!   every cache that has the address updates to this node's MAC;
//! - a neighbour solicitation for duplicate address detection
//!   ([RFC 4862 §5.4.2](https://datatracker.ietf.org/doc/html/rfc4862#section-5.4.2)),
//!   from `::` to the address's solicited-node group;
//! - an unsolicited neighbour advertisement with the override flag
//!   ([RFC 4861 §7.2.6](https://datatracker.ietf.org/doc/html/rfc4861#section-7.2.6)),
//!   to all nodes.
//!
//! [`conflict_in`] reads a received frame and says whether another device
//! answers for the address.

use std::net::{Ipv4Addr, Ipv6Addr};

/// A hardware (MAC) address.
pub type Mac = [u8; 6];

/// Length of an Ethernet header.
const ETHERNET_HEADER: usize = 14;
/// EtherType of an ARP frame.
pub const ETHERTYPE_ARP: u16 = 0x0806;
/// EtherType of an IPv6 frame.
pub const ETHERTYPE_IPV6: u16 = 0x86dd;
/// ARP operation: request.
const ARP_REQUEST: u16 = 1;
/// ARP operation: reply.
const ARP_REPLY: u16 = 2;
/// IPv6 next header: ICMPv6.
const NEXT_HEADER_ICMPV6: u8 = 58;
/// ICMPv6 type: neighbour solicitation.
const NEIGHBOUR_SOLICITATION: u8 = 135;
/// ICMPv6 type: neighbour advertisement.
const NEIGHBOUR_ADVERTISEMENT: u8 = 136;
/// The neighbour advertisement's override flag, in its first flags byte.
const OVERRIDE_FLAG: u8 = 0x20;
/// Neighbour discovery option: target link-layer address.
const OPTION_TARGET_LINK_LAYER: u8 = 2;

/// Render a MAC the way `ip link` shows it.
pub fn format_mac(mac: &Mac) -> String {
    mac.iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<Vec<_>>()
        .join(":")
}

/// Parse a MAC the way `/sys/class/net/<if>/address` holds it.
pub fn parse_mac(text: &str) -> Option<Mac> {
    let mut mac = [0u8; 6];
    let mut parts = text.trim().split(':');
    for byte in &mut mac {
        *byte = u8::from_str_radix(parts.next()?, 16).ok()?;
    }
    parts.next().is_none().then_some(mac)
}

/// An Ethernet header: destination, source, EtherType.
fn ethernet(frame: &mut [u8], destination: Mac, source: Mac, ethertype: u16) {
    frame[0..6].copy_from_slice(&destination);
    frame[6..12].copy_from_slice(&source);
    frame[12..14].copy_from_slice(&ethertype.to_be_bytes());
}

/// An ARP request for IPv4 over Ethernet, broadcast.
fn arp_request(mac: Mac, sender: Ipv4Addr, target: Ipv4Addr) -> [u8; 42] {
    let mut frame = [0u8; 42];
    ethernet(&mut frame, [0xff; 6], mac, ETHERTYPE_ARP);
    let arp = &mut frame[ETHERNET_HEADER..];
    arp[0..2].copy_from_slice(&1u16.to_be_bytes()); // hardware: Ethernet
    arp[2..4].copy_from_slice(&0x0800u16.to_be_bytes()); // protocol: IPv4
    arp[4] = 6; // hardware address length
    arp[5] = 4; // protocol address length
    arp[6..8].copy_from_slice(&ARP_REQUEST.to_be_bytes());
    arp[8..14].copy_from_slice(&mac);
    arp[14..18].copy_from_slice(&sender.octets());
    // Target hardware address: zero, "ignored" in a request.
    arp[24..28].copy_from_slice(&target.octets());
    frame
}

/// An ARP probe for `address`: is anyone else using it?
pub fn arp_probe(mac: Mac, address: Ipv4Addr) -> [u8; 42] {
    arp_request(mac, Ipv4Addr::UNSPECIFIED, address)
}

/// A gratuitous ARP announcing that `address` is now at `mac`.
pub fn arp_announcement(mac: Mac, address: Ipv4Addr) -> [u8; 42] {
    arp_request(mac, address, address)
}

/// The solicited-node multicast group of `address`: `ff02::1:ffXX:XXXX`.
fn solicited_node(address: Ipv6Addr) -> Ipv6Addr {
    let octets = address.octets();
    Ipv6Addr::new(
        0xff02,
        0,
        0,
        0,
        0,
        1,
        0xff00 | u16::from(octets[13]),
        u16::from_be_bytes([octets[14], octets[15]]),
    )
}

/// The Ethernet group an IPv6 multicast address maps to: `33:33` and its
/// last four bytes.
fn multicast_mac(group: Ipv6Addr) -> Mac {
    let octets = group.octets();
    [0x33, 0x33, octets[12], octets[13], octets[14], octets[15]]
}

/// An IPv6 header carrying `payload_length` bytes of ICMPv6, hop limit 255
/// as neighbour discovery requires.
fn ipv6_header(frame: &mut [u8], source: Ipv6Addr, destination: Ipv6Addr, payload_length: u16) {
    let header = &mut frame[ETHERNET_HEADER..ETHERNET_HEADER + 40];
    header[0] = 0x60; // version 6, traffic class and flow label zero
    header[4..6].copy_from_slice(&payload_length.to_be_bytes());
    header[6] = NEXT_HEADER_ICMPV6;
    header[7] = 255;
    header[8..24].copy_from_slice(&source.octets());
    header[24..40].copy_from_slice(&destination.octets());
}

/// The ICMPv6 checksum over the pseudo-header and `message`, whose
/// checksum field must be zero.
fn icmpv6_checksum(source: Ipv6Addr, destination: Ipv6Addr, message: &[u8]) -> u16 {
    let mut sum: u32 = 0;
    let mut add = |bytes: &[u8]| {
        for pair in bytes.chunks(2) {
            let word = u16::from_be_bytes([pair[0], pair.get(1).copied().unwrap_or(0)]);
            sum += u32::from(word);
        }
    };
    add(&source.octets());
    add(&destination.octets());
    let length = u32::try_from(message.len()).unwrap_or(u32::MAX);
    add(&length.to_be_bytes());
    add(&[0, 0, 0, NEXT_HEADER_ICMPV6]);
    add(message);
    while sum > 0xffff {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

/// A neighbour solicitation for duplicate address detection: from `::` to
/// the address's solicited-node group, with no source link-layer option.
pub fn neighbour_probe(mac: Mac, address: Ipv6Addr) -> [u8; 78] {
    let group = solicited_node(address);
    let mut frame = [0u8; 78];
    ethernet(&mut frame, multicast_mac(group), mac, ETHERTYPE_IPV6);
    ipv6_header(&mut frame, Ipv6Addr::UNSPECIFIED, group, 24);
    let message = &mut frame[ETHERNET_HEADER + 40..];
    message[0] = NEIGHBOUR_SOLICITATION;
    message[8..24].copy_from_slice(&address.octets());
    let checksum = icmpv6_checksum(Ipv6Addr::UNSPECIFIED, group, message);
    message[2..4].copy_from_slice(&checksum.to_be_bytes());
    frame
}

/// An unsolicited neighbour advertisement for `address` to all nodes, with
/// the override flag and this node's MAC as the target link-layer address.
pub fn neighbour_advertisement(mac: Mac, address: Ipv6Addr) -> [u8; 86] {
    let all_nodes = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 1);
    let mut frame = [0u8; 86];
    ethernet(&mut frame, multicast_mac(all_nodes), mac, ETHERTYPE_IPV6);
    ipv6_header(&mut frame, address, all_nodes, 32);
    let message = &mut frame[ETHERNET_HEADER + 40..];
    message[0] = NEIGHBOUR_ADVERTISEMENT;
    message[4] = OVERRIDE_FLAG;
    message[8..24].copy_from_slice(&address.octets());
    message[24] = OPTION_TARGET_LINK_LAYER;
    message[25] = 1; // length, in units of 8 bytes
    message[26..32].copy_from_slice(&mac);
    let checksum = icmpv6_checksum(address, all_nodes, message);
    message[2..4].copy_from_slice(&checksum.to_be_bytes());
    frame
}

/// The address a received frame is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Probed {
    /// An IPv4 address, answered over ARP.
    V4(Ipv4Addr),
    /// An IPv6 address, answered by a neighbour advertisement.
    V6(Ipv6Addr),
}

/// If `frame` shows a device other than `own` using `probed`, its MAC.
///
/// For IPv4 that's any ARP request or reply whose sender is the address;
/// for IPv6 any neighbour advertisement whose target is the address.
pub fn conflict_in(frame: &[u8], probed: Probed, own: Mac) -> Option<Mac> {
    if frame.len() < ETHERNET_HEADER {
        return None;
    }
    let ethertype = u16::from_be_bytes([frame[12], frame[13]]);
    let body = &frame[ETHERNET_HEADER..];
    let sender: Mac = match probed {
        Probed::V4(address) => {
            if ethertype != ETHERTYPE_ARP || body.len() < 28 {
                return None;
            }
            let operation = u16::from_be_bytes([body[6], body[7]]);
            if operation != ARP_REQUEST && operation != ARP_REPLY {
                return None;
            }
            if body[14..18] != address.octets() {
                return None;
            }
            body[8..14].try_into().ok()?
        }
        Probed::V6(address) => {
            if ethertype != ETHERTYPE_IPV6 || body.len() < 40 + 24 {
                return None;
            }
            let message = &body[40..];
            if body[6] != NEXT_HEADER_ICMPV6
                || message[0] != NEIGHBOUR_ADVERTISEMENT
                || message[8..24] != address.octets()
            {
                return None;
            }
            frame[6..12].try_into().ok()?
        }
    };
    (sender != own).then_some(sender)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAC: Mac = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];
    const OTHER: Mac = [0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff];

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    #[test]
    fn an_arp_announcement_names_the_address_as_sender_and_target() {
        let frame = arp_announcement(MAC, "192.168.1.50".parse().unwrap());
        assert_eq!(
            hex(&frame),
            concat!(
                "ffffffffffff",
                "525400123456",
                "0806", // Ethernet, broadcast
                "0001",
                "0800",
                "06",
                "04",
                "0001", // ARP request
                "525400123456",
                "c0a80132", // sender: us, the address
                "000000000000",
                "c0a80132", // target: the address
            )
        );
    }

    #[test]
    fn an_arp_probe_comes_from_the_unspecified_address() {
        let frame = arp_probe(MAC, "192.168.1.50".parse().unwrap());
        assert_eq!(
            hex(&frame),
            concat!(
                "ffffffffffff",
                "525400123456",
                "0806",
                "0001",
                "0800",
                "06",
                "04",
                "0001",
                "525400123456",
                "00000000",
                "000000000000",
                "c0a80132",
            )
        );
    }

    #[test]
    fn a_neighbour_advertisement_overrides_and_carries_our_mac() {
        let frame = neighbour_advertisement(MAC, "2001:db8::50".parse().unwrap());
        assert_eq!(
            hex(&frame),
            concat!(
                "333300000001",
                "525400123456",
                "86dd", // to all nodes
                "60000000",
                "0020",
                "3a",
                "ff",                               // 32 bytes of ICMPv6, hop limit 255
                "20010db8000000000000000000000050", // from the address
                "ff020000000000000000000000000001", // to ff02::1
                "88",
                "00",
                "73d1",
                "20000000",                         // NA, checksum, override
                "20010db8000000000000000000000050", // target
                "02",
                "01",
                "525400123456", // target link-layer address
            )
        );
    }

    #[test]
    fn a_neighbour_probe_goes_to_the_solicited_node_group_from_unspecified() {
        let frame = neighbour_probe(MAC, "2001:db8::abcd:50".parse().unwrap());
        assert_eq!(
            hex(&frame),
            concat!(
                "3333ffcd0050",
                "525400123456",
                "86dd", // to the solicited-node group
                "60000000",
                "0018",
                "3a",
                "ff",                               // 24 bytes of ICMPv6
                "00000000000000000000000000000000", // from ::
                "ff0200000000000000000001ffcd0050", // to ff02::1:ffcd:50
                "87",
                "00",
                "9fb4",
                "00000000",                         // NS, checksum
                "20010db80000000000000000abcd0050", // target
            )
        );
    }

    #[test]
    fn the_icmpv6_checksum_verifies_to_zero() {
        // Summing a message with its checksum in place gives 0xffff, so
        // the complement is zero.
        for frame in [
            neighbour_advertisement(MAC, "2001:db8::50".parse().unwrap()).to_vec(),
            neighbour_probe(MAC, "2001:db8::50".parse().unwrap()).to_vec(),
        ] {
            let source: [u8; 16] = frame[22..38].try_into().unwrap();
            let destination: [u8; 16] = frame[38..54].try_into().unwrap();
            assert_eq!(
                icmpv6_checksum(source.into(), destination.into(), &frame[54..]),
                0
            );
        }
    }

    #[test]
    fn a_reply_from_another_device_is_a_conflict() {
        let address: Ipv4Addr = "192.168.1.50".parse().unwrap();
        let mut reply = arp_announcement(OTHER, address);
        reply[ETHERNET_HEADER + 7] = 2; // a reply
        assert_eq!(conflict_in(&reply, Probed::V4(address), MAC), Some(OTHER));
        // Our own announcement, looped back, is not.
        let ours = arp_announcement(MAC, address);
        assert_eq!(conflict_in(&ours, Probed::V4(address), MAC), None);
        // Nor is a probe, whose sender is 0.0.0.0, or another address.
        let probe = arp_probe(OTHER, address);
        assert_eq!(conflict_in(&probe, Probed::V4(address), MAC), None);
        let elsewhere = arp_announcement(OTHER, "192.168.1.51".parse().unwrap());
        assert_eq!(conflict_in(&elsewhere, Probed::V4(address), MAC), None);
    }

    #[test]
    fn a_neighbour_advertisement_from_another_device_is_a_conflict() {
        let address: Ipv6Addr = "2001:db8::50".parse().unwrap();
        let theirs = neighbour_advertisement(OTHER, address);
        assert_eq!(conflict_in(&theirs, Probed::V6(address), MAC), Some(OTHER));
        let ours = neighbour_advertisement(MAC, address);
        assert_eq!(conflict_in(&ours, Probed::V6(address), MAC), None);
        let probe = neighbour_probe(OTHER, address);
        assert_eq!(conflict_in(&probe, Probed::V6(address), MAC), None);
        assert_eq!(conflict_in(&theirs[..20], Probed::V6(address), MAC), None);
    }

    #[test]
    fn macs_round_trip_through_text() {
        assert_eq!(parse_mac("52:54:00:12:34:56\n"), Some(MAC));
        assert_eq!(format_mac(&MAC), "52:54:00:12:34:56");
        assert_eq!(parse_mac("52:54:00:12:34"), None);
        assert_eq!(parse_mac("52:54:00:12:34:56:78"), None);
    }
}
