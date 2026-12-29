use crate::packet;
use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

pub const FIRST_PORT: u16 = 22000;
pub const LAST_PORT: u16 = 31999;
const MAX_LINKS: usize = 8192;
const MAX_PEERS: usize = 1024;
const MAX_PARTS: usize = 1024;
const UDP_KEEP: Duration = Duration::from_secs(5 * 60);
const TCP_KEEP: Duration = Duration::from_secs(2 * 60 * 60);
const SHORT_KEEP: Duration = Duration::from_secs(2 * 60);
const PART_KEEP: Duration = Duration::from_secs(30);

const ICMP: u8 = 1;
const TCP: u8 = 6;
const UDP: u8 = 17;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Head {
    ihl: usize,
    total: usize,
    proto: u8,
    id: u16,
    offset: u16,
    more: bool,
    whole: bool,
    src: Ipv4Addr,
    dst: Ipv4Addr,
}

fn be16(p: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([p[at], p[at + 1]])
}

fn put16(p: &mut [u8], at: usize, v: u16) {
    p[at..at + 2].copy_from_slice(&v.to_be_bytes());
}

fn v4(p: &[u8], at: usize) -> Ipv4Addr {
    Ipv4Addr::new(p[at], p[at + 1], p[at + 2], p[at + 3])
}

fn head(raw: &[u8]) -> Option<Head> {
    if raw.len() < 20 || raw[0] >> 4 != 4 {
        return None;
    }
    let ihl = (raw[0] & 0x0F) as usize * 4;
    let total = be16(raw, 2) as usize;
    if ihl < 20 || total < ihl || total > raw.len() {
        return None;
    }
    let frag = be16(raw, 6);
    let (offset, more) = (frag & 0x1FFF, frag & 0x2000 != 0);
    let need = match raw[9] {
        TCP => 20,
        UDP | ICMP => 8,
        _ => return None,
    };
    if offset == 0 && total < ihl + need {
        return None;
    }
    Some(Head { ihl, total, proto: raw[9], id: be16(raw, 4), offset, more, whole: offset == 0 && !more, src: v4(raw, 12), dst: v4(raw, 16) })
}

fn sum_at(h: &Head) -> usize {
    h.ihl + if h.proto == UDP { 6 } else if h.proto == TCP { 16 } else { 2 }
}

fn adjust(sum: u16, old: &[u8], new: &[u8]) -> u16 {
    let mut acc = !sum as u32;
    for c in old.chunks(2) {
        acc += !be16(c, 0) as u32;
    }
    for c in new.chunks(2) {
        acc += be16(c, 0) as u32;
    }
    while acc >> 16 != 0 {
        acc = (acc & 0xFFFF) + (acc >> 16);
    }
    !(acc as u16)
}

fn rewrite(p: &mut [u8], h: &Head, addr_at: usize, addr: Ipv4Addr, port: Option<(usize, u16)>) {
    let old: [u8; 4] = p[addr_at..addr_at + 4].try_into().unwrap();
    p[addr_at..addr_at + 4].copy_from_slice(&addr.octets());
    let at = sum_at(h);
    if h.offset == 0 && !h.whole {
        let blank = h.proto == UDP && be16(p, at) == 0;
        let mut sum = be16(p, at);
        if h.proto != ICMP {
            sum = adjust(sum, &old, &addr.octets());
        }
        if let Some((pos, port)) = port {
            sum = adjust(sum, &p[pos..pos + 2], &port.to_be_bytes());
        }
        if !blank {
            put16(p, at, if sum == 0 && h.proto == UDP { 0xFFFF } else { sum });
        }
    }
    if let Some((pos, port)) = port {
        put16(p, pos, port);
    }
    if h.whole { packet::fix_any(p) } else { packet::fix_ip(p) }
}

fn clamp_mss(p: &mut [u8], h: &Head, mtu: usize) {
    if h.proto != TCP || h.offset != 0 || p[h.ihl + 13] & 0x02 == 0 {
        return;
    }
    let end = (h.ihl + (p[h.ihl + 12] >> 4) as usize * 4).min(h.total);
    let limit = mtu.saturating_sub(40).min(u16::MAX as usize) as u16;
    let mut at = h.ihl + 20;
    while at + 1 < end {
        match p[at] {
            0 => return,
            1 => at += 1,
            2 if p[at + 1] == 4 && at + 4 <= end => {
                if be16(p, at + 2) > limit {
                    put16(p, at + 2, limit);
                }
                return;
            }
            _ => at += (p[at + 1] as usize).max(2),
        }
    }
}

fn fragments(p: &[u8], mtu: usize) -> Vec<Vec<u8>> {
    let ihl = (p[0] & 0x0F) as usize * 4;
    let first = be16(p, 6);
    let (offset, more) = ((first & 0x1FFF) as usize, first & 0x2000 != 0);
    let room = (mtu.max(ihl + 8) - ihl) / 8 * 8;
    let body = &p[ihl..];
    let count = body.len().div_ceil(room);
    body.chunks(room)
        .enumerate()
        .map(|(i, part)| {
            let mut out = p[..ihl].to_vec();
            out.extend_from_slice(part);
            let len = out.len() as u16;
            put16(&mut out, 2, len);
            let flag = if more || i + 1 < count { 0x2000 } else { 0 };
            put16(&mut out, 6, flag | (offset + i * room / 8) as u16);
            packet::fix_ip(&mut out);
            out
        })
        .collect()
}

fn too_big(raw: &[u8], h: &Head, from: Ipv4Addr, mtu: usize) -> Vec<u8> {
    let quote = &raw[..h.total.min(h.ihl + 8)];
    let mut p = vec![0u8; 28];
    p[0] = 0x45;
    p[8] = 64;
    p[9] = ICMP;
    p[12..16].copy_from_slice(&from.octets());
    p[16..20].copy_from_slice(&h.src.octets());
    p[20] = 3;
    p[21] = 4;
    put16(&mut p, 26, mtu as u16);
    p.extend_from_slice(quote);
    let len = p.len() as u16;
    put16(&mut p, 2, len);
    packet::fix_any(&mut p);
    p
}

struct Link {
    device: Ipv4Addr,
    port: u16,
    seen: Instant,
    keep: Duration,
    peers: HashMap<Ipv4Addr, Instant>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Out {
    Send(Vec<Vec<u8>>),
    Reply(Vec<u8>),
    Drop,
}

pub struct Nat {
    outside: Ipv4Addr,
    home: Ipv4Addr,
    mtu: usize,
    next: u16,
    links: HashMap<(u8, u16), Link>,
    ports: HashMap<(u8, Ipv4Addr, u16), u16>,
    sent_parts: HashMap<(Ipv4Addr, Ipv4Addr, u8, u16), Instant>,
    got_parts: HashMap<(Ipv4Addr, u8, u16), (Ipv4Addr, Instant)>,
}

impl Nat {
    pub fn new(outside: Ipv4Addr, home: Ipv4Addr, mtu: usize) -> Nat {
        Nat { outside, home, mtu: mtu.clamp(576, 65535), next: FIRST_PORT, links: HashMap::new(), ports: HashMap::new(), sent_parts: HashMap::new(), got_parts: HashMap::new() }
    }

    pub fn len(&self) -> usize {
        self.links.len()
    }

    pub fn is_empty(&self) -> bool {
        self.links.is_empty()
    }

    pub fn prune(&mut self, now: Instant) {
        self.links.retain(|_, l| now.saturating_duration_since(l.seen) < l.keep);
        let links = &self.links;
        self.ports.retain(|(proto, _, _), port| links.contains_key(&(*proto, *port)));
        self.sent_parts.retain(|_, t| now.saturating_duration_since(*t) < PART_KEEP);
        self.got_parts.retain(|_, (_, t)| now.saturating_duration_since(*t) < PART_KEEP);
    }

    fn drop_oldest(&mut self) {
        let Some(key) = self.links.iter().min_by_key(|(_, l)| l.seen).map(|(k, _)| *k) else { return };
        if let Some(l) = self.links.remove(&key) {
            self.ports.remove(&(key.0, l.device, l.port));
        }
    }

    fn port_for(&mut self, proto: u8, device: Ipv4Addr, port: u16, now: Instant) -> Option<u16> {
        if let Some(p) = self.ports.get(&(proto, device, port)) {
            return Some(*p);
        }
        if self.links.len() >= MAX_LINKS {
            self.prune(now);
            if self.links.len() >= MAX_LINKS {
                self.drop_oldest();
            }
        }
        for _ in FIRST_PORT..=LAST_PORT {
            let p = self.next;
            self.next = if p >= LAST_PORT { FIRST_PORT } else { p + 1 };
            if !self.links.contains_key(&(proto, p)) {
                self.links.insert((proto, p), Link { device, port, seen: now, keep: SHORT_KEEP, peers: HashMap::new() });
                self.ports.insert((proto, device, port), p);
                return Some(p);
            }
        }
        None
    }

    fn touch(&mut self, proto: u8, port: u16, peer: Option<Ipv4Addr>, flags: u8, now: Instant) {
        let Some(l) = self.links.get_mut(&(proto, port)) else { return };
        l.seen = now;
        l.keep = match proto {
            TCP if flags & 0x05 != 0 => SHORT_KEEP,
            TCP if flags & 0x02 != 0 && flags & 0x10 == 0 => SHORT_KEEP,
            TCP => TCP_KEEP,
            UDP => UDP_KEEP,
            _ => SHORT_KEEP,
        };
        if let Some(ip) = peer {
            if l.peers.len() >= MAX_PEERS && !l.peers.contains_key(&ip) {
                if let Some(old) = l.peers.iter().min_by_key(|(_, t)| **t).map(|(k, _)| *k) {
                    l.peers.remove(&old);
                }
            }
            l.peers.insert(ip, now);
        }
    }

    pub fn outgoing(&mut self, raw: &[u8], now: Instant) -> Out {
        let Some(h) = head(raw) else { return Out::Drop };
        let mut p = raw[..h.total].to_vec();
        let part = (h.src, h.dst, h.proto, h.id);
        if h.offset != 0 {
            if !self.sent_parts.contains_key(&part) {
                return Out::Drop;
            }
            rewrite(&mut p, &h, 12, self.outside, None);
            return Out::Send(if p.len() > self.mtu { fragments(&p, self.mtu) } else { vec![p] });
        }
        if h.proto == ICMP && p[h.ihl] != 8 {
            return Out::Drop;
        }
        if h.total > self.mtu && be16(&p, 6) & 0x4000 != 0 {
            return Out::Reply(too_big(&p, &h, self.home, self.mtu));
        }
        let at = h.ihl + if h.proto == ICMP { 4 } else { 0 };
        let Some(port) = self.port_for(h.proto, h.src, be16(&p, at), now) else { return Out::Drop };
        let flags = if h.proto == TCP { p[h.ihl + 13] } else { 0 };
        self.touch(h.proto, port, Some(h.dst), flags, now);
        if h.more {
            if self.sent_parts.len() >= MAX_PARTS {
                self.sent_parts.clear();
            }
            self.sent_parts.insert(part, now);
        }
        clamp_mss(&mut p, &h, self.mtu);
        rewrite(&mut p, &h, 12, self.outside, Some((at, port)));
        Out::Send(if p.len() > self.mtu { fragments(&p, self.mtu) } else { vec![p] })
    }

    pub fn incoming(&mut self, raw: &[u8], now: Instant) -> Option<(Vec<u8>, Ipv4Addr)> {
        let h = head(raw)?;
        if h.dst != self.outside {
            return None;
        }
        let mut p = raw[..h.total].to_vec();
        let part = (h.src, h.proto, h.id);
        if h.offset != 0 {
            let device = self.got_parts.get(&part)?.0;
            rewrite(&mut p, &h, 16, device, None);
            return Some((p, device));
        }
        if h.proto == ICMP && p[h.ihl] != 0 {
            return self.trouble(p, &h);
        }
        let at = h.ihl + if h.proto == ICMP { 4 } else { 2 };
        let port = be16(&p, at);
        let link = self.links.get(&(h.proto, port)).filter(|l| l.peers.contains_key(&h.src))?;
        let (device, inner) = (link.device, link.port);
        let flags = if h.proto == TCP { p[h.ihl + 13] } else { 0 };
        self.touch(h.proto, port, None, flags, now);
        if h.more {
            if self.got_parts.len() >= MAX_PARTS {
                self.got_parts.clear();
            }
            self.got_parts.insert(part, (device, now));
        }
        clamp_mss(&mut p, &h, self.mtu);
        rewrite(&mut p, &h, 16, device, Some((at, inner)));
        Some((p, device))
    }

    fn trouble(&self, mut p: Vec<u8>, h: &Head) -> Option<(Vec<u8>, Ipv4Addr)> {
        if !h.whole || !matches!(p[h.ihl], 3 | 11 | 12) {
            return None;
        }
        let at = h.ihl + 8;
        let q = p.get(at..).filter(|q| q.len() >= 28 && q[0] >> 4 == 4)?;
        let ihl = (q[0] & 0x0F) as usize * 4;
        if ihl < 20 || q.len() < ihl + 8 || v4(q, 12) != self.outside {
            return None;
        }
        let proto = q[9];
        let pos = ihl + if proto == ICMP { 4 } else { 0 };
        let link = self.links.get(&(proto, be16(q, pos))).filter(|l| l.peers.contains_key(&v4(q, 16)))?;
        let (device, port) = (link.device, link.port);
        p[at + 12..at + 16].copy_from_slice(&device.octets());
        put16(&mut p, at + pos, port);
        packet::fix_ip(&mut p[at..]);
        rewrite(&mut p, h, 16, device, None);
        Some((p, device))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WARP: Ipv4Addr = Ipv4Addr::new(172, 16, 0, 2);
    const PC: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 10);
    const PS5: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 50);
    const TV: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 51);
    const EPIC: Ipv4Addr = Ipv4Addr::new(44, 208, 178, 158);

    fn ip(proto: u8, src: Ipv4Addr, dst: Ipv4Addr, body: &[u8]) -> Vec<u8> {
        let mut p = vec![0u8; 20];
        p[0] = 0x45;
        put16(&mut p, 2, 20 + body.len() as u16);
        put16(&mut p, 4, 777);
        p[8] = 64;
        p[9] = proto;
        p[12..16].copy_from_slice(&src.octets());
        p[16..20].copy_from_slice(&dst.octets());
        p.extend_from_slice(body);
        packet::fix_any(&mut p);
        p
    }

    fn udp(src: Ipv4Addr, sport: u16, dst: Ipv4Addr, dport: u16, data: &[u8]) -> Vec<u8> {
        let mut b = [sport.to_be_bytes(), dport.to_be_bytes(), (8 + data.len() as u16).to_be_bytes(), [0, 0]].concat();
        b.extend_from_slice(data);
        ip(UDP, src, dst, &b)
    }

    fn syn(src: Ipv4Addr, sport: u16, dst: Ipv4Addr, dport: u16, flags: u8, mss: u16) -> Vec<u8> {
        let mut b = vec![0u8; 24];
        put16(&mut b, 0, sport);
        put16(&mut b, 2, dport);
        b[12] = 6 << 4;
        b[13] = flags;
        b[20] = 2;
        b[21] = 4;
        put16(&mut b, 22, mss);
        ip(TCP, src, dst, &b)
    }

    fn nat() -> Nat {
        Nat::new(WARP, PC, 1280)
    }

    fn one(o: Out) -> Vec<u8> {
        match o {
            Out::Send(mut v) if v.len() == 1 => v.remove(0),
            o => panic!("{o:?}"),
        }
    }

    fn good(p: &[u8]) -> bool {
        let mut q = p.to_vec();
        packet::fix_any(&mut q);
        q == p
    }

    #[test]
    fn game_packets_go_out_from_warp_and_answers_return_to_the_console() {
        let (mut n, now) = (nat(), Instant::now());
        let p = one(n.outgoing(&udp(PS5, 9000, EPIC, 15000, b"hello"), now));
        assert_eq!((v4(&p, 12), v4(&p, 16), be16(&p, 22)), (WARP, EPIC, 15000));
        assert!(good(&p) && (FIRST_PORT..=LAST_PORT).contains(&be16(&p, 20)));
        let port = be16(&p, 20);
        let (back, to) = n.incoming(&udp(EPIC, 15000, WARP, port, b"world"), now).unwrap();
        assert_eq!((to, back), (PS5, udp(EPIC, 15000, PS5, 9000, b"world")));
        let other = Ipv4Addr::new(8, 8, 8, 8);
        let q = one(n.outgoing(&udp(PS5, 9000, other, 53, b"dns"), now));
        assert_eq!(be16(&q, 20), port, "порт для всех серверов один, как у обычного роутера");
    }

    #[test]
    fn devices_with_the_same_port_do_not_mix() {
        let (mut n, now) = (nat(), Instant::now());
        let a = be16(&one(n.outgoing(&udp(PS5, 3074, EPIC, 1, b"a"), now)), 20);
        let b = be16(&one(n.outgoing(&udp(TV, 3074, EPIC, 1, b"b"), now)), 20);
        assert_ne!(a, b);
        assert_eq!(n.incoming(&udp(EPIC, 1, WARP, a, b""), now).unwrap().1, PS5);
        assert_eq!(n.incoming(&udp(EPIC, 1, WARP, b, b""), now).unwrap().1, TV);
    }

    #[test]
    fn packets_of_the_computer_itself_are_left_alone() {
        let (mut n, now) = (nat(), Instant::now());
        let port = be16(&one(n.outgoing(&udp(PS5, 9000, EPIC, 1, b"a"), now)), 20);
        let stranger = Ipv4Addr::new(9, 9, 9, 9);
        assert_eq!(n.incoming(&udp(stranger, 1, WARP, port, b""), now), None);
        assert_eq!(n.incoming(&udp(EPIC, 1, WARP, port + 1, b""), now), None);
        assert_eq!(n.incoming(&udp(EPIC, 1, PC, port, b""), now), None);
        assert_eq!(n.incoming(&syn(EPIC, 1, WARP, port, 0x12, 1460), now), None, "порт занят для UDP, а не для TCP");
    }

    #[test]
    fn tcp_segments_are_made_to_fit_the_tunnel_both_ways() {
        let (mut n, now) = (nat(), Instant::now());
        let p = one(n.outgoing(&syn(PS5, 50000, EPIC, 443, 0x02, 1460), now));
        assert_eq!(be16(&p, 42), 1240);
        assert!(good(&p));
        let (b, _) = n.incoming(&syn(EPIC, 443, WARP, be16(&p, 20), 0x12, 1460), now).unwrap();
        assert_eq!((be16(&b, 42), be16(&b, 22)), (1240, 50000));
        assert!(good(&b));
        let small = one(n.outgoing(&syn(PS5, 50001, EPIC, 443, 0x02, 900), now));
        assert_eq!(be16(&small, 42), 900);
    }

    #[test]
    fn big_datagram_is_cut_or_refused_when_cutting_is_forbidden() {
        let (mut n, now) = (nat(), Instant::now());
        let data: Vec<u8> = (0..1400u32).map(|i| i as u8).collect();
        let mut big = udp(PS5, 9000, EPIC, 1, &data);
        let Out::Send(parts) = n.outgoing(&big, now) else { panic!() };
        assert!(parts.len() == 2 && parts.iter().all(|p| p.len() <= 1280 && p.len() == be16(p, 2) as usize));
        assert_eq!((be16(&parts[0], 6), be16(&parts[1], 6) & 0x2000), (0x2000, 0));
        assert_eq!((be16(&parts[1], 6) & 0x1FFF) as usize * 8, parts[0].len() - 20);
        let body = [&parts[0][20..], &parts[1][20..]].concat();
        let mut whole = ip(UDP, WARP, EPIC, &body);
        let sum = be16(&whole, 26);
        assert_eq!(sum, be16(&parts[0], 26), "сумма считается по целому пакету");
        assert_eq!(&whole.split_off(28), &data);
        put16(&mut big, 6, 0x4000);
        packet::fix_any(&mut big);
        let Out::Reply(e) = n.outgoing(&big, now) else { panic!() };
        assert_eq!((v4(&e, 12), v4(&e, 16), e[20], e[21], be16(&e, 26)), (PC, PS5, 3, 4, 1280));
        assert!(good(&e) && e[28..] == big[..28]);
    }

    #[test]
    fn fragments_find_their_way_in_both_directions() {
        let (mut n, now) = (nat(), Instant::now());
        let data = vec![7u8; 1000];
        let out = fragments(&udp(PS5, 9000, EPIC, 1, &data), 576);
        assert_eq!(n.outgoing(&out[1], now), Out::Drop, "продолжение без начала");
        let sent: Vec<Vec<u8>> = out.iter().map(|p| one(n.outgoing(p, now))).collect();
        let whole = ip(UDP, WARP, EPIC, &sent.iter().flat_map(|p| p[20..].to_vec()).collect::<Vec<u8>>());
        assert_eq!(be16(&whole, 26), be16(&sent[0], 26));
        let back = fragments(&udp(EPIC, 1, WARP, be16(&sent[0], 20), &data), 576);
        assert_eq!(n.incoming(&back[1], now), None);
        let got: Vec<u8> = back.iter().flat_map(|p| n.incoming(p, now).unwrap().0[20..].to_vec()).collect();
        assert_eq!(ip(UDP, EPIC, PS5, &got), udp(EPIC, 1, PS5, 9000, &data));
        assert_eq!(be16(&got, 6), be16(&udp(EPIC, 1, PS5, 9000, &data), 26));
    }

    #[test]
    fn ping_and_network_errors_reach_the_right_device() {
        let (mut n, now) = (nat(), Instant::now());
        let echo = |kind: u8, id: u16, src, dst| ip(ICMP, src, dst, &[[kind, 0, 0, 0], [(id >> 8) as u8, id as u8, 0, 1]].concat());
        let p = one(n.outgoing(&echo(8, 5, PS5, EPIC), now));
        let (b, to) = n.incoming(&echo(0, be16(&p, 24), EPIC, WARP), now).unwrap();
        assert_eq!((to, b), (PS5, echo(0, 5, EPIC, PS5)));
        let sent = one(n.outgoing(&udp(PS5, 9000, EPIC, 15000, b"x"), now));
        let mut body = vec![3u8, 3, 0, 0, 0, 0, 0, 0];
        body.extend_from_slice(&sent[..28]);
        let hop = Ipv4Addr::new(1, 2, 3, 4);
        let (e, to) = n.incoming(&ip(ICMP, hop, WARP, &body), now).unwrap();
        assert_eq!((to, v4(&e, 16), v4(&e, 28 + 12), be16(&e, 28 + 20)), (PS5, PS5, PS5, 9000));
        assert!(good(&e));
    }

    #[test]
    fn links_are_forgotten_in_time_and_never_overflow() {
        let (mut n, t) = (nat(), Instant::now());
        let port = be16(&one(n.outgoing(&udp(PS5, 1, EPIC, 1, b""), t)), 20);
        one(n.outgoing(&syn(PS5, 2, EPIC, 443, 0x10, 1460), t));
        one(n.outgoing(&syn(PS5, 3, EPIC, 443, 0x11, 1460), t));
        n.prune(t + SHORT_KEEP);
        assert_eq!(n.len(), 2);
        n.prune(t + UDP_KEEP);
        assert_eq!((n.len(), n.ports.len()), (1, 1));
        assert_eq!(n.incoming(&udp(EPIC, 1, WARP, port, b""), t), None);
        for i in 0..MAX_LINKS as u32 + 50 {
            one(n.outgoing(&udp(Ipv4Addr::from(0x0A000000 + i / 60000), (i % 60000) as u16, EPIC, 1, b""), t + Duration::from_millis(i as u64)));
        }
        assert_eq!((n.len(), n.ports.len()), (MAX_LINKS, MAX_LINKS));
    }

    #[test]
    fn broken_packets_never_panic() {
        let (mut n, now) = (nat(), Instant::now());
        let good = [udp(PS5, 1, EPIC, 1, b"abc"), syn(PS5, 1, EPIC, 1, 2, 1460), udp(EPIC, 1, WARP, FIRST_PORT, b"abc"), ip(ICMP, EPIC, WARP, &[[3u8; 8].to_vec(), udp(WARP, FIRST_PORT, EPIC, 1, b"")].concat())];
        let mut seed = 12345u32;
        for i in 0..40000 {
            let mut p = good[i % good.len()].clone();
            for _ in 0..3 {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                let at = (seed >> 8) as usize % p.len();
                p[at] = (seed >> 24) as u8;
            }
            p.truncate(p.len() - (seed >> 4) as usize % 12);
            n.outgoing(&p, now);
            n.incoming(&p, now);
        }
    }
}
