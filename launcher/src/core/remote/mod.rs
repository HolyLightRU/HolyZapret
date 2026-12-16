pub mod blake3;
pub mod reality;
pub mod server;
pub mod ss;
pub mod upnp;
pub mod vless;
pub mod x25519;

use base64::Engine as _;
use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use winreg::RegKey;
use winreg::enums::HKEY_CURRENT_USER;

const KEY: &str = r"Software\HolyZapret";
pub const RULE: &str = "HolyZapret remote access";
const RENEW: Duration = Duration::from_secs(30 * 60);
const TRACE: &str = "https://www.cloudflare.com/cdn-cgi/trace";
static RUNNING: Mutex<Option<Running>> = Mutex::new(None);
static GENERATION: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Saved {
    pub enabled: bool,
    pub port: u16,
    pub key: [u8; ss::KEY],
    pub host: String,
    pub vless: bool,
    pub reality: vless::Keys,
}

pub const SITES: [&str; 5] = ["vk.ru", "max.ru", "ya.ru", "yandex.ru", "www.microsoft.com"];

pub fn new_reality(sni: &str) -> vless::Keys {
    let mut uuid: [u8; 16] = random();
    uuid[6] = (uuid[6] & 0x0f) | 0x40;
    uuid[8] = (uuid[8] & 0x3f) | 0x80;
    vless::Keys { private: random(), short: random(), uuid, sni: sni.to_string() }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex<const N: usize>(s: &str) -> Option<[u8; N]> {
    let s: String = s.chars().filter(|c| *c != '-').collect();
    if s.len() != N * 2 {
        return None;
    }
    let v: Option<Vec<u8>> = (0..N).map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()).collect();
    v?.try_into().ok()
}

pub fn uuid_text(u: &[u8; 16]) -> String {
    let h = hex(u);
    format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..])
}

fn b64url(b: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Upnp {
    #[default]
    Looking,
    Mapped,
    Failed(String),
    NoRouter,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Check {
    pub public: Option<IpAddr>,
    pub router: Option<IpAddr>,
    pub upnp: Upnp,
    pub warp: bool,
    pub done: bool,
    pub reach: Reach,
    pub via_warp: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Reach {
    #[default]
    Unknown,
    Inside,
    Outside,
    Closed,
}

fn wait_probe(stats: &server::Stats, wait: Duration) -> Option<IpAddr> {
    let until = std::time::Instant::now() + wait;
    while std::time::Instant::now() < until {
        if let Some(ip) = stats.probed.lock().ok().and_then(|p| *p) {
            return Some(ip);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    None
}

fn socks(proxy: std::net::SocketAddr, target: std::net::SocketAddrV4) -> Option<std::net::TcpStream> {
    use std::io::{Read, Write};
    let mut s = std::net::TcpStream::connect_timeout(&proxy, Duration::from_secs(2)).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(8))).ok()?;
    s.write_all(&[5, 1, 0]).ok()?;
    let mut hello = [0u8; 2];
    s.read_exact(&mut hello).ok()?;
    if hello != [5, 0] {
        return None;
    }
    let mut req = vec![5, 1, 0, 1];
    req.extend_from_slice(&target.ip().octets());
    req.extend_from_slice(&target.port().to_be_bytes());
    s.write_all(&req).ok()?;
    let mut reply = [0u8; 10];
    s.read_exact(&mut reply).ok()?;
    Some(s).filter(|_| reply[1] == 0)
}

fn proxy_ready(wait: Duration) -> bool {
    let warp = std::net::SocketAddr::from(([127, 0, 0, 1], crate::core::warp::PROXY_PORT));
    let until = std::time::Instant::now() + wait;
    loop {
        if std::net::TcpStream::connect_timeout(&warp, Duration::from_millis(500)).is_ok() {
            return true;
        }
        if std::time::Instant::now() >= until {
            return false;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

fn borrow_warp<T>(job: impl FnOnce() -> T) -> Option<T> {
    use crate::core::warp::{self, Conn, Mode};
    let state = warp::query();
    if !state.installed || state.needs_setup {
        return None;
    }
    match state.conn {
        Conn::Connected if state.mode == Mode::Proxy => return Some(job()),
        Conn::Connected | Conn::Connecting => return None,
        _ => {}
    }
    let switch = state.mode != Mode::Proxy;
    if switch && warp::set_mode(Mode::Proxy).is_err() {
        return None;
    }
    let out = (warp::connect().is_ok() && proxy_ready(Duration::from_secs(15))).then(job);
    let _ = warp::disconnect();
    if switch && state.mode != Mode::Other {
        let _ = warp::set_mode(state.mode);
    }
    out
}

fn probe(stats: &server::Stats, public: IpAddr, port: u16) -> Reach {
    use std::io::Write;
    let IpAddr::V4(v4) = public else { return Reach::Unknown };
    let target = std::net::SocketAddrV4::new(v4, port);
    let verdict = |ip: IpAddr| if crate::core::lanproxy::public(&ip) { Reach::Outside } else { Reach::Inside };
    let token: [u8; server::PROBE] = random();
    stats.expect_probe(token);
    if let Ok(mut s) = std::net::TcpStream::connect_timeout(&target.into(), Duration::from_secs(3)) {
        let _ = s.write_all(&token);
        if let Some(ip) = wait_probe(stats, Duration::from_secs(2)) {
            stats.end_probe();
            return verdict(ip);
        }
    }
    let warp = std::net::SocketAddr::from(([127, 0, 0, 1], crate::core::warp::PROXY_PORT));
    let through = std::net::TcpStream::connect_timeout(&warp, Duration::from_millis(500)).is_ok();
    let r = match through.then(|| socks(warp, target)) {
        Some(Some(mut s)) => {
            let _ = s.write_all(&token);
            wait_probe(stats, Duration::from_secs(4)).map_or(Reach::Closed, verdict)
        }
        Some(None) => Reach::Closed,
        None => Reach::Unknown,
    };
    stats.end_probe();
    r
}

impl Check {
    pub fn grey(&self) -> Option<bool> {
        if let Some(r) = self.router {
            if !crate::core::lanproxy::public(&r) {
                return Some(true);
            }
            return self.public.map(|p| p != r);
        }
        let p = self.public?;
        own_addresses().contains(&p).then_some(false)
    }
}

struct Running {
    handle: server::Handle,
    check: Arc<Mutex<Check>>,
    router: Arc<Mutex<Option<upnp::Router>>>,
}

pub struct Snapshot {
    pub port: u16,
    pub active: usize,
    pub total: usize,
    pub refused: usize,
    pub reasons: Vec<(&'static str, usize)>,
    pub whitelisted: bool,
    pub up: u64,
    pub down: u64,
    pub last_error: String,
    pub devices: Vec<server::Device>,
    pub check: Check,
}

fn random<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    let _ = getrandom::fill(&mut b);
    b
}

pub fn new_key() -> [u8; ss::KEY] {
    random()
}

fn new_port() -> u16 {
    let r = u16::from_le_bytes(random());
    20000 + r % 40000
}

pub fn key_text(key: &[u8; ss::KEY]) -> String {
    base64::engine::general_purpose::STANDARD.encode(key)
}

fn key_from(text: &str) -> Option<[u8; ss::KEY]> {
    base64::engine::general_purpose::STANDARD.decode(text.trim()).ok()?.try_into().ok()
}

pub fn load() -> Saved {
    let k = RegKey::predef(HKEY_CURRENT_USER).open_subkey(KEY).ok();
    let num = |n: &str| k.as_ref().and_then(|k| k.get_value::<u32, _>(n).ok());
    let text = |n: &str| k.as_ref().and_then(|k| k.get_value::<String, _>(n).ok()).unwrap_or_default();
    let key = key_from(&text("RemoteKey"));
    let port = num("RemotePort").and_then(|p| u16::try_from(p).ok()).filter(|p| *p >= 1024);
    let sni = Some(text("RemoteSni")).filter(|s| valid_host(s)).unwrap_or_else(|| SITES[0].to_string());
    let reality = match (unhex::<32>(&text("RemoteReality")), unhex::<8>(&text("RemoteShort")), unhex::<16>(&text("RemoteUuid"))) {
        (Some(private), Some(short), Some(uuid)) => Some(vless::Keys { private, short, uuid, sni: sni.clone() }),
        _ => None,
    };
    let saved = Saved {
        enabled: num("RemoteOn").is_some_and(|v| v != 0),
        port: port.unwrap_or_else(new_port),
        key: key.unwrap_or_else(new_key),
        host: text("RemoteHost"),
        vless: text("RemoteProto") == "vless",
        reality: reality.clone().unwrap_or_else(|| new_reality(&sni)),
    };
    if key.is_none() || port.is_none() || reality.is_none() {
        save(&saved);
    }
    saved
}

pub fn save(s: &Saved) {
    if let Ok((k, _)) = RegKey::predef(HKEY_CURRENT_USER).create_subkey(KEY) {
        let _ = k.set_value("RemoteOn", &(s.enabled as u32));
        let _ = k.set_value("RemotePort", &(s.port as u32));
        let _ = k.set_value("RemoteKey", &key_text(&s.key));
        let _ = k.set_value("RemoteHost", &s.host.trim().to_string());
        let _ = k.set_value("RemoteProto", &if s.vless { "vless" } else { "ss" });
        let _ = k.set_value("RemoteReality", &hex(&s.reality.private));
        let _ = k.set_value("RemoteShort", &hex(&s.reality.short));
        let _ = k.set_value("RemoteUuid", &hex(&s.reality.uuid));
        let _ = k.set_value("RemoteSni", &s.reality.sni);
    }
}

pub fn forget() {
    if let Ok(k) = RegKey::predef(HKEY_CURRENT_USER).open_subkey_with_flags(KEY, winreg::enums::KEY_SET_VALUE) {
        for n in ["RemoteOn", "RemotePort", "RemoteKey", "RemoteHost", "RemoteProto", "RemoteReality", "RemoteShort", "RemoteUuid", "RemoteSni"] {
            let _ = k.delete_value(n);
        }
    }
}

fn pct(s: &str) -> String {
    s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-._~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

pub fn link(s: &Saved, address: &str) -> String {
    let host = if address.contains(':') && !address.starts_with('[') { format!("[{address}]") } else { address.to_string() };
    if s.vless {
        let r = &s.reality;
        return format!(
            "vless://{}@{host}:{}?encryption=none&security=reality&sni={}&fp=chrome&pbk={}&sid={}&type=tcp&headerType=none#HolyZapret",
            uuid_text(&r.uuid),
            s.port,
            r.sni,
            b64url(&x25519::public(&r.private)),
            hex(&r.short)
        );
    }
    format!("ss://{}:{}@{host}:{}#HolyZapret", ss::METHOD, pct(&key_text(&s.key)), s.port)
}

pub fn valid_host(h: &str) -> bool {
    let h = h.trim();
    !h.is_empty() && h.len() <= 253 && (h.parse::<IpAddr>().is_ok() || h.split('.').all(|p| !p.is_empty() && p.len() <= 63 && p.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')))
}

fn own_addresses() -> Vec<IpAddr> {
    rayoflight::tunnel::adapters().unwrap_or_default().into_iter().flat_map(|a| a.ips.into_iter().map(|(ip, _)| ip)).collect()
}

fn firewall(port: Option<u16>) {
    crate::core::run_hidden("netsh", &["advfirewall", "firewall", "delete", "rule", &format!("name={RULE}")]);
    if let Some(p) = port {
        let exe = std::env::current_exe().map(|e| e.display().to_string()).unwrap_or_default();
        for proto in ["protocol=TCP", "protocol=UDP"] {
            crate::core::run_hidden(
                "netsh",
                &["advfirewall", "firewall", "add", "rule", &format!("name={RULE}"), "dir=in", "action=allow", proto, &format!("localport={p}"), &format!("program={exe}"), "profile=any"],
            );
        }
    }
}

fn trace() -> (Option<IpAddr>, bool) {
    let agent: ureq::Agent = ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(10))).user_agent("HolyZapret-Launcher").build().into();
    let Ok(mut r) = agent.get(TRACE).call() else { return (None, false) };
    let Ok(text) = r.body_mut().read_to_string() else { return (None, false) };
    let field = |name: &str| text.lines().find_map(|l| l.strip_prefix(name).map(str::to_string));
    let warp = field("warp=").is_some_and(|v| v != "off");
    (field("ip=").and_then(|ip| ip.parse().ok()).filter(|_| !warp), warp)
}

fn watch(round: u64, port: u16, check: Arc<Mutex<Check>>, slot: Arc<Mutex<Option<upnp::Router>>>, stats: Arc<server::Stats>, mut asked: bool) {
    let set = |f: &dyn Fn(&mut Check)| {
        if let Ok(mut c) = check.lock() {
            f(&mut c);
        }
    };
    loop {
        let (public, warp) = trace();
        let router = upnp::discover();
        if GENERATION.load(Ordering::SeqCst) != round {
            return;
        }
        let (state, ext) = match &router {
            None => (Upnp::NoRouter, None),
            Some(r) => (upnp::map(r, port).map_or_else(Upnp::Failed, |_| Upnp::Mapped), upnp::external_ip(r)),
        };
        if let Ok(mut s) = slot.lock() {
            *s = router;
        }
        set(&|c| {
            c.public = public.or(c.public);
            c.warp = warp;
            c.router = ext.or(c.router);
            c.upnp = state.clone();
            c.done = true;
        });
        let known = check.lock().ok().and_then(|c| c.public);
        if let Some(ip) = known {
            let mut reach = probe(&stats, ip, port);
            let mapped = matches!(check.lock().map(|c| c.upnp.clone()), Ok(Upnp::Mapped));
            if asked && reach == Reach::Unknown && !mapped && !crate::core::tgwarp::enabled() && !crate::core::warpauto::owned() {
                set(&|c| c.via_warp = true);
                reach = borrow_warp(|| probe(&stats, ip, port)).unwrap_or(Reach::Unknown);
                set(&|c| c.via_warp = false);
            }
            asked = false;
            if GENERATION.load(Ordering::SeqCst) != round {
                return;
            }
            set(&|c| c.reach = reach);
        }
        let until = std::time::Instant::now() + RENEW;
        while std::time::Instant::now() < until {
            std::thread::sleep(Duration::from_secs(1));
            if GENERATION.load(Ordering::SeqCst) != round {
                return;
            }
        }
    }
}

pub fn start(s: &Saved) -> anyhow::Result<()> {
    stop();
    let mode = if s.vless { server::Mode::Vless(Arc::new(s.reality.clone())) } else { server::Mode::Shadowsocks(s.key) };
    let handle = server::start_mode("0.0.0.0", s.port, mode, server::internet())?;
    firewall(Some(s.port));
    let round = GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    let check = Arc::new(Mutex::new(Check::default()));
    let router = Arc::new(Mutex::new(None));
    let (c, r, port, st) = (check.clone(), router.clone(), s.port, handle.stats.clone());
    std::thread::Builder::new().name("remote-check".into()).spawn(move || watch(round, port, c, r, st, false))?;
    if let Ok(mut g) = RUNNING.lock() {
        *g = Some(Running { handle, check, router });
    }
    Ok(())
}

pub fn recheck() {
    let Ok(g) = RUNNING.lock() else { return };
    let Some(r) = g.as_ref() else { return };
    let (check, router, port, stats) = (r.check.clone(), r.router.clone(), r.handle.port, r.handle.stats.clone());
    drop(g);
    if let Ok(mut c) = check.lock() {
        *c = Check::default();
    }
    let round = GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    let _ = std::thread::Builder::new().name("remote-check".into()).spawn(move || watch(round, port, check, router, stats, true));
}

pub fn stop() -> bool {
    GENERATION.fetch_add(1, Ordering::SeqCst);
    let Some(r) = RUNNING.lock().ok().and_then(|mut g| g.take()) else { return false };
    let port = r.handle.port;
    drop(r.handle);
    firewall(None);
    let mapped = r.check.lock().is_ok_and(|c| c.upnp == Upnp::Mapped);
    let router = r.router.lock().ok().and_then(|g| g.clone()).filter(|_| mapped);
    if let Some(router) = &router {
        upnp::unmap(router, port);
    }
    router.is_some()
}

pub fn router_ip() -> Option<std::net::Ipv4Addr> {
    use windows_sys::Win32::NetworkManagement::IpHelper::{GetBestRoute, MIB_IPFORWARDROW};
    let mut row: MIB_IPFORWARDROW = unsafe { std::mem::zeroed() };
    let dest = u32::from_ne_bytes([8, 8, 8, 8]);
    if unsafe { GetBestRoute(dest, 0, &mut row) } != 0 {
        return None;
    }
    let ip = std::net::Ipv4Addr::from(row.dwForwardNextHop.to_ne_bytes());
    (ip.is_private() && !ip.is_unspecified()).then_some(ip)
}

pub fn remove_rule() {
    firewall(None);
}

pub fn running() -> bool {
    RUNNING.lock().is_ok_and(|g| g.is_some())
}

pub fn snapshot() -> Option<Snapshot> {
    let g = RUNNING.lock().ok()?;
    let r = g.as_ref()?;
    let s = &r.handle.stats;
    Some(Snapshot {
        port: r.handle.port,
        active: s.active.load(Ordering::Relaxed),
        total: s.total.load(Ordering::Relaxed),
        refused: s.refused.load(Ordering::Relaxed),
        reasons: s.reasons(),
        whitelisted: s.looks_whitelisted(),
        up: s.up.load(Ordering::Relaxed),
        down: s.down.load(Ordering::Relaxed),
        last_error: s.last_error.lock().map(|e| e.clone()).unwrap_or_default(),
        devices: s.devices(),
        check: r.check.lock().map(|c| c.clone()).unwrap_or_default(),
    })
}

pub fn report_lines() -> Vec<String> {
    let saved = load();
    let Some(s) = snapshot() else {
        return vec![if saved.enabled { "включён в настройках, но сейчас не работает".into() } else { "выключен".into() }];
    };
    let proto = if saved.vless { format!("VLESS Reality, маскировка под {}", saved.reality.sni) } else { "Shadowsocks 2022".into() };
    let c = &s.check;
    let address = match c.grey() {
        Some(true) => "серый",
        Some(false) => "белый",
        None if c.warp => "не узнать: WARP «весь трафик»",
        None => "не проверен",
    };
    let router = match &c.upnp {
        Upnp::Looking => "проверяется".to_string(),
        Upnp::Mapped => "UPnP открыл порт".into(),
        Upnp::NoRouter => "роутер не ответил по UPnP".into(),
        Upnp::Failed(e) => format!("UPnP: {e}"),
    };
    let reach = match c.reach {
        Reach::Outside => "открыт, проверено снаружи",
        Reach::Inside => "открыт, проверено петлёй роутера",
        Reach::Closed => "снаружи не отвечает",
        Reach::Unknown => "не проверен",
    };
    let mut out = vec![
        format!("работает: {proto}, порт {}, свой адрес в ссылке: {}", s.port, if saved.host.trim().is_empty() { "нет" } else { "да" }),
        format!("адрес {address}; роутер: {router}; порт: {reach}"),
        format!(
            "подключений всего {}, сейчас {}, с неверным ключом {}, устройств {}, получено {} КБ, отправлено {} КБ",
            s.total,
            s.active,
            s.refused,
            s.devices.len(),
            s.down / 1024,
            s.up / 1024
        ),
    ];
    for (why, n) in &s.reasons {
        out.push(format!("отклонено: {why} — {n}"));
    }
    if !s.last_error.is_empty() {
        out.push(format!("последняя ошибка: {}", s.last_error));
    }
    out
}

pub fn autostart() -> Option<anyhow::Result<String>> {
    let saved = load();
    if !saved.enabled || running() {
        return None;
    }
    Some(start(&saved).map(|_| format!("Доступ из интернета включён, порт {}", saved.port)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_matches_the_shadowsocks_2022_format() {
        let mut s = Saved { enabled: true, port: 41873, key: [0xe6, 0x63, 0x90, 0x49, 0xad, 0xb4, 0x2a, 0xde, 0x9a, 0xcb, 0x62, 0xd7, 0xae, 0xe0, 0x68, 0x1d], host: String::new(), vless: false, reality: new_reality("vk.ru") };
        assert_eq!(key_text(&s.key), "5mOQSa20Kt6ay2LXruBoHQ==");
        assert_eq!(link(&s, "203.0.113.7"), "ss://2022-blake3-aes-128-gcm:5mOQSa20Kt6ay2LXruBoHQ%3D%3D@203.0.113.7:41873#HolyZapret");
        assert_eq!(link(&s, "2001:db8::1"), "ss://2022-blake3-aes-128-gcm:5mOQSa20Kt6ay2LXruBoHQ%3D%3D@[2001:db8::1]:41873#HolyZapret");
        assert_eq!(key_from("5mOQSa20Kt6ay2LXruBoHQ=="), Some(s.key));
        s.vless = true;
        s.reality = vless::Keys { private: [7; 32], short: [0x12, 0x34, 0, 0, 0, 0, 0, 0xff], uuid: [0xab; 16], sni: "vk.ru".into() };
        let l = link(&s, "203.0.113.7");
        assert!(l.starts_with("vless://abababab-abab-abab-abab-abababababab@203.0.113.7:41873?encryption=none&security=reality&sni=vk.ru&fp=chrome&pbk="), "{l}");
        assert!(l.contains("&sid=12340000000000ff&type=tcp"), "{l}");
        let pbk = l.split("pbk=").nth(1).unwrap().split('&').next().unwrap();
        assert_eq!(pbk.len(), 43);
        assert!(!pbk.contains('=') && !pbk.contains('+') && !pbk.contains('/'));
        assert_eq!(unhex::<16>(&uuid_text(&[0xab; 16])), Some([0xab; 16]));
        let fresh = new_reality("max.ru");
        assert_eq!((fresh.uuid[6] >> 4, fresh.uuid[8] >> 6), (4, 2), "UUID версии 4");
        assert!(key_from("abc").is_none());
    }

    #[test]
    fn grey_address_is_told_from_white() {
        let ip = |s: &str| Some(s.parse::<IpAddr>().unwrap());
        let c = |public, router| Check { public, router, ..Check::default() };
        assert_eq!(c(ip("203.0.113.7"), ip("203.0.113.7")).grey(), Some(false));
        assert_eq!(c(ip("203.0.113.7"), ip("100.64.3.9")).grey(), Some(true));
        assert_eq!(c(None, ip("10.0.0.5")).grey(), Some(true));
        assert_eq!(c(ip("203.0.113.7"), ip("198.51.100.1")).grey(), Some(true));
        assert_eq!(c(ip("203.0.113.7"), None).grey(), None);
    }

    #[test]
    #[ignore]
    fn router_address_is_found_live() {
        assert!(router_ip().is_some());
    }

    #[test]
    fn custom_address_is_checked() {
        assert!(valid_host("home.duckdns.org") && valid_host("203.0.113.7") && valid_host("2001:db8::1"));
        assert!(!valid_host("") && !valid_host("bad host") && !valid_host("a..b") && !valid_host("x/y"));
    }
}
