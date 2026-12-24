use super::{Engine, Key, Outcome, Pending};
use super::freeze::{FREEZE_RESEND, is_upload};
use crate::desync;
use std::time::{Duration, Instant};

pub const NONE_PASS: u32 = 32 * 1024;
pub const NONE_WAIT: Duration = Duration::from_secs(120);
const NONE_QUIET: Duration = Duration::from_secs(1);
const REQUEST_MIN: u32 = 64;
const MAX_UNSURE: usize = 4096;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Pass,
    Fail,
    Unknown,
}

pub(super) struct Unsure {
    p: Pending,
    isn: u32,
    since: Instant,
    next_seq: Option<u32>,
    sent: u64,
    asked: Option<(u32, Instant)>,
    talked: bool,
    resend_from: Option<Instant>,
    video: bool,
}

impl<A: Clone> Engine<A> {
    pub(super) fn hold_none(&mut self, key: Key, p: Pending, outcome: Outcome, now: Instant) -> Option<Pending> {
        let video = p.host.as_deref().is_some_and(crate::ws::is_server) && !desync::is_video(p.tech) && p.tech != super::PROBE;
        if outcome != Outcome::Answered || !(p.tech == desync::NONE.name || video) || p.host.is_none() || self.forward {
            return Some(p);
        }
        if p.bg && video {
            return Some(p);
        }
        if p.bg {
            self.tally(&p, outcome, ", но по одному рукопожатию «без обхода» не проверить");
            return None;
        }
        let Some(isn) = self.flows.get(&key).and_then(|f| f.srv_isn) else { return Some(p) };
        if self.unsure.len() >= MAX_UNSURE {
            return Some(p);
        }
        if let Some(f) = self.flows.get_mut(&key) {
            f.watch = None;
        }
        self.set_outcome(p.id, Outcome::Answered, 0);
        self.trace_unsure(p.id, true);
        self.unsure.insert(key, Unsure { p, isn, since: now, next_seq: None, sent: 0, asked: None, talked: false, resend_from: None, video });
        None
    }

    pub(super) fn none_out(&mut self, key: &Key, seq: u32, ack: u32, len: u32, end: bool, now: Instant) {
        let Some(u) = self.unsure.get_mut(key) else { return };
        let rcv = ack.wrapping_sub(u.isn.wrapping_add(1));
        let verdict = if (rcv as i32) >= 0 && rcv >= NONE_PASS {
            Some(Verdict::Pass)
        } else if end {
            let hello_only = !u.video && !u.talked && now.saturating_duration_since(u.since) >= NONE_QUIET;
            let unanswered = u.asked.is_some_and(|(r, t)| r == rcv && now.saturating_duration_since(t) >= NONE_QUIET);
            Some(if (hello_only || unanswered) && !is_upload(u.sent, rcv) { Verdict::Fail } else { Verdict::Unknown })
        } else if len > 1 {
            let stop = seq.wrapping_add(len);
            let fresh = u.next_seq.map_or(len, |n| stop.wrapping_sub(n));
            if fresh as i32 > 0 {
                u.next_seq = Some(stop);
                u.sent += fresh as u64;
                u.talked = true;
                u.resend_from = None;
                if len >= REQUEST_MIN {
                    u.asked = Some((rcv, now));
                }
                None
            } else if u.asked.is_some_and(|(r, _)| r == rcv) {
                let first = *u.resend_from.get_or_insert(now);
                let blame = if is_upload(u.sent, rcv) { Verdict::Unknown } else { Verdict::Fail };
                (now.saturating_duration_since(first) >= FREEZE_RESEND).then_some(blame)
            } else {
                u.resend_from = None;
                None
            }
        } else {
            None
        };
        let Some(v) = verdict else { return };
        let Some(u) = self.unsure.remove(key) else { return };
        if v != Verdict::Unknown {
            self.trace_unsure(u.p.id, false);
        }
        match v {
            Verdict::Pass => self.settle(u.p, Outcome::Answered),
            Verdict::Fail => self.settle(u.p, Outcome::Silent),
            Verdict::Unknown => self.tally(&u.p, Outcome::Answered, ""),
        }
    }

    pub(super) fn expire_unsure(&mut self, now: Instant) {
        if self.unsure.is_empty() {
            return;
        }
        let late: Vec<Key> = self.unsure.iter().filter(|(_, u)| now.saturating_duration_since(u.since) >= NONE_WAIT).map(|(k, _)| *k).collect();
        for k in late {
            if let Some(u) = self.unsure.remove(&k) {
                self.tally(&u.p, Outcome::Answered, "");
            }
        }
    }
}
