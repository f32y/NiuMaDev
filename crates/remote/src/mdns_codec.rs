//! Shared RFC 6762 / RFC 6763 mDNS packet constants and DNS name codec used by both the host
//! announcer ([`crate::discovery`]) and the client browser ([`crate::discovery_browser`]).

use std::net::Ipv4Addr;
#[cfg(feature = "host")]
use std::net::Ipv6Addr;
use std::str::from_utf8;

pub(crate) const MDNS_PORT: u16 = 5353;
pub(crate) const MDNS_MULTICAST_V4: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);

#[cfg(feature = "host")]
pub(crate) const MDNS_MULTICAST_V6: Ipv6Addr = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 0xfb);

pub(crate) const MDNS_MULTICAST_TTL: u32 = 255;

pub(crate) const TYPE_A: u16 = 1;
pub(crate) const TYPE_PTR: u16 = 12;
pub(crate) const TYPE_TXT: u16 = 16;
pub(crate) const TYPE_SRV: u16 = 33;

#[cfg(feature = "host")]
pub(crate) const TYPE_ANY: u16 = 255;

pub(crate) const CLASS_IN: u16 = 1;

#[cfg(feature = "host")]
pub(crate) const CLASS_CACHE_FLUSH: u16 = 0x8000;

#[cfg(feature = "host")]
pub(crate) const QCLASS_UNICAST_RESPONSE: u16 = 0x8000;

pub(crate) const MAX_DNS_PACKET_BYTES: usize = 2048;
pub(crate) const MAX_DNS_NAME_BYTES: usize = 255;
pub(crate) const MAX_DNS_LABEL_BYTES: usize = 63;
pub(crate) const MAX_COMPRESSION_JUMPS: usize = 16;

/// Decodes a compressed RFC 1035 DNS name starting at `start` into `out` (with trailing `.`).
/// Returns the byte offset immediately following the encoded name in `packet`.
pub(crate) fn parse_dns_name(packet: &[u8], start: usize, out: &mut String) -> Option<usize> {
    out.clear();

    let mut pos = start;
    let mut end_pos = None;
    let mut jumps = 0usize;

    loop {
        let len_byte = *packet.get(pos)?;

        if len_byte == 0 {
            if end_pos.is_none() {
                end_pos = Some(pos + 1);
            }
            break;
        }

        match len_byte & 0xC0 {
            0xC0 => {
                let next_byte = *packet.get(pos + 1)?;
                let ptr = (((len_byte & 0x3F) as usize) << 8) | (next_byte as usize);

                if ptr >= packet.len() || jumps >= MAX_COMPRESSION_JUMPS {
                    return None;
                }
                if end_pos.is_none() {
                    end_pos = Some(pos + 2);
                }

                pos = ptr;
                jumps += 1;
            }
            0x00 => {
                let label_len = len_byte as usize;
                let label_start = pos + 1;
                let label_end = label_start.checked_add(label_len)?;
                let label_bytes = packet.get(label_start..label_end)?;

                if out.len() + label_len + 1 > MAX_DNS_NAME_BYTES {
                    return None;
                }

                let label = from_utf8(label_bytes).ok()?;
                out.push_str(label);
                out.push('.');
                pos = label_end;
            }
            _ => return None,
        }
    }

    end_pos
}

/// Encodes a dotted DNS name into length-prefixed labels terminated with a zero byte.
pub(crate) fn encode_dns_name(name: &str) -> Option<Vec<u8>> {
    let trimmed = name.trim_end_matches('.');
    let mut out = Vec::with_capacity(trimmed.len() + 2);

    for label in trimmed.split('.') {
        if label.is_empty() || label.len() > MAX_DNS_LABEL_BYTES {
            return None;
        }
        out.push(label.len() as u8);
        out.extend_from_slice(label.as_bytes());
    }

    out.push(0);

    if out.len() > MAX_DNS_NAME_BYTES {
        return None;
    }

    Some(out)
}
