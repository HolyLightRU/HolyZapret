use super::hotspot::{self, State};
use crate::log::Lvl;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const ICS_ADDRESS: Ipv4Addr = Ipv4Addr::new(192, 168, 137, 1);
const DNS_PORT: u16 = 53;
const DHCP_PORT: u16 = 67;
const SETTLE: Duration = Duration::from_secs(10);
const GAP: Duration = Duration::from_secs(2);
const ANSWER: Duration = Duration::from_millis(1500);
const PROBES: usize = 5;
const OFF_PAUSE: Duration = Duration::from_secs(5);
const SERVICE_PAUSE: Duration = Duration::from_secs(5);
const SERVICE_WAIT: Duration = Duration::from_secs(15);
const TURN_TRIES: u32 = 3;
const TURN_PAUSE: Duration = Duration::from_secs(3);
const HISTORY: usize = 12;
const EXIT_WAIT: Duration = Duration::from_secs(90);
pub const TRIES: u32 = 4;

static SWITCHING: AtomicBool = AtomicBool::new(false);
static LEAVING: AtomicBool = AtomicBool::new(false);

pub fn before_exit() {
    LEAVING.store(true, Ordering::SeqCst);
    let until = Instant::now() + EXIT_WAIT;
    while SWITCHING.load(Ordering::SeqCst) && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(100));
    }
}

struct Switching;

impl Switching {
    fn begin() -> Option<Switching> {
        SWITCHING.store(true, Ordering::SeqCst);
        let s = Switching;
        (!LEAVING.load(Ordering::SeqCst)).then_some(s)
    }
}

impl Drop for Switching {
    fn drop(&mut self) {
        SWITCHING.store(false, Ordering::SeqCst);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Health {
    Good,
    NoDns,
    NoDhcp,
    Unclear,
}

impl Health {
    fn label(self) -> &'static str {
        match self {
            Health::Good => "исправен",
            Health::NoDns => "нет DNS",
            Health::NoDhcp => "нет DHCP",
            Health::Unclear => "неясно",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Answer {
    Ok,
    Refused,
    Silent,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Stage {
    #[default]
    Idle,
    Checking,
    Fixing(u32),
    Broken,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    Started,
    Watch,
    Button,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum End {
    Fixed(u32),
    Ask,
    Failed,
    Unclear,
    Off,
    Error(String),
}

trait Hands {
    fn on(&mut self) -> bool;
    fn machines(&mut self) -> bool;
    fn step(&mut self, n: u32, sharing: bool, kind: Health);
    fn restart(&mut self, sharing: bool) -> Result<(), String>;
    fn check(&mut self) -> Health;
}

fn repair(mut kind: Health, agreed: bool, h: &mut impl Hands) -> End {
    let mut restarted = false;
    for n in 1..=TRIES {
        if !h.on() {
            return End::Off;
        }
        let sharing = kind == Health::NoDns || restarted;
        if sharing && !agreed && h.machines() {
            return End::Ask;
        }
        restarted |= !sharing;
        h.step(n, sharing, kind);
        if let Err(e) = h.restart(sharing) {
            return End::Error(e);
        }
        kind = h.check();
        match kind {
            Health::Good => return End::Fixed(n),
            Health::Unclear => return if h.on() { End::Unclear } else { End::Off },
            Health::NoDns | Health::NoDhcp => {}
        }
    }
    End::Failed
}

fn decide(answers: &[Answer], dhcp: impl FnOnce() -> bool) -> Option<Health> {
    match answers {
        [.., Answer::Ok, Answer::Ok] => Some(Health::Good),
        [.., Answer::Refused, Answer::Refused] => Some(if dhcp() { Health::NoDns } else { Health::NoDhcp }),
        a if a.len() >= PROBES => Some(Health::Unclear),
        _ => None,
    }
}

fn pick(inside: &[(Ipv4Addr, u8)]) -> Option<Ipv4Addr> {
    let mut all = inside.iter().map(|(ip, _)| *ip);
    match inside {
        [(only, _)] => Some(*only),
        _ => all.find(|ip| *ip == ICS_ADDRESS),
    }
}

fn address() -> Option<Ipv4Addr> {
    pick(&rayoflight::hotspot::place(&rayoflight::tunnel::adapters()?).inside)
}

fn ask(to: SocketAddr) -> Answer {
    let mut id = [0u8; 2];
    rayoflight::sys::random(&mut id);
    let mut query = id.to_vec();
    query.extend_from_slice(&[1, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
    query.extend_from_slice(b"\x07example\x03com\0\0\x01\0\x01");
    let Ok(sock) = rayoflight::ports::udp(Ipv4Addr::UNSPECIFIED) else { return Answer::Silent };
    if sock.connect(to).is_err() || sock.send(&query).is_err() {
        return Answer::Silent;
    }
    let until = Instant::now() + ANSWER;
    let mut buf = [0u8; 1500];
    while let Some(left) = until.checked_duration_since(Instant::now()).filter(|d| !d.is_zero()) {
        let _ = sock.set_read_timeout(Some(left));
        match sock.recv(&mut buf) {
            Ok(n) if n >= 12 && buf[..2] == id && buf[2] & 0x80 != 0 => return Answer::Ok,
            Ok(_) => continue,
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => return Answer::Refused,
            Err(_) => break,
        }
    }
    Answer::Silent
}

fn turned_on() -> bool {
    hotspot::state().is_ok_and(|s| s == State::On)
}

fn look(settle: Duration, alive: &dyn Fn() -> bool) -> Health {
    let until = Instant::now() + settle;
    while Instant::now() < until {
        if !alive() {
            return Health::Unclear;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    if !turned_on() {
        return Health::Unclear;
    }
    let Some(ip) = address() else { return Health::Unclear };
    let dhcp = || rayoflight::procs::udp_v4().contains(&(ip, DHCP_PORT));
    let mut answers = Vec::new();
    loop {
        answers.push(ask((ip, DNS_PORT).into()));
        if let Some(h) = decide(&answers, dhcp) {
            return if alive() && turned_on() && address() == Some(ip) { h } else { Health::Unclear };
        }
        std::thread::sleep(GAP);
        if !alive() {
            return Health::Unclear;
        }
    }
}

fn turn(on: bool) -> Result<(), String> {
    let mut n = 1;
    loop {
        match hotspot::set(on) {
            Err(_) if n < TURN_TRIES => {
                n += 1;
                std::thread::sleep(TURN_PAUSE);
            }
            r => return r,
        }
    }
}

fn cycle(stop: impl FnOnce() -> Result<(), String>, between: impl FnOnce(), start: impl FnOnce() -> Result<(), String>) -> Result<(), String> {
    stop().map_err(|e| format!("Не удалось перезапустить хот-спот. {e}"))?;
    between();
    start().map_err(|e| format!("После перезапуска хот-спот не включился. {e}"))
}

pub fn is_machine(name: &str) -> bool {
    let n = name.to_lowercase();
    n.starts_with("vmmem") || n == "vmwp" || n == "vmwp.exe"
}

fn restart_sharing() -> Result<String, String> {
    use windows_sys::Win32::Foundation::{ERROR_SERVICE_ALREADY_RUNNING, ERROR_SERVICE_NOT_ACTIVE, GetLastError};
    use windows_sys::Win32::System::Services::*;
    struct Close(SC_HANDLE);
    impl Drop for Close {
        fn drop(&mut self) {
            unsafe { CloseServiceHandle(self.0) };
        }
    }
    let code = || unsafe { GetLastError() };
    let name: Vec<u16> = "SharedAccess\0".encode_utf16().collect();
    unsafe {
        let scm = OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT);
        if scm.is_null() {
            return Err(format!("нет доступа к службам, код {}", code()));
        }
        let _scm = Close(scm);
        let svc = OpenServiceW(scm, name.as_ptr(), SERVICE_STOP | SERVICE_START | SERVICE_QUERY_STATUS);
        if svc.is_null() {
            return Err(format!("нет доступа к SharedAccess, код {}", code()));
        }
        let _svc = Close(svc);
        let query = || {
            let mut st: SERVICE_STATUS_PROCESS = std::mem::zeroed();
            let mut need = 0;
            let size = std::mem::size_of::<SERVICE_STATUS_PROCESS>() as u32;
            let ok = QueryServiceStatusEx(svc, SC_STATUS_PROCESS_INFO, &mut st as *mut _ as *mut u8, size, &mut need) != 0;
            ok.then_some((st.dwCurrentState, st.dwProcessId))
        };
        let before = query().ok_or_else(|| format!("состояние SharedAccess неизвестно, код {}", code()))?;
        let mut st: SERVICE_STATUS = std::mem::zeroed();
        let mut refused = None;
        if ControlService(svc, SERVICE_CONTROL_STOP, &mut st) == 0 {
            let e = code();
            if e != ERROR_SERVICE_NOT_ACTIVE {
                refused = Some(e);
            }
        }
        let until = Instant::now() + SERVICE_WAIT;
        while refused.is_none() && Instant::now() < until {
            match query() {
                Some((SERVICE_STOPPED, _)) => break,
                Some((SERVICE_RUNNING, pid)) if pid != before.1 => break,
                _ => std::thread::sleep(Duration::from_millis(200)),
            }
        }
        let until = Instant::now() + SERVICE_WAIT;
        let mut start_error = 0;
        loop {
            if let Some((SERVICE_RUNNING, pid)) = query() {
                return match refused {
                    Some(e) => Err(format!("Windows не остановила SharedAccess, код {e}")),
                    None => Ok(if pid == before.1 { "процесс прежний".into() } else { "процесс новый".into() }),
                };
            }
            if StartServiceW(svc, 0, std::ptr::null()) == 0 {
                let e = code();
                if e != ERROR_SERVICE_ALREADY_RUNNING {
                    start_error = e;
                }
            }
            if Instant::now() > until {
                return Err(format!("SharedAccess не запустилась за 15 с, код {start_error}"));
            }
            std::thread::sleep(Duration::from_millis(300));
        }
    }
}

struct Claim;

impl Claim {
    fn take() -> Option<Claim> {
        (!crate::tray::working() && crate::tray::claim()).then_some(Claim)
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        crate::tray::release();
    }
}

#[derive(Default)]
struct Inner {
    token: u64,
    stage: Stage,
    gave_up: bool,
    history: Vec<String>,
}

#[derive(Default)]
pub struct Care(Mutex<Inner>);

impl Care {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn stage(&self) -> Stage {
        self.lock().stage
    }

    pub fn reset(&self) -> bool {
        let mut i = self.lock();
        if matches!(i.stage, Stage::Fixing(_)) {
            return false;
        }
        i.token += 1;
        i.stage = Stage::Idle;
        true
    }

    fn begin(&self, why: Why) -> Option<u64> {
        let mut i = self.lock();
        match (i.stage, why) {
            (Stage::Fixing(_), _) | (Stage::Checking, Why::Watch | Why::Button) => return None,
            _ => {}
        }
        i.token += 1;
        if why != Why::Watch {
            i.stage = Stage::Checking;
        }
        Some(i.token)
    }

    fn set(&self, token: u64, stage: Stage) -> bool {
        let mut i = self.lock();
        if i.token != token {
            return false;
        }
        i.stage = stage;
        true
    }

    fn alive(&self, token: u64) -> bool {
        self.lock().token == token
    }

    fn remember(&self, text: String) {
        let mut i = self.lock();
        let text = format!("{} {text}", rayoflight::sys::clock());
        if i.history.len() >= HISTORY {
            i.history.remove(0);
        }
        i.history.push(text);
    }

    pub fn report(&self) -> Vec<String> {
        let i = self.lock();
        if i.history.is_empty() {
            return vec!["Проверка хот-спота: сбоев не было".into()];
        }
        std::iter::once("Проверка и починка хот-спота:".to_string()).chain(i.history.iter().map(|l| format!("  {l}"))).collect()
    }

    fn found(&self, token: u64, why: Why, health: Health) -> bool {
        let mut i = self.lock();
        if i.token != token {
            return false;
        }
        let broken = matches!(health, Health::NoDns | Health::NoDhcp);
        let fix = broken && (why == Why::Button || (why == Why::Started && !i.gave_up));
        i.stage = match (health, why, i.stage) {
            _ if fix => Stage::Checking,
            (Health::Good, ..) | (Health::Unclear, Why::Started, _) => Stage::Idle,
            (Health::Unclear, Why::Watch, now) => now,
            (Health::Unclear, Why::Button, _) => Stage::Broken,
            (_, Why::Watch, Stage::Failed) => Stage::Failed,
            _ => Stage::Broken,
        };
        fix
    }

    fn finish(&self, token: u64, end: &End) {
        let mut i = self.lock();
        if i.token != token {
            return;
        }
        i.gave_up = match end {
            End::Failed => true,
            End::Fixed(_) => false,
            _ => i.gave_up,
        };
        i.stage = match end {
            End::Fixed(_) | End::Unclear | End::Off | End::Error(_) => Stage::Idle,
            End::Ask => Stage::Broken,
            End::Failed => Stage::Failed,
        };
    }

    pub fn run(self: &Arc<Self>, why: Why, say: impl Fn(Lvl, String) + Send + 'static, wake: impl Fn() + Send + 'static) {
        let Some(token) = self.begin(why) else { return };
        let care = self.clone();
        std::thread::spawn(move || {
            let before = care.stage();
            let alive = || care.alive(token);
            let health = look(if why == Why::Button { Duration::ZERO } else { SETTLE }, &alive);
            let fix = care.found(token, why, health);
            if alive() && matches!(health, Health::NoDns | Health::NoDhcp) && (why != Why::Watch || before == Stage::Idle) {
                care.remember(format!("сбой: {}", health.label()));
            }
            wake();
            if fix {
                care.fix(token, why, health, &say, &wake);
            } else if why == Why::Button && alive() {
                match health {
                    Health::Good => say(Lvl::Ok, "Хот-спот уже работает, чинить ничего не нужно".into()),
                    _ => say(Lvl::Info, "Проверить хот-спот не получилось. Проверьте интернет на компьютере и попробуйте ещё раз".into()),
                }
            }
            wake();
        });
    }

    fn fix(&self, token: u64, why: Why, health: Health, say: &dyn Fn(Lvl, String), wake: &dyn Fn()) {
        let Some(_claim) = Claim::take() else {
            self.set(token, Stage::Broken);
            if why == Why::Button {
                say(Lvl::Info, "Сейчас выполняется другое действие. Попробуйте починить хот-спот позже".into());
            }
            return;
        };
        if !self.set(token, Stage::Fixing(1)) {
            return;
        }
        let end = repair(health, why == Why::Button, &mut Real { care: self, token, wake });
        self.remember(match &end {
            End::Fixed(n) => format!("починен, попыток {n}"),
            End::Ask => "для починки нужно разрешение: работают виртуальные машины или WSL".into(),
            End::Failed => format!("не починился, попыток {TRIES}"),
            End::Unclear => "после перезапуска проверить не удалось".into(),
            End::Off => "хот-спот выключили, починка остановлена".into(),
            End::Error(e) => format!("починка прервана: {e}"),
        });
        self.finish(token, &end);
        match end {
            End::Fixed(_) => say(Lvl::Ok, "Хот-спот исправлен. Если устройство не подключилось само, подключите его заново".into()),
            End::Unclear => say(Lvl::Info, "Хот-спот перезапущен, но проверить его не получилось. Проверьте интернет на устройстве".into()),
            End::Error(e) => say(Lvl::Err, e),
            End::Failed => say(Lvl::Err, "Починить хот-спот не получилось".into()),
            End::Ask | End::Off => {}
        }
    }
}

struct Real<'a> {
    care: &'a Care,
    token: u64,
    wake: &'a dyn Fn(),
}

impl Hands for Real<'_> {
    fn on(&mut self) -> bool {
        turned_on()
    }

    fn machines(&mut self) -> bool {
        super::procs::names().values().any(|n| is_machine(n))
    }

    fn step(&mut self, n: u32, sharing: bool, kind: Health) {
        self.care.set(self.token, Stage::Fixing(n));
        self.care.remember(format!("попытка {n}, {}: {}", kind.label(), if sharing { "перезапуск SharedAccess" } else { "перезапуск хот-спота" }));
        (self.wake)();
    }

    fn restart(&mut self, sharing: bool) -> Result<(), String> {
        let between = || {
            std::thread::sleep(OFF_PAUSE);
            if sharing {
                self.care.remember(match restart_sharing() {
                    Ok(t) => format!("SharedAccess перезапущена, {t}"),
                    Err(e) => format!("SharedAccess: {e}"),
                });
                std::thread::sleep(SERVICE_PAUSE);
            }
        };
        let _switching = Switching::begin().ok_or("Лаунчер закрывается")?;
        cycle(|| turn(false), between, || turn(true))
    }

    fn check(&mut self) -> Health {
        let health = look(SETTLE, &|| true);
        self.care.remember(format!("после попытки: {}", health.label()));
        health
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::net::UdpSocket;

    struct Model {
        checks: Vec<Health>,
        machines: bool,
        on: Vec<bool>,
        error: bool,
        done: Vec<&'static str>,
    }

    impl Hands for Model {
        fn on(&mut self) -> bool {
            if self.on.is_empty() { true } else { self.on.remove(0) }
        }
        fn machines(&mut self) -> bool {
            self.machines
        }
        fn step(&mut self, _: u32, _: bool, _: Health) {}
        fn restart(&mut self, sharing: bool) -> Result<(), String> {
            self.done.push(if sharing { "служба" } else { "хот-спот" });
            if self.error { Err("нет".into()) } else { Ok(()) }
        }
        fn check(&mut self) -> Health {
            self.checks.remove(0)
        }
    }

    fn model(checks: &[Health]) -> Model {
        Model { checks: checks.to_vec(), machines: false, on: Vec::new(), error: false, done: Vec::new() }
    }

    #[test]
    fn each_failure_gets_its_own_repair() {
        use Health::*;
        let run = |first, agreed, mut m: Model| {
            let end = repair(first, agreed, &mut m);
            (end, m.done)
        };
        assert_eq!(run(NoDhcp, false, model(&[Good])), (End::Fixed(1), vec!["хот-спот"]));
        assert_eq!(run(NoDns, false, model(&[Good])), (End::Fixed(1), vec!["служба"]));
        assert_eq!(run(NoDhcp, false, model(&[NoDhcp, Good])), (End::Fixed(2), vec!["хот-спот", "служба"]));
        assert_eq!(run(NoDns, false, model(&[NoDhcp, NoDhcp, Good])), (End::Fixed(3), vec!["служба", "хот-спот", "служба"]));
        let (end, done) = run(NoDhcp, true, model(&[NoDns; 4]));
        assert_eq!((end, done), (End::Failed, vec!["хот-спот", "служба", "служба", "служба"]));
        assert_eq!(run(NoDns, false, model(&[Unclear])), (End::Unclear, vec!["служба"]));
    }

    #[test]
    fn machines_need_consent_only_for_the_service() {
        use Health::*;
        let with = |checks: &[Health]| Model { machines: true, ..model(checks) };
        let mut m = with(&[]);
        assert_eq!((repair(NoDns, false, &mut m), m.done.len()), (End::Ask, 0));
        let mut m = with(&[Good]);
        assert_eq!((repair(NoDhcp, false, &mut m), m.done), (End::Fixed(1), vec!["хот-спот"]));
        let mut m = with(&[NoDhcp]);
        assert_eq!((repair(NoDhcp, false, &mut m), m.done), (End::Ask, vec!["хот-спот"]));
        let mut m = with(&[Good]);
        assert_eq!((repair(NoDns, true, &mut m), m.done), (End::Fixed(1), vec!["служба"]));
        assert!(["vmmem", "vmmemWSL", "VMWP.exe", "vmmemCmZygote"].iter().all(|n| is_machine(n)));
        assert!(!["vmcompute.exe", "vmms.exe", "chrome.exe"].iter().any(|n| is_machine(n)));
    }

    #[test]
    fn repair_stops_when_the_user_turns_the_hotspot_off() {
        let mut m = Model { on: vec![false], ..model(&[]) };
        assert_eq!((repair(Health::NoDns, true, &mut m), m.done.len()), (End::Off, 0));
        let mut m = Model { on: vec![true, false], ..model(&[Health::NoDns]) };
        assert_eq!((repair(Health::NoDns, true, &mut m), m.done.len()), (End::Off, 1));
        let mut m = Model { on: vec![true, false], ..model(&[Health::Unclear]) };
        assert_eq!((repair(Health::NoDns, true, &mut m), m.done.len()), (End::Off, 1));
        let mut m = Model { error: true, ..model(&[]) };
        assert_eq!((repair(Health::NoDns, true, &mut m), m.done.len()), (End::Error("нет".into()), 1));
    }

    #[test]
    fn one_odd_answer_is_not_a_failure() {
        use Answer::{Ok as Yes, Refused as No, Silent as Quiet};
        let d = |a: &[Answer]| decide(a, || true);
        assert_eq!([d(&[]), d(&[Yes]), d(&[No]), d(&[Yes, No]), d(&[No, Yes])], [None; 5]);
        assert_eq!(d(&[No, Yes, Yes]), Some(Health::Good));
        assert_eq!(d(&[Yes, No, No]), Some(Health::NoDns));
        assert_eq!(decide(&[No, No], || false), Some(Health::NoDhcp));
        assert_eq!(decide(&[Yes, Yes], || false), Some(Health::Good), "если DNS отвечает, хот-спот не трогаем");
        assert_eq!([d(&[Quiet, Quiet]), d(&[Quiet; 5]), d(&[No, Quiet, No, Quiet, No])], [None, Some(Health::Unclear), Some(Health::Unclear)]);
    }

    #[test]
    fn closed_silent_and_working_dns_differ() {
        let server = || rayoflight::ports::udp(Ipv4Addr::LOCALHOST).unwrap();
        let good = server();
        let at = good.local_addr().unwrap();
        let t = std::thread::spawn(move || {
            let mut b = [0u8; 600];
            let (n, from) = good.recv_from(&mut b).unwrap();
            let mut wrong = b[..n].to_vec();
            wrong[0] ^= 1;
            wrong[2] |= 0x80;
            good.send_to(&wrong, from).unwrap();
            b[2] |= 0x80;
            good.send_to(&b[..n], from).unwrap();
        });
        assert_eq!(ask(at), Answer::Ok);
        t.join().unwrap();
        let wrong = server();
        let at = wrong.local_addr().unwrap();
        let t = std::thread::spawn(move || {
            let mut b = [0u8; 600];
            let (n, from) = wrong.recv_from(&mut b).unwrap();
            b[0] ^= 1;
            b[2] |= 0x80;
            wrong.send_to(&b[..n], from).unwrap();
            wrong
        });
        assert_eq!(ask(at), Answer::Silent, "ответ с чужим номером не считается");
        drop(t.join().unwrap());
        let quiet: UdpSocket = server();
        assert_eq!(ask(quiet.local_addr().unwrap()), Answer::Silent);
        let closed = server().local_addr().unwrap();
        assert_eq!(ask(closed), Answer::Refused);
    }

    #[test]
    fn hotspot_address_is_chosen_only_when_it_is_clear() {
        let other = Ipv4Addr::new(192, 168, 50, 1);
        assert_eq!(pick(&[]), None);
        assert_eq!(pick(&[(other, 24)]), Some(other));
        assert_eq!(pick(&[(other, 24), (ICS_ADDRESS, 24)]), Some(ICS_ADDRESS));
        assert_eq!(pick(&[(other, 24), (Ipv4Addr::new(192, 168, 60, 1), 24)]), None);
    }

    #[test]
    fn hotspot_is_turned_on_after_every_stop() {
        let run = |stop: bool, start: bool| {
            let log = RefCell::new(Vec::new());
            let res = |ok: bool| if ok { Ok(()) } else { Err("ошибка".to_string()) };
            let r = cycle(
                || {
                    log.borrow_mut().push("стоп");
                    res(stop)
                },
                || log.borrow_mut().push("служба"),
                || {
                    log.borrow_mut().push("старт");
                    res(start)
                },
            );
            (r.is_ok(), log.into_inner())
        };
        assert_eq!(run(true, true), (true, vec!["стоп", "служба", "старт"]));
        assert_eq!(run(false, true), (false, vec!["стоп"]));
        assert_eq!(run(true, false), (false, vec!["стоп", "служба", "старт"]));
    }

    #[test]
    fn only_a_fresh_start_or_the_button_begins_a_repair() {
        let care = Care::default();
        let t = care.begin(Why::Watch).unwrap();
        assert!(!care.found(t, Why::Watch, Health::NoDns));
        assert_eq!(care.stage(), Stage::Broken);
        let t = care.begin(Why::Watch).unwrap();
        assert!(!care.found(t, Why::Watch, Health::Unclear) && care.stage() == Stage::Broken, "неясный итог ничего не меняет");
        let t = care.begin(Why::Button).unwrap();
        assert!(care.begin(Why::Button).is_none() && care.begin(Why::Watch).is_none());
        assert!(care.found(t, Why::Button, Health::NoDns));
        assert!(care.set(t, Stage::Fixing(1)) && !care.reset() && care.begin(Why::Started).is_none(), "починку нельзя прервать посередине");
        care.finish(t, &End::Failed);
        assert_eq!(care.stage(), Stage::Failed);
        let t = care.begin(Why::Watch).unwrap();
        assert!(!care.found(t, Why::Watch, Health::NoDhcp) && care.stage() == Stage::Failed);
        let t = care.begin(Why::Started).unwrap();
        assert!(!care.found(t, Why::Started, Health::NoDns), "после неудачи сам больше не чинит");
        assert_eq!(care.stage(), Stage::Broken);
        let t = care.begin(Why::Button).unwrap();
        assert!(care.found(t, Why::Button, Health::NoDns));
        care.finish(t, &End::Fixed(1));
        let t = care.begin(Why::Started).unwrap();
        assert!(care.found(t, Why::Started, Health::NoDhcp), "после удачной починки снова чинит сам");
        assert!(care.reset());
        assert!(!care.set(t, Stage::Fixing(1)) && !care.found(t, Why::Started, Health::NoDns), "выключение отменяет проверку");
        assert_eq!(care.stage(), Stage::Idle);
    }

    #[test]
    fn report_keeps_only_the_last_lines() {
        let care = Care::default();
        assert!(care.report()[0].contains("сбоев не было"));
        (0..HISTORY + 5).for_each(|n| care.remember(format!("запись {n}")));
        let r = care.report();
        assert_eq!(r.len(), HISTORY + 1);
        assert!(r[1].ends_with("запись 5") && r[HISTORY].ends_with(&format!("запись {}", HISTORY + 4)));
    }

    #[test]
    #[ignore]
    fn hotspot_health_live() {
        println!("включён {}, адрес найден {}, состояние {:?}", turned_on(), address().is_some(), look(Duration::ZERO, &|| true));
        println!("виртуальные машины: {}", super::super::procs::names().values().any(|n| is_machine(n)));
    }
}
