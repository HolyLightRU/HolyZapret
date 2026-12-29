use crate::desync::Config;
use crate::flows::{Action, Decision, Engine, QuicCfg};
use crate::gateway::{self, Side};
use crate::run::{self, Args, Log};
use crate::tunnel::{Adapter, Network};
use crate::windivert::{self, Address, Handle, Lib};
use crate::{packet, sys, tunnel};
use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::net::{IpAddr, Ipv4Addr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const LOOK_EVERY: Duration = Duration::from_secs(2);
const POLL: Duration = Duration::from_millis(100);
const KEEP: Duration = Duration::from_secs(120);
const GUEST_KEEP: Duration = Duration::from_secs(300);
const MAX_LINKS: usize = 4096;
const MAX_OUTSIDE: usize = 16;
const UDP_WAIT: Duration = Duration::from_millis(2);
const SAME_LIMIT: u32 = 2000;
const ICS_ADDRESS: Ipv4Addr = Ipv4Addr::new(192, 168, 137, 1);

type Inside = (Ipv4Addr, u8);

static INSIDE: RwLock<Vec<Inside>> = RwLock::new(Vec::new());

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Place {
    pub inside: Vec<Inside>,
    pub outside: Vec<Ipv4Addr>,
}

impl Place {
    fn ready(&self) -> bool {
        !self.inside.is_empty() && !self.outside.is_empty()
    }
}

fn is_hotspot(a: &Adapter, ip: Ipv4Addr) -> bool {
    let direct = [&a.name, &a.about].iter().any(|t| {
        let t: String = t.to_lowercase().chars().filter(|c| c.is_alphanumeric()).collect();
        t.contains("wifidirect")
    });
    ip == ICS_ADDRESS || (direct && ip.is_private())
}

pub fn place(adapters: &[Adapter]) -> Place {
    let mut p = Place::default();
    for a in adapters {
        let v4 = a.ips.iter().filter_map(|(ip, prefix)| match ip {
            IpAddr::V4(v) if !v.is_loopback() && !v.is_link_local() && !v.is_unspecified() => Some((*v, *prefix)),
            _ => None,
        });
        for (ip, prefix) in v4 {
            if is_hotspot(a, ip) && (8..=30).contains(&prefix) {
                p.inside.push((ip, prefix));
            } else if !tunnel::is_warp(&a.name, &a.about) {
                p.outside.push(ip);
            }
        }
    }
    p.inside.sort();
    p.outside.sort();
    p.outside.dedup();
    p.outside.truncate(MAX_OUTSIDE);
    p
}

pub fn look() -> Option<Place> {
    let p = place(&tunnel::adapters()?);
    if let Ok(mut v) = INSIDE.write() {
        if *v != p.inside {
            v.clone_from(&p.inside);
        }
    }
    Some(p)
}

fn range((ip, prefix): Inside) -> (Ipv4Addr, Ipv4Addr) {
    let mask = u32::MAX << (32 - prefix.clamp(1, 32) as u32);
    let net = u32::from(ip) & mask;
    (Ipv4Addr::from(net), Ipv4Addr::from(net | !mask))
}

fn within(list: &[Inside], ip: Ipv4Addr) -> bool {
    list.iter().any(|i| {
        let (a, b) = range(*i);
        (a..=b).contains(&ip)
    })
}

pub fn from_guest(raw: &[u8]) -> bool {
    let Some(src) = v4(raw).map(|(src, _)| src) else { return false };
    INSIDE.read().is_ok_and(|v| within(&v, src))
}

fn v4(raw: &[u8]) -> Option<(Ipv4Addr, Ipv4Addr)> {
    if raw.len() < 20 || raw[0] >> 4 != 4 {
        return None;
    }
    Some((Ipv4Addr::new(raw[12], raw[13], raw[14], raw[15]), Ipv4Addr::new(raw[16], raw[17], raw[18], raw[19])))
}

pub fn outer_filter(place: &Place, what: &str) -> String {
    let src: Vec<String> = place.outside.iter().map(|ip| format!("ip.SrcAddr == {ip}")).collect();
    format!("ip and ({}) and {what}", src.join(" or "))
}

pub fn watch_filter(place: &Place, quic: bool) -> String {
    let side = |field: &str| {
        let v: Vec<String> = place
            .inside
            .iter()
            .map(|i| {
                let (a, b) = range(*i);
                format!("({field} >= {a} and {field} <= {b})")
            })
            .collect();
        v.join(" or ")
    };
    let start = if quic { format!("((tcp and tcp.Syn and !tcp.Ack) or {})", run::QUIC_WHAT) } else { "(tcp and tcp.Syn and !tcp.Ack)".to_string() };
    format!("ip and ((({}) and {start}) or (({}) and {}))", side("ip.SrcAddr"), side("ip.DstAddr"), run::inbound_what(quic))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Point {
    ip: Ipv4Addr,
    port: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Server {
    udp: bool,
    at: Point,
}

struct Ends {
    src: Point,
    dst: Point,
    udp: bool,
    mark: Option<u64>,
}

fn ends(raw: &[u8]) -> Option<Ends> {
    let (src, dst) = v4(raw)?;
    let udp = packet::is_udp(raw);
    let (sport, dport, mark) = if udp {
        let u = packet::parse_udp(raw)?;
        let mut h = DefaultHasher::new();
        u.payload().hash(&mut h);
        (u.sport, u.dport, (u.dport == 443).then(|| h.finish()))
    } else {
        let t = packet::parse(raw)?;
        (t.sport, t.dport, (t.flags & 0x12 == 0x02).then_some(t.seq as u64))
    };
    Some(Ends { src: Point { ip: src, port: sport }, dst: Point { ip: dst, port: dport }, udp, mark })
}

#[derive(Default)]
struct Links {
    before: HashMap<(Server, u64), (Point, Instant)>,
    after: HashMap<(Server, u64), (Point, Instant)>,
    device: HashMap<(Point, Server), (Point, Instant)>,
    outer: HashMap<(Point, Server), (Point, Instant)>,
    seen: HashMap<Ipv4Addr, Instant>,
}

fn trim<K: Eq + Hash, V>(map: &mut HashMap<K, (V, Instant)>, now: Instant) {
    if map.len() >= MAX_LINKS {
        map.retain(|_, (_, at)| now.saturating_duration_since(*at) < KEEP);
        if map.len() >= MAX_LINKS {
            map.clear();
        }
    }
}

impl Links {
    fn bind(&mut self, server: Server, device: Point, outer: Point, now: Instant) {
        trim(&mut self.device, now);
        trim(&mut self.outer, now);
        self.device.insert((outer, server), (device, now));
        self.outer.insert((device, server), (outer, now));
    }

    fn expire(&mut self, now: Instant) {
        let fresh = |at: &Instant| now.saturating_duration_since(*at) < KEEP;
        self.before.retain(|_, (_, at)| fresh(at));
        self.after.retain(|_, (_, at)| fresh(at));
        self.device.retain(|_, (_, at)| fresh(at));
        self.outer.retain(|_, (_, at)| fresh(at));
        self.seen.retain(|_, at| now.saturating_duration_since(*at) < GUEST_KEEP);
    }
}

#[derive(Default)]
pub struct Guests {
    links: Mutex<Links>,
    bound: Condvar,
    named: AtomicU64,
    unnamed: AtomicU64,
}

impl Guests {
    fn before_nat(&self, e: &Ends, now: Instant) {
        let Ok(mut l) = self.links.lock() else { return };
        l.seen.insert(e.src.ip, now);
        let Some(mark) = e.mark else { return };
        let server = Server { udp: e.udp, at: e.dst };
        match l.after.remove(&(server, mark)) {
            Some((outer, _)) => {
                l.bind(server, e.src, outer, now);
                self.bound.notify_all();
            }
            None => {
                trim(&mut l.before, now);
                l.before.insert((server, mark), (e.src, now));
            }
        }
    }

    fn after_nat(&self, e: &Ends, now: Instant) {
        let Some(mark) = e.mark else { return };
        let Ok(mut l) = self.links.lock() else { return };
        let server = Server { udp: e.udp, at: e.dst };
        if e.udp && l.device.contains_key(&(e.src, server)) {
            return;
        }
        if let Some((device, _)) = l.before.remove(&(server, mark)) {
            l.bind(server, device, e.src, now);
            return;
        }
        trim(&mut l.after, now);
        l.after.insert((server, mark), (e.src, now));
        if e.udp {
            let key = (e.src, server);
            let _ = self.bound.wait_timeout_while(l, UDP_WAIT, |l| !l.device.contains_key(&key));
        }
    }

    fn device(&self, src: IpAddr, sport: u16, dst: IpAddr, dport: u16, udp: bool) -> Option<IpAddr> {
        let (IpAddr::V4(src), IpAddr::V4(dst)) = (src, dst) else { return None };
        let key = (Point { ip: src, port: sport }, Server { udp, at: Point { ip: dst, port: dport } });
        self.links.lock().ok()?.device.get(&key).map(|(p, _)| IpAddr::V4(p.ip))
    }

    fn name(&self, src: IpAddr, sport: u16, dst: IpAddr, dport: u16, udp: bool) -> Option<IpAddr> {
        let found = self.device(src, sport, dst, dport, udp);
        let count = if found.is_some() { &self.named } else { &self.unnamed };
        count.fetch_add(1, Ordering::Relaxed);
        found
    }

    fn reply(&self, raw: &[u8], e: &Ends) -> Option<Vec<u8>> {
        let key = (e.dst, Server { udp: e.udp, at: e.src });
        let outer = self.links.lock().ok()?.outer.get(&key)?.0;
        let mut p = raw.to_vec();
        let port = (p[0] & 0x0F) as usize * 4 + 2;
        p[16..20].copy_from_slice(&outer.ip.octets());
        p.get_mut(port..port + 2)?.copy_from_slice(&outer.port.to_be_bytes());
        Some(p)
    }

    fn list(&self, now: Instant) -> Vec<(Ipv4Addr, u64)> {
        let mut v: Vec<(Ipv4Addr, u64)> =
            self.links.lock().map(|l| l.seen.iter().map(|(ip, at)| (*ip, now.saturating_duration_since(*at).as_secs())).collect()).unwrap_or_default();
        v.retain(|(_, ago)| *ago < GUEST_KEEP.as_secs());
        v.sort();
        v
    }
}

struct Repeats {
    since: Instant,
    seen: HashMap<u64, u32>,
}

impl Repeats {
    fn new(now: Instant) -> Repeats {
        Repeats { since: now, seen: HashMap::new() }
    }

    fn looped(&mut self, raw: &[u8], now: Instant) -> bool {
        if now.saturating_duration_since(self.since) >= Duration::from_secs(1) {
            self.since = now;
            self.seen.clear();
        }
        let mut h = DefaultHasher::new();
        raw.get(..8).hash(&mut h);
        raw.get(12..).hash(&mut h);
        let n = self.seen.entry(h.finish()).or_default();
        *n += 1;
        *n >= SAME_LIMIT
    }
}

#[derive(Default)]
struct Counts {
    caught: AtomicU64,
    failed: AtomicU64,
    replies: AtomicU64,
    local: AtomicU64,
    ttl: AtomicU64,
    local_ttl: AtomicU64,
}

fn syn_ack_ttl(raw: &[u8]) -> Option<u64> {
    packet::parse(raw).filter(|t| t.flags & 0x12 == 0x12).map(|t| t.ttl as u64)
}

#[derive(Default)]
struct State {
    place: Place,
    open: bool,
    looped: bool,
    error: Option<String>,
}

pub struct Hotspot {
    engine: Mutex<Engine<Address>>,
    guests: Arc<Guests>,
    handle: Mutex<Option<Arc<Handle>>>,
    state: Mutex<State>,
    counts: Counts,
    thread: Mutex<Option<JoinHandle<()>>>,
}

struct Setup {
    lib: Lib,
    priority: i16,
    quic: bool,
    what: String,
}

struct Open {
    place: Place,
    handle: Arc<Handle>,
    watch: Arc<Handle>,
    threads: Vec<JoinHandle<()>>,
}

pub fn start(args: &Args, lib: &Lib, cfg: Config, quic: Option<QuicCfg>, ended: &Arc<AtomicBool>, log: &Arc<Log>) -> Arc<Hotspot> {
    let guests = Arc::new(Guests::default());
    let mut eng = Engine::new(cfg, run::forward_lists(args), Box::new(sys::random)).with_clock(sys::clock).with_mode(gateway::mode_for(&args.experiment));
    if let Some(q) = quic {
        eng = eng.with_quic(q);
    }
    let names = guests.clone();
    eng = eng.with_devices(Box::new(move |src, sport, dst, dport, udp| names.name(src, sport, dst, dport, udp)));
    eng.verbose = args.verbose;
    eng.track = args.live.is_some();
    if let Some(p) = args.memory.as_deref() {
        eng.load_memory(&std::fs::read_to_string(p).unwrap_or_default());
    }
    let spot = Arc::new(Hotspot {
        engine: Mutex::new(eng),
        guests,
        handle: Mutex::new(None),
        state: Mutex::new(State::default()),
        counts: Counts::default(),
        thread: Mutex::new(None),
    });
    let setup = Setup { lib: *lib, priority: args.priority, quic: args.quic.is_some(), what: run::public_v4(args) };
    let (me, ended, log) = (spot.clone(), ended.clone(), log.clone());
    let t = std::thread::spawn(move || me.supervise(&setup, &ended, &log));
    if let Ok(mut v) = spot.thread.lock() {
        *v = Some(t);
    }
    spot
}

impl Hotspot {
    fn supervise(self: &Arc<Self>, setup: &Setup, ended: &AtomicBool, log: &Arc<Log>) {
        log.line("хот-спот: жду, пока в Windows включат мобильный хот-спот");
        let mut open: Option<Open> = None;
        let mut looked: Option<Instant> = None;
        while !ended.load(Ordering::SeqCst) && !sys::stopping() {
            std::thread::sleep(POLL);
            let looped = self.state.lock().is_ok_and(|s| s.looped);
            if looped && open.is_some() {
                self.close(open.take(), log);
            }
            if looked.is_some_and(|at| at.elapsed() < LOOK_EVERY) {
                continue;
            }
            looked = Some(Instant::now());
            if let Ok(mut l) = self.guests.links.lock() {
                l.expire(Instant::now());
            }
            let Some(place) = look() else { continue };
            let want = (place.ready() && !looped).then(|| place.clone());
            if let Ok(mut s) = self.state.lock() {
                s.place = place;
            }
            if open.as_ref().map(|o| &o.place) == want.as_ref() {
                continue;
            }
            self.close(open.take(), log);
            let Some(place) = want else { continue };
            match self.open(setup, place, log) {
                Ok(o) => {
                    log.line(&format!("хот-спот включён ({}): обхожу блокировки для подключённых устройств", o.place.inside[0].0));
                    self.set_state(true, None);
                    open = Some(o);
                }
                Err(e) => {
                    let known = self.state.lock().is_ok_and(|s| s.error.as_ref() == Some(&e));
                    if !known {
                        log.line(&format!("хот-спот: перехват не открылся: {e}"));
                    }
                    self.set_state(false, Some(e));
                }
            }
        }
        self.close(open.take(), log);
    }

    fn set_state(&self, open: bool, error: Option<String>) {
        if let Ok(mut s) = self.state.lock() {
            s.open = open;
            s.error = error;
        }
    }

    fn open(self: &Arc<Self>, setup: &Setup, place: Place, log: &Arc<Log>) -> Result<Open, String> {
        let sniff = windivert::FLAG_SNIFF | windivert::FLAG_RECV_ONLY;
        let watch = Arc::new(setup.lib.open(&watch_filter(&place, setup.quic), windivert::LAYER_NETWORK_FORWARD, setup.priority, sniff)?);
        let handle = Arc::new(setup.lib.open(&outer_filter(&place, &setup.what), windivert::LAYER_NETWORK_FORWARD, setup.priority, 0)?);
        if let Ok(mut h) = self.handle.lock() {
            *h = Some(handle.clone());
        }
        let mut threads = Vec::new();
        let (me, w, inside) = (self.clone(), watch.clone(), place.inside.clone());
        threads.push(std::thread::spawn(move || {
            let mut buf = vec![0u8; windivert::MAX_PACKET];
            while let Some((len, _)) = w.recv(&mut buf) {
                me.noticed(&buf[..len], &inside);
            }
        }));
        let (me, h, log) = (self.clone(), handle.clone(), log.clone());
        threads.push(std::thread::spawn(move || {
            let mut buf = vec![0u8; windivert::MAX_PACKET];
            let mut repeats = Repeats::new(Instant::now());
            while let Some((len, addr)) = h.recv(&mut buf) {
                let raw = &buf[..len];
                let now = Instant::now();
                me.counts.caught.fetch_add(1, Ordering::Relaxed);
                if repeats.looped(raw, now) {
                    log.line("хот-спот: один и тот же пакет вернулся слишком много раз, обход для хот-спота выключен до перезапуска защиты");
                    if let Ok(mut s) = me.state.lock() {
                        s.looped = true;
                    }
                    h.shutter().shutdown();
                    break;
                }
                if let Some(e) = ends(raw) {
                    me.guests.after_nat(&e, now);
                }
                let act = me.engine.lock().map(|mut e| e.handle(raw, addr, now)).unwrap_or(Action::Pass);
                match act {
                    Action::Pass => me.send(&h, vec![(raw.to_vec(), addr)], false),
                    Action::Send(out) => me.send(&h, out, true),
                    Action::Hold | Action::Drop | Action::Reject(..) => {}
                }
            }
        }));
        Ok(Open { place, handle, watch, threads })
    }

    fn noticed(&self, raw: &[u8], inside: &[Inside]) {
        let Some(e) = ends(raw) else { return };
        if within(inside, e.src.ip) {
            self.guests.before_nat(&e, Instant::now());
            return;
        }
        let Some(p) = self.guests.reply(raw, &e) else { return };
        self.counts.replies.fetch_add(1, Ordering::Relaxed);
        if let Some(ttl) = syn_ack_ttl(raw) {
            self.counts.ttl.store(ttl, Ordering::Relaxed);
        }
        if self.counts.local.load(Ordering::Relaxed) > 0 {
            return;
        }
        if let Ok(mut eng) = self.engine.lock() {
            eng.observe(&p, Instant::now());
        }
    }

    pub fn observe(&self, raw: &[u8]) {
        if !self.state.lock().is_ok_and(|s| s.open) {
            return;
        }
        let Some(e) = ends(raw) else { return };
        let (src, dst) = (IpAddr::V4(e.dst.ip), IpAddr::V4(e.src.ip));
        if self.guests.device(src, e.dst.port, dst, e.src.port, e.udp).is_some() {
            self.counts.local.fetch_add(1, Ordering::Relaxed);
            if let Some(ttl) = syn_ack_ttl(raw) {
                self.counts.local_ttl.store(ttl, Ordering::Relaxed);
            }
            if let Ok(mut eng) = self.engine.lock() {
                eng.observe(raw, Instant::now());
            }
        }
    }

    fn send(&self, h: &Handle, out: Vec<(Vec<u8>, Address)>, built: bool) {
        for (mut p, mut a) in out {
            packet::raise_ttl(&mut p);
            a.bits |= 1 << 21;
            let ok = if built { h.send_built(&p, &a) } else { h.send(&p, &a) };
            if !ok {
                self.counts.failed.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    fn close(&self, open: Option<Open>, log: &Log) {
        let Some(o) = open else { return };
        o.handle.shutter().no_more();
        o.watch.shutter().no_more();
        for t in o.threads {
            let _ = t.join();
        }
        let rest = self.engine.lock().map(|mut e| e.drain()).unwrap_or_default();
        self.send(&o.handle, rest, true);
        if let Ok(mut h) = self.handle.lock() {
            *h = None;
        }
        self.set_state(false, None);
        log.line("хот-спот: перехват закрыт");
    }

    pub fn json(&self) -> String {
        let Ok(s) = self.state.lock() else { return String::new() };
        let guests: Vec<String> = self.guests.list(Instant::now()).iter().map(|(ip, ago)| format!("{{\"ip\":\"{ip}\",\"ago\":{ago}}}")).collect();
        format!(
            "\"hotspot\":{{\"found\":{},\"open\":{},\"looped\":{},\"address\":\"{}\",\"error\":{},\"failed\":{},\"guests\":[{}]}},",
            !s.place.inside.is_empty(),
            s.open,
            s.looped,
            s.place.inside.first().map(|(ip, _)| ip.to_string()).unwrap_or_default(),
            run::opt(&s.error),
            self.counts.failed.load(Ordering::Relaxed),
            guests.join(",")
        )
    }
}

impl Side for Hotspot {
    fn tick(&self, log: &Log) {
        let (out, notes) = self.engine.lock().map(|mut e| (e.expire(Instant::now()), std::mem::take(&mut e.notes))).unwrap_or_default();
        let handle = self.handle.lock().ok().and_then(|h| h.clone());
        if let Some(h) = handle {
            self.send(&h, out, true);
        }
        for n in notes {
            log.line(&format!("хот-спот: {n}"));
        }
    }

    fn set_network(&self, net: Network) {
        if let Ok(mut e) = self.engine.lock() {
            e.set_network(net);
        }
    }

    fn totals(&self) -> (u64, u64, u64) {
        self.engine.lock().map(|e| (e.stats.handled, e.stats.answered, e.stats.reset + e.stats.silent)).unwrap_or_default()
    }

    fn take_redeemed(&self) -> Vec<Instant> {
        self.engine.lock().map(|mut e| e.take_redeemed()).unwrap_or_default()
    }

    fn recent(&self) -> VecDeque<Decision> {
        self.engine.lock().map(|e| e.recent.clone()).unwrap_or_default()
    }

    fn stats_line(&self) -> String {
        let s = self.engine.lock().map(|e| run::stats_line(&e.stats, e.flows())).unwrap_or_default();
        let n = |c: &AtomicU64| c.load(Ordering::Relaxed);
        let c = &self.counts;
        format!(
            "хот-спот: {s}; устройств {}, устройство определено {}, не определено {}; перехвачено пакетов {}, не отправлено {}; ответов на слое пересылки {} (TTL последнего SYN-ACK {}), на входящем слое {} (TTL {})",
            self.guests.list(Instant::now()).len(),
            n(&self.guests.named),
            n(&self.guests.unnamed),
            n(&c.caught),
            n(&c.failed),
            n(&c.replies),
            n(&c.ttl),
            n(&c.local),
            n(&c.local_ttl)
        )
    }

    fn finish(&self, log: &Log) {
        let t = self.thread.lock().ok().and_then(|mut t| t.take());
        if let Some(t) = t {
            let _ = t.join();
        }
        log.line(&self.stats_line());
    }
}

#[cfg(test)]
impl Guests {
    pub(crate) fn see_before(&self, raw: &[u8], now: Instant) {
        self.before_nat(&ends(raw).unwrap(), now);
    }

    pub(crate) fn see_after(&self, raw: &[u8], now: Instant) {
        self.after_nat(&ends(raw).unwrap(), now);
    }

    pub(crate) fn see_reply(&self, raw: &[u8]) -> Option<Vec<u8>> {
        self.reply(raw, &ends(raw)?)
    }

    pub(crate) fn lookup(self: &Arc<Self>) -> crate::flows::DeviceLookup {
        let g = self.clone();
        Box::new(move |src, sport, dst, dport, udp| g.device(src, sport, dst, dport, udp))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> Ipv4Addr {
        s.parse().unwrap()
    }

    fn adapter(name: &str, about: &str, ips: &[(&str, u8)]) -> Adapter {
        Adapter { name: name.into(), about: about.into(), ips: ips.iter().map(|(a, p)| (a.parse().unwrap(), *p)).collect(), ..Default::default() }
    }

    fn patched(raw: &[u8], src: (&str, u16), dst: (&str, u16)) -> Vec<u8> {
        let mut p = raw.to_vec();
        p[12..16].copy_from_slice(&ip(src.0).octets());
        p[16..20].copy_from_slice(&ip(dst.0).octets());
        p[20..22].copy_from_slice(&src.1.to_be_bytes());
        p[22..24].copy_from_slice(&dst.1.to_be_bytes());
        packet::fix_checksums(&mut p);
        p
    }

    fn syn(src: (&str, u16), seq: u32) -> Vec<u8> {
        let mut p = patched(&packet::tests::sample_v4(b"", true), src, ("162.159.1.1", 443));
        p[24..28].copy_from_slice(&seq.to_be_bytes());
        p[33] = 0x02;
        packet::fix_checksums(&mut p);
        p
    }

    #[test]
    fn hotspot_is_found_in_any_language_and_warp_is_left_out() {
        let base = vec![
            adapter("Ethernet", "Realtek", &[("192.168.1.10", 24), ("fe80::1", 64)]),
            adapter("CloudflareWARP", "", &[("172.16.0.2", 32)]),
            adapter("Loopback", "", &[("127.0.0.1", 8)]),
            adapter("vEthernet", "Hyper-V Virtual Ethernet Adapter", &[("172.20.0.1", 20)]),
        ];
        let off = place(&base);
        assert!(!off.ready() && off.inside.is_empty());
        assert_eq!(off.outside, vec![ip("172.20.0.1"), ip("192.168.1.10")]);
        for about in ["Microsoft Wi-Fi Direct Virtual Adapter #2", "Виртуальный адаптер Wi-Fi Direct (Майкрософт)"] {
            let mut on = base.clone();
            on.push(adapter("Подключение по локальной сети* 12", about, &[("192.168.50.1", 24)]));
            let p = place(&on);
            assert!(p.ready());
            assert_eq!(p.inside, vec![(ip("192.168.50.1"), 24)]);
            assert!(!p.outside.contains(&ip("192.168.50.1")));
        }
        let mut shared = base.clone();
        shared.push(adapter("Ethernet 2", "Intel", &[("192.168.137.1", 24)]));
        assert_eq!(place(&shared).inside, vec![(ip("192.168.137.1"), 24)]);
        let mut idle = base;
        idle.push(adapter("x", "Microsoft Wi-Fi Direct Virtual Adapter", &[("169.254.10.10", 16)]));
        assert!(!place(&idle).ready());
    }

    #[test]
    fn only_hotspot_addresses_are_inside() {
        let list = [(ip("192.168.137.1"), 24)];
        assert!(within(&list, ip("192.168.137.67")) && within(&list, ip("192.168.137.255")));
        assert!(!within(&list, ip("192.168.136.255")) && !within(&list, ip("192.168.138.0")) && !within(&[], ip("192.168.137.67")));
        assert_eq!(range((ip("10.0.5.1"), 20)), (ip("10.0.0.0"), ip("10.0.15.255")));
    }

    #[test]
    fn lan_gateway_leaves_hotspot_devices_alone() {
        let from = |src: &str| patched(&packet::tests::sample_v4(b"", true), (src, 40000), ("162.159.1.1", 443));
        *INSIDE.write().unwrap() = vec![(ip("10.77.5.1"), 24)];
        assert!(from_guest(&from("10.77.5.20")));
        assert!(!from_guest(&from("10.77.6.20")) && !from_guest(&from("192.168.1.30")) && !from_guest(&[0x45; 10]));
        *INSIDE.write().unwrap() = Vec::new();
        assert!(!from_guest(&from("10.77.5.20")), "хот-спот выключен");
    }

    #[test]
    fn filters_take_packets_after_nat_and_watch_both_sides() {
        let p = Place { inside: vec![(ip("192.168.137.1"), 24)], outside: vec![ip("192.168.1.10"), ip("10.0.0.5")] };
        let f = outer_filter(&p, "tcp");
        assert_eq!(f, "ip and (ip.SrcAddr == 192.168.1.10 or ip.SrcAddr == 10.0.0.5) and tcp");
        let w = watch_filter(&p, true);
        assert!(w.contains("ip.SrcAddr >= 192.168.137.0 and ip.SrcAddr <= 192.168.137.255") && w.contains("ip.DstAddr >= 192.168.137.0"));
        assert!(w.contains("tcp.Syn and !tcp.Ack") && w.contains("udp.DstPort == 443"));
        assert!(!watch_filter(&p, false).contains("udp"));
    }

    #[test]
    fn device_is_found_whichever_side_is_seen_first() {
        let now = Instant::now();
        let server = IpAddr::V4(ip("162.159.1.1"));
        let pc = IpAddr::V4(ip("192.168.1.10"));
        for first_before in [true, false] {
            let g = Guests::default();
            let inner = ends(&syn(("192.168.137.67", 40000), 777)).unwrap();
            let outer = ends(&syn(("192.168.1.10", 61000), 777)).unwrap();
            let other = ends(&syn(("192.168.137.68", 40000), 778)).unwrap();
            g.before_nat(&other, now);
            if first_before {
                g.before_nat(&inner, now);
                g.after_nat(&outer, now);
            } else {
                g.after_nat(&outer, now);
                g.before_nat(&inner, now);
            }
            assert_eq!(g.device(pc, 61000, server, 443, false), Some(IpAddr::V4(ip("192.168.137.67"))));
            assert_eq!(g.device(pc, 61000, server, 443, true), None, "TCP и UDP на одном порту не путаются");
            assert_eq!(g.device(pc, 61001, server, 443, false), None);
            assert_eq!(g.list(now).iter().map(|(ip, _)| ip.to_string()).collect::<Vec<_>>(), ["192.168.137.67", "192.168.137.68"]);
            assert!(g.list(now + GUEST_KEEP).is_empty());
            g.links.lock().unwrap().expire(now + KEEP);
            assert_eq!(g.device(pc, 61000, server, 443, false), None);
        }
    }

    #[test]
    fn quic_waits_a_moment_for_the_other_side() {
        let g = Arc::new(Guests::default());
        let inner = patched(&packet::tests::sample_udp(b"initial-one"), ("192.168.137.67", 5000), ("142.250.1.1", 443));
        let outer = patched(&inner, ("192.168.1.10", 6000), ("142.250.1.1", 443));
        let (a, b) = (ends(&inner).unwrap(), ends(&outer).unwrap());
        let now = Instant::now();
        let late = g.clone();
        let t = std::thread::spawn(move || late.before_nat(&a, now));
        g.after_nat(&b, now);
        t.join().unwrap();
        let found = g.device(IpAddr::V4(b.src.ip), 6000, IpAddr::V4(b.dst.ip), 443, true);
        assert_eq!(found, Some(IpAddr::V4(ip("192.168.137.67"))));
    }

    #[test]
    fn reply_to_the_device_is_matched_to_the_outer_connection() {
        let now = Instant::now();
        let g = Guests::default();
        g.before_nat(&ends(&syn(("192.168.137.67", 40000), 5)).unwrap(), now);
        g.after_nat(&ends(&syn(("192.168.1.10", 61000), 5)).unwrap(), now);
        let raw = patched(&packet::tests::sample_v4(b"\x16\x03\x03\x00\x05\x02", true), ("162.159.1.1", 443), ("192.168.137.67", 40000));
        let p = g.reply(&raw, &ends(&raw).unwrap()).unwrap();
        let t = packet::parse(&p).unwrap();
        assert_eq!((t.dst, t.dport, t.sport), (IpAddr::V4(ip("192.168.1.10")), 61000, 443));
        assert_eq!(t.payload(), packet::parse(&raw).unwrap().payload());
        let foreign = patched(&raw, ("162.159.1.1", 443), ("192.168.137.68", 40000));
        assert!(g.reply(&foreign, &ends(&foreign).unwrap()).is_none());
    }

    #[test]
    fn only_the_same_packet_again_and_again_is_a_loop() {
        let now = Instant::now();
        let mut r = Repeats::new(now);
        let base = packet::tests::sample_v4(&[7; 1200], true);
        for i in 0..20_000u32 {
            let mut p = base.clone();
            p[24..28].copy_from_slice(&(0x4000_0000 + i).to_be_bytes());
            assert!(!r.looped(&p, now), "быстрая отправка файла — не петля");
        }
        let mut same = base.clone();
        assert!((1..SAME_LIMIT).all(|i| {
            same[8] = i as u8;
            same[10] = i as u8;
            !r.looped(&same, now)
        }));
        assert!(r.looped(&same, now), "другой TTL не мешает узнать пакет");
        assert!(!r.looped(&same, now + Duration::from_secs(1)));
    }

    #[test]
    fn only_syn_ack_gives_the_distance() {
        let mut p = syn(("192.168.1.10", 61000), 5);
        assert_eq!(syn_ack_ttl(&p), None);
        p[33] = 0x12;
        p[8] = 59;
        assert_eq!(syn_ack_ttl(&p), Some(59));
        assert_eq!(syn_ack_ttl(&packet::tests::sample_udp(b"x")), None);
    }

    #[test]
    fn links_do_not_grow_without_limit() {
        let now = Instant::now();
        let g = Guests::default();
        for i in 0..(MAX_LINKS as u32 * 2 + 10) {
            g.before_nat(&ends(&syn(("192.168.137.67", 40000), i)).unwrap(), now);
        }
        assert!(g.links.lock().unwrap().before.len() <= MAX_LINKS);
    }
}
