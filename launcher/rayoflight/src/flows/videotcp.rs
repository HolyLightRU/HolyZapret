use super::quicsite::{GROUP_ALIVE, GROUP_BAD, GROUP_WINDOW};
use super::{Engine, Outcome, Pending};
use std::collections::HashMap;
use std::time::Instant;

const MAX_VOTES: usize = 256;

#[derive(Default)]
pub(super) struct Votes {
    seen: HashMap<String, (bool, Instant)>,
}

impl<A: Clone> Engine<A> {
    pub(super) fn video_tcp_vote(&mut self, p: &Pending, outcome: Outcome) {
        let Some(ws) = self.ws.clone().filter(|w| w.auto) else { return };
        let Some(host) = p.host.as_deref().filter(|h| crate::ws::is_server(h)) else { return };
        if p.bg || self.forward || p.tech.starts_with("quic-") {
            return;
        }
        let on = ws.active();
        let current = if on { p.tech == ws.tech().name } else { !crate::desync::is_video(p.tech) };
        if !current {
            return;
        }
        let good = outcome == Outcome::Answered;
        if !good && self.video.alive().is_none_or(|t| p.since.saturating_duration_since(t) > GROUP_ALIVE) {
            return;
        }
        let v = &mut self.vtcp.seen;
        v.retain(|_, (_, at)| p.since.saturating_duration_since(*at) < GROUP_WINDOW);
        if v.len() >= MAX_VOTES && !v.contains_key(host) {
            return;
        }
        v.insert(host.to_string(), (good, p.since));
        let bad = v.values().filter(|(ok, _)| !ok).count();
        let fine = v.len() - bad;
        if bad < GROUP_BAD || bad <= fine * 2 {
            return;
        }
        v.clear();
        let note = if !on && ws.turn_on(p.since) {
            format!("видео YouTube: видео по TCP не загружается (серверов {bad}), включаю маленькое окно на сутки")
        } else if on && ws.next_stage(p.since) {
            format!("видео YouTube: с маленьким окном видео тоже не загружается (серверов {bad}), пробую окно без фейков")
        } else {
            return;
        };
        if self.notes.len() < 1000 {
            self.notes.push(note);
        }
    }
}
