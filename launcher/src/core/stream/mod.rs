pub mod check;
pub mod estats;
pub mod meter;
pub mod obs;
pub mod pin;
pub mod track;

use super::{hosts, hosts::Trouble, paths::Paths, ray, settings};
use check::{Server, Step};
use estats::{Conn, Phase, Raw, Row};
use meter::{Bar, Cause};
use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};
use track::{Event, Session, Tracker};

const APPS: [(&str, &str); 8] = [
    ("streamlabs desktop.exe", "Streamlabs"),
    ("streamlabs obs.exe", "Streamlabs"),
    ("obs64.exe", "OBS"),
    ("obs32.exe", "OBS"),
    ("prismlivestudio.exe", "PRISM Live"),
    ("xsplit.core.exe", "XSplit"),
    ("vmix64.exe", "vMix"),
    ("vmix.exe", "vMix"),
];
const INGEST: [&str; 5] = ["b.rtmps.youtube.com", "a.rtmp.youtube.com", "b.rtmp.youtube.com", "a.upload.youtube.com", "b.upload.youtube.com"];
const SCAN: Duration = Duration::from_secs(3);
const REST: Duration = Duration::from_secs(5);
const FAST: Duration = Duration::from_secs(1);
const MAX_CONNS: usize = 32;
const MAX_HELD: usize = 5;
const MAX_STOPS: usize = 10;
const RTMP: u16 = 1935;

static CLOSED: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Check {
    pub running: bool,
    pub stage: String,
    pub servers: Vec<Server>,
    pub kbit: u32,
    pub done_at: Option<String>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Summary {
    pub app: &'static str,
    pub secs: u64,
    pub mbit: Option<f64>,
    pub loss: Option<f64>,
    pub breaks: Vec<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Notice {
    title: String,
    text: String,
    warn: bool,
}

#[derive(Default)]
struct Shared {
    app: Option<&'static str>,
    denied: bool,
    tracker: Tracker,
    check: Check,
    stop_check: Option<Arc<AtomicBool>>,
    servers: Vec<Server>,
    pinned: Option<IpAddr>,
    pin_error: Option<String>,
    trouble: Option<Trouble>,
    fixing: bool,
    kbit: Option<u32>,
    held: Vec<Notice>,
    last: Option<Summary>,
    raw: Option<Raw>,
    doors: HashSet<IpAddr>,
    entering: bool,
}

static SHARED: LazyLock<Mutex<Shared>> = LazyLock::new(Default::default);

fn with<T>(f: impl FnOnce(&mut Shared) -> T) -> T {
    f(&mut SHARED.lock().unwrap_or_else(|e| e.into_inner()))
}

#[derive(Clone, Debug, PartialEq)]
pub struct Live {
    pub youtube: bool,
    pub connected: bool,
    pub secs: u64,
    pub speed: Option<f64>,
    pub usual: Option<f64>,
    pub loss: Option<f64>,
    pub rtt: Option<u32>,
    pub local: bool,
    pub breaks: Vec<u64>,
    pub cause: Option<Cause>,
    pub advice: Option<u32>,
    pub bars: Vec<Bar>,
    pub server: Option<usize>,
    pub next: Option<usize>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Snapshot {
    pub app: &'static str,
    pub denied: bool,
    pub check: Check,
    pub pinned: Option<IpAddr>,
    pub pin_error: Option<String>,
    pub trouble: Option<Trouble>,
    pub fixing: bool,
    pub kbit: Option<u32>,
    pub last: Option<Summary>,
    pub live: Option<Live>,
}

fn place(servers: &[Server], ip: IpAddr) -> Option<usize> {
    servers.iter().position(|s| s.ip == ip).map(|i| i + 1)
}

fn next_server(servers: &[Server], failed: &HashSet<IpAddr>, now: IpAddr) -> Option<IpAddr> {
    let fine: Vec<IpAddr> = servers.iter().filter(|s| s.ip != now && !matches!(s.result, Some(Err(_)))).map(|s| s.ip).collect();
    fine.iter().find(|ip| !failed.contains(ip)).or(fine.first()).copied()
}

fn view(s: &Session, servers: &[Server], steer: bool) -> Live {
    let ip = s.conn.remote.ip();
    let m = &s.meter;
    Live {
        youtube: s.youtube == Some(true),
        connected: s.live(),
        secs: s.started.elapsed().as_secs(),
        speed: m.speed(),
        usual: m.usual(),
        loss: m.loss(),
        rtt: m.rtt(),
        local: m.local(),
        breaks: s.breaks.iter().map(Duration::as_secs).collect(),
        cause: m.cause(),
        advice: m.advice(),
        bars: m.bars(),
        server: place(servers, ip).filter(|_| s.movable),
        next: next_server(servers, &s.failed, ip).filter(|_| s.movable && steer).and_then(|n| place(servers, n)),
    }
}

pub fn snapshot() -> Option<Snapshot> {
    with(|s| {
        Some(Snapshot {
            app: s.app?,
            denied: s.denied,
            check: s.check.clone(),
            pinned: s.pinned,
            pin_error: s.pin_error.clone(),
            trouble: s.trouble,
            fixing: s.fixing,
            kbit: s.kbit,
            last: s.last.clone(),
            live: s.tracker.session.as_ref().map(|x| view(x, &s.servers, s.trouble.is_none())),
        })
    })
}

pub fn on_air() -> bool {
    with(|s| s.tracker.session.is_some())
}

pub fn hold(title: &str, text: &str, warn: bool) -> bool {
    with(|s| {
        if s.tracker.session.is_none() {
            return false;
        }
        if s.held.len() < MAX_HELD && !s.held.iter().any(|n| n.title == title) {
            s.held.push(Notice { title: title.into(), text: text.into(), warn });
        }
        true
    })
}

fn merged(held: Vec<Notice>) -> Option<Notice> {
    if held.len() < 2 {
        return held.into_iter().next();
    }
    let text = held.iter().map(|n| format!("• {}", n.title)).collect::<Vec<_>>().join("\n");
    Some(Notice { title: "Пока шёл стрим".into(), text, warn: held.iter().any(|n| n.warn) })
}

fn programs(names: &HashMap<u32, String>) -> (HashSet<u32>, Option<&'static str>) {
    let pids = names.iter().filter(|(_, n)| APPS.iter().any(|(a, _)| a == n)).map(|(p, _)| *p).collect();
    let app = APPS.iter().find(|(a, _)| names.values().any(|n| n == a)).map(|(_, title)| *title);
    (pids, app)
}

fn ingest(host: &str) -> bool {
    host == pin::HOST || INGEST.contains(&host)
}

fn entering(rows: &[Row], doors: &HashSet<IpAddr>) -> bool {
    rows.iter().any(|r| r.phase == Phase::Open && (r.conn.remote.port() == RTMP || doors.contains(&r.conn.remote.ip())))
}

fn find_doors() {
    let all: Vec<IpAddr> = std::iter::once(pin::HOST).chain(INGEST).flat_map(check::resolve).collect();
    with(|s| s.doors.extend(all));
}

fn unpin() {
    if with(|s| s.pinned).is_some() && pin::set(None).is_ok() {
        with(|s| (s.pinned, s.trouble) = (None, None));
    }
}

fn pin_to(ip: IpAddr) {
    if CLOSED.load(Ordering::Relaxed) {
        return;
    }
    let done = pin::set(Some(ip)).map(|_| hosts::check(pin::HOST, ip));
    with(|s| match done {
        Ok(t) => (s.pinned, s.pin_error, s.trouble) = (Some(ip), None, t),
        Err(e) => s.pin_error = Some(e),
    });
}

pub fn fix_hosts() {
    if with(|s| std::mem::replace(&mut s.fixing, true)) {
        return;
    }
    std::thread::spawn(|| {
        let done = hosts::allow_reading();
        if let Some(ip) = with(|s| s.pinned).filter(|_| done.is_ok()) {
            if hosts::check(pin::HOST, ip).is_some() {
                let _ = pin::set(None);
            }
            pin_to(ip);
        }
        with(|s| {
            s.fixing = false;
            if let Err(e) = done {
                s.pin_error = Some(e);
            }
        });
    });
}

fn identify(paths: Option<Paths>, conn: Conn) {
    let ip = conn.remote.ip();
    let known = with(|s| s.pinned == Some(ip) || place(&s.servers, ip).is_some());
    let seen = paths.and_then(|p| ray::read_live(&p)).and_then(|(l, _)| {
        l.recent.iter().rev().filter(|i| i.app.as_deref().is_some_and(|a| APPS.iter().any(|(n, _)| *n == a))).find_map(|i| i.host.clone().filter(|h| ingest(h)))
    });
    let main = known || seen.as_deref() == Some(pin::HOST) || check::resolve(pin::HOST).contains(&ip);
    let movable = main && conn.remote.port() == 443;
    let youtube = main || seen.is_some() || INGEST.iter().any(|h| check::resolve(h).contains(&ip));
    let empty = with(|s| {
        if let Some(x) = s.tracker.session.as_mut().filter(|x| x.conn == conn) {
            (x.youtube, x.movable) = (Some(youtube), movable);
        }
        s.servers.is_empty()
    });
    if movable && empty {
        let near: Vec<Server> = check::nearest(&check::addresses()).into_iter().take(check::MAX_SERVERS).map(|(ip, rtt)| Server { ip, rtt, result: None }).collect();
        with(|s| {
            if s.servers.is_empty() {
                s.servers = near;
            }
        });
    }
}

fn ended() {
    let held = with(|s| {
        s.stop_check.take().inspect(|f| f.store(true, Ordering::Relaxed));
        let app = s.app.unwrap_or("OBS");
        if let Some(x) = s.tracker.finished.take() {
            s.last = Some(Summary {
                app,
                secs: x.lost_at.unwrap_or_else(Instant::now).duration_since(x.started).as_secs(),
                mbit: x.meter.average(),
                loss: x.meter.total_loss().filter(|_| !x.meter.local()),
                breaks: x.breaks.iter().map(Duration::as_secs).collect(),
            });
        }
        s.check = Check::default();
        s.servers.clear();
        s.raw = None;
        std::mem::take(&mut s.held)
    });
    unpin();
    if let Some(n) = merged(held) {
        crate::tray::show_notice(&n.title, &n.text, n.warn);
    }
}

fn happened(event: Event, paths: &Option<Paths>) {
    match event {
        Event::Started | Event::Resumed => {
            let conn = with(|s| {
                s.stop_check.take().inspect(|f| f.store(true, Ordering::Relaxed));
                s.tracker.session.as_ref().map(|x| x.conn)
            });
            if let Some(c) = conn {
                let paths = paths.clone();
                std::thread::spawn(move || identify(paths, c));
            }
        }
        Event::Lost => {
            let next = with(|s| {
                let x = s.tracker.session.as_ref().filter(|x| x.movable)?;
                next_server(&s.servers, &x.failed, x.conn.remote.ip())
            });
            if let Some(ip) = next {
                pin_to(ip);
            }
        }
        Event::Ended => ended(),
    }
}

fn journal(event: Option<Event>) {
    use std::io::Write;
    let Some(dir) = std::env::var_os("LOCALAPPDATA").filter(|_| super::LOCAL_BUILD) else { return };
    let line = with(|s| {
        let x = s.tracker.session.as_ref()?;
        let (v, r) = (view(x, &s.servers, s.trouble.is_none()), s.raw?);
        Some(format!(
            "{} {event:?} {} принято {} отправлено {} повторено {} получено {} отклик {} программа {} сеть {} сервер {} очередь {} | {:?} из {:?}, потери {:?}, {:?}",
            v.secs, x.conn.remote, r.acked, r.sent, r.resent, r.received, r.rtt, r.app_ms, r.road_ms, r.server_ms, r.queue, v.speed, v.usual, v.loss, v.cause
        ))
    });
    let Some(line) = line.or_else(|| event.map(|e| format!("{e:?}"))) else { return };
    let path = std::path::Path::new(&dir).join("HolyZapret").join("rayoflight-stream-test.txt");
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{} {line}", crate::log::now_hms());
    }
}

fn look(pids: &HashSet<u32>, enabled: &mut HashSet<Conn>) -> Option<Event> {
    let current = with(|s| s.tracker.session.as_ref().map(|x| x.conn));
    let rows: Vec<Row> = estats::rows()
        .into_iter()
        .filter(|r| (pids.contains(&r.pid) || current == Some(r.conn)) && super::lanproxy::public(&r.conn.remote.ip()))
        .collect();
    let wanted = with(|s| s.tracker.wanted(&rows));
    enabled.retain(|c| rows.iter().any(|r| r.conn == *c));
    let mut denied = false;
    for c in wanted.iter().take(MAX_CONNS) {
        if !enabled.contains(c) {
            match estats::enable(c) {
                0 => {
                    enabled.insert(*c);
                }
                code => denied |= code == estats::DENIED,
            }
        }
    }
    let data: HashMap<Conn, Raw> = wanted.iter().filter(|c| enabled.contains(c)).filter_map(|c| estats::read(c).map(|r| (*c, r))).collect();
    with(|s| {
        s.denied = denied;
        s.entering = entering(&rows, &s.doors);
        s.raw = s.tracker.session.as_ref().and_then(|x| data.get(&x.conn).copied()).or(s.raw);
        s.tracker.tick(Instant::now(), &rows, &data)
    })
}

fn watch(paths: Option<Paths>) {
    let _ = pin::set(None);
    let (mut pids, mut enabled) = (HashSet::new(), HashSet::new());
    let mut scanned: Option<Instant> = None;
    let mut shielded = false;
    loop {
        std::thread::sleep(if pids.is_empty() { REST } else { FAST });
        if scanned.is_none_or(|t| t.elapsed() >= SCAN) {
            scanned = Some(Instant::now());
            let names = if settings::stream_mode() { rayoflight::procs::process_names() } else { HashMap::new() };
            let (found, app) = programs(&names);
            let left = found.is_empty() && with(|s| s.app.is_some());
            pids = found;
            if left {
                with(|s| {
                    s.entering = false;
                    s.tracker.finish()
                });
                ended();
                enabled.clear();
            }
            if pids.is_empty() {
                unpin();
            }
            let kbit = (app == Some("OBS")).then(|| pids.iter().find_map(|p| super::procs::image_path(*p))).and_then(|exe| obs::bitrate(exe.as_deref()));
            with(|s| s.kbit = kbit);
            if with(|s| std::mem::replace(&mut s.app, app)).is_none() && app.is_some() {
                std::thread::spawn(find_doors);
            }
        }
        if !pids.is_empty() {
            let event = look(&pids, &mut enabled);
            journal(event);
            if let Some(e) = event {
                happened(e, &paths);
            }
        }
        let hide = with(|s| s.entering || s.tracker.session.is_some()) && settings::stream_hide();
        if hide || shielded {
            crate::window::shield(hide);
            shielded = hide;
        }
    }
}

pub fn spawn(paths: Option<Paths>) {
    std::thread::spawn(move || watch(paths));
}

pub fn stop() {
    with(|s| s.stop_check.take().inspect(|f| f.store(true, Ordering::Relaxed)));
    unpin();
}

pub fn close() {
    CLOSED.store(true, Ordering::Relaxed);
    stop();
}

pub fn cancel_check() {
    with(|s| s.stop_check.take().inspect(|f| f.store(true, Ordering::Relaxed)));
}

pub fn start_check(kbit: u32, protected: bool) {
    let stop = Arc::new(AtomicBool::new(false));
    let free = with(|s| {
        if s.check.running || s.tracker.session.is_some() {
            return false;
        }
        s.check = Check { running: true, kbit, stage: "Ищу ближайшие серверы YouTube".into(), ..Check::default() };
        s.stop_check = Some(stop.clone());
        s.pin_error = None;
        true
    });
    if !free {
        return;
    }
    std::thread::spawn(move || {
        unpin();
        let rounds = if protected { check::ROUNDS } else { 2 };
        let list = check::run(kbit, rounds, &stop, &mut |step| {
            with(|s| match step {
                Step::Stage(t) => s.check.stage = t,
                Step::Servers(l) => s.check.servers = l,
            })
        });
        if stop.load(Ordering::Relaxed) {
            with(|s| s.check = Check::default());
            return;
        }
        let best = list.first().filter(|s| matches!(s.result, Some(Ok(_)))).map(|s| s.ip);
        let error = match (list.is_empty(), best) {
            (true, _) => Some("До серверов YouTube не достучаться. Проверьте, работает ли интернет".to_string()),
            (false, None) if protected => Some("Серверы YouTube не отвечают ни на один приём обхода. Попробуйте «WARP, если не открылось» на главной и проверьте снова".into()),
            (false, None) => Some("Серверы YouTube не отвечают. Включите защиту и проверьте снова".into()),
            _ => None,
        };
        if let Some(ip) = best {
            with(|s| s.check.stage = "Закрепляю лучший сервер".into());
            pin_to(ip);
        }
        with(|s| {
            s.servers = if best.is_some() { list.clone() } else { Vec::new() };
            s.doors.extend(list.iter().map(|x| x.ip));
            s.stop_check = None;
            s.check = Check { running: false, stage: String::new(), servers: list, kbit, done_at: Some(crate::log::now_hms().chars().take(5).collect()), error };
        });
    });
}

pub fn number(v: f64) -> String {
    format!("{v:.1}").replace('.', ",")
}

pub fn rate_text(kbit: u32) -> String {
    let text = number(kbit as f64 / 1000.0);
    text.strip_suffix(",0").map(str::to_string).unwrap_or(text)
}

pub fn lasted(secs: u64) -> String {
    match (secs / 3600, secs / 60 % 60) {
        (0, 0) => format!("{secs} с"),
        (0, m) => format!("{m} мин"),
        (h, m) => format!("{h} ч {m} мин"),
    }
}

pub fn report_lines(paths: Option<&Paths>) -> Vec<String> {
    let mut out = vec![format!("режим стримера: {}", if settings::stream_mode() { "включён" } else { "выключен" })];
    let breaks = |b: &[u64]| if b.is_empty() { "нет".to_string() } else { b.iter().map(|s| format!("на {}-й мин", s / 60 + 1)).collect::<Vec<_>>().join(", ") };
    with(|s| {
        for (i, x) in s.check.servers.iter().enumerate() {
            let what = match &x.result {
                Some(Ok(v)) => format!("{} из {} Мбит/с, отставание {} с, потери {}", number(v.mbit as f64), rate_text(s.check.kbit), number(v.lag as f64), v.loss.map_or("неизвестны".into(), |l| format!("{}%", number(l as f64)))),
                Some(Err(e)) => format!("не вышло: {e:?}"),
                None => "не проверен".into(),
            };
            out.push(format!("сервер {}: {} мс, {what}", i + 1, x.rtt));
        }
        if let Some(k) = s.kbit {
            out.push(format!("битрейт из настроек OBS: {k}"));
        }
        if let Some(t) = s.trouble {
            out.push(format!("запись в hosts не действует: {}", if t == Trouble::Unreadable { "служба DNS не может прочитать файл" } else { "причина не ясна" }));
        }
        if let Some(e) = &s.pin_error {
            out.push(format!("сервер не закреплён: {e}"));
        }
        if let Some(x) = &s.tracker.session {
            let v = view(x, &s.servers, s.trouble.is_none());
            out.push(format!(
                "эфир идёт {}, YouTube: {}, скорость {}, обычная {}, потери {}, отклик {}, причина {:?}, обрывы: {}",
                lasted(v.secs),
                x.youtube.map_or("не ясно", |y| if y { "да" } else { "нет" }),
                v.speed.map_or("?".into(), number),
                v.usual.map_or("?".into(), number),
                v.loss.map_or("?".into(), number),
                v.rtt.map_or("?".into(), |r| r.to_string()),
                v.cause,
                breaks(&v.breaks)
            ));
        }
        if let Some(r) = &s.raw {
            out.push(format!("счётчики Windows: принято {} КБ, отправлено {} КБ, повторено {} КБ, ждала программа {} мс, сеть {} мс, сервер {} мс, в очереди {} КБ", r.acked / 1024, r.sent / 1024, r.resent / 1024, r.app_ms, r.road_ms, r.server_ms, r.queue / 1024));
        }
        if let Some(l) = &s.last {
            out.push(format!("прошлый эфир ({}): {}, в среднем {} Мбит/с, потери {}, обрывы: {}", l.app, lasted(l.secs), l.mbit.map_or("?".into(), number), l.loss.map_or("неизвестны".into(), |x| format!("{}%", number(x))), breaks(&l.breaks)));
        }
        if s.denied {
            out.push("Windows не дала статистику соединений: нет прав администратора".into());
        }
    });
    let stops = paths.map(|p| ray::log_lines_about(p, "остановка отправки", MAX_STOPS)).unwrap_or_default();
    out.extend(stops.into_iter().map(|l| format!("из журнала движка: {l}")));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use check::{Miss, Speed};

    fn ip(last: u8) -> IpAddr {
        [64, 233, 164, last].into()
    }

    fn server(last: u8, ok: Option<bool>) -> Server {
        let result = ok.map(|holds| if holds { Ok(Speed { mbit: 8.0, lag: 0.0, loss: None, holds }) } else { Err(Miss::Hello) });
        Server { ip: ip(last), rtt: 40, result }
    }

    #[test]
    fn after_a_break_the_next_working_server_is_taken() {
        let list = [server(1, Some(true)), server(2, Some(false)), server(3, Some(true)), server(4, None)];
        let mut failed = HashSet::from([ip(1)]);
        assert_eq!(next_server(&list, &failed, ip(1)), Some(ip(3)), "молчащий сервер пропускаем");
        failed.insert(ip(3));
        assert_eq!(next_server(&list, &failed, ip(3)), Some(ip(4)));
        failed.insert(ip(4));
        assert_eq!(next_server(&list, &failed, ip(4)), Some(ip(1)), "все падали: начинаем сначала");
        assert_eq!(next_server(&[server(1, Some(true))], &failed, ip(1)), None);
        assert_eq!((place(&list, ip(3)), place(&list, ip(9))), (Some(3), None));
    }

    #[test]
    fn window_hides_as_soon_as_the_program_knocks_on_a_streaming_server() {
        let row = |last: u8, port: u16, phase| Row { conn: Conn { local: ([192, 168, 1, 10], 50000).into(), remote: (ip(last), port).into() }, phase, pid: 7 };
        let doors = HashSet::from([ip(1)]);
        assert!(entering(&[row(9, 443, Phase::Open), row(1, 443, Phase::Open)], &doors));
        assert!(entering(&[row(9, RTMP, Phase::Open)], &doors), "RTMP бывает только у стримов");
        assert!(!entering(&[row(9, 443, Phase::Open), row(1, 443, Phase::Closing)], &doors));
        assert!(!entering(&[], &doors));
    }

    #[test]
    fn streaming_programs_are_recognised() {
        let names = |n: &[&str]| -> HashMap<u32, String> { n.iter().enumerate().map(|(i, s)| (i as u32 + 1, s.to_string())).collect() };
        assert_eq!(programs(&names(&["explorer.exe", "obs-browser-page.exe"])), (HashSet::new(), None));
        assert_eq!(programs(&names(&["chrome.exe", "obs64.exe"])), (HashSet::from([2]), Some("OBS")));
        assert_eq!(programs(&names(&["obs64.exe", "streamlabs desktop.exe"])), (HashSet::from([1, 2]), Some("Streamlabs")));
        assert!(ingest("a.rtmps.youtube.com") && ingest("b.upload.youtube.com") && !ingest("www.youtube.com"));
    }

    #[test]
    fn notices_wait_and_come_together() {
        let n = |t: &str, warn| Notice { title: t.into(), text: "подробности".into(), warn };
        assert_eq!(merged(vec![]), None);
        assert_eq!(merged(vec![n("Вышла версия", false)]), Some(n("Вышла версия", false)));
        let all = merged(vec![n("Вышла версия", false), n("YouTube не открывается", true)]).unwrap();
        assert_eq!((all.title.as_str(), all.text.as_str(), all.warn), ("Пока шёл стрим", "• Вышла версия\n• YouTube не открывается", true));
        assert!(!hold("Вышла версия", "", false), "без эфира уведомления идут сразу");
    }

    #[test]
    #[ignore]
    fn cost_of_looking_around() {
        let time = |f: &dyn Fn()| {
            let t = Instant::now();
            (0..20).for_each(|_| f());
            t.elapsed().as_secs_f64() * 1000.0 / 20.0
        };
        let scan = time(&|| drop(rayoflight::procs::process_names()));
        let rows = time(&|| drop(estats::rows()));
        println!("поиск OBS {scan:.2} мс раз в 5 с, таблица соединений {rows:.2} мс раз в 1 с при открытом OBS");
        assert!(scan < 100.0 && rows < 50.0);
    }

    #[test]
    fn durations_are_short() {
        assert_eq!([42, 60, 4320, 6000].map(lasted), ["42 с", "1 мин", "1 ч 12 мин", "1 ч 40 мин"]);
        assert_eq!(number(8.06), "8,1");
        assert_eq!([20000, 6800, 4500, 12000].map(rate_text), ["20", "6,8", "4,5", "12"]);
    }
}
