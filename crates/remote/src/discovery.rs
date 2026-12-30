//! Lightweight RFC 6762 / RFC 6763 mDNS responder for the v3 LAN remote host
//! (`_niumadev._tcp.local.`).
//!
//! Only answers queries targeting this host's advertised service and ignores incoming response
//! packets, avoiding client DNS caches, long-lived TTL timer heaps, and dedicated OS daemon
//! threads.

use std::collections::HashSet;
use std::future::pending;
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
use std::str::from_utf8;
use std::time::{Duration, Instant};

use nmd_base::id::DeviceId;
use nmd_platform::net::{
    bind_multicast_udp_v4, bind_multicast_udp_v6, set_multicast_if_v4, set_multicast_if_v6,
};
use nmd_remote_core::protocol::{REMOTE_MDNS_SERVICE_TYPE, REMOTE_PROTOCOL_MAJOR};
use tokio::net::UdpSocket;
use tokio::sync::watch;
use tokio::task::{JoinHandle, spawn_blocking};
use tokio::time::{Instant as TokioInstant, MissedTickBehavior, interval, sleep, timeout};
use tracing::{debug, warn};

use crate::lan::{LanIpv4Interface, enumerate_lan_ipv4_interfaces};

const MDNS_PORT: u16 = 5353;
const MDNS_MULTICAST_V4: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
const MDNS_MULTICAST_V6: Ipv6Addr = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 0xfb);
const MDNS_MULTICAST_TTL: u32 = 255;
const DNS_SD_META_QUERY: &str = "_services._dns-sd._udp.local.";

const TYPE_A: u16 = 1;
const TYPE_PTR: u16 = 12;
const TYPE_TXT: u16 = 16;
const TYPE_SRV: u16 = 33;
const TYPE_ANY: u16 = 255;

const CLASS_IN: u16 = 1;
const CLASS_CACHE_FLUSH: u16 = 0x8000;
const QCLASS_UNICAST_RESPONSE: u16 = 0x8000;
const DNS_FLAG_RESPONSE_AA: u16 = 0x8400;

const TTL_SHARED_PTR: u32 = 4500;
const TTL_UNIQUE_RECORD: u32 = 120;
const TTL_LEGACY_UNICAST: u32 = 10;
const TTL_GOODBYE: u32 = 0;

const MAX_DNS_PACKET_BYTES: usize = 2048;
const MAX_DNS_NAME_BYTES: usize = 255;
const MAX_DNS_LABEL_BYTES: usize = 63;
const MAX_TXT_ENTRY_BYTES: usize = 255;
const MAX_QUESTIONS_PER_PACKET: usize = 64;
const MAX_COMPRESSION_JUMPS: usize = 16;

const INITIAL_ANNOUNCE_DELAYS: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(2)];
const INTERFACE_REFRESH_INTERVAL: Duration = Duration::from_secs(15);
const MIN_MULTICAST_REPLY_INTERVAL: Duration = Duration::from_millis(900);
const GOODBYE_REPEAT_DELAY: Duration = Duration::from_millis(120);
const SHUTDOWN_WAIT_TIMEOUT: Duration = Duration::from_millis(400);

const ANSWER_META_PTR: u8 = 1 << 0;
const ANSWER_SERVICE_PTR: u8 = 1 << 1;
const ANSWER_SRV: u8 = 1 << 2;
const ANSWER_TXT: u8 = 1 << 3;
const ANSWER_A: u8 = 1 << 4;
const ANSWER_ALL_SERVICE: u8 = ANSWER_SERVICE_PTR | ANSWER_SRV | ANSWER_TXT | ANSWER_A;

/// Advertises the host's LAN WebSocket endpoint over mDNS while active.
pub struct LanAnnouncer {
    shutdown_tx: watch::Sender<bool>,
    task: Option<JoinHandle<()>>,
}

impl LanAnnouncer {
    /// Starts advertising `_niumadev._tcp.local.` on reachable physical LAN interfaces.
    pub async fn start(host_id: &DeviceId, device_name: &str, port: u16) -> Option<Self> {
        let Some(spec) = ServiceRecordSpec::new(host_id, device_name, port) else {
            warn!("failed to build mDNS service record specification");
            return None;
        };

        let v4_sock = match bind_multicast_udp_v4(MDNS_PORT, MDNS_MULTICAST_TTL) {
            Ok(sock) => sock,
            Err(err) => {
                warn!(error = %err, "failed to bind IPv4 mDNS multicast socket");
                return None;
            }
        };

        let v6_sock = match bind_multicast_udp_v6(MDNS_PORT, MDNS_MULTICAST_TTL) {
            Ok(sock) => Some(sock),
            Err(err) => {
                debug!(error = %err, "IPv6 mDNS multicast socket unavailable; using IPv4 only");
                None
            }
        };

        let initial_ifaces = spawn_blocking(enumerate_lan_ipv4_interfaces)
            .await
            .unwrap_or_default();

        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let task = tokio::spawn(run_responder(
            spec,
            v4_sock,
            v6_sock,
            initial_ifaces,
            shutdown_rx,
        ));

        Some(Self {
            shutdown_tx,
            task: Some(task),
        })
    }

    /// Signals the background responder to send goodbye packets and exit.
    pub fn stop(&self) {
        let _ = self.shutdown_tx.send(true);
    }

    /// Signals shutdown and waits briefly for RFC 6762 goodbye packets to flush.
    pub async fn shutdown(mut self) {
        self.stop();

        if let Some(task) = self.task.take() {
            let _ = timeout(SHUTDOWN_WAIT_TIMEOUT, task).await;
        }
    }
}

impl Drop for LanAnnouncer {
    fn drop(&mut self) {
        self.stop();
    }
}

#[derive(Clone, Debug)]
struct ServiceRecordSpec {
    service_type: String,
    instance_fullname: String,
    host_label: String,
    meta_ptr_encoded: Vec<u8>,
    service_type_encoded: Vec<u8>,
    instance_fullname_encoded: Vec<u8>,
    host_label_encoded: Vec<u8>,
    txt_rdata: Vec<u8>,
    port: u16,
}

impl ServiceRecordSpec {
    fn new(host_id: &DeviceId, device_name: &str, port: u16) -> Option<Self> {
        let service_type = REMOTE_MDNS_SERVICE_TYPE.to_string();
        let instance_label = format!("NiuMaDev-{}", host_id.as_str());
        let instance_fullname = format!("{instance_label}.{service_type}");
        let host_label = format!("nmd-{}.local.", host_id.as_str());

        let meta_ptr_encoded = encode_dns_name(DNS_SD_META_QUERY)?;
        let service_type_encoded = encode_dns_name(&service_type)?;
        let instance_fullname_encoded = encode_dns_name(&instance_fullname)?;
        let host_label_encoded = encode_dns_name(&host_label)?;

        let version = REMOTE_PROTOCOL_MAJOR.to_string();

        let txt_rdata = encode_txt_rdata(&[
            ("v", version.as_str()),
            ("id", host_id.as_str()),
            ("name", device_name),
        ]);

        Some(Self {
            service_type,
            instance_fullname,
            host_label,
            meta_ptr_encoded,
            service_type_encoded,
            instance_fullname_encoded,
            host_label_encoded,
            txt_rdata,
            port,
        })
    }

    fn encoded_name_for_kind(&self, kind: QuestionNameKind) -> &[u8] {
        match kind {
            QuestionNameKind::MetaPtr => &self.meta_ptr_encoded,
            QuestionNameKind::ServicePtr => &self.service_type_encoded,
            QuestionNameKind::Instance => &self.instance_fullname_encoded,
            QuestionNameKind::Host => &self.host_label_encoded,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QuestionNameKind {
    MetaPtr,
    ServicePtr,
    Instance,
    Host,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LegacyQuestion {
    name_kind: QuestionNameKind,
    qtype: u16,
    qclass: u16,
}

#[derive(Debug, PartialEq, Eq)]
struct QueryMatch {
    tx_id: u16,
    answer_mask: u8,
    unicast_requested: bool,
    multicast_requested: bool,
    legacy_questions: Vec<LegacyQuestion>,
}

enum ResponseMode<'a> {
    Multicast,
    Unicast,
    Goodbye,
    LegacyUnicast {
        tx_id: u16,
        questions: &'a [LegacyQuestion],
    },
}

#[derive(Default)]
struct MulticastThrottle {
    last_sent: [Option<Instant>; 5],
}

impl MulticastThrottle {
    fn filter_due(&self, mask: u8, now: Instant) -> u8 {
        let mut allowed = 0u8;

        for (bit, slot) in self.last_sent.iter().enumerate() {
            let flag = 1u8 << bit;

            if (mask & flag) != 0
                && slot.is_none_or(|prev| {
                    now.saturating_duration_since(prev) >= MIN_MULTICAST_REPLY_INTERVAL
                })
            {
                allowed |= flag;
            }
        }

        allowed
    }

    fn mark_sent(&mut self, mask: u8, now: Instant) {
        for (bit, slot) in self.last_sent.iter_mut().enumerate() {
            if (mask & (1u8 << bit)) != 0 {
                *slot = Some(now);
            }
        }
    }
}

struct ResponderState {
    spec: ServiceRecordSpec,
    v4_sock: UdpSocket,
    v6_sock: Option<UdpSocket>,
    interfaces: Vec<LanIpv4Interface>,
    joined_v4: HashSet<Ipv4Addr>,
    joined_v6: HashSet<u32>,
    throttle: MulticastThrottle,
    tx_buf: Vec<u8>,
    name_scratch: String,
}

impl ResponderState {
    fn new(
        spec: ServiceRecordSpec,
        v4_sock: UdpSocket,
        v6_sock: Option<UdpSocket>,
        initial_ifaces: Vec<LanIpv4Interface>,
    ) -> Self {
        let mut state = Self {
            spec,
            v4_sock,
            v6_sock,
            interfaces: Vec::new(),
            joined_v4: HashSet::new(),
            joined_v6: HashSet::new(),
            throttle: MulticastThrottle::default(),
            tx_buf: Vec::with_capacity(512),
            name_scratch: String::with_capacity(128),
        };
        let _ = state.apply_interfaces(initial_ifaces);

        state
    }

    fn apply_interfaces(
        &mut self,
        next: Vec<LanIpv4Interface>,
    ) -> (Vec<LanIpv4Interface>, Vec<Ipv4Addr>) {
        let next_v4: HashSet<Ipv4Addr> = next.iter().map(|iface| iface.ip).collect();
        let next_v6: HashSet<u32> = next.iter().filter_map(|iface| iface.index).collect();

        let removed_ips: Vec<Ipv4Addr> = self
            .joined_v4
            .iter()
            .copied()
            .filter(|ip| !next_v4.contains(ip))
            .collect();

        for ip in &removed_ips {
            let _ = self.v4_sock.leave_multicast_v4(MDNS_MULTICAST_V4, *ip);
            self.joined_v4.remove(ip);
        }

        let mut added = Vec::new();

        for iface in &next {
            if !self.joined_v4.contains(&iface.ip) {
                match self.v4_sock.join_multicast_v4(MDNS_MULTICAST_V4, iface.ip) {
                    Ok(()) => {
                        self.joined_v4.insert(iface.ip);
                        added.push(*iface);
                    }
                    Err(err) if err.kind() == io::ErrorKind::AddrInUse => {
                        self.joined_v4.insert(iface.ip);
                        added.push(*iface);
                    }
                    Err(err) => {
                        debug!(ip = %iface.ip, error = %err, "failed to join IPv4 mDNS multicast group");
                    }
                }
            }
        }

        if let Some(v6_sock) = &self.v6_sock {
            let removed_v6: Vec<u32> = self
                .joined_v6
                .iter()
                .copied()
                .filter(|idx| !next_v6.contains(idx))
                .collect();

            for idx in removed_v6 {
                let _ = v6_sock.leave_multicast_v6(&MDNS_MULTICAST_V6, idx);
                self.joined_v6.remove(&idx);
            }

            for idx in next_v6 {
                if !self.joined_v6.contains(&idx) {
                    match v6_sock.join_multicast_v6(&MDNS_MULTICAST_V6, idx) {
                        Ok(()) => {
                            self.joined_v6.insert(idx);
                        }
                        Err(err) if err.kind() == io::ErrorKind::AddrInUse => {
                            self.joined_v6.insert(idx);
                        }
                        Err(err) => {
                            debug!(if_index = idx, error = %err, "failed to join IPv6 mDNS multicast group");
                        }
                    }
                }
            }
        }

        self.interfaces = next;

        (added, removed_ips)
    }

    async fn announce_interfaces(&mut self, targets: &[LanIpv4Interface]) {
        let now = Instant::now();
        let mut sent_v6_indices = HashSet::new();

        for iface in targets {
            let ips = [iface.ip];

            encode_response(
                &mut self.tx_buf,
                &self.spec,
                &ips,
                ANSWER_ALL_SERVICE,
                ResponseMode::Multicast,
            );

            send_multicast_v4(&self.v4_sock, iface.ip, &self.tx_buf).await;

            if let (Some(v6_sock), Some(idx)) = (&self.v6_sock, iface.index)
                && sent_v6_indices.insert(idx)
            {
                send_multicast_v6(v6_sock, idx, &self.tx_buf).await;
            }
        }

        if !targets.is_empty() {
            self.throttle.mark_sent(ANSWER_ALL_SERVICE, now);
        }
    }

    async fn announce_all(&mut self) {
        let targets = self.interfaces.clone();
        self.announce_interfaces(&targets).await;
    }

    async fn send_removed_ip_goodbye(&mut self, removed_ips: &[Ipv4Addr]) {
        if removed_ips.is_empty() || self.interfaces.is_empty() {
            return;
        }

        encode_response(
            &mut self.tx_buf,
            &self.spec,
            removed_ips,
            ANSWER_A,
            ResponseMode::Goodbye,
        );

        for iface in &self.interfaces {
            send_multicast_v4(&self.v4_sock, iface.ip, &self.tx_buf).await;
        }
    }

    async fn send_goodbye_all(&mut self) {
        let targets = self.interfaces.clone();

        for repeat in 0..2 {
            let mut sent_v6_indices = HashSet::new();

            for iface in &targets {
                let ips = [iface.ip];

                encode_response(
                    &mut self.tx_buf,
                    &self.spec,
                    &ips,
                    ANSWER_ALL_SERVICE,
                    ResponseMode::Goodbye,
                );

                send_multicast_v4(&self.v4_sock, iface.ip, &self.tx_buf).await;

                if let (Some(v6_sock), Some(idx)) = (&self.v6_sock, iface.index)
                    && sent_v6_indices.insert(idx)
                {
                    send_multicast_v6(v6_sock, idx, &self.tx_buf).await;
                }
            }

            if repeat == 0 && !targets.is_empty() {
                sleep(GOODBYE_REPEAT_DELAY).await;
            }
        }
    }

    async fn handle_v4_packet(&mut self, packet: &[u8], src: SocketAddrV4) {
        let Some(query) =
            parse_matching_query(packet, &self.spec, src.port(), &mut self.name_scratch)
        else {
            return;
        };

        let matched = self.matching_v4_interfaces(*src.ip());

        let reply_ips: Vec<Ipv4Addr> = if !matched.is_empty() {
            matched.iter().map(|iface| iface.ip).collect()
        } else if !self.interfaces.is_empty() {
            self.interfaces.iter().map(|iface| iface.ip).collect()
        } else if src.ip().is_loopback() {
            vec![Ipv4Addr::LOCALHOST]
        } else {
            Vec::new()
        };

        if src.port() != MDNS_PORT {
            encode_response(
                &mut self.tx_buf,
                &self.spec,
                &reply_ips,
                query.answer_mask,
                ResponseMode::LegacyUnicast {
                    tx_id: query.tx_id,
                    questions: &query.legacy_questions,
                },
            );

            let _ = self
                .v4_sock
                .send_to(&self.tx_buf, SocketAddr::V4(src))
                .await;

            return;
        }

        if query.unicast_requested {
            encode_response(
                &mut self.tx_buf,
                &self.spec,
                &reply_ips,
                query.answer_mask,
                ResponseMode::Unicast,
            );

            let _ = self
                .v4_sock
                .send_to(&self.tx_buf, SocketAddr::V4(src))
                .await;
        }

        if query.multicast_requested {
            let now = Instant::now();
            let due_mask = self.throttle.filter_due(query.answer_mask, now);

            if due_mask == 0 {
                return;
            }

            let targets: Vec<LanIpv4Interface> = if !matched.is_empty() {
                matched
            } else {
                self.interfaces.clone()
            };

            for iface in &targets {
                let ips = [iface.ip];

                encode_response(
                    &mut self.tx_buf,
                    &self.spec,
                    &ips,
                    due_mask,
                    ResponseMode::Multicast,
                );

                send_multicast_v4(&self.v4_sock, iface.ip, &self.tx_buf).await;
            }

            if !targets.is_empty() {
                self.throttle.mark_sent(due_mask, now);
            }
        }
    }

    async fn handle_v6_packet(&mut self, packet: &[u8], src: SocketAddrV6) {
        let Some(query) =
            parse_matching_query(packet, &self.spec, src.port(), &mut self.name_scratch)
        else {
            return;
        };

        let reply_ips: Vec<Ipv4Addr> = self.interfaces.iter().map(|iface| iface.ip).collect();

        let Some(v6_sock) = &self.v6_sock else {
            return;
        };

        if src.port() != MDNS_PORT {
            encode_response(
                &mut self.tx_buf,
                &self.spec,
                &reply_ips,
                query.answer_mask,
                ResponseMode::LegacyUnicast {
                    tx_id: query.tx_id,
                    questions: &query.legacy_questions,
                },
            );

            let _ = v6_sock.send_to(&self.tx_buf, SocketAddr::V6(src)).await;

            return;
        }

        if query.unicast_requested {
            encode_response(
                &mut self.tx_buf,
                &self.spec,
                &reply_ips,
                query.answer_mask,
                ResponseMode::Unicast,
            );

            let _ = v6_sock.send_to(&self.tx_buf, SocketAddr::V6(src)).await;
        }

        if query.multicast_requested {
            let now = Instant::now();
            let due_mask = self.throttle.filter_due(query.answer_mask, now);

            if due_mask == 0 {
                return;
            }

            encode_response(
                &mut self.tx_buf,
                &self.spec,
                &reply_ips,
                due_mask,
                ResponseMode::Multicast,
            );

            let mut sent_any = false;
            let mut sent_indices = HashSet::new();

            for iface in &self.interfaces {
                if let Some(idx) = iface.index
                    && sent_indices.insert(idx)
                {
                    send_multicast_v6(v6_sock, idx, &self.tx_buf).await;
                    sent_any = true;
                }
            }

            if sent_any {
                self.throttle.mark_sent(due_mask, now);
            }
        }
    }

    fn matching_v4_interfaces(&self, peer: Ipv4Addr) -> Vec<LanIpv4Interface> {
        self.interfaces
            .iter()
            .copied()
            .filter(|iface| iface.contains(peer))
            .collect()
    }
}

async fn run_responder(
    spec: ServiceRecordSpec,
    v4_sock: UdpSocket,
    v6_sock: Option<UdpSocket>,
    initial_ifaces: Vec<LanIpv4Interface>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let mut state = ResponderState::new(spec, v4_sock, v6_sock, initial_ifaces);
    state.announce_all().await;

    let mut announce_step = 0usize;
    let announce_sleep = sleep(INITIAL_ANNOUNCE_DELAYS[0]);
    tokio::pin!(announce_sleep);

    let mut refresh_tick = interval(INTERFACE_REFRESH_INTERVAL);
    refresh_tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    refresh_tick.tick().await;

    let mut v4_buf = [0u8; MAX_DNS_PACKET_BYTES];
    let mut v6_buf = [0u8; MAX_DNS_PACKET_BYTES];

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

            _ = &mut announce_sleep, if announce_step < INITIAL_ANNOUNCE_DELAYS.len() => {
                state.announce_all().await;
                announce_step += 1;

                if let Some(next_delay) = INITIAL_ANNOUNCE_DELAYS.get(announce_step) {
                    announce_sleep.as_mut().reset(TokioInstant::now() + *next_delay);
                }
            }

            _ = refresh_tick.tick() => {
                let Ok(next_ifaces) = spawn_blocking(enumerate_lan_ipv4_interfaces).await else {
                    continue;
                };

                let (added, removed_ips) = state.apply_interfaces(next_ifaces);

                if !removed_ips.is_empty() {
                    state.send_removed_ip_goodbye(&removed_ips).await;
                }
                if !added.is_empty() {
                    state.announce_interfaces(&added).await;
                }
            }

            recv = state.v4_sock.recv_from(&mut v4_buf) => {
                match recv {
                    Ok((len, SocketAddr::V4(src))) => {
                        state.handle_v4_packet(&v4_buf[..len], src).await;
                    }
                    Ok(_) => {}
                    Err(err) => {
                        debug!(error = %err, "IPv4 mDNS recv_from error");
                    }
                }
            }

            recv = recv_v6_optional(&state.v6_sock, &mut v6_buf), if state.v6_sock.is_some() => {
                match recv {
                    Ok((len, SocketAddr::V6(src))) => {
                        state.handle_v6_packet(&v6_buf[..len], src).await;
                    }
                    Ok(_) => {}
                    Err(err) => {
                        debug!(error = %err, "IPv6 mDNS recv_from error");
                    }
                }
            }
        }
    }

    state.send_goodbye_all().await;
}

async fn recv_v6_optional(
    sock: &Option<UdpSocket>,
    buf: &mut [u8],
) -> io::Result<(usize, SocketAddr)> {
    match sock {
        Some(sock) => sock.recv_from(buf).await,
        None => pending().await,
    }
}

async fn send_multicast_v4(sock: &UdpSocket, iface_ip: Ipv4Addr, packet: &[u8]) {
    if let Err(err) = set_multicast_if_v4(sock, iface_ip) {
        debug!(ip = %iface_ip, error = %err, "failed to select IPv4 multicast interface");
        return;
    }

    let dest = SocketAddr::V4(SocketAddrV4::new(MDNS_MULTICAST_V4, MDNS_PORT));

    if let Err(err) = sock.send_to(packet, dest).await {
        debug!(ip = %iface_ip, error = %err, "failed to send IPv4 mDNS packet");
    }
}

async fn send_multicast_v6(sock: &UdpSocket, iface_index: u32, packet: &[u8]) {
    if let Err(err) = set_multicast_if_v6(sock, iface_index) {
        debug!(if_index = iface_index, error = %err, "failed to select IPv6 multicast interface");
        return;
    }

    let dest = SocketAddr::V6(SocketAddrV6::new(
        MDNS_MULTICAST_V6,
        MDNS_PORT,
        0,
        iface_index,
    ));

    if let Err(err) = sock.send_to(packet, dest).await {
        debug!(if_index = iface_index, error = %err, "failed to send IPv6 mDNS packet");
    }
}

fn parse_matching_query(
    packet: &[u8],
    spec: &ServiceRecordSpec,
    src_port: u16,
    name_scratch: &mut String,
) -> Option<QueryMatch> {
    if packet.len() < 12 {
        return None;
    }

    let flags = u16::from_be_bytes([packet[2], packet[3]]);

    // Drop responses (`QR == 1`) and non-standard opcodes immediately.
    if (flags & 0xF800) != 0 {
        return None;
    }

    let qdcount = u16::from_be_bytes([packet[4], packet[5]]) as usize;

    if qdcount == 0 || qdcount > MAX_QUESTIONS_PER_PACKET {
        return None;
    }

    let tx_id = u16::from_be_bytes([packet[0], packet[1]]);
    let is_legacy = src_port != MDNS_PORT;

    let mut offset = 12usize;
    let mut answer_mask = 0u8;
    let mut unicast_requested = false;
    let mut multicast_requested = false;
    let mut legacy_questions = Vec::new();

    for _ in 0..qdcount {
        offset = parse_dns_name(packet, offset, name_scratch)?;

        if offset + 4 > packet.len() {
            return None;
        }

        let qtype = u16::from_be_bytes([packet[offset], packet[offset + 1]]);
        let raw_qclass = u16::from_be_bytes([packet[offset + 2], packet[offset + 3]]);
        offset += 4;

        let unicast_bit = (raw_qclass & QCLASS_UNICAST_RESPONSE) != 0;
        let qclass = raw_qclass & 0x7FFF;

        if qclass != CLASS_IN && qclass != TYPE_ANY {
            continue;
        }

        let (matched_bits, name_kind) = match_question(name_scratch, qtype, spec);

        if matched_bits != 0 {
            answer_mask |= matched_bits;
            unicast_requested |= unicast_bit;
            multicast_requested |= !unicast_bit;

            if is_legacy && let Some(kind) = name_kind {
                legacy_questions.push(LegacyQuestion {
                    name_kind: kind,
                    qtype,
                    qclass,
                });
            }
        }
    }

    if answer_mask == 0 {
        return None;
    }

    Some(QueryMatch {
        tx_id,
        answer_mask,
        unicast_requested,
        multicast_requested,
        legacy_questions,
    })
}

fn match_question(
    qname: &str,
    qtype: u16,
    spec: &ServiceRecordSpec,
) -> (u8, Option<QuestionNameKind>) {
    if qname.eq_ignore_ascii_case(DNS_SD_META_QUERY) {
        let bits = if qtype == TYPE_PTR || qtype == TYPE_ANY {
            ANSWER_META_PTR
        } else {
            0
        };

        return (bits, Some(QuestionNameKind::MetaPtr));
    }

    if qname.eq_ignore_ascii_case(&spec.service_type) {
        let bits = if qtype == TYPE_PTR || qtype == TYPE_ANY {
            ANSWER_SERVICE_PTR
        } else {
            0
        };

        return (bits, Some(QuestionNameKind::ServicePtr));
    }

    if qname.eq_ignore_ascii_case(&spec.instance_fullname) {
        let bits = match qtype {
            TYPE_SRV => ANSWER_SRV,
            TYPE_TXT => ANSWER_TXT,
            TYPE_ANY => ANSWER_SRV | ANSWER_TXT,
            _ => 0,
        };

        return (bits, Some(QuestionNameKind::Instance));
    }

    if qname.eq_ignore_ascii_case(&spec.host_label) {
        let bits = if qtype == TYPE_A || qtype == TYPE_ANY {
            ANSWER_A
        } else {
            0
        };

        return (bits, Some(QuestionNameKind::Host));
    }

    (0, None)
}

fn parse_dns_name(packet: &[u8], start: usize, out: &mut String) -> Option<usize> {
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

fn encode_dns_name(name: &str) -> Option<Vec<u8>> {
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

fn encode_txt_rdata(entries: &[(&str, &str)]) -> Vec<u8> {
    let mut out = Vec::new();

    for (key, value) in entries {
        let prefix_len = key.len() + 1;

        if prefix_len > MAX_TXT_ENTRY_BYTES {
            continue;
        }

        let max_val_bytes = MAX_TXT_ENTRY_BYTES - prefix_len;
        let truncated_val = truncate_utf8_bytes(value, max_val_bytes);
        let entry_len = prefix_len + truncated_val.len();

        out.push(entry_len as u8);
        out.extend_from_slice(key.as_bytes());
        out.push(b'=');
        out.extend_from_slice(truncated_val.as_bytes());
    }

    if out.is_empty() {
        out.push(0);
    }

    out
}

fn truncate_utf8_bytes(value: &str, max_bytes: usize) -> &str {
    if value.len() <= max_bytes {
        return value;
    }

    let mut end = max_bytes;

    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }

    &value[..end]
}

fn encode_response(
    out: &mut Vec<u8>,
    spec: &ServiceRecordSpec,
    ips: &[Ipv4Addr],
    answer_mask: u8,
    mode: ResponseMode<'_>,
) {
    out.clear();

    let (tx_id, questions, ptr_ttl, unique_ttl, use_cache_flush, include_additionals) = match mode {
        ResponseMode::Multicast | ResponseMode::Unicast => {
            (0u16, &[][..], TTL_SHARED_PTR, TTL_UNIQUE_RECORD, true, true)
        }
        ResponseMode::Goodbye => (0u16, &[][..], TTL_GOODBYE, TTL_GOODBYE, false, false),
        ResponseMode::LegacyUnicast { tx_id, questions } => (
            tx_id,
            questions,
            TTL_LEGACY_UNICAST,
            TTL_LEGACY_UNICAST,
            false,
            true,
        ),
    };

    let unique_class = if use_cache_flush {
        CLASS_IN | CLASS_CACHE_FLUSH
    } else {
        CLASS_IN
    };

    // Reserve the 12-byte DNS header and patch counts after writing sections.
    out.extend_from_slice(&tx_id.to_be_bytes());
    out.extend_from_slice(&DNS_FLAG_RESPONSE_AA.to_be_bytes());
    out.extend_from_slice(&(questions.len() as u16).to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());

    for question in questions {
        out.extend_from_slice(spec.encoded_name_for_kind(question.name_kind));
        out.extend_from_slice(&question.qtype.to_be_bytes());
        out.extend_from_slice(&question.qclass.to_be_bytes());
    }

    let mut ancount = 0u16;
    let mut arcount = 0u16;

    if (answer_mask & ANSWER_META_PTR) != 0 {
        write_rr(
            out,
            &spec.meta_ptr_encoded,
            TYPE_PTR,
            CLASS_IN,
            ptr_ttl,
            &spec.service_type_encoded,
        );

        ancount += 1;
    }

    if (answer_mask & ANSWER_SERVICE_PTR) != 0 {
        write_rr(
            out,
            &spec.service_type_encoded,
            TYPE_PTR,
            CLASS_IN,
            ptr_ttl,
            &spec.instance_fullname_encoded,
        );

        ancount += 1;
    }

    if (answer_mask & ANSWER_SRV) != 0 {
        write_srv_rr(out, spec, unique_class, unique_ttl);
        ancount += 1;
    }

    if (answer_mask & ANSWER_TXT) != 0 {
        write_rr(
            out,
            &spec.instance_fullname_encoded,
            TYPE_TXT,
            unique_class,
            unique_ttl,
            &spec.txt_rdata,
        );

        ancount += 1;
    }

    if (answer_mask & ANSWER_A) != 0 {
        for ip in ips {
            write_rr(
                out,
                &spec.host_label_encoded,
                TYPE_A,
                unique_class,
                unique_ttl,
                &ip.octets(),
            );

            ancount += 1;
        }
    }

    if include_additionals {
        let mut additional_mask = 0u8;

        if (answer_mask & ANSWER_SERVICE_PTR) != 0 {
            additional_mask |= ANSWER_SRV | ANSWER_TXT | ANSWER_A;
        } else if (answer_mask & (ANSWER_SRV | ANSWER_TXT)) != 0 {
            additional_mask |= ANSWER_A;
        }

        additional_mask &= !answer_mask;

        if (additional_mask & ANSWER_SRV) != 0 {
            write_srv_rr(out, spec, unique_class, unique_ttl);
            arcount += 1;
        }

        if (additional_mask & ANSWER_TXT) != 0 {
            write_rr(
                out,
                &spec.instance_fullname_encoded,
                TYPE_TXT,
                unique_class,
                unique_ttl,
                &spec.txt_rdata,
            );

            arcount += 1;
        }

        if (additional_mask & ANSWER_A) != 0 {
            for ip in ips {
                write_rr(
                    out,
                    &spec.host_label_encoded,
                    TYPE_A,
                    unique_class,
                    unique_ttl,
                    &ip.octets(),
                );

                arcount += 1;
            }
        }
    }

    out[6..8].copy_from_slice(&ancount.to_be_bytes());
    out[10..12].copy_from_slice(&arcount.to_be_bytes());
}

fn write_srv_rr(out: &mut Vec<u8>, spec: &ServiceRecordSpec, class: u16, ttl: u32) {
    let rdlen = (6 + spec.host_label_encoded.len()) as u16;
    out.extend_from_slice(&spec.instance_fullname_encoded);
    out.extend_from_slice(&TYPE_SRV.to_be_bytes());
    out.extend_from_slice(&class.to_be_bytes());
    out.extend_from_slice(&ttl.to_be_bytes());
    out.extend_from_slice(&rdlen.to_be_bytes());
    // Priority = 0, Weight = 0.
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&spec.port.to_be_bytes());
    out.extend_from_slice(&spec.host_label_encoded);
}

fn write_rr(
    out: &mut Vec<u8>,
    encoded_name: &[u8],
    rtype: u16,
    class: u16,
    ttl: u32,
    rdata: &[u8],
) {
    out.extend_from_slice(encoded_name);
    out.extend_from_slice(&rtype.to_be_bytes());
    out.extend_from_slice(&class.to_be_bytes());
    out.extend_from_slice(&ttl.to_be_bytes());
    out.extend_from_slice(&(rdata.len() as u16).to_be_bytes());
    out.extend_from_slice(rdata);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_spec() -> ServiceRecordSpec {
        let host_id = DeviceId::from("abcd1234efgh5678");
        ServiceRecordSpec::new(&host_id, "NiuMa Desktop 测试", 47470).expect("valid spec")
    }

    fn build_query_packet(tx_id: u16, questions: &[(&str, u16, u16)]) -> Vec<u8> {
        let mut pkt = Vec::new();
        pkt.extend_from_slice(&tx_id.to_be_bytes());
        pkt.extend_from_slice(&0u16.to_be_bytes());
        pkt.extend_from_slice(&(questions.len() as u16).to_be_bytes());
        pkt.extend_from_slice(&0u16.to_be_bytes());
        pkt.extend_from_slice(&0u16.to_be_bytes());
        pkt.extend_from_slice(&0u16.to_be_bytes());

        for &(name, qtype, qclass) in questions {
            pkt.extend_from_slice(&encode_dns_name(name).expect("valid name"));
            pkt.extend_from_slice(&qtype.to_be_bytes());
            pkt.extend_from_slice(&qclass.to_be_bytes());
        }

        pkt
    }

    #[derive(Debug)]
    struct ParsedRr {
        name: String,
        rtype: u16,
        class: u16,
        ttl: u32,
        rdata: Vec<u8>,
    }

    fn parse_response_packet(packet: &[u8]) -> (u16, u16, u16, Vec<ParsedRr>, Vec<ParsedRr>) {
        let tx_id = u16::from_be_bytes([packet[0], packet[1]]);
        let flags = u16::from_be_bytes([packet[2], packet[3]]);
        let qdcount = u16::from_be_bytes([packet[4], packet[5]]);
        let ancount = u16::from_be_bytes([packet[6], packet[7]]);
        let arcount = u16::from_be_bytes([packet[10], packet[11]]);

        let mut offset = 12usize;
        let mut scratch = String::new();

        for _ in 0..qdcount {
            offset = parse_dns_name(packet, offset, &mut scratch).expect("valid question name");
            offset += 4;
        }

        let mut parse_rrs = |count: u16| {
            let mut rrs = Vec::new();

            for _ in 0..count {
                offset = parse_dns_name(packet, offset, &mut scratch).expect("valid rr name");
                let rtype = u16::from_be_bytes([packet[offset], packet[offset + 1]]);
                let class = u16::from_be_bytes([packet[offset + 2], packet[offset + 3]]);

                let ttl = u32::from_be_bytes([
                    packet[offset + 4],
                    packet[offset + 5],
                    packet[offset + 6],
                    packet[offset + 7],
                ]);

                let rdlen = u16::from_be_bytes([packet[offset + 8], packet[offset + 9]]) as usize;
                offset += 10;
                let rdata = packet[offset..offset + rdlen].to_vec();
                offset += rdlen;

                rrs.push(ParsedRr {
                    name: scratch.clone(),
                    rtype,
                    class,
                    ttl,
                    rdata,
                });
            }

            rrs
        };

        let answers = parse_rrs(ancount);
        let additionals = parse_rrs(arcount);
        assert_eq!(offset, packet.len());

        (tx_id, flags, qdcount, answers, additionals)
    }

    #[test]
    fn ignores_responses_and_rejects_compression_pointer_loops() {
        let spec = test_spec();
        let mut scratch = String::new();

        // Response packet (`QR = 1`) must be ignored completely.
        let mut resp = Vec::new();

        encode_response(
            &mut resp,
            &spec,
            &[Ipv4Addr::new(192, 168, 1, 20)],
            ANSWER_ALL_SERVICE,
            ResponseMode::Multicast,
        );

        assert!(parse_matching_query(&resp, &spec, MDNS_PORT, &mut scratch).is_none());

        // Self-referential compression pointer at offset 12 (`0xC0 0x0C`) must not hang.
        let malformed = [0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0xC0, 0x0C, 0, 12, 0, 1];
        assert!(parse_matching_query(&malformed, &spec, MDNS_PORT, &mut scratch).is_none());
    }

    #[test]
    fn parses_case_insensitive_queries_and_encodes_ptr_srv_txt_a_and_goodbye() {
        let spec = test_spec();
        let mut scratch = String::new();

        let query_pkt = build_query_packet(
            0,
            &[
                (
                    "_NIUMADEV._TCP.LOCAL.",
                    TYPE_PTR,
                    CLASS_IN | QCLASS_UNICAST_RESPONSE,
                ),
                ("_other._tcp.local.", TYPE_PTR, CLASS_IN),
            ],
        );
        let matched =
            parse_matching_query(&query_pkt, &spec, MDNS_PORT, &mut scratch).expect("should match");

        assert_eq!(matched.answer_mask, ANSWER_SERVICE_PTR);
        assert!(matched.unicast_requested);
        assert!(!matched.multicast_requested);

        let mut packet = Vec::new();
        let ip = Ipv4Addr::new(192, 168, 1, 42);

        encode_response(
            &mut packet,
            &spec,
            &[ip],
            matched.answer_mask,
            ResponseMode::Multicast,
        );

        let (tx_id, flags, qdcount, answers, additionals) = parse_response_packet(&packet);
        assert_eq!(tx_id, 0);
        assert_eq!(flags, DNS_FLAG_RESPONSE_AA);
        assert_eq!(qdcount, 0);
        assert_eq!(answers.len(), 1);
        assert_eq!(answers[0].rtype, TYPE_PTR);
        assert_eq!(answers[0].class, CLASS_IN);
        assert_eq!(answers[0].ttl, TTL_SHARED_PTR);

        // PTR response includes SRV, TXT, and A in the Additional Records section.
        assert_eq!(additionals.len(), 3);
        assert_eq!(additionals[0].rtype, TYPE_SRV);
        assert_eq!(additionals[0].class, CLASS_IN | CLASS_CACHE_FLUSH);
        assert_eq!(additionals[1].rtype, TYPE_TXT);
        assert_eq!(additionals[1].class, CLASS_IN | CLASS_CACHE_FLUSH);
        assert_eq!(additionals[2].rtype, TYPE_A);
        assert_eq!(additionals[2].rdata, ip.octets());

        // Goodbye clears TTL to 0 without cache-flush bits.
        encode_response(
            &mut packet,
            &spec,
            &[ip],
            ANSWER_ALL_SERVICE,
            ResponseMode::Goodbye,
        );

        let (_, _, _, goodbye_answers, goodbye_add) = parse_response_packet(&packet);
        assert_eq!(goodbye_answers.len(), 4);
        assert!(goodbye_add.is_empty());
        assert!(
            goodbye_answers
                .iter()
                .all(|rr| rr.ttl == 0 && rr.class == CLASS_IN)
        );
    }

    #[test]
    fn encodes_legacy_unicast_reply_and_truncates_oversized_utf8_txt() {
        let host_id = DeviceId::from("abcd1234efgh5678");
        let long_name = "中".repeat(120);
        let spec = ServiceRecordSpec::new(&host_id, &long_name, 47470).expect("valid spec");

        // Verify every TXT entry stays <= 255 bytes and preserves valid UTF-8.
        let mut cursor = 0usize;

        while cursor < spec.txt_rdata.len() {
            let entry_len = spec.txt_rdata[cursor] as usize;
            let entry = &spec.txt_rdata[cursor + 1..cursor + 1 + entry_len];
            assert!(from_utf8(entry).is_ok());
            cursor += 1 + entry_len;
        }

        assert_eq!(cursor, spec.txt_rdata.len());

        let mut scratch = String::new();
        let legacy_pkt = build_query_packet(0xBEEF, &[(&spec.host_label, TYPE_A, CLASS_IN)]);
        let matched =
            parse_matching_query(&legacy_pkt, &spec, 54321, &mut scratch).expect("legacy match");
        assert_eq!(matched.tx_id, 0xBEEF);
        assert_eq!(matched.legacy_questions.len(), 1);

        let mut packet = Vec::new();

        encode_response(
            &mut packet,
            &spec,
            &[Ipv4Addr::new(10, 0, 0, 8)],
            matched.answer_mask,
            ResponseMode::LegacyUnicast {
                tx_id: matched.tx_id,
                questions: &matched.legacy_questions,
            },
        );

        let (tx_id, _, qdcount, answers, _) = parse_response_packet(&packet);
        assert_eq!(tx_id, 0xBEEF);
        assert_eq!(qdcount, 1);
        assert_eq!(answers.len(), 1);
        assert_eq!(answers[0].class, CLASS_IN);
        assert_eq!(answers[0].ttl, TTL_LEGACY_UNICAST);
    }

    #[tokio::test]
    async fn responder_answers_udp_query_on_loopback_and_throttles_multicast() {
        let spec = test_spec();
        let responder_sock = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind responder");
        let responder_addr = responder_sock.local_addr().expect("responder addr");
        let client_sock = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind client");

        let mut state = ResponderState::new(spec.clone(), responder_sock, None, Vec::new());

        let query = build_query_packet(0x1234, &[(&spec.service_type, TYPE_PTR, CLASS_IN)]);
        client_sock
            .send_to(&query, responder_addr)
            .await
            .expect("send query");

        let mut recv_buf = [0u8; MAX_DNS_PACKET_BYTES];

        let (len, src) = state
            .v4_sock
            .recv_from(&mut recv_buf)
            .await
            .expect("recv query");

        let SocketAddr::V4(src_v4) = src else {
            panic!("expected IPv4 source");
        };

        state.handle_v4_packet(&recv_buf[..len], src_v4).await;

        let (reply_len, _) = timeout(Duration::from_secs(1), client_sock.recv_from(&mut recv_buf))
            .await
            .expect("reply within timeout")
            .expect("recv reply");
        let (tx_id, flags, qdcount, answers, additionals) =
            parse_response_packet(&recv_buf[..reply_len]);

        assert_eq!(tx_id, 0x1234);
        assert_eq!(flags, DNS_FLAG_RESPONSE_AA);
        assert_eq!(qdcount, 1);
        assert_eq!(answers.len(), 1);
        assert_eq!(answers[0].name, spec.service_type);
        assert_eq!(additionals.len(), 3);
        assert_eq!(additionals[2].rdata, Ipv4Addr::LOCALHOST.octets());

        // Multicast throttle suppresses immediate duplicate broadcasts for the same record bit.
        let now = Instant::now();
        state.throttle.mark_sent(ANSWER_SERVICE_PTR, now);
        assert_eq!(state.throttle.filter_due(ANSWER_SERVICE_PTR, now), 0);
        assert_eq!(state.throttle.filter_due(ANSWER_A, now), ANSWER_A);
        assert_eq!(
            state
                .throttle
                .filter_due(ANSWER_SERVICE_PTR, now + MIN_MULTICAST_REPLY_INTERVAL),
            ANSWER_SERVICE_PTR
        );
    }
}
