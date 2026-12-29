use super::paths::Paths;
use super::warp::{Conn, Mode, State};
use super::{ray, settings, warp, warpauto};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const TICK: Duration = Duration::from_secs(1);
const FRESH: Duration = Duration::from_secs(10);
const CONNECT: Duration = Duration::from_secs(25);
const LOST: Duration = Duration::from_secs(20);
const LEAVE: Duration = Duration::from_secs(15);

pub const OFF: &str = "WARP отключился, устройства идут обычным путём";
pub const FAILED: &str = "WARP не подключился, устройства идут обычным путём";
pub const SETUP: &str = "Откройте приложение Cloudflare WARP и примите его условия";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Gate {
    #[default]
    Idle,
    Connecting,
    On,
    Missing,
    Failed(String),
}

static GATE: Mutex<Gate> = Mutex::new(Gate::Idle);
static WORK: Mutex<()> = Mutex::new(());
static HELD: AtomicBool = AtomicBool::new(false);
static PATHS: std::sync::OnceLock<Paths> = std::sync::OnceLock::new();

pub fn state() -> Gate {
    GATE.lock().map(|g| g.clone()).unwrap_or_default()
}

fn set(g: Gate) {
    if let Ok(mut s) = GATE.lock() {
        *s = g;
    }
}

pub fn holds() -> bool {
    HELD.load(Ordering::Relaxed)
}

pub fn retry() {
    if !matches!(state(), Gate::On | Gate::Connecting) {
        set(Gate::Idle);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Before {
    mode: Mode,
    connected: bool,
}

fn pack(b: Before) -> String {
    format!("{} {}", warpauto::mode_name(b.mode), b.connected as u8)
}

fn unpack(text: &str) -> Option<Before> {
    let (mode, on) = text.split_once(' ')?;
    Some(Before { mode: warpauto::mode_from(mode)?, connected: on == "1" })
}

fn before(s: &State, borrowed: Option<Mode>) -> Before {
    match borrowed {
        Some(mode) => Before { mode, connected: false },
        None => Before { mode: s.mode, connected: s.conn == Conn::Connected },
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Undo {
    Disconnect,
    Mode(Mode),
}

fn undo(b: Before) -> Vec<Undo> {
    let mut steps = Vec::new();
    if !b.connected {
        steps.push(Undo::Disconnect);
    }
    if matches!(b.mode, Mode::Proxy | Mode::Doh) {
        steps.push(Undo::Mode(b.mode));
    }
    steps
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Nothing,
    Start,
    Stop,
}

fn plan(wanted: bool, held: bool, unwanted_for: Duration, gate: &Gate) -> Step {
    match (wanted, held) {
        (true, _) if *gate == Gate::Idle => Step::Start,
        (false, true) if unwanted_for >= LEAVE => Step::Stop,
        _ => Step::Nothing,
    }
}

fn enabled() -> bool {
    settings::ray_gateway() && settings::ray_gateway_warp()
}

fn relay(paths: &Paths) -> Option<ray::RelayLive> {
    ray::read_live(paths).filter(|(l, age)| l.running && *age < FRESH).and_then(|(l, _)| l.relay)
}

fn start() -> Gate {
    let Ok(_work) = WORK.lock() else { return Gate::Idle };
    if !enabled() {
        return Gate::Idle;
    }
    let s = warp::query();
    if !s.installed {
        return Gate::Missing;
    }
    if s.needs_setup {
        return Gate::Failed(SETUP.into());
    }
    let borrowed = warpauto::hand_over();
    if settings::warp_gate().is_none() {
        settings::set_warp_gate(Some(&pack(before(&s, borrowed))));
    }
    HELD.store(true, Ordering::Relaxed);
    let joined = (|| {
        if s.mode != Mode::Warp {
            warp::set_mode(Mode::Warp)?;
        }
        if s.conn != Conn::Connected {
            warp::connect()?;
        }
        anyhow::Ok(())
    })();
    if let Err(e) = joined {
        restore();
        return Gate::Failed(format!("{FAILED}: {e}"));
    }
    let at = Instant::now();
    while at.elapsed() < CONNECT {
        if !enabled() {
            restore();
            return Gate::Idle;
        }
        let s = warp::query();
        if s.conn == Conn::Connected && s.mode == Mode::Warp {
            return Gate::On;
        }
        std::thread::sleep(TICK);
    }
    restore();
    Gate::Failed(FAILED.into())
}

fn restore() {
    let saved = settings::warp_gate().and_then(|t| unpack(&t));
    for step in saved.map(undo).unwrap_or_default() {
        let _ = match step {
            Undo::Disconnect => warp::disconnect(),
            Undo::Mode(m) => warp::set_mode(m),
        };
    }
    settings::set_warp_gate(None);
    HELD.store(false, Ordering::Relaxed);
}

pub fn stop() {
    let Ok(_work) = WORK.lock() else { return };
    if holds() || settings::warp_gate().is_some() {
        restore();
    }
    set(Gate::Idle);
}

pub fn on_exit() {
    if enabled() && PATHS.get().and_then(relay).is_some() {
        return;
    }
    stop();
}

pub fn spawn(paths: Paths, log: impl Fn(String) + Send + 'static) {
    let _ = PATHS.set(paths.clone());
    HELD.store(settings::warp_gate().is_some(), Ordering::Relaxed);
    std::thread::spawn(move || {
        let mut unwanted: Option<Instant> = None;
        let mut lost: Option<Instant> = None;
        loop {
            std::thread::sleep(TICK);
            let on = enabled();
            if !on && !holds() {
                if state() != Gate::Idle {
                    set(Gate::Idle);
                }
                (unwanted, lost) = (None, None);
                continue;
            }
            let live = relay(&paths).filter(|_| on);
            let quiet = if live.is_some() {
                unwanted = None;
                Duration::ZERO
            } else if on {
                unwanted.get_or_insert_with(Instant::now).elapsed()
            } else {
                LEAVE
            };
            match plan(live.is_some(), holds(), quiet, &state()) {
                Step::Start => {
                    set(Gate::Connecting);
                    let g = start();
                    match &g {
                        Gate::On => log("Шлюз: WARP подключён, устройства идут через него".into()),
                        Gate::Failed(e) => log(format!("Шлюз: {e}")),
                        _ => {}
                    }
                    set(g);
                    lost = None;
                }
                Step::Stop => {
                    stop();
                    log("Шлюз: WARP вернулся в прежнее состояние".into());
                }
                Step::Nothing => {}
            }
            let Some(l) = live.filter(|_| state() == Gate::On) else {
                lost = None;
                continue;
            };
            if l.on {
                lost = None;
            } else if lost.get_or_insert_with(Instant::now).elapsed() >= LOST {
                lost = None;
                let s = warp::query();
                if s.conn == Conn::Disconnected || s.mode != Mode::Warp {
                    if s.mode == Mode::Warp {
                        stop();
                    } else {
                        settings::set_warp_gate(None);
                        HELD.store(false, Ordering::Relaxed);
                    }
                    set(Gate::Failed(OFF.into()));
                    log(format!("Шлюз: {OFF}"));
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn st(conn: Conn, mode: Mode) -> State {
        State { installed: true, conn, mode, reason: String::new(), needs_setup: false }
    }

    #[test]
    fn warp_returns_to_what_it_was() {
        let off = before(&st(Conn::Disconnected, Mode::Warp), None);
        assert_eq!(undo(off), vec![Undo::Disconnect]);
        let proxy = before(&st(Conn::Connected, Mode::Proxy), None);
        assert_eq!(undo(proxy), vec![Undo::Mode(Mode::Proxy)], "прокси пользователя остаётся подключённым");
        let own = before(&st(Conn::Connected, Mode::Warp), None);
        assert_eq!(undo(own), vec![], "WARP был включён до нас");
        let borrowed = before(&st(Conn::Connected, Mode::Proxy), Some(Mode::Doh));
        assert_eq!(undo(borrowed), vec![Undo::Disconnect, Undo::Mode(Mode::Doh)]);
        for b in [off, proxy, own, borrowed] {
            assert_eq!(unpack(&pack(b)), Some(b));
        }
        assert_eq!((unpack(""), unpack("warp"), unpack("x 1")), (None, None, None));
    }

    #[test]
    fn warp_is_held_only_while_the_gateway_needs_it() {
        let long = LEAVE;
        assert_eq!(plan(true, false, Duration::ZERO, &Gate::Idle), Step::Start);
        assert_eq!(plan(true, true, Duration::ZERO, &Gate::Idle), Step::Start, "после перезапуска лаунчера");
        assert_eq!(plan(true, true, Duration::ZERO, &Gate::On), Step::Nothing);
        assert_eq!(plan(true, false, Duration::ZERO, &Gate::Failed(FAILED.into())), Step::Nothing, "повтор только по кнопке");
        assert_eq!(plan(true, false, Duration::ZERO, &Gate::Missing), Step::Nothing);
        assert_eq!(plan(false, true, Duration::from_secs(3), &Gate::On), Step::Nothing, "движок просто перечитывает настройки");
        assert_eq!(plan(false, true, long, &Gate::On), Step::Stop);
        assert_eq!(plan(false, false, long, &Gate::Idle), Step::Nothing);
    }
}
