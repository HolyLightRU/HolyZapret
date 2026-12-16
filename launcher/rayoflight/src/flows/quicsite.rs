use super::quicflow::ROTATION;
use super::{Engine, Memory, Outcome, Pending};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

pub const NO_QUIC: &str = "noquic:";
pub const QUIC_GROUP: &str = "quic:";
pub const VIDEO: &str = "quic:googlevideo.com";
pub const GROUP_BAD: usize = 3;
pub const GROUP_WINDOW: Duration = Duration::from_secs(600);
pub const GROUP_ALIVE: Duration = Duration::from_secs(60);
pub const GROUP_BLOCK: Duration = Duration::from_secs(6 * 3600);
pub const TRIAL_KEEP: Duration = Duration::from_secs(3600);
const MAX_VOTES: usize = 256;
const MAX_NO_QUIC: usize = 256;
const MAX_BLOCKED: usize = 1024;
const LAST: usize = ROTATION.len() - 1;

#[derive(Default)]
pub(super) struct Video {
    pub idx: usize,
    votes: HashMap<String, (bool, Instant, bool)>,
    alive: Option<Instant>,
    blocked: Option<Instant>,
    servers: HashMap<String, Instant>,
}

#[derive(Default)]
pub(super) struct NoQuic {
    saved: HashSet<String>,
    trial: Vec<String>,
    since: Option<Instant>,
}

impl Video {
    pub(super) fn alive(&self) -> Option<Instant> {
        self.alive
    }
}

pub fn is_video(host: &str) -> bool {
    host.ends_with(".googlevideo.com") || host.ends_with(".c.youtube.com")
}

fn listed<'a>(host: &str, mut sites: impl Iterator<Item = &'a String>) -> bool {
    sites.any(|s| host == s || host.strip_suffix(s.as_str()).is_some_and(|h| h.ends_with('.')))
}

impl<A: Clone> Engine<A> {
    pub fn quic_off(&self, host: &str) -> bool {
        listed(host, self.no_quic.saved.iter()) || listed(host, self.no_quic.trial.iter())
    }

    pub fn quic_try(&mut self, sites: &[String], now: Instant) -> bool {
        if self.quic.is_none() || sites.is_empty() {
            return false;
        }
        self.no_quic.trial = sites.to_vec();
        self.no_quic.since = Some(now);
        true
    }

    pub fn quic_keep(&mut self, sites: &[String]) -> bool {
        let fresh = sites.iter().filter(|s| !self.no_quic.saved.contains(*s)).count();
        if self.no_quic.saved.len() + fresh > MAX_NO_QUIC {
            return false;
        }
        self.no_quic.saved.extend(sites.iter().cloned());
        self.no_quic.trial.clear();
        self.no_quic.since = None;
        true
    }

    pub fn quic_back(&mut self, sites: &[String]) {
        if self.no_quic.trial.is_empty() || self.no_quic.trial != sites {
            self.no_quic.saved.retain(|s| !sites.contains(s));
        }
        self.no_quic.trial.retain(|s| !sites.contains(s));
    }

    pub(super) fn quic_idx(&self, host: &str) -> usize {
        let group = if is_video(host) { self.video.idx } else { 0 };
        match self.qmemory.get(host) {
            Some(m) if m.ok > 0 => m.idx.min(LAST),
            Some(m) => m.idx.min(LAST).max(group),
            None => group,
        }
    }

    pub(super) fn quic_seen_alive(&mut self, at: Instant) {
        if self.video.alive.is_none_or(|t| at > t) {
            self.video.alive = Some(at);
        }
    }

    pub(super) fn video_learn(&mut self, host: &str, p: &Pending, outcome: Outcome) {
        if !is_video(host) || self.video.idx >= LAST || ROTATION[self.video.idx].tech() != p.tech {
            return;
        }
        let good = outcome == Outcome::Answered;
        if !good && self.video.alive.is_none_or(|t| p.since.saturating_duration_since(t) > GROUP_ALIVE) {
            return;
        }
        self.video_vote(host, good, p.since, false);
    }

    pub(super) fn video_cut(&mut self, host: &str, tech: &str, at: Instant) {
        if !is_video(host) || !self.quic.as_ref().is_some_and(|c| c.mode == super::quicflow::QuicMode::Adaptive) {
            return;
        }
        if let Some(m) = self.qmemory.get_mut(host) {
            m.ok = m.ok.saturating_sub(1);
        }
        if self.video.idx >= LAST || ROTATION[self.video.idx].tech() != tech {
            return;
        }
        self.video_vote(host, false, at, true);
    }

    fn video_vote(&mut self, host: &str, good: bool, at: Instant, cut: bool) {
        let v = &mut self.video;
        v.votes.retain(|_, (_, t, _)| at.saturating_duration_since(*t) < GROUP_WINDOW);
        if v.votes.len() >= MAX_VOTES && !v.votes.contains_key(host) {
            return;
        }
        if good && v.votes.get(host).is_some_and(|(_, _, was_cut)| *was_cut) {
            return;
        }
        v.votes.insert(host.to_string(), (good, at, cut));
        let bad = v.votes.values().filter(|(ok, _, _)| !ok).count();
        let fine = v.votes.len() - bad;
        if bad < GROUP_BAD || bad <= fine * 2 {
            return;
        }
        v.idx += 1;
        v.votes.clear();
        v.blocked = (v.idx == LAST).then_some(at);
        let to = ROTATION[v.idx].tech();
        if self.notes.len() < 1000 {
            let why = if cut { "обрывают видео после первых данных" } else { "не отвечают" };
            self.notes.push(format!("QUIC: серверы видео YouTube {why} (серверов {bad}), для новых серверов теперь {to}"));
        }
    }

    pub(super) fn video_server_blocked(&mut self, host: &str, at: Instant) {
        if is_video(host) && (self.video.servers.len() < MAX_BLOCKED || self.video.servers.contains_key(host)) {
            self.video.servers.insert(host.to_string(), at);
        }
    }

    pub(super) fn expire_quic_sites(&mut self, now: Instant) {
        let due: Vec<String> = self.video.servers.iter().filter(|(_, t)| now.saturating_duration_since(**t) >= GROUP_BLOCK).map(|(h, _)| h.clone()).collect();
        for h in due {
            self.video.servers.remove(&h);
            if let Some(m) = self.qmemory.get_mut(&h).filter(|m| m.idx >= LAST) {
                m.idx = 0;
                m.streak = 0;
            }
        }
        if self.video.blocked.is_some_and(|t| now.saturating_duration_since(t) >= GROUP_BLOCK) {
            self.video.idx = 0;
            self.video.blocked = None;
            self.video.votes.clear();
        }
        if self.no_quic.since.is_some_and(|t| now.saturating_duration_since(t) >= TRIAL_KEEP) {
            self.no_quic.trial.clear();
            self.no_quic.since = None;
        }
    }

    pub(super) fn quic_site_lines(&self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        if self.video.idx > 0 && self.video.idx < LAST {
            out.push((VIDEO.to_string(), format!("{}\t0\t0", ROTATION[self.video.idx].tech())));
        }
        let mut sites: Vec<&String> = self.no_quic.saved.iter().collect();
        sites.sort();
        out.extend(sites.into_iter().map(|s| (format!("{NO_QUIC}{s}"), format!("{}\t0\t0", ROTATION[LAST].tech()))));
        out
    }

    pub(super) fn quic_site_load(&mut self, host: &str, tech: &str) -> bool {
        if let Some(site) = host.strip_prefix(NO_QUIC) {
            if self.no_quic.saved.len() < MAX_NO_QUIC && !site.is_empty() {
                self.no_quic.saved.insert(site.to_string());
            }
            return true;
        }
        if host.starts_with(QUIC_GROUP) {
            let idx = ROTATION.iter().position(|m| m.tech() == tech).filter(|i| *i < LAST);
            if let (VIDEO, Some(i)) = (host, idx) {
                self.video.idx = i;
            }
            return true;
        }
        false
    }

    pub(super) fn join_group(&self, host: &str, m: &Memory) -> Option<usize> {
        let idx = self.quic_idx(host);
        (m.ok == 0 && idx > m.idx && idx < LAST).then_some(idx)
    }
}
