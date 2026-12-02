use super::paths::Paths;
use super::ray;
use rayoflight::flows::site_base;
use rayoflight::problem::{MAX_SITES, ORDER_FILE, Order, RESULT_FILE};
use std::path::PathBuf;
use std::time::Duration;

const BROWSERS: [&str; 14] = [
    "chrome.exe", "msedge.exe", "firefox.exe", "opera.exe", "browser.exe", "brave.exe", "vivaldi.exe", "zen.exe", "librewolf.exe", "waterfox.exe", "floorp.exe",
    "chromium.exe", "thorium.exe", "arc.exe",
];

const RELATED: [&[&str]; 3] = [
    &["soundcloud.com", "sndcdn.com", "soundcloud.cloud"],
    &["youtube.com", "youtu.be", "googlevideo.com", "ytimg.com", "ggpht.com", "youtubei.googleapis.com"],
    &["discord.com", "discord.gg", "discordapp.com", "discordapp.net", "discord.media"],
];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Row {
    pub host: Option<String>,
    pub known: bool,
    pub kind: String,
    pub total: u64,
    pub answered: u64,
    pub bad: u64,
    pub bad_now: u64,
    pub frozen: u64,
    pub unsure: u64,
    pub kb: u64,
    pub handled: bool,
    pub why: String,
    pub tech: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Record {
    pub token: String,
    pub state: String,
    pub secs: u64,
    pub lost: u64,
    pub rows: Vec<Row>,
    pub dns: Vec<(String, String)>,
    pub changed: Vec<(String, String, String)>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Cause {
    Cut,
    Dns,
    Failing,
    Games,
    Unproven,
    #[default]
    Clean,
    Nothing,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Diagnosis {
    pub cause: Cause,
    pub items: Vec<Row>,
    pub fine: usize,
    pub other: Vec<Row>,
    pub dns: Vec<(String, String)>,
    pub retry: Vec<(String, String)>,
}

pub fn is_browser(app: &str) -> bool {
    BROWSERS.iter().any(|b| b.eq_ignore_ascii_case(app))
}

fn under(host: &str, base: &str) -> bool {
    host == base || host.strip_suffix(base).is_some_and(|h| h.ends_with('.'))
}

pub fn related(host: &str, site: &str) -> bool {
    let host = host.to_lowercase();
    let base = site_base(site).unwrap_or(site);
    under(&host, base)
        || super::known::service_domains(site).iter().any(|d| under(&host, d))
        || RELATED.iter().any(|g| g.iter().any(|d| under(site, d)) && g.iter().any(|d| under(&host, d)))
}

pub fn quic_sites(rec: &Record, site: &str) -> Vec<String> {
    let used = |r: &&Row| r.kind == "quic" && r.handled && r.tech.as_deref() != Some("quic-block");
    let hosts: Vec<String> = rec.rows.iter().filter(used).filter_map(|r| r.host.as_deref()).filter(|h| related(h, site)).map(str::to_lowercase).collect();
    if hosts.is_empty() {
        return Vec::new();
    }
    let group = RELATED.iter().find(|g| g.iter().any(|d| under(site, d))).copied().unwrap_or(&[]);
    let mut out: Vec<String> = group.iter().map(|d| d.to_string()).collect();
    let base = site_base(site).unwrap_or(site).to_string();
    for h in std::iter::once(base).chain(hosts) {
        if out.len() < MAX_SITES && !out.iter().any(|d| under(&h, d)) {
            out.push(h);
        }
    }
    out
}

impl Row {
    pub fn failing(&self) -> bool {
        self.bad_now >= 2 || (self.bad_now == 1 && self.total <= 4)
    }

    fn can_retry(&self) -> Option<(String, String)> {
        let tech = self.tech.as_deref().filter(|t| !matches!(*t, "warp" | "quic-block") && !rayoflight::desync::is_video(t))?;
        (self.handled && self.kind != "udp").then(|| self.host.clone().map(|h| (h, tech.to_string())))?
    }

    pub fn what(&self) -> String {
        if self.frozen > 0 {
            return if self.kb > 0 { format!("встала на {} КБ", self.kb) } else { "загрузка встала".into() };
        }
        if self.bad_now > 0 {
            return format!("не ответил {} из {}", self.bad_now, self.total);
        }
        if self.unsure > 0 {
            return "ответил, но данных мало".into();
        }
        format!("ответил {} из {}", self.answered, self.total)
    }

    pub fn how(&self) -> String {
        let name = match (&self.tech, self.handled) {
            (Some(t), true) => ray::experiment_label(t).to_string(),
            _ => self.why.clone(),
        };
        if self.known { name } else { format!("{name} · программа не определена") }
    }
}

pub fn diagnose(rec: &Record, site: Option<&str>) -> Diagnosis {
    let mine = |r: &Row| match site {
        Some(s) => r.host.as_deref().is_some_and(|h| related(h, s)),
        None => r.known,
    };
    let (focus, other): (Vec<Row>, Vec<Row>) = rec.rows.iter().cloned().partition(mine);
    let dns: Vec<(String, String)> = rec.dns.iter().filter(|(h, _)| site.is_none_or(|s| related(h, s))).cloned().collect();
    let lost_names = site.is_some() && dns.iter().any(|(h, w)| w == "failed" && !focus.iter().any(|r| r.host.as_deref() == Some(h) && r.answered > 0));
    let cut = |r: &Row| r.frozen > 0;
    let games = |r: &Row| r.kind == "udp" && r.failing() && r.answered == 0;
    let failing = |r: &Row| r.kind != "udp" && r.failing();
    let unproven = |r: &Row| r.unsure > 0 && r.tech.as_deref() == Some("none");
    let cause = if focus.iter().any(cut) {
        Cause::Cut
    } else if lost_names {
        Cause::Dns
    } else if focus.iter().any(failing) {
        Cause::Failing
    } else if focus.iter().any(games) {
        Cause::Games
    } else if focus.iter().any(unproven) {
        Cause::Unproven
    } else if focus.is_empty() {
        Cause::Nothing
    } else {
        Cause::Clean
    };
    let bad = |r: &Row| cut(r) || failing(r) || games(r) || (cause == Cause::Unproven && unproven(r));
    let (mut items, good): (Vec<Row>, Vec<Row>) = focus.into_iter().partition(bad);
    items.sort_by_key(|r| std::cmp::Reverse((r.frozen, r.bad_now, r.unsure)));
    let mut retry: Vec<(String, String)> = Vec::new();
    for c in items.iter().filter(|r| !cut(r)).filter_map(Row::can_retry) {
        if !retry.contains(&c) && retry.len() < MAX_SITES {
            retry.push(c);
        }
    }
    Diagnosis { cause, items, fine: good.len(), other, dns, retry }
}

pub fn parse(text: &str) -> Option<Record> {
    let v: serde_json::Value = serde_json::from_str(text).ok()?;
    let s = |x: &serde_json::Value| x.as_str().unwrap_or_default().to_string();
    let o = |x: &serde_json::Value| x.as_str().map(str::to_string);
    let n = |x: &serde_json::Value| x.as_u64().unwrap_or(0);
    let list = |x: &serde_json::Value| x.as_array().cloned().unwrap_or_default();
    Some(Record {
        token: o(&v["token"])?,
        state: o(&v["state"])?,
        secs: n(&v["secs"]),
        lost: n(&v["lost"]),
        rows: list(&v["rows"])
            .iter()
            .map(|r| Row {
                host: o(&r["host"]),
                known: r["known"].as_bool().unwrap_or(false),
                kind: s(&r["kind"]),
                total: n(&r["total"]),
                answered: n(&r["answered"]),
                bad: n(&r["bad"]),
                bad_now: n(&r["bad_now"]),
                frozen: n(&r["frozen"]),
                unsure: n(&r["unsure"]),
                kb: n(&r["kb"]),
                handled: r["handled"].as_bool().unwrap_or(false),
                why: s(&r["why"]),
                tech: o(&r["tech"]),
            })
            .collect(),
        dns: list(&v["dns"]).iter().map(|d| (s(&d["host"]), s(&d["what"]))).collect(),
        changed: list(&v["changed"]).iter().map(|c| (s(&c["host"]), s(&c["from"]), s(&c["to"]))).collect(),
    })
}

fn file(paths: &Paths, name: &str) -> PathBuf {
    ray::live_path(paths).with_file_name(name)
}

pub fn new_token() -> String {
    ray::new_stamp()
}

pub fn send(paths: &Paths, order: &Order) -> std::io::Result<()> {
    let path = file(paths, ORDER_FILE);
    let tmp = path.with_extension("new");
    std::fs::write(&tmp, order.text())?;
    std::fs::rename(&tmp, &path)
}

pub fn read(paths: &Paths, token: &str) -> Option<(Record, Duration)> {
    let path = file(paths, RESULT_FILE);
    let age = std::fs::metadata(&path).ok()?.modified().ok()?.elapsed().unwrap_or_default();
    let rec = parse(&std::fs::read_to_string(&path).ok()?)?;
    (rec.token == token).then_some((rec, age))
}

pub fn forget(paths: &Paths) {
    let _ = std::fs::remove_file(file(paths, RESULT_FILE));
}

pub fn drop_order(paths: &Paths) {
    let _ = std::fs::remove_file(file(paths, ORDER_FILE));
}

fn dns_text(what: &str) -> &'static str {
    match what {
        "fixed" => "ответ провайдера заменён на ответ шифрованного DNS",
        "moved" => "взят другой адрес сервера",
        _ => "ответ провайдера плохой, шифрованный DNS не ответил",
    }
}

fn row_line(r: &Row) -> String {
    format!(
        "  {} · {} · {} · всего {}, ответ {}, сбой {} (на этом приёме {}), обрыв {}, не проверено {}",
        r.host.as_deref().unwrap_or("без имени"),
        r.kind,
        r.how(),
        r.total,
        r.answered,
        r.bad,
        r.bad_now,
        r.frozen,
        r.unsure
    )
}

pub fn cause_text(c: Cause) -> &'static str {
    match c {
        Cause::Cut => "похоже, загрузка обрывается",
        Cause::Dns => "не удалось получить адрес сайта",
        Cause::Failing => "некоторые сайты отвечают не всегда",
        Cause::Games => "игровые серверы не отвечают",
        Cause::Unproven => "сайты без обхода ответили, но данных мало",
        Cause::Clean => "сбоев во время записи не видно",
        Cause::Nothing => "подходящих соединений не было",
    }
}

pub fn report(head: &[String], app: &str, site: Option<&str>, rec: &Record, d: &Diagnosis, history: &[String]) -> String {
    let mut out = vec!["Отчёт HolyZapret: что-то не работает".to_string()];
    out.extend(head.iter().cloned());
    out.push(format!("Программа: {app}"));
    if let Some(s) = site {
        out.push(format!("Сайт: {s}"));
    }
    out.push(format!("Запись: {} с", rec.secs));
    if rec.lost > 0 {
        out.push(format!("Не поместилось событий: {}", rec.lost));
    }
    out.push(format!("Вывод: {}", cause_text(d.cause)));
    let block = |out: &mut Vec<String>, title: &str, lines: Vec<String>| {
        if !lines.is_empty() {
            out.push(String::new());
            out.push(format!("== {title} =="));
            out.extend(lines);
        }
    };
    block(&mut out, "На что обратить внимание", d.items.iter().map(row_line).collect());
    let ok = rec.rows.iter().filter(|r| !d.items.contains(r) && !d.other.contains(r));
    block(&mut out, "Остальные соединения", ok.map(row_line).collect());
    let (bad, quiet): (Vec<&Row>, Vec<&Row>) = d.other.iter().partition(|r| r.frozen > 0 || r.failing());
    let mut lines: Vec<String> = bad.into_iter().map(row_line).collect();
    if !quiet.is_empty() {
        lines.push(format!("  Без сбоев: {} (имена не записаны)", quiet.len()));
    }
    block(&mut out, "Может быть не связано с проблемой", lines);
    block(&mut out, "DNS (программа неизвестна)", d.dns.iter().map(|(h, w)| format!("  {h} · {}", dns_text(w))).collect());
    block(&mut out, "Что уже пробовали", history.iter().map(|h| format!("  {h}")).collect());
    out.join("\n") + "\n"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(host: &str, tech: &str, total: u64, bad: u64) -> Row {
        Row { host: Some(host.into()), known: true, kind: "tcp".into(), total, answered: total - bad, bad, bad_now: bad, handled: true, tech: Some(tech.into()), ..Default::default() }
    }

    fn rec(rows: Vec<Row>) -> Record {
        Record { rows, ..Default::default() }
    }

    #[test]
    fn related_domains_are_found_but_lookalikes_are_not() {
        assert!(related("api-v2.soundcloud.com", "soundcloud.com"));
        assert!(related("al.sndcdn.com", "soundcloud.com"));
        assert!(related("rr1.googlevideo.com", "www.youtube.com"));
        assert!(!related("notsoundcloud.com", "soundcloud.com"));
        assert!(!related("ads.example.net", "soundcloud.com"));
    }

    #[test]
    fn quic_is_turned_off_only_for_the_chosen_site_and_its_servers() {
        let quic = |host: &str, tech: &str| {
            let mut r = row(host, tech, 3, 0);
            r.kind = "quic".into();
            r.known = false;
            r
        };
        let r = rec(vec![quic("rr1---sn-a.googlevideo.com", "quic-general"), quic("www.gstatic.com", "quic-general"), row("www.youtube.com", "general", 2, 0)]);
        let sites = quic_sites(&r, "www.youtube.com");
        assert!(["youtube.com", "googlevideo.com", "ytimg.com"].iter().all(|d| sites.iter().any(|s| s == d)), "{sites:?}");
        assert!(!sites.iter().any(|s| s.contains("gstatic") || s == "googleapis.com"), "{sites:?}");
        let r = rec(vec![quic("cdn.site.example", "quic-random"), quic("other.example.net", "quic-general")]);
        assert_eq!(quic_sites(&r, "www.site.example"), vec!["site.example".to_string()]);
        assert!(quic_sites(&rec(vec![quic("a.site.example", "quic-block"), row("site.example", "general", 2, 0)]), "site.example").is_empty());
    }

    #[test]
    fn failing_sites_can_be_retried_and_strangers_are_kept_apart() {
        let mut unknown = row("al.sndcdn.com", "quic-general", 4, 1);
        unknown.kind = "quic".into();
        unknown.known = false;
        let r = rec(vec![row("api-v2.soundcloud.com", "none", 5, 2), unknown, row("i1.sndcdn.com", "general", 9, 0), row("ads.example.net", "general", 3, 3)]);
        let d = diagnose(&r, Some("soundcloud.com"));
        assert_eq!((d.cause, d.fine, d.other.len()), (Cause::Failing, 1, 1));
        assert_eq!(d.retry, vec![("api-v2.soundcloud.com".to_string(), "none".to_string()), ("al.sndcdn.com".to_string(), "quic-general".to_string())]);
        let all = diagnose(&r, None);
        assert!(!all.items.iter().any(|r| !r.known), "чужое соединение не приписывается программе");
        assert!(all.items.iter().any(|r| r.host.as_deref() == Some("ads.example.net")));
    }

    #[test]
    fn old_failures_and_rare_misses_are_not_a_problem() {
        let mut fixed = row("a.com", "sni-pool", 5, 2);
        fixed.bad_now = 0;
        assert_eq!(diagnose(&rec(vec![fixed, row("b.com", "general", 20, 1)]), None).cause, Cause::Clean);
        assert_eq!(diagnose(&rec(vec![]), None).cause, Cause::Nothing);
    }

    #[test]
    fn cut_unproven_dns_and_games_have_their_own_answers() {
        let mut cut = row("cdn.com", "general", 2, 0);
        (cut.frozen, cut.kb) = (1, 17);
        let d = diagnose(&rec(vec![cut.clone(), row("b.com", "general", 3, 3)]), None);
        assert_eq!((d.cause, d.items[0].what()), (Cause::Cut, "встала на 17 КБ".to_string()));
        assert_eq!(d.retry, vec![("b.com".to_string(), "general".to_string())]);
        let mut none = row("api.com", "none", 3, 0);
        none.unsure = 3;
        let d = diagnose(&rec(vec![none]), None);
        assert_eq!((d.cause, d.retry.len()), (Cause::Unproven, 1));
        let mut game = row("udp:game.exe", "udp-none", 3, 3);
        game.kind = "udp".into();
        let d = diagnose(&rec(vec![game]), None);
        assert_eq!((d.cause, d.retry.len()), (Cause::Games, 0));
        let mut r = rec(vec![]);
        r.dns = vec![("www.a.com".into(), "failed".into())];
        assert_eq!(diagnose(&r, Some("a.com")).cause, Cause::Dns);
        assert_eq!(diagnose(&r, None).cause, Cause::Nothing, "у DNS нет программы, без сайта его не приписываем");
        r.rows = vec![row("www.a.com", "general", 1, 0)];
        assert_eq!(diagnose(&r, Some("a.com")).cause, Cause::Clean, "адрес всё же нашёлся");
    }

    #[test]
    fn engine_answer_is_understood() {
        use rayoflight::flows::{TraceRow, TraceView};
        let view = TraceView {
            token: "a1".into(),
            done: true,
            secs: 42,
            lost: 1,
            rows: vec![TraceRow { host: Some("a.com".into()), known: true, kind: "tcp", total: 3, answered: 1, bad: 2, bad_now: 2, handled: true, why: "сайт в списке", tech: Some("none"), ..Default::default() }],
            dns: vec![("a.com".into(), "fixed")],
        };
        let r = parse(&rayoflight::problem::view_json(&view)).unwrap();
        assert_eq!((r.token.as_str(), r.state.as_str(), r.secs, r.lost), ("a1", "done", 42, 1));
        assert_eq!((r.rows[0].bad_now, r.rows[0].tech.as_deref(), r.dns[0].1.as_str()), (2, Some("none"), "fixed"));
        let r = parse(&rayoflight::problem::retry_json("a2", &[("a.com".into(), "none", "general")])).unwrap();
        assert_eq!((r.state.as_str(), r.changed.len()), ("retried", 1));
    }

    #[test]
    fn report_hides_quiet_strangers() {
        let r = rec(vec![row("soundcloud.com", "none", 3, 3), row("bank.example", "general", 3, 0)]);
        let d = diagnose(&r, Some("soundcloud.com"));
        let text = report(&["Windows: 11".into()], "firefox.exe", Some("soundcloud.com"), &r, &d, &["помогло: нет".into()]);
        assert!(text.contains("soundcloud.com · tcp · Без обхода") && text.contains("помогло: нет"));
        assert!(!text.contains("bank.example"), "{text}");
    }
}
