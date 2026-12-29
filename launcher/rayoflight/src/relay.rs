use crate::nat::{FIRST_PORT, LAST_PORT, Nat, Out};
use crate::run::{self, Log};
use crate::tunnel::{self, Adapter};
use crate::windivert::{self, Address, Lib, Shutter};
use crate::{packet, sys};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const LOOK_EVERY: Duration = Duration::from_secs(2);
const POLL: Duration = Duration::from_millis(100);
const REPORT_EVERY: Duration = Duration::from_secs(30);
const RETRY: Duration = Duration::from_secs(30);
const DEVICE_KEEP: Duration = Duration::from_secs(5 * 60);
const MAX_DEVICES: usize = 32;
const ABOVE: i16 = 20;
const USUAL_MTU: usize = 1280;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cards {
    pub warp: u32,
    pub outside: Ipv4Addr,
    pub mtu: usize,
    pub home: u32,
    pub inside: Ipv4Addr,
    pub prefix: u8,
}

fn first_v4(a: &Adapter) -> Option<(Ipv4Addr, u8)> {
    a.ips.iter().find_map(|(ip, p)| match ip {
        IpAddr::V4(v) if !v.is_link_local() && !v.is_loopback() => Some((*v, *p)),
        _ => None,
    })
}

fn home(rows: &[Adapter]) -> Option<(&Adapter, Ipv4Addr, u8)> {
    rows.iter()
        .filter(|a| a.router && !tunnel::is_warp(&a.name, &a.about))
        .filter_map(|a| first_v4(a).filter(|(ip, p)| ip.is_private() && (8..=30).contains(p)).map(|(ip, p)| (a, ip, p)))
        .min_by_key(|(a, _, _)| a.metric)
}

pub fn home_index() -> Option<u32> {
    home(&tunnel::adapters()?).map(|(a, _, _)| a.index)
}

pub fn cards(rows: &[Adapter], route: Option<u32>) -> Option<Cards> {
    let warp = rows.iter().find(|a| tunnel::is_warp(&a.name, &a.about) && Some(a.index) == route)?;
    let (outside, _) = first_v4(warp)?;
    let (card, inside, prefix) = home(rows)?;
    let mtu = if (576..=9000).contains(&warp.mtu) { warp.mtu as usize } else { USUAL_MTU };
    Some(Cards { warp: warp.index, outside, mtu, home: card.index, inside, prefix })
}

fn out_filter(c: &Cards) -> String {
    let mask = u32::MAX << (32 - c.prefix as u32);
    let net = u32::from(c.inside) & mask;
    let (first, last) = (Ipv4Addr::from(net), Ipv4Addr::from(net | !mask));
    let (public, _) = run::local_parts();
    format!("!impostor and ip and ip.SrcAddr >= {first} and ip.SrcAddr <= {last} and ip.SrcAddr != {} and {public}", c.inside)
}

fn in_filter(c: &Cards) -> String {
    let ports = |p: &str| format!("({p}.DstPort >= {FIRST_PORT} and {p}.DstPort <= {LAST_PORT})");
    format!("inbound and !impostor and !loopback and ip and ip.DstAddr == {} and ({} or {} or icmp or fragment)", c.outside, ports("tcp"), ports("udp"))
}

pub fn check(lib: &Lib) -> Result<(), String> {
    let c = Cards { warp: 1, outside: Ipv4Addr::new(172, 16, 0, 2), mtu: USUAL_MTU, home: 2, inside: Ipv4Addr::new(192, 168, 1, 10), prefix: 24 };
    lib.check(&out_filter(&c), windivert::LAYER_NETWORK_FORWARD)?;
    lib.check(&in_filter(&c), windivert::LAYER_NETWORK)
}

#[derive(Default)]
struct Counts {
    up: AtomicU64,
    down: AtomicU64,
    sent: AtomicU64,
    got: AtomicU64,
    refused: AtomicU64,
    failed_up: AtomicU64,
    failed_down: AtomicU64,
}

#[derive(Default)]
struct State {
    on: bool,
    error: Option<String>,
    devices: HashMap<Ipv4Addr, Instant>,
}

#[derive(Default)]
pub struct Relay {
    counts: Counts,
    state: Mutex<State>,
}

struct Work {
    shutters: Vec<Shutter>,
    threads: Vec<JoinHandle<()>>,
    nat: Arc<Mutex<Nat>>,
}

impl Work {
    fn stop(self) {
        self.shutters.iter().for_each(Shutter::shutdown);
        for t in self.threads {
            let _ = t.join();
        }
    }
}

fn add(c: &AtomicU64, n: usize) {
    c.fetch_add(n as u64, Ordering::Relaxed);
}

impl Relay {
    pub fn on(&self) -> bool {
        self.state.lock().is_ok_and(|s| s.on)
    }

    fn set(&self, on: bool, error: Option<String>) {
        if let Ok(mut s) = self.state.lock() {
            s.on = on;
            s.error = error;
        }
    }

    fn seen(&self, ip: Ipv4Addr, now: Instant) {
        if let Ok(mut s) = self.state.lock() {
            if s.devices.len() < MAX_DEVICES || s.devices.contains_key(&ip) {
                s.devices.insert(ip, now);
            }
        }
    }

    fn devices(&self, now: Instant) -> Vec<(Ipv4Addr, u64)> {
        let Ok(mut s) = self.state.lock() else { return Vec::new() };
        s.devices.retain(|_, t| now.saturating_duration_since(*t) < DEVICE_KEEP);
        let mut v: Vec<_> = s.devices.iter().map(|(ip, t)| (*ip, now.saturating_duration_since(*t).as_secs())).collect();
        v.sort();
        v
    }

    pub fn json(&self) -> String {
        let devices: Vec<String> = self.devices(Instant::now()).iter().map(|(ip, ago)| format!("{{\"ip\":\"{ip}\",\"ago\":{ago}}}")).collect();
        let error = self.state.lock().map(|s| run::opt(&s.error)).unwrap_or_else(|_| "null".into());
        let n = |c: &AtomicU64| c.load(Ordering::Relaxed);
        format!(
            "\"relay\":{{\"on\":{},\"error\":{error},\"up\":{},\"down\":{},\"failed\":{},\"devices\":[{}]}},",
            self.on(),
            n(&self.counts.up),
            n(&self.counts.down),
            n(&self.counts.failed_up) + n(&self.counts.failed_down),
            devices.join(",")
        )
    }

    fn line(&self, links: usize) -> String {
        let n = |c: &AtomicU64| c.load(Ordering::Relaxed);
        format!(
            "шлюз через WARP: устройств {}, соединений {links}, отправлено пакетов {} ({} КБ), получено {} ({} КБ), слишком больших {}, не отправлено в WARP {}, не отправлено устройствам {}",
            self.devices(Instant::now()).len(),
            n(&self.counts.sent),
            n(&self.counts.up) / 1024,
            n(&self.counts.got),
            n(&self.counts.down) / 1024,
            n(&self.counts.refused),
            n(&self.counts.failed_up),
            n(&self.counts.failed_down)
        )
    }

    fn open(self: &Arc<Self>, lib: &Lib, priority: i16, c: &Cards) -> Result<Work, String> {
        let priority = priority.saturating_add(ABOVE);
        let from_home = Arc::new(lib.open(&out_filter(c), windivert::LAYER_NETWORK_FORWARD, priority, 0)?);
        let to_warp = lib.open("false", windivert::LAYER_NETWORK, priority, windivert::FLAG_SEND_ONLY)?;
        let from_warp = lib.open(&in_filter(c), windivert::LAYER_NETWORK, priority, 0)?;
        let nat = Arc::new(Mutex::new(Nat::new(c.outside, c.inside, c.mtu)));
        let (warp, lan) = (Address::sent_by(c.warp), Address::sent_by(c.home));
        let shutters = vec![from_home.shutter(), from_warp.shutter()];
        let up = {
            let (me, nat, from_home) = (self.clone(), nat.clone(), from_home.clone());
            std::thread::spawn(move || {
                let mut buf = vec![0u8; windivert::MAX_PACKET];
                while let Some((len, addr)) = from_home.recv(&mut buf) {
                    let raw = &buf[..len];
                    if crate::hotspot::from_guest(raw) {
                        from_home.send(raw, &addr);
                        continue;
                    }
                    let now = Instant::now();
                    let out = nat.lock().map(|mut n| n.outgoing(raw, now)).unwrap_or(Out::Drop);
                    match out {
                        Out::Send(parts) => {
                            me.seen(Ipv4Addr::new(raw[12], raw[13], raw[14], raw[15]), now);
                            for p in parts {
                                if to_warp.send_built(&p, &warp) {
                                    add(&me.counts.sent, 1);
                                    add(&me.counts.up, p.len());
                                } else {
                                    add(&me.counts.failed_up, 1);
                                }
                            }
                        }
                        Out::Reply(p) => {
                            add(&me.counts.refused, 1);
                            if !from_home.send_built(&p, &lan) {
                                add(&me.counts.failed_down, 1);
                            }
                        }
                        Out::Drop => {}
                    }
                }
            })
        };
        let down = {
            let (me, nat) = (self.clone(), nat.clone());
            std::thread::spawn(move || {
                let mut buf = vec![0u8; windivert::MAX_PACKET];
                while let Some((len, addr)) = from_warp.recv(&mut buf) {
                    let raw = &buf[..len];
                    let back = nat.lock().ok().and_then(|mut n| n.incoming(raw, Instant::now()));
                    let Some((mut p, _)) = back else {
                        from_warp.send(raw, &addr);
                        continue;
                    };
                    packet::raise_ttl(&mut p);
                    if from_home.send_built(&p, &lan) {
                        add(&me.counts.got, 1);
                        add(&me.counts.down, p.len());
                    } else {
                        add(&me.counts.failed_down, 1);
                    }
                }
            })
        };
        Ok(Work { shutters, threads: vec![up, down], nat })
    }

    fn run(self: Arc<Self>, lib: Lib, priority: i16, ended: Arc<AtomicBool>, log: Arc<Log>) {
        let over = || ended.load(Ordering::SeqCst) || sys::stopping();
        let mut work: Option<(Cards, Work)> = None;
        let mut looked: Option<Instant> = None;
        let mut failed: Option<Instant> = None;
        let mut told = Instant::now();
        let mut written = 0;
        let mut waiting = false;
        while !over() {
            if looked.is_none_or(|t| t.elapsed() >= LOOK_EVERY) {
                looked = Some(Instant::now());
                let found = tunnel::adapters().and_then(|a| cards(&a, crate::gateway::route_interface()));
                if work.as_ref().map(|(c, _)| c) != found.as_ref() {
                    if let Some((_, w)) = work.take() {
                        w.stop();
                        self.set(false, None);
                        log.line("шлюз через WARP: WARP отключился или сеть сменилась, устройства идут обычным путём");
                    }
                    if let Some(c) = found.filter(|_| failed.is_none_or(|t| t.elapsed() >= RETRY)) {
                        waiting = false;
                        match self.open(&lib, priority, &c) {
                            Ok(w) => {
                                failed = None;
                                self.set(true, None);
                                log.line(&format!("шлюз через WARP включён: сетевая карта {}, карта WARP {}, размер пакета {}", c.home, c.warp, c.mtu));
                                work = Some((c, w));
                            }
                            Err(e) => {
                                failed = Some(Instant::now());
                                log.line(&format!("шлюз через WARP не включился: {e}"));
                                self.set(false, Some(e));
                            }
                        }
                    }
                }
                if work.is_none() && failed.is_none() && !waiting {
                    waiting = true;
                    log.line("шлюз через WARP: жду, пока WARP подключится в режиме «весь трафик»");
                }
                if let Some((_, w)) = &work {
                    if let Ok(mut n) = w.nat.lock() {
                        n.prune(Instant::now());
                    }
                }
            }
            let total = self.counts.sent.load(Ordering::Relaxed) + self.counts.got.load(Ordering::Relaxed);
            if told.elapsed() >= REPORT_EVERY && total != written {
                (told, written) = (Instant::now(), total);
                log.line(&self.line(work.as_ref().and_then(|(_, w)| w.nat.lock().ok().map(|n| n.len())).unwrap_or(0)));
            }
            std::thread::sleep(POLL);
        }
        if let Some((_, w)) = work.take() {
            let links = w.nat.lock().map(|n| n.len()).unwrap_or(0);
            w.stop();
            log.line(&self.line(links));
        }
        self.set(false, None);
    }
}

pub fn start(lib: &Lib, priority: i16, ended: &Arc<AtomicBool>, log: &Arc<Log>) -> (Arc<Relay>, JoinHandle<()>) {
    let relay = Arc::new(Relay::default());
    let (me, lib, ended, log) = (relay.clone(), *lib, ended.clone(), log.clone());
    let t = std::thread::spawn(move || me.run(lib, priority, ended, log));
    (relay, t)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(name: &str, index: u32, ip: &str, prefix: u8, router: bool, metric: u32) -> Adapter {
        Adapter { name: name.into(), ips: vec![(ip.parse().unwrap(), prefix)], index, mtu: 1280, router, metric, ..Default::default() }
    }

    #[test]
    fn works_only_while_all_traffic_goes_to_warp() {
        let rows = [
            row("Radmin VPN", 3, "26.1.2.3", 8, true, 1),
            row("Ethernet", 7, "192.168.1.10", 24, true, 25),
            row("vEthernet", 8, "172.22.192.1", 20, false, 5),
            row("Wi-Fi", 9, "192.168.1.11", 24, true, 50),
            row("CloudflareWARP", 12, "172.16.0.2", 32, false, 5),
        ];
        let c = cards(&rows, Some(12)).unwrap();
        assert_eq!((c.warp, c.home, c.inside, c.outside, c.mtu), (12, 7, Ipv4Addr::new(192, 168, 1, 10), Ipv4Addr::new(172, 16, 0, 2), 1280));
        assert_eq!(cards(&rows, Some(7)), None, "WARP включён, но трафик идёт мимо него");
        assert_eq!(cards(&rows[..4], Some(12)), None);
        assert_eq!(cards(&rows[4..], Some(12)), None);
    }

    #[test]
    fn filters_take_only_neighbours_and_the_tunnel() {
        let c = Cards { warp: 1, outside: Ipv4Addr::new(172, 16, 0, 2), mtu: 1280, home: 2, inside: Ipv4Addr::new(192, 168, 5, 10), prefix: 22 };
        let f = out_filter(&c);
        assert!(f.contains("ip.SrcAddr >= 192.168.4.0 and ip.SrcAddr <= 192.168.7.255 and ip.SrcAddr != 192.168.5.10"), "{f}");
        assert!(f.contains("ip.DstAddr < 192.168.0.0 or ip.DstAddr > 192.168.255.255"), "{f}");
        assert!(in_filter(&c).contains("ip.DstAddr == 172.16.0.2"));
    }

    #[test]
    fn state_is_told_to_the_launcher() {
        let r = Relay::default();
        r.set(true, None);
        r.seen(Ipv4Addr::new(192, 168, 1, 50), Instant::now());
        add(&r.counts.up, 5);
        assert_eq!(r.json(), "\"relay\":{\"on\":true,\"error\":null,\"up\":5,\"down\":0,\"failed\":0,\"devices\":[{\"ip\":\"192.168.1.50\",\"ago\":0}]},");
    }
}
