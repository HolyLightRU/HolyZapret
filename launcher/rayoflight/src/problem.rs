use crate::flows::{TraceRow, TraceView};
use std::path::Path;
use std::time::Duration;

pub const ORDER_FILE: &str = "rayoflight-order.txt";
pub const RESULT_FILE: &str = "rayoflight-problem.json";
pub const MAX_SITES: usize = 32;
const MAX_SIZE: u64 = 16 * 1024;
const FRESH: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Order {
    Start { token: String, app: String },
    Stop(String),
    Cancel(String),
    Retry { token: String, sites: Vec<(String, String)> },
    Quic { token: String, what: Quic, sites: Vec<String> },
    Video { token: String, mode: Option<crate::vtest::Mode> },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Quic {
    Try,
    Keep,
    Back,
}

impl Quic {
    const ALL: [(&'static str, Quic); 3] = [("try", Quic::Try), ("keep", Quic::Keep), ("back", Quic::Back)];

    fn name(self) -> &'static str {
        Quic::ALL.iter().find(|q| q.1 == self).map(|q| q.0).unwrap_or_default()
    }
}

impl Order {
    pub fn text(&self) -> String {
        match self {
            Order::Start { token, app } => format!("start\n{token}\n{app}\n"),
            Order::Stop(token) => format!("stop\n{token}\n"),
            Order::Cancel(token) => format!("cancel\n{token}\n"),
            Order::Retry { token, sites } => {
                let rows: String = sites.iter().map(|(h, t)| format!("{h}\t{t}\n")).collect();
                format!("retry\n{token}\n{rows}")
            }
            Order::Quic { token, what, sites } => format!("quic\n{token}\n{}\n{}\n", what.name(), sites.join("\n")),
            Order::Video { token, mode } => format!("video\n{token}\n{}\n", mode.map(|m| m.name()).unwrap_or("end")),
        }
    }
}

fn is_host(s: &str) -> bool {
    !s.is_empty() && s.len() <= 253 && s.contains('.') && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

pub fn parse(text: &str) -> Option<Order> {
    let mut lines = text.lines();
    let what = lines.next()?;
    let token = lines.next().filter(|t| !t.is_empty() && t.len() <= 32 && t.bytes().all(|b| b.is_ascii_alphanumeric()))?.to_string();
    match what {
        "start" => {
            let app = lines.next().map(str::trim).filter(|a| !a.is_empty() && a.len() <= 260)?.to_string();
            Some(Order::Start { token, app })
        }
        "stop" => Some(Order::Stop(token)),
        "cancel" => Some(Order::Cancel(token)),
        "retry" => {
            let sites: Vec<(String, String)> = lines
                .filter_map(|l| l.split_once('\t'))
                .filter(|(h, _)| is_host(h))
                .take(MAX_SITES)
                .map(|(h, t)| (h.to_ascii_lowercase(), t.to_string()))
                .collect();
            (!sites.is_empty()).then_some(Order::Retry { token, sites })
        }
        "quic" => {
            let name = lines.next()?;
            let what = Quic::ALL.iter().find(|q| q.0 == name)?.1;
            let sites: Vec<String> = lines.filter(|h| is_host(h)).take(MAX_SITES).map(str::to_ascii_lowercase).collect();
            (!sites.is_empty()).then_some(Order::Quic { token, what, sites })
        }
        "video" => match lines.next()? {
            "end" => Some(Order::Video { token, mode: None }),
            name => Some(Order::Video { token, mode: Some(crate::vtest::Mode::parse(name)?) }),
        },
        _ => None,
    }
}

pub fn take(dir: &Path) -> Option<Order> {
    let path = dir.join(ORDER_FILE);
    let meta = std::fs::symlink_metadata(&path).ok()?;
    let good = meta.is_file() && meta.len() <= MAX_SIZE && meta.modified().ok().and_then(|m| m.elapsed().ok()).is_none_or(|age| age < FRESH);
    let text = if good { std::fs::read_to_string(&path).ok() } else { None };
    let _ = std::fs::remove_file(&path);
    parse(&text?)
}

fn row_json(r: &TraceRow) -> String {
    use crate::run::{esc, opt};
    format!(
        "{{\"host\":{},\"known\":{},\"kind\":\"{}\",\"total\":{},\"answered\":{},\"bad\":{},\"bad_now\":{},\"frozen\":{},\"unsure\":{},\"kb\":{},\"handled\":{},\"why\":\"{}\",\"tech\":{}}}",
        opt(&r.host),
        r.known,
        r.kind,
        r.total,
        r.answered,
        r.bad,
        r.bad_now,
        r.frozen,
        r.unsure,
        r.kb,
        r.handled,
        esc(r.why),
        opt(&r.tech.map(String::from))
    )
}

pub fn view_json(v: &TraceView) -> String {
    use crate::run::esc;
    let rows: Vec<String> = v.rows.iter().map(row_json).collect();
    let dns: Vec<String> = v.dns.iter().map(|(h, w)| format!("{{\"host\":\"{}\",\"what\":\"{w}\"}}", esc(h))).collect();
    format!(
        "{{\"token\":\"{}\",\"state\":\"{}\",\"secs\":{},\"lost\":{},\"rows\":[{}],\"dns\":[{}]}}",
        esc(&v.token),
        if v.done { "done" } else { "recording" },
        v.secs,
        v.lost,
        rows.join(","),
        dns.join(",")
    )
}

pub fn quic_json(token: &str, done: bool) -> String {
    format!("{{\"token\":\"{}\",\"state\":\"{}\"}}", crate::run::esc(token), if done { "quic" } else { "quic-no" })
}

pub fn retry_json(token: &str, changed: &[(String, &str, &str)]) -> String {
    use crate::run::esc;
    let rows: Vec<String> = changed.iter().map(|(h, from, to)| format!("{{\"host\":\"{}\",\"from\":\"{from}\",\"to\":\"{to}\"}}", esc(h))).collect();
    format!("{{\"token\":\"{}\",\"state\":\"retried\",\"changed\":[{}]}}", esc(token), rows.join(","))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orders_survive_the_file_and_bad_ones_are_dropped() {
        let all = [
            Order::Start { token: "a1".into(), app: "Яндекс Музыка.exe".into() },
            Order::Stop("a1".into()),
            Order::Cancel("a1".into()),
            Order::Retry { token: "a2".into(), sites: vec![("api-v2.soundcloud.com".into(), "none".into())] },
            Order::Quic { token: "a3".into(), what: Quic::Try, sites: vec!["youtube.com".into(), "googlevideo.com".into()] },
            Order::Video { token: "a4".into(), mode: Some(crate::vtest::Mode::Ws2) },
            Order::Video { token: "a4".into(), mode: None },
            Order::Quic { token: "a3".into(), what: Quic::Back, sites: vec!["youtube.com".into()] },
        ];
        for o in &all {
            assert_eq!(parse(&o.text()).as_ref(), Some(o));
        }
        assert_eq!(parse("start\n../x\nfirefox.exe"), None);
        assert_eq!(parse("start\na1\n"), None);
        assert_eq!(parse("retry\na1\nнет\tnone\nnode:1.2.3\tnone\nlocalhost\tnone\n"), None);
        assert_eq!(parse("что-то\na1"), None);
        assert_eq!(parse("quic\na1\noff\nyoutube.com\n"), None);
        assert_eq!(parse("video\na1\nfast\n"), None);
        assert_eq!(parse("video\na1\n"), None);
        assert_eq!(parse("quic\na1\nkeep\nnoquic:x.com\n"), None);
        let many: String = (0..100).map(|i| format!("s{i}.com\tnone\n")).collect();
        assert!(matches!(parse(&format!("retry\na1\n{many}")), Some(Order::Retry { sites, .. }) if sites.len() == MAX_SITES));
    }

    #[test]
    fn order_file_is_read_once_and_big_files_are_ignored() {
        let dir = std::env::temp_dir().join(format!("hz-order-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(ORDER_FILE), Order::Stop("a1".into()).text()).unwrap();
        assert_eq!(take(&dir), Some(Order::Stop("a1".into())));
        assert_eq!(take(&dir), None);
        std::fs::write(dir.join(ORDER_FILE), format!("stop\na1\n{}", "x".repeat(MAX_SIZE as usize))).unwrap();
        assert_eq!(take(&dir), None);
        assert!(!dir.join(ORDER_FILE).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
