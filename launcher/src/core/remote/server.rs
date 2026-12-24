use super::ss::{self, KEY, Salts};
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::oneshot;
use tokio::time::timeout;

const HANDSHAKE: Duration = Duration::from_secs(20);
const IDLE: Duration = Duration::from_secs(600);
const STRIKES: u32 = 20;
const STRIKE_WINDOW: Duration = Duration::from_secs(600);
const MAX_PEERS: usize = 1024;
const MAX_SESSIONS: usize = 512;
const DEVICES: usize = 16;
pub const PROBE: usize = 32;
pub const EARLY: &str = "соединение оборвалось до первых данных";
const EARLY_WINDOW: Duration = Duration::from_secs(600);
const EARLY_SIGN: usize = 5;
const UDP_IDLE: Duration = Duration::from_secs(120);
const UDP_SESSIONS: usize = 256;
const UDP_NAMES: usize = 64;

#[derive(Clone, Debug)]
pub struct Device {
    pub ip: IpAddr,
    pub last: Instant,
    pub down: u64,
    pub open: usize,
}

#[derive(Default)]
pub struct Stats {
    pub running: AtomicBool,
    pub active: AtomicUsize,
    pub total: AtomicUsize,
    pub refused: AtomicUsize,
    pub udp: AtomicUsize,
    pub failed: AtomicUsize,
    pub up: AtomicU64,
    pub down: AtomicU64,
    pub last_error: Mutex<String>,
    devices: Mutex<HashMap<IpAddr, Device>>,
    strikes: Mutex<HashMap<IpAddr, (u32, Instant)>>,
    probe: Mutex<Option<[u8; PROBE]>>,
    reasons: Mutex<Vec<(&'static str, usize)>>,
    early: Mutex<HashMap<IpAddr, Vec<Instant>>>,
    last_ok: Mutex<HashMap<IpAddr, Instant>>,
    pub probed: Mutex<Option<IpAddr>>,
}

impl Stats {
    pub fn devices(&self) -> Vec<Device> {
        let mut v: Vec<Device> = self.devices.lock().map(|d| d.values().cloned().collect()).unwrap_or_default();
        v.sort_by_key(|d| std::cmp::Reverse(d.last));
        v
    }

    pub(super) fn device(&self, ip: IpAddr, f: impl FnOnce(&mut Device)) {
        let Ok(mut m) = self.devices.lock() else { return };
        if !m.contains_key(&ip) && m.len() >= DEVICES {
            if let Some(old) = m.values().filter(|d| d.open == 0).min_by_key(|d| d.last).map(|d| d.ip) {
                m.remove(&old);
            }
        }
        let d = m.entry(ip).or_insert(Device { ip, last: Instant::now(), down: 0, open: 0 });
        d.last = Instant::now();
        f(d);
    }

    pub(super) fn refuse(&self, why: &'static str) {
        self.refused.fetch_add(1, Ordering::Relaxed);
        let Ok(mut r) = self.reasons.lock() else { return };
        match r.iter_mut().find(|(w, _)| *w == why) {
            Some(e) => e.1 += 1,
            None => r.push((why, 1)),
        }
    }

    pub fn reasons(&self) -> Vec<(&'static str, usize)> {
        let mut r = self.reasons.lock().map(|r| r.clone()).unwrap_or_default();
        r.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
        r
    }

    fn banned(&self, ip: IpAddr, now: Instant) -> bool {
        self.strikes.lock().map(|m| m.get(&ip).is_some_and(|(n, t)| *n >= STRIKES && now.saturating_duration_since(*t) < STRIKE_WINDOW)).unwrap_or(false)
    }

    fn strike(&self, ip: IpAddr, now: Instant) {
        self.refuse("неверный ключ Shadowsocks или не Shadowsocks");
        let Ok(mut m) = self.strikes.lock() else { return };
        if m.len() >= MAX_PEERS {
            m.retain(|_, (_, t)| now.saturating_duration_since(*t) < STRIKE_WINDOW);
        }
        if m.len() >= MAX_PEERS && !m.contains_key(&ip) {
            return;
        }
        let e = m.entry(ip).or_insert((0, now));
        if now.saturating_duration_since(e.1) >= STRIKE_WINDOW {
            *e = (0, now);
        }
        e.0 += 1;
        e.1 = now;
    }

    pub(super) fn cut_early(&self, ip: IpAddr) {
        self.refuse(EARLY);
        let Ok(mut m) = self.early.lock() else { return };
        let now = Instant::now();
        m.retain(|_, q| {
            q.retain(|t| now.saturating_duration_since(*t) < EARLY_WINDOW);
            !q.is_empty()
        });
        if m.len() >= MAX_PEERS && !m.contains_key(&ip) {
            return;
        }
        let q = m.entry(ip).or_default();
        if q.len() >= 64 {
            q.remove(0);
        }
        q.push(now);
    }

    pub fn looks_whitelisted(&self) -> bool {
        let now = Instant::now();
        let ok = self.last_ok.lock().map(|m| m.clone()).unwrap_or_default();
        let Ok(m) = self.early.lock() else { return false };
        m.iter().any(|(ip, q)| {
            let since = ok.get(ip).copied();
            q.iter().filter(|t| now.saturating_duration_since(**t) < EARLY_WINDOW && since.is_none_or(|s| **t > s)).count() >= EARLY_SIGN
        })
    }

    pub(super) fn open(self: &Arc<Self>, ip: IpAddr) -> Open {
        if let Ok(mut m) = self.last_ok.lock() {
            if m.len() >= MAX_PEERS && !m.contains_key(&ip) {
                m.clear();
            }
            m.insert(ip, Instant::now());
        }
        self.active.fetch_add(1, Ordering::Relaxed);
        self.total.fetch_add(1, Ordering::Relaxed);
        self.device(ip, |d| d.open += 1);
        Open(self.clone(), ip)
    }

    pub fn expect_probe(&self, token: [u8; PROBE]) {
        if let Ok(mut p) = self.probe.lock() {
            *p = Some(token);
        }
        if let Ok(mut p) = self.probed.lock() {
            *p = None;
        }
    }

    pub fn end_probe(&self) {
        if let Ok(mut p) = self.probe.lock() {
            *p = None;
        }
    }

    fn pending_probe(&self) -> Option<[u8; PROBE]> {
        self.probe.lock().ok().and_then(|p| *p)
    }

    pub(super) fn error(&self, e: String) {
        self.failed.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut l) = self.last_error.lock() {
            *l = e;
        }
    }
}

pub struct Handle {
    stop: Option<oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
    pub stats: Arc<Stats>,
    pub port: u16,
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.stats.running.store(false, Ordering::Relaxed);
        if let Some(s) = self.stop.take() {
            let _ = s.send(());
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

pub type Dial = Arc<dyn Fn(String, u16) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<TcpStream>> + Send>> + Send + Sync>;

pub fn internet() -> Dial {
    Arc::new(|host, port| Box::pin(async move { crate::core::lanproxy::dial(&host, port, false, crate::core::tgwarp::via()).await }))
}

#[derive(Clone)]
pub enum Mode {
    Shadowsocks([u8; KEY]),
    Vless(Arc<super::vless::Keys>),
}

#[cfg(test)]
pub fn start(bind: &str, port: u16, psk: [u8; KEY], dial: Dial) -> anyhow::Result<Handle> {
    start_mode(bind, port, Mode::Shadowsocks(psk), dial)
}

pub fn start_mode(bind: &str, port: u16, mode: Mode, dial: Dial) -> anyhow::Result<Handle> {
    let listener = std::net::TcpListener::bind((bind, port)).map_err(|e| anyhow::anyhow!("порт {port} занят или недоступен: {e}"))?;
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();
    let udp = std::net::UdpSocket::bind((bind, port)).map_err(|e| anyhow::anyhow!("UDP-порт {port} занят или недоступен: {e}"))?;
    udp.set_nonblocking(true)?;
    let stats = Arc::new(Stats::default());
    stats.running.store(true, Ordering::Relaxed);
    let st = stats.clone();
    let (tx, rx) = oneshot::channel();
    let thread = std::thread::Builder::new().name("remote-proxy".into()).spawn(move || {
        let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else { return };
        rt.block_on(async move {
            let Ok(listener) = TcpListener::from_std(listener) else { return };
            let Ok(udp) = UdpSocket::from_std(udp) else { return };
            let (stop_udp_tx, stop_udp) = oneshot::channel();
            let datagrams = match &mode {
                Mode::Shadowsocks(psk) => Some(tokio::spawn(serve_udp(Arc::new(udp), *psk, st.clone(), stop_udp))),
                Mode::Vless(_) => None,
            };
            serve(listener, mode, st, dial, rx).await;
            let _ = stop_udp_tx.send(());
            if let Some(d) = datagrams {
                let _ = d.await;
            }
        });
        rt.shutdown_timeout(Duration::from_secs(1));
    })?;
    Ok(Handle { stop: Some(tx), thread: Some(thread), stats, port })
}

async fn serve(listener: TcpListener, mode: Mode, stats: Arc<Stats>, dial: Dial, mut stop: oneshot::Receiver<()>) {
    let salts = Arc::new(Salts::default());
    loop {
        tokio::select! {
            _ = &mut stop => break,
            r = listener.accept() => {
                let Ok((s, peer)) = r else { continue };
                let ip = peer.ip();
                if stats.banned(ip, Instant::now()) || stats.active.load(Ordering::Relaxed) >= MAX_SESSIONS {
                    let _ = s.set_zero_linger();
                    continue;
                }
                let (stats, salts, dial, mode) = (stats.clone(), salts.clone(), dial.clone(), mode.clone());
                tokio::spawn(async move {
                    if let Some(token) = stats.pending_probe() {
                        if is_probe(&s, &token).await {
                            if let Ok(mut p) = stats.probed.lock() {
                                *p = Some(ip);
                            }
                            return;
                        }
                    }
                    match mode {
                        Mode::Shadowsocks(psk) => session(s, ip, psk, salts, stats, dial).await,
                        Mode::Vless(keys) => super::vless::session(s, ip, keys, stats, dial).await,
                    }
                });
            }
        }
    }
}

struct Relay {
    peer: Arc<Mutex<std::net::SocketAddr>>,
    key: ring::aead::LessSafeKey,
    window: ss::Window,
    out: Arc<UdpSocket>,
    names: Arc<Mutex<HashMap<String, std::net::SocketAddr>>>,
    last: Instant,
    task: tokio::task::JoinHandle<()>,
}

async fn back_to_phone(out: Arc<UdpSocket>, main: Arc<UdpSocket>, psk: [u8; KEY], client: u64, peer: Arc<Mutex<std::net::SocketAddr>>, stats: Arc<Stats>) {
    let mut sid = [0u8; 8];
    if getrandom::fill(&mut sid).is_err() {
        return;
    }
    let server = u64::from_be_bytes(sid);
    let Some(key) = ss::packet_key(&psk, server) else { return };
    let hk = ss::HeaderKey::new(&psk);
    let mut id = 0u64;
    let mut buf = vec![0u8; 65536];
    loop {
        let Ok((n, from)) = out.recv_from(&mut buf).await else { return };
        if !outside(&from.ip()) {
            continue;
        }
        let pkt = ss::seal_reply(&hk, &key, server, id, client, from, &buf[..n], ss::unix_now());
        id += 1;
        let Ok(to) = peer.lock().map(|p| *p) else { return };
        if main.send_to(&pkt, to).await.is_ok() {
            stats.down.fetch_add(n as u64, Ordering::Relaxed);
            stats.device(to.ip(), |d| d.down += n as u64);
        }
    }
}

async fn target(host: &str, port: u16, names: &Mutex<HashMap<String, std::net::SocketAddr>>) -> Option<std::net::SocketAddr> {
    let addr = match host.parse::<IpAddr>() {
        Ok(ip) => std::net::SocketAddr::new(ip, port),
        Err(_) => {
            let key = format!("{host}:{port}");
            let known = names.lock().ok()?.get(&key).copied();
            match known {
                Some(a) => a,
                None => {
                    let a = timeout(Duration::from_secs(5), tokio::net::lookup_host((host, port))).await.ok()?.ok()?.find(std::net::SocketAddr::is_ipv4)?;
                    if let Ok(mut m) = names.lock() {
                        if m.len() >= UDP_NAMES {
                            m.clear();
                        }
                        m.insert(key, a);
                    }
                    a
                }
            }
        }
    };
    (addr.is_ipv4() && outside(&addr.ip())).then_some(addr)
}

pub(super) fn outside(ip: &IpAddr) -> bool {
    crate::core::lanproxy::public(ip) || (cfg!(test) && ip.is_loopback())
}

async fn serve_udp(sock: Arc<UdpSocket>, psk: [u8; KEY], stats: Arc<Stats>, mut stop: oneshot::Receiver<()>) {
    let hk = ss::HeaderKey::new(&psk);
    let mut relays: HashMap<u64, Relay> = HashMap::new();
    let mut tick = tokio::time::interval(Duration::from_secs(10));
    let mut buf = vec![0u8; 65536];
    loop {
        tokio::select! {
            _ = &mut stop => break,
            _ = tick.tick() => {
                relays.retain(|_, r| {
                    let keep = r.last.elapsed() < UDP_IDLE;
                    if !keep {
                        r.task.abort();
                    }
                    keep
                });
            }
            r = sock.recv_from(&mut buf) => {
                let Ok((n, from)) = r else { continue };
                let pkt = &buf[..n];
                let Some((client, id, head)) = ss::packet_ids(&hk, pkt) else { continue };
                let now = ss::unix_now();
                if !relays.contains_key(&client) {
                    if relays.len() >= UDP_SESSIONS {
                        continue;
                    }
                    let Some(key) = ss::packet_key(&psk, client) else { continue };
                    if ss::open_packet(&key, &head, pkt, now).is_err() {
                        stats.refuse("UDP с неверным ключом");
                        continue;
                    }
                    let Ok(out) = UdpSocket::bind("0.0.0.0:0").await else { continue };
                    let out = Arc::new(out);
                    let peer = Arc::new(Mutex::new(from));
                    let task = tokio::spawn(back_to_phone(out.clone(), sock.clone(), psk, client, peer.clone(), stats.clone()));
                    stats.udp.fetch_add(1, Ordering::Relaxed);
                    relays.insert(client, Relay { peer, key, window: ss::Window::default(), out, names: Arc::new(Mutex::new(HashMap::new())), last: Instant::now(), task });
                }
                let Some(r) = relays.get_mut(&client) else { continue };
                if !r.window.fresh(id) {
                    continue;
                }
                let Ok(d) = ss::open_packet(&r.key, &head, pkt, now) else { continue };
                r.window.mark(id);
                r.last = Instant::now();
                if let Ok(mut p) = r.peer.lock() {
                    *p = from;
                }
                stats.device(from.ip(), |_| {});
                let (out, names, st) = (r.out.clone(), r.names.clone(), stats.clone());
                tokio::spawn(async move {
                    if let Some(to) = target(&d.host, d.port, &names).await {
                        if out.send_to(&d.payload, to).await.is_ok() {
                            st.up.fetch_add(d.payload.len() as u64, Ordering::Relaxed);
                        }
                    }
                });
            }
        }
    }
    for r in relays.values() {
        r.task.abort();
    }
}

async fn is_probe(s: &TcpStream, token: &[u8; PROBE]) -> bool {
    let mut buf = [0u8; PROBE];
    let until = Instant::now() + Duration::from_secs(2);
    while Instant::now() < until {
        match timeout(Duration::from_millis(200), s.peek(&mut buf)).await {
            Ok(Ok(n)) if n >= PROBE => return buf == *token,
            Ok(Ok(n)) if n > 0 && buf[..n] != token[..n] => return false,
            Ok(Ok(0)) | Ok(Err(_)) => return false,
            _ => {}
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    false
}

pub(super) struct Open(Arc<Stats>, IpAddr);

impl Drop for Open {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::Relaxed);
        self.0.device(self.1, |d| d.open = d.open.saturating_sub(1));
    }
}

async fn session(mut s: TcpStream, ip: IpAddr, psk: [u8; KEY], salts: Arc<Salts>, stats: Arc<Stats>, dial: Dial) {
    let req = match timeout(HANDSHAKE, ss::accept(&mut s, &psk, &salts, ss::unix_now())).await {
        Ok(Ok(r)) => r,
        Ok(Err(ss::Reject::Short)) | Err(_) => {
            stats.cut_early(ip);
            let _ = s.set_zero_linger();
            return;
        }
        _ => {
            stats.strike(ip, Instant::now());
            let _ = s.set_zero_linger();
            return;
        }
    };
    let _open = stats.open(ip);
    let _ = s.set_nodelay(true);
    let mut up = match dial(req.host.clone(), req.port).await {
        Ok(u) => u,
        Err(e) => {
            stats.error(e.to_string());
            let _ = s.set_zero_linger();
            return;
        }
    };
    if !req.payload.is_empty() && up.write_all(&req.payload).await.is_err() {
        return;
    }
    stats.up.fetch_add(req.payload.len() as u64, Ordering::Relaxed);
    let mut salt = [0u8; 16];
    if getrandom::fill(&mut salt).is_err() {
        return;
    }
    let Some(mut writer) = ss::Writer::new(&psk, req.salt, salt) else { return };
    let mut reader = req.reader;
    let (mut cr, mut cw) = s.into_split();
    let (mut ur, mut uw) = up.into_split();
    let st = stats.clone();
    let to_server = async move {
        loop {
            match timeout(IDLE, ss::read_chunk(&mut cr, &mut reader)).await {
                Ok(Ok(Some(data))) => {
                    if uw.write_all(&data).await.is_err() {
                        break;
                    }
                    st.up.fetch_add(data.len() as u64, Ordering::Relaxed);
                }
                _ => break,
            }
        }
        let _ = uw.shutdown().await;
    };
    let st = stats.clone();
    let to_phone = async move {
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            let n = match timeout(IDLE, ur.read(&mut buf)).await {
                Ok(Ok(n)) if n > 0 => n,
                _ => break,
            };
            if cw.write_all(&writer.encode(&buf[..n], ss::unix_now())).await.is_err() {
                break;
            }
            st.down.fetch_add(n as u64, Ordering::Relaxed);
            st.device(ip, |d| d.down += n as u64);
        }
        let _ = cw.shutdown().await;
    };
    tokio::join!(to_server, to_phone);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::remote::ss::client;

    const PSK: [u8; KEY] = [3u8; KEY];

    fn echo() -> (u16, Dial) {
        let l = rayoflight::ports::tcp(std::net::Ipv4Addr::LOCALHOST).unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for s in l.incoming().flatten() {
                std::thread::spawn(move || {
                    use std::io::{Read, Write};
                    let mut s = s;
                    let mut buf = [0u8; 4096];
                    while let Ok(n) = s.read(&mut buf) {
                        if n == 0 || s.write_all(&buf[..n].to_ascii_uppercase()).is_err() {
                            break;
                        }
                    }
                });
            }
        });
        let dial: Dial = Arc::new(move |host, _| {
            Box::pin(async move {
                anyhow::ensure!(host == "echo.test", "чужой адрес");
                Ok(TcpStream::connect(("127.0.0.1", port)).await?)
            })
        });
        (port, dial)
    }

    fn open(dial: Dial) -> Handle {
        let spare = || Some(rayoflight::ports::tcp(std::net::Ipv4Addr::LOCALHOST).ok()?.local_addr().ok()?.port());
        (0..20).find_map(|_| start("127.0.0.1", spare()?, PSK, dial.clone()).ok()).unwrap()
    }

    fn read_some(s: &mut std::net::TcpStream, want: usize) -> Vec<u8> {
        use std::io::Read;
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        while out.len() < want {
            match s.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => out.extend_from_slice(&buf[..n]),
            }
        }
        out
    }

    #[test]
    fn phone_reaches_a_site_through_the_encrypted_tunnel() {
        use std::io::Write;
        let (_, dial) = echo();
        let h = open(dial);
        let mut s = std::net::TcpStream::connect(("127.0.0.1", h.port)).unwrap();
        let (mut wire, mut c) = client::hello(&PSK, [1; 16], "echo.test", 443, 0, b"hello ", ss::unix_now());
        wire.extend(client::chunk(&mut c, b"world"));
        s.write_all(&wire).unwrap();
        let answer = read_some(&mut s, 16 + 43 + 16 + 18 + 5 + 16);
        let text = client::response(&PSK, [1; 16], &answer).unwrap_or_default();
        assert!(text.starts_with(b"HELLO "), "{:?}", String::from_utf8_lossy(&text));
        assert_eq!(h.stats.total.load(Ordering::Relaxed), 1);
        assert_eq!(h.stats.refused.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn wrong_key_gets_no_answer_and_repeated_tries_are_cut_off() {
        use std::io::Write;
        let (_, dial) = echo();
        let h = open(dial);
        for i in 0..STRIKES as u8 + 2 {
            let Ok(mut s) = std::net::TcpStream::connect(("127.0.0.1", h.port)) else { continue };
            let (wire, _) = client::hello(&[7; KEY], [i; 16], "echo.test", 443, 0, b"x", ss::unix_now());
            let _ = s.write_all(&wire);
            assert!(read_some(&mut s, 1).is_empty(), "на чужой ключ ни байта в ответ");
        }
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(h.stats.refused.load(Ordering::Relaxed), STRIKES as usize);
        assert_eq!(h.stats.total.load(Ordering::Relaxed), 0);
        let mut s = std::net::TcpStream::connect(("127.0.0.1", h.port)).unwrap();
        let (wire, _) = client::hello(&PSK, [99; 16], "echo.test", 443, 0, b"x", ss::unix_now());
        let _ = s.write_all(&wire);
        assert!(read_some(&mut s, 1).is_empty(), "после 20 ошибок адрес какое-то время не пускаем даже с верным ключом");
    }

    #[test]
    fn datagrams_reach_a_server_and_answers_come_back() {
        let mirror = rayoflight::ports::udp(std::net::Ipv4Addr::LOCALHOST).unwrap();
        let echo_port = mirror.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let mut buf = [0u8; 2048];
            while let Ok((n, from)) = mirror.recv_from(&mut buf) {
                let _ = mirror.send_to(&buf[..n].to_ascii_uppercase(), from);
            }
        });
        let (_, dial) = echo();
        let h = open(dial);
        let phone = rayoflight::ports::udp(std::net::Ipv4Addr::LOCALHOST).unwrap();
        phone.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut buf = [0u8; 4096];
        for (id, text) in [(0u64, &b"ping"[..]), (1, b"again")] {
            let pkt = client::udp(&PSK, 4242, id, "127.0.0.1", echo_port, 8, text, ss::unix_now());
            phone.send_to(&pkt, ("127.0.0.1", h.port)).unwrap();
            let (n, _) = phone.recv_from(&mut buf).unwrap();
            let (_, _, from, data) = client::udp_reply(&PSK, 4242, &buf[..n]).unwrap();
            assert_eq!((from.port(), data), (echo_port, text.to_ascii_uppercase()));
        }
        let replay = client::udp(&PSK, 4242, 1, "127.0.0.1", echo_port, 0, b"again", ss::unix_now());
        phone.send_to(&replay, ("127.0.0.1", h.port)).unwrap();
        let stranger = client::udp(&[1; KEY], 99, 0, "127.0.0.1", echo_port, 0, b"x", ss::unix_now());
        phone.send_to(&stranger, ("127.0.0.1", h.port)).unwrap();
        assert!(phone.recv_from(&mut buf).is_err(), "повтор и чужой ключ остаются без ответа");
        assert_eq!(h.stats.udp.load(Ordering::Relaxed), 1);
        assert_eq!(h.stats.refused.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn own_probe_is_recognised_and_does_not_count_as_a_stranger() {
        use std::io::Write;
        let (_, dial) = echo();
        let h = open(dial);
        let token = [42u8; PROBE];
        h.stats.expect_probe(token);
        let mut s = std::net::TcpStream::connect(("127.0.0.1", h.port)).unwrap();
        s.write_all(&token).unwrap();
        let until = Instant::now() + Duration::from_secs(3);
        while h.stats.probed.lock().unwrap().is_none() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(*h.stats.probed.lock().unwrap(), Some("127.0.0.1".parse().unwrap()));
        let mut real = std::net::TcpStream::connect(("127.0.0.1", h.port)).unwrap();
        let (wire, _) = client::hello(&PSK, [8; 16], "echo.test", 443, 0, b"hi", ss::unix_now());
        real.write_all(&wire).unwrap();
        assert!(!read_some(&mut real, 10).is_empty(), "во время проверки настоящие клиенты работают");
        assert_eq!(h.stats.refused.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn many_cut_connections_look_like_a_whitelist_until_one_gets_through() {
        use std::io::Write;
        let (_, dial) = echo();
        let h = open(dial);
        for _ in 0..EARLY_SIGN {
            let s = std::net::TcpStream::connect(("127.0.0.1", h.port)).unwrap();
            drop(s);
        }
        let until = Instant::now() + Duration::from_secs(3);
        while !h.stats.looks_whitelisted() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(h.stats.looks_whitelisted());
        assert!(!h.stats.banned("127.0.0.1".parse().unwrap(), Instant::now()), "обрывы не считаются атакой");
        let mut real = std::net::TcpStream::connect(("127.0.0.1", h.port)).unwrap();
        let (wire, _) = client::hello(&PSK, [9; 16], "echo.test", 443, 0, b"hi", ss::unix_now());
        real.write_all(&wire).unwrap();
        assert!(!read_some(&mut real, 10).is_empty());
        assert!(!h.stats.looks_whitelisted(), "после удачного подключения с того же адреса подсказка уходит");
        let other: IpAddr = "198.51.100.9".parse().unwrap();
        for _ in 0..EARLY_SIGN {
            h.stats.cut_early(other);
        }
        assert!(h.stats.looks_whitelisted());
        let mut again = std::net::TcpStream::connect(("127.0.0.1", h.port)).unwrap();
        let (wire, _) = client::hello(&PSK, [10; 16], "echo.test", 443, 0, b"hi", ss::unix_now());
        again.write_all(&wire).unwrap();
        assert!(!read_some(&mut again, 10).is_empty());
        assert!(h.stats.looks_whitelisted(), "удачные подключения других телефонов подсказку не сбрасывают (иначе она мигает)");
    }
}
