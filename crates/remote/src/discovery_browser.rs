//! Lightweight RFC 6762 / RFC 6763 mDNS browser discovering NiuMaDev remote hosts
//! (`_niumadev._tcp.local.`) on the local network.

use std::collections::{BTreeMap, HashMap};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::str::from_utf8;
use std::time::{Duration, Instant};

use nmd_base::id::DeviceId;
use nmd_base::now_ms;
use nmd_platform::net::bind_multicast_udp_v4;
use nmd_remote_core::protocol::{
    REMOTE_MDNS_SERVICE_TYPE, REMOTE_PROTOCOL_MAJOR, is_valid_remote_device_id,
};
use tokio::net::UdpSocket;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::{MissedTickBehavior, interval, timeout};
use tracing::{debug, warn};

use crate::mdns_codec::{
    CLASS_IN, MAX_DNS_PACKET_BYTES, MDNS_MULTICAST_TTL, MDNS_MULTICAST_V4, MDNS_PORT, TYPE_A,
    TYPE_PTR, TYPE_SRV, TYPE_TXT, encode_dns_name, parse_dns_name,
};

const BROWSER_QUERY_INTERVAL: Duration = Duration::from_secs(30);
const BROWSER_EXPIRY_SWEEP_INTERVAL: Duration = Duration::from_secs(15);
const SHUTDOWN_WAIT_TIMEOUT: Duration = Duration::from_millis(300);
const MAX_RR_PER_PACKET: usize = 64;

/// A remote NiuMaDev host discovered over LAN mDNS.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveredLanHost {
    pub host_id: DeviceId,
    pub name: String,
    pub protocol_version: u32,
    pub lan_addresses: Vec<String>,
    pub last_seen_ms: u64,
}

/// Passive + periodic mDNS browser publishing discovered LAN hosts over a lock-free `watch` channel.
pub struct LanBrowser {
    hosts_rx: watch::Receiver<HashMap<DeviceId, DiscoveredLanHost>>,
    scan_tx: watch::Sender<u64>,
    shutdown_tx: watch::Sender<bool>,
    task: Option<JoinHandle<()>>,
}

impl LanBrowser {
    /// Starts browsing `_niumadev._tcp.local.` on IPv4 multicast UDP 5353.
    pub fn start() -> Option<Self> {
        let sock = match bind_multicast_udp_v4(MDNS_PORT, MDNS_MULTICAST_TTL) {
            Ok(sock) => sock,
            Err(err) => {
                warn!(error = %err, "failed to bind IPv4 mDNS browser socket");
                return None;
            }
        };

        if let Err(err) = sock.join_multicast_v4(MDNS_MULTICAST_V4, Ipv4Addr::UNSPECIFIED) {
            debug!(error = %err, "failed to join IPv4 mDNS multicast group for browser");
        }

        let (hosts_tx, hosts_rx) = watch::channel(HashMap::new());
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (scan_tx, scan_rx) = watch::channel(0u64);

        let task = tokio::spawn(run_browser(sock, hosts_tx, scan_rx, shutdown_rx));

        Some(Self {
            hosts_rx,
            scan_tx,
            shutdown_tx,
            task: Some(task),
        })
    }

    pub fn subscribe(&self) -> watch::Receiver<HashMap<DeviceId, DiscoveredLanHost>> {
        self.hosts_rx.clone()
    }

    pub fn snapshot(&self) -> HashMap<DeviceId, DiscoveredLanHost> {
        self.hosts_rx.borrow().clone()
    }

    /// Sends an immediate mDNS PTR query to refresh visible LAN hosts.
    pub fn trigger_scan(&self) {
        self.scan_tx.send_modify(|n| *n = n.wrapping_add(1));
    }

    pub fn stop(&self) {
        let _ = self.shutdown_tx.send(true);
    }

    pub async fn shutdown(mut self) {
        self.stop();
        if let Some(task) = self.task.take() {
            let _ = timeout(SHUTDOWN_WAIT_TIMEOUT, task).await;
        }
    }
}

impl Drop for LanBrowser {
    fn drop(&mut self) {
        self.stop();
    }
}

#[derive(Clone, Debug, Default)]
struct PartialInstance {
    host_id: Option<DeviceId>,
    name: Option<String>,
    protocol_version: Option<u32>,
    target_host: Option<String>,
    port: Option<u16>,
    expires_at: Option<Instant>,
}

#[derive(Clone, Debug)]
struct HostIpEntry {
    ips: Vec<Ipv4Addr>,
    expires_at: Instant,
}

#[derive(Default)]
struct BrowserCache {
    instances: BTreeMap<String, PartialInstance>,
    host_ips: BTreeMap<String, HostIpEntry>,
}

impl BrowserCache {
    fn apply_response(&mut self, parsed: ParsedMdnsResponse, now: Instant) -> bool {
        let mut changed = false;

        for ptr in parsed.ptrs {
            if !ptr
                .service_type
                .eq_ignore_ascii_case(REMOTE_MDNS_SERVICE_TYPE)
            {
                continue;
            }

            let key = ptr.instance.to_ascii_lowercase();

            if ptr.ttl == 0 {
                if self.instances.remove(&key).is_some() {
                    changed = true;
                }
            } else {
                let entry = self.instances.entry(key).or_default();
                entry.expires_at = Some(now + effective_ttl(ptr.ttl));
            }
        }

        for srv in parsed.srvs {
            let key = srv.instance.to_ascii_lowercase();

            if !key.ends_with(&REMOTE_MDNS_SERVICE_TYPE.to_ascii_lowercase()) {
                continue;
            }

            if srv.ttl == 0 {
                if self.instances.remove(&key).is_some() {
                    changed = true;
                }
                continue;
            }

            let entry = self.instances.entry(key).or_default();
            let target_lower = srv.target.to_ascii_lowercase();

            if entry.target_host.as_deref() != Some(&target_lower) || entry.port != Some(srv.port) {
                entry.target_host = Some(target_lower);
                entry.port = Some(srv.port);
                changed = true;
            }

            entry.expires_at = Some(now + effective_ttl(srv.ttl));
        }

        for txt in parsed.txts {
            let key = txt.instance.to_ascii_lowercase();

            if !key.ends_with(&REMOTE_MDNS_SERVICE_TYPE.to_ascii_lowercase()) {
                continue;
            }

            if txt.ttl == 0 {
                if self.instances.remove(&key).is_some() {
                    changed = true;
                }
                continue;
            }

            let entry = self.instances.entry(key).or_default();

            if let Some(id) = txt.host_id
                && entry.host_id.as_ref() != Some(&id)
            {
                entry.host_id = Some(id);
                changed = true;
            }

            if let Some(name) = txt.name
                && entry.name.as_deref() != Some(&name)
            {
                entry.name = Some(name);
                changed = true;
            }

            if let Some(version) = txt.protocol_version
                && entry.protocol_version != Some(version)
            {
                entry.protocol_version = Some(version);
                changed = true;
            }

            entry.expires_at = Some(now + effective_ttl(txt.ttl));
        }

        // Ignore A records for unrelated LAN devices so non-NiuMaDev mDNS chatter cannot grow
        // the cache or wake downstream observers.
        let mut grouped_a: BTreeMap<String, (u32, bool, Vec<Ipv4Addr>)> = BTreeMap::new();

        for a in parsed.addrs {
            let key = a.host.to_ascii_lowercase();

            let referenced = key.starts_with("nmd-")
                || self
                    .instances
                    .values()
                    .any(|inst| inst.target_host.as_deref() == Some(key.as_str()));

            if !referenced {
                continue;
            }

            let slot = grouped_a
                .entry(key)
                .or_insert_with(|| (a.ttl, a.cache_flush, Vec::new()));
            slot.0 = slot.0.max(a.ttl);
            slot.1 |= a.cache_flush;

            if a.ttl > 0 && !slot.2.contains(&a.ip) {
                slot.2.push(a.ip);
            }
        }

        for (host_key, (ttl, cache_flush, ips)) in grouped_a {
            if ttl == 0 || ips.is_empty() {
                if self.host_ips.remove(&host_key).is_some() {
                    changed = true;
                }
                continue;
            }

            let expires_at = now + effective_ttl(ttl);

            match self.host_ips.get_mut(&host_key) {
                Some(existing) if !cache_flush => {
                    for ip in ips {
                        if !existing.ips.contains(&ip) {
                            existing.ips.push(ip);
                            changed = true;
                        }
                    }

                    existing.expires_at = expires_at;
                }
                Some(existing) => {
                    if existing.ips != ips {
                        existing.ips = ips;
                        changed = true;
                    }
                    existing.expires_at = expires_at;
                }
                None => {
                    self.host_ips
                        .insert(host_key, HostIpEntry { ips, expires_at });
                    changed = true;
                }
            }
        }

        changed
    }

    fn evict_expired(&mut self, now: Instant) -> bool {
        let before_inst = self.instances.len();
        self.instances
            .retain(|_, inst| inst.expires_at.is_none_or(|exp| exp > now));

        let before_ips = self.host_ips.len();
        self.host_ips.retain(|_, entry| entry.expires_at > now);

        self.instances.len() != before_inst || self.host_ips.len() != before_ips
    }

    fn build_snapshot(&self, seen_ms: u64) -> HashMap<DeviceId, DiscoveredLanHost> {
        let mut out = HashMap::new();

        for inst in self.instances.values() {
            let (Some(host_id), Some(target_host), Some(port)) =
                (&inst.host_id, &inst.target_host, inst.port)
            else {
                continue;
            };

            let Some(ip_entry) = self.host_ips.get(target_host) else {
                continue;
            };

            if ip_entry.ips.is_empty() || port == 0 {
                continue;
            }

            let lan_addresses: Vec<String> = ip_entry
                .ips
                .iter()
                .map(|ip| SocketAddrV4::new(*ip, port).to_string())
                .collect();

            out.insert(
                host_id.clone(),
                DiscoveredLanHost {
                    host_id: host_id.clone(),
                    name: inst
                        .name
                        .clone()
                        .unwrap_or_else(|| format!("NiuMaDev-{}", host_id.as_str())),
                    protocol_version: inst.protocol_version.unwrap_or(REMOTE_PROTOCOL_MAJOR),
                    lan_addresses,
                    last_seen_ms: seen_ms,
                },
            );
        }

        out
    }
}

fn effective_ttl(ttl_secs: u32) -> Duration {
    Duration::from_secs(u64::from(ttl_secs.clamp(5, 600)))
}

fn publish_if_hosts_changed(
    hosts_tx: &watch::Sender<HashMap<DeviceId, DiscoveredLanHost>>,
    next: HashMap<DeviceId, DiscoveredLanHost>,
) {
    hosts_tx.send_if_modified(|current| {
        let same = current.len() == next.len()
            && next.iter().all(|(id, incoming)| {
                current.get(id).is_some_and(|existing| {
                    existing.name == incoming.name
                        && existing.protocol_version == incoming.protocol_version
                        && existing.lan_addresses == incoming.lan_addresses
                })
            });

        if same {
            false
        } else {
            *current = next;
            true
        }
    });
}

async fn run_browser(
    sock: UdpSocket,
    hosts_tx: watch::Sender<HashMap<DeviceId, DiscoveredLanHost>>,
    mut scan_rx: watch::Receiver<u64>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let query_packet = build_ptr_query(REMOTE_MDNS_SERVICE_TYPE);
    let multicast_dest = SocketAddr::V4(SocketAddrV4::new(MDNS_MULTICAST_V4, MDNS_PORT));

    let mut cache = BrowserCache::default();
    let mut recv_buf = vec![0u8; MAX_DNS_PACKET_BYTES];
    let mut name_scratch = String::with_capacity(128);

    let mut query_tick = interval(BROWSER_QUERY_INTERVAL);
    query_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

    let mut expiry_tick = interval(BROWSER_EXPIRY_SWEEP_INTERVAL);
    expiry_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    expiry_tick.tick().await;

    loop {
        if *shutdown_rx.borrow() {
            break;
        }

        tokio::select! {
            biased;

            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }

            changed = scan_rx.changed() => {
                if changed.is_ok() {
                    let _ = sock.send_to(&query_packet, multicast_dest).await;
                }
            }

            _ = query_tick.tick() => {
                let _ = sock.send_to(&query_packet, multicast_dest).await;
            }

            _ = expiry_tick.tick() => {
                if cache.evict_expired(Instant::now()) {
                    publish_if_hosts_changed(&hosts_tx, cache.build_snapshot(now_ms()));
                }
            }

            recv = sock.recv_from(&mut recv_buf) => {
                let Ok((len, _src)) = recv else {
                    continue;
                };

                if let Some(parsed) = parse_mdns_response(&recv_buf[..len], &mut name_scratch)
                    && cache.apply_response(parsed, Instant::now())
                {
                    publish_if_hosts_changed(&hosts_tx, cache.build_snapshot(now_ms()));
                }
            }
        }
    }
}

pub(crate) fn build_ptr_query(service_type: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(64);
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());

    if let Some(encoded) = encode_dns_name(service_type) {
        out.extend_from_slice(&encoded);
        out.extend_from_slice(&TYPE_PTR.to_be_bytes());
        out.extend_from_slice(&CLASS_IN.to_be_bytes());
    }

    out
}

#[derive(Debug, Default)]
struct ParsedPtr {
    service_type: String,
    instance: String,
    ttl: u32,
}

#[derive(Debug)]
struct ParsedSrv {
    instance: String,
    port: u16,
    target: String,
    ttl: u32,
}

#[derive(Debug)]
struct ParsedTxt {
    instance: String,
    host_id: Option<DeviceId>,
    name: Option<String>,
    protocol_version: Option<u32>,
    ttl: u32,
}

#[derive(Debug)]
struct ParsedA {
    host: String,
    ip: Ipv4Addr,
    ttl: u32,
    cache_flush: bool,
}

#[derive(Debug, Default)]
struct ParsedMdnsResponse {
    ptrs: Vec<ParsedPtr>,
    srvs: Vec<ParsedSrv>,
    txts: Vec<ParsedTxt>,
    addrs: Vec<ParsedA>,
}

fn parse_mdns_response(packet: &[u8], scratch: &mut String) -> Option<ParsedMdnsResponse> {
    if packet.len() < 12 {
        return None;
    }

    let flags = u16::from_be_bytes([packet[2], packet[3]]);

    // Require DNS response bit (`QR == 1`) and standard opcode (`0`).
    if (flags & 0xF800) != 0x8000 {
        return None;
    }

    let qdcount = u16::from_be_bytes([packet[4], packet[5]]) as usize;
    let ancount = u16::from_be_bytes([packet[6], packet[7]]) as usize;
    let nscount = u16::from_be_bytes([packet[8], packet[9]]) as usize;
    let arcount = u16::from_be_bytes([packet[10], packet[11]]) as usize;

    let total_rr = ancount.saturating_add(nscount).saturating_add(arcount);

    if total_rr == 0 || total_rr > MAX_RR_PER_PACKET {
        return None;
    }

    let mut offset = 12usize;

    for _ in 0..qdcount {
        offset = parse_dns_name(packet, offset, scratch)?;
        offset = offset.checked_add(4)?;
        if offset > packet.len() {
            return None;
        }
    }

    let mut out = ParsedMdnsResponse::default();
    let mut rdata_name = String::with_capacity(128);

    for _ in 0..total_rr {
        offset = parse_dns_name(packet, offset, scratch)?;

        if offset + 10 > packet.len() {
            return None;
        }

        let owner = scratch.clone();
        let rtype = u16::from_be_bytes([packet[offset], packet[offset + 1]]);
        let raw_class = u16::from_be_bytes([packet[offset + 2], packet[offset + 3]]);

        let ttl = u32::from_be_bytes([
            packet[offset + 4],
            packet[offset + 5],
            packet[offset + 6],
            packet[offset + 7],
        ]);

        let rdlen = u16::from_be_bytes([packet[offset + 8], packet[offset + 9]]) as usize;
        offset += 10;

        let rdata_end = offset.checked_add(rdlen)?;
        let rdata = packet.get(offset..rdata_end)?;
        let class = raw_class & 0x7FFF;
        let cache_flush = (raw_class & 0x8000) != 0;

        if class == CLASS_IN {
            match rtype {
                TYPE_PTR => {
                    if parse_dns_name(packet, offset, &mut rdata_name).is_some() {
                        out.ptrs.push(ParsedPtr {
                            service_type: owner,
                            instance: rdata_name.clone(),
                            ttl,
                        });
                    }
                }
                TYPE_SRV if rdlen >= 6 => {
                    let port = u16::from_be_bytes([rdata[4], rdata[5]]);

                    if parse_dns_name(packet, offset + 6, &mut rdata_name).is_some() {
                        out.srvs.push(ParsedSrv {
                            instance: owner,
                            port,
                            target: rdata_name.clone(),
                            ttl,
                        });
                    }
                }
                TYPE_TXT => {
                    let (host_id, name, protocol_version) = parse_txt_rdata(rdata);

                    out.txts.push(ParsedTxt {
                        instance: owner,
                        host_id,
                        name,
                        protocol_version,
                        ttl,
                    });
                }
                TYPE_A if rdlen == 4 => {
                    out.addrs.push(ParsedA {
                        host: owner,
                        ip: Ipv4Addr::new(rdata[0], rdata[1], rdata[2], rdata[3]),
                        ttl,
                        cache_flush,
                    });
                }
                _ => {}
            }
        }

        offset = rdata_end;
    }

    if out.ptrs.is_empty() && out.srvs.is_empty() && out.txts.is_empty() && out.addrs.is_empty() {
        return None;
    }

    Some(out)
}

fn parse_txt_rdata(rdata: &[u8]) -> (Option<DeviceId>, Option<String>, Option<u32>) {
    let mut pos = 0usize;
    let mut host_id = None;
    let mut name = None;
    let mut protocol_version = None;

    while pos < rdata.len() {
        let len = rdata[pos] as usize;
        pos += 1;

        if len == 0 {
            continue;
        }
        let Some(slice) = rdata.get(pos..pos + len) else {
            break;
        };

        pos += len;

        let Ok(entry) = from_utf8(slice) else {
            continue;
        };

        let Some((key, value)) = entry.split_once('=') else {
            continue;
        };

        match key {
            "id" if is_valid_remote_device_id(value) => {
                host_id = Some(DeviceId::from(value));
            }
            "name" if !value.trim().is_empty() => {
                name = Some(value.to_string());
            }
            "v" => {
                protocol_version = value.parse::<u32>().ok();
            }
            _ => {}
        }
    }

    (host_id, name, protocol_version)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_cache_parses_announcer_response_and_goodbye() {
        let mut scratch = String::new();
        let host_id = DeviceId::from("abcd1234efgh5678");
        let service_type = encode_dns_name(REMOTE_MDNS_SERVICE_TYPE).unwrap();
        let instance = encode_dns_name("NiuMaDev-abcd1234efgh5678._niumadev._tcp.local.").unwrap();
        let host_label = encode_dns_name("nmd-abcd1234efgh5678.local.").unwrap();

        let txt = {
            let mut out = Vec::new();
            for entry in ["v=3", "id=abcd1234efgh5678", "name=Studio Mac"] {
                out.push(entry.len() as u8);
                out.extend_from_slice(entry.as_bytes());
            }
            out
        };

        let build_packet = |ttl: u32, ip: Ipv4Addr| {
            let mut pkt = Vec::new();
            pkt.extend_from_slice(&0u16.to_be_bytes());
            pkt.extend_from_slice(&0x8400u16.to_be_bytes());
            pkt.extend_from_slice(&0u16.to_be_bytes());
            pkt.extend_from_slice(&4u16.to_be_bytes());
            pkt.extend_from_slice(&0u16.to_be_bytes());
            pkt.extend_from_slice(&0u16.to_be_bytes());

            // PTR
            pkt.extend_from_slice(&service_type);
            pkt.extend_from_slice(&TYPE_PTR.to_be_bytes());
            pkt.extend_from_slice(&CLASS_IN.to_be_bytes());
            pkt.extend_from_slice(&ttl.to_be_bytes());
            pkt.extend_from_slice(&(instance.len() as u16).to_be_bytes());
            pkt.extend_from_slice(&instance);

            // SRV
            let mut srv_rdata = Vec::new();
            srv_rdata.extend_from_slice(&0u16.to_be_bytes());
            srv_rdata.extend_from_slice(&0u16.to_be_bytes());
            srv_rdata.extend_from_slice(&47470u16.to_be_bytes());
            srv_rdata.extend_from_slice(&host_label);
            pkt.extend_from_slice(&instance);
            pkt.extend_from_slice(&TYPE_SRV.to_be_bytes());
            pkt.extend_from_slice(&(CLASS_IN | 0x8000).to_be_bytes());
            pkt.extend_from_slice(&ttl.to_be_bytes());
            pkt.extend_from_slice(&(srv_rdata.len() as u16).to_be_bytes());
            pkt.extend_from_slice(&srv_rdata);

            // TXT
            pkt.extend_from_slice(&instance);
            pkt.extend_from_slice(&TYPE_TXT.to_be_bytes());
            pkt.extend_from_slice(&(CLASS_IN | 0x8000).to_be_bytes());
            pkt.extend_from_slice(&ttl.to_be_bytes());
            pkt.extend_from_slice(&(txt.len() as u16).to_be_bytes());
            pkt.extend_from_slice(&txt);

            // A
            pkt.extend_from_slice(&host_label);
            pkt.extend_from_slice(&TYPE_A.to_be_bytes());
            pkt.extend_from_slice(&(CLASS_IN | 0x8000).to_be_bytes());
            pkt.extend_from_slice(&ttl.to_be_bytes());
            pkt.extend_from_slice(&4u16.to_be_bytes());
            pkt.extend_from_slice(&ip.octets());

            pkt
        };

        let now = Instant::now();
        let mut cache = BrowserCache::default();

        let announce = build_packet(120, Ipv4Addr::new(192, 168, 1, 20));
        let parsed = parse_mdns_response(&announce, &mut scratch).expect("valid response");
        assert!(cache.apply_response(parsed, now));

        let snap = cache.build_snapshot(1000);
        let found = snap.get(&host_id).expect("host discovered");
        assert_eq!(found.name, "Studio Mac");
        assert_eq!(found.protocol_version, 3);
        assert_eq!(found.lan_addresses, vec!["192.168.1.20:47470"]);

        // Cache-flush IP update replaces the previous IP cleanly.
        let moved = build_packet(120, Ipv4Addr::new(192, 168, 1, 42));
        let parsed = parse_mdns_response(&moved, &mut scratch).expect("valid update");
        assert!(cache.apply_response(parsed, now + Duration::from_secs(5)));
        let snap = cache.build_snapshot(6000);
        assert_eq!(
            snap.get(&host_id).unwrap().lan_addresses,
            vec!["192.168.1.42:47470"]
        );

        // TTL=0 goodbye evicts the host immediately.
        let goodbye = build_packet(0, Ipv4Addr::new(192, 168, 1, 42));
        let parsed = parse_mdns_response(&goodbye, &mut scratch).expect("valid goodbye");
        assert!(cache.apply_response(parsed, now + Duration::from_secs(10)));
        assert!(cache.build_snapshot(11_000).is_empty());
    }
}
