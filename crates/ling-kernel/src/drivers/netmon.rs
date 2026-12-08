//! The network monitor: what a network instrument (IPLing) shows on LingOS, in the same
//! line formats its Windows collectors write, so the app parses one shape everywhere.
//!
//! * [`snapshot`] -- interfaces, the TCP table, listeners, ARP neighbours, round-trip
//!   times to connected hosts, protocol counters (`if|`, `tcp|`, `lis|`, `nb|`, `rtt|`,
//!   `proto|`, `tot|`, `end|` lines; see IPLing's collector.ps1).
//! * jobs -- ping, traceroute, DNS lookup, WHOIS ([`job_start`] / [`job_poll`] /
//!   [`job_stop`]), each a small state machine advanced by the app's own polls: nothing
//!   blocks the app's frame, nothing runs once the app has gone.
//! * [`capture_start`] / [`capture_text`] -- the packet inspector: the IPv4 headers of
//!   the frames the NIC sends and receives (and their first 64 bytes), newest 240.
//!
//! What keeps it safe:
//! * everything answers only for a signed-in user with the screen unlocked
//!   (`keyring::is_unlocked`, as for gamepads); a locked screen stops a capture;
//! * apps never hand the kernel packet bytes: the only packets sent for them are ICMP echo
//!   requests built here (ping, traceroute, RTTs), DNS queries for the record types
//!   listed below, and a WHOIS query line on TCP port 43 -- no other port, no raw sockets;
//! * targets are host names / IPv4 literals checked character by character; probes are
//!   paced by the kernel (2 pings a second, 30 hops, 8 RTT probes a second);
//! * a job or capture belongs to the app that started it: other apps cannot read it, and
//!   it ends with that app (`app_ended`); at most [`MAX_JOBS`] jobs at once;
//! * the capture is started by the app with the screen (not from a background turn), says
//!   so on the console, and keeps headers plus 64 bytes per packet in memory only.

use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

use crate::arch::timer;
use crate::drivers::netstack as ns;

// ---------------------------------------------------------------------------------------
// Protocol counters (bumped by the NIC wrappers for every frame, and by the TCP code)
// ---------------------------------------------------------------------------------------

const TCP_IN: usize = 0;
const TCP_OUT: usize = 1;
const TCP_RTX: usize = 2;
const TCP_FAIL: usize = 3;
const TCP_RST: usize = 4;
const UDP_IN: usize = 5;
const UDP_OUT: usize = 6;
const UDP_NOPORT: usize = 7;
const UDP_ERR: usize = 8;
const ICMP_IN: usize = 9;
const ICMP_OUT: usize = 10;
static COUNT: [AtomicU64; 11] = [const { AtomicU64::new(0) }; 11];

fn bump(i: usize) {
    COUNT[i].fetch_add(1, Relaxed);
}
pub fn note_tcp_rtx() {
    bump(TCP_RTX);
}
pub fn note_tcp_fail() {
    bump(TCP_FAIL);
}
pub fn note_udp_noport() {
    bump(UDP_NOPORT);
}

/// Every Ethernet frame the NIC sends (`out`) or receives: counters, and the capture ring
/// while one is on.
pub fn frame(buf: &[u8], out: bool) {
    if buf.len() < 34 || buf[12] != 0x08 || buf[13] != 0x00 || buf[14] >> 4 != 4 {
        return;
    }
    let ihl = ((buf[14] & 0x0F) as usize) * 4;
    match buf[23] {
        6 => {
            bump(if out { TCP_OUT } else { TCP_IN });
            if 14 + ihl + 14 <= buf.len() && buf[14 + ihl + 13] & 0x04 != 0 {
                bump(TCP_RST);
            }
        },
        17 => {
            bump(if out { UDP_OUT } else { UDP_IN });
            if !out && 14 + ihl + 8 > buf.len() {
                bump(UDP_ERR);
            }
        },
        1 => bump(if out { ICMP_OUT } else { ICMP_IN }),
        _ => {},
    }
    if CAP_ON.load(Relaxed) {
        capture_frame(&buf[14..], out);
    }
}

// ---------------------------------------------------------------------------------------
// Who may ask
// ---------------------------------------------------------------------------------------

/// A signed-in user with the screen unlocked.
pub fn allowed() -> bool {
    crate::keyring::at_screen()
}

fn ip_s(a: [u8; 4]) -> String {
    format!("{}.{}.{}.{}", a[0], a[1], a[2], a[3])
}

fn parse_ip(s: &str) -> Option<[u8; 4]> {
    let mut out = [0u8; 4];
    let mut n = 0;
    for part in s.split('.') {
        if n == 4 || part.is_empty() || part.len() > 3 || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let v: u32 = part.parse().ok()?;
        if v > 255 {
            return None;
        }
        out[n] = v as u8;
        n += 1;
    }
    if n == 4 {
        Some(out)
    } else {
        None
    }
}

/// A host name or IPv4 literal: letters, digits, '.', '-', '_' (1..=253 bytes, no
/// leading '-' or '.', no empty label).
pub fn valid_target(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 253
        && !s.starts_with('-')
        && !s.starts_with('.')
        && !s.contains("..")
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-' || b == b'_')
}

/// A field for a `|`-separated line: no separators, no control characters.
fn clean(s: &str) -> String {
    s.chars().map(|c| if c == '|' { '/' } else if c.is_control() { ' ' } else { c }).collect::<String>().trim().into()
}

fn now_us() -> u64 {
    timer::now_us()
}

fn unix_ms() -> u64 {
    crate::clock::unix_now() * 1000 + timer::now_ms() % 1000
}

// ---------------------------------------------------------------------------------------
// ICMP: what came back for our probes
// ---------------------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct IcmpEv {
    from: [u8; 4],
    ttl: u8,
    ty: u8,
    ident: u16,
    seq: u16,
    at_us: u64,
}

static mut ICMP_EV: Vec<IcmpEv> = Vec::new();
const ICMP_EV_MAX: usize = 128;
/// The identifier of the snapshot's RTT probes (jobs use 0x5000 + their id).
const RTT_IDENT: u16 = 0x4C52;

fn icmp_events() -> &'static mut Vec<IcmpEv> {
    unsafe { &mut *(&raw mut ICMP_EV) }
}

/// An ICMP message arrived from `from` (its IP TTL `ttl`; `icmp` from the type byte on).
pub fn on_icmp(from: [u8; 4], ttl: u8, icmp: &[u8]) {
    if icmp.len() < 8 {
        return;
    }
    let ty = icmp[0];
    let (ident, seq) = match ty {
        0 => (u16::from_be_bytes([icmp[4], icmp[5]]), u16::from_be_bytes([icmp[6], icmp[7]])),
        // TTL exceeded / unreachable: the start of our own packet follows the 8-byte header
        3 | 11 => {
            let o = &icmp[8..];
            if o.len() < 28 || o[9] != 1 {
                return;
            }
            let ihl = ((o[0] & 0x0F) as usize) * 4;
            if o.len() < ihl + 8 || o[ihl] != 8 {
                return;
            }
            (u16::from_be_bytes([o[ihl + 4], o[ihl + 5]]), u16::from_be_bytes([o[ihl + 6], o[ihl + 7]]))
        },
        _ => return,
    };
    let ev = IcmpEv { from, ttl, ty, ident, seq, at_us: now_us() };
    if ident == RTT_IDENT && ty == 0 {
        rtt_reply(&ev);
        return;
    }
    let v = icmp_events();
    if v.len() >= ICMP_EV_MAX {
        v.remove(0);
    }
    v.push(ev);
}

/// Take the events for probe identifier `ident`.
fn take_events(ident: u16) -> Vec<IcmpEv> {
    let v = icmp_events();
    let mut got = Vec::new();
    let mut i = 0;
    while i < v.len() {
        if v[i].ident == ident {
            got.push(v.remove(i));
        } else {
            i += 1;
        }
    }
    got
}

// ---------------------------------------------------------------------------------------
// Round-trip times to the hosts we are connected to (the map's distances)
// ---------------------------------------------------------------------------------------

struct Rtt {
    ip: [u8; 4],
    last: f64,
    min: f64,
    sent: u32,
    ok: u32,
    ttl: u8,
    at_ms: u64,
    /// (sequence, sent at us) of the probe in flight
    pending: Option<(u16, u64)>,
}

static mut RTTS: Vec<Rtt> = Vec::new();
static mut RTT_SEQ: u16 = 0;
static mut RTT_ROUND_MS: u64 = 0;

fn rtts() -> &'static mut Vec<Rtt> {
    unsafe { &mut *(&raw mut RTTS) }
}

fn rtt_reply(ev: &IcmpEv) {
    for r in rtts().iter_mut() {
        if let Some((seq, at)) = r.pending {
            if seq == ev.seq && r.ip == ev.from {
                let ms = (ev.at_us.saturating_sub(at)) as f64 / 1000.0;
                let ms = libm::round(ms * 10.0) / 10.0;
                r.last = ms;
                r.ok += 1;
                r.ttl = ev.ttl;
                if r.min < 0.0 || ms < r.min {
                    r.min = ms;
                }
                r.pending = None;
            }
        }
    }
}

/// One RTT round (at most once a second): probes that went unanswered count as lost, then
/// up to 8 connected hosts -- the least recently measured -- get an echo request.
fn rtt_round(remote: &[[u8; 4]]) {
    let now = timer::now_ms();
    if now.wrapping_sub(unsafe { RTT_ROUND_MS }) < 1000 {
        return;
    }
    unsafe { RTT_ROUND_MS = now };
    let t = now_us();
    let v = rtts();
    for r in v.iter_mut() {
        if let Some((_, at)) = r.pending {
            if t.saturating_sub(at) > 900_000 {
                r.pending = None;
                r.last = -1.0;
            }
        }
    }
    // forget hosts gone for 5 minutes
    v.retain(|r| remote.contains(&r.ip) || now.wrapping_sub(r.at_ms) < 300_000);
    for ip in remote {
        if !v.iter().any(|r| r.ip == *ip) {
            v.push(Rtt { ip: *ip, last: -1.0, min: -1.0, sent: 0, ok: 0, ttl: 0, at_ms: 0, pending: None });
        }
    }
    let mut due: Vec<usize> = (0..v.len()).filter(|&i| remote.contains(&v[i].ip) && v[i].pending.is_none()).collect();
    due.sort_by_key(|&i| v[i].at_ms);
    for &i in due.iter().take(8) {
        let seq = unsafe {
            RTT_SEQ = RTT_SEQ.wrapping_add(1);
            RTT_SEQ
        };
        if ns::icmp_echo(v[i].ip, 64, RTT_IDENT, seq, 32) {
            v[i].pending = Some((seq, now_us()));
            v[i].sent += 1;
        }
        v[i].at_ms = now;
    }
}

// ---------------------------------------------------------------------------------------
// The snapshot
// ---------------------------------------------------------------------------------------

fn mac_s(m: [u8; 6]) -> String {
    format!("{:02X}-{:02X}-{:02X}-{:02X}-{:02X}-{:02X}", m[0], m[1], m[2], m[3], m[4], m[5])
}

fn prefix_len(m: [u8; 4]) -> u32 {
    u32::from_be_bytes(m).count_ones()
}

/// "1 Gbps" / "100 Mbps" out of the NIC's status line ("... link up 1000 Mb/s ...").
fn link_speed(line: &str) -> String {
    if let Some(p) = line.find("link up ") {
        let n: String = line[p + 8..].chars().take_while(|c| c.is_ascii_digit()).collect();
        if let Ok(mbps) = n.parse::<u32>() {
            return if mbps >= 1000 { format!("{} Gbps", mbps as f64 / 1000.0) } else { format!("{mbps} Mbps") };
        }
    }
    String::new()
}

/// Everything at once, in collector.ps1's line format.
pub fn snapshot() -> String {
    let mut out = String::new();
    // the NIC's queue first, so the tables are current
    ns::pump_once();
    let (ip, mask, gw) = (ns::self_ip(), ns::subnet_mask_pub(), ns::gateway_ip());    let (dns1, dns2) = ns::dns_servers();
    let (mac, line) = ns::nic_identity();
    let up = !line.contains("NO LINK") && !line.starts_with("nic: none") && !line.contains("not probed");
    let (rx, tx) = (crate::kstats::get_net_rx(), crate::kstats::get_net_tx());
    let mut dns = ip_s(dns1);
    if dns2 != [0; 4] && dns2 != dns1 {
        dns.push(' ');
        dns.push_str(&ip_s(dns2));
    }
    // the adapter ("e1000 (8086:100e)", "wifi (Intel AX201)"): MAC, link and addresses have their own fields
    let desc = clean(line.trim_start_matches("nic: ").split("  MAC ").next().unwrap_or(""));
    out.push_str(&format!(
        "if|net0|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}\n",
        desc,
        if up { "Up" } else { "Down" },
        mac_s(mac),
        link_speed(&line),
        rx,
        tx,
        ip_s(ip),
        prefix_len(mask),
        ip_s(gw),
        dns
    ));
    let (mut tcp_n, mut est_n, mut lis_n) = (0u32, 0u32, 0u32);
    let mut remote: Vec<[u8; 4]> = Vec::new();
    for (st, lport, rip, rport, pid, owner) in ns::socket_table() {
        let owner = clean(&owner);
        if st == "Listen" {
            lis_n += 1;
            out.push_str(&format!("lis|TCP|{}|{}|{}|{}\n", ip_s(ns::listen_bound_ip(lport)), lport, pid, owner));
            continue;
        }
        if rip[0] == 127 || rip == [0; 4] {
            continue;
        }
        tcp_n += 1;
        if st == "Established" {
            est_n += 1;
            if rip != ip && !remote.contains(&rip) {
                remote.push(rip);
            }
        }
        out.push_str(&format!("tcp|{}|{}|{}|{}|{}|{}|{}\n", ip_s(ip), lport, ip_s(rip), rport, st, pid, owner));
    }
    let udp = ns::udp_ports();
    for p in &udp {
        out.push_str(&format!("lis|UDP|0.0.0.0|{p}|0|kernel\n"));
    }
    rtt_round(&remote);
    for r in rtts().iter() {
        out.push_str(&format!("rtt|{}|{}|{}|{}|{}|{}\n", ip_s(r.ip), r.last, r.min, r.sent, r.ok, r.ttl));
    }
    for (nip, nmac) in ns::arp_table() {
        out.push_str(&format!("nb|{}|{}|Reachable|net0\n", ip_s(nip), mac_s(nmac)));
    }
    let c = |i: usize| COUNT[i].load(Relaxed);
    out.push_str(&format!(
        "proto|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}\n",
        c(TCP_IN),
        c(TCP_OUT),
        c(TCP_RTX),
        c(TCP_FAIL),
        c(TCP_RST),
        c(UDP_IN),
        c(UDP_OUT),
        c(UDP_NOPORT),
        c(UDP_ERR),
        c(ICMP_IN),
        c(ICMP_OUT)
    ));
    out.push_str(&format!("tot|{}|{}|{}|{}|{}|{}\n", rx, tx, tcp_n, udp.len(), lis_n, est_n));
    out.push_str(&format!("end|{}\n", timer::now_ms()));
    out
}

// ---------------------------------------------------------------------------------------
// DNS, asynchronously (the jobs' resolver: any record type, any server)
// ---------------------------------------------------------------------------------------

fn qtype_of(name: &str) -> u16 {
    match name {
        "A" => 1,
        "NS" => 2,
        "CNAME" => 5,
        "SOA" => 6,
        "PTR" => 12,
        "MX" => 15,
        "TXT" => 16,
        "AAAA" => 28,
        "SRV" => 33,
        "CAA" => 257,
        _ => 0,
    }
}

fn qtype_name(t: u16) -> String {
    match t {
        1 => "A".into(),
        2 => "NS".into(),
        5 => "CNAME".into(),
        6 => "SOA".into(),
        12 => "PTR".into(),
        15 => "MX".into(),
        16 => "TXT".into(),
        28 => "AAAA".into(),
        33 => "SRV".into(),
        257 => "CAA".into(),
        _ => format!("TYPE{t}"),
    }
}

struct Rr {
    ty: u16,
    owner: String,
    data: String,
    ttl: u32,
    section: &'static str,
}

/// A name at `off` (compression pointers followed, at most 16): (name, offset after it).
fn read_name(msg: &[u8], mut off: usize) -> Option<(String, usize)> {
    let mut name = String::new();
    let mut after = None;
    let mut hops = 0;
    loop {
        let l = *msg.get(off)? as usize;
        if l == 0 {
            off += 1;
            break;
        }
        if l & 0xC0 == 0xC0 {
            let p = ((l & 0x3F) << 8) | *msg.get(off + 1)? as usize;
            if after.is_none() {
                after = Some(off + 2);
            }
            hops += 1;
            if hops > 16 {
                return None;
            }
            off = p;
            continue;
        }
        let lab = msg.get(off + 1..off + 1 + l)?;
        if !name.is_empty() {
            name.push('.');
        }
        for &b in lab {
            name.push(if b.is_ascii_graphic() { b as char } else { '?' });
        }
        off += 1 + l;
        if name.len() > 300 {
            return None;
        }
    }
    Some((if name.is_empty() { ".".into() } else { name }, after.unwrap_or(off)))
}

fn rdata_text(msg: &[u8], ty: u16, at: usize, len: usize) -> String {
    let rd = match msg.get(at..at + len) {
        Some(r) => r,
        None => return String::new(),
    };
    let name_at = |o: usize| read_name(msg, at + o).map(|n| n.0).unwrap_or_default();
    match ty {
        1 if len == 4 => ip_s([rd[0], rd[1], rd[2], rd[3]]),
        28 if len == 16 => {
            let g: Vec<String> = (0..8).map(|i| format!("{:x}", u16::from_be_bytes([rd[2 * i], rd[2 * i + 1]]))).collect();
            g.join(":")
        },
        2 | 5 | 12 => name_at(0),
        15 if len > 2 => format!("{} {}", u16::from_be_bytes([rd[0], rd[1]]), name_at(2)),
        16 => {
            let mut s = String::new();
            let mut i = 0;
            while i < rd.len() {
                let l = rd[i] as usize;
                let part = &rd[(i + 1).min(rd.len())..(i + 1 + l).min(rd.len())];
                if !s.is_empty() {
                    s.push(' ');
                }
                s.push_str(&String::from_utf8_lossy(part));
                i += 1 + l;
            }
            s
        },
        6 => {
            let Some((mname, o1)) = read_name(msg, at) else { return String::new() };
            let Some((rname, o2)) = read_name(msg, o1) else { return mname };
            let serial = msg.get(o2..o2 + 4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]])).unwrap_or(0);
            format!("{mname} {rname} serial {serial}")
        },
        257 if len > 2 => {
            let tl = rd[1] as usize;
            let tag = String::from_utf8_lossy(&rd[2..(2 + tl).min(rd.len())]).into_owned();
            let val = String::from_utf8_lossy(&rd[(2 + tl).min(rd.len())..]).into_owned();
            format!("{tag} {val}")
        },
        33 if len > 6 => format!(
            "{} {} {} {}",
            u16::from_be_bytes([rd[0], rd[1]]),
            u16::from_be_bytes([rd[2], rd[3]]),
            u16::from_be_bytes([rd[4], rd[5]]),
            name_at(6)
        ),
        _ => format!("({len} bytes)"),
    }
}

/// (rcode, records) of a reply to query `id`.
fn dns_parse(msg: &[u8], id: u16) -> Option<(u8, Vec<Rr>)> {
    if msg.len() < 12 || u16::from_be_bytes([msg[0], msg[1]]) != id || msg[2] & 0x80 == 0 {
        return None;
    }
    let rcode = msg[3] & 0x0F;
    let qd = u16::from_be_bytes([msg[4], msg[5]]) as usize;
    let an = u16::from_be_bytes([msg[6], msg[7]]) as usize;
    let ns_n = u16::from_be_bytes([msg[8], msg[9]]) as usize;
    let mut off = 12;
    for _ in 0..qd {
        let (_, o) = read_name(msg, off)?;
        off = o + 4;
    }
    let mut recs = Vec::new();
    for k in 0..(an + ns_n).min(64) {
        let Some((owner, o)) = read_name(msg, off) else { break };
        let Some(h) = msg.get(o..o + 10) else { break };
        let ty = u16::from_be_bytes([h[0], h[1]]);
        let ttl = u32::from_be_bytes([h[4], h[5], h[6], h[7]]);
        let len = u16::from_be_bytes([h[8], h[9]]) as usize;
        let at = o + 10;
        if at + len > msg.len() {
            break;
        }
        recs.push(Rr { ty, owner, data: rdata_text(msg, ty, at, len), ttl, section: if k < an { "Answer" } else { "Authority" } });
        off = at + len;
    }
    Some((rcode, recs))
}

enum DnsPoll {
    Pending,
    Done(u8, Vec<Rr>),
    Timeout,
}

struct DnsQ {
    server: [u8; 4],
    port: u16,
    id: u16,
    sent_us: u64,
    timeout_us: u64,
}

static mut DNS_PORT: u16 = 0;
static mut DNS_ID: u16 = 0x2b17;

impl DnsQ {
    fn start(server: [u8; 4], name: &str, qtype: u16, timeout_ms: u64) -> Option<DnsQ> {
        let (port, id) = unsafe {
            DNS_PORT = if DNS_PORT < 52000 || DNS_PORT >= 52999 { 52000 } else { DNS_PORT + 1 };
            let mut r = [0u8; 2];
            let id = if crate::crypto::random_bytes(&mut r) { u16::from_be_bytes(r) } else {
                DNS_ID = DNS_ID.wrapping_mul(25173).wrapping_add(13849);
                DNS_ID
            };
            (DNS_PORT, id)
        };
        let mut q = Vec::with_capacity(32 + name.len());
        q.extend_from_slice(&id.to_be_bytes());
        q.extend_from_slice(&[0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0]);
        for label in name.trim_end_matches('.').split('.') {
            if label.is_empty() || label.len() > 63 {
                return None;
            }
            q.push(label.len() as u8);
            q.extend_from_slice(label.as_bytes());
        }
        q.push(0);
        q.extend_from_slice(&qtype.to_be_bytes());
        q.extend_from_slice(&[0, 1]);
        ns::udp_expect(port);
        if !ns::udp_send_routed(server, 53, port, &q) {
            return None;
        }
        Some(DnsQ { server, port, id, sent_us: now_us(), timeout_us: timeout_ms * 1000 })
    }

    fn poll(&mut self) -> DnsPoll {
        let mut buf = [0u8; 600];
        for _ in 0..8 {
            match ns::udp_poll_from(self.port, &mut buf) {
                Some((from, n)) => {
                    if from == self.server {
                        if let Some((rc, recs)) = dns_parse(&buf[..n], self.id) {
                            return DnsPoll::Done(rc, recs);
                        }
                    }
                },
                None => break,
            }
        }
        if now_us().saturating_sub(self.sent_us) > self.timeout_us {
            return DnsPoll::Timeout;
        }
        DnsPoll::Pending
    }

    fn ms(&self) -> f64 {
        libm::round((now_us().saturating_sub(self.sent_us)) as f64 / 100.0) / 10.0
    }
}

fn reverse_name(ip: [u8; 4]) -> String {
    format!("{}.{}.{}.{}.in-addr.arpa", ip[3], ip[2], ip[1], ip[0])
}

/// The first A record of a reply, following its CNAME chain within the message.
fn first_a(recs: &[Rr]) -> Option<[u8; 4]> {
    recs.iter().filter(|r| r.ty == 1 && r.section == "Answer").find_map(|r| parse_ip(&r.data))
}

// ---------------------------------------------------------------------------------------
// Jobs
// ---------------------------------------------------------------------------------------

pub const MAX_JOBS: usize = 8;
const TEXT_MAX: usize = 512 * 1024;
const WHOIS_MAX: usize = 400 * 1024;

/// Resolving a target name to an address (an IPv4 literal skips it).
enum Resolve {
    Ready([u8; 4]),
    Asking(DnsQ, u8),
    Failed,
}

fn resolve_begin(target: &str) -> Resolve {
    if let Some(ip) = parse_ip(target) {
        return Resolve::Ready(ip);
    }
    match DnsQ::start(ns::dns_servers().0, target, 1, 2000) {
        Some(q) => Resolve::Asking(q, 0),
        None => Resolve::Failed,
    }
}

/// Advance a resolution: Some(Ok(ip)) / Some(Err(())) when settled, None while waiting.
fn resolve_step(r: &mut Resolve, target: &str) -> Option<Result<[u8; 4], ()>> {
    match r {
        Resolve::Ready(ip) => Some(Ok(*ip)),
        Resolve::Failed => Some(Err(())),
        Resolve::Asking(q, tries) => match q.poll() {
            DnsPoll::Pending => None,
            DnsPoll::Done(_, recs) => match first_a(&recs) {
                Some(ip) => {
                    *r = Resolve::Ready(ip);
                    Some(Ok(ip))
                },
                None => {
                    *r = Resolve::Failed;
                    Some(Err(()))
                },
            },
            DnsPoll::Timeout => {
                // once more, through the second server
                if *tries == 0 {
                    if let Some(q2) = DnsQ::start(ns::dns_servers().1, target, 1, 2000) {
                        *r = Resolve::Asking(q2, 1);
                        return None;
                    }
                }
                *r = Resolve::Failed;
                Some(Err(()))
            },
        },
    }
}

enum Work {
    Ping {
        res: Resolve,
        dst: [u8; 4],
        seq: u16,
        next_us: u64,
        /// probes in flight: (seq, sent at)
        out: VecDeque<(u16, u64)>,
    },
    Trace {
        res: Resolve,
        dst: [u8; 4],
        ttl: u8,
        probe: u8,
        sent_us: u64,
        rtts: [f64; 3],
        addr: [u8; 4],
        reached: bool,
        naming: Option<DnsQ>,
    },
    Dns {
        name: String,
        server: [u8; 4],
        types: Vec<u16>,
        at: usize,
        q: Option<DnsQ>,
        count: usize,
    },
    Whois {
        query: String,
        is_ip: bool,
        /// servers still to ask (the first is current)
        server: String,
        stage: u8,
        res: Resolve,
        handle: Option<usize>,
        started_us: u64,
        last_rx_us: u64,
        answer: Vec<u8>,
        text: String,
        asked: Vec<String>,
        sent: bool,
    },
}

struct Job {
    id: u32,
    owner: String,
    kind: &'static str,
    target: String,
    text: String,
    done: bool,
    ident: u16,
    work: Work,
}

static mut JOBS: Vec<Job> = Vec::new();
static mut NEXT_JOB: u32 = 1;

fn jobs() -> &'static mut Vec<Job> {
    unsafe { &mut *(&raw mut JOBS) }
}

fn job_free(j: &mut Job) {
    if let Work::Whois { handle: Some(h), .. } = &mut j.work {
        ns::tcp_free_h(*h);
    }
    if let Work::Whois { handle, .. } = &mut j.work {
        *handle = None;
    }
}

/// Start a job for app `owner`: "ping" / "trace" (target), "dns" (target, server or ""),
/// "whois" (query). Its id (> 0), or Err(reason).
pub fn job_start(owner: &str, kind: &str, target: &str, server: &str) -> Result<u32, &'static str> {
    if !allowed() {
        return Err("sign in first");
    }
    let target = target.trim();
    if !valid_target(target) {
        return Err("not a host name or IPv4 address");
    }
    let server_ip = if server.trim().is_empty() {
        ns::dns_servers().0
    } else {
        parse_ip(server.trim()).ok_or("the DNS server must be an IPv4 address")?
    };
    // the app's earlier job of this kind ends; finished jobs nobody reads any more go
    {
        let v = jobs();
        let mut i = 0;
        while i < v.len() {
            if v[i].owner == owner && v[i].kind == kind {
                let mut j = v.remove(i);
                job_free(&mut j);
            } else {
                i += 1;
            }
        }
        if v.len() >= MAX_JOBS {
            return Err("too many network jobs running");
        }
    }
    let id = unsafe {
        let id = NEXT_JOB;
        NEXT_JOB = NEXT_JOB.wrapping_add(1).max(1);
        id
    };
    let ident = 0x5000 + (id % 0x1000) as u16;
    let (kind, work, text): (&'static str, Work, String) = match kind {
        "ping" => {
            let res = resolve_begin(target);
            ("ping", Work::Ping { res, dst: [0; 4], seq: 0, next_us: 0, out: VecDeque::new() }, String::new())
        },
        "trace" => {
            let res = resolve_begin(target);
            ("trace", Work::Trace { res, dst: [0; 4], ttl: 0, probe: 0, sent_us: 0, rtts: [-1.0; 3], addr: [0; 4], reached: false, naming: None }, String::new())
        },
        "dns" => {
            let (name, types) = match parse_ip(target) {
                Some(ip) => (reverse_name(ip), alloc::vec![12u16]),
                None => (String::from(target), ["A", "AAAA", "CNAME", "MX", "NS", "TXT", "SOA", "CAA"].iter().map(|t| qtype_of(t)).collect()),
            };
            let text = format!("q|{}|{}\n", target, ip_s(server_ip));
            ("dns", Work::Dns { name, server: server_ip, types, at: 0, q: None, count: 0 }, text)
        },
        "whois" => {
            let is_ip = parse_ip(target).is_some();
            let res = resolve_begin("whois.iana.org");
            (
                "whois",
                Work::Whois {
                    query: String::from(target),
                    is_ip,
                    server: String::from("whois.iana.org"),
                    stage: 0,
                    res,
                    handle: None,
                    started_us: now_us(),
                    last_rx_us: now_us(),
                    answer: Vec::new(),
                    text: String::new(),
                    asked: alloc::vec![String::from("whois.iana.org")],
                    sent: false,
                },
                String::from("srv|whois.iana.org\n"),
            )
        },
        _ => return Err("unknown job"),
    };
    jobs().push(Job { id, owner: String::from(owner), kind, target: String::from(target), text, done: false, ident, work });
    Ok(id)
}

/// The job's output so far (advancing it first), with whether it has finished; None for a
/// job that is not `owner`'s (or gone).
pub fn job_poll(owner: &str, id: u32) -> Option<(String, bool)> {
    let v = jobs();
    let j = v.iter_mut().find(|j| j.id == id && j.owner == owner)?;
    if !allowed() {
        return Some((j.text.clone(), j.done));
    }
    if !j.done {
        ns::pump_once();
        step(j);
        if j.text.len() > TEXT_MAX {
            j.text.push_str("err|stopped: the job's output reached its size limit\n");
            j.done = true;
            job_free(j);
        }
    }
    Some((j.text.clone(), j.done))
}

pub fn job_stop(owner: &str, id: u32) -> bool {
    let v = jobs();
    match v.iter().position(|j| j.id == id && j.owner == owner) {
        Some(i) => {
            let mut j = v.remove(i);
            job_free(&mut j);
            true
        },
        None => false,
    }
}

fn step(j: &mut Job) {
    if matches!(j.work, Work::Whois { .. }) {
        let (a, d) = whois_step(j);
        j.text.push_str(&a);
        if d {
            j.done = true;
            job_free(j);
        }
        return;
    }
    let ident = j.ident;
    let target = j.target.clone();
    let mut done = false;
    let mut add = String::new();
    match &mut j.work {
        Work::Ping { res, dst, seq, next_us, out } => {
            if *dst == [0; 4] {
                match resolve_step(res, &target) {
                    None => return,
                    Some(Err(())) => {
                        add.push_str(&format!("err|cannot resolve {target}\n"));
                        done = true;
                    },
                    Some(Ok(ip)) => {
                        *dst = ip;
                        *next_us = now_us();
                        add.push_str(&format!("dst|{}|{}\n", target, ip_s(ip)));
                    },
                }
            }
            if !done {
                let evs = take_events(ident);
                let t = now_us();
                // settle the probes in order: answered, or lost after a second
                while let Some(&(s, at)) = out.front() {
                    if let Some(e) = evs.iter().find(|e| e.seq == s && e.ty == 0) {
                        let ms = libm::round((e.at_us.saturating_sub(at)) as f64 / 100.0) / 10.0;
                        add.push_str(&format!("p|{}|Success|{}|{}|32|{}\n", s, ms, e.ttl, unix_ms()));
                    } else if let Some(e) = evs.iter().find(|e| e.seq == s) {
                        let what = if e.ty == 11 { "TtlExpired" } else { "DestinationUnreachable" };
                        add.push_str(&format!("p|{s}|{what}|-1|0|0|{}\n", unix_ms()));
                    } else if t.saturating_sub(at) > 1_000_000 {
                        add.push_str(&format!("p|{s}|TimedOut|-1|0|0|{}\n", unix_ms()));
                    } else {
                        // not yet: put its answer back for the next poll
                        for e in evs.iter().filter(|e| out.iter().any(|o| o.0 == e.seq)) {
                            icmp_events().push(*e);
                        }
                        break;
                    }
                    out.pop_front();
                }
                if t >= *next_us && out.len() < 4 {
                    *seq = seq.wrapping_add(1);
                    if ns::icmp_echo(*dst, 128, ident, *seq, 32) {
                        out.push_back((*seq, now_us()));
                    } else {
                        add.push_str(&format!("p|{}|Error|-1|0|0|{}\n", *seq, unix_ms()));
                    }
                    *next_us = if t > *next_us + 1_000_000 { t + 500_000 } else { *next_us + 500_000 };
                }
            }
        },
        Work::Trace { res, dst, ttl, probe, sent_us, rtts, addr, reached, naming } => {
            if *dst == [0; 4] {
                match resolve_step(res, &target) {
                    None => return,
                    Some(Err(())) => {
                        add.push_str(&format!("err|cannot resolve {target}\n"));
                        done = true;
                    },
                    Some(Ok(ip)) => {
                        *dst = ip;
                        *ttl = 1;
                        *probe = 0;
                        *sent_us = 0;
                        add.push_str(&format!("dst|{}|{}\n", target, ip_s(ip)));
                    },
                }
            }
            if !done {
                if let Some(q) = naming {
                    // the hop's name (reverse DNS, 1.2 s at most)
                    let name = match q.poll() {
                        DnsPoll::Pending => None,
                        DnsPoll::Done(_, recs) => Some(recs.iter().find(|r| r.ty == 12).map(|r| r.data.clone()).unwrap_or_default()),
                        DnsPoll::Timeout => Some(String::new()),
                    };
                    if let Some(name) = name {
                        *naming = None;
                        add.push_str(&hop_line(*ttl, *addr, rtts, &name));
                        done = next_hop(ttl, probe, sent_us, rtts, addr, *reached, &mut add);
                    }
                } else {
                    let t = now_us();
                    let pseq = ((*ttl as u16) << 2) | *probe as u16;
                    if *sent_us == 0 {
                        ns::icmp_echo(*dst, *ttl, ident, pseq, 32);
                        *sent_us = now_us();
                    } else {
                        let evs = take_events(ident);
                        let settled = match evs.iter().find(|e| e.seq == pseq) {
                            Some(e) => {
                                rtts[*probe as usize] = libm::round((e.at_us.saturating_sub(*sent_us)) as f64 / 100.0) / 10.0;
                                *addr = e.from;
                                if e.ty == 0 || (e.ty == 3 && e.from == *dst) {
                                    *reached = true;
                                }
                                true
                            },
                            None => t.saturating_sub(*sent_us) > 1_500_000,
                        };
                        if settled && *probe < 2 {
                            *probe += 1;
                            *sent_us = 0;
                        } else if settled {
                            // the hop's three probes are in: name it (reverse DNS), or move on
                            if *addr != [0; 4] {
                                *naming = DnsQ::start(ns::dns_servers().0, &reverse_name(*addr), 12, 1200);
                            }
                            if naming.is_none() {
                                add.push_str(&hop_line(*ttl, *addr, rtts, ""));
                                done = next_hop(ttl, probe, sent_us, rtts, addr, *reached, &mut add);
                            }
                        }
                    }
                }
            }
        },
        Work::Dns { name, server, types, at, q, count } => {
            if q.is_none() {
                if *at >= types.len() {
                    add.push_str(&format!("done|{count}\n"));
                    done = true;
                } else {
                    *q = DnsQ::start(*server, name, types[*at], 2500);
                    if q.is_none() {
                        add.push_str(&format!("time|{}|0|error\n", qtype_name(types[*at])));
                        *at += 1;
                    }
                }
            } else if let Some(qq) = q {
                let ty = types[*at];
                let ms = qq.ms();
                match qq.poll() {
                    DnsPoll::Pending => {},
                    DnsPoll::Timeout => {
                        add.push_str(&format!("time|{}|{}|timeout\n", qtype_name(ty), ms));
                        *q = None;
                        *at += 1;
                    },
                    DnsPoll::Done(rc, recs) => {
                        let mut n = 0;
                        for r in &recs {
                            // what was asked, and the CNAME chain that led there
                            if r.ty != ty && r.ty != 5 {
                                continue;
                            }
                            add.push_str(&format!("rec|{}|{}|{}|{}|{}\n", qtype_name(r.ty), clean(&r.owner), clean(&r.data), r.ttl, r.section));
                            n += 1;
                        }
                        *count += n;
                        let status = if rc == 3 || n == 0 { "none" } else if rc != 0 { "error" } else { "ok" };
                        add.push_str(&format!("time|{}|{}|{}\n", qtype_name(ty), ms, status));
                        *q = None;
                        *at += 1;
                    },
                }
            }
        },
        Work::Whois { .. } => {},
    }
    j.text.push_str(&add);
    if done {
        j.done = true;
        job_free(j);
    }
}

/// After a hop: the trace is over (target reached, or 30 hops), or the next TTL starts.
fn next_hop(ttl: &mut u8, probe: &mut u8, sent_us: &mut u64, rtts: &mut [f64; 3], addr: &mut [u8; 4], reached: bool, add: &mut String) -> bool {
    if reached || *ttl >= 30 {
        add.push_str(&format!("done|{}|{}\n", *ttl, reached as u8));
        return true;
    }
    *ttl += 1;
    *probe = 0;
    *sent_us = 0;
    *rtts = [-1.0; 3];
    *addr = [0; 4];
    false
}

fn hop_line(ttl: u8, addr: [u8; 4], r: &[f64; 3], name: &str) -> String {
    let a = if addr == [0; 4] { String::new() } else { ip_s(addr) };
    format!("hop|{}|{}|{}|{}|{}|{}\n", ttl, a, r[0], r[1], r[2], clean(name))
}

/// "refer:" / "whois:" / "Registrar WHOIS Server:" out of an answer.
fn field_of(text: &str, key: &str) -> String {
    let k = format!("{}:", key.to_ascii_lowercase());
    for ln in text.lines() {
        let t = ln.trim();
        if t.len() > k.len() && t[..k.len()].eq_ignore_ascii_case(&k) {
            return String::from(t[k.len()..].trim());
        }
    }
    String::new()
}

/// A WHOIS server name from an answer: a plain host name, no scheme or path.
fn server_name(s: &str) -> String {
    let s = s.trim_start_matches("https://").trim_start_matches("http://");
    let s = s.split('/').next().unwrap_or("");
    if valid_target(s) {
        String::from(s)
    } else {
        String::new()
    }
}

/// The WHOIS conversation: IANA, then the registry it refers to, then (a domain at a thin
/// registry) the registrar's server -- each a query line on port 43 and the answer read to
/// the end (8 s quiet, or 400 KB, at most).
fn whois_step(j: &mut Job) -> (String, bool) {
    let mut add = String::new();
    let Work::Whois { query, is_ip, server, stage, res, handle, started_us, last_rx_us, answer, text, asked, sent } = &mut j.work else {
        return (add, true);
    };
    let t = now_us();
    if handle.is_none() {
        match resolve_step(res, server) {
            None => return (add, false),
            Some(Err(())) => {
                if *stage == 0 {
                    add.push_str(&format!("err|cannot resolve {server}\n"));
                    return (add, true);
                }
                return (finish_whois(text), true);
            },
            Some(Ok(ip)) => {
                *handle = ns::tcp_connect_begin_h(ip, 43);
                *started_us = t;
                *last_rx_us = t;
                *sent = false;
                answer.clear();
                if handle.is_none() {
                    if *stage == 0 {
                        add.push_str("err|no socket free for WHOIS\n");
                        return (add, true);
                    }
                    return (finish_whois(text), true);
                }
            },
        }
    }
    let h = handle.unwrap();
    if !*sent {
        if ns::tcp_established_h(h) {
            let mut q = query.clone();
            if server.as_str() == "whois.arin.net" {
                q = format!("n + {query}");
            } else if server.as_str() == "whois.denic.de" {
                q = format!("-T dn {query}");
            } else if server.as_str() == "whois.jprs.jp" {
                q = format!("{query}/e");
            }
            q.push_str("\r\n");
            ns::tcp_write_h(h, q.as_bytes());
            *sent = true;
            *last_rx_us = t;
        } else if ns::tcp_closed_h(h) || t.saturating_sub(*started_us) > 6_000_000 {
            ns::tcp_free_h(h);
            *handle = None;
            if *stage == 0 {
                add.push_str("err|whois.iana.org did not answer (port 43 blocked?)\n");
                return (add, true);
            }
            return (finish_whois(text), true);
        }
        return (add, false);
    }
    // read what has come
    let mut buf = [0u8; 4096];
    loop {
        let n = ns::tcp_read_h(h, &mut buf, 0);
        if n == 0 {
            break;
        }
        answer.extend_from_slice(&buf[..n]);
        *last_rx_us = now_us();
        if answer.len() > WHOIS_MAX {
            break;
        }
    }
    let over = ns::tcp_closed_h(h) || answer.len() > WHOIS_MAX || t.saturating_sub(*last_rx_us) > 8_000_000;
    if !over {
        return (add, false);
    }
    ns::tcp_free_h(h);
    *handle = None;
    let ans = String::from_utf8_lossy(answer).into_owned();
    answer.clear();
    if *stage == 0 {
        *text = ans.clone();
        let mut r = field_of(&ans, "refer");
        if r.is_empty() {
            r = field_of(&ans, "whois");
        }
        let r = server_name(&r);
        if r.is_empty() || asked.contains(&r) {
            return (finish_whois(text), true);
        }
        add.push_str(&format!("srv|{r}\n"));
        asked.push(r.clone());
        *server = r;
        *stage = 1;
        *res = resolve_begin(server);
        return (add, false);
    }
    if *stage == 1 {
        if !ans.is_empty() {
            *text = ans.clone();
        }
        // a thin registry (.com / .net) points at the registrar's own server
        if !*is_ip {
            let reg = server_name(&field_of(text, "Registrar WHOIS Server"));
            if !reg.is_empty() && !asked.contains(&reg) {
                add.push_str(&format!("srv|{reg}\n"));
                asked.push(reg.clone());
                *server = reg;
                *stage = 2;
                *res = resolve_begin(server);
                return (add, false);
            }
        }
        return (finish_whois(text), true);
    }
    if ans.len() > 40 {
        text.push('\n');
        text.push_str(&ans);
    }
    (finish_whois(text), true)
}

fn finish_whois(text: &str) -> String {
    let mut out = String::new();
    for ln in text.lines() {
        let ln = ln.trim_end();
        let ln: String = ln.chars().take(300).collect();
        out.push_str("txt|");
        out.push_str(&clean_keep_space(&ln));
        out.push('\n');
    }
    out.push_str(&format!("done|{}\n", text.len()));
    out
}

/// [`clean`] without the trim (WHOIS answers indent).
fn clean_keep_space(s: &str) -> String {
    s.chars().map(|c| if c == '|' { '/' } else if c.is_control() { ' ' } else { c }).collect()
}

// ---------------------------------------------------------------------------------------
// Packet capture
// ---------------------------------------------------------------------------------------

static CAP_ON: AtomicBool = AtomicBool::new(false);
static CAP_BUSY: AtomicBool = AtomicBool::new(false);

struct Capture {
    owner: String,
    t0_ms: u64,
    seq: u64,
    total: u64,
    bytes: u64,
    dropped: u64,
    ring: VecDeque<String>,
    me: [u8; 4],
}

static mut CAP: Option<Capture> = None;
const CAP_RING: usize = 240;

fn cap() -> &'static mut Option<Capture> {
    unsafe { &mut *(&raw mut CAP) }
}

/// Start capturing for `owner`. The caller checked it is the app with the screen.
pub fn capture_start(owner: &str) -> Result<(), &'static str> {
    if !allowed() {
        return Err("sign in first");
    }
    if let Some(c) = cap() {
        if CAP_ON.load(Relaxed) && c.owner != owner {
            return Err("another app is capturing");
        }
    }
    while CAP_BUSY.swap(true, Relaxed) {}
    *cap() = Some(Capture { owner: String::from(owner), t0_ms: timer::now_ms(), seq: 0, total: 0, bytes: 0, dropped: 0, ring: VecDeque::new(), me: ns::self_ip() });
    CAP_BUSY.store(false, Relaxed);
    CAP_ON.store(true, Relaxed);
    crate::console_write(format!("netmon: packet capture ON for {owner}\n").as_bytes());
    Ok(())
}

pub fn capture_stop(owner: &str) {
    if let Some(c) = cap() {
        if c.owner == owner && CAP_ON.swap(false, Relaxed) {
            crate::console_write(format!("netmon: packet capture off ({owner})\n").as_bytes());
        }
    }
}

/// capture.ps1's pkt.txt: `cap|state|ip|total|bytes|dropped`, then the newest packets.
pub fn capture_text(owner: &str) -> String {
    if CAP_ON.load(Relaxed) && !allowed() {
        if let Some(c) = cap() {
            let o = c.owner.clone();
            capture_stop(&o);
        }
    }
    let Some(c) = cap() else { return String::from("cap|stopped||0|0|0\n") };
    if c.owner != owner {
        return String::from("cap|stopped||0|0|0\n");
    }
    while CAP_BUSY.swap(true, Relaxed) {}
    let mut out = format!(
        "cap|{}|{}|{}|{}|{}\n",
        if CAP_ON.load(Relaxed) { "running" } else { "stopped" },
        ip_s(c.me),
        c.total,
        c.bytes,
        c.dropped
    );
    for l in c.ring.iter() {
        out.push_str(l);
        out.push('\n');
    }
    CAP_BUSY.store(false, Relaxed);
    out
}

fn capture_frame(ip: &[u8], out: bool) {
    if CAP_BUSY.swap(true, Relaxed) {
        // the reader holds the ring: count it, skip it
        if let Some(c) = cap() {
            c.dropped += 1;
        }
        return;
    }
    if let Some(c) = cap() {
        let n = (u16::from_be_bytes([ip[2], ip[3]]) as usize).min(ip.len());
        c.total += 1;
        c.bytes += n as u64;
        let ihl = ((ip[0] & 0x0F) as usize) * 4;
        let ttl = ip[8];
        let pr = ip[9];
        let src = [ip[12], ip[13], ip[14], ip[15]];
        let dst = [ip[16], ip[17], ip[18], ip[19]];
        let o = ihl;
        let (mut proto, mut sport, mut dport, mut flags, mut info) = (format!("IP{pr}"), String::new(), String::new(), String::new(), String::new());
        if pr == 6 && n >= o + 20 {
            proto = "TCP".into();
            let sp = u16::from_be_bytes([ip[o], ip[o + 1]]);
            let dp = u16::from_be_bytes([ip[o + 2], ip[o + 3]]);
            sport = format!("{sp}");
            dport = format!("{dp}");
            let sq = u32::from_be_bytes([ip[o + 4], ip[o + 5], ip[o + 6], ip[o + 7]]);
            let ak = u32::from_be_bytes([ip[o + 8], ip[o + 9], ip[o + 10], ip[o + 11]]);
            let doff = ((ip[o + 12] >> 4) as usize) * 4;
            let f = ip[o + 13];
            for (bit, ch) in [(2u8, 'S'), (16, 'A'), (8, 'P'), (1, 'F'), (4, 'R'), (32, 'U')] {
                if f & bit != 0 {
                    flags.push(ch);
                }
            }
            let win = u16::from_be_bytes([ip[o + 14], ip[o + 15]]);
            let pay = n.saturating_sub(ihl + doff);
            info = format!("seq {sq} ack {ak} win {win} data {pay}");
        } else if pr == 17 && n >= o + 8 {
            proto = "UDP".into();
            let sp = u16::from_be_bytes([ip[o], ip[o + 1]]);
            let dp = u16::from_be_bytes([ip[o + 2], ip[o + 3]]);
            sport = format!("{sp}");
            dport = format!("{dp}");
            let ul = u16::from_be_bytes([ip[o + 4], ip[o + 5]]) as usize;
            info = format!("data {}", ul.saturating_sub(8));
            let either = |p: u16| sp == p || dp == p;
            if either(53) {
                proto = "DNS".into();
            } else if either(443) {
                proto = "QUIC".into();
            } else if either(123) {
                proto = "NTP".into();
            } else if either(67) || either(68) {
                proto = "DHCP".into();
            } else if either(5353) {
                proto = "MDNS".into();
            } else if either(1900) {
                proto = "SSDP".into();
            }
        } else if pr == 1 && n >= o + 4 {
            proto = "ICMP".into();
            let (it, ic) = (ip[o], ip[o + 1]);
            info = match it {
                0 => "echo reply".into(),
                8 => "echo request".into(),
                11 => "ttl exceeded".into(),
                3 => format!("unreachable code {ic}"),
                _ => format!("type {it} code {ic}"),
            };
        } else if pr == 2 {
            proto = "IGMP".into();
        }
        let ms = timer::now_ms().saturating_sub(c.t0_ms);
        c.seq += 1;
        let mut hex = String::with_capacity(128);
        for b in &ip[..n.min(64)] {
            hex.push_str(&format!("{:02X}", b));
        }
        let line = format!(
            "pk|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}",
            c.seq,
            ms,
            if out { "out" } else { "in" },
            proto,
            ip_s(src),
            sport,
            ip_s(dst),
            dport,
            n,
            ttl,
            flags,
            info,
            hex
        );
        c.ring.push_back(line);
        while c.ring.len() > CAP_RING {
            c.ring.pop_front();
            c.dropped += 1;
        }
    }
    CAP_BUSY.store(false, Relaxed);
}

// ---------------------------------------------------------------------------------------
// An app ended: its jobs and capture with it
// ---------------------------------------------------------------------------------------

pub fn app_ended(name: &str) {
    let v = jobs();
    let mut i = 0;
    while i < v.len() {
        if v[i].owner == name {
            let mut j = v.remove(i);
            job_free(&mut j);
        } else {
            i += 1;
        }
    }
    capture_stop(name);
}
