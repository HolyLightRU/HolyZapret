use super::names::NAME_PROVEN;
use super::{Engine, Key, Memory, Mode, Outcome};
use crate::desync;
use std::collections::HashMap;
use std::net::IpAddr;
use std::time::{Duration, Instant};

pub const FREEZE_LO: u32 = 12 * 1024;
pub const FREEZE_HI: u32 = 32 * 1024;
pub const FREEZE_STALL: Duration = Duration::from_secs(3);
pub const FREEZE_RESEND: Duration = Duration::from_secs(2);
pub const FREEZE_KEEP: Duration = Duration::from_secs(30 * 60);
pub const FREEZE_TO_WARP: u32 = 2;
pub const LATE_HI: u32 = 256 * 1024;
pub const UPLOAD_MIN: u64 = 64 * 1024;
const LATE_NOTES: u32 = 64;
const MAX_FROZEN: usize = 512;
const MAX_IPS: usize = 16;

#[derive(Clone, Debug)]
pub struct Watch {
    host: String,
    tech: &'static str,
    id: u64,
    dst: IpAddr,
    rcv: Option<u32>,
    since: Instant,
    next_seq: u32,
    sent: u64,
    resend_from: Option<Instant>,
    name: Option<&'static str>,
    opened: Instant,
    proven: bool,
}

pub(super) fn is_upload(sent: u64, received: u32) -> bool {
    sent >= UPLOAD_MIN && sent > received as u64
}

impl Watch {
    pub(super) fn late(&self) -> bool {
        self.rcv.is_some_and(|r| r > FREEZE_HI)
    }
}

#[derive(Clone, Debug, Default)]
pub struct Frozen {
    pub ips: Vec<IpAddr>,
    pub count: u32,
    pub last: Option<Instant>,
    pub checked: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fetch {
    Passed(usize),
    Stalled(usize),
    Short(usize),
    Failed,
}

pub const FETCH_WANT: usize = 64 * 1024;
pub const FETCH_PASS: usize = 32 * 1024;
pub const FETCH_LOW: usize = 6 * 1024;
pub const CHECK_WITHIN: Duration = Duration::from_secs(300);

pub fn fetch_verdict(got: usize, ended: bool) -> Fetch {
    match (got, ended) {
        (n, _) if n >= FETCH_PASS => Fetch::Passed(n),
        (n, true) => Fetch::Short(n),
        (n, false) if n >= FETCH_LOW => Fetch::Stalled(n),
        _ => Fetch::Failed,
    }
}

pub type FrozenMap = HashMap<String, Frozen>;

impl<A: Clone> Engine<A> {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn start_watch(&mut self, key: &Key, host: &Option<String>, tech: &'static str, name: Option<&'static str>, id: u64, dst: IpAddr, next_seq: u32, now: Instant) {
        if self.forward || !self.usual_network(Some(key.0), now) {
            return;
        }
        let Some(h) = host else { return };
        if let Some(f) = self.flows.get_mut(key) {
            f.watch = Some(Watch { host: h.clone(), tech, id, dst, rcv: None, since: now, next_seq, sent: 0, resend_from: None, name, opened: now, proven: false });
        }
    }

    pub(super) fn watch_out(&mut self, key: &Key, seq: u32, ack: u32, len: u32, now: Instant) {
        let Some(f) = self.flows.get_mut(key) else { return };
        let (Some(isn), Some(w)) = (f.srv_isn, f.watch.as_mut()) else { return };
        let rcv = ack.wrapping_sub(isn.wrapping_add(1)).max(w.rcv.unwrap_or(0));
        if !w.proven && (NAME_PROVEN..i32::MAX as u32).contains(&rcv) {
            w.proven = true;
            if let Some(name) = w.name {
                let (host, dst) = (w.host.clone(), w.dst);
                self.name_proven(&host, &dst, name);
            }
        }
        let Some(f) = self.flows.get_mut(key) else { return };
        let Some(w) = f.watch.as_mut() else { return };
        if rcv > LATE_HI && !is_upload(w.sent, rcv) {
            f.watch = None;
            return;
        }
        let end = seq.wrapping_add(len);
        let resent = (end.wrapping_sub(w.next_seq) as i32) <= 0;
        if !resent {
            w.sent += end.wrapping_sub(w.next_seq) as u64;
            w.next_seq = end;
            w.resend_from = None;
        }
        if w.rcv != Some(rcv) {
            w.rcv = Some(rcv);
            w.since = now;
            w.resend_from = None;
            return;
        }
        if !resent {
            return;
        }
        let first = *w.resend_from.get_or_insert(now);
        let upload = is_upload(w.sent, rcv);
        if (rcv < FREEZE_LO && !upload) || now.saturating_duration_since(w.since) < FREEZE_STALL || now.saturating_duration_since(first) < FREEZE_RESEND {
            return;
        }
        let lost = w.next_seq.wrapping_sub(seq) as u64;
        match f.watch.take() {
            Some(w) if upload => self.stopped_upload(w, lost, first),
            Some(w) if w.late() => self.stopped_late(w, rcv),
            Some(w) => self.froze(key, w, rcv, now),
            None => {}
        }
    }

    fn stopped_late(&mut self, w: Watch, rcv: u32) {
        self.note_stop(&w, "поздняя остановка", format!("сервер замолчал после {} КБ", rcv / 1024));
    }

    fn stopped_upload(&mut self, w: Watch, lost: u64, at: Instant) {
        let kb = w.sent.saturating_sub(lost) / 1024;
        let volume = if kb < 1024 { format!("{kb} КБ") } else { format!("{} МБ", kb / 1024) };
        let secs = at.saturating_duration_since(w.opened).as_secs();
        self.note_stop(&w, "остановка отправки", format!("сервер принял {volume} за {secs} с и замолчал"));
    }

    fn note_stop(&mut self, w: &Watch, what: &str, how: String) {
        if self.late_notes >= LATE_NOTES || self.notes.len() >= 1000 {
            return;
        }
        self.late_notes += 1;
        let name = w.name.map(|n| format!(", имя в фейке {n}")).unwrap_or_default();
        self.notes.push(format!("{what} (только запись): {} ({}) — {how}, приём {}{name}", w.host, w.dst, w.tech));
    }

    fn froze(&mut self, key: &Key, w: Watch, rcv: u32, now: Instant) {
        let answered = !self.pending.contains_key(key);
        self.stats.frozen += 1;
        if answered {
            self.stats.answered = self.stats.answered.saturating_sub(1);
        }
        let t = self.stats.by_tech.entry(w.tech).or_default();
        t.frozen += 1;
        if answered {
            t.answered = t.answered.saturating_sub(1);
        }
        self.set_outcome(w.id, Outcome::Frozen, rcv / 1024);
        if self.frozen.len() >= MAX_FROZEN && !self.frozen.contains_key(&w.host) {
            self.frozen.retain(|_, f| f.last.is_some_and(|l| now.saturating_duration_since(l) < FREEZE_KEEP));
        }
        let mut count = 0;
        if self.frozen.len() < MAX_FROZEN || self.frozen.contains_key(&w.host) {
            let f = self.frozen.entry(w.host.clone()).or_default();
            if f.last.is_some_and(|l| now.saturating_duration_since(l) >= FREEZE_KEEP) {
                *f = Frozen::default();
            }
            f.count += 1;
            f.last = Some(now);
            if !f.ips.contains(&w.dst) && f.ips.len() < MAX_IPS {
                f.ips.push(w.dst);
            }
            count = f.count;
        }
        self.flush_dns = true;
        let mut text = format!("заморозка: {} ({}) — сервер замолчал после {} КБ, приём {}", w.host, w.dst, rcv / 1024, w.tech);
        if count >= FREEZE_TO_WARP && !desync::is_video(w.tech) && self.warp_step(&w.host) {
            text.push_str(", дальше сайт пойдёт через WARP");
        } else if self.dns_alt {
            text.push_str(", попробую другой адрес сервера");
        }
        if let Some(name) = w.name {
            text.push_str(&format!(", имя в фейке {name}"));
            if self.name_stalled(&w.host, &w.dst, name, w.opened, rcv, now) {
                text.push_str(" — остановка повторилась, для этого сайта и соседних адресов попробую другое имя");
            }
        }
        if self.notes.len() < 1000 {
            self.notes.push(text);
        }
    }

    pub fn freeze_targets(&mut self, now: Instant) -> Vec<String> {
        if self.forward {
            return Vec::new();
        }
        let pick = self.frozen.iter().find(|(_, f)| !f.checked && f.last.is_some_and(|l| now.saturating_duration_since(l) < CHECK_WITHIN)).map(|(h, _)| h.clone());
        if let Some(f) = pick.as_ref().and_then(|h| self.frozen.get_mut(h)) {
            f.checked = true;
        }
        pick.into_iter().collect()
    }

    pub fn freeze_verdict(&mut self, host: &str, v: Fetch) {
        let text = match v {
            Fetch::Passed(n) => {
                self.frozen.remove(host);
                format!("проверка заморозки: {host} — скачано {} КБ без обрыва, заморозка не подтвердилась", n / 1024)
            }
            Fetch::Stalled(n) => format!("проверка заморозки: {host} — загрузка оборвалась на {} КБ, заморозка подтверждена", n / 1024),
            Fetch::Short(n) => format!("проверка заморозки: {host} — главная страница всего {} КБ, по ней не проверить", n / 1024),
            Fetch::Failed => format!("проверка заморозки: {host} — соединиться для проверки не удалось"),
        };
        if self.notes.len() < 1000 {
            self.notes.push(text);
        }
    }

    pub fn is_frozen(&self, host: &str) -> bool {
        self.frozen.contains_key(host)
    }

    fn warp_step(&mut self, host: &str) -> bool {
        if self.warp.is_none() {
            return false;
        }
        let Mode::Adaptive(list) = &self.mode else { return false };
        let Some(idx) = list.iter().position(|t| t.name == desync::WARP.name) else { return false };
        let m = self.memory.entry_or(host, Memory::default);
        m.idx = idx;
        m.streak = 0;
        true
    }

    pub fn avoid(&self, host: &str, now: Instant) -> Vec<IpAddr> {
        self.frozen
            .get(host)
            .filter(|f| f.last.is_some_and(|l| now.saturating_duration_since(l) < FREEZE_KEEP))
            .map(|f| f.ips.clone())
            .unwrap_or_default()
    }

    pub fn take_flush(&mut self) -> bool {
        std::mem::take(&mut self.flush_dns)
    }
}
