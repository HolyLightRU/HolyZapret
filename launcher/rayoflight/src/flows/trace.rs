use super::quicflow::ROTATION;
use super::{Engine, MAX_MEMORY, Memory, Mode, Outcome};
use crate::procs::Owner;
use std::time::{Duration, Instant};

pub const TRACE_MAX: Duration = Duration::from_secs(600);
pub const TRACE_TAIL: Duration = Duration::from_secs(5);
const EVENTS: usize = 4000;
const DNS_EVENTS: usize = 200;

struct Event {
    id: u64,
    host: Option<String>,
    known: bool,
    tech: Option<&'static str>,
    handled: bool,
    why: &'static str,
    outcome: Option<Outcome>,
    kb: u32,
    unsure: bool,
}

pub(super) struct Trace {
    token: String,
    app: String,
    started: Instant,
    closing: Option<Instant>,
    events: Vec<Event>,
    dns: Vec<(String, &'static str)>,
    lost: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TraceRow {
    pub host: Option<String>,
    pub known: bool,
    pub kind: &'static str,
    pub total: u32,
    pub answered: u32,
    pub bad: u32,
    pub bad_now: u32,
    pub frozen: u32,
    pub unsure: u32,
    pub kb: u32,
    pub handled: bool,
    pub why: &'static str,
    pub tech: Option<&'static str>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TraceView {
    pub token: String,
    pub done: bool,
    pub secs: u64,
    pub lost: u64,
    pub rows: Vec<TraceRow>,
    pub dns: Vec<(String, &'static str)>,
}

fn kind_of(tech: Option<&str>) -> &'static str {
    match tech {
        Some(t) if t.starts_with("quic-") => "quic",
        Some(t) if t.starts_with("udp-") => "udp",
        _ => "tcp",
    }
}

impl<A: Clone> Engine<A> {
    pub fn trace_start(&mut self, token: &str, app: &str, now: Instant) {
        self.trace = Some(Trace { token: token.into(), app: app.into(), started: now, closing: None, events: Vec::new(), dns: Vec::new(), lost: 0 });
    }

    pub fn trace_stop(&mut self, token: &str, now: Instant) {
        if let Some(t) = self.trace.as_mut().filter(|t| t.token == token) {
            t.closing.get_or_insert(now);
        }
    }

    pub fn trace_cancel(&mut self, token: &str) {
        if self.trace.as_ref().is_some_and(|t| t.token == token) {
            self.trace = None;
        }
    }

    pub fn trace_dns(&mut self, host: &str, what: &'static str) {
        let Some(t) = self.trace.as_mut().filter(|t| t.closing.is_none()) else { return };
        if let Some(d) = t.dns.iter_mut().find(|d| d.0 == host) {
            d.1 = what;
        } else if t.dns.len() < DNS_EVENTS {
            t.dns.push((host.to_string(), what));
        } else {
            t.lost += 1;
        }
    }

    pub(super) fn trace_note(&mut self, id: u64, host: &Option<String>, owner: &Option<Owner>, handled: bool, why: &'static str, tech: Option<&'static str>) {
        let Some(t) = self.trace.as_mut().filter(|t| t.closing.is_none()) else { return };
        let name = owner.as_ref().and_then(|o| o.name.as_deref());
        if name.is_some_and(|n| !n.eq_ignore_ascii_case(&t.app)) {
            return;
        }
        if t.events.len() >= EVENTS {
            t.lost += 1;
            return;
        }
        t.events.push(Event { id, host: host.clone(), known: name.is_some(), tech, handled, why, outcome: None, kb: 0, unsure: false });
    }

    pub(super) fn set_outcome(&mut self, id: u64, outcome: Outcome, kb: u32) {
        if let Some(d) = self.recent.iter_mut().rev().find(|d| d.id == id) {
            d.outcome = Some(outcome);
        }
        if let Some(e) = self.trace.as_mut().and_then(|t| t.events.iter_mut().rev().find(|e| e.id == id)) {
            e.outcome = Some(outcome);
            e.kb = e.kb.max(kb);
        }
    }

    pub(super) fn trace_unsure(&mut self, id: u64, unsure: bool) {
        if let Some(e) = self.trace.as_mut().and_then(|t| t.events.iter_mut().rev().find(|e| e.id == id)) {
            e.unsure = unsure;
        }
    }

    pub fn trace_view(&mut self, now: Instant) -> Option<TraceView> {
        let t = self.trace.as_mut()?;
        if now.saturating_duration_since(t.started) >= TRACE_MAX {
            t.closing.get_or_insert(now);
        }
        let t = self.trace.as_ref()?;
        let done = t.closing.is_some_and(|c| now.saturating_duration_since(c) >= TRACE_TAIL);
        let mut rows: Vec<TraceRow> = Vec::new();
        let mut at: std::collections::HashMap<(Option<&str>, bool, &str), usize> = std::collections::HashMap::new();
        for e in &t.events {
            let kind = kind_of(e.tech);
            let i = *at.entry((e.host.as_deref(), e.known, kind)).or_insert_with(|| {
                rows.push(TraceRow { host: e.host.clone(), known: e.known, kind, ..Default::default() });
                rows.len() - 1
            });
            let r = &mut rows[i];
            if r.tech != e.tech {
                r.bad_now = 0;
            }
            r.total += 1;
            r.handled = e.handled;
            r.why = e.why;
            r.tech = e.tech;
            r.kb = r.kb.max(e.kb);
            match e.outcome {
                Some(Outcome::Answered) => r.answered += 1,
                Some(Outcome::Reset | Outcome::Silent) => {
                    r.bad += 1;
                    r.bad_now += 1;
                }
                Some(Outcome::Frozen) => r.frozen += 1,
                None => {}
            }
            r.unsure += e.unsure as u32;
        }
        let view = TraceView { token: t.token.clone(), done, secs: now.saturating_duration_since(t.started).as_secs(), lost: t.lost, rows, dns: t.dns.clone() };
        if done {
            self.trace = None;
        }
        Some(view)
    }

    pub fn retry_site(&mut self, host: &str, tech: &str) -> Option<(&'static str, &'static str)> {
        if tech.starts_with("quic-") {
            return self.retry_quic(host, tech);
        }
        let Mode::Adaptive(list) = &self.mode else { return None };
        let list = list.clone();
        let cur = list.iter().position(|t| t.name == tech)?;
        if let Some(m) = self.memory.get(host).filter(|m| m.idx % list.len() != cur) {
            return Some((list[cur].name, list[m.idx % list.len()].name));
        }
        if self.burned.len() >= MAX_MEMORY && !self.burned.contains_key(host) {
            self.burned.clear();
        }
        let b = self.burned.entry(host.to_string()).or_default();
        if !b.contains(&list[cur].name) {
            b.push(list[cur].name);
        }
        if b.len() >= list.len() {
            *b = vec![list[cur].name];
        }
        let next = self.next_idx(host, cur, &list);
        self.memory.insert(host, Memory { idx: next, ..Default::default() });
        self.site_names.remove(host);
        self.tried_names.remove(host);
        self.names.forget(host);
        Some((list[cur].name, list[next].name))
    }

    fn retry_quic(&mut self, host: &str, tech: &str) -> Option<(&'static str, &'static str)> {
        let cur = ROTATION.iter().position(|m| m.tech() == tech).filter(|_| self.quic_adaptive())?;
        let last = ROTATION.len() - 1;
        let at = self.quic_idx(host);
        if at != cur && (at > 0 || self.qmemory.get(host).is_some()) {
            return Some((ROTATION[cur].tech(), ROTATION[at].tech()));
        }
        if cur == last {
            return None;
        }
        self.qmemory.insert(host, Memory { idx: cur + 1, ..Default::default() });
        Some((ROTATION[cur].tech(), ROTATION[cur + 1].tech()))
    }
}
