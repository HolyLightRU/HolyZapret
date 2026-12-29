use crate::desync::{self, Config};
use crate::flows::{Action, Decision, Engine, Mode, QuicCfg, RECENT};
use crate::run::{self, Args, Log};
use crate::windivert::{self, Address, Handle, Shutter};
use crate::{sys, watch};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const LOOK_EVERY: Duration = Duration::from_secs(2);
const POLL: Duration = Duration::from_millis(100);
const OFF_LOOKS: u32 = 2;
const FAIL_LOOKS: u32 = 15;
const NOTES: u32 = 20;

pub trait Side: Send + Sync {
    fn tick(&self, log: &Log);
    fn set_network(&self, net: crate::tunnel::Network);
    fn totals(&self) -> (u64, u64, u64);
    fn take_redeemed(&self) -> Vec<Instant>;
    fn recent(&self) -> VecDeque<Decision>;
    fn stats_line(&self) -> String;
    fn finish(&self, log: &Log);
}

fn send_all(h: &Handle, out: Vec<(Vec<u8>, Address)>, failed: &AtomicU64) {
    for (p, a) in out {
        if !h.send_built(&p, &a) {
            failed.fetch_add(1, Ordering::Relaxed);
        }
    }
}

pub struct Gateway {
    handle: Arc<Handle>,
    redirects: Option<Arc<Handle>>,
    engine: Arc<Mutex<Engine<Address>>>,
    threads: Mutex<Vec<JoinHandle<()>>>,
    pub dropped: Arc<AtomicU64>,
    pub failed: Arc<AtomicU64>,
}

pub fn mode_for(experiment: &str) -> Mode {
    Mode::parse(experiment).unwrap_or(Mode::Fixed(desync::GENERAL))
}

pub fn quic_for(q: Option<QuicCfg>) -> Option<QuicCfg> {
    q
}

pub fn route_interface() -> Option<u32> {
    use windows_sys::Win32::NetworkManagement::IpHelper::GetBestInterface;
    let mut idx = 0u32;
    let dst = u32::from_ne_bytes([8, 8, 8, 8]);
    (unsafe { GetBestInterface(dst, &mut idx) } == 0).then_some(idx)
}

fn forwarding(idx: u32) -> Option<bool> {
    use windows_sys::Win32::NetworkManagement::IpHelper::{GetIpInterfaceEntry, InitializeIpInterfaceEntry, MIB_IPINTERFACE_ROW};
    use windows_sys::Win32::Networking::WinSock::AF_INET;
    unsafe {
        let mut row: MIB_IPINTERFACE_ROW = std::mem::zeroed();
        InitializeIpInterfaceEntry(&mut row);
        row.Family = AF_INET;
        row.InterfaceIndex = idx;
        (GetIpInterfaceEntry(&mut row) == 0).then_some(row.ForwardingEnabled)
    }
}

fn enable_forwarding(idx: u32) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    let out = std::process::Command::new(crate::sys::system_tool("netsh"))
        .args(["interface", "ipv4", "set", "interface", &idx.to_string(), "forwarding=enabled", "store=active"])
        .creation_flags(0x0800_0000)
        .output()
        .map_err(|e| format!("netsh не запустился: {e}"))?;
    if out.status.success() { Ok(()) } else { Err(String::from_utf8_lossy(&out.stdout).trim().to_string()) }
}

fn ensure_forwarding(log: &Log) -> Option<u32> {
    let Some(idx) = crate::relay::home_index().or_else(route_interface) else {
        log.line("шлюз: не найдена сетевая карта с выходом в интернет");
        return None;
    };
    if forwarding(idx) == Some(true) {
        log.line(&format!("шлюз: пересылка на сетевой карте {idx} уже включена"));
        return Some(idx);
    }
    match enable_forwarding(idx) {
        Ok(()) => log.line(&format!("шлюз: пересылка включена на сетевой карте {idx}")),
        Err(e) => log.line(&format!("шлюз: пересылку не удалось включить: {e}")),
    }
    Some(idx)
}

#[derive(Default)]
struct Keeper {
    off: u32,
    wait: u32,
    notes: u32,
}

impl Keeper {
    fn needs_turning_on(&mut self, state: Option<bool>) -> bool {
        self.wait = self.wait.saturating_sub(1);
        self.off = if state == Some(false) { self.off + 1 } else { 0 };
        self.off >= OFF_LOOKS && self.wait == 0
    }

    fn turned_on(&mut self, idx: u32, result: Result<(), String>) -> Option<String> {
        self.off = 0;
        let text = match result {
            Ok(()) => format!("шлюз: пересылка на сетевой карте {idx} была выключена, включаю снова"),
            Err(e) => {
                self.wait = FAIL_LOOKS;
                format!("шлюз: пересылка на сетевой карте {idx} выключена, вернуть её не удалось: {e}")
            }
        };
        self.notes += 1;
        (self.notes <= NOTES).then_some(text)
    }
}

fn keep_forwarding(idx: u32, ended: &AtomicBool, log: &Log) {
    let over = || ended.load(Ordering::SeqCst) || sys::stopping();
    let mut keeper = Keeper::default();
    let mut at = Instant::now();
    while !over() {
        std::thread::sleep(POLL);
        if at.elapsed() < LOOK_EVERY {
            continue;
        }
        at = Instant::now();
        if keeper.needs_turning_on(forwarding(idx))
            && !over()
            && let Some(text) = keeper.turned_on(idx, enable_forwarding(idx))
        {
            log.line(&text);
        }
    }
}

pub fn start(args: &Args, lib: &windivert::Lib, cfg: Config, quic: Option<QuicCfg>, ended: &Arc<AtomicBool>, log: &Arc<Log>) -> Result<Gateway, String> {
    let card = ensure_forwarding(log);
    crate::hotspot::look();
    let filter = run::forward_filter(args.quic.is_some(), &args.own, &args.game_tcp, &args.game_udp);
    let handle = Arc::new(lib.open(&filter, windivert::LAYER_NETWORK_FORWARD, args.priority, 0)?);
    let redirects = match lib.open(watch::REDIRECT_FILTER, windivert::LAYER_NETWORK, args.priority, 0) {
        Ok(h) => Some(Arc::new(h)),
        Err(e) => {
            log.line(&format!("шлюз: сообщения «иди напрямую к роутеру» не перехватываются: {e}"));
            None
        }
    };
    let mut eng = Engine::new(cfg, run::forward_lists(args), Box::new(sys::random)).with_clock(sys::clock).with_mode(mode_for(&args.experiment));
    if let Some(q) = quic_for(quic) {
        eng = eng.with_quic(q);
    }
    eng.forward = true;
    eng.verbose = args.verbose;
    eng.track = args.live.is_some();
    let engine = Arc::new(Mutex::new(eng));
    let dropped = Arc::new(AtomicU64::new(0));
    let failed = Arc::new(AtomicU64::new(0));
    let mut threads = Vec::new();
    {
        let (h, engine, failed) = (handle.clone(), engine.clone(), failed.clone());
        threads.push(std::thread::spawn(move || {
            let mut buf = vec![0u8; windivert::MAX_PACKET];
            while let Some((len, addr)) = h.recv(&mut buf) {
                let raw = &buf[..len];
                let act = if crate::hotspot::from_guest(raw) {
                    Action::Pass
                } else {
                    engine.lock().map(|mut e| e.handle(raw, addr, Instant::now())).unwrap_or(Action::Pass)
                };
                match act {
                    Action::Pass => {
                        if !h.send(raw, &addr) {
                            failed.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    Action::Hold | Action::Drop => {}
                    Action::Send(out) => send_all(&h, out, &failed),
                    Action::Reject(..) => {}
                }
            }
        }));
    }
    if let Some(r) = redirects.clone() {
        let dropped = dropped.clone();
        threads.push(std::thread::spawn(move || {
            let mut buf = vec![0u8; 1600];
            while r.recv(&mut buf).is_some() {
                dropped.fetch_add(1, Ordering::Relaxed);
            }
        }));
    }
    if let Some(idx) = card {
        let (ended, log) = (ended.clone(), log.clone());
        threads.push(std::thread::spawn(move || keep_forwarding(idx, &ended, &log)));
    }
    log.line(&format!("шлюз включён: обрабатываю соединения устройств, для которых этот компьютер — шлюз, приём {}", mode_for(&args.experiment).name()));
    Ok(Gateway { handle, redirects, engine, threads: Mutex::new(threads), dropped, failed })
}

impl Gateway {
    pub fn shutters(&self) -> Vec<Shutter> {
        let mut v = vec![self.handle.shutter()];
        if let Some(r) = &self.redirects {
            v.push(r.shutter());
        }
        v
    }
}

impl Side for Gateway {
    fn tick(&self, log: &Log) {
        let (out, notes) = self.engine.lock().map(|mut e| (e.expire(Instant::now()), std::mem::take(&mut e.notes))).unwrap_or_default();
        send_all(&self.handle, out, &self.failed);
        for n in notes {
            log.line(&format!("шлюз: {n}"));
        }
    }

    fn set_network(&self, net: crate::tunnel::Network) {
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
        format!(
            "шлюз: {s}; сообщений «иди к роутеру» выброшено {}, пакетов не отправлено {}",
            self.dropped.load(Ordering::Relaxed),
            self.failed.load(Ordering::Relaxed)
        )
    }

    fn finish(&self, log: &Log) {
        for t in self.threads.lock().map(|mut v| std::mem::take(&mut *v)).unwrap_or_default() {
            let _ = t.join();
        }
        let rest = self.engine.lock().map(|mut e| e.drain()).unwrap_or_default();
        send_all(&self.handle, rest, &self.failed);
        log.line(&self.stats_line());
    }
}

pub fn merge(main: &VecDeque<Decision>, sides: Vec<VecDeque<Decision>>) -> VecDeque<Decision> {
    if sides.iter().all(VecDeque::is_empty) {
        return main.clone();
    }
    let mut all: Vec<Decision> = main.iter().cloned().chain(sides.into_iter().flatten()).collect();
    all.sort_by(|a, b| a.time.cmp(&b.time));
    let skip = all.len().saturating_sub(RECENT);
    all.into_iter().skip(skip).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gateway_follows_chosen_mode() {
        assert!(matches!(mode_for("adaptive"), Mode::Adaptive(_)));
        assert_eq!(mode_for("sni-split"), Mode::Fixed(desync::SNI_SPLIT));
        assert_eq!(mode_for("nope"), Mode::Fixed(desync::GENERAL));
    }

    #[test]
    fn forwarding_is_turned_back_on_only_after_it_stays_off() {
        let mut k = Keeper::default();
        assert!(!k.needs_turning_on(Some(true)) && !k.needs_turning_on(None));
        assert!(!k.needs_turning_on(Some(false)) && !k.needs_turning_on(Some(true)), "одно выключение на миг не считается");
        assert!(!k.needs_turning_on(Some(false)) && !k.needs_turning_on(None), "карта пропала, состояние неизвестно");
        assert!(!k.needs_turning_on(Some(false)) && k.needs_turning_on(Some(false)));
        assert!(k.turned_on(20, Ok(())).is_some_and(|t| t.contains("20")));
        assert!(!k.needs_turning_on(Some(false)) && k.needs_turning_on(Some(false)), "после успеха следит дальше");
    }

    #[test]
    fn refusal_is_retried_rarely_and_does_not_flood_the_log() {
        let mut k = Keeper::default();
        k.needs_turning_on(Some(false));
        assert!(k.needs_turning_on(Some(false)));
        assert!(k.turned_on(20, Err("отказ".into())).is_some_and(|t| t.contains("отказ")));
        let first = (1..=FAIL_LOOKS * 2).find(|_| k.needs_turning_on(Some(false)));
        assert_eq!(first, Some(FAIL_LOOKS));
        let written = (0..NOTES * 2).filter(|_| k.turned_on(20, Ok(())).is_some()).count() as u32;
        assert_eq!(written, NOTES - 1);
    }

    #[test]
    fn forwarding_of_the_real_card_is_readable() {
        if let Some(idx) = route_interface() {
            assert!(forwarding(idx).is_some());
        }
        assert_eq!(forwarding(u32::MAX), None);
    }

    #[test]
    fn merge_keeps_time_order() {
        let d = |t: &str, id: u64| Decision { id, technique: None, outcome: None, time: t.into(), host: None, app: None, pid: None, handled: true, why: "", parts: 0 };
        let main: VecDeque<Decision> = vec![d("10:00:01", 1), d("10:00:05", 2)].into();
        let merged = merge(&main, vec![vec![d("10:00:03", 7)].into(), vec![d("10:00:09", 8)].into()]);
        assert_eq!(merged.iter().map(|x| x.id).collect::<Vec<_>>(), vec![1, 7, 2, 8]);
        assert_eq!(merge(&main, vec![]), main);
        assert_eq!(merge(&main, vec![VecDeque::new()]), main);
    }
}
