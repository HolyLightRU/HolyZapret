use crate::gateway::Side;
use crate::vtest;
use crate::desync::Config;
use crate::guard::{self, Pulse};
use crate::flows::{Action, Engine, Lists, Mode, QuicCfg, QuicMode, Stats};
use crate::lists::{Hosts, Nets};
use crate::procs::{self, Apps, ProcMap};
use crate::profiles::{self, Own, Ports};
use crate::sys;
use crate::svc;
use crate::windivert::{self, Address, Handle, Shutter};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::net::IpAddr;
use std::time::{Duration, Instant};

pub const PATTERN: &str = "tls_clienthello_www_google_com.bin";
pub const WINWS_MUTEX: &str = "Global\\winws_windivert_mutex";
pub const PRIORITY: i16 = -100;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Args {
    pub bin: PathBuf,
    pub lists: PathBuf,
    pub priority: i16,
    pub log: Option<PathBuf>,
    pub dry_run: bool,
    pub app_all: Vec<String>,
    pub app_skip: Vec<String>,
    pub verbose: bool,
    pub follow: Option<String>,
    pub service: bool,
    pub live: Option<PathBuf>,
    pub live_ms: u64,
    pub quic: Option<String>,
    pub autolist: Option<PathBuf>,
    pub own: Own,
    pub game_tcp: Ports,
    pub game_udp: Ports,
    pub experiment: String,
    pub memory: Option<PathBuf>,
    pub forward_watch: bool,
    pub forward: bool,
    pub forward_warp: bool,
    pub hotspot: bool,
    pub warp: Option<u16>,
    pub warp_force: Vec<String>,
    pub dns: bool,
    pub video: Option<String>,
}

pub fn parse_args(args: impl IntoIterator<Item = String>) -> Result<Args, String> {
    let mut bin = None;
    let mut lists = None;
    let mut priority = PRIORITY;
    let mut log = None;
    let mut dry_run = false;
    let mut app_all = Vec::new();
    let mut app_skip = Vec::new();
    let mut verbose = false;
    let mut follow = None;
    let mut service = false;
    let mut live = None;
    let mut live_ms = 2000u64;
    let mut quic = None;
    let mut autolist = None;
    let mut own = Own::default();
    let mut game_tcp = Ports::default();
    let mut game_udp = Ports::default();
    let mut experiment = "general".to_string();
    let mut memory = None;
    let mut forward_watch = false;
    let mut dns = false;
    let mut video = None;
    let mut forward = false;
    let mut forward_warp = false;
    let mut hotspot = false;
    let mut warp = None;
    let mut warp_force = Vec::new();
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        let (k, inline) = match a.split_once('=') {
            Some((k, v)) => (k.to_string(), Some(v.to_string())),
            None => (a.clone(), None),
        };
        let mut value = || inline.clone().or_else(|| it.next()).ok_or_else(|| format!("у {k} нет значения"));
        match k.as_str() {
            "--bin" => bin = Some(PathBuf::from(value()?)),
            "--lists" => lists = Some(PathBuf::from(value()?)),
            "--log" => log = Some(PathBuf::from(value()?)),
            "--priority" => {
                priority = value()?.parse().map_err(|_| "приоритет должен быть числом от -30000 до 30000".to_string())?;
                if !(-30000..=30000).contains(&priority) {
                    return Err("приоритет должен быть числом от -30000 до 30000".into());
                }
            }
            "--dry-run" => dry_run = true,
            "--forward-watch" => forward_watch = true,
            "--forward" => forward = true,
            "--forward-warp" => forward_warp = true,
            "--hotspot" => hotspot = true,
            "--warp" => warp = Some(value()?.parse().map_err(|_| "--warp должен быть номером порта прокси WARP".to_string())?),
            "--warp-force" => warp_force.push(value()?),
            "--app-all" => app_all.push(value()?),
            "--app-skip" => app_skip.push(value()?),
            "--verbose" => verbose = true,
            "--follow" => follow = Some(value()?),
            "--service" => service = true,
            "--dns" => dns = true,
            "--video" => {
                let v = value()?.to_lowercase();
                if crate::desync::video(&v).is_none() && v != crate::ws::AUTO {
                    return Err(format!("неизвестный режим видео {v}: auto, ws, ws2"));
                }
                video = Some(v);
            }
            "--stamp" | "--config" => {
                value()?;
            }
            "--live" => live = Some(PathBuf::from(value()?)),
            "--live-ms" => {
                live_ms = value()?.parse().map_err(|_| "--live-ms должен быть числом миллисекунд".to_string())?;
                live_ms = live_ms.clamp(100, 60000);
            }
            "--memory" => memory = Some(PathBuf::from(value()?)),
            "--own" => own = Own::parse(&value()?)?,
            "--autolist" => autolist = Some(PathBuf::from(value()?)),
            "--game-tcp" => game_tcp = Ports::parse(&value()?)?,
            "--game-udp" => game_udp = Ports::parse(&value()?)?,
            "--quic" => {
                let q = value()?.to_lowercase();
                if QuicMode::parse(&q).is_none() {
                    return Err(format!("неизвестный режим QUIC {q}: {}", QuicMode::NAMES.join(", ")));
                }
                quic = Some(q);
            }
            "--experiment" => {
                experiment = value()?.to_lowercase();
                if Mode::parse(&experiment).is_none() {
                    let names: Vec<&str> = crate::desync::TECHNIQUES.iter().map(|t| t.name).collect();
                    return Err(format!("неизвестный эксперимент {experiment}: {}, adaptive", names.join(", ")));
                }
            }
            other => return Err(format!("неизвестный параметр {other}")),
        }
    }
    Ok(Args { bin: bin.ok_or("не указан --bin")?, lists: lists.ok_or("не указан --lists")?, priority, log, dry_run, app_all, app_skip, verbose, follow, service, live, live_ms, quic, autolist, own, game_tcp, game_udp, experiment, memory, forward_watch, forward, forward_warp, hotspot, warp, warp_force, dns, video })
}

pub fn config_path(args: &[String]) -> Option<PathBuf> {
    args.iter().enumerate().find_map(|(i, a)| match a.split_once('=') {
        Some(("--config", v)) => Some(PathBuf::from(v)),
        _ if a == "--config" => args.get(i + 1).map(PathBuf::from),
        _ => None,
    })
}

pub fn config_tokens(text: &str) -> Vec<String> {
    text.trim_start_matches('\u{feff}').lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from).collect()
}

pub fn stamp_of(text: &str) -> Option<String> {
    let t = config_tokens(text);
    t.iter().position(|l| l == "--stamp").and_then(|i| t.get(i + 1).cloned())
}

pub fn cli_bin(args: &[String]) -> Option<PathBuf> {
    args.iter().enumerate().find_map(|(i, a)| match a.split_once('=') {
        Some(("--bin", v)) => Some(PathBuf::from(v)),
        _ if a == "--bin" => args.get(i + 1).map(PathBuf::from),
        _ => None,
    })
}

static PINNED_BIN: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

fn own_bin() -> PathBuf {
    PINNED_BIN
        .get()
        .cloned()
        .or_else(|| std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)))
        .unwrap_or_default()
}

fn same_dir(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| p.to_string_lossy().trim_end_matches(['\\', '/']).to_lowercase();
    norm(a) == norm(b)
}

pub fn pin_config(mut args: Args, path: &Path, bin: PathBuf) -> Result<Args, String> {
    args.bin = bin;
    let dir = path.parent().unwrap_or(Path::new(""));
    for p in [&args.log, &args.live, &args.memory, &args.autolist].into_iter().flatten() {
        if !p.parent().is_some_and(|d| same_dir(d, dir)) {
            return Err(format!("файл {} не в папке настроек {}", p.display(), dir.display()));
        }
    }
    Ok(args)
}

fn config_args(text: &str, path: &Path) -> Result<Args, String> {
    let bin = own_bin();
    let mut tokens = config_tokens(text);
    if !tokens.iter().any(|t| t == "--bin" || t.starts_with("--bin=")) {
        tokens.splice(0..0, ["--bin".to_string(), bin.display().to_string()]);
    }
    parse_args(tokens).and_then(|a| pin_config(a, path, bin))
}

pub fn read_config(path: &Path) -> Result<(Args, String), String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("не прочитан файл настроек {}: {e}", path.display()))?;
    let args = config_args(&text, path).map_err(|e| format!("файл настроек {}: {e}", path.display()))?;
    Ok((args, text))
}

pub type Loaded = (Args, String);

fn changed_config(config: Option<&(PathBuf, String)>, bad: &mut Option<String>, log: &Log) -> Option<Loaded> {
    let (path, text) = config?;
    let fresh = std::fs::read_to_string(path).ok().filter(|t| t != text && Some(t) != bad.as_ref())?;
    match config_args(&fresh, path) {
        Ok(a) => Some((a, fresh)),
        Err(e) => {
            log.line(&format!("новые настройки не приняты, работаю на прежних: {e}"));
            *bad = Some(fresh);
            None
        }
    }
}

pub fn load_lists(dir: &Path) -> Lists {
    let f = |n: &str| dir.join(n);
    Lists {
        hosts: Hosts::load(&[&f("list-general.txt"), &f("list-general-user.txt")]),
        host_excludes: Hosts::load(&[&f("list-exclude.txt"), &f("list-exclude-user.txt")]),
        ip_excludes: Nets::load(&[&f("ipset-exclude.txt"), &f("ipset-exclude-user.txt")]),
        google: Hosts::load(&[&f("list-google.txt")]),
        ipset: Nets::load(&[&f("ipset-all-user.txt")]),
        ..Default::default()
    }
}

pub const FAKE_HTTP: &str = "tls_clienthello_www_sferum_ru.bin";
pub const FAKE_VOICE: &str = "ACTIVE_DISCORD_UDP.bin";
pub const FAKE_GAME_UDP: &str = "ACTIVE_GAME_UDP.bin";

fn port_clause(field: &str, ranges: &[(u16, u16)]) -> Vec<String> {
    ranges.iter().map(|(a, b)| if a == b { format!("{field} == {a}") } else { format!("({field} >= {a} and {field} <= {b})") }).collect()
}

pub const QUIC_WHAT: &str = "(udp and udp.DstPort == 443 and udp.PayloadLength >= 1200 and udp.Payload[0] >= 0xC0 and udp.Payload[0] <= 0xCF)";

fn filter_what(quic: bool, own: &Own, game_tcp: &Ports, game_udp: &Ports) -> String {
    let mut tcp_ports = vec!["tcp.DstPort == 443".to_string()];
    if own.http || own.myip_tcp {
        tcp_ports.push("tcp.DstPort == 80".into());
    }
    let mut extra: Vec<u16> = Vec::new();
    if own.cf {
        extra.extend(profiles::CF_PORTS);
    }
    if own.myip_tcp && !extra.contains(&8443) {
        extra.push(8443);
    }
    tcp_ports.extend(extra.iter().map(|p| format!("tcp.DstPort == {p}")));
    if own.game_tcp {
        tcp_ports.extend(port_clause("tcp.DstPort", game_tcp.ranges()));
    }
    let flags = "(tcp.Syn or tcp.Rst or tcp.Fin or tcp.PayloadLength > 0)";
    let tcp = if tcp_ports.len() == 1 { format!("tcp and {} and {flags}", tcp_ports[0]) } else { format!("tcp and ({}) and {flags}", tcp_ports.join(" or ")) };
    let mut udp: Vec<String> = Vec::new();
    if quic {
        udp.push(QUIC_WHAT.into());
    }
    if own.voice {
        let ports = port_clause("udp.DstPort", &profiles::VOICE).join(" or ");
        udp.push(format!("(udp and ({ports}) and ((udp.PayloadLength == 74 and udp.Payload16[0] == 0x0001) or (udp.PayloadLength >= 20 and udp.Payload32[1] == 0x2112A442)))"));
    }
    if own.game_udp && !game_udp.is_empty() {
        udp.push(format!("(udp and ({}))", port_clause("udp.DstPort", game_udp.ranges()).join(" or ")));
    }
    if udp.is_empty() { tcp } else { format!("(({tcp}) or {})", udp.join(" or ")) }
}

pub fn filter_for(quic: bool, own: &Own, game_tcp: &Ports, game_udp: &Ports) -> String {
    local_filter(&filter_what(quic, own, game_tcp, game_udp))
}

pub fn forward_filter(quic: bool, own: &Own, game_tcp: &Ports, game_udp: &Ports) -> String {
    let (v4, v6) = local_parts();
    format!("!impostor and {} and ((ip and {v4}) or (ipv6 and {v6}))", filter_what(quic, own, game_tcp, game_udp))
}

pub fn public_v4(args: &Args) -> String {
    let (v4, _) = local_parts();
    format!("{} and {v4}", filter_what(args.quic.is_some(), &args.own, &args.game_tcp, &args.game_udp))
}

pub fn forward_lists(args: &Args) -> Lists {
    let mut lists = load_lists(&args.lists);
    lists.own = args.own;
    if let Some(p) = &args.autolist {
        lists.auto = Hosts::load(&[p]);
    }
    lists.game_tcp = args.game_tcp.clone();
    lists.game_udp = args.game_udp.clone();
    lists
}

pub fn filter(quic: bool) -> String {
    filter_for(quic, &Own::default(), &Ports::default(), &Ports::default())
}

fn local_filter(what: &str) -> String {
    let (v4, v6) = local_parts();
    format!("outbound and !impostor and !loopback and {what} and ((ip and {v4}) or (ipv6 and {v6}))")
}

pub const QUIC_FAKE: &str = "quic_initial_www_google_com.bin";

pub fn local_parts() -> (String, String) {
    let v4 = [
        ("0.0.0.0", "0.255.255.255"),
        ("10.0.0.0", "10.255.255.255"),
        ("100.64.0.0", "100.127.255.255"),
        ("127.0.0.0", "127.255.255.255"),
        ("169.254.0.0", "169.254.255.255"),
        ("172.16.0.0", "172.31.255.255"),
        ("192.168.0.0", "192.168.255.255"),
        ("224.0.0.0", "255.255.255.255"),
    ]
    .iter()
    .map(|(a, b)| format!("(ip.DstAddr < {a} or ip.DstAddr > {b})"))
    .collect::<Vec<_>>()
    .join(" and ");
    let v6 = [("fc00::", "fdff:ffff:ffff:ffff:ffff:ffff:ffff:ffff"), ("fe80::", "febf:ffff:ffff:ffff:ffff:ffff:ffff:ffff"), ("ff00::", "ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff")]
        .iter()
        .map(|(a, b)| format!("(ipv6.DstAddr < {a} or ipv6.DstAddr > {b})"))
        .collect::<Vec<_>>()
        .join(" and ");
    let v6 = format!("ipv6.DstAddr > ::1 and {v6}");
    (v4, v6)
}

pub struct Log {
    file: Option<Mutex<std::fs::File>>,
}

impl Log {
    pub fn open(path: Option<&Path>) -> Log {
        let big = path.and_then(|p| std::fs::metadata(p).ok()).is_some_and(|m| m.len() > 1024 * 1024);
        let file = path
            .and_then(|p| if big { std::fs::File::create(p).ok() } else { std::fs::OpenOptions::new().create(true).append(true).open(p).ok() })
            .map(Mutex::new);
        Log { file }
    }

    pub fn line(&self, text: &str) {
        let l = format!("{} {text}\n", sys::clock());
        let _ = std::io::stdout().write_all(l.as_bytes());
        if let Some(f) = &self.file {
            if let Ok(mut f) = f.lock() {
                let _ = f.write_all(l.as_bytes());
            }
        }
    }
}

pub fn stats_line(s: &Stats, flows: usize) -> String {
    let mut l = format!(
        "обработано {}, пропущено {}, без TCP timestamps {}, запасной приём {}, отпущено без изменений {}, потоков {}",
        s.handled, s.skipped, s.no_ts, s.fallback, s.flushed, flows
    );
    if s.resent > 0 {
        l.push_str(&format!(", повторов ClientHello с обходом {}", s.resent));
    }
    if s.name_late > 0 {
        l.push_str(&format!(", имя сайта не в первом пакете {} (разрезано по имени {})", s.name_late, s.name_cut));
    }
    if s.closed_early > 0 {
        l.push_str(&format!(", программа сама закрыла до ответа сервера {}", s.closed_early));
    }
    if s.answered + s.reset + s.silent + s.frozen > 0 {
        l.push_str(&format!("; итоги: ответ {}, сброс {}, тишина {}", s.answered, s.reset, s.silent));
        if s.frozen > 0 {
            l.push_str(&format!(", заморозка {}", s.frozen));
        }
        for (name, t) in &s.by_tech {
            l.push_str(&format!("; {name}: {} из {}", t.answered, t.answered + t.reset + t.silent + t.frozen));
        }
    }
    if s.rst_filter + s.rst_server + s.rst_far + s.rst_blind > 0 {
        l.push_str(&format!("; сбросы: от фильтра {}, от сервера {}, дальше сервера {}, не определить {}", s.rst_filter, s.rst_server, s.rst_far, s.rst_blind));
    }
    if s.voice + s.game_udp > 0 {
        l.push_str(&format!(", голос Discord {}, игры UDP {}", s.voice, s.game_udp));
    }
    if s.app_all + s.app_skipped > 0 {
        l.push_str(&format!(", целиком по программе {}, программ в исключениях {}", s.app_all, s.app_skipped));
    }
    l
}

pub(crate) fn esc(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o
}

pub(crate) fn opt(v: &Option<String>) -> String {
    v.as_deref().map(|s| format!("\"{}\"", esc(s))).unwrap_or_else(|| "null".into())
}

pub fn live_json(s: &Stats, flows: usize, recent: &std::collections::VecDeque<crate::flows::Decision>, running: bool, mode: &str, gateway: bool) -> String {
    let items: Vec<String> = recent
        .iter()
        .map(|d| {
            format!(
                "{{\"time\":\"{}\",\"host\":{},\"app\":{},\"pid\":{},\"handled\":{},\"why\":\"{}\",\"technique\":{},\"outcome\":{},\"parts\":{}}}",
                esc(&d.time),
                opt(&d.host),
                opt(&d.app),
                d.pid.map(|p| p.to_string()).unwrap_or_else(|| "null".into()),
                d.handled,
                esc(d.why),
                opt(&d.technique.map(String::from)),
                opt(&d.outcome.map(|o| o.name().to_string())),
                d.parts
            )
        })
        .collect();
    let techs: Vec<String> = s
        .by_tech
        .iter()
        .map(|(n, t)| format!("{{\"name\":\"{}\",\"used\":{},\"answered\":{},\"reset\":{},\"silent\":{},\"frozen\":{}}}", esc(n), t.used, t.answered, t.reset, t.silent, t.frozen))
        .collect();
    format!(
        "{{\"running\":{running},\"gateway\":{gateway},\"time\":\"{}\",\"mode\":\"{}\",\"handled\":{},\"skipped\":{},\"no_ts\":{},\"fallback\":{},\"voice\":{},\"game_udp\":{},\"auto_added\":{},\"flushed\":{},\"flows\":{flows},\"answered\":{},\"reset\":{},\"silent\":{},\"frozen\":{},\"rst\":[{},{},{},{}],\"techniques\":[{}],\"recent\":[{}]}}",
        esc(&sys::clock()),
        esc(mode),
        s.handled,
        s.skipped,
        s.no_ts,
        s.fallback,
        s.voice,
        s.game_udp,
        s.auto_added,
        s.flushed,
        s.answered,
        s.reset,
        s.silent,
        s.frozen,
        s.rst_filter,
        s.rst_server,
        s.rst_far,
        s.rst_blind,
        techs.join(","),
        items.join(",")
    )
}

const TCP_REPLY: &str = "tcp and tcp.SrcPort == 443 and ((tcp.Syn and tcp.Ack) or tcp.Rst or (tcp.PayloadLength > 5 and tcp.Payload[0] == 0x16 and tcp.Payload[5] == 0x02))";
const QUIC_REPLY: &str = "(udp and udp.SrcPort == 443 and udp.PayloadLength > 6 and udp.Payload[0] >= 0xC0)";

pub fn inbound_what(quic: bool) -> String {
    if quic { format!("(({TCP_REPLY}) or {QUIC_REPLY})") } else { format!("({TCP_REPLY})") }
}

pub fn inbound_filter(quic: bool, game_udp: Option<&Ports>) -> String {
    let tcp = TCP_REPLY;
    let mut parts = vec![format!("({tcp})")];
    if quic {
        parts.push(QUIC_REPLY.into());
    }
    if let Some(ports) = game_udp.filter(|p| !p.is_empty()) {
        let (v4, v6) = local_parts();
        let (v4, v6) = (v4.replace("DstAddr", "SrcAddr"), v6.replace("DstAddr", "SrcAddr"));
        parts.push(format!(
            "(udp and udp.PayloadLength > 0 and ({}) and ((ip and {v4}) or (ipv6 and {v6})))",
            port_clause("udp.SrcPort", ports.ranges()).join(" or ")
        ));
    }
    if parts.len() == 1 {
        format!("inbound and !loopback and {tcp}")
    } else {
        format!("inbound and !loopback and ({})", parts.join(" or "))
    }
}

pub fn udp_auto(args: &Args) -> bool {
    args.own.game_udp && !args.game_udp.is_empty() && Mode::is_adaptive(&args.experiment)
}

fn append_lines(path: &Path, lines: &[String]) {
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        for l in lines {
            let _ = f.write_all(format!("{l}\r\n").as_bytes());
        }
    }
}

fn write_live(path: &Path, text: &str) {
    let tmp = path.with_extension("tmp");
    if std::fs::write(&tmp, text).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

fn obey(order: crate::problem::Order, dir: &Path, engine: &Mutex<Engine<Address>>, log: &Log, dns: bool) -> bool {
    use crate::problem::{Order, Quic};
    match order {
        Order::Start { token, app } => {
            if let Ok(mut e) = engine.lock() {
                e.trace_start(&token, &app, Instant::now());
            }
            log.line(&format!("запись проблемы начата: {app}"));
            if dns {
                std::thread::spawn(crate::dns::flush_cache);
            }
            false
        }
        Order::Stop(token) => {
            if let Ok(mut e) = engine.lock() {
                e.trace_stop(&token, Instant::now());
            }
            false
        }
        Order::Cancel(token) => {
            if let Ok(mut e) = engine.lock() {
                e.trace_cancel(&token);
            }
            false
        }
        Order::Retry { token, sites } => {
            let changed: Vec<(String, &str, &str)> = engine
                .lock()
                .map(|mut e| sites.into_iter().filter_map(|(h, t)| e.retry_site(&h, &t).map(|(from, to)| (h, from, to))).collect())
                .unwrap_or_default();
            for (h, from, to) in &changed {
                log.line(&format!("приём подбирается заново: {h} — был {from}, теперь {to}"));
            }
            write_live(&dir.join(crate::problem::RESULT_FILE), &crate::problem::retry_json(&token, &changed));
            !changed.is_empty()
        }
        Order::Quic { token, what, sites } => {
            let done = engine.lock().is_ok_and(|mut e| match what {
                Quic::Try => e.quic_try(&sites, Instant::now()),
                Quic::Keep => e.quic_keep(&sites),
                Quic::Back => {
                    e.quic_back(&sites);
                    true
                }
            });
            let text = match (what, done) {
                (_, false) => "QUIC для сайтов изменить не удалось",
                (Quic::Try, _) => "QUIC временно отключён для сайтов",
                (Quic::Keep, _) => "QUIC отключён для сайтов, запомнено",
                (Quic::Back, _) => "QUIC снова включён для сайтов",
            };
            log.line(&format!("{text}: {}", sites.join(", ")));
            write_live(&dir.join(crate::problem::RESULT_FILE), &crate::problem::quic_json(&token, done));
            done && what != Quic::Try
        }
        Order::Video { token, mode } => {
            let file = dir.join(vtest::RESULT_FILE);
            match mode.filter(|_| guard::TEST) {
                Some(m) => {
                    log.line(&format!("проверка видео: включаю режим {}", m.name()));
                    if vtest::state().begin(&token, m, Instant::now()) {
                        vtest::servers().clear();
                    }
                }
                None if mode.is_some() => write_live(&file, &vtest::off_json(&token, false)),
                None => {
                    if vtest::state().end(&token) {
                        log.line("проверка видео закончена, возвращаю обычные настройки");
                    } else {
                        write_live(&file, &vtest::off_json(&token, true));
                    }
                }
            }
            false
        }
    }
}

fn watch_network(net: &crate::tunnel::Network, was: &mut bool, log: &Log) {
    let on = !net.tunnel.is_empty();
    if on != *was {
        *was = on;
        log.line(if on {
            "подключён WARP: результаты соединений через него самоподстройка не запоминает"
        } else {
            "WARP отключён: самоподстройка снова запоминает результаты"
        });
    }
}

fn names(set: &std::collections::HashSet<String>) -> String {
    let mut v: Vec<&str> = set.iter().map(String::as_str).collect();
    v.sort();
    v.join(", ")
}

pub(crate) fn deliver(h: &Handle, log: &Log, out: Vec<(Vec<u8>, Address)>) {
    for (p, a) in out {
        if !h.send_built(&p, &a) {
            log.line("не удалось отправить пакет");
        }
    }
}

static CURRENT: Mutex<Vec<(u64, Shutter)>> = Mutex::new(Vec::new());
static GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn shut_current() {
    if let Ok(v) = CURRENT.lock() {
        for (_, s) in v.iter() {
            s.shutdown();
        }
    }
}

fn shut_own(generation: u64) {
    if let Ok(v) = CURRENT.lock() {
        for (_, s) in v.iter().filter(|(g, _)| *g == generation) {
            s.shutdown();
        }
    }
}

fn register(generation: u64, shutters: impl IntoIterator<Item = Shutter>) {
    if let Ok(mut v) = CURRENT.lock() {
        v.extend(shutters.into_iter().map(|s| (generation, s)));
    }
}

fn is_latest(generation: u64) -> bool {
    GENERATION.load(Ordering::SeqCst) == generation
}

fn prepare_lists(args: &Args, log: &Log) -> Result<Lists, String> {
    let mut lists = load_lists(&args.lists);
    lists.apps = Apps::parse(&args.app_all, &args.app_skip);
    lists.own = args.own;
    if let Some(p) = &args.autolist {
        lists.auto = Hosts::load(&[p]);
        log.line(&format!("автосписок: сайтов {}", lists.auto.len()));
    }
    lists.game_tcp = args.game_tcp.clone();
    lists.game_udp = args.game_udp.clone();
    let owned = args.own.names();
    if !owned.is_empty() {
        log.line(&format!("профили general: {}, «Мои IP» адресов {}, google доменов {}", owned.join(", "), lists.ipset.as_slice().len(), lists.google.len()));
    }
    if lists.hosts.is_empty() {
        return Err(format!("в {} нет list-general.txt или он пустой", args.lists.display()));
    }
    log.line(&format!(
        "списки: доменов {}, исключённых доменов {}, исключённых сетей {}",
        lists.hosts.len(),
        lists.host_excludes.len(),
        lists.ip_excludes.as_slice().len()
    ));
    if !lists.apps.all.is_empty() {
        log.line(&format!("обходить целиком: {}", names(&lists.apps.all)));
    }
    if !lists.apps.skip.is_empty() {
        log.line(&format!("не трогать: {}", names(&lists.apps.skip)));
    }
    Ok(lists)
}

pub fn run(args: Args) -> Result<(), String> {
    run_with(args, None)
}

pub fn run_config(path: PathBuf, bin: Option<PathBuf>) -> Result<(), String> {
    if let Some(b) = bin {
        let _ = PINNED_BIN.set(b);
    }
    let (args, text) = read_config(&path)?;
    run_with(args, Some((path, text)))
}

fn run_with(args: Args, config: Option<(PathBuf, String)>) -> Result<(), String> {
    let log = Arc::new(Log::open(args.log.as_deref()));
    let result = run_all(args, config, &log);
    crate::ws::close_left(&log);
    result
}

fn run_all(args: Args, config: Option<(PathBuf, String)>, log: &Arc<Log>) -> Result<(), String> {
    log.line(&format!("RayOfLight {} запускается", env!("CARGO_PKG_VERSION")));
    let hook_log = log.clone();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current().name().unwrap_or("без имени").to_string();
        hook_log.line(&format!("сбой в потоке {thread}: {info}"));
        guard::fault();
    }));
    let mut args = args;
    let mut config = config;
    let mut reloaded = false;
    loop {
        match run_logged(&args, log, config.as_ref()) {
            Ok(None) => return Ok(()),
            Ok(Some((a, t))) => {
                args = a;
                if let Some(c) = config.as_mut() {
                    c.1 = t;
                }
                reloaded = true;
            }
            Err(e) => {
                log.line(&format!("ошибка: {e}"));
                if !reloaded {
                    return Err(e);
                }
                log.line("жду исправленных настроек, перехват выключен");
                crate::ws::close_left(log);
                let mut bad = None;
                loop {
                    if sys::stopping() {
                        return Ok(());
                    }
                    std::thread::sleep(guard::POLL);
                    if let Some((a, t)) = changed_config(config.as_ref(), &mut bad, log) {
                        args = a;
                        if let Some(c) = config.as_mut() {
                            c.1 = t;
                        }
                        break;
                    }
                }
            }
        }
    }
}

fn run_logged(args: &Args, log: &Arc<Log>, config: Option<&(PathBuf, String)>) -> Result<Option<Loaded>, String> {
    let pattern = std::fs::read(args.bin.join(PATTERN)).map_err(|e| format!("не прочитан {}: {e}", args.bin.join(PATTERN).display()))?;
    let mut cfg = Config::general(pattern).ok_or("шаблон seqovl пустой или встроенный фейк испорчен")?;
    let read = |n: &str| std::fs::read(args.bin.join(n)).map_err(|e| format!("не прочитан {}: {e}", args.bin.join(n).display()));
    if args.own.http || args.own.myip_tcp || args.own.game_tcp {
        cfg.fake_http = read(FAKE_HTTP)?;
    }
    if args.own.voice {
        cfg.fake_voice = read(FAKE_VOICE)?;
    }
    if args.own.game_udp {
        cfg.fake_game_udp = read(FAKE_GAME_UDP)?;
    }
    let first = prepare_lists(args, log)?;
    log.line(&format!("эксперимент: {}", args.experiment));
    let quic = match args.quic.as_deref().and_then(QuicMode::parse) {
        Some(mode) => {
            let path = args.bin.join(QUIC_FAKE);
            let fake = std::fs::read(&path).map_err(|e| format!("не прочитан {}: {e}", path.display()))?;
            let q = QuicCfg::new(mode, fake).ok_or_else(|| format!("{} не похож на первый пакет QUIC", path.display()))?;
            log.line(&format!("QUIC: {}", mode.tech()));
            Some(q)
        }
        None => None,
    };
    let lib = windivert::Lib::load(&args.bin)?;
    if args.forward_watch {
        if args.dry_run {
            lib.check(crate::watch::FORWARD_FILTER, windivert::LAYER_NETWORK_FORWARD)?;
            lib.check(crate::watch::REDIRECT_FILTER, windivert::LAYER_NETWORK)?;
            log.line("проверка без запуска: фильтры наблюдения в порядке");
            return Ok(None);
        }
        return crate::watch::run(&lib, args.priority, log).map(|_| None);
    }
    if args.dry_run {
        lib.check(&filter_for(args.quic.is_some(), &args.own, &args.game_tcp, &args.game_udp), windivert::LAYER_NETWORK)?;
        lib.check(&inbound_filter(args.quic.is_some(), udp_auto(args).then_some(&args.game_udp)), windivert::LAYER_NETWORK)?;
        if args.video.is_some() {
            let ips: Vec<std::net::Ipv4Addr> = (0..crate::ws::MAX_IPS as u32).map(|i| std::net::Ipv4Addr::from(0xADC2_0000 + i)).collect();
            if let Some(f) = crate::ws::ack_filter(&ips) {
                lib.check(&f, windivert::LAYER_NETWORK)?;
            }
        }
        lib.check(vtest::FILTER, windivert::LAYER_NETWORK)?;
        let nets: Vec<crate::qwatch::Net> = (0..crate::qwatch::MAX_NETS as u8).map(|i| crate::qwatch::Net::V4([173, 194, i])).collect();
        if let Some(f) = crate::qwatch::filter(&nets) {
            lib.check(&f, windivert::LAYER_NETWORK)?;
        }
        if args.dns {
            lib.check(crate::dns::FILTER, windivert::LAYER_NETWORK)?;
        }
        if args.forward {
            lib.check(&forward_filter(args.quic.is_some(), &args.own, &args.game_tcp, &args.game_udp), windivert::LAYER_NETWORK_FORWARD)?;
            lib.check(crate::watch::REDIRECT_FILTER, windivert::LAYER_NETWORK)?;
            if args.forward_warp {
                crate::relay::check(&lib)?;
            }
            log.line("шлюз: фильтры в порядке");
        }
        if args.hotspot {
            let outside = (1..=16u8).map(|i| std::net::Ipv4Addr::new(192, 168, 1, i)).collect();
            let inside = vec![(std::net::Ipv4Addr::new(192, 168, 137, 1), 24), (std::net::Ipv4Addr::new(192, 168, 50, 1), 24)];
            let place = crate::hotspot::Place { inside, outside };
            lib.check(&crate::hotspot::outer_filter(&place, &public_v4(args)), windivert::LAYER_NETWORK_FORWARD)?;
            lib.check(&crate::hotspot::watch_filter(&place, args.quic.is_some()), windivert::LAYER_NETWORK_FORWARD)?;
            log.line("хот-спот: фильтры в порядке");
        }
        log.line("проверка без запуска: шаблон, списки, фильтры и WinDivert.dll в порядке");
        return Ok(None);
    }
    sys::on_stop(shut_current);
    let mut restarts = guard::Restarts::default();
    let Some(name) = args.follow.as_deref() else {
        let mut lists = Some(first);
        loop {
            let l = match lists.take() {
                Some(l) => l,
                None => prepare_lists(args, log)?,
            };
            match guarded(args, &lib, cfg.clone(), quic.clone(), l, log, None, config) {
                End::Done(r) => return r.map(|_| None),
                End::Reload(a, t) => return Ok(Some((a, t))),
                End::Retest => {}
                End::Again => {
                    if !pause(&mut restarts, log) {
                        return Ok(None);
                    }
                }
            }
        }
    };
    log.line(&format!("слежу за службой {name}: перехват работает, только пока она запущена"));
    let mut lists = Some(first);
    while !sys::stopping() {
        if !svc::running(name) {
            std::thread::sleep(Duration::from_secs(1));
            continue;
        }
        let l = match lists.take() {
            Some(l) => l,
            None => match prepare_lists(args, log) {
                Ok(l) => l,
                Err(e) => {
                    log.line(&format!("списки не прочитаны: {e}"));
                    crate::ws::close_left(log);
                    std::thread::sleep(Duration::from_secs(5));
                    continue;
                }
            },
        };
        match guarded(args, &lib, cfg.clone(), quic.clone(), l, log, Some(name), config) {
            End::Done(Ok(())) => crate::ws::close_left(log),
            End::Done(Err(e)) => {
                log.line(&format!("перехват не включился: {e}"));
                crate::ws::close_left(log);
                std::thread::sleep(Duration::from_secs(5));
            }
            End::Reload(a, t) => return Ok(Some((a, t))),
            End::Retest => {}
            End::Again => {
                if !pause(&mut restarts, log) {
                    break;
                }
            }
        }
    }
    log.line("RayOfLight остановлен");
    Ok(None)
}

enum End {
    Done(Result<(), String>),
    Again,
    Retest,
    Reload(Args, String),
}

fn pause(restarts: &mut guard::Restarts, log: &Log) -> bool {
    let wait = restarts.next(Instant::now());
    log.line(&format!("сторож: запускаю перехват заново через {} с (перезапуск {})", wait.as_secs(), restarts.total));
    if wait >= crate::ws::LEFT_WAIT {
        crate::ws::close_left(log);
    }
    let until = Instant::now() + wait;
    while Instant::now() < until {
        if sys::stopping() {
            return false;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    !sys::stopping()
}

#[allow(clippy::too_many_arguments)]
fn guarded(args: &Args, lib: &windivert::Lib, cfg: Config, quic: Option<QuicCfg>, lists: Lists, log: &Arc<Log>, follow: Option<&str>, config: Option<&(PathBuf, String)>) -> End {
    let ended = Arc::new(AtomicBool::new(false));
    let pulse = Arc::new(Pulse::default());
    let (version, test) = vtest::state().current();
    let args = &vtest::apply(args, test.as_ref());
    guard::take_fault();
    let (tx, rx) = std::sync::mpsc::channel();
    let worker = {
        let (args, lib, log, follow, ended, pulse) = (args.clone(), *lib, log.clone(), follow.map(str::to_string), ended.clone(), pulse.clone());
        std::thread::Builder::new().name("перехват".to_string()).spawn(move || {
            let _ = tx.send(session(&args, &lib, cfg, quic, lists, &log, follow.as_deref(), test.map(|r| (version, r)), ended, pulse));
        })
    };
    if let Err(e) = worker {
        return End::Done(Err(format!("поток перехвата не запустился: {e}")));
    }
    let mut watch = guard::Watch::default();
    let mut last = Instant::now();
    let mut bad = None;
    loop {
        match rx.recv_timeout(guard::POLL) {
            Ok(r) => return if guard::take_fault() && !sys::stopping() { End::Again } else { End::Done(r) },
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                ended.store(true, Ordering::SeqCst);
                shut_current();
                guard::take_fault();
                log.line("сторож: поток перехвата упал, перехват отпущен");
                return if sys::stopping() { End::Done(Ok(())) } else { End::Again };
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }
        if !sys::stopping() {
            if let Some((a, t)) = changed_config(config, &mut bad, log) {
                let mark = stamp_of(&t).map(|m| format!(" (метка {m})")).unwrap_or_default();
                log.line(&format!("настройки изменились{mark}: открываю перехват заново, служба не останавливается"));
                ended.store(true, Ordering::SeqCst);
                shut_current();
                if matches!(rx.recv_timeout(guard::GRACE), Err(std::sync::mpsc::RecvTimeoutError::Timeout)) {
                    log.line("сторож: прежний поток перехвата не завершился, оставляю его");
                }
                guard::take_fault();
                return End::Reload(a, t);
            }
            let late = vtest::state().expire(Instant::now());
            if late {
                log.line("проверка видео не закончена вовремя, возвращаю обычные настройки");
            }
            if vtest::state().current().0 != version {
                log.line("проверка видео: открываю перехват заново, служба не останавливается");
                ended.store(true, Ordering::SeqCst);
                shut_current();
                if matches!(rx.recv_timeout(guard::GRACE), Err(std::sync::mpsc::RecvTimeoutError::Timeout)) {
                    log.line("сторож: прежний поток перехвата не завершился, оставляю его");
                }
                guard::take_fault();
                return End::Retest;
            }
        }
        let gap = last.elapsed();
        last = Instant::now();
        let Some(why) = watch.poll(&pulse, gap, guard::take_fault()) else { continue };
        if sys::stopping() {
            continue;
        }
        log.line(&format!("сторож: {} — отпускаю перехват, интернет дальше идёт без обхода", why.text()));
        ended.store(true, Ordering::SeqCst);
        shut_current();
        if matches!(rx.recv_timeout(guard::GRACE), Err(std::sync::mpsc::RecvTimeoutError::Timeout)) {
            log.line("сторож: зависший поток не завершился, оставляю его и открываю перехват заново");
        }
        guard::take_fault();
        return if sys::stopping() { End::Done(Ok(())) } else { End::Again };
    }
}

#[allow(clippy::too_many_arguments)]
fn session(args: &Args, lib: &windivert::Lib, cfg: Config, quic: Option<QuicCfg>, lists: Lists, log: &Arc<Log>, follow: Option<&str>, test: Option<(u64, vtest::Run)>, ended: Arc<AtomicBool>, pulse: Arc<Pulse>) -> Result<(), String> {
    let generation = GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    let track_apps = !lists.apps.is_empty() || args.verbose || args.live.is_some();
    let main_filter = filter_for(args.quic.is_some(), &args.own, &args.game_tcp, &args.game_udp);
    {
        let _lock = sys::GlobalLock::take(WINWS_MUTEX);
        drop(lib.open(&main_filter, windivert::LAYER_NETWORK, args.priority, windivert::FLAG_SNIFF | windivert::FLAG_RECV_ONLY)?);
    }
    let procmap = Arc::new(Mutex::new(None::<ProcMap>));
    let sockets = if track_apps {
        match lib.open("true", windivert::LAYER_SOCKET, 0, windivert::FLAG_SNIFF | windivert::FLAG_RECV_ONLY) {
            Ok(s) => {
                *procmap.lock().unwrap() = Some(ProcMap::system());
                Some(Arc::new(s))
            }
            Err(e) => {
                log.line(&format!("программы не определяются: {e}"));
                None
            }
        }
    } else {
        None
    };
    let inbound = match lib.open(&inbound_filter(args.quic.is_some(), udp_auto(args).then_some(&args.game_udp)), windivert::LAYER_NETWORK, args.priority, windivert::FLAG_SNIFF | windivert::FLAG_RECV_ONLY) {
        Ok(i) => Some(Arc::new(i)),
        Err(e) => {
            log.line(&format!("итоги соединений не отслеживаются: {e}"));
            None
        }
    };
    if let Ok(mut v) = CURRENT.lock() {
        v.clear();
    }
    register(generation, sockets.iter().map(|s| s.shutter()).chain(inbound.iter().map(|i| i.shutter())));
    if sys::stopping() {
        shut_current();
    }
    let watcher = follow.map(|name| {
        let (ended, log, name) = (ended.clone(), log.clone(), name.to_string());
        std::thread::spawn(move || {
            while !ended.load(Ordering::SeqCst) && !sys::stopping() {
                std::thread::sleep(Duration::from_millis(500));
                if !svc::running(&name) {
                    log.line(&format!("служба {name} остановлена, отпускаю перехват"));
                    shut_current();
                    break;
                }
            }
        })
    });
    let socket_thread = sockets.clone().map(|s| {
        let procmap = procmap.clone();
        std::thread::spawn(move || {
            while let Some(a) = s.recv_event() {
                if let Some(ev) = procs::decode_socket(&a) {
                    if let Ok(mut m) = procmap.lock() {
                        if let Some(m) = m.as_mut() {
                            m.on_event(&ev);
                        }
                    }
                }
            }
        })
    });
    let gateway = if args.forward {
        match crate::gateway::start(args, lib, cfg.clone(), quic.clone(), &ended, log) {
            Ok(g) => {
                register(generation, g.shutters());
                if sys::stopping() {
                    shut_current();
                }
                Some(Arc::new(g))
            }
            Err(e) => {
                log.line(&format!("шлюз не включился: {e}"));
                None
            }
        }
    } else {
        None
    };
    let relay = (args.forward && args.forward_warp).then(|| crate::relay::start(lib, args.priority, &ended, log));
    let hotspot = args.hotspot.then(|| crate::hotspot::start(args, lib, cfg.clone(), quic.clone(), &ended, log));
    let mut sides: Vec<Arc<dyn Side>> = Vec::new();
    if let Some(g) = &gateway {
        sides.push(g.clone());
    }
    if let Some(s) = &hotspot {
        sides.push(s.clone());
    }
    let mode = Mode::parse(&args.experiment).unwrap_or(Mode::Fixed(crate::desync::GENERAL));
    let mut eng = Engine::new(cfg, lists, Box::new(sys::random)).with_clock(sys::clock).with_mode(mode);
    eng.dns_alt = args.dns;
    if let Some(q) = quic {
        eng = eng.with_quic(q);
    }
    let servers = vtest::servers();
    let tries = Arc::new(crate::vtries::Tries::default());
    if let Some((_, run)) = &test {
        eng.tries = Some(tries.clone());
        eng.servers = Some(servers.clone());
        eng.no_video_quic = run.mode != vtest::Mode::Now;
    }
    let qwatch = (test.is_none() && args.quic.is_some() && args.memory.is_some()).then(crate::qwatch::shared);
    eng.qwatch = qwatch.clone();
    let memory_out = args.memory.clone().filter(|_| test.is_none());
    eng.autolist = args.autolist.is_some() && test.is_none();
    eng.verbose = args.verbose;
    eng.track = args.live.is_some();
    let warp = args.warp.map(|port| crate::warp::Shared::new(port, args.warp_force.clone()));
    if let Some(w) = &warp {
        eng = eng.with_warp(w.clone());
    }
    let ws = args.video.as_deref().and_then(crate::ws::Shared::new);
    let video_file = args.memory.as_deref().filter(|_| ws.is_some()).map(|p| p.with_file_name(crate::ws::FILE));
    if let Some(w) = &ws {
        eng = eng.with_ws(w.clone());
        let n = video_file.as_deref().map(|p| w.load(&std::fs::read_to_string(p).unwrap_or_default())).unwrap_or_default();
        if n > 0 {
            log.line(&format!("видео YouTube: адресов серверов с прошлых запусков {n}"));
        }
        if let Some(l) = w.auto_line() {
            log.line(&l);
        }
    }
    if let Some(p) = args.memory.as_deref().filter(|_| test.is_some()) {
        let text = std::fs::read_to_string(p.with_file_name(crate::ws::FILE)).unwrap_or_default();
        text.lines().filter_map(|l| l.split('\t').next()?.parse().ok()).for_each(|ip| servers.add(ip));
    }
    if let Some(p) = args.memory.as_deref() {
        let n = eng.load_memory(&std::fs::read_to_string(p).unwrap_or_default());
        if n > 0 {
            log.line(&format!("самоподстройка: память по {n} сайтам загружена"));
        }
    }
    if sockets.is_some() {
        let (tcp_map, udp_map) = (procmap.clone(), procmap.clone());
        eng = eng.with_apps(Box::new(move |c, now| tcp_map.lock().ok()?.as_mut()?.owner(c, now)));
        eng = eng.with_udp_apps(Box::new(move |port, now| udp_map.lock().ok()?.as_mut()?.udp_owner(port, now)));
    }
    let mut on_warp = false;
    if let Some(net) = crate::tunnel::network() {
        watch_network(&net, &mut on_warp, log);
        for s in &sides {
            s.set_network(net.clone());
        }
        if let Some(w) = &qwatch {
            w.set_network(&net);
        }
        eng.set_network(net);
    }
    let engine: Arc<Mutex<Engine<Address>>> = Arc::new(Mutex::new(eng));
    if let Some(w) = &warp {
        if let Err(e) = crate::warp::start(*lib, args.priority.saturating_add(10), w.clone(), engine.clone(), ended.clone(), log.clone()) {
            log.line(&e);
        }
    }
    let ws_thread = ws.clone().map(|w| crate::ws::start(*lib, args.priority, w, ended.clone(), log.clone()));
    let qwatch_thread = qwatch.clone().map(|w| crate::qwatch::start(*lib, args.priority, w, ended.clone(), log.clone()));
    let _dns = args.dns.then(|| {
        let e = engine.clone();
        let wanted: Arc<dyn Fn(&str) -> bool + Send + Sync> = Arc::new(move |h: &str| e.lock().is_ok_and(|e| e.wants_dns(h)));
        let e = engine.clone();
        let avoid: Arc<dyn Fn(&str) -> Vec<IpAddr> + Send + Sync> = Arc::new(move |h: &str| e.lock().map(|e| e.avoid(h, Instant::now())).unwrap_or_default());
        let e = engine.clone();
        let told: crate::dns::Told = Arc::new(move |h: &str, what: &'static str| {
            if let Ok(mut e) = e.lock() {
                e.trace_dns(h, what);
            }
        });
        let seen: Option<crate::dns::Seen> = (ws.is_some() || test.is_some() || qwatch.is_some()).then(|| {
            let (e, w, watch) = (engine.clone(), ws.clone(), qwatch.clone());
            let found = test.is_some().then(|| servers.clone());
            let seen: crate::dns::Seen = Arc::new(move |h: &str, ips: &[IpAddr]| {
                if let Some(q) = &watch {
                    ips.iter().for_each(|ip| q.learn(h, *ip, q.now()));
                }
                if !crate::ws::is_server(h) {
                    return;
                }
                if let Some(s) = &found {
                    ips.iter().for_each(|ip| s.add(*ip));
                }
                let Some(w) = &w else { return };
                if !ips.is_empty() && e.lock().is_ok_and(|e| e.wants_dns(h)) {
                    let now = Instant::now();
                    ips.iter().for_each(|ip| w.learn(ip, now));
                    w.wait_armed(ips, crate::ws::ARM_WAIT);
                }
            });
            seen
        });
        crate::dns::start(*lib, args.priority.saturating_add(5), wanted, avoid, told, seen, ended.clone(), log.clone()).map_err(|e| log.line(&e)).ok()
    });
    let _bg = crate::bgcheck::spawn(engine.clone(), ended.clone());
    let inbound_thread = inbound.clone().map(|i| {
        let (engine, hotspot, qwatch) = (engine.clone(), hotspot.clone(), qwatch.clone());
        std::thread::spawn(move || {
            let mut buf = vec![0u8; windivert::MAX_PACKET];
            while let Some((len, addr)) = i.recv(&mut buf) {
                if let Some(w) = &qwatch {
                    w.heard(addr.timestamp);
                }
                if let Ok(mut e) = engine.lock() {
                    e.observe(&buf[..len], Instant::now());
                }
                if let Some(s) = &hotspot {
                    s.observe(&buf[..len]);
                }
            }
        })
    });
    if let Some(w) = &ws {
        w.wait_all(Duration::from_secs(1));
    }
    let counter = test.as_ref().and_then(|_| match lib.open(vtest::FILTER, windivert::LAYER_NETWORK, args.priority, windivert::FLAG_SNIFF | windivert::FLAG_RECV_ONLY) {
        Ok(c) => {
            let c = Arc::new(c);
            register(generation, [c.shutter()]);
            let counter = Arc::new(vtest::Counter::new(Instant::now()));
            let thread = vtest::count(c, tries.clone(), counter.clone(), ws.clone());
            Some((counter, thread))
        }
        Err(e) => {
            log.line(&format!("проверка видео: данные не считаются: {e}"));
            None
        }
    });
    if test.as_ref().is_some_and(|(_, r)| r.mode != vtest::Mode::Now) {
        vtest::block_quic(*lib, args.priority.saturating_sub(10), servers.clone(), ended.clone(), log.clone());
    }
    let h = {
        let _lock = sys::GlobalLock::take(WINWS_MUTEX);
        match lib.open(&main_filter, windivert::LAYER_NETWORK, args.priority, 0) {
            Ok(h) => Arc::new(h),
            Err(e) => {
                ended.store(true, Ordering::SeqCst);
                shut_own(generation);
                return Err(e);
            }
        }
    };
    register(generation, [h.shutter()]);
    if sys::stopping() || ended.load(Ordering::SeqCst) {
        shut_current();
    }
    log.line(&format!("перехват включён, приоритет {}", args.priority));
    let starts = test.as_ref().map(|(v, _)| vtest::state().started(*v)).unwrap_or_default();
    if !ended.load(Ordering::SeqCst) {
        crate::ws::close_left(log);
        if test.is_some() {
            let n = vtest::close_tcp(&servers);
            log.line(&format!("проверка видео: закрыто прежних TCP-соединений с видеосерверами {n}"));
        }
    }
    let meter = Arc::new(Mutex::new(crate::meter::Meter::default()));
    let clock = crate::meter::Clock::new();
    let ticker = {
        let meter = meter.clone();
        let (sides, has_gateway, spot) = (sides.clone(), gateway.is_some(), hotspot.clone());
        let relay = relay.as_ref().map(|(r, _)| r.clone());
        let warp_live = warp.clone();
        let (ws, qwatch) = (ws.clone(), qwatch.clone());
        let video_file = video_file.clone();
        let (h, engine, log, procmap, ended, live, memory, live_every, autolist) = (
            h.clone(),
            engine.clone(),
            log.clone(),
            procmap.clone(),
            ended.clone(),
            args.live.clone(),
            memory_out.clone(),
            Duration::from_millis(args.live_ms),
            args.autolist.clone(),
        );
        let dns_on = args.dns;
        let pulse = pulse.clone();
        let (test, servers, tries, counter) = (test.clone(), servers.clone(), tries.clone(), counter.as_ref().map(|c| c.0.clone()));
        let test_dir = args.log.as_ref().and_then(|p| p.parent()).map(Path::to_path_buf).filter(|_| guard::LOCAL);
        let mut probed = Instant::now();
        std::thread::spawn(move || {
            let mut act = crate::activity::Activity::new(Instant::now());
            let mut last = Instant::now();
            let mut saved = Instant::now();
            let mut written = Instant::now() - Duration::from_secs(10);
            let mut cleaned = Instant::now();
            let mut flushed = Instant::now() - Duration::from_secs(60);
            let mut stored = String::new();
            let mut video_stored = String::new();
            let mut video_saved = Instant::now();
            let problem_dir = live.as_deref().and_then(Path::parent).map(Path::to_path_buf);
            let mut asked = Instant::now();
            let mut traced = Instant::now();
            let mut looked = Instant::now();
            let mut network = None;
            let mut tested = Instant::now();
            while !ended.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(100));
                pulse.beat();
                if test_dir.is_some() && probed.elapsed() >= Duration::from_secs(1) {
                    probed = Instant::now();
                    match test_dir.as_deref().and_then(guard::take_order) {
                        Some(guard::Order::Stuck) => {
                            log.line("проверка сторожа: главный цикл зависнет на следующем пакете");
                            guard::order_stuck();
                        }
                        Some(guard::Order::Ticker) => {
                            log.line("проверка сторожа: служебный поток зависает");
                            loop {
                                std::thread::sleep(Duration::from_secs(1));
                            }
                        }
                        Some(guard::Order::Panic) => {
                            log.line("проверка сторожа: сбой в служебном потоке");
                            panic!("проверка сторожа");
                        }
                        None => {}
                    }
                }
                if looked.elapsed() >= Duration::from_secs(2) {
                    looked = Instant::now();
                    if has_gateway {
                        crate::hotspot::look();
                    }
                    let net = crate::tunnel::network();
                    if let Some(n) = net.clone().filter(|_| net != network) {
                        watch_network(&n, &mut on_warp, &log);
                        for s in &sides {
                            s.set_network(n.clone());
                        }
                        if let Some(w) = &qwatch {
                            w.set_network(&n);
                        }
                        if let Ok(mut e) = engine.lock() {
                            e.set_network(n);
                        }
                        network = net;
                    }
                }
                let (out, rejects, notes, added, flush) = engine
                    .lock()
                    .map(|mut e| (e.expire(Instant::now()), e.take_rejects(), std::mem::take(&mut e.notes), e.take_auto_new(), e.take_flush()))
                    .unwrap_or_default();
                if flush && dns_on && flushed.elapsed() >= Duration::from_secs(30) {
                    flushed = Instant::now();
                    crate::dns::flush_cache();
                }
                if let Some(p) = autolist.as_deref().filter(|_| !added.is_empty()) {
                    append_lines(p, &added);
                    log.line(&format!("в автосписок добавлены: {}", added.join(", ")));
                }
                deliver(&h, &log, out);
                for (rst, a) in rejects {
                    if !h.send_built(&rst, &crate::warp::inbound(&a)) {
                        log.line("не удалось сбросить соединение с видеосервером");
                    }
                }
                for n in notes {
                    log.line(&n);
                }
                for s in &sides {
                    s.tick(&log);
                }
                if let Some(w) = &qwatch {
                    w.tick(w.now());
                    w.take_notes().iter().for_each(|n| log.line(n));
                }
                if let Some(p) = live.as_deref().filter(|_| written.elapsed() >= live_every) {
                    written = Instant::now();
                    let extra: Vec<_> = sides.iter().map(|s| s.recent()).collect();
                    let side = sides.iter().map(|s| s.totals()).fold((0, 0, 0), |a, b| (a.0 + b.0, a.1 + b.1, a.2 + b.2));
                    let mut redeemed: Vec<Instant> = sides.iter().flat_map(|s| s.take_redeemed()).collect();
                    let now = Instant::now();
                    let load = (sys::cpu_time(), sys::memory());
                    let snap = engine.lock().ok().map(|mut e| {
                        redeemed.extend(e.take_redeemed());
                        let s = &e.stats;
                        let totals = (s.handled + side.0, s.answered + side.1, s.reset + s.silent + s.frozen + side.2);
                        (totals, e.stats.clone(), e.flows(), e.recent.clone(), e.mode().name())
                    });
                    if let Some((totals, stats, flows, recent, mode)) = snap {
                        act.update(totals, now);
                        for at in redeemed.drain(..) {
                            act.redeem(at);
                        }
                        act.load(load.0, load.1, now);
                        let json = live_json(&stats, flows, &crate::gateway::merge(&recent, extra), true, mode, has_gateway);
                        let warp_json = warp_live.as_ref().map(|w| w.json(now)).unwrap_or_default();
                        write_live(p, &crate::activity::with_extra(&json, &(act.json() + &warp_json + &spot.as_ref().map(|s| s.json()).unwrap_or_default() + &relay.as_ref().map(|r| r.json()).unwrap_or_default() + &qwatch.as_ref().map(|w| w.json()).unwrap_or_default())));
                    }
                }
                let mut keep = false;
                if let Some(dir) = problem_dir.as_deref() {
                    if asked.elapsed() >= Duration::from_millis(500) {
                        asked = Instant::now();
                        if let Some(order) = crate::problem::take(dir) {
                            keep = obey(order, dir, &engine, &log, dns_on);
                            traced = Instant::now() - Duration::from_secs(1);
                        }
                    }
                    if tested.elapsed() >= Duration::from_secs(1) {
                        tested = Instant::now();
                        let file = dir.join(vtest::RESULT_FILE);
                        if let (Some((_, run)), Some(c)) = (&test, &counter) {
                            let techs = engine.lock().map(|e| vtest::techs(e.recent.iter())).unwrap_or_default();
                            let (now, list) = (Instant::now(), servers.list());
                            let nets = tries.view(&list, &c.by_server(), now);
                            write_live(&file, &vtest::json(run, starts, c.secs(now), &c.view(&list), &techs, servers.set(), &nets));
                        } else if test.is_none() {
                            if let Some(token) = vtest::take_off() {
                                write_live(&file, &vtest::off_json(&token, true));
                            }
                        }
                    }
                    if traced.elapsed() >= Duration::from_secs(1) {
                        traced = Instant::now();
                        let view = engine.lock().ok().and_then(|mut e| e.trace_view(Instant::now()));
                        if let Some(v) = view {
                            write_live(&dir.join(crate::problem::RESULT_FILE), &crate::problem::view_json(&v));
                            if v.done {
                                log.line("запись проблемы закончена");
                            }
                        }
                    }
                }
                if let Some(p) = memory.as_deref().filter(|_| keep || saved.elapsed() >= Duration::from_secs(30)) {
                    saved = Instant::now();
                    let text = engine.lock().map(|e| e.memory_text()).unwrap_or_default();
                    if !text.is_empty() && text != stored {
                        write_live(p, &text);
                        stored = text;
                    }
                }
                if video_saved.elapsed() >= Duration::from_secs(30) {
                    video_saved = Instant::now();
                    if let (Some(w), Some(p)) = (&ws, video_file.as_deref()) {
                        let text = w.text();
                        if !text.is_empty() && text != video_stored {
                            write_live(p, &text);
                            video_stored = text;
                        }
                    }
                }
                if cleaned.elapsed() >= Duration::from_secs(60) {
                    cleaned = Instant::now();
                    let alive: std::collections::HashSet<u32> = procs::process_names().into_keys().collect();
                    if let Ok(mut m) = procmap.lock() {
                        if let Some(m) = m.as_mut() {
                            m.forget_dead(&alive);
                        }
                    }
                }
                if last.elapsed() >= Duration::from_secs(30) {
                    last = Instant::now();
                    let line = engine.lock().ok().map(|e| format!("{}, ждут итога {}", stats_line(&e.stats, e.flows()), e.pending()));
                    if let Some(l) = line {
                        log.line(&l);
                    }
                    for l in meter.lock().map(|mut m| m.take_lines()).unwrap_or_default() {
                        log.line(&l);
                    }
                    for l in ws.as_ref().map(|w| w.take_lines()).unwrap_or_default() {
                        log.line(&l);
                    }
                    if let Some(l) = qwatch.as_ref().and_then(|w| w.take_line()) {
                        log.line(&l);
                    }
                    for s in &sides {
                        log.line(&s.stats_line());
                    }
                }
            }
        })
    };
    let mut buf = vec![0u8; windivert::MAX_PACKET];
    let mut asked = Instant::now();
    while let Some((len, addr)) = h.recv(&mut buf) {
        let got = Instant::now();
        let wait = clock.since_us(addr.timestamp);
        pulse.enter();
        if guard::LOCAL && guard::take_stuck() {
            log.line("проверка сторожа: главный цикл завис");
            loop {
                std::thread::sleep(Duration::from_secs(1));
            }
        }
        let raw = &buf[..len];
        let mut locked = got;
        let act = engine
            .lock()
            .map(|mut e| {
                locked = Instant::now();
                e.handle(raw, addr, locked)
            })
            .unwrap_or(Action::Pass);
        let decided = Instant::now();
        let kind = match &act {
            Action::Pass if crate::meter::is_udp(raw) => Some(crate::meter::Kind::Udp),
            Action::Pass => Some(crate::meter::Kind::Tcp),
            Action::Send(_) => Some(crate::meter::Kind::Handled),
            _ => None,
        };
        match act {
            Action::Pass => {
                if !h.send(raw, &addr) {
                    log.line("не удалось вернуть пакет");
                }
            }
            Action::Hold | Action::Drop => {}
            Action::Send(out) => deliver(&h, log, out),
            Action::Reject(rst, a) => {
                if !h.send_built(&rst, &crate::warp::inbound(&a)) {
                    log.line("не удалось сбросить соединение для WARP");
                }
            }
        }
        let total = clock.since_us(addr.timestamp);
        if let Ok(mut m) = meter.lock() {
            if let (Some(k), Some(us)) = (kind, total) {
                m.add(k, us);
            }
            if let Some(w) = wait {
                let us = |d: Duration| d.as_micros() as u64;
                m.stages(w, us(got.duration_since(asked)), us(locked.duration_since(got)), us(decided.duration_since(locked)), us(decided.elapsed()));
            }
        }
        pulse.leave();
        asked = Instant::now();
    }
    ended.store(true, Ordering::SeqCst);
    shut_own(generation);
    if let Some(t) = ws_thread {
        let _ = t.join();
    }
    let latest = is_latest(generation);
    if let (Some(w), Some(p)) = (&ws, video_file.as_deref().filter(|_| latest)) {
        let text = w.text();
        if !text.is_empty() {
            write_live(p, &text);
        }
        for l in w.take_lines() {
            log.line(&l);
        }
    }
    let _ = ticker.join();
    if let Some(t) = qwatch_thread {
        let _ = t.join();
    }
    if let Some(w) = &qwatch {
        w.tick(w.now());
        for l in w.take_notes().into_iter().chain(w.take_line()) {
            log.line(&l);
        }
    }
    if let (Some((c, t)), Some((_, run))) = (counter, &test) {
        let _ = t.join();
        let (now, list) = (Instant::now(), servers.list());
        log.line(&vtest::line(run, c.secs(now), &c.view(&list)));
        log.line(&vtest::nets_line(run, &tries.view(&list, &c.by_server(), now)));
    }
    if let Some(t) = socket_thread {
        let _ = t.join();
    }
    if let Some(t) = watcher {
        let _ = t.join();
    }
    if let Some(t) = inbound_thread {
        let _ = t.join();
    }
    let rest = engine.lock().map(|mut e| e.drain()).unwrap_or_default();
    deliver(&h, log, rest);
    if let Some((_, t)) = relay {
        let _ = t.join();
    }
    for s in &sides {
        s.finish(log);
    }
    let extra: Vec<_> = sides.iter().map(|s| s.recent()).collect();
    let notes = engine.lock().map(|mut e| std::mem::take(&mut e.notes)).unwrap_or_default();
    for n in notes {
        log.line(&n);
    }
    if let Some(m) = procmap.lock().ok().as_ref().and_then(|m| m.as_ref()) {
        log.line(&format!("событий соединения от System (pid 4) пропущено: {}, соединений в карте: {}", m.system_events, m.tracked()));
    }
    if let Ok(mut e) = engine.lock() {
        let _ = e.expire(Instant::now());
        for n in std::mem::take(&mut e.notes) {
            log.line(&n);
        }
        log.line(&format!("{}, ждут итога {}", stats_line(&e.stats, e.flows()), e.pending()));
        for l in meter.lock().map(|mut m| m.take_lines()).unwrap_or_default() {
            log.line(&l);
        }
        if let Some(p) = args.live.as_deref().filter(|_| latest) {
            let json = live_json(&e.stats, e.flows(), &crate::gateway::merge(&e.recent, extra), false, e.mode().name(), gateway.is_some());
            write_live(p, &crate::activity::with_extra(&json, &qwatch.as_ref().map(|w| w.json()).unwrap_or_default()));
        }
        if let Some(p) = memory_out.as_deref().filter(|_| latest) {
            let text = e.memory_text();
            if !text.is_empty() {
                write_live(p, &text);
            }
        }
    }
    if let Ok(mut v) = CURRENT.lock() {
        v.retain(|(g, _)| *g != generation);
    }
    log.line(if latest { "перехват выключен" } else { "брошенный сторожем перехват закончился, новый не трогаю" });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn parses_arguments() {
        let a = parse_args(s(&["--bin", "C:\\hz\\bin", "--lists=C:\\hz\\exp-list", "--dry-run"])).unwrap();
        assert_eq!(
            a,
            Args { bin: "C:\\hz\\bin".into(), lists: "C:\\hz\\exp-list".into(), priority: -100, log: None, dry_run: true, app_all: vec![], app_skip: vec![], verbose: false, follow: None, service: false, live: None, live_ms: 2000, quic: None, autolist: None, own: Own::default(), game_tcp: Ports::default(), game_udp: Ports::default(), experiment: "general".into(), memory: None, forward_watch: false, forward: false, forward_warp: false, hotspot: false, warp: None, warp_force: vec![], dns: false, video: None }
        );
        assert_eq!(parse_args(s(&["--bin", "b", "--lists", "l", "--video", "WS2"])).unwrap().video.as_deref(), Some("ws2"));
        assert!(parse_args(s(&["--bin", "b", "--lists", "l", "--video", "general"])).is_err());
        assert_eq!(parse_args(s(&["--bin", "b", "--lists", "l", "--video", "Auto"])).unwrap().video.as_deref(), Some("auto"));
        let b = parse_args(s(&["--bin", "b", "--lists", "l", "--app-all", "discord,chrome.exe", "--app-skip=steam", "--app-all", "curl", "--verbose"])).unwrap();
        assert_eq!((b.app_all, b.app_skip, b.verbose), (vec!["discord,chrome.exe".to_string(), "curl".to_string()], vec!["steam".to_string()], true));
        let c = parse_args(s(&["--bin", "b", "--lists", "l", "--service", "--follow", "zapret", "--live", "x.json"])).unwrap();
        assert_eq!((c.service, c.follow.as_deref(), c.live, c.live_ms), (true, Some("zapret"), Some(PathBuf::from("x.json")), 2000));
        assert_eq!(parse_args(s(&["--bin", "b", "--lists", "l", "--live-ms", "300"])).unwrap().live_ms, 300);
        assert_eq!(parse_args(s(&["--bin", "b", "--lists", "l", "--live-ms", "5"])).unwrap().live_ms, 100);
        assert!(parse_args(s(&["--bin", "b", "--lists", "l", "--experiment", "nope"])).unwrap_err().contains("ttl"));
        let p = parse_args(s(&["--bin", "b", "--lists", "l", "--own", "http,voice", "--game-tcp", "1024-65535", "--game-udp", "12"])).unwrap();
        assert!(p.own.http && p.own.voice && p.game_tcp.contains(5000) && p.game_udp.contains(12));
        assert!(parse_args(s(&["--bin", "b", "--lists", "l", "--own", "x"])).is_err());
        let e = parse_args(s(&["--bin", "b", "--lists", "l", "--experiment", "Adaptive", "--memory", "m.tsv"])).unwrap();
        assert_eq!((e.experiment.as_str(), e.memory), ("adaptive", Some(PathBuf::from("m.tsv"))));
        assert!(parse_args(s(&["--bin", "b", "--lists", "l", "--experiment", "magic"])).is_err());
        assert_eq!(parse_args(s(&["--bin", "b", "--lists", "l", "--priority", "5", "--log", "x.log"])).unwrap().priority, 5);
        assert!(parse_args(s(&["--bin", "b"])).is_err());
        assert!(parse_args(s(&["--bin", "b", "--lists", "l", "--priority", "99999"])).is_err());
        assert!(parse_args(s(&["--bin", "b", "--lists", "l", "--what"])).is_err());
        assert!(parse_args(s(&["--bin"])).is_err());
    }

    #[test]
    fn config_file_is_one_argument_per_line() {
        let text = "\u{feff}--bin\r\nC:\\Мой запрет\\bin\r\n--lists\r\nC:\\Мой запрет\\exp-list\r\n\r\n--experiment\r\nadaptive:sni-max\r\n--dns\r\n--stamp\r\n1764170000123\r\n";
        let a = parse_args(config_tokens(text)).unwrap();
        assert_eq!((a.bin.clone(), a.experiment.as_str(), a.dns), (PathBuf::from("C:\\Мой запрет\\bin"), "adaptive:sni-max", true));
        assert_eq!(stamp_of(text).as_deref(), Some("1764170000123"));
        assert_eq!(a, parse_args(config_tokens(&text.replace("1764170000123", "5"))).unwrap());
        let cmd: Vec<String> = ["--service", "--config", "C:\\data\\rayoflight-config.txt"].iter().map(|x| x.to_string()).collect();
        assert_eq!(config_path(&cmd), Some(PathBuf::from("C:\\data\\rayoflight-config.txt")));
        assert_eq!(config_path(&["--config=x.txt".to_string()]), Some(PathBuf::from("x.txt")));
        assert_eq!(config_path(&["--bin".to_string()]), None);
    }

    #[test]
    fn service_config_cannot_choose_bin_or_write_outside_its_folder() {
        let dir = PathBuf::from(r"C:\Users\u\AppData\Local\HolyZapret");
        let cfg = dir.join("rayoflight-config.txt");
        let ok = |log: &str| parse_args(s(&["--bin", r"C:\evil", "--lists", r"C:\hz\exp-list", "--log", log, "--memory", &dir.join("m.tsv").display().to_string()])).unwrap();
        let a = pin_config(ok(&dir.join("rayoflight.log").display().to_string()), &cfg, PathBuf::from(r"C:\hz\bin")).unwrap();
        assert_eq!(a.bin, PathBuf::from(r"C:\hz\bin"), "папку bin задаёт только команда службы");
        let upper = dir.to_string_lossy().to_uppercase();
        assert!(pin_config(ok(&format!("{upper}\\rayoflight.log")), &cfg, PathBuf::from("b")).is_ok(), "регистр букв не важен");
        assert!(pin_config(ok(r"C:\Windows\System32\drivers\etc\hosts"), &cfg, PathBuf::from("b")).is_err());
        assert!(pin_config(ok(&dir.join("sub").join("x.log").display().to_string()), &cfg, PathBuf::from("b")).is_err());
        assert_eq!(cli_bin(&s(&["--service", "--bin", r"C:\hz\bin", "--config", "x"])), Some(PathBuf::from(r"C:\hz\bin")));
        assert_eq!(cli_bin(&s(&["--service", "--config", "x"])), None);
    }

    #[test]
    fn changed_config_is_noticed_and_broken_one_is_ignored() {
        let dir = std::env::temp_dir().join(format!("hz-config-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("c.txt");
        let first = "--bin\nb\n--lists\nl\n--stamp\n1\n".to_string();
        std::fs::write(&path, &first).unwrap();
        let log = Log::open(None);
        let cfg = (path.clone(), first.clone());
        let mut bad = None;
        assert!(changed_config(Some(&cfg), &mut bad, &log).is_none());
        std::fs::write(&path, "--bin\nb\n--нет-такого\n").unwrap();
        assert!(changed_config(Some(&cfg), &mut bad, &log).is_none());
        assert!(bad.is_some());
        std::fs::write(&path, first.replace("\n1\n", "\n2\n") + "--dns\n").unwrap();
        let (a, t) = changed_config(Some(&cfg), &mut bad, &log).unwrap();
        assert!(a.dns);
        assert_eq!(stamp_of(&t).as_deref(), Some("2"));
        assert!(changed_config(None, &mut bad, &log).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn live_json_is_valid_shape() {
        let mut q = std::collections::VecDeque::new();
        q.push_back(crate::flows::Decision {
            id: 1,
            technique: Some("general"),
            outcome: Some(crate::flows::Outcome::Reset),
            time: "12:00:00".into(),
            host: Some("a\"b.com".into()),
            app: None,
            pid: Some(5),
            handled: true,
            why: "сайт в списке", parts: 2 });
        let mut s = Stats { handled: 3, reset: 1, ..Default::default() };
        s.by_tech.insert("general", crate::flows::TechStats { used: 3, answered: 2, reset: 1, silent: 0, frozen: 0 });
        let j = live_json(&s, 2, &q, true, "adaptive", false);
        assert!(j.starts_with("{\"running\":true,"));
        assert!(j.contains("\"mode\":\"adaptive\"") && j.contains("\"handled\":3,") && j.contains("\"flows\":2,") && j.contains("\"reset\":1,"));
        assert!(j.contains("\"techniques\":[{\"name\":\"general\",\"used\":3,\"answered\":2,\"reset\":1,\"silent\":0,\"frozen\":0}]"));
        assert!(j.contains("{\"time\":\"12:00:00\",\"host\":\"a\\\"b.com\",\"app\":null,\"pid\":5,\"handled\":true,\"why\":\"сайт в списке\",\"technique\":\"general\",\"outcome\":\"reset\",\"parts\":2}"));
        assert_eq!(j.matches('{').count(), j.matches('}').count());
    }

    #[test]
    fn filter_is_outbound_https_only() {
        let f = filter(false);
        assert!(f.starts_with("outbound and !impostor and !loopback and tcp and tcp.DstPort == 443"));
        let all = Own::parse("http,google,cf,myip-tcp,myip-quic,game-tcp,game-udp,voice").unwrap();
        let wide = filter_for(true, &all, &Ports::parse("1024-65535").unwrap(), &Ports::parse("1024-65535").unwrap());
        assert!(wide.contains("tcp.DstPort == 80 or tcp.DstPort == 2053") && wide.contains("udp.Payload32[1] == 0x2112A442") && wide.contains("(udp.DstPort >= 1024 and udp.DstPort <= 65535)"));
        assert_eq!(wide.matches('(').count(), wide.matches(')').count());
        assert_eq!(wide.matches("8443").count(), 1);
        let q = filter(true);
        assert!(q.contains(" or (udp and udp.DstPort == 443 and udp.PayloadLength >= 1200"));
        assert_eq!(q.matches('(').count(), q.matches(')').count());
        let i = inbound_filter(true, None);
        assert!(i.contains("udp.SrcPort == 443") && !inbound_filter(false, None).contains("udp"));
        assert_eq!(i.matches('(').count(), i.matches(')').count());
        let g = inbound_filter(true, Some(&Ports::parse("1024-65535").unwrap()));
        assert!(g.contains("(udp.SrcPort >= 1024 and udp.SrcPort <= 65535)") && g.contains("(ip.SrcAddr < 192.168.0.0 or ip.SrcAddr > 192.168.255.255)"));
        assert!(!g.contains("DstAddr"));
        assert_eq!(g.matches('(').count(), g.matches(')').count());
        assert!(f.contains("(ip.DstAddr < 192.168.0.0 or ip.DstAddr > 192.168.255.255)"));
        assert!(f.contains("(ipv6 and ipv6.DstAddr > ::1 and (ipv6.DstAddr < fc00:: or"));
        assert_eq!(f.matches('(').count(), f.matches(')').count());
    }

    #[test]
    fn loads_lists_from_folder() {
        let dir = std::env::temp_dir().join(format!("rayoflight-lists-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("list-general.txt"), "youtube.com\r\ndiscord.com\r\n").unwrap();
        std::fs::write(dir.join("list-general-user.txt"), "domain.example.abc\r\n").unwrap();
        std::fs::write(dir.join("list-exclude.txt"), "pass.youtube.com\r\n").unwrap();
        std::fs::write(dir.join("ipset-exclude-user.txt"), "203.0.113.113/32\r\n").unwrap();
        let l = load_lists(&dir);
        assert_eq!((l.hosts.len(), l.host_excludes.len(), l.ip_excludes.as_slice().len()), (3, 1, 1));
        assert!(l.hosts.matches("www.youtube.com") && l.host_excludes.matches("pass.youtube.com"));
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(load_lists(&dir).hosts.is_empty());
    }

    #[test]
    fn dry_run_checks_files() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let base = Args { bin: root.join("bin"), lists: root.join("exp-list"), priority: -100, log: None, dry_run: true, app_all: vec!["curl".into()], app_skip: vec![], verbose: false, follow: None, service: false, live: None, live_ms: 2000, quic: None, autolist: None, own: Own::default(), game_tcp: Ports::default(), game_udp: Ports::default(), experiment: "general".into(), memory: None, forward_watch: false, forward: false, forward_warp: false, hotspot: false, warp: None, warp_force: vec![], dns: false, video: None };
        assert_eq!(run(base), Ok(()));
        let a = Args { bin: root.join("bin"), lists: root.join("нет-такой-папки"), priority: -100, log: None, dry_run: true, app_all: vec![], app_skip: vec![], verbose: false, follow: None, service: false, live: None, live_ms: 2000, quic: None, autolist: None, own: Own::default(), game_tcp: Ports::default(), game_udp: Ports::default(), experiment: "general".into(), memory: None, forward_watch: false, forward: false, forward_warp: false, hotspot: false, warp: None, warp_force: vec![], dns: false, video: None };
        assert!(run(a).unwrap_err().contains("list-general.txt"));
        let games = Args {
            bin: root.join("bin"),
            lists: root.join("exp-list"),
            priority: -100,
            log: None,
            dry_run: true,
            app_all: vec![],
            app_skip: vec![],
            verbose: false,
            follow: None,
            service: false,
            live: None,
            live_ms: 2000,
            quic: Some("adaptive".into()),
            autolist: None,
            own: Own::parse("http,google,cf,myip-tcp,myip-quic,game-tcp,game-udp,voice").unwrap(),
            game_tcp: Ports::parse("1024-65535").unwrap(),
            game_udp: Ports::parse("1024-65535").unwrap(),
            experiment: "adaptive".into(),
            memory: None,
            forward_watch: false,
            forward: true,
            forward_warp: true,
            hotspot: true,
            warp: Some(40000),
            warp_force: vec![],
            dns: false,
            video: Some("ws2".into()),
        };
        assert!(udp_auto(&games));
        assert_eq!(run(games), Ok(()));
    }
}
