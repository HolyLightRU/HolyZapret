use crate::desync::{self, Technique};
use crate::meter::{Clock, Lat};
use crate::packet::{self, Tcp};
use crate::run::Log;
use crate::windivert::{self, Address, Handle, Lib};
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

pub const MAX_IPS: usize = 64;
pub const IP_KEEP: Duration = Duration::from_secs(3 * 24 * 3600);
pub const FILE: &str = "rayoflight-video.txt";
pub const HOLD: Duration = Duration::from_millis(500);
pub const AGAIN: Duration = Duration::from_secs(10);
pub const MAX_RESETS: u32 = 6;
pub const LEFT_WAIT: Duration = Duration::from_secs(5);
const MAX_JUMP: u32 = 0x4000_0000;
pub const FLOW_IDLE: Duration = Duration::from_secs(30 * 60);
pub const FIN_KEEP: Duration = Duration::from_secs(120);
pub const ANSWER_BYTES: u32 = 1000;
pub const ARM_WAIT: Duration = Duration::from_millis(100);
pub const ON_KEEP: Duration = Duration::from_secs(24 * 3600);
pub const AUTO: &str = "auto";
const MAX_FLOWS: usize = 4096;
const SCALE: u8 = 1;
const SMALL: u16 = 1;
const SYN: u8 = 0x02;
const FIN: u8 = 0x01;
const RST: u8 = 0x04;

pub type Key = (IpAddr, u16, IpAddr, u16);

pub fn is_server(host: &str) -> bool {
    host.ends_with(".googlevideo.com") && host.contains("---sn-")
}

#[derive(Default)]
struct Left(Mutex<Vec<Key>>);

impl Left {
    const fn new() -> Left {
        Left(Mutex::new(Vec::new()))
    }

    fn lock(&self) -> MutexGuard<'_, Vec<Key>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn add(&self, keys: Vec<Key>) {
        let mut left = self.lock();
        for k in keys {
            if !left.contains(&k) {
                left.push(k);
            }
        }
    }

    fn close(&self, mut close: impl FnMut(&Key) -> bool) -> (usize, usize) {
        let keys = std::mem::take(&mut *self.lock());
        (keys.iter().filter(|k| close(k)).count(), keys.len())
    }
}

static LEFT: Left = Left::new();

pub fn close_left(log: &Log) {
    let (closed, all) = LEFT.close(close);
    if all > 0 {
        log.line(&format!("видео YouTube: закрыто прежних соединений с маленьким окном {closed} из {all}, программа откроет их заново"));
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rule {
    early: bool,
    shift: u8,
    scaling: bool,
}

impl Rule {
    pub fn window(self, win: u16) -> u16 {
        match self {
            Rule { early: true, .. } => SMALL,
            Rule { scaling: false, .. } => win,
            Rule { shift, .. } => ((win as u32) << shift).min(u16::MAX as u32) as u16,
        }
    }
}

#[derive(Default, Clone, Copy)]
struct Got {
    acks: u64,
    bytes: u64,
}

impl Got {
    fn add(&mut self, last: &mut u32, ack: u32, empty: bool) {
        self.acks += empty as u64;
        let more = ack.wrapping_sub(*last);
        if more < MAX_JUMP {
            self.bytes += more as u64;
            *last = ack;
        }
    }

    fn text(&self) -> String {
        format!("{} МБ (подтверждений {})", format!("{:.1}", self.bytes as f64 / 1_000_000.0).replace('.', ","), self.acks)
    }
}

struct Flow {
    shift: u8,
    acked: Option<u32>,
    scaling: bool,
    hello: Option<u32>,
    early: bool,
    told: bool,
    last: Instant,
    closing: Option<Instant>,
}

#[derive(Default)]
struct State {
    ips: HashMap<Ipv4Addr, u64>,
    armed: HashSet<Ipv4Addr>,
    flows: HashMap<Key, Flow>,
    answered: Vec<Key>,
    version: u64,
    stop: bool,
    opened: u64,
    again: u64,
    plain: u64,
    others: u64,
    v6: u64,
    acks: Lat,
    usual: HashMap<Key, (u32, Instant)>,
    old: HashSet<Key>,
    small_got: Got,
    usual_got: Got,
    resets: HashMap<Ipv4Addr, u32>,
    reset: u64,
    waiting: HashMap<Ipv4Addr, Instant>,
    events: Vec<String>,
    on: bool,
    on_at: u64,
    stage: u8,
}

impl State {
    fn used(&self, ip: &Ipv4Addr) -> bool {
        self.flows.keys().any(|k| k.2 == IpAddr::V4(*ip))
    }

    fn drop_ip(&mut self, ip: &Ipv4Addr) {
        self.ips.remove(ip);
        self.armed.remove(ip);
        self.version += 1;
    }
}

pub struct Shared {
    pub auto: bool,
    state: Mutex<State>,
    changed: Condvar,
    start: (Instant, u64),
}

impl Shared {
    pub fn new(name: &str) -> Option<Arc<Shared>> {
        let auto = name == AUTO;
        let tech = if auto { desync::YT_WS } else { desync::video(name)? };
        let wall = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or_default();
        let state = State { stage: (tech.name == desync::YT_WS2.name) as u8, ..State::default() };
        Some(Arc::new(Shared { auto, state: Mutex::new(state), changed: Condvar::new(), start: (Instant::now(), wall) }))
    }

    pub fn tech(&self) -> Technique {
        if self.lock().stage == 0 { desync::YT_WS } else { desync::YT_WS2 }
    }

    pub fn active(&self) -> bool {
        !self.auto || self.lock().on
    }

    pub fn turn_on(&self, now: Instant) -> bool {
        let at = self.wall(now);
        let mut s = self.lock();
        if !self.auto || s.on {
            return false;
        }
        s.on = true;
        s.on_at = at;
        s.stage = 0;
        s.version += 1;
        self.changed.notify_all();
        true
    }

    pub fn next_stage(&self, now: Instant) -> bool {
        let at = self.wall(now);
        let mut s = self.lock();
        if !self.auto || !s.on || s.stage > 0 {
            return false;
        }
        s.stage = 1;
        s.on_at = at;
        true
    }

    pub fn auto_line(&self) -> Option<String> {
        let s = self.lock();
        let name = if s.stage == 0 { desync::YT_WS.name } else { desync::YT_WS2.name };
        (self.auto && s.on).then(|| format!("видео YouTube: маленькое окно включено с прошлого запуска ({name}), сутки с момента включения ещё не прошли"))
    }

    fn skip(&self, left: &Left) {
        let keys = left.lock().clone();
        self.lock().old.extend(keys);
    }

    fn wall(&self, now: Instant) -> u64 {
        self.start.1 + now.saturating_duration_since(self.start.0).as_secs()
    }

    pub fn load(&self, text: &str) -> usize {
        let now = self.start.1;
        let mut rows: Vec<(Ipv4Addr, u64)> = text
            .lines()
            .filter_map(|l| l.split_once('\t'))
            .filter_map(|(ip, at)| Some((ip.parse().ok()?, at.trim().parse().ok()?)))
            .filter(|(ip, at): &(Ipv4Addr, u64)| *at <= now && now - at < IP_KEEP.as_secs() && !crate::dns::bogus(&IpAddr::V4(*ip)))
            .collect();
        rows.sort_by_key(|r| std::cmp::Reverse(r.1));
        rows.truncate(MAX_IPS);
        let mut s = self.lock();
        for l in text.lines() {
            let Some(rest) = l.strip_prefix("auto\t") else { continue };
            let mut it = rest.split('\t');
            let (Some(tech), Some(Ok(at))) = (it.next(), it.next().map(|a| a.trim().parse::<u64>())) else { continue };
            if self.auto && at <= now && now - at < ON_KEEP.as_secs() && [desync::YT_WS.name, desync::YT_WS2.name].contains(&tech) {
                s.on = true;
                s.on_at = at;
                s.stage = (tech == desync::YT_WS2.name) as u8;
            }
        }
        s.ips.extend(rows);
        s.version += 1;
        self.changed.notify_all();
        s.ips.len()
    }

    pub fn text(&self) -> String {
        let s = self.lock();
        let mut rows: Vec<(&Ipv4Addr, &u64)> = s.ips.iter().collect();
        rows.sort();
        let mut out: String = rows.iter().map(|(ip, at)| format!("{ip}\t{at}\n")).collect();
        if self.auto && s.on {
            let name = if s.stage == 0 { desync::YT_WS.name } else { desync::YT_WS2.name };
            out.push_str(&format!("auto\t{name}\t{}\n", s.on_at));
        }
        out
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn learn(&self, ip: &IpAddr, now: Instant) {
        let IpAddr::V4(ip) = ip else { return };
        let now = self.wall(now);
        let mut s = self.lock();
        if let Some(t) = s.ips.get_mut(ip) {
            *t = now;
            return;
        }
        if s.ips.len() >= MAX_IPS {
            let oldest = s.ips.iter().filter(|(ip, _)| !s.used(ip)).min_by_key(|(_, t)| **t).map(|(ip, _)| *ip);
            let Some(old) = oldest else { return };
            s.drop_ip(&old);
        }
        s.ips.insert(*ip, now);
        s.version += 1;
        self.changed.notify_all();
    }

    pub fn wait_armed(&self, ips: &[IpAddr], timeout: Duration) {
        let until = Instant::now() + timeout;
        let mut s = self.lock();
        loop {
            let ready = ips.iter().all(|ip| match ip {
                IpAddr::V4(v) => !s.ips.contains_key(v) || s.armed.contains(v),
                IpAddr::V6(_) => true,
            });
            let left = until.saturating_duration_since(Instant::now());
            if ready || s.stop || left.is_zero() {
                return;
            }
            s = match self.changed.wait_timeout(s, left) {
                Ok((g, _)) => g,
                Err(e) => e.into_inner().0,
            };
        }
    }

    pub fn wait_all(&self, timeout: Duration) {
        let ips: Vec<IpAddr> = self.snapshot().1.into_iter().map(IpAddr::V4).collect();
        self.wait_armed(&ips, timeout);
    }

    fn snapshot(&self) -> (u64, Vec<Ipv4Addr>) {
        let s = self.lock();
        if self.auto && !s.on {
            return (s.version, Vec::new());
        }
        let mut ips: Vec<Ipv4Addr> = s.ips.keys().copied().collect();
        ips.sort();
        (s.version, ips)
    }

    pub fn arm(&self, ips: &[Ipv4Addr]) {
        let mut s = self.lock();
        let known: HashSet<Ipv4Addr> = ips.iter().copied().filter(|ip| s.ips.contains_key(ip)).collect();
        s.armed = known;
        self.changed.notify_all();
    }

    pub fn has(&self, key: &Key) -> bool {
        self.lock().flows.contains_key(key)
    }

    pub fn armed(&self, ip: &IpAddr) -> bool {
        matches!(ip, IpAddr::V4(v) if self.lock().armed.contains(v))
    }

    pub fn syn(&self, t: &Tcp, allowed: bool, now: Instant) -> Option<Vec<u8>> {
        let key = (t.src, t.sport, t.dst, t.dport);
        let mut s = self.lock();
        let again = s.flows.remove(&key).is_some_and(|f| f.hello.is_none());
        s.usual.remove(&key);
        s.old.remove(&key);
        let IpAddr::V4(dst) = t.dst else { return None };
        if !allowed || t.dport != 443 || t.flags & (SYN | FIN | RST | 0x10) != SYN || !t.payload().is_empty() || !s.armed.contains(&dst) || s.flows.len() >= MAX_FLOWS {
            return None;
        }
        let scale = packet::wscale(t).filter(|w| *w > SCALE)?;
        let raw = packet::with_scale(t, SCALE)?;
        if again {
            s.again += 1;
        } else {
            s.opened += 1;
        }
        if let Some(at) = s.waiting.remove(&dst) {
            let ms = now.saturating_duration_since(at).as_millis();
            s.events.push(format!("видео YouTube: после сброса программа снова подключилась к {dst} через {ms} мс, теперь с маленьким окном"));
        }
        s.ips.insert(dst, self.wall(now));
        s.flows.insert(key, Flow { acked: None, shift: scale - SCALE, scaling: true, hello: None, early: true, told: false, last: now, closing: None });
        Some(packet::with_window(&raw, SMALL))
    }

    pub fn syn_ack(&self, raw: &[u8]) {
        let Some(t) = packet::parse(raw).filter(|t| t.flags & (SYN | 0x10) == SYN | 0x10) else { return };
        if let Some(f) = self.lock().flows.get_mut(&(t.dst, t.dport, t.src, t.sport)) {
            f.scaling = packet::wscale(&t).is_some();
        }
    }

    pub fn note(&self, t: &Tcp, now: Instant) -> Option<Rule> {
        let key = (t.src, t.sport, t.dst, t.dport);
        let mut s = self.lock();
        if t.flags & RST != 0 {
            s.flows.remove(&key);
            s.usual.remove(&key);
            s.old.remove(&key);
            return None;
        }
        let s = &mut *s;
        let empty = t.payload().is_empty();
        let Some(f) = s.flows.get_mut(&key) else {
            if t.flags & 0x10 != 0 && t.dport == 443 && !s.old.contains(&key) && matches!(t.dst, IpAddr::V4(ip) if s.ips.contains_key(&ip)) && (s.usual.len() < MAX_FLOWS || s.usual.contains_key(&key)) {
                let u = s.usual.entry(key).or_insert((t.ack, now));
                u.1 = now;
                s.usual_got.add(&mut u.0, t.ack, empty);
            }
            return None;
        };
        s.small_got.add(f.acked.get_or_insert(t.ack), t.ack, empty);
        f.last = now;
        if t.flags & FIN != 0 {
            f.closing.get_or_insert(now);
        }
        let early = match f.hello {
            None => {
                f.hello = (!t.payload().is_empty()).then_some(t.ack);
                true
            }
            Some(ack) => t.ack == ack,
        };
        f.early = early;
        let rule = Rule { early, shift: f.shift, scaling: f.scaling };
        let got = f.hello.map(|a| t.ack.wrapping_sub(a)).unwrap_or_default();
        if !f.told && (ANSWER_BYTES..0x8000_0000).contains(&got) {
            f.told = true;
            s.answered.push(key);
        }
        Some(rule)
    }

    fn rule_of(&self, key: &Key) -> Option<Rule> {
        self.lock().flows.get(key).map(|f| Rule { early: f.early, shift: f.shift, scaling: f.scaling })
    }

    pub fn dress(&self, pkt: &mut Vec<u8>, rule: Option<Rule>) {
        let Some(t) = packet::parse(pkt) else { return };
        if t.flags & (SYN | RST) != 0 {
            return;
        }
        let Some(rule) = rule.or_else(|| self.rule_of(&(t.src, t.sport, t.dst, t.dport))) else { return };
        let win = rule.window(t.win);
        if win != t.win {
            packet::swap_window(pkt, win);
        }
    }

    pub fn note_hello(&self, key: &Key, server: bool) {
        let mut s = self.lock();
        if key.2.is_ipv6() {
            s.v6 += server as u64;
            return;
        }
        match (s.flows.contains_key(key), server) {
            (false, true) => s.plain += 1,
            (true, false) => s.others += 1,
            _ => {}
        }
    }

    pub fn can_reset(&self, key: &Key) -> bool {
        let IpAddr::V4(ip) = key.2 else { return false };
        let s = self.lock();
        !s.stop && !s.flows.contains_key(key) && s.flows.len() < MAX_FLOWS && s.ips.contains_key(&ip) && s.resets.get(&ip).is_none_or(|n| *n < MAX_RESETS)
    }

    pub fn note_reset(&self, key: &Key, host: &str, now: Instant) {
        let IpAddr::V4(ip) = key.2 else { return };
        let mut s = self.lock();
        s.usual.remove(key);
        s.reset += 1;
        let n = s.resets.entry(ip).or_default();
        *n += 1;
        if *n == 1 {
            s.waiting.insert(ip, now);
            s.events.push(format!("видео YouTube: {host} ({ip}) — новый адрес, соединение сброшено, чтобы программа открыла его с маленьким окном"));
        }
    }

    pub fn give_up(&self, ip: &IpAddr) {
        let IpAddr::V4(ip) = ip else { return };
        let mut s = self.lock();
        s.resets.insert(*ip, MAX_RESETS);
        s.events.push(format!("видео YouTube: перехват подтверждений для {ip} не успел включиться, соединение идёт без маленького окна"));
    }

    pub fn take_events(&self, now: Instant) -> Vec<String> {
        let mut s = self.lock();
        let late: Vec<Ipv4Addr> = s.waiting.iter().filter(|(_, at)| now.saturating_duration_since(**at) >= AGAIN).map(|(ip, _)| *ip).collect();
        for ip in late {
            s.waiting.remove(&ip);
            s.events.push(format!("видео YouTube: после сброса программа не подключилась к {ip} с маленьким окном за {} с", AGAIN.as_secs()));
        }
        std::mem::take(&mut s.events)
    }

    pub fn take_answered(&self) -> Vec<Key> {
        std::mem::take(&mut self.lock().answered)
    }

    pub fn prune(&self, now: Instant) -> Vec<Key> {
        let mut s = self.lock();
        let mut idle = Vec::new();
        s.flows.retain(|k, f| {
            let quiet = now.saturating_duration_since(f.last);
            if f.closing.is_some() {
                return quiet < FIN_KEEP;
            }
            if quiet >= FLOW_IDLE {
                idle.push(*k);
            }
            quiet < FLOW_IDLE
        });
        s.usual.retain(|_, u| now.saturating_duration_since(u.1) < FLOW_IDLE);
        let wall = self.wall(now);
        if self.auto && s.on && wall.saturating_sub(s.on_at) >= ON_KEEP.as_secs() {
            s.on = false;
            s.stage = 0;
            s.version += 1;
            s.events.push("видео YouTube: прошли сутки, маленькое окно выключено, снова пробую обычный режим".into());
            self.changed.notify_all();
        }
        let old: Vec<Ipv4Addr> = s.ips.iter().filter(|(ip, t)| wall.saturating_sub(**t) >= IP_KEEP.as_secs() && !s.used(ip)).map(|(ip, _)| *ip).collect();
        for ip in old {
            s.drop_ip(&ip);
        }
        idle
    }

    pub fn take_lines(&self) -> Vec<String> {
        let mut s = self.lock();
        let (opened, plain, others) = (std::mem::take(&mut s.opened), std::mem::take(&mut s.plain), std::mem::take(&mut s.others));
        let acks = std::mem::take(&mut s.acks);
        let again = std::mem::take(&mut s.again);
        let (v6, reset) = (std::mem::take(&mut s.v6), std::mem::take(&mut s.reset));
        let (small, usual) = (std::mem::take(&mut s.small_got), std::mem::take(&mut s.usual_got));
        if opened + again + plain + others + v6 + reset + small.bytes + usual.bytes == 0 && acks.n == 0 || self.auto && !s.on {
            return Vec::new();
        }
        let mut out = vec![format!(
            "видео YouTube ({}): попыток подключения с маленьким окном {opened} (повторов SYN {again}), соединений без него {plain}, по IPv6 {v6}, сброшено для повтора {reset}, к другим сайтам на тех же адресах {others}; открыто сейчас {}, адресов {} (перехвачено {})",
            if s.stage == 0 { desync::YT_WS.name } else { desync::YT_WS2.name },
            s.flows.values().filter(|f| f.closing.is_none()).count(),
            s.ips.len(),
            s.armed.len()
        )];
        out.push(format!("видео YouTube: получено с маленьким окном {}, без него {}", small.text(), usual.text()));
        out.extend(acks.line("подтверждений видео"));
        out
    }

    fn stop(&self) -> Vec<Key> {
        let mut s = self.lock();
        s.stop = true;
        s.armed.clear();
        self.changed.notify_all();
        s.flows.drain().map(|(k, _)| k).collect()
    }

    fn wait_change(&self, version: Option<u64>, timeout: Duration) {
        let s = self.lock();
        if Some(s.version) == version {
            let _ = self.changed.wait_timeout(s, timeout);
        }
    }
}

pub fn ack_filter(ips: &[Ipv4Addr]) -> Option<String> {
    if ips.is_empty() {
        return None;
    }
    let dst: Vec<String> = ips.iter().map(|ip| format!("ip.DstAddr == {ip}")).collect();
    Some(format!(
        "outbound and !impostor and !loopback and ip and tcp and tcp.DstPort == 443 and tcp.PayloadLength == 0 and tcp.Syn == 0 and tcp.Fin == 0 and tcp.Rst == 0 and ({})",
        dst.join(" or ")
    ))
}

pub(crate) fn close(key: &Key) -> bool {
    use windows_sys::Win32::NetworkManagement::IpHelper::{MIB_TCP_STATE_DELETE_TCB, MIB_TCPROW_LH, MIB_TCPROW_LH_0, SetTcpEntry};
    let (IpAddr::V4(src), IpAddr::V4(dst)) = (key.0, key.2) else { return false };
    let row = MIB_TCPROW_LH {
        Anonymous: MIB_TCPROW_LH_0 { dwState: MIB_TCP_STATE_DELETE_TCB as u32 },
        dwLocalAddr: u32::from_ne_bytes(src.octets()),
        dwLocalPort: key.1.to_be() as u32,
        dwRemoteAddr: u32::from_ne_bytes(dst.octets()),
        dwRemotePort: key.3.to_be() as u32,
    };
    unsafe { SetTcpEntry(&row) == 0 }
}

fn pump(shared: &Shared, h: &Handle, clock: Clock) {
    let mut buf = vec![0u8; windivert::MAX_PACKET];
    while let Some((len, addr)) = h.recv(&mut buf) {
        send_ack(shared, h, &buf[..len], &addr);
        if let Some(us) = clock.since_us(addr.timestamp) {
            shared.lock().acks.add(us);
        }
    }
}

fn send_ack(shared: &Shared, h: &Handle, raw: &[u8], addr: &Address) {
    let win = packet::parse(raw).and_then(|t| shared.note(&t, Instant::now()).map(|r| r.window(t.win)).filter(|w| *w != t.win));
    match win {
        Some(w) => h.send_built(&packet::with_window(raw, w), addr),
        None => h.send(raw, addr),
    };
}

pub fn start(lib: Lib, priority: i16, shared: Arc<Shared>, ended: Arc<AtomicBool>, log: Arc<Log>) -> std::thread::JoinHandle<()> {
    if shared.auto {
        log.line("видео YouTube: маленькое окно TCP включится само, если видео по TCP перестанет загружаться (только IPv4)");
    } else {
        log.line(&format!("видео YouTube: маленькое окно TCP и приём {}, QUIC для видеосерверов отключён (только IPv4)", shared.tech().name));
    }
    shared.skip(&LEFT);
    std::thread::spawn(move || {
        let clock = Clock::new();
        let mut version = None;
        let mut current: Option<Arc<Handle>> = None;
        let mut pumps = Vec::new();
        let mut pruned = Instant::now();
        while !ended.load(Ordering::SeqCst) {
            shared.wait_change(version, Duration::from_millis(100));
            if pruned.elapsed() >= Duration::from_secs(60) {
                pruned = Instant::now();
                for k in shared.prune(pruned) {
                    close(&k);
                }
                pumps.retain(|p: &std::thread::JoinHandle<()>| !p.is_finished());
            }
            let (v, ips) = shared.snapshot();
            if version == Some(v) {
                continue;
            }
            version = Some(v);
            let next = match ack_filter(&ips).map(|f| lib.open(&f, windivert::LAYER_NETWORK, priority, 0)) {
                Some(Err(e)) => {
                    log.line(&format!("видео YouTube: перехват подтверждений не включился: {e}"));
                    continue;
                }
                Some(Ok(h)) => Some(Arc::new(h)),
                None => None,
            };
            if let Some(h) = &next {
                let (h, shared) = (h.clone(), shared.clone());
                pumps.push(std::thread::spawn(move || pump(&shared, &h, clock)));
            }
            shared.arm(&ips);
            if let Some(old) = std::mem::replace(&mut current, next) {
                old.shutter().no_more();
            }
        }
        LEFT.add(shared.stop());
        if crate::sys::stopping() {
            close_left(&log);
        }
        if let Some(h) = current {
            h.shutter().no_more();
        }
        for p in pumps {
            let _ = p.join();
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_video_servers_get_the_small_window() {
        assert!(is_server("rr2---sn-4g5lznl7.googlevideo.com") && is_server("r1---sn-gvnuxaxjvh-njfe.googlevideo.com"));
        for h in ["redirector.googlevideo.com", "manifest.googlevideo.com", "www.youtube.com", "r1---sn-x.gvt1.com", "googlevideo.com"] {
            assert!(!is_server(h), "{h}");
        }
    }

    #[test]
    fn window_grows_back_but_never_above_the_real_one() {
        let late = Rule { early: false, shift: 7, scaling: true };
        assert_eq!((late.window(0), late.window(3), late.window(1026)), (0, 384, 65535));
        for w in [0u16, 1, 7, 511, 512, 1026, 65535] {
            assert!((late.window(w) as u32) << SCALE <= (w as u32) << 8);
        }
        assert_eq!(Rule { scaling: false, ..late }.window(1026), 1026);
        assert_eq!(Rule { early: true, ..late }.window(1026), 1);
    }

    #[test]
    fn full_list_of_addresses_still_fits_the_filter() {
        let ips: Vec<Ipv4Addr> = (0..MAX_IPS as u8).map(|i| Ipv4Addr::new(173, 194, i, 200)).collect();
        assert_eq!(ack_filter(&[]), None);
        let f = ack_filter(&ips).unwrap();
        let lib = Lib::load(std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../../bin"))).unwrap();
        lib.check(&f, windivert::LAYER_NETWORK).unwrap();
        let many: Vec<Ipv4Addr> = (0..400u32).map(|i| Ipv4Addr::from(0xADC2_0000 + i)).collect();
        assert!(lib.check(&ack_filter(&many).unwrap(), windivert::LAYER_NETWORK).is_err());
    }

    #[test]
    fn addresses_survive_a_restart_but_old_and_local_ones_do_not() {
        let s = Shared::new("ws").unwrap();
        let now = s.start.1;
        let text = format!(
            "173.194.0.1\t{now}\n173.194.0.2\t{}\n192.168.1.1\t{now}\n173.194.0.3\t{}\nмусор\n173.194.0.4\tx\n2a00::1\t{now}\n",
            now - IP_KEEP.as_secs(),
            now + 5
        );
        assert_eq!((s.load(&text), s.text()), (1, format!("173.194.0.1\t{now}\n")));
        assert!(!s.armed(&"173.194.0.1".parse().unwrap()), "сначала нужно включить перехват");
        let many: String = (0..200u8).map(|i| format!("173.194.1.{i}\t{}\n", now - i as u64)).collect();
        let s = Shared::new("ws").unwrap();
        assert_eq!(s.load(&many), MAX_IPS);
        assert!(s.text().contains("173.194.1.0\t") && !s.text().contains("173.194.1.199\t"), "остаются самые свежие");
        let again = Shared::new("ws2").unwrap();
        again.load(&s.text());
        assert_eq!(again.text(), s.text());
    }

    #[test]
    fn automatic_window_stays_off_until_needed_and_lasts_a_day() {
        let s = Shared::new(AUTO).unwrap();
        let now = Instant::now();
        let ip = Ipv4Addr::new(173, 194, 0, 1);
        s.learn(&IpAddr::V4(ip), now);
        assert!(s.auto && !s.active() && s.snapshot().1.is_empty(), "пока не нужно, подтверждения не перехватываем");
        assert!(!s.next_stage(now));
        assert!(s.turn_on(now) && !s.turn_on(now));
        assert_eq!((s.active(), s.tech().name, s.snapshot().1), (true, "yt-ws", vec![ip]));
        assert!(s.next_stage(now) && !s.next_stage(now));
        assert_eq!(s.tech().name, "yt-ws2");
        let again = Shared::new(AUTO).unwrap();
        again.load(&s.text());
        assert!(again.active() && again.tech().name == "yt-ws2" && again.auto_line().is_some(), "переживает перезапуск");
        let manual = Shared::new("ws").unwrap();
        manual.load(&s.text());
        assert!(manual.active() && manual.tech().name == "yt-ws" && !manual.turn_on(now), "ручной режим не меняется");
        let old = format!("auto\tyt-ws\t{}\n", s.start.1 - ON_KEEP.as_secs());
        let stale = Shared::new(AUTO).unwrap();
        stale.load(&old);
        assert!(!stale.active(), "через сутки окно не возвращается");
        assert!(s.prune(now + ON_KEEP).is_empty());
        assert!(!s.active() && s.tech().name == "yt-ws" && s.snapshot().1.is_empty());
        assert!(s.take_events(now).iter().any(|e| e.contains("прошли сутки")));
        assert!(s.take_lines().is_empty());
    }

    #[test]
    fn received_bytes_survive_wraparound_and_ignore_jumps() {
        let mut g = Got::default();
        let mut last = u32::MAX - 99;
        g.add(&mut last, 900, true);
        g.add(&mut last, 900, true);
        g.add(&mut last, 500, true);
        g.add(&mut last, 900u32.wrapping_add(MAX_JUMP), false);
        assert_eq!((g.bytes, g.acks, last), (1000, 3, 900));
        assert_eq!(Got { acks: 2, bytes: 1_500_000 }.text(), "1,5 МБ (подтверждений 2)");
    }

    #[test]
    fn old_connections_wait_for_the_next_capture_and_are_closed_once() {
        let left = Left::new();
        let key = |port: u16| (IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10)), port, IpAddr::V4(Ipv4Addr::new(173, 194, 0, 1)), 443);
        let s = Shared::new("ws").unwrap();
        let now = Instant::now();
        for port in [50001, 50002] {
            s.lock().flows.insert(key(port), Flow { acked: None, shift: 7, scaling: true, hello: None, early: true, told: false, last: now, closing: None });
        }
        left.add(s.stop());
        assert!(s.lock().flows.is_empty() && !s.can_reset(&key(50003)), "остановленный перехват новых соединений не трогает");
        let mut seen = Vec::new();
        let next = Shared::new("ws2").unwrap();
        next.skip(&left);
        assert_eq!(next.lock().old.len(), 2, "до закрытия их данные не считаются");
        left.add(vec![key(50002), key(50003)]);
        assert_eq!(left.close(|k| { seen.push(k.1); k.1 != 50002 }), (2, 3));
        seen.sort();
        assert_eq!(seen, vec![50001, 50002, 50003]);
        assert_eq!(left.close(|_| true), (0, 0));
    }

    #[test]
    fn data_of_old_connections_is_not_counted_as_usual() {
        let mut raw = packet::tests::sample_v4(b"", true);
        let dst = Ipv4Addr::new(142, 250, 74, 110);
        let step = |raw: &mut Vec<u8>, ack: u32| {
            raw[28..32].copy_from_slice(&ack.to_be_bytes());
            packet::fix_checksums(raw);
        };
        let key = packet::parse(&raw).map(|t| (t.src, t.sport, t.dst, t.dport)).unwrap();
        let now = Instant::now();
        for (old, bytes) in [(true, 0), (false, 5000)] {
            let left = Left::new();
            if old {
                left.add(vec![key]);
            }
            let s = Shared::new("ws").unwrap();
            s.learn(&IpAddr::V4(dst), now);
            s.skip(&left);
            for ack in [1000, 6000] {
                step(&mut raw, ack);
                assert_eq!(s.note(&packet::parse(&raw).unwrap(), now), None);
            }
            assert_eq!(s.lock().usual_got.bytes, bytes);
        }
    }

    #[test]
    fn busy_addresses_are_never_dropped() {
        let s = Shared::new("ws").unwrap();
        let now = Instant::now();
        let ip = |i: u8| IpAddr::V4(Ipv4Addr::new(173, 194, 0, i));
        for i in 0..MAX_IPS as u8 {
            s.learn(&ip(i), now + Duration::from_secs(i as u64));
        }
        s.arm(&s.snapshot().1);
        let key = (ip(250), 50000, ip(0), 443);
        s.lock().flows.insert(key, Flow { acked: None, shift: 7, scaling: true, hello: None, early: true, told: false, last: now, closing: None });
        s.learn(&ip(200), now + Duration::from_secs(100));
        let (_, ips) = s.snapshot();
        let has = |i: u8| ips.contains(&Ipv4Addr::new(173, 194, 0, i));
        assert!(has(0) && !has(1) && has(200) && ips.len() == MAX_IPS);
        assert!(!s.lock().armed.contains(&Ipv4Addr::new(173, 194, 0, 1)), "адрес без перехвата сразу выбывает");
        s.lock().flows.get_mut(&key).unwrap().last = now + IP_KEEP * 2;
        assert!(s.prune(now + IP_KEEP * 2).is_empty());
        assert_eq!(s.snapshot().1, vec![Ipv4Addr::new(173, 194, 0, 0)]);
        assert_eq!(s.prune(now + IP_KEEP * 2 + FLOW_IDLE), vec![key], "молчащее соединение закрываем, а не забываем");
        assert!(s.snapshot().1.is_empty());
        assert!(Shared::new("general").is_none());
    }
}
