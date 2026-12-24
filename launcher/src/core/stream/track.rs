use super::estats::{Conn, Phase, Raw, Row};
use super::meter::Meter;
use std::collections::{HashMap, HashSet, VecDeque};
use std::net::IpAddr;
use std::time::{Duration, Instant};

const PROVE: Duration = Duration::from_secs(4);
const KEEP: Duration = Duration::from_secs(8);
const MIN_BYTES: f64 = 300_000.0 / 8.0;
pub const RECONNECT: Duration = Duration::from_secs(60);

pub struct Session {
    pub started: Instant,
    pub conn: Conn,
    pub lost_at: Option<Instant>,
    pub breaks: Vec<Duration>,
    pub meter: Meter,
    pub youtube: Option<bool>,
    pub movable: bool,
    pub failed: HashSet<IpAddr>,
}

impl Session {
    pub fn live(&self) -> bool {
        self.lost_at.is_none()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    Started,
    Lost,
    Resumed,
    Ended,
}

#[derive(Default)]
pub struct Tracker {
    seen: HashMap<Conn, VecDeque<(Instant, Raw)>>,
    pub session: Option<Session>,
    pub finished: Option<Session>,
}

fn uploads(h: &VecDeque<(Instant, Raw)>) -> bool {
    let Some((now, last)) = h.back() else { return false };
    let Some((from, first)) = h.iter().rev().find(|(t, _)| now.duration_since(*t) >= PROVE) else { return false };
    let secs = now.duration_since(*from).as_secs_f64();
    let up = last.acked.saturating_sub(first.acked) as f64;
    let down = last.received.saturating_sub(first.received) as f64;
    up >= MIN_BYTES * secs && up > down * 5.0
}

impl Tracker {
    pub fn wanted(&self, rows: &[Row]) -> Vec<Conn> {
        match &self.session {
            Some(s) if s.live() => vec![s.conn],
            _ => rows.iter().filter(|r| r.phase == Phase::Open).map(|r| r.conn).collect(),
        }
    }

    fn newcomer(&mut self, now: Instant, data: &HashMap<Conn, Raw>) -> Option<(Conn, Instant)> {
        self.seen.retain(|c, _| data.contains_key(c));
        for (c, raw) in data {
            let h = self.seen.entry(*c).or_default();
            h.push_back((now, *raw));
            while h.front().is_some_and(|(t, _)| now.duration_since(*t) > KEEP) {
                h.pop_front();
            }
        }
        let best = self.seen.iter().filter(|(_, h)| uploads(h)).max_by_key(|(_, h)| h.back().map(|(_, r)| r.acked)).map(|(c, h)| (*c, h[0].0))?;
        self.seen.clear();
        Some(best)
    }

    pub fn tick(&mut self, now: Instant, rows: &[Row], data: &HashMap<Conn, Raw>) -> Option<Event> {
        let Some(s) = self.session.as_mut() else {
            let (conn, started) = self.newcomer(now, data)?;
            self.session = Some(Session { started, conn, lost_at: None, breaks: Vec::new(), meter: Meter::default(), youtube: None, movable: false, failed: HashSet::new() });
            return Some(Event::Started);
        };
        if s.live() {
            return match rows.iter().find(|r| r.conn == s.conn).map(|r| r.phase) {
                Some(Phase::Open) => {
                    if let Some(raw) = data.get(&s.conn) {
                        s.meter.push(now, *raw);
                    }
                    None
                }
                Some(Phase::Closing) => self.finish(),
                Some(Phase::Dropped) | None => {
                    s.lost_at = Some(now);
                    s.failed.insert(s.conn.remote.ip());
                    s.meter.pause();
                    Some(Event::Lost)
                }
            };
        }
        let lost = s.lost_at.unwrap_or(now);
        let started = s.started;
        if let Some((conn, _)) = self.newcomer(now, data) {
            let s = self.session.as_mut()?;
            s.conn = conn;
            s.lost_at = None;
            s.breaks.push(lost.duration_since(started));
            return Some(Event::Resumed);
        }
        if now.duration_since(lost) >= RECONNECT {
            return self.finish();
        }
        None
    }

    pub fn finish(&mut self) -> Option<Event> {
        self.seen.clear();
        self.finished = Some(self.session.take()?);
        Some(Event::Ended)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Pc {
        t: Tracker,
        now: Instant,
        rows: Vec<Row>,
        data: HashMap<Conn, Raw>,
    }

    fn conn(port: u16, last: u8) -> Conn {
        Conn { local: ([192, 168, 1, 10], port).into(), remote: ([64, 233, 164, last], 443).into() }
    }

    impl Pc {
        fn new() -> Pc {
            Pc { t: Tracker::default(), now: Instant::now(), rows: Vec::new(), data: HashMap::new() }
        }

        fn open(&mut self, c: Conn) {
            self.rows.push(Row { conn: c, phase: Phase::Open, pid: 7 });
            self.data.insert(c, Raw { rtt: 45, ..Raw::default() });
        }

        fn close(&mut self, c: Conn, phase: Option<Phase>) {
            self.data.remove(&c);
            match phase {
                Some(p) => self.rows.iter_mut().filter(|r| r.conn == c).for_each(|r| r.phase = p),
                None => self.rows.retain(|r| r.conn != c),
            }
        }

        fn run(&mut self, secs: u32, up: &[(Conn, u64, u64)]) -> Vec<Event> {
            let mut out = Vec::new();
            for _ in 0..secs {
                self.now += Duration::from_secs(1);
                for (c, sent, received) in up {
                    if let Some(r) = self.data.get_mut(c) {
                        r.acked += sent;
                        r.sent += sent;
                        r.received += received;
                        r.app_ms += 1000;
                    }
                }
                out.extend(self.t.tick(self.now, &self.rows, &self.data));
            }
            out
        }
    }

    #[test]
    fn stream_is_picked_among_other_connections() {
        let mut pc = Pc::new();
        let (api, download, stream) = (conn(50001, 1), conn(50002, 2), conn(50003, 3));
        for c in [api, download, stream] {
            pc.open(c);
        }
        let load = [(api, 900, 4000), (download, 60_000, 5_000_000), (stream, 1_000_000, 200)];
        assert!(pc.run(3, &load).is_empty(), "нескольких секунд мало");
        assert_eq!(pc.run(3, &load), [Event::Started]);
        let s = pc.t.session.as_ref().unwrap();
        assert!(s.conn == stream && s.live() && s.breaks.is_empty());
        assert_eq!(pc.t.wanted(&pc.rows), vec![stream], "дальше читаем только стрим");
        pc.run(20, &load);
        assert!((pc.t.session.as_ref().unwrap().meter.speed().unwrap() - 8.0).abs() < 0.1);
    }

    #[test]
    fn reconnect_is_a_break_of_the_same_stream() {
        let mut pc = Pc::new();
        let (first, second) = (conn(50001, 1), conn(50002, 2));
        pc.open(first);
        pc.run(60, &[(first, 1_000_000, 200)]);
        pc.close(first, None);
        assert_eq!(pc.run(1, &[]), [Event::Lost]);
        assert!(pc.t.session.as_ref().unwrap().failed.contains(&first.remote.ip()));
        pc.run(8, &[]);
        pc.open(second);
        assert_eq!(pc.run(6, &[(second, 1_000_000, 200)]), [Event::Resumed]);
        let s = pc.t.session.as_ref().unwrap();
        assert!(s.live() && s.conn == second && s.breaks.len() == 1);
        assert!((55..=62).contains(&s.breaks[0].as_secs()), "{:?}", s.breaks);
        for _ in 0..10 {
            pc.data.get_mut(&second).unwrap().resent += 20_000;
            pc.run(1, &[(second, 1_000_000, 200)]);
        }
        let loss = pc.t.session.as_ref().unwrap().meter.loss().unwrap();
        assert!((1.5..=2.3).contains(&loss), "счётчики нового соединения не смешиваются со старыми: {loss}");
    }

    #[test]
    fn biggest_upload_is_the_stream() {
        for swap in [false, true] {
            let mut pc = Pc::new();
            let (mut replay, mut stream) = (conn(50001, 1), conn(50002, 2));
            if swap {
                std::mem::swap(&mut replay, &mut stream);
            }
            pc.open(replay);
            pc.open(stream);
            assert_eq!(pc.run(6, &[(replay, 200_000, 100), (stream, 1_000_000, 200)]), [Event::Started]);
            assert!(pc.t.session.as_ref().unwrap().conn == stream);
        }
    }

    #[test]
    fn stopped_stream_ends_at_once_and_a_silent_one_after_a_minute() {
        let mut pc = Pc::new();
        let c = conn(50001, 1);
        pc.open(c);
        pc.run(10, &[(c, 1_000_000, 200)]);
        pc.close(c, Some(Phase::Closing));
        assert_eq!(pc.run(1, &[]), [Event::Ended]);
        assert!(pc.t.session.is_none() && pc.t.finished.is_some());

        let mut pc = Pc::new();
        pc.open(c);
        pc.run(10, &[(c, 1_000_000, 200)]);
        pc.close(c, Some(Phase::Dropped));
        assert_eq!(pc.run(1, &[]), [Event::Lost]);
        assert_eq!(pc.run(59, &[]), []);
        assert_eq!(pc.run(1, &[]), [Event::Ended]);
    }

    #[test]
    fn quiet_programs_never_look_like_a_stream() {
        let mut pc = Pc::new();
        let c = conn(50001, 1);
        pc.open(c);
        assert!(pc.run(60, &[(c, 20_000, 100)]).is_empty());
        assert!(pc.run(60, &[(c, 500_000, 400_000)]).is_empty(), "обмен в обе стороны");
        assert_eq!(pc.t.finish(), None);
    }
}
