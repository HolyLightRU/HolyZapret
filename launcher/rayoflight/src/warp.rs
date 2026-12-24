use crate::flows::{Engine, Outcome};
use crate::packet::{self, Tcp};
use crate::run::Log;
use crate::windivert::{self, Address, Handle, Lib};
use crate::tls;
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const DEFAULT_PORT: u16 = 40000;
pub const RULE: &str = "HolyZapret RayOfLight WARP";
pub const WHY: &str = "через WARP";
const IP_KEEP: Duration = Duration::from_secs(30 * 60);
const CONN_KEEP: Duration = Duration::from_secs(15 * 60);
const WANT_HOLD: Duration = Duration::from_secs(5 * 60);
const MAX_IPS: usize = 256;
const HELLO_WAIT: Duration = Duration::from_secs(3);
const SOCKS_WAIT: Duration = Duration::from_secs(5);
const ANSWER_WAIT: Duration = Duration::from_secs(8);
const PUMP_WAKE: Duration = Duration::from_secs(2);

struct Conn {
    ip: IpAddr,
    port: u16,
    seen: Instant,
    held: u64,
}

pub struct Shared {
    pub proxy: u16,
    listen: AtomicU16,
    ips: Mutex<HashMap<IpAddr, Instant>>,
    version: AtomicU64,
    conns: Mutex<HashMap<u16, Conn>>,
    holds: AtomicU64,
    ready: AtomicBool,
    wanted: Mutex<Option<Instant>>,
    pub active: AtomicUsize,
    pub done: AtomicU64,
    pub answered: AtomicU64,
    force: Vec<String>,
}

impl Shared {
    pub fn new(proxy: u16, force: Vec<String>) -> Arc<Shared> {
        Arc::new(Shared {
            proxy,
            listen: AtomicU16::new(0),
            ips: Mutex::new(HashMap::new()),
            version: AtomicU64::new(0),
            conns: Mutex::new(HashMap::new()),
            holds: AtomicU64::new(0),
            ready: AtomicBool::new(false),
            wanted: Mutex::new(None),
            active: AtomicUsize::new(0),
            done: AtomicU64::new(0),
            answered: AtomicU64::new(0),
            force: force.into_iter().map(|h| h.to_ascii_lowercase()).collect(),
        })
    }

    pub fn forced(&self, host: &str) -> bool {
        self.force.iter().any(|f| host == f || host.ends_with(&format!(".{f}")))
    }

    pub fn ready(&self) -> bool {
        self.ready.load(Ordering::Relaxed) && self.listen.load(Ordering::Relaxed) != 0
    }

    pub fn set_listen(&self, port: u16) {
        self.listen.store(port, Ordering::Relaxed);
    }

    pub fn set_ready(&self, v: bool) {
        self.ready.store(v, Ordering::Relaxed);
    }

    pub fn want(&self, now: Instant) {
        if let Ok(mut w) = self.wanted.lock() {
            *w = Some(now);
        }
    }

    pub fn wanted(&self, now: Instant) -> bool {
        self.wanted.lock().ok().and_then(|w| *w).is_some_and(|t| now.saturating_duration_since(t) < WANT_HOLD)
    }

    pub fn add_ip(&self, ip: IpAddr, now: Instant) {
        if let Ok(mut m) = self.ips.lock() {
            if m.len() >= MAX_IPS && !m.contains_key(&ip) {
                return;
            }
            if m.insert(ip, now).is_none() {
                self.version.fetch_add(1, Ordering::SeqCst);
            }
        }
    }

    pub fn has_ip(&self, ip: &IpAddr) -> bool {
        self.ips.lock().is_ok_and(|m| m.contains_key(ip))
    }

    pub fn ip_count(&self) -> usize {
        self.ips.lock().map(|m| m.len()).unwrap_or(0)
    }

    fn snapshot(&self) -> (u64, Vec<IpAddr>) {
        let v = self.version.load(Ordering::SeqCst);
        let mut ips: Vec<IpAddr> = self.ips.lock().map(|m| m.keys().copied().collect()).unwrap_or_default();
        ips.sort();
        (v, ips)
    }

    pub fn prune(&self, now: Instant) {
        let Ok(busy) = self.conns.lock().map(|mut c| {
            c.retain(|_, v| v.held != 0 || now.saturating_duration_since(v.seen) < CONN_KEEP);
            c.values().filter(|v| v.held != 0).map(|v| v.ip).collect::<HashSet<IpAddr>>()
        }) else {
            return;
        };
        if let Ok(mut m) = self.ips.lock() {
            let before = m.len();
            m.retain(|ip, t| busy.contains(ip) || now.saturating_duration_since(*t) < IP_KEEP);
            if m.len() != before {
                self.version.fetch_add(1, Ordering::SeqCst);
            }
        }
    }

    fn started(&self, local_port: u16, ip: IpAddr, port: u16, now: Instant) {
        if let Ok(mut c) = self.conns.lock() {
            let fresh = || Conn { ip, port, seen: now, held: 0 };
            let v = c.entry(local_port).or_insert_with(fresh);
            if (v.ip, v.port) != (ip, port) {
                *v = fresh();
            }
            v.seen = now;
        }
    }

    fn hold(self: &Arc<Self>, local_port: u16) -> Option<Held> {
        let id = self.holds.fetch_add(1, Ordering::Relaxed) + 1;
        self.conns.lock().ok()?.get_mut(&local_port)?.held = id;
        Some(Held { shared: self.clone(), local_port, id })
    }

    fn let_go(&self, local_port: u16, id: u64, now: Instant) {
        let ip = self.conns.lock().ok().and_then(|mut c| {
            let v = c.get_mut(&local_port).filter(|v| v.held == id)?;
            v.held = 0;
            v.seen = now;
            Some(v.ip)
        });
        if let Some(ip) = ip {
            self.touch(ip, now);
        }
    }

    fn touch(&self, ip: IpAddr, now: Instant) {
        if let Ok(mut m) = self.ips.lock() {
            if let Some(t) = m.get_mut(&ip) {
                *t = now;
            }
        }
    }

    fn conn(&self, local_port: u16) -> Option<(IpAddr, u16)> {
        self.conns.lock().ok()?.get(&local_port).map(|v| (v.ip, v.port))
    }

    pub fn json(&self, now: Instant) -> String {
        format!(
            "\"warp\":{{\"ready\":{},\"wanted\":{},\"active\":{},\"ips\":{},\"done\":{},\"answered\":{}}},",
            self.ready(),
            self.wanted(now),
            self.active.load(Ordering::Relaxed),
            self.ip_count(),
            self.done.load(Ordering::Relaxed),
            self.answered.load(Ordering::Relaxed)
        )
    }
}

struct Held {
    shared: Arc<Shared>,
    local_port: u16,
    id: u64,
}

impl Drop for Held {
    fn drop(&mut self) {
        self.shared.let_go(self.local_port, self.id, Instant::now());
    }
}

fn v4_tcp(p: &[u8]) -> Option<usize> {
    let ihl = (*p.first()? & 0x0f) as usize * 4;
    (p.len() >= ihl + 20 && p[0] >> 4 == 4 && p[9] == 6).then_some(ihl)
}

fn swap_addrs(p: &mut [u8]) {
    let src: [u8; 4] = p[12..16].try_into().unwrap();
    let dst: [u8; 4] = p[16..20].try_into().unwrap();
    p[12..16].copy_from_slice(&dst);
    p[16..20].copy_from_slice(&src);
}

pub fn to_listener(p: &mut [u8], listen: u16) -> bool {
    let Some(ihl) = v4_tcp(p) else { return false };
    swap_addrs(p);
    p[ihl + 2..ihl + 4].copy_from_slice(&listen.to_be_bytes());
    packet::fix_checksums(p);
    true
}

pub fn to_app(p: &mut [u8], remote_port: u16) -> bool {
    let Some(ihl) = v4_tcp(p) else { return false };
    swap_addrs(p);
    p[ihl..ihl + 2].copy_from_slice(&remote_port.to_be_bytes());
    packet::fix_checksums(p);
    true
}

pub fn reset_for(t: &Tcp) -> Option<Vec<u8>> {
    let (IpAddr::V4(src), IpAddr::V4(dst)) = (t.src, t.dst) else { return None };
    let mut p = vec![0u8; 40];
    p[0] = 0x45;
    p[2..4].copy_from_slice(&40u16.to_be_bytes());
    p[6] = 0x40;
    p[8] = 64;
    p[9] = 6;
    p[12..16].copy_from_slice(&dst.octets());
    p[16..20].copy_from_slice(&src.octets());
    p[20..22].copy_from_slice(&t.dport.to_be_bytes());
    p[22..24].copy_from_slice(&t.sport.to_be_bytes());
    p[24..28].copy_from_slice(&t.ack.to_be_bytes());
    p[28..32].copy_from_slice(&t.seq.wrapping_add(t.payload().len() as u32).to_be_bytes());
    p[32] = 5 << 4;
    p[33] = 0x14;
    packet::fix_checksums(&mut p);
    Some(p)
}

pub fn inbound(addr: &Address) -> Address {
    let mut a = *addr;
    a.bits &= !(1 << 17);
    a
}

pub fn redirect_filter(listen: u16, ips: &[IpAddr]) -> Option<String> {
    let v4: Vec<String> = ips.iter().filter_map(|ip| if let IpAddr::V4(v) = ip { Some(format!("ip.DstAddr == {v}")) } else { None }).collect();
    if v4.is_empty() || listen == 0 {
        return None;
    }
    Some(format!(
        "outbound and !loopback and ip and tcp and (tcp.SrcPort == {listen} or ((tcp.DstPort == 443 or tcp.DstPort == 80) and ({})))",
        v4.join(" or ")
    ))
}

fn redirect_new(shared: &Shared, dst: &IpAddr, now: Instant) -> bool {
    if !shared.has_ip(dst) {
        return false;
    }
    if shared.ready() {
        return true;
    }
    shared.want(now);
    false
}

fn handle_packet(shared: &Shared, h: &Handle, buf: &mut [u8], addr: &Address) {
    let listen = shared.listen.load(Ordering::Relaxed);
    let Some(ihl) = v4_tcp(buf) else {
        let _ = h.send(buf, addr);
        return;
    };
    let sport = u16::from_be_bytes([buf[ihl], buf[ihl + 1]]);
    let dport = u16::from_be_bytes([buf[ihl + 2], buf[ihl + 3]]);
    let flags = buf[ihl + 13];
    if sport == listen {
        if let Some((_, rport)) = shared.conn(dport) {
            if to_app(buf, rport) {
                let _ = h.send_built(buf, &inbound(addr));
            }
        }
        return;
    }
    let dst = IpAddr::V4(Ipv4Addr::new(buf[16], buf[17], buf[18], buf[19]));
    let syn = flags & 0x02 != 0 && flags & 0x10 == 0;
    let now = Instant::now();
    if syn && redirect_new(shared, &dst, now) {
        shared.started(sport, dst, dport, now);
    }
    match shared.conn(sport) {
        Some((ip, port)) if ip == dst && port == dport => {
            if to_listener(buf, listen) {
                let _ = h.send_built(buf, &inbound(addr));
            }
        }
        _ => {
            let _ = h.send(buf, addr);
        }
    }
}

fn socks_connect(proxy: u16, host: Option<&str>, ip: IpAddr, port: u16) -> std::io::Result<TcpStream> {
    let mut s = TcpStream::connect_timeout(&SocketAddr::from((Ipv4Addr::LOCALHOST, proxy)), SOCKS_WAIT)?;
    s.set_read_timeout(Some(SOCKS_WAIT))?;
    s.set_nodelay(true)?;
    s.write_all(&[5, 1, 0])?;
    let mut r = [0u8; 2];
    s.read_exact(&mut r)?;
    if r != [5, 0] {
        return Err(std::io::Error::other("прокси WARP не принял приветствие"));
    }
    let mut req = vec![5, 1, 0];
    match (host, ip) {
        (Some(h), _) if !h.is_empty() && h.len() < 256 => {
            req.push(3);
            req.push(h.len() as u8);
            req.extend_from_slice(h.as_bytes());
        }
        (_, IpAddr::V4(v)) => {
            req.push(1);
            req.extend_from_slice(&v.octets());
        }
        (_, IpAddr::V6(v)) => {
            req.push(4);
            req.extend_from_slice(&v.octets());
        }
    }
    req.extend_from_slice(&port.to_be_bytes());
    s.write_all(&req)?;
    let mut head = [0u8; 4];
    s.read_exact(&mut head)?;
    if head[1] != 0 {
        return Err(std::io::Error::other(format!("прокси WARP отказал, код {}", head[1])));
    }
    let rest = match head[3] {
        1 => 4 + 2,
        4 => 16 + 2,
        3 => {
            let mut n = [0u8; 1];
            s.read_exact(&mut n)?;
            n[0] as usize + 2
        }
        _ => return Err(std::io::Error::other("прокси WARP ответил непонятно")),
    };
    let mut skip = vec![0u8; rest];
    s.read_exact(&mut skip)?;
    Ok(s)
}

fn host_of(first: &[u8], port: u16) -> Option<String> {
    if port == 443 {
        return tls::sni(first);
    }
    crate::profiles::http_host(first)
}

fn readable(s: &TcpStream) -> bool {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{POLLRDNORM, WSAPOLLFD, WSAPoll};
    let mut p = WSAPOLLFD { fd: s.as_raw_socket() as _, events: POLLRDNORM, revents: 0 };
    unsafe { WSAPoll(&mut p, 1, PUMP_WAKE.as_millis() as i32) != 0 }
}

fn pump(mut from: TcpStream, mut to: TcpStream, broken: &AtomicBool) {
    let mut buf = vec![0u8; 32 * 1024];
    while !broken.load(Ordering::Relaxed) {
        if !readable(&from) {
            continue;
        }
        match from.read(&mut buf) {
            Ok(0) => {
                let _ = to.shutdown(Shutdown::Write);
                return;
            }
            Ok(n) if to.write_all(&buf[..n]).is_ok() => {}
            _ => broken.store(true, Ordering::Relaxed),
        }
    }
    let _ = to.shutdown(Shutdown::Both);
    let _ = from.shutdown(Shutdown::Both);
}

fn serve<A: Clone + Send + 'static>(shared: Arc<Shared>, engine: Arc<Mutex<Engine<A>>>, mut app: TcpStream, ip: IpAddr, local_port: u16, port: u16, log: Arc<Log>) {
    shared.active.fetch_add(1, Ordering::Relaxed);
    let _held = shared.hold(local_port);
    let _ = app.set_nodelay(true);
    let _ = app.set_read_timeout(Some(HELLO_WAIT));
    let mut first = vec![0u8; 16 * 1024];
    let n = app.read(&mut first).unwrap_or(0);
    first.truncate(n);
    let host = host_of(&first, port);
    let result = socks_connect(shared.proxy, host.as_deref(), ip, port).and_then(|mut s| {
        s.write_all(&first)?;
        s.set_read_timeout(Some(ANSWER_WAIT))?;
        let mut answer = vec![0u8; 16 * 1024];
        let n = s.read(&mut answer)?;
        answer.truncate(n);
        Ok((s, answer))
    });
    let ok = matches!(&result, Ok((_, a)) if !a.is_empty());
    shared.done.fetch_add(1, Ordering::Relaxed);
    if ok {
        shared.answered.fetch_add(1, Ordering::Relaxed);
        shared.touch(ip, Instant::now());
    }
    if let Err(e) = &result {
        log.line(&format!("WARP: {} — {e}", host.as_deref().unwrap_or("без имени")));
    }
    if let Ok(mut e) = engine.lock() {
        e.warp_settle(host.clone(), local_port, ip, port, if ok { Outcome::Answered } else { Outcome::Silent }, Instant::now());
    }
    if let Ok((s, answer)) = result {
        if !answer.is_empty() && app.write_all(&answer).is_ok() {
            let _ = app.set_read_timeout(None);
            let _ = s.set_read_timeout(None);
            if let (Ok(a2), Ok(s2)) = (app.try_clone(), s.try_clone()) {
                let broken = AtomicBool::new(false);
                std::thread::scope(|t| {
                    t.spawn(|| pump(a2, s2, &broken));
                    pump(s, app, &broken);
                });
            }
        }
    }
    shared.active.fetch_sub(1, Ordering::Relaxed);
}

fn netsh(args: &[&str]) {
    use std::os::windows::process::CommandExt;
    let _ = std::process::Command::new(crate::sys::system_tool("netsh")).args(args).creation_flags(0x0800_0000).output();
}

static RULE_OWNER: Mutex<u64> = Mutex::new(0);

fn firewall(on: bool) {
    let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default();
    netsh(&["advfirewall", "firewall", "delete", "rule", &format!("name={RULE}")]);
    if on && !exe.is_empty() {
        netsh(&["advfirewall", "firewall", "add", "rule", &format!("name={RULE}"), "dir=in", "action=allow", &format!("program={exe}"), "protocol=TCP", "profile=any"]);
    }
}

fn take_rule() -> u64 {
    let mut owner = RULE_OWNER.lock().unwrap_or_else(|e| e.into_inner());
    *owner += 1;
    firewall(true);
    *owner
}

fn drop_rule(mine: u64) {
    let owner = RULE_OWNER.lock().unwrap_or_else(|e| e.into_inner());
    if *owner == mine {
        firewall(false);
    }
}

const ACCEPT_IDLE: Duration = Duration::from_millis(50);

pub fn start<A: Clone + Send + 'static>(lib: Lib, priority: i16, shared: Arc<Shared>, engine: Arc<Mutex<Engine<A>>>, ended: Arc<AtomicBool>, log: Arc<Log>) -> Result<(), String> {
    let listener = crate::ports::tcp(Ipv4Addr::UNSPECIFIED).map_err(|e| format!("WARP: не открылся порт для перенаправления: {e}"))?;
    let listen = listener.local_addr().map_err(|e| e.to_string())?.port();
    listener.set_nonblocking(true).map_err(|e| format!("WARP: {e}"))?;
    shared.listen.store(listen, Ordering::Relaxed);
    let rule = take_rule();
    log.line(&format!("WARP: последний шаг самоподстройки, прокси 127.0.0.1:{}, перенаправление на порт {listen}", shared.proxy));
    {
        let (shared, ended) = (shared.clone(), ended.clone());
        std::thread::spawn(move || {
            let mut was = None;
            while !ended.load(Ordering::SeqCst) {
                let up = TcpStream::connect_timeout(&SocketAddr::from((Ipv4Addr::LOCALHOST, shared.proxy)), Duration::from_millis(500)).is_ok();
                shared.set_ready(up);
                if was != Some(up) {
                    was = Some(up);
                }
                shared.prune(Instant::now());
                for _ in 0..25 {
                    if ended.load(Ordering::SeqCst) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(200));
                }
            }
            drop_rule(rule);
        });
    }
    {
        let (shared, engine, log, ended) = (shared.clone(), engine.clone(), log.clone(), ended.clone());
        std::thread::spawn(move || {
            while !ended.load(Ordering::SeqCst) {
                let app = match listener.accept() {
                    Ok((app, _)) => app,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(ACCEPT_IDLE);
                        continue;
                    }
                    Err(_) => {
                        std::thread::sleep(ACCEPT_IDLE);
                        continue;
                    }
                };
                if app.set_nonblocking(false).is_err() {
                    continue;
                }
                let Ok(peer) = app.peer_addr() else { continue };
                let Some((ip, port)) = shared.conn(peer.port()).filter(|(ip, _)| *ip == peer.ip()) else {
                    drop(app);
                    continue;
                };
                let (shared, engine, log) = (shared.clone(), engine.clone(), log.clone());
                let local_port = peer.port();
                std::thread::spawn(move || serve(shared, engine, app, ip, local_port, port, log));
            }
        });
    }
    std::thread::spawn(move || {
        let mut current: Option<(u64, Option<Arc<Handle>>)> = None;
        while !ended.load(Ordering::SeqCst) {
            let (version, ips) = shared.snapshot();
            if current.as_ref().map(|c| c.0) != Some(version) {
                let next = redirect_filter(listen, &ips).and_then(|f| match lib.open(&f, windivert::LAYER_NETWORK, priority, 0) {
                    Ok(h) => Some(Arc::new(h)),
                    Err(e) => {
                        log.line(&format!("WARP: перехват не включился: {e}"));
                        None
                    }
                });
                if let Some(h) = &next {
                    let (h, shared) = (h.clone(), shared.clone());
                    std::thread::spawn(move || {
                        let mut buf = vec![0u8; windivert::MAX_PACKET];
                        while let Some((len, addr)) = h.recv(&mut buf) {
                            handle_packet(&shared, &h, &mut buf[..len], &addr);
                        }
                    });
                }
                if let Some((_, Some(old))) = current.take() {
                    old.shutter().no_more();
                }
                current = Some((version, next));
            }
            std::thread::sleep(Duration::from_millis(300));
        }
        if let Some((_, Some(h))) = current {
            h.shutter().shutdown();
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn syn(src: [u8; 4], sport: u16, dst: [u8; 4], dport: u16) -> Vec<u8> {
        let mut p = vec![0u8; 40];
        p[0] = 0x45;
        p[2..4].copy_from_slice(&40u16.to_be_bytes());
        p[8] = 128;
        p[9] = 6;
        p[12..16].copy_from_slice(&src);
        p[16..20].copy_from_slice(&dst);
        p[20..22].copy_from_slice(&sport.to_be_bytes());
        p[22..24].copy_from_slice(&dport.to_be_bytes());
        p[24..28].copy_from_slice(&1000u32.to_be_bytes());
        p[32] = 5 << 4;
        p[33] = 0x02;
        packet::fix_checksums(&mut p);
        p
    }

    #[test]
    fn rewrites_round_trip_through_listener() {
        let mut out = syn([192, 168, 1, 10], 50000, [104, 16, 1, 1], 443);
        assert!(to_listener(&mut out, 40400));
        let t = packet::parse(&out).unwrap();
        assert_eq!((t.src, t.sport, t.dst, t.dport), ("104.16.1.1".parse().unwrap(), 50000, "192.168.1.10".parse().unwrap(), 40400));
        let mut reply = syn([192, 168, 1, 10], 40400, [104, 16, 1, 1], 50000);
        assert!(to_app(&mut reply, 443));
        let r = packet::parse(&reply).unwrap();
        assert_eq!((r.src, r.sport, r.dst, r.dport), ("104.16.1.1".parse().unwrap(), 443, "192.168.1.10".parse().unwrap(), 50000));
        let mut copy = reply.clone();
        packet::fix_checksums(&mut copy);
        assert_eq!(copy, reply);
    }

    #[test]
    fn reset_goes_back_to_the_app() {
        let p = syn([192, 168, 1, 10], 50000, [104, 16, 1, 1], 443);
        let t = packet::parse(&p).unwrap();
        let r = reset_for(&t).unwrap();
        let rt = packet::parse(&r).unwrap();
        assert_eq!((rt.src, rt.sport, rt.dst, rt.dport, rt.flags), (t.dst, 443, t.src, 50000, 0x14));
        assert_eq!(rt.seq, t.ack);
    }

    #[test]
    fn filter_lists_only_ipv4_targets() {
        assert_eq!(redirect_filter(40400, &[]), None);
        let f = redirect_filter(40400, &["104.16.1.1".parse().unwrap(), "2606:4700::1".parse().unwrap()]).unwrap();
        assert!(f.contains("tcp.SrcPort == 40400") && f.contains("ip.DstAddr == 104.16.1.1") && !f.contains("2606"));
        assert_eq!(f.matches('(').count(), f.matches(')').count());
        let s = Shared::new(DEFAULT_PORT, vec!["Example.org".into()]);
        assert!(s.forced("www.example.org") && s.forced("example.org") && !s.forced("notexample.org"));
        let now = Instant::now();
        s.add_ip("104.16.1.1".parse().unwrap(), now);
        assert!(s.has_ip(&"104.16.1.1".parse().unwrap()));
        assert!(!s.wanted(now));
        s.want(now);
        assert!(s.wanted(now) && !s.wanted(now + WANT_HOLD));
        s.prune(now + IP_KEEP);
        assert_eq!(s.ip_count(), 0);
    }

    const HOUR: Duration = Duration::from_secs(3600);

    fn known(ip: &str) -> (Arc<Shared>, IpAddr, Instant) {
        let (s, ip, now) = (Shared::new(DEFAULT_PORT, vec![]), ip.parse().unwrap(), Instant::now());
        s.add_ip(ip, now);
        (s, ip, now)
    }

    #[test]
    fn live_connection_is_kept_for_as_long_as_it_lasts() {
        let (s, ip, t0) = known("64.233.164.134");
        s.started(50000, ip, 443, t0);
        let held = s.hold(50000).unwrap();
        for h in [1, 5, 24] {
            s.prune(t0 + HOUR * h);
            assert!(s.conn(50000) == Some((ip, 443)) && s.has_ip(&ip), "через {h} ч");
        }
        s.started(50000, ip, 443, t0 + HOUR * 24);
        s.prune(t0 + HOUR * 30);
        assert!(s.conn(50000).is_some(), "повторный SYN не отменяет живое соединение");

        let end = t0 + HOUR * 30;
        s.let_go(50000, held.id, end);
        s.prune(end + CONN_KEEP - Duration::from_secs(1));
        assert!(s.conn(50000).is_some(), "последние пакеты закрытия ещё должны пройти");
        s.prune(end + CONN_KEEP);
        assert!(s.conn(50000).is_none() && s.has_ip(&ip), "адрес нужен для быстрого переподключения");
        s.prune(end + IP_KEEP);
        assert!(!s.has_ip(&ip));
    }

    #[test]
    fn connection_that_was_never_served_is_forgotten() {
        let (s, ip, t0) = known("64.233.164.134");
        s.started(50000, ip, 443, t0);
        s.prune(t0 + CONN_KEEP);
        assert!(s.conn(50000).is_none() && s.has_ip(&ip));
        s.prune(t0 + IP_KEEP);
        assert!(!s.has_ip(&ip));
        assert!(s.hold(50000).is_none());
    }

    #[test]
    fn old_connection_does_not_release_a_new_one_on_the_same_port() {
        let (s, first, t0) = known("64.233.164.134");
        let second: IpAddr = "104.16.1.1".parse().unwrap();
        s.add_ip(second, t0);
        s.started(50000, first, 443, t0);
        let old = s.hold(50000).unwrap();
        s.started(50000, second, 443, t0);
        let new = s.hold(50000).unwrap();
        drop(old);
        s.prune(t0 + HOUR * 5);
        assert_eq!(s.conn(50000), Some((second, 443)));
        assert!(s.has_ip(&second) && !s.has_ip(&first));
        drop(new);
        s.prune(Instant::now() + CONN_KEEP);
        assert!(s.conn(50000).is_none());
    }

    fn fake_proxy(listener: std::net::TcpListener, stubborn: Option<std::sync::mpsc::Receiver<()>>) -> std::thread::JoinHandle<usize> {
        std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut greet = [0u8; 3];
            s.read_exact(&mut greet).unwrap();
            s.write_all(&[5, 0]).unwrap();
            let mut head = [0u8; 4];
            s.read_exact(&mut head).unwrap();
            assert_eq!((head[1], head[3]), (1, 1));
            let mut addr = [0u8; 6];
            s.read_exact(&mut addr).unwrap();
            s.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).unwrap();
            let (mut buf, mut total) = ([0u8; 4096], 0);
            while let Ok(n) = s.read(&mut buf) {
                if n == 0 || s.write_all(&buf[..n]).is_err() {
                    break;
                }
                total += n;
            }
            if let Some(wait) = stubborn {
                let _ = wait.recv();
            }
            total
        })
    }

    fn echo(app: &mut TcpStream, text: &[u8]) {
        app.write_all(text).unwrap();
        let mut back = vec![0u8; text.len()];
        app.read_exact(&mut back).unwrap();
        assert_eq!(back, text);
    }

    fn killed(app: TcpStream) {
        use std::os::windows::io::AsRawSocket;
        use windows_sys::Win32::Networking::WinSock::{LINGER, SO_LINGER, SOL_SOCKET, setsockopt};
        let l = LINGER { l_onoff: 1, l_linger: 0 };
        let set = unsafe { setsockopt(app.as_raw_socket() as _, SOL_SOCKET, SO_LINGER, &l as *const LINGER as *const u8, std::mem::size_of::<LINGER>() as i32) };
        assert_eq!(set, 0);
    }

    #[test]
    fn served_connection_holds_its_place_and_frees_it_on_close() {
        use crate::desync::Config;
        use crate::flows::Lists;
        for abrupt in [false, true] {
            let proxy = crate::ports::tcp(Ipv4Addr::LOCALHOST).unwrap();
            let s = Shared::new(proxy.local_addr().unwrap().port(), vec![]);
            let (release, wait) = std::sync::mpsc::channel();
            let far = fake_proxy(proxy, abrupt.then_some(wait));
            let front = crate::ports::tcp(Ipv4Addr::LOCALHOST).unwrap();
            let mut app = TcpStream::connect(front.local_addr().unwrap()).unwrap();
            app.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let (inner, _) = front.accept().unwrap();
            let port = app.local_addr().unwrap().port();
            let ip: IpAddr = "64.233.164.134".parse().unwrap();
            let t0 = Instant::now();
            s.add_ip(ip, t0);
            s.started(port, ip, 443, t0);
            let engine: Arc<Mutex<Engine<u8>>> = Arc::new(Mutex::new(Engine::new(Config::general(vec![0; 681]).unwrap(), Lists::default(), Box::new(|_| {}))));
            let worker = {
                let (s, engine) = (s.clone(), engine.clone());
                std::thread::spawn(move || serve(s, engine, inner, ip, port, 443, Arc::new(Log::open(None))))
            };
            echo(&mut app, b"first");
            s.prune(t0 + HOUR * 5);
            assert!(s.conn(port).is_some() && s.has_ip(&ip));
            assert_eq!(s.active.load(Ordering::Relaxed), 1);
            echo(&mut app, b"five hours later");
            if abrupt {
                killed(app);
            } else {
                drop(app);
            }
            let until = Instant::now() + Duration::from_secs(5);
            while !worker.is_finished() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(worker.is_finished(), "сервер молчит, но программы уже нет: ждать нечего");
            worker.join().unwrap();
            let _ = release.send(());
            assert_eq!(far.join().unwrap(), 21);
            assert_eq!(s.active.load(Ordering::Relaxed), 0);
            s.prune(Instant::now() + CONN_KEEP);
            assert!(s.conn(port).is_none());
        }
    }

    #[test]
    fn new_connections_go_direct_and_ask_for_warp_while_proxy_is_down() {
        let s = Shared::new(40000, vec![]);
        let ip: IpAddr = "104.16.1.1".parse().unwrap();
        let other: IpAddr = "104.16.1.2".parse().unwrap();
        let now = Instant::now();
        s.add_ip(ip, now);
        s.set_listen(40400);
        assert!(!redirect_new(&s, &other, now));
        assert!(!s.wanted(now));
        s.set_ready(false);
        assert!(!redirect_new(&s, &ip, now));
        assert!(s.wanted(now));
        s.set_ready(true);
        assert!(redirect_new(&s, &ip, now));
    }
}
