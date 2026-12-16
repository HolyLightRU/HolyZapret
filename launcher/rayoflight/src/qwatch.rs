use crate::meter::Clock;
use crate::packet;
use crate::run::Log;
use crate::tunnel::Network;
use crate::windivert::{self, Handle, Lib};
use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

pub type Key = (IpAddr, u16, IpAddr, u16);

pub const SECOND: u64 = 1_000_000;
const MAX_CUTS: usize = 64;
pub const GRACE: u64 = SECOND / 10;
pub const ROUND: u64 = SECOND / 10;
pub const ROUNDS: u32 = 3;
pub const SPAN: u64 = 2 * SECOND;
pub const IDLE: u64 = 10 * SECOND;
pub const UNSURE: u64 = 15 * SECOND;
pub const SLEPT: u64 = 3 * SECOND;
pub const PACE: u32 = 10;
pub const SLOW_KBIT: u64 = 1000;
pub const BIG: u64 = 256 * 1024;
pub const MAX_NETS: usize = 24;
const ANSWER: u64 = 1000;
const FULL: usize = 1000;
const FORGET_QUIC: u64 = 600 * SECOND;
const FORGET_TCP: u64 = 600 * SECOND;
const FORGET_IP: u64 = 3 * 3600 * SECOND;
const MAX_IPS: usize = 256;
const MAX_FLOWS: usize = 512;
const MAX_JUMP: u32 = 0x4000_0000;
const MAX_EVENTS: usize = 24;
const MAX_NOTES: usize = 64;

pub fn is_server(host: &str) -> bool {
    crate::ws::is_server(host) || (host.ends_with(".c.youtube.com") && host.contains("---sn-"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Net {
    V4([u8; 3]),
    V6([u16; 4]),
}

impl Net {
    pub fn of(ip: &IpAddr) -> Net {
        match ip {
            IpAddr::V4(v) => {
                let o = v.octets();
                Net::V4([o[0], o[1], o[2]])
            }
            IpAddr::V6(v) => {
                let s = v.segments();
                Net::V6([s[0], s[1], s[2], s[3]])
            }
        }
    }

    fn clause(&self, field: &str) -> String {
        match self {
            Net::V4([a, b, c]) => format!("(ip.{field} >= {} and ip.{field} <= {})", Ipv4Addr::new(*a, *b, *c, 0), Ipv4Addr::new(*a, *b, *c, 255)),
            Net::V6([a, b, c, d]) => {
                let (from, to) = (Ipv6Addr::new(*a, *b, *c, *d, 0, 0, 0, 0), Ipv6Addr::new(*a, *b, *c, *d, 0xFFFF, 0xFFFF, 0xFFFF, 0xFFFF));
                format!("(ipv6.{field} >= {from} and ipv6.{field} <= {to})")
            }
        }
    }
}

pub fn filter(nets: &[Net]) -> Option<String> {
    if nets.is_empty() {
        return None;
    }
    let list = |field: &str| nets.iter().map(|n| n.clause(field)).collect::<Vec<_>>().join(" or ");
    Some(format!(
        "!loopback and ((outbound and ((udp and udp.DstPort == 443 and !impostor) or (tcp and tcp.DstPort == 443)) and ({})) or (inbound and udp and udp.SrcPort == 443 and ({})))",
        list("DstAddr"),
        list("SrcAddr")
    ))
}

#[derive(Default)]
struct Pace {
    sec: u64,
    bytes: u64,
    full: bool,
    started: bool,
    secs: u32,
    sum: u64,
}

impl Pace {
    fn add(&mut self, at: u64, len: usize) -> Option<u64> {
        let sec = (at / SECOND).max(self.sec);
        if sec != self.sec {
            if sec == self.sec + 1 && self.full {
                if self.started {
                    self.secs += 1;
                    self.sum += self.bytes;
                }
                self.started = true;
            } else {
                (self.started, self.secs, self.sum) = (false, 0, 0);
            }
            (self.sec, self.bytes, self.full) = (sec, 0, false);
        }
        self.bytes += len as u64;
        self.full |= len >= FULL;
        if self.secs < PACE {
            return None;
        }
        let kbit = self.sum * 8 / PACE as u64 / 1000;
        (self.secs, self.sum) = (0, 0);
        Some(kbit)
    }
}

#[derive(Clone, Copy)]
struct Quiet {
    idle: bool,
    first: u64,
    last: u64,
    rounds: u32,
    found: Option<u64>,
    told: Option<Kind>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Cut,
    Idle,
    Unsure,
}

struct Flow {
    tech: Option<&'static str>,
    whole: bool,
    skip: bool,
    got: u64,
    packets: u64,
    last_in: Option<u64>,
    last: u64,
    quiet: Option<Quiet>,
    pace: Pace,
}

impl Flow {
    fn new(tech: Option<&'static str>, whole: bool, at: u64) -> Flow {
        Flow { tech, whole, skip: false, got: 0, packets: 0, last_in: None, last: at, quiet: None, pace: Pace::default() }
    }
}

struct Tcp {
    ack: u32,
    got: u64,
    last: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Totals {
    pub conns: u64,
    pub late: u64,
    pub big: u64,
    pub got: u64,
    pub cut: u64,
    pub back: u64,
    pub short: u64,
    pub idle: u64,
    pub unsure: u64,
    pub paces: u64,
    pub slow: u64,
    pub pace_min: u64,
    pub pace_max: u64,
    pub tcp: u64,
    pub tcp_big: u64,
    pub tcp_got: u64,
    pub lost: u64,
    pub packets: u64,
    pub cost_ns: u64,
}

#[derive(Default)]
struct State {
    version: u64,
    paused: bool,
    network: Option<Network>,
    nets: Vec<(Net, u64)>,
    armed: Vec<Net>,
    ips: HashMap<IpAddr, (String, u64)>,
    quic: HashMap<Key, Flow>,
    tcp: HashMap<Key, Tcp>,
    totals: Totals,
    shown: Totals,
    events: VecDeque<String>,
    notes: Vec<String>,
    cuts: Vec<(String, &'static str)>,
    noted: usize,
    ticked: Option<u64>,
}

impl State {
    fn event(&mut self, text: String) {
        if self.events.len() >= MAX_EVENTS {
            self.events.pop_front();
        }
        self.events.push_back(format!("{} {text}", crate::sys::clock()));
        if self.noted < MAX_NOTES {
            self.noted += 1;
            self.notes.push(format!("видео YouTube по QUIC: {text}"));
        }
    }

    fn forget_silence(&mut self) {
        for f in self.quic.values_mut() {
            f.quiet = None;
            f.last_in = None;
            f.pace = Pace::default();
        }
    }

    fn host(&self, ip: &IpAddr) -> String {
        self.ips.get(ip).map(|(h, _)| h.clone()).unwrap_or_else(|| "видеосервер".into())
    }

    fn quic(&mut self, key: Key, outbound: bool, len: usize, at: u64) {
        if !self.quic.contains_key(&key) {
            if !self.ips.contains_key(&key.2) {
                return;
            }
            if self.quic.len() >= MAX_FLOWS {
                self.totals.lost += 1;
                return;
            }
            self.totals.late += 1;
            self.quic.insert(key, Flow::new(None, false, at));
        }
        let Some(f) = self.quic.get_mut(&key) else { return };
        f.last = f.last.max(at);
        if f.skip {
            return;
        }
        if outbound {
            let Some(heard) = f.last_in.filter(|t| at.saturating_sub(*t) >= GRACE) else { return };
            let q = f.quiet.get_or_insert(Quiet { idle: at - heard >= IDLE, first: at, last: at, rounds: 1, found: None, told: None });
            if at.saturating_sub(q.last) >= ROUND {
                q.rounds += 1;
                q.last = at;
            }
            if q.found.is_none() && q.rounds >= ROUNDS && q.last - q.first >= SPAN {
                q.found = Some(at);
            }
            return;
        }
        let was = f.got;
        f.got += len as u64;
        f.packets += 1;
        f.last_in = Some(at.max(f.last_in.unwrap_or_default()));
        let quiet = f.quiet.take();
        let pace = f.pace.add(at, len);
        let t = &mut self.totals;
        t.got += len as u64;
        t.big += (was < BIG && was + len as u64 >= BIG) as u64;
        if let Some(kbit) = pace {
            t.pace_min = if t.paces == 0 { kbit } else { t.pace_min.min(kbit) };
            t.pace_max = t.pace_max.max(kbit);
            t.paces += 1;
            t.slow += (kbit < SLOW_KBIT) as u64;
        }
        match quiet.filter(|q| q.found.is_some()) {
            Some(q) if q.told == Some(Kind::Cut) => {
                self.totals.back += 1;
                let text = format!("{} — снова отвечает через {} с", self.host(&key.2), secs(at.saturating_sub(q.first)));
                self.event(text);
            }
            Some(q) if q.told.is_none() && !q.idle => self.totals.short += 1,
            _ => {}
        }
    }

    fn tcp(&mut self, key: Key, syn: bool, acks: bool, ack: u32, at: u64) {
        if !self.ips.contains_key(&key.2) {
            return;
        }
        if syn {
            self.tcp.remove(&key);
            return;
        }
        if !acks {
            return;
        }
        if !self.tcp.contains_key(&key) {
            if self.tcp.len() >= MAX_FLOWS {
                self.totals.lost += 1;
                return;
            }
            self.tcp.insert(key, Tcp { ack, got: 0, last: at });
            return;
        }
        let Some(f) = self.tcp.get_mut(&key) else { return };
        f.last = f.last.max(at);
        let more = ack.wrapping_sub(f.ack);
        if more >= MAX_JUMP {
            return;
        }
        let was = f.got;
        f.ack = ack;
        f.got += more as u64;
        self.totals.tcp_got += more as u64;
        self.totals.tcp += (was < ANSWER && f.got >= ANSWER) as u64;
        self.totals.tcp_big += (was < BIG && f.got >= BIG) as u64;
    }
}

fn secs(us: u64) -> String {
    format!("{:.1}", us as f64 / SECOND as f64).replace('.', ",")
}

fn mb(bytes: u64) -> String {
    format!("{:.1}", bytes as f64 / 1_000_000.0).replace('.', ",")
}

fn mbit(kbit: u64) -> String {
    format!("{:.1}", kbit as f64 / 1000.0).replace('.', ",")
}

impl Totals {
    fn seen(&self) -> (u64, u64, u64, u64, u64) {
        (self.conns + self.late, self.got, self.tcp_got, self.cut + self.idle + self.unsure + self.short + self.back, self.lost)
    }

    pub fn line(&self) -> String {
        let pace = if self.paces == 0 {
            "непрерывной загрузки по 10 с не было".to_string()
        } else {
            format!("отрезков непрерывной загрузки по 10 с {} (от {} до {} Мбит/с, медленнее 1 Мбит/с: {})", self.paces, mbit(self.pace_min), mbit(self.pace_max), self.slow)
        };
        let lost = if self.lost > 0 { format!("; не поместилось {}", self.lost) } else { String::new() };
        format!(
            "наблюдение за видео YouTube: QUIC — соединений {} (ещё {} без начала), получено {} МБ, от 256 КБ: {}; сервер замолчал {} раз (потом ответил {}), короткое молчание {}, после простоя {}, неясно из-за сети {}; {pace}; TCP — соединений с данными {}, получено {} МБ, от 256 КБ: {}; пакетов {}, разбор {} мс{lost}",
            self.conns,
            self.late,
            mb(self.got),
            self.big,
            self.cut,
            self.back,
            self.short,
            self.idle,
            self.unsure,
            self.tcp,
            mb(self.tcp_got),
            self.tcp_big,
            self.packets,
            self.cost_ns / 1_000_000
        )
    }
}

#[derive(Default)]
pub struct Shared {
    state: Mutex<State>,
    changed: Condvar,
    alive: AtomicU64,
    clock: Clock,
}

pub fn shared() -> Arc<Shared> {
    static ONE: OnceLock<Arc<Shared>> = OnceLock::new();
    ONE.get_or_init(Default::default).clone()
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn fresh(&self) {
        let mut s = self.lock();
        s.quic.clear();
        s.tcp.clear();
        s.armed.clear();
        s.ticked = None;
        s.version += 1;
    }

    pub fn now(&self) -> u64 {
        self.clock.now_us()
    }

    pub fn heard(&self, stamp: i64) {
        self.alive.fetch_max(self.clock.stamp_us(stamp), Ordering::Relaxed);
    }

    pub fn set_network(&self, net: &Network) {
        let mut s = self.lock();
        if s.network.as_ref() == Some(net) {
            return;
        }
        s.network = Some(net.clone());
        s.paused = !net.tunnel.is_empty();
        s.forget_silence();
    }

    pub fn learn(&self, host: &str, ip: IpAddr, at: u64) {
        let mut s = self.lock();
        if s.ips.len() >= MAX_IPS && !s.ips.contains_key(&ip) {
            if let Some(old) = s.ips.iter().min_by_key(|(_, (_, t))| *t).map(|(ip, _)| *ip) {
                s.ips.remove(&old);
            }
        }
        s.ips.insert(ip, (host.to_string(), at));
        let net = Net::of(&ip);
        if let Some(n) = s.nets.iter_mut().find(|(n, _)| *n == net) {
            n.1 = at;
            return;
        }
        if s.nets.len() >= MAX_NETS {
            if let Some(i) = (0..s.nets.len()).min_by_key(|i| s.nets[*i].1) {
                s.nets.remove(i);
            }
        }
        s.nets.push((net, at));
        s.version += 1;
        drop(s);
        self.changed.notify_all();
    }

    pub fn begin(&self, key: Key, tech: Option<&'static str>, at: u64) {
        let mut s = self.lock();
        if s.paused {
            return;
        }
        if s.quic.len() >= MAX_FLOWS && !s.quic.contains_key(&key) {
            s.totals.lost += 1;
            return;
        }
        let whole = s.armed.contains(&Net::of(&key.2));
        let mut f = Flow::new(tech, whole, at);
        f.skip = tech.is_none();
        let early = s.quic.insert(key, f).is_some_and(|f| f.tech.is_none() && f.packets == 0 && !f.skip);
        s.totals.late -= early as u64;
        s.totals.conns += tech.is_some() as u64;
    }

    pub fn feed(&self, raw: &[u8], outbound: bool, at: u64) {
        if packet::is_udp(raw) {
            let Some(u) = packet::parse_udp(raw) else { return };
            let len = u.payload().len();
            let key = if outbound { (u.src, u.sport, u.dst, u.dport) } else { (u.dst, u.dport, u.src, u.sport) };
            let mut s = self.lock();
            s.totals.packets += 1;
            if !s.paused && key.3 == 443 && len > 0 {
                s.quic(key, outbound, len, at);
            }
            drop(s);
            if !outbound {
                self.alive.fetch_max(at, Ordering::Relaxed);
            }
            return;
        }
        let Some(t) = packet::parse(raw).filter(|_| outbound) else { return };
        let mut s = self.lock();
        s.totals.packets += 1;
        if !s.paused && t.dport == 443 && !t.has(packet::RST) {
            s.tcp((t.src, t.sport, t.dst, t.dport), t.has(packet::SYN), t.flags & 0x10 != 0, t.ack, at);
        }
    }

    pub fn tick(&self, now: u64) {
        let alive = self.alive.load(Ordering::Relaxed);
        let mut s = self.lock();
        if s.ticked.replace(now).is_some_and(|t| now.saturating_sub(t) >= SLEPT) {
            s.forget_silence();
        }
        let mut told = Vec::new();
        for (key, f) in s.quic.iter_mut() {
            let Some(q) = f.quiet.as_mut().filter(|q| q.told.is_none()) else { continue };
            let Some(found) = q.found else { continue };
            let kind = match () {
                _ if q.idle => Kind::Idle,
                _ if alive > q.first => Kind::Cut,
                _ if now.saturating_sub(found) >= UNSURE => Kind::Unsure,
                _ => continue,
            };
            q.told = Some(kind);
            told.push((key.2, kind, f.got, f.packets, f.whole, f.tech, q.last - q.first));
        }
        for (ip, kind, got, packets, whole, tech, span) in told {
            let what = match kind {
                Kind::Idle => {
                    s.totals.idle += 1;
                    continue;
                }
                Kind::Cut => {
                    s.totals.cut += 1;
                    if let (Some(t), Some((h, _))) = (tech, s.ips.get(&ip).cloned()) {
                        if s.cuts.len() < MAX_CUTS {
                            s.cuts.push((h, t));
                        }
                    }
                    "другие серверы в это время отвечали"
                }
                Kind::Unsure => {
                    s.totals.unsure += 1;
                    "работала ли сеть, неизвестно"
                }
            };
            let text = format!(
                "{} — сервер замолчал, получено{} {} КБ (пакетов {packets}), приём {}; программа отправляла пакеты без ответа {} с, {what}",
                s.host(&ip),
                if whole { "" } else { " не меньше" },
                got / 1024,
                tech.unwrap_or("неизвестен"),
                secs(span)
            );
            s.event(text);
        }
        s.quic.retain(|_, f| now.saturating_sub(f.last) < FORGET_QUIC);
        s.tcp.retain(|_, f| now.saturating_sub(f.last) < FORGET_TCP);
        s.ips.retain(|_, (_, t)| now.saturating_sub(*t) < FORGET_IP);
        let before = s.nets.len();
        s.nets.retain(|(_, t)| now.saturating_sub(*t) < FORGET_IP);
        s.version += (s.nets.len() != before) as u64;
    }

    #[cfg(test)]
    pub fn cut(&self, host: &str, tech: &'static str) {
        self.lock().cuts.push((host.to_string(), tech));
    }

    pub fn take_cuts(&self) -> Vec<(String, &'static str)> {
        std::mem::take(&mut self.lock().cuts)
    }

    pub fn take_notes(&self) -> Vec<String> {
        std::mem::take(&mut self.lock().notes)
    }

    pub fn take_line(&self) -> Option<String> {
        let mut s = self.lock();
        if s.totals.seen() == s.shown.seen() {
            return None;
        }
        s.shown = s.totals.clone();
        Some(s.totals.line())
    }

    pub fn totals(&self) -> Totals {
        self.lock().totals.clone()
    }

    pub fn json(&self) -> String {
        let s = self.lock();
        let mut rows: Vec<&str> = s.events.iter().map(String::as_str).collect();
        let total = s.totals.line();
        if s.totals.seen() != Totals::default().seen() {
            rows.insert(0, &total);
        }
        let rows: Vec<String> = rows.iter().map(|r| format!("\"{}\"", crate::run::esc(r))).collect();
        format!("\"qwatch\":[{}],", rows.join(","))
    }

    fn wait(&self, known: Option<u64>, time: Duration) -> (u64, Vec<Net>) {
        let mut s = self.lock();
        if known == Some(s.version) {
            s = self.changed.wait_timeout(s, time).map(|(s, _)| s).unwrap_or_else(|e| e.into_inner().0);
        }
        (s.version, s.nets.iter().map(|(n, _)| *n).collect())
    }

    fn arm(&self, nets: &[Net]) {
        self.lock().armed = nets.to_vec();
    }
}

struct Pump {
    handle: Arc<Handle>,
    till: Arc<AtomicU64>,
    thread: std::thread::JoinHandle<()>,
}

fn pump(shared: Arc<Shared>, handle: Handle, from: u64) -> Pump {
    let (handle, till) = (Arc::new(handle), Arc::new(AtomicU64::new(u64::MAX)));
    let (h, end) = (handle.clone(), till.clone());
    let thread = std::thread::spawn(move || {
        let mut buf = vec![0u8; windivert::MAX_PACKET];
        while let Some((len, addr)) = h.recv(&mut buf) {
            let began = Instant::now();
            let at = shared.clock.stamp_us(addr.timestamp);
            if (from..end.load(Ordering::Relaxed)).contains(&at) {
                shared.feed(&buf[..len], addr.outbound(), at);
                shared.lock().totals.cost_ns += began.elapsed().as_nanos() as u64;
            }
        }
    });
    Pump { handle, till, thread }
}

pub fn start(lib: Lib, priority: i16, shared: Arc<Shared>, ended: Arc<AtomicBool>, log: Arc<Log>) -> std::thread::JoinHandle<()> {
    log.line("видео YouTube: наблюдаю за QUIC и TCP видеосерверов, трафик не меняю");
    shared.fresh();
    std::thread::spawn(move || {
        let mut known = None;
        let mut current: Option<Pump> = None;
        let mut old = Vec::new();
        let mut failed = false;
        while !ended.load(Ordering::SeqCst) {
            let (version, nets) = shared.wait(known, Duration::from_millis(100));
            if known == Some(version) {
                continue;
            }
            known = Some(version);
            let next = match filter(&nets).map(|f| lib.open(&f, windivert::LAYER_NETWORK, priority, windivert::FLAG_SNIFF | windivert::FLAG_RECV_ONLY)) {
                Some(Err(e)) => {
                    if !std::mem::replace(&mut failed, true) {
                        log.line(&format!("видео YouTube: наблюдение не включилось: {e}"));
                    }
                    continue;
                }
                Some(Ok(h)) => Some(h),
                None => None,
            };
            let from = shared.now();
            if let Some(c) = &current {
                c.till.store(from, Ordering::Relaxed);
            }
            let next = next.map(|h| pump(shared.clone(), h, from));
            shared.arm(&nets);
            if let Some(c) = std::mem::replace(&mut current, next) {
                c.handle.shutter().no_more();
                old.push(c.thread);
            }
            old.retain(|t: &std::thread::JoinHandle<()>| !t.is_finished());
        }
        if let Some(c) = current {
            c.handle.shutter().no_more();
            old.push(c.thread);
        }
        for t in old {
            let _ = t.join();
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOST: &str = "rr1---sn-test.googlevideo.com";

    fn key(port: u16) -> Key {
        ("192.168.1.10".parse().unwrap(), port, "173.194.0.1".parse().unwrap(), 443)
    }

    fn net(ip: &str) -> Network {
        Network { own: [ip.parse().unwrap()].into(), ..Default::default() }
    }

    fn watch() -> Shared {
        let w = Shared::default();
        w.learn(HOST, key(0).2, SECOND);
        w.arm(&[Net::of(&key(0).2)]);
        w
    }

    fn udp(k: &Key, outbound: bool, len: usize) -> Vec<u8> {
        let (IpAddr::V4(a), IpAddr::V4(b)) = (k.0, k.2) else { panic!("IPv4") };
        let (src, sport, dst, dport) = if outbound { (a, k.1, b, k.3) } else { (b, k.3, a, k.1) };
        let total = 28 + len;
        let mut p = vec![0u8; total];
        p[0] = 0x45;
        p[2..4].copy_from_slice(&(total as u16).to_be_bytes());
        p[8] = 64;
        p[9] = 17;
        p[12..16].copy_from_slice(&src.octets());
        p[16..20].copy_from_slice(&dst.octets());
        p[20..22].copy_from_slice(&sport.to_be_bytes());
        p[22..24].copy_from_slice(&dport.to_be_bytes());
        p[24..26].copy_from_slice(&((8 + len) as u16).to_be_bytes());
        p
    }

    fn tcp(k: &Key, flags: u8, ack: u32) -> Vec<u8> {
        let (IpAddr::V4(a), IpAddr::V4(b)) = (k.0, k.2) else { panic!("IPv4") };
        let mut p = vec![0u8; 40];
        p[0] = 0x45;
        p[2..4].copy_from_slice(&40u16.to_be_bytes());
        p[8] = 64;
        p[9] = 6;
        p[12..16].copy_from_slice(&a.octets());
        p[16..20].copy_from_slice(&b.octets());
        p[20..22].copy_from_slice(&k.1.to_be_bytes());
        p[22..24].copy_from_slice(&k.3.to_be_bytes());
        p[28..32].copy_from_slice(&ack.to_be_bytes());
        p[32] = 0x50;
        p[33] = flags;
        p
    }

    fn ticks(w: &Shared, to: u64) {
        let mut at = w.lock().ticked.unwrap_or(to);
        while at + SECOND < to {
            at += SECOND;
            w.tick(at);
        }
        w.tick(to);
    }

    fn down(w: &Shared, k: &Key, from: u64, n: u64) -> u64 {
        for i in 0..n {
            w.feed(&udp(k, false, 1200), false, from + i * 1000);
        }
        from + n.saturating_sub(1) * 1000
    }

    fn knock(w: &Shared, k: &Key, from: u64, after_ms: &[u64]) -> u64 {
        for ms in after_ms {
            w.feed(&udp(k, true, 1200), true, from + ms * 1000);
        }
        from + after_ms.last().unwrap() * 1000
    }

    const PROBES: [u64; 5] = [200, 500, 1100, 2300, 4700];

    #[test]
    fn server_that_stops_answering_is_noticed_once() {
        let w = watch();
        let k = key(50001);
        w.begin(k, Some("quic-general"), SECOND);
        let end = down(&w, &k, 2 * SECOND, 20);
        let last = knock(&w, &k, end, &PROBES);
        w.tick(last);
        assert_eq!(w.totals().cut, 0, "пока не известно, работает ли сеть");
        w.alive.store(last, Ordering::Relaxed);
        w.tick(last + SECOND);
        w.tick(last + 2 * SECOND);
        let t = w.totals();
        assert_eq!((t.conns, t.late, t.cut, t.unsure, t.back, t.got), (1, 0, 1, 0, 0, 24_000));
        let notes = w.take_notes();
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains(HOST) && notes[0].contains("получено 23 КБ (пакетов 20), приём quic-general"), "{}", notes[0]);
        down(&w, &k, last + 3 * SECOND, 1);
        assert_eq!(w.totals().back, 1);
        assert!(w.take_notes()[0].contains("снова отвечает через 7,5 с"));
        assert!(w.take_line().unwrap().contains("сервер замолчал 1 раз (потом ответил 1)"));
        assert_eq!(w.take_line(), None);
        let v: String = w.json();
        assert!(v.starts_with("\"qwatch\":[\"наблюдение за видео") && v.ends_with("],") && v.matches(HOST).count() == 2);
    }

    #[test]
    fn pause_acks_burst_and_close_are_not_a_stop() {
        let w = watch();
        let k = key(50002);
        w.begin(k, Some("quic-general"), SECOND);
        let mut at = down(&w, &k, 2 * SECOND, 50);
        w.alive.store(u64::MAX, Ordering::Relaxed);
        w.feed(&udp(&k, true, 40), true, at + 25_000);
        ticks(&w, at + 8 * SECOND);
        at = down(&w, &k, at + 8 * SECOND, 5);
        let burst: Vec<u64> = (150..170).collect();
        knock(&w, &k, at, &burst);
        ticks(&w, at + SECOND);
        at = down(&w, &k, at + SECOND, 5);
        for _ in 0..5 {
            at = knock(&w, &k, at, &[900]);
            ticks(&w, at);
            at = down(&w, &k, at + 50_000, 1);
        }
        knock(&w, &k, at, &[300, 420]);
        ticks(&w, at + 30 * SECOND);
        let t = w.totals();
        assert_eq!((t.cut, t.unsure, t.idle, t.short), (0, 0, 0, 0));
        assert!(w.take_notes().is_empty());
    }

    #[test]
    fn each_sign_of_a_stop_is_needed() {
        for (port, sent, why) in [
            (50021, vec![200, 500, 900], "слишком быстро"),
            (50022, vec![200, 210, 220, 2700, 2710, 2720], "только две порции"),
            (50023, vec![25, 1000, 2050], "первое — обычное подтверждение"),
        ] {
            let w = watch();
            let k = key(port);
            w.begin(k, Some("quic-general"), SECOND);
            let end = down(&w, &k, 2 * SECOND, 5);
            w.alive.store(u64::MAX, Ordering::Relaxed);
            knock(&w, &k, end, &sent);
            ticks(&w, end + 30 * SECOND);
            assert_eq!(w.totals().cut, 0, "{why}");
        }
    }

    #[test]
    fn lost_network_idle_connection_and_short_gap_are_kept_apart() {
        let w = watch();
        let k = key(50003);
        w.begin(k, Some("quic-general"), SECOND);
        let end = down(&w, &k, 2 * SECOND, 3);
        let last = knock(&w, &k, end, &PROBES);
        ticks(&w, last);
        let now = last + UNSURE + SECOND;
        ticks(&w, now);
        assert_eq!((w.totals().cut, w.totals().unsure), (0, 1));
        let k = key(50004);
        w.begin(k, Some("quic-general"), now);
        let end = down(&w, &k, now, 3) + IDLE;
        w.alive.store(u64::MAX, Ordering::Relaxed);
        ticks(&w, end);
        let last = knock(&w, &k, end, &PROBES);
        ticks(&w, last + SECOND);
        assert_eq!((w.totals().cut, w.totals().idle), (0, 1));
        let k = key(50005);
        let last = last + SECOND;
        w.begin(k, Some("quic-general"), last);
        let end = down(&w, &k, last, 3);
        let last = knock(&w, &k, end, &PROBES);
        down(&w, &k, last + 1000, 1);
        ticks(&w, last + SECOND);
        assert_eq!((w.totals().cut, w.totals().short, w.totals().back), (0, 1, 0));
    }

    #[test]
    fn sleep_network_change_and_warp_reset_the_silence() {
        let w = watch();
        w.set_network(&net("192.168.1.10"));
        w.alive.store(u64::MAX, Ordering::Relaxed);
        let k = key(50006);
        w.begin(k, Some("quic-general"), SECOND);
        let end = down(&w, &k, 2 * SECOND, 3);
        w.tick(end);
        let last = knock(&w, &k, end, &PROBES);
        w.tick(last);
        assert_eq!(w.totals().cut, 0, "компьютер спал");
        let end = down(&w, &k, last + SECOND, 3);
        let last = knock(&w, &k, end, &PROBES);
        w.set_network(&net("192.168.2.10"));
        ticks(&w, last);
        assert_eq!(w.totals().cut, 0, "сменилась сеть");
        let mut warp = net("192.168.2.10");
        warp.tunnel.insert("172.16.0.2".parse().unwrap());
        w.set_network(&warp);
        let before = w.totals().got;
        let end = down(&w, &k, last + SECOND, 3);
        knock(&w, &k, end, &PROBES);
        w.begin(key(50007), Some("quic-general"), end);
        assert_eq!((w.totals().got, w.totals().conns), (before, 1), "через WARP не смотрим");
        w.set_network(&net("192.168.2.10"));
        down(&w, &k, end + 9 * SECOND, 1);
        assert_eq!(w.totals().got, before + 1200);
    }

    #[test]
    fn only_video_servers_and_handled_programs_count() {
        let w = watch();
        let mut other = key(50008);
        other.2 = "173.194.0.2".parse().unwrap();
        down(&w, &other, SECOND, 5);
        w.feed(&tcp(&other, 0x10, 1), true, SECOND);
        w.feed(&tcp(&other, 0x10, 9000), true, SECOND);
        let k = key(50009);
        w.begin(k, None, SECOND);
        down(&w, &k, SECOND, 5);
        assert_eq!((w.totals().got, w.totals().conns, w.totals().late, w.totals().tcp_got), (0, 0, 0, 0));
        let moved = key(50010);
        down(&w, &moved, SECOND, 5);
        assert_eq!((w.totals().late, w.totals().got), (1, 6000), "соединение сменило порт, начала не видно");
        let early = key(50011);
        w.feed(&udp(&early, true, 1200), true, SECOND);
        assert_eq!(w.totals().late, 2);
        w.begin(early, Some("quic-general"), SECOND);
        assert_eq!((w.totals().late, w.totals().conns), (1, 1), "начало увидели чуть раньше движка");
    }

    #[test]
    fn both_kinds_of_video_names_are_known_and_a_long_pause_is_not_a_new_connection() {
        assert!(is_server("rr1---sn-test.googlevideo.com") && is_server("rr4---sn-test.c.youtube.com"));
        for h in ["redirector.googlevideo.com", "redirector.c.youtube.com", "www.youtube.com", "rr4---sn-test.youtube.com.example"] {
            assert!(!is_server(h), "{h}");
        }
        let w = watch();
        let k = key(50016);
        w.begin(k, Some("quic-general"), SECOND);
        let end = down(&w, &k, SECOND, 5);
        ticks(&w, end + 300 * SECOND);
        down(&w, &k, end + 300 * SECOND, 5);
        assert_eq!((w.totals().conns, w.totals().late, w.totals().got), (1, 0, 12_000));
    }

    #[test]
    fn tcp_data_is_counted_by_acknowledgements() {
        let w = watch();
        let k = key(50012);
        let start = u32::MAX - 500;
        w.feed(&tcp(&k, 0x02, 0), true, SECOND);
        w.feed(&tcp(&k, 0x10, start), true, SECOND);
        w.feed(&tcp(&k, 0x10, start.wrapping_add(900)), true, SECOND);
        assert_eq!((w.totals().tcp, w.totals().tcp_got), (0, 900));
        for ack in [BIG as u32, BIG as u32, 1200] {
            w.feed(&tcp(&k, 0x10, start.wrapping_add(ack)), true, SECOND);
        }
        assert_eq!((w.totals().tcp, w.totals().tcp_big, w.totals().tcp_got), (1, 1, BIG), "повторы и старые подтверждения не считаются");
        w.feed(&tcp(&k, 0x14, start.wrapping_add(BIG as u32 + 5000)), true, SECOND);
        w.feed(&tcp(&k, 0x02, 0), true, SECOND);
        w.feed(&tcp(&k, 0x10, 77), true, SECOND);
        assert_eq!(w.totals().tcp_got, BIG, "сброс и новое соединение не добавляют данных");
    }

    #[test]
    fn speed_is_measured_only_while_data_keeps_coming() {
        let w = watch();
        let k = key(50013);
        w.begin(k, Some("quic-general"), 0);
        for sec in 0..12 {
            for i in 0..50 {
                w.feed(&udp(&k, false, 1250), false, sec * SECOND + i * 20_000);
            }
        }
        let t = w.totals();
        assert_eq!((t.paces, t.slow, t.pace_min, t.pace_max), (1, 1, 500, 500));
        let k = key(50014);
        w.begin(k, Some("quic-general"), 0);
        for sec in (0..60).filter(|s| s % 5 != 4) {
            down(&w, &k, sec * SECOND, 100);
        }
        assert_eq!(w.totals().paces, 1, "загрузка с паузами скорость не показывает");
    }

    #[test]
    fn filter_fits_and_old_networks_leave_first() {
        assert_eq!(filter(&[]), None);
        let lib = Lib::load(std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../../bin"))).unwrap();
        let v4: Vec<Net> = (0..MAX_NETS as u8).map(|i| Net::of(&IpAddr::V4(Ipv4Addr::new(173, 194, i, 7)))).collect();
        let v6: Vec<Net> = (0..MAX_NETS as u16).map(|i| Net::of(&IpAddr::V6(Ipv6Addr::new(0x2a00, 0x1450, 0x4010, i, 0, 0, 0, 7)))).collect();
        for nets in [&v4, &v6] {
            lib.check(&filter(nets).unwrap(), windivert::LAYER_NETWORK).unwrap();
        }
        let w = Shared::default();
        for i in 0..=MAX_NETS as u8 {
            w.learn(HOST, IpAddr::V4(Ipv4Addr::new(173, 194, i, 7)), i as u64);
        }
        let (version, nets) = w.wait(None, Duration::ZERO);
        assert_eq!((nets.len(), nets.contains(&v4[0]), nets.contains(&v4[1])), (MAX_NETS, false, true));
        w.learn(HOST, IpAddr::V4(Ipv4Addr::new(173, 194, 5, 200)), 99);
        assert_eq!(w.wait(None, Duration::ZERO).0, version, "сосед по сети не открывает перехват заново");
    }

    #[test]
    #[ignore]
    fn cost_of_one_packet() {
        let w = watch();
        let k = key(50015);
        w.begin(k, Some("quic-general"), 0);
        let (a, b) = (udp(&k, false, 1250), udp(&k, true, 40));
        let n = 1_000_000u64;
        let began = Instant::now();
        for i in 0..n {
            let out = i % 3 == 0;
            w.feed(if out { &b } else { &a }, out, i * 100);
            w.lock().totals.cost_ns += 1;
        }
        println!("{:.3} мкс на пакет", began.elapsed().as_secs_f64() * 1e6 / n as f64);
    }
}
