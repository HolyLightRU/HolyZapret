use crate::flows::{Decision, Outcome};
use crate::packet;
use crate::run::{Args, Log};
use crate::vtries::{Nets, Tries};
use crate::windivert::{self, Handle, Lib};
use crate::ws::{self, Key};
use std::collections::{BTreeMap, HashMap};
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

pub const RESULT_FILE: &str = "rayoflight-video-test.json";
pub const LIFE: Duration = Duration::from_secs(600);
pub const FILTER: &str = "inbound and !loopback and ((tcp and tcp.SrcPort == 443 and (tcp.Syn or tcp.Rst or tcp.PayloadLength > 0)) or (udp and udp.SrcPort == 443 and udp.PayloadLength > 0))";
pub const SLOT: Duration = Duration::from_secs(5);
pub const MAX_SERVERS: usize = 64;
const MAX_FLOWS: usize = 4096;
const MAX_SLOTS: usize = 120;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Now,
    NoQuic,
    Ws,
    Ws2,
}

impl Mode {
    pub const ALL: [Mode; 4] = [Mode::Now, Mode::NoQuic, Mode::Ws, Mode::Ws2];

    pub fn name(self) -> &'static str {
        match self {
            Mode::Now => "now",
            Mode::NoQuic => "noquic",
            Mode::Ws => "ws",
            Mode::Ws2 => "ws2",
        }
    }

    pub fn parse(name: &str) -> Option<Mode> {
        Mode::ALL.into_iter().find(|m| m.name() == name)
    }

    pub fn small_window(self) -> bool {
        matches!(self, Mode::Ws | Mode::Ws2)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Run {
    pub token: String,
    pub mode: Mode,
}

pub fn apply(args: &Args, run: Option<&Run>) -> Args {
    let mut a = args.clone();
    match run.map(|r| r.mode) {
        None | Some(Mode::Now) => {}
        Some(Mode::NoQuic) => a.video = None,
        Some(m) => a.video = Some(m.name().to_string()),
    }
    a
}

#[derive(Default)]
pub struct State {
    run: Option<Run>,
    until: Option<Instant>,
    version: u64,
    starts: u32,
    off: Option<String>,
}

impl State {
    const fn new() -> State {
        State { run: None, until: None, version: 0, starts: 0, off: None }
    }

    pub fn begin(&mut self, token: &str, mode: Mode, now: Instant) -> bool {
        let fresh = self.run.is_none();
        self.run = Some(Run { token: token.to_string(), mode });
        self.until = Some(now + LIFE);
        self.version += 1;
        self.starts = 0;
        self.off = None;
        fresh
    }

    pub fn end(&mut self, token: &str) -> bool {
        let running = self.run.take().is_some();
        self.until = None;
        if running {
            self.version += 1;
            self.off = Some(token.to_string());
        }
        running
    }

    pub fn expire(&mut self, now: Instant) -> bool {
        let over = self.until.is_some_and(|t| now >= t);
        if over {
            self.run = None;
            self.until = None;
            self.version += 1;
        }
        over
    }

    pub fn current(&self) -> (u64, Option<Run>) {
        (self.version, self.run.clone())
    }

    pub fn started(&mut self, version: u64) -> u32 {
        if self.version == version {
            self.starts += 1;
        }
        self.starts
    }
}

static STATE: Mutex<State> = Mutex::new(State::new());

pub fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn take_off() -> Option<String> {
    state().off.take()
}

#[derive(Default)]
pub struct Servers(Mutex<(Vec<IpAddr>, u64)>);

impl Servers {
    fn lock(&self) -> MutexGuard<'_, (Vec<IpAddr>, u64)> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn add(&self, ip: IpAddr) {
        let mut s = self.lock();
        if s.0.len() < MAX_SERVERS && !s.0.contains(&ip) {
            s.0.push(ip);
        }
    }

    pub fn clear(&self) {
        let mut s = self.lock();
        s.0.clear();
        s.1 += 1;
    }

    pub fn has(&self, ip: &IpAddr) -> bool {
        self.lock().0.contains(ip)
    }

    pub fn list(&self) -> Vec<IpAddr> {
        self.lock().0.clone()
    }

    pub fn set(&self) -> u64 {
        self.lock().1
    }
}

pub fn servers() -> Arc<Servers> {
    static ALL: OnceLock<Arc<Servers>> = OnceLock::new();
    ALL.get_or_init(Default::default).clone()
}

pub fn off_json(token: &str, done: bool) -> String {
    format!("{{\"token\":\"{}\",\"state\":\"{}\"}}", crate::run::esc(token), if done { "off" } else { "no" })
}

struct Flow {
    old: bool,
    small: bool,
    bytes: u64,
    slots: Vec<u64>,
}

#[derive(Default)]
struct Counts {
    flows: HashMap<(bool, u16, IpAddr), Flow>,
    packets: u64,
    lost: u64,
    cost: Duration,
}

pub struct Counter {
    since: Instant,
    counts: Mutex<Counts>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct View {
    pub small: u64,
    pub usual: u64,
    pub v6: u64,
    pub quic: u64,
    pub old: u64,
    pub other: u64,
    pub lost: u64,
    pub conns: u32,
    pub old_conns: u32,
    pub slots: Vec<u64>,
    pub packets: u64,
    pub cost_us: u64,
}

impl View {
    pub fn total(&self) -> u64 {
        self.small + self.usual + self.v6 + self.quic + self.old
    }
}

impl Counter {
    pub fn new(now: Instant) -> Counter {
        Counter { since: now, counts: Mutex::new(Counts::default()) }
    }

    fn lock(&self) -> MutexGuard<'_, Counts> {
        self.counts.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn add(&self, raw: &[u8], is_small: impl Fn(&Key) -> bool, now: Instant) {
        let (key, bytes, first, small) = if packet::is_udp(raw) {
            let Some(u) = packet::parse_udp(raw) else { return };
            let d = u.payload();
            ((true, u.dport, u.src), d.len() as u64, d.first().is_some_and(|b| b & 0x80 != 0), false)
        } else {
            let Some(t) = packet::parse(raw) else { return };
            if t.flags & 0x04 != 0 && t.payload().is_empty() {
                self.lock().packets += 1;
                return;
            }
            let syn = t.flags & 0x12 == 0x12;
            let small = syn && is_small(&(t.dst, t.dport, t.src, t.sport));
            ((false, t.dport, t.src), t.payload().len() as u64, syn, small)
        };
        let slot = (now.saturating_duration_since(self.since).as_secs() / SLOT.as_secs()) as usize;
        let mut c = self.lock();
        c.packets += 1;
        if !key.0 && first {
            c.flows.remove(&key);
        }
        if c.flows.len() >= MAX_FLOWS && !c.flows.contains_key(&key) {
            c.lost += bytes;
            return;
        }
        let f = c.flows.entry(key).or_insert(Flow { old: !first, small, bytes: 0, slots: Vec::new() });
        f.bytes += bytes;
        if slot < MAX_SLOTS {
            if f.slots.len() <= slot {
                f.slots.resize(slot + 1, 0);
            }
            f.slots[slot] += bytes;
        }
    }

    pub fn spent(&self, time: Duration) {
        self.lock().cost += time;
    }

    pub fn view(&self, servers: &[IpAddr]) -> View {
        let c = self.lock();
        let mut v = View { lost: c.lost, packets: c.packets, cost_us: c.cost.as_micros() as u64, ..Default::default() };
        for ((quic, _, ip), f) in &c.flows {
            if !servers.contains(ip) {
                v.other += f.bytes;
                continue;
            }
            if f.old {
                v.old_conns += 1;
            } else {
                v.conns += 1;
            }
            let place = match () {
                _ if f.old => &mut v.old,
                _ if *quic => &mut v.quic,
                _ if f.small => &mut v.small,
                _ if ip.is_ipv6() => &mut v.v6,
                _ => &mut v.usual,
            };
            *place += f.bytes;
            if v.slots.len() < f.slots.len() {
                v.slots.resize(f.slots.len(), 0);
            }
            for (a, b) in v.slots.iter_mut().zip(&f.slots) {
                *a += b;
            }
        }
        v
    }

    pub fn by_server(&self) -> HashMap<IpAddr, u64> {
        let mut out = HashMap::new();
        for ((_, _, ip), f) in &self.lock().flows {
            *out.entry(*ip).or_default() += f.bytes;
        }
        out
    }

    pub fn secs(&self, now: Instant) -> u64 {
        now.saturating_duration_since(self.since).as_secs()
    }
}

pub type Techs = BTreeMap<String, (u32, u32, u32)>;

pub fn techs<'a>(recent: impl Iterator<Item = &'a Decision>) -> Techs {
    let mut out = Techs::new();
    for d in recent.filter(|d| d.host.as_deref().is_some_and(ws::is_server)) {
        let t = out.entry(d.technique.unwrap_or("skipped").to_string()).or_default();
        t.0 += 1;
        match d.outcome {
            Some(Outcome::Answered) => t.1 += 1,
            Some(_) => t.2 += 1,
            None => {}
        }
    }
    out
}

pub fn json(run: &Run, starts: u32, secs: u64, v: &View, techs: &Techs, set: u64, nets: &Nets) -> String {
    let slots: Vec<String> = v.slots.iter().map(u64::to_string).collect();
    let techs: Vec<String> = techs.iter().map(|(n, (u, a, b))| format!("{{\"name\":\"{n}\",\"used\":{u},\"answered\":{a},\"bad\":{b}}}")).collect();
    format!(
        "{{\"token\":\"{}\",\"state\":\"on\",\"mode\":\"{}\",\"starts\":{starts},\"secs\":{secs},\"small\":{},\"usual\":{},\"v6\":{},\"quic\":{},\"old\":{},\"other\":{},\"lost\":{},\"conns\":{},\"old_conns\":{},\"packets\":{},\"cost_us\":{},\"slots\":[{}],\"techs\":[{}],\"set\":{set},{}}}",
        crate::run::esc(&run.token),
        run.mode.name(),
        v.small,
        v.usual,
        v.v6,
        v.quic,
        v.old,
        v.other,
        v.lost,
        v.conns,
        v.old_conns,
        v.packets,
        v.cost_us,
        slots.join(","),
        techs.join(","),
        crate::vtries::json(nets)
    )
}

pub fn line(run: &Run, secs: u64, v: &View) -> String {
    let mb = |b: u64| format!("{:.1}", b as f64 / 1_000_000.0).replace('.', ",");
    format!(
        "проверка видео ({}): за {secs} с от видеосерверов — с маленьким окном {} МБ, TCP {} МБ, TCP по IPv6 {} МБ, QUIC {} МБ, по старым соединениям {} МБ; подсчёт: пакетов {}, {} мс",
        run.mode.name(),
        mb(v.small),
        mb(v.usual),
        mb(v.v6),
        mb(v.quic),
        mb(v.old),
        v.packets,
        v.cost_us / 1000
    )
}

pub fn nets_line(run: &Run, nets: &Nets) -> String {
    let sum = |f: fn(&crate::vtries::Net) -> u32| nets.list.iter().map(f).sum::<u32>();
    format!(
        "проверка видео ({}): подключений к видеосерверам {}, повторов SYN {}, ответили {}, отказали {}, без ответа {}, ещё ждут {}; первых запросов без обработки {}, приём «без обхода» {}; к другим адресам без ответа {}",
        run.mode.name(),
        sum(|n| n.tries),
        sum(|n| n.repeats),
        sum(|n| n.answered),
        sum(|n| n.refused),
        sum(|n| n.silent),
        sum(|n| n.waiting),
        sum(|n| n.bare),
        sum(|n| n.plain),
        nets.other_silent
    )
}

pub fn count(h: Arc<Handle>, tries: Arc<Tries>, counter: Arc<Counter>, small: Option<Arc<ws::Shared>>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut buf = vec![0u8; windivert::MAX_PACKET];
        while let Some((len, _)) = h.recv(&mut buf) {
            let now = Instant::now();
            tries.inbound(&buf[..len]);
            counter.add(&buf[..len], |k| small.as_ref().is_some_and(|w| w.has(k)), now);
            counter.spent(now.elapsed());
        }
    })
}

pub fn quic_filter(ips: &[IpAddr]) -> Option<String> {
    if ips.is_empty() {
        return None;
    }
    let dst: Vec<String> = ips
        .iter()
        .map(|ip| match ip {
            IpAddr::V4(v) => format!("ip.DstAddr == {v}"),
            IpAddr::V6(v) => format!("ipv6.DstAddr == {v}"),
        })
        .collect();
    Some(format!("outbound and !loopback and udp and udp.DstPort == 443 and ({})", dst.join(" or ")))
}

struct Block {
    lib: Lib,
    priority: i16,
    known: Vec<IpAddr>,
    _handle: Option<Handle>,
}

impl Block {
    fn update(&mut self, servers: &Servers, log: &Log) {
        let ips = servers.list();
        if ips == self.known {
            return;
        }
        self.known = ips;
        match quic_filter(&self.known).map(|f| self.lib.open(&f, windivert::LAYER_NETWORK, self.priority, windivert::FLAG_DROP)) {
            Some(Ok(h)) => self._handle = Some(h),
            Some(Err(e)) => log.line(&format!("проверка видео: QUIC видеосерверов не отключён полностью: {e}")),
            None => {}
        }
    }
}

pub fn block_quic(lib: Lib, priority: i16, servers: Arc<Servers>, ended: Arc<AtomicBool>, log: Arc<Log>) {
    let mut block = Block { lib, priority, known: Vec::new(), _handle: None };
    block.update(&servers, &log);
    std::thread::spawn(move || {
        while !ended.load(Ordering::SeqCst) {
            block.update(&servers, &log);
            std::thread::sleep(Duration::from_millis(100));
        }
    });
}

pub fn close_tcp(servers: &Servers) -> usize {
    let ips = servers.list();
    crate::procs::tcp_v4().iter().filter(|k| k.3 == 443 && ips.contains(&k.2)).filter(|k| ws::close(k)).count()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn test_mode_changes_only_the_video_and_ends_by_itself() {
        let base = crate::run::parse_args(["--bin", "b", "--lists", "l", "--quic", "general", "--video", "ws2"].map(String::from)).unwrap();
        let run = |mode| Run { token: "a".into(), mode };
        assert_eq!(apply(&base, None), base);
        assert_eq!(apply(&base, Some(&run(Mode::Now))), base, "«как сейчас» не меняет настройки");
        assert_eq!(apply(&base, Some(&run(Mode::NoQuic))), Args { video: None, ..base.clone() });
        assert_eq!(apply(&base, Some(&run(Mode::Ws))).video.as_deref(), Some("ws"));
        for m in Mode::ALL {
            assert_eq!(Mode::parse(m.name()), Some(m));
            assert!(!m.small_window() || crate::desync::video(m.name()).is_some());
        }

        let now = Instant::now();
        let mut s = State::default();
        assert!(!s.end("z") && s.current() == (0, None));
        assert!(s.begin("a", Mode::Now, now));
        let (v, r) = s.current();
        assert_eq!((v, r.unwrap().mode), (1, Mode::Now));
        assert_eq!((s.started(v), s.started(v)), (1, 2), "перезапуск внутри режима виден");
        assert!(!s.begin("b", Mode::Ws, now + Duration::from_secs(60)));
        assert_eq!((s.started(v), s.started(2)), (0, 1), "старая сессия не считается запуском нового режима");
        assert!(!s.expire(now + LIFE), "каждый режим продлевает срок");
        assert!(s.expire(now + LIFE + Duration::from_secs(60)));
        assert_eq!((s.current(), s.off.is_none()), ((3, None), true));
        s.begin("c", Mode::Ws2, now);
        assert!(s.end("d"));
        assert_eq!((s.current().1, s.off.as_deref()), (None, Some("d")));
        assert!(!s.expire(now + LIFE * 2));
    }

    fn udp(src: [u8; 4], port: u16, first: u8, len: usize) -> Vec<u8> {
        let mut body = vec![0u8; len];
        body[0] = first;
        let mut p = packet::tests::sample_udp(&body);
        p[12..16].copy_from_slice(&src);
        p[20..22].copy_from_slice(&443u16.to_be_bytes());
        p[22..24].copy_from_slice(&port.to_be_bytes());
        p
    }

    fn tcp(src: [u8; 4], port: u16, flags: u8, len: usize) -> Vec<u8> {
        let mut p = packet::tests::sample_v4(&vec![1u8; len], false);
        p[12..16].copy_from_slice(&src);
        p[20..22].copy_from_slice(&443u16.to_be_bytes());
        p[22..24].copy_from_slice(&port.to_be_bytes());
        p[33] = flags;
        p
    }

    #[test]
    fn traffic_is_sorted_by_path_and_strangers_stay_apart() {
        let t0 = Instant::now();
        let c = Counter::new(t0);
        let video = [173, 194, 0, 1];
        let small = |k: &Key| k.1 == 50001;
        for port in [50001u16, 50002] {
            c.add(&tcp(video, port, 0x12, 0), small, t0);
        }
        c.add(&tcp(video, 50001, 0x18, 1000), small, t0);
        c.add(&tcp(video, 50001, 0x18, 1000), small, t0 + SLOT * 2);
        c.add(&tcp(video, 50002, 0x18, 300), small, t0);
        c.add(&tcp(video, 50003, 0x18, 70), small, t0);
        c.add(&udp(video, 50004, 0xC0, 1200), small, t0);
        c.add(&udp(video, 50004, 0x40, 800), small, t0 + SLOT);
        c.add(&udp(video, 50005, 0x40, 30), small, t0);
        c.add(&tcp([1, 1, 1, 1], 50006, 0x18, 999), small, t0);
        assert_eq!(c.view(&[]).total(), 0);
        let v = c.view(&[ip("173.194.0.1")]);
        assert_eq!((v.small, v.usual, v.quic, v.old, v.other, v.v6), (2000, 300, 2000, 100, 999, 0));
        assert_eq!((v.conns, v.old_conns, v.packets, v.slots.clone()), (3, 2, 10, vec![2600, 800, 1000]));
        c.add(&tcp(video, 50009, 0x14, 0), small, t0);
        assert_eq!(c.view(&[ip("173.194.0.1")]).old_conns, 2, "отказ — не старое соединение");
        assert_eq!(c.by_server()[&ip("1.1.1.1")], 999);
        c.add(&tcp(video, 50003, 0x12, 0), small, t0);
        c.add(&tcp(video, 50003, 0x18, 5), small, t0);
        assert_eq!((c.view(&[ip("173.194.0.1")]).old, c.view(&[ip("173.194.0.1")]).usual), (30, 305), "новое соединение на том же порту — не старое");
    }

    #[test]
    fn quic_filter_fits_all_servers() {
        let lib = Lib::load(std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../../bin"))).unwrap();
        assert_eq!(quic_filter(&[]), None);
        let mixed: Vec<IpAddr> = (0..MAX_SERVERS as u16).map(|i| if i % 2 == 0 { ip(&format!("173.194.0.{i}")) } else { ip(&format!("2a00:1450:4001::{i:x}")) }).collect();
        lib.check(&quic_filter(&mixed).unwrap(), windivert::LAYER_NETWORK).unwrap();
        lib.check(FILTER, windivert::LAYER_NETWORK).unwrap();
        let s = Servers::default();
        (0..200u8).for_each(|i| s.add(IpAddr::from([10, 0, 0, i])));
        assert_eq!(s.list().len(), MAX_SERVERS);
        assert_eq!((s.list()[0], s.list()[9]), (IpAddr::from([10, 0, 0, 0]), IpAddr::from([10, 0, 0, 9])), "номера серверов не меняются");
        let set = s.set();
        s.clear();
        assert!(s.list().is_empty() && s.set() != set);
    }

    #[test]
    fn report_for_the_launcher_has_no_names_or_addresses() {
        let d = |host: &str, technique, outcome| Decision { id: 1, technique, outcome, time: String::new(), host: Some(host.into()), app: None, pid: None, handled: true, why: "", parts: 1 };
        let rows = [
            d("rr1---sn-a.googlevideo.com", Some("general"), Some(Outcome::Answered)),
            d("rr1---sn-a.googlevideo.com", Some("general"), Some(Outcome::Silent)),
            d("rr2---sn-a.googlevideo.com", Some("quic-block"), None),
            d("www.youtube.com", Some("general"), Some(Outcome::Answered)),
        ];
        let t = techs(rows.iter());
        assert_eq!((t["general"], t["quic-block"], t.len()), ((2, 1, 1), (1, 0, 0), 2));
        let text = json(&Run { token: "a1".into(), mode: Mode::Ws }, 1, 35, &View { small: 5, slots: vec![2, 3], ..Default::default() }, &t, 7, &Nets::default());
        assert!(text.contains("\"mode\":\"ws\"") && text.contains("\"slots\":[2,3]") && !text.contains("googlevideo"));
        assert_eq!(text.matches('{').count(), text.matches('}').count());
    }
}
