use super::paths::Paths;
use super::ray;
use rayoflight::vtest::{Mode, RESULT_FILE};
use rayoflight::vtries::Net;
use std::path::PathBuf;
use std::time::Duration;

pub const DEFAULT_VIDEO: &str = "aqz-KE-bpKQ";
pub const WATCH: u64 = 35;
const STEP: u64 = 45;
const LITTLE: u64 = 1_000_000;
const MUCH: u64 = 5_000_000;

pub fn video_id(link: &str) -> Option<String> {
    let link = link.trim();
    let rest = link.strip_prefix("https://").or_else(|| link.strip_prefix("http://")).unwrap_or(link);
    let (host, path) = rest.split_once('/')?;
    let host = host.to_ascii_lowercase();
    let (path, query) = path.split_once('?').unwrap_or((path, ""));
    let query = query.split('#').next().unwrap_or_default();
    let path = path.split('#').next().unwrap_or_default();
    let id = match host.as_str() {
        "youtu.be" => path.split('/').next()?,
        "youtube.com" | "www.youtube.com" | "m.youtube.com" => match path.split_once('/') {
            Some(("shorts" | "live" | "embed", id)) => id.split('/').next()?,
            None if path == "watch" => query.split('&').find_map(|p| p.strip_prefix("v="))?,
            _ => return None,
        },
        _ => return None,
    };
    let good = id.len() == 11 && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
    good.then(|| id.to_string())
}

pub fn video_url(id: &str, step: usize) -> String {
    format!("https://www.youtube.com/watch?v={id}&t={}s", step as u64 * STEP)
}

pub fn mode_label(m: Mode) -> &'static str {
    match m {
        Mode::Now => "Как сейчас",
        Mode::NoQuic => "Без QUIC",
        Mode::Ws => "Маленькое окно",
        Mode::Ws2 => "Окно без фейков",
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    Good,
    Slow,
    Bad,
    Unsure,
}

impl Answer {
    pub const ALL: [Answer; 4] = [Answer::Good, Answer::Slow, Answer::Bad, Answer::Unsure];

    pub fn label(self) -> &'static str {
        match self {
            Answer::Good => "Играет нормально",
            Answer::Slow => "Тормозит",
            Answer::Bad => "Не грузится",
            Answer::Unsure => "Не понял",
        }
    }

    fn rank(self) -> Option<u8> {
        match self {
            Answer::Good => Some(2),
            Answer::Slow => Some(1),
            Answer::Bad => Some(0),
            Answer::Unsure => None,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Snap {
    pub token: String,
    pub state: String,
    pub starts: u64,
    pub secs: u64,
    pub small: u64,
    pub usual: u64,
    pub v6: u64,
    pub quic: u64,
    pub old: u64,
    pub other: u64,
    pub lost: u64,
    pub conns: u64,
    pub old_conns: u64,
    pub set: u64,
    pub nets: Vec<Net>,
    pub other_silent: u64,
    pub missed: u64,
    pub packets: u64,
    pub cost_us: u64,
    pub slots: Vec<u64>,
    pub techs: Vec<(String, u64, u64, u64)>,
}

impl Snap {
    pub fn total(&self) -> u64 {
        self.small + self.usual + self.v6 + self.quic + self.old
    }

    fn sum(&self, f: fn(&Net) -> u32) -> u32 {
        self.nets.iter().map(f).sum()
    }

    pub fn failed(&self) -> u32 {
        self.sum(lost)
    }

    pub fn bare(&self) -> u32 {
        self.sum(|n| n.bare)
    }
}

fn lost(n: &Net) -> u32 {
    n.refused + n.silent
}

pub fn parse(text: &str) -> Option<Snap> {
    let v: serde_json::Value = serde_json::from_str(text).ok()?;
    let n = |k: &str| v[k].as_u64().unwrap_or(0);
    let s = |x: &serde_json::Value| x.as_str().unwrap_or_default().to_string();
    Some(Snap {
        token: v["token"].as_str()?.to_string(),
        state: s(&v["state"]),
        starts: n("starts"),
        secs: n("secs"),
        small: n("small"),
        usual: n("usual"),
        v6: n("v6"),
        quic: n("quic"),
        old: n("old"),
        other: n("other"),
        lost: n("lost"),
        conns: n("conns"),
        old_conns: n("old_conns"),
        set: n("set"),
        other_silent: n("other_silent"),
        missed: n("missed"),
        nets: v["nets"]
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|x| {
                        let c = |k: &str| x[k].as_u64().unwrap_or(0) as u32;
                        Net {
                            n: c("n") as usize,
                            v6: x["v6"].as_bool().unwrap_or(false),
                            tries: c("tries"),
                            repeats: c("repeats"),
                            answered: c("answered"),
                            refused: c("refused"),
                            silent: c("silent"),
                            waiting: c("waiting"),
                            idle: c("idle"),
                            bare: c("bare"),
                            plain: c("plain"),
                            reset: c("reset"),
                            bytes: x["bytes"].as_u64().unwrap_or(0),
                        }
                    })
                    .collect()
            })
            .unwrap_or_default(),
        packets: n("packets"),
        cost_us: n("cost_us"),
        slots: v["slots"].as_array().map(|a| a.iter().filter_map(|x| x.as_u64()).collect()).unwrap_or_default(),
        techs: v["techs"]
            .as_array()
            .map(|a| a.iter().map(|t| (s(&t["name"]), t["used"].as_u64().unwrap_or(0), t["answered"].as_u64().unwrap_or(0), t["bad"].as_u64().unwrap_or(0))).collect())
            .unwrap_or_default(),
    })
}

fn file(paths: &Paths) -> PathBuf {
    ray::live_path(paths).with_file_name(RESULT_FILE)
}

pub fn read(paths: &Paths, token: &str) -> Option<(Snap, Duration)> {
    let path = file(paths);
    let age = std::fs::metadata(&path).ok()?.modified().ok()?.elapsed().unwrap_or_default();
    let snap = parse(&std::fs::read_to_string(&path).ok()?)?;
    (snap.token == token).then_some((snap, age))
}

pub fn forget(paths: &Paths) {
    let _ = std::fs::remove_file(file(paths));
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shot {
    pub mode: Mode,
    pub answer: Answer,
    pub repeat: bool,
    pub snap: Snap,
}

impl Shot {
    pub fn doubts(&self) -> Vec<&'static str> {
        let s = &self.snap;
        let total = s.total();
        let share = |part: u64| part * 20 > total;
        let mut out = Vec::new();
        if s.starts > 1 {
            out.push("перехват перезапускался");
        }
        if s.lost > 0 || s.missed > 0 {
            out.push("посчитаны не все данные");
        }
        if total < LITTLE {
            if s.other > MUCH {
                out.push("данные могли идти с неизвестных адресов");
            } else if matches!(self.answer, Answer::Good | Answer::Slow) {
                out.push("данных от видеосерверов почти нет");
            }
            return out;
        }
        if share(s.old) {
            out.push("часть данных шла через старые соединения");
        }
        if self.mode != Mode::Now && share(s.quic) {
            out.push("часть данных шла по QUIC");
        }
        if self.mode.small_window() {
            if share(s.v6) {
                out.push("часть данных шла по IPv6");
            }
            if share(s.usual) {
                out.push("часть данных шла без маленького окна");
            }
        }
        out
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Link {
    Fine,
    OnlySmall,
    Anywhere,
    Unclear,
}

pub fn link(shots: &[Shot]) -> Link {
    if shots.iter().any(|s| !s.mode.small_window() && s.snap.failed() > 0) {
        return Link::Anywhere;
    }
    let bad: Vec<(u64, usize)> = shots.iter().filter(|s| s.mode.small_window()).flat_map(|s| s.snap.nets.iter().filter(|n| lost(n) > 0).map(|n| (s.snap.set, n.n))).collect();
    if bad.is_empty() {
        return Link::Fine;
    }
    let normal = |(set, server): &(u64, usize)| {
        shots.iter().any(|s| !s.mode.small_window() && s.snap.set == *set && s.snap.nets.iter().any(|n| n.n == *server && n.answered > 0))
    };
    if bad.iter().all(normal) { Link::OnlySmall } else { Link::Unclear }
}

pub fn warnings(shots: &[Shot]) -> Vec<&'static str> {
    let mut out = Vec::new();
    match link(shots) {
        Link::Fine => {}
        Link::OnlySmall => out.push("Часть подключений не открылась только с маленьким окном, хотя в обычных режимах те же серверы отвечали. Это может быть совпадением, проверьте ещё раз"),
        Link::Anywhere => out.push("Часть подключений к видеосерверам не открылась и в обычных режимах"),
        Link::Unclear => out.push("С маленьким окном часть подключений не открылась, но сравнить не с чем: некоторые из этих серверов в обычных режимах не отвечали или не использовались"),
    }
    if shots.iter().any(|s| s.snap.bare() > 0) {
        out.push("Часть первых запросов к видеосерверам ушла без обхода, подробности в отчёте");
    }
    out
}

pub fn candidate(shots: &[Shot]) -> Option<Mode> {
    let now = shots.iter().find(|s| s.mode == Mode::Now)?.answer.rank()?;
    let mut best: Option<(u8, Mode)> = None;
    for s in shots.iter().filter(|s| s.mode != Mode::Now && !s.repeat) {
        if let Some(r) = s.answer.rank().filter(|r| *r > now && best.is_none_or(|b| *r > b.0)) {
            best = Some((r, s.mode));
        }
    }
    best.map(|b| b.1)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Twice(Mode),
    Once(Mode),
    Gone(Mode),
    Fine,
    NoHelp,
    Unclear,
}

pub fn verdict(shots: &[Shot]) -> Verdict {
    let Some(first) = shots.iter().find(|s| s.mode == Mode::Now && !s.repeat) else { return Verdict::Unclear };
    if let Some(mode) = candidate(shots) {
        let again = |m: Mode| shots.iter().find(|s| s.repeat && s.mode == m).map(|s| s.answer);
        return match (again(Mode::Now), again(mode)) {
            (Some(a), Some(b)) => match (a.rank(), b.rank()) {
                (Some(a), Some(b)) if b > a => Verdict::Twice(mode),
                (Some(_), Some(_)) => Verdict::Gone(mode),
                _ => Verdict::Once(mode),
            },
            _ => Verdict::Once(mode),
        };
    }
    let all = Mode::ALL.iter().all(|m| shots.iter().any(|s| s.mode == *m && s.answer != Answer::Unsure));
    match first.answer {
        Answer::Good => Verdict::Fine,
        Answer::Unsure => Verdict::Unclear,
        _ if all => Verdict::NoHelp,
        _ => Verdict::Unclear,
    }
}

pub fn shaky(shots: &[Shot], v: Verdict) -> bool {
    let (Verdict::Twice(mode) | Verdict::Once(mode) | Verdict::Gone(mode)) = v else { return false };
    shots.iter().any(|s| (s.mode == Mode::Now || s.mode == mode) && !s.doubts().is_empty())
}

pub fn verdict_text(v: Verdict) -> (String, String) {
    let t = |a: String, b: &str| (a, b.to_string());
    match v {
        Verdict::Twice(m) => t(format!("Дважды лучше: «{}»", mode_label(m)), "Похоже, этот режим помогает, но скорость могла измениться и сама"),
        Verdict::Once(m) => t(format!("Один раз лучше: «{}»", mode_label(m)), "Сравнение не повторили, поэтому это может быть совпадением"),
        Verdict::Gone(m) => t("Разница не повторилась".into(), if m == Mode::NoQuic { "Во второй раз без QUIC было не лучше" } else { "Во второй раз этот режим был не лучше" }),
        Verdict::Fine => t("С текущими настройками видео играет".into(), "Если проблема бывает не всегда, повторите проверку, когда она появится"),
        Verdict::NoHelp => t("Ни один режим не помог".into(), "Отчёт покажет, получал ли браузер данные от видеосерверов"),
        Verdict::Unclear => t("Точного вывода нет".into(), "Данных или ответов не хватило, но отчёт всё равно пригодится"),
    }
}

pub fn mb(bytes: u64) -> String {
    format!("{:.1}", bytes as f64 / 1_000_000.0).replace('.', ",")
}

pub fn report_lines(shots: &[Shot], link: Option<&str>, default: bool) -> Vec<String> {
    if shots.is_empty() {
        return Vec::new();
    }
    let mut out = vec![format!(
        "Видео: {}",
        match (default, link) {
            (true, _) => "по умолчанию".to_string(),
            (false, Some(l)) => l.to_string(),
            (false, None) => "своё (ссылку решили не добавлять)".to_string(),
        }
    )];
    let v = verdict(shots);
    out.push(format!("Вывод: {}{}", verdict_text(v).0, if shaky(shots, v) { " (часть сравнения ненадёжна)" } else { "" }));
    out.extend(warnings(shots).into_iter().map(|w| format!("ВНИМАНИЕ: {w}")));
    if shots.windows(2).any(|w| w[0].snap.set != w[1].snap.set) {
        out.push("Номера серверов в разных режимах не совпадают: между ними проверка начиналась заново".into());
    }
    for s in shots {
        let d = &s.snap;
        out.push(format!("{}{}: ответ «{}», за {} с от видеосерверов {} МБ", mode_label(s.mode), if s.repeat { " (повтор)" } else { "" }, s.answer.label(), d.secs, mb(d.total())));
        out.push(format!(
            "  с маленьким окном {}, TCP {}, TCP по IPv6 {}, QUIC {}, старые соединения {} МБ; соединений новых {}, старых {}; с других адресов {} МБ",
            mb(d.small),
            mb(d.usual),
            mb(d.v6),
            mb(d.quic),
            mb(d.old),
            d.conns,
            d.old_conns,
            mb(d.other)
        ));
        out.push(format!(
            "  подключения: попыток {}, повторов SYN {}, ответили {}, отказали {}, без ответа {}, ещё ждут {}; открылись без первого запроса {}; первых запросов без обработки {}, с приёмом «без обхода» {}; сброшено для маленького окна {}",
            d.sum(|n| n.tries),
            d.sum(|n| n.repeats),
            d.sum(|n| n.answered),
            d.sum(|n| n.refused),
            d.sum(|n| n.silent),
            d.sum(|n| n.waiting),
            d.sum(|n| n.idle),
            d.bare(),
            d.sum(|n| n.plain),
            d.sum(|n| n.reset)
        ));
        for n in &d.nets {
            out.push(format!(
                "    сервер {}{}: {} МБ; попыток {}, повторов SYN {}, ответили {}, отказали {}, без ответа {}, ещё ждут {}; без первого запроса {}; без обработки {}, «без обхода» {}; сброшено {}",
                n.n,
                if n.v6 { " (IPv6)" } else { "" },
                mb(n.bytes),
                n.tries,
                n.repeats,
                n.answered,
                n.refused,
                n.silent,
                n.waiting,
                n.idle,
                n.bare,
                n.plain,
                n.reset
            ));
        }
        if d.other_silent > 0 {
            out.push(format!("    к другим адресам без ответа {} (это могут быть и не видеосерверы)", d.other_silent));
        }
        if !d.slots.is_empty() {
            out.push(format!("  по 5 с, МБ: {}", d.slots.iter().map(|b| mb(*b)).collect::<Vec<_>>().join(" · ")));
        }
        if !d.techs.is_empty() {
            let list: Vec<String> = d.techs.iter().map(|(n, u, a, b)| format!("{n}: соединений {u}, ответ {a}, сбой {b}")).collect();
            out.push(format!("  приёмы: {}", list.join("; ")));
        }
        out.push(format!("  подсчёт: пакетов {}, {} мс", d.packets, d.cost_us / 1000));
        let doubts = s.doubts();
        if !doubts.is_empty() {
            out.push(format!("  НЕНАДЁЖНО: {}", doubts.join("; ")));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_youtube_links_are_opened() {
        for link in [
            "https://www.youtube.com/watch?v=aqz-KE-bpKQ",
            "youtube.com/watch?list=PL1&v=aqz-KE-bpKQ&t=5s#x",
            " https://youtu.be/aqz-KE-bpKQ?si=abc ",
            "https://m.youtube.com/shorts/aqz-KE-bpKQ?feature=share",
            "https://www.youtube.com/live/aqz-KE-bpKQ",
            "HTTPS://youtu.be/aqz-KE-bpKQ".to_lowercase().replace("aqz-ke-bpkq", "aqz-KE-bpKQ").as_str(),
        ] {
            assert_eq!(video_id(link).as_deref(), Some("aqz-KE-bpKQ"), "{link}");
        }
        for link in [
            "",
            "aqz-KE-bpKQ",
            "https://youtube.com.evil.com/watch?v=aqz-KE-bpKQ",
            "https://evil.com/?u=https://youtu.be/aqz-KE-bpKQ",
            "https://user@youtu.be.evil.com/aqz-KE-bpKQ",
            "file:///c:/windows/aqz-KE-bpKQ",
            "https://youtu.be/aqz-KE-bp&Q",
            "https://www.youtube.com/@BlenderOfficial",
            "https://www.youtube.com/watch?x=1",
        ] {
            assert_eq!(video_id(link), None, "{link}");
        }
        assert_eq!(video_id(&video_url(DEFAULT_VIDEO, 2)).as_deref(), Some(DEFAULT_VIDEO));
        assert!(video_url(DEFAULT_VIDEO, 2).ends_with("&t=90s"));
    }

    fn shot(mode: Mode, answer: Answer, repeat: bool) -> Shot {
        Shot { mode, answer, repeat, snap: Snap { starts: 1, secs: 35, ..Default::default() } }
    }

    #[test]
    fn help_must_repeat_to_be_believed() {
        use Answer::*;
        let first = |now, noquic, ws, ws2| vec![shot(Mode::Now, now, false), shot(Mode::NoQuic, noquic, false), shot(Mode::Ws, ws, false), shot(Mode::Ws2, ws2, false)];
        assert_eq!(verdict(&first(Good, Good, Bad, Bad)), Verdict::Fine);
        assert_eq!(verdict(&first(Bad, Bad, Bad, Bad)), Verdict::NoHelp);
        assert_eq!(verdict(&first(Slow, Bad, Unsure, Slow)), Verdict::Unclear);
        assert_eq!(verdict(&first(Unsure, Good, Good, Good)), Verdict::Unclear);
        assert_eq!(verdict(&[]), Verdict::Unclear);
        assert_eq!(candidate(&first(Bad, Slow, Good, Good)), Some(Mode::Ws), "при равенстве берём первый");
        let mut shots = first(Bad, Bad, Good, Slow);
        assert_eq!(verdict(&shots), Verdict::Once(Mode::Ws));
        shots.push(shot(Mode::Now, Bad, true));
        assert_eq!(verdict(&shots), Verdict::Once(Mode::Ws));
        shots.push(shot(Mode::Ws, Good, true));
        assert_eq!(verdict(&shots), Verdict::Twice(Mode::Ws));
        assert!(shaky(&shots, Verdict::Twice(Mode::Ws)), "играет без данных — сравнению верить нельзя");
        for s in shots.iter_mut().filter(|s| s.mode == Mode::Ws) {
            s.snap.small = 50_000_000;
        }
        shots[3].snap.usual = 50_000_000;
        assert!(!shaky(&shots, verdict(&shots)), "сомнения в другом режиме не мешают");
        assert!(!report_lines(&shots, None, true)[1].contains("ненадёжна"));
        shots[4].snap.starts = 2;
        assert!(shaky(&shots, verdict(&shots)) && report_lines(&shots, None, true)[1].contains("ненадёжна"));
        shots[4].answer = Good;
        assert_eq!(verdict(&shots), Verdict::Gone(Mode::Ws));
        shots[4].answer = Unsure;
        assert_eq!(verdict(&shots), Verdict::Once(Mode::Ws));
    }

    #[test]
    fn failed_connections_are_blamed_only_on_the_same_server() {
        let net = |n, answered, silent| Net { n, tries: answered + silent, repeats: silent * 2, answered, silent, ..Default::default() };
        let with = |mode, set, nets: Vec<Net>| {
            let mut s = shot(mode, Answer::Good, false);
            (s.snap.set, s.snap.nets) = (set, nets);
            s
        };
        let fine = with(Mode::Now, 1, vec![net(1, 3, 0)]);
        assert_eq!(link(std::slice::from_ref(&fine)), Link::Fine);
        assert!(warnings(std::slice::from_ref(&fine)).is_empty());
        assert_eq!(link(&[fine.clone(), with(Mode::Ws, 1, vec![net(1, 4, 5)])]), Link::OnlySmall);
        assert_eq!(link(&[fine.clone(), with(Mode::Ws, 1, vec![net(1, 4, 5), net(2, 0, 1)])]), Link::Unclear, "второй сервер в обычном режиме не проверяли");
        assert_eq!(link(&[fine.clone(), with(Mode::Ws, 2, vec![net(1, 4, 5)])]), Link::Unclear, "номера из другой проверки");
        assert_eq!(link(&[with(Mode::NoQuic, 1, vec![net(2, 0, 1)]), with(Mode::Ws, 1, vec![net(1, 4, 5)])]), Link::Anywhere);
        let refused = Net { n: 1, tries: 1, refused: 1, ..Default::default() };
        assert_eq!(link(&[fine.clone(), with(Mode::Ws2, 1, vec![refused])]), Link::OnlySmall, "отказ — тоже сбой");
        let wait = Net { n: 1, tries: 1, waiting: 1, ..Default::default() };
        assert_eq!(link(&[fine.clone(), with(Mode::Ws, 1, vec![wait])]), Link::Fine, "ещё не ответил — не сбой");
        let bare = Net { n: 1, tries: 1, answered: 1, bare: 2, ..Default::default() };
        assert_eq!(warnings(&[with(Mode::Ws2, 1, vec![bare])]).len(), 1);
        let text = report_lines(&[fine, with(Mode::Ws, 2, vec![net(1, 4, 5)])], None, true).join("\n");
        assert!(text.contains("попыток 9, повторов SYN 10, ответили 4, отказали 0, без ответа 5") && text.contains("сервер 1: ") && text.contains("ВНИМАНИЕ") && text.contains("Номера серверов"), "{text}");
        let mut s = shot(Mode::Now, Answer::Bad, false);
        s.snap.missed = 1;
        assert_eq!(s.doubts(), vec!["посчитаны не все данные"]);
    }

    #[test]
    fn doubtful_results_are_marked() {
        let with = |mode, answer, f: &dyn Fn(&mut Snap)| {
            let mut s = shot(mode, answer, false);
            f(&mut s.snap);
            s.doubts()
        };
        assert!(with(Mode::Ws, Answer::Good, &|s| s.small = 50_000_000).is_empty());
        assert!(with(Mode::Now, Answer::Good, &|s| (s.quic, s.v6) = (50_000_000, 9_000_000)).is_empty(), "сейчас способ может быть любым");
        assert!(with(Mode::Now, Answer::Bad, &|_| {}).is_empty(), "без данных видео и не грузится");
        assert_eq!(with(Mode::Now, Answer::Good, &|_| {}), vec!["данных от видеосерверов почти нет"]);
        assert_eq!(with(Mode::Now, Answer::Bad, &|s| s.other = 9_000_000), vec!["данные могли идти с неизвестных адресов"]);
        assert_eq!(with(Mode::NoQuic, Answer::Good, &|s| (s.usual, s.quic) = (10_000_000, 2_000_000)), vec!["часть данных шла по QUIC"]);
        assert_eq!(with(Mode::Ws2, Answer::Good, &|s| (s.usual, s.v6, s.old) = (4_000_000, 4_000_000, 4_000_000)).len(), 3);
        assert_eq!(with(Mode::Ws, Answer::Good, &|s| (s.small, s.starts, s.lost) = (50_000_000, 2, 1)).len(), 2);
        assert!(with(Mode::Ws, Answer::Good, &|s| (s.small, s.old) = (50_000_000, 100_000)).is_empty(), "пара хвостов не портит результат");
    }

    #[test]
    fn engine_answer_is_understood_and_the_link_stays_private() {
        use rayoflight::vtest::{Run, Techs, View, json, off_json};
        let mut techs = Techs::new();
        techs.insert("yt-ws".into(), (5, 4, 1));
        let view = View { small: 12_000_000, other: 3, conns: 5, slots: vec![2_000_000, 10_000_000], packets: 9, cost_us: 4200, ..Default::default() };
        let net = Net { n: 2, v6: true, tries: 19, repeats: 3, answered: 4, refused: 5, silent: 6, waiting: 7, idle: 8, bare: 9, plain: 10, reset: 11, bytes: 12_000_000 };
        let nets = rayoflight::vtries::Nets { list: vec![net.clone()], other_silent: 13, missed: 14 };
        let snap = parse(&json(&Run { token: "a1".into(), mode: Mode::Ws }, 1, 35, &view, &techs, 15, &nets)).unwrap();
        assert_eq!((snap.nets.clone(), snap.other_silent, snap.missed, snap.set), (vec![net], 13, 14, 15));
        assert_eq!((snap.failed(), snap.bare()), (11, 9));
        assert_eq!((snap.token.as_str(), snap.state.as_str(), snap.total(), snap.conns, snap.secs), ("a1", "on", 12_000_000, 5, 35));
        assert_eq!((snap.techs.clone(), snap.slots.len()), (vec![("yt-ws".to_string(), 5, 4, 1)], 2));
        assert_eq!(parse(&off_json("a2", true)).unwrap().state, "off");
        assert_eq!(parse(&off_json("a2", false)).unwrap().state, "no");
        let shots = [Shot { mode: Mode::Ws, answer: Answer::Slow, repeat: false, snap }];
        let text = report_lines(&shots, None, false).join("\n");
        assert!(text.contains("«Тормозит»") && text.contains("12,0 МБ") && text.contains("2,0 · 10,0") && !text.contains("youtu"), "{text}");
        assert!(report_lines(&shots, Some("https://youtu.be/x"), false)[0].contains("youtu.be"));
        assert!(!report_lines(&shots, Some("https://youtu.be/x"), true)[0].contains("youtu.be"));
        assert!(report_lines(&[], None, true).is_empty());
    }
}
