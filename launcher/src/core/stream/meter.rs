use super::estats::Raw;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

const SPEED: Duration = Duration::from_secs(6);
const LIMITS: Duration = Duration::from_secs(10);
const LOSS: Duration = Duration::from_secs(30);
const KEEP: Duration = Duration::from_secs(40);
const SETTLE: Duration = Duration::from_secs(8);
const WORSE: Duration = Duration::from_secs(5);
const BETTER: Duration = Duration::from_secs(8);
const IDLE_PC: Duration = Duration::from_secs(20);
const AFTERMATH: Duration = Duration::from_secs(180);
const LOCAL_RTT: u32 = 2;
const MINUTE: Duration = Duration::from_secs(60);
pub const BARS: usize = 30;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cause {
    Road,
    Server,
    Computer,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Bar {
    pub mbit: f32,
    pub bad: bool,
}

#[derive(Clone, Copy, Debug, Default)]
struct Sum {
    mbit: f64,
    n: u32,
    bad: u32,
}

#[derive(Default)]
pub struct Meter {
    points: VecDeque<(Instant, Raw)>,
    opened: Option<Instant>,
    usual: f64,
    bad: Option<Cause>,
    leaning: Option<(Option<Cause>, Instant)>,
    trouble: Option<Instant>,
    low: Sum,
    all: Sum,
    lost: (u64, u64),
    bars: Vec<Bar>,
    minute: Option<(Instant, Sum)>,
}

struct Shares {
    app: f64,
    road: f64,
    server: f64,
}

impl Meter {
    fn span(&self, back: Duration) -> Option<(f64, Raw, Raw)> {
        let (now, last) = *self.points.back()?;
        let (from, first) = *self.points.iter().find(|(t, _)| now.duration_since(*t) <= back)?;
        let secs = now.duration_since(from).as_secs_f64();
        (secs >= 1.5).then_some((secs, first, last))
    }

    pub fn speed(&self) -> Option<f64> {
        let (secs, a, b) = self.span(SPEED)?;
        Some(b.acked.saturating_sub(a.acked) as f64 * 8.0 / secs / 1e6)
    }

    pub fn loss(&self) -> Option<f64> {
        let (_, a, b) = self.span(LOSS)?;
        let sent = b.sent.saturating_sub(a.sent);
        (!self.local()).then(|| if sent == 0 { 0.0 } else { (b.resent.saturating_sub(a.resent) as f64 * 100.0 / sent as f64).min(100.0) })
    }

    pub fn rtt(&self) -> Option<u32> {
        self.points.back().map(|(_, r)| r.rtt).filter(|r| *r > LOCAL_RTT)
    }

    pub fn local(&self) -> bool {
        self.span(LOSS).is_some_and(|(_, a, b)| b.sent > a.sent && b.rtt <= LOCAL_RTT)
    }

    pub fn usual(&self) -> Option<f64> {
        (self.usual > 0.0).then_some(self.usual)
    }

    pub fn cause(&self) -> Option<Cause> {
        self.bad
    }

    pub fn average(&self) -> Option<f64> {
        (self.all.n > 0).then(|| self.all.mbit / self.all.n as f64)
    }

    pub fn total_loss(&self) -> Option<f64> {
        let (resent, sent) = self.lost;
        (sent > 0).then(|| (resent as f64 * 100.0 / sent as f64).min(100.0))
    }

    pub fn bars(&self) -> Vec<Bar> {
        let now = self.minute.filter(|(_, s)| s.n > 0).map(|(_, s)| bar(&s));
        let all: Vec<Bar> = self.bars.iter().copied().chain(now).collect();
        all[all.len().saturating_sub(BARS)..].to_vec()
    }

    pub fn advice(&self) -> Option<u32> {
        if self.bad != Some(Cause::Road) || self.low.n < 5 {
            return None;
        }
        Some(kbit_for(self.low.mbit / self.low.n as f64))
    }

    fn shares(&self) -> Shares {
        let Some((_, a, b)) = self.span(LIMITS) else { return Shares { app: 1.0, road: 0.0, server: 0.0 } };
        let (app, road, server) = (b.app_ms.saturating_sub(a.app_ms), b.road_ms.saturating_sub(a.road_ms), b.server_ms.saturating_sub(a.server_ms));
        let all = (app + road + server) as f64;
        if all <= 0.0 {
            return Shares { app: 1.0, road: 0.0, server: 0.0 };
        }
        Shares { app: app as f64 / all, road: road as f64 / all, server: server as f64 / all }
    }

    fn verdict(&self, now: Instant, speed: f64) -> Option<Cause> {
        let s = self.shares();
        let queue = self.points.back().map_or(0, |(_, r)| r.queue) as f64;
        let rate = self.usual.max(speed) * 1e6 / 8.0;
        let short = self.usual > 0.0 && speed < self.usual * 0.85;
        let piled = rate > 0.0 && queue > rate * 0.5;
        if (short || piled) && s.server >= 0.5 {
            return Some(Cause::Server);
        }
        if (short || piled) && s.road >= 0.5 {
            return Some(Cause::Road);
        }
        let clean = self.loss().is_none_or(|l| l < 0.3) && self.trouble.is_none_or(|t| now.duration_since(t) > AFTERMATH);
        (self.usual > 0.0 && speed < self.usual * 0.5 && s.app >= 0.9 && !piled && clean).then_some(Cause::Computer)
    }

    fn lean(&mut self, now: Instant, seen: Option<Cause>) {
        if seen == self.bad {
            self.leaning = None;
            return;
        }
        let since = match self.leaning {
            Some((c, t)) if c == seen => t,
            _ => {
                self.leaning = Some((seen, now));
                now
            }
        };
        let wait = match seen {
            None => BETTER,
            Some(Cause::Computer) => IDLE_PC,
            Some(_) => WORSE,
        };
        if now.duration_since(since) >= wait {
            self.bad = seen;
            self.leaning = None;
            self.low = Sum::default();
        }
    }

    pub fn push(&mut self, now: Instant, raw: Raw) {
        let opened = *self.opened.get_or_insert(now);
        if let Some((_, last)) = self.points.back() {
            self.lost.0 += raw.resent.saturating_sub(last.resent);
            self.lost.1 += raw.sent.saturating_sub(last.sent);
        }
        self.points.push_back((now, raw));
        while self.points.front().is_some_and(|(t, _)| now.duration_since(*t) > KEEP) {
            self.points.pop_front();
        }
        let Some(speed) = self.speed() else { return };
        if now.duration_since(opened) >= SETTLE {
            let seen = self.verdict(now, speed);
            self.lean(now, seen);
            self.learn(speed, seen);
        }
        if matches!(self.bad, Some(Cause::Road | Cause::Server)) {
            self.trouble = Some(now);
        }
        let bad = self.bad.is_some();
        if bad {
            self.low.mbit += speed;
            self.low.n += 1;
        }
        self.all.mbit += speed;
        self.all.n += 1;
        let (from, sum) = self.minute.get_or_insert((now, Sum::default()));
        sum.mbit += speed;
        sum.n += 1;
        sum.bad += bad as u32;
        if now.duration_since(*from) >= MINUTE {
            let done = bar(sum);
            self.minute = Some((now, Sum::default()));
            self.bars.push(done);
            if self.bars.len() > BARS {
                self.bars.remove(0);
            }
        }
    }

    fn learn(&mut self, speed: f64, seen: Option<Cause>) {
        if self.usual <= 0.0 {
            if seen.is_none() {
                self.usual = speed;
            }
            return;
        }
        if matches!(seen, Some(Cause::Road | Cause::Server)) || matches!(self.bad, Some(Cause::Road | Cause::Server)) {
            return;
        }
        let step = if speed < self.usual * 0.7 { 0.002 } else { 0.02 };
        self.usual += (speed - self.usual) * step;
    }

    pub fn pause(&mut self) {
        self.points.clear();
        self.opened = None;
        self.bad = None;
        self.leaning = None;
    }
}

fn bar(s: &Sum) -> Bar {
    Bar { mbit: (s.mbit / s.n.max(1) as f64) as f32, bad: s.bad * 3 >= s.n && s.bad > 0 }
}

pub fn kbit_for(mbit: f64) -> u32 {
    let k = (mbit * 1000.0 * 0.9 - 160.0).max(1000.0) as u32;
    (k / 500 * 500).max(1000)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Net {
        meter: Meter,
        raw: Raw,
        now: Instant,
    }

    impl Net {
        fn new() -> Net {
            Net { meter: Meter::default(), raw: Raw { rtt: 45, ..Raw::default() }, now: Instant::now() }
        }

        fn run(&mut self, secs: u32, mbit: f64, loss: f64, limit: Cause, queue: u64) {
            for _ in 0..secs {
                self.now += Duration::from_secs(1);
                let bytes = (mbit * 1e6 / 8.0) as u64;
                self.raw.acked += bytes;
                self.raw.resent += (bytes as f64 * loss / 100.0) as u64;
                self.raw.sent += bytes + (bytes as f64 * loss / 100.0) as u64;
                match limit {
                    Cause::Road => self.raw.road_ms += 1000,
                    Cause::Server => self.raw.server_ms += 1000,
                    Cause::Computer => self.raw.app_ms += 1000,
                }
                self.raw.queue = queue;
                self.meter.push(self.now, self.raw);
            }
        }
    }

    #[test]
    fn steady_stream_is_fine_and_shows_its_numbers() {
        let mut n = Net::new();
        n.run(130, 8.1, 0.1, Cause::Computer, 0);
        let m = &n.meter;
        assert!((m.speed().unwrap() - 8.1).abs() < 0.05 && (m.usual().unwrap() - 8.1).abs() < 0.05);
        assert!((m.loss().unwrap() - 0.1).abs() < 0.02 && m.rtt() == Some(45) && !m.local());
        assert_eq!((m.cause(), m.advice()), (None, None));
        let bars = m.bars();
        assert_eq!(bars.len(), 3);
        assert!(bars.iter().all(|b| !b.bad && (b.mbit - 8.1).abs() < 0.1));
    }

    #[test]
    fn lost_packets_blame_the_road_and_advise_a_bitrate() {
        let mut n = Net::new();
        n.run(60, 8.0, 0.1, Cause::Computer, 0);
        n.run(7, 5.2, 2.4, Cause::Road, 900_000);
        assert_eq!(n.meter.cause(), None, "короткая просадка ещё не беда");
        n.run(20, 5.2, 2.4, Cause::Road, 900_000);
        assert_eq!(n.meter.cause(), Some(Cause::Road));
        assert_eq!(n.meter.advice(), Some(4500));
        assert!((n.meter.usual().unwrap() - 8.0).abs() < 0.3, "обычный битрейт не забывается: {:?}", n.meter.usual());
        assert!(n.meter.bars().last().unwrap().bad);
        n.run(5, 8.0, 0.0, Cause::Computer, 0);
        assert_eq!(n.meter.cause(), Some(Cause::Road), "сразу не успокаиваемся");
        n.run(20, 8.0, 0.0, Cause::Computer, 0);
        assert_eq!((n.meter.cause(), n.meter.advice()), (None, None));
    }

    #[test]
    fn long_trouble_keeps_the_usual_bitrate_and_the_next_one_gets_its_own_advice() {
        let mut n = Net::new();
        n.run(60, 8.0, 0.0, Cause::Computer, 0);
        n.run(600, 5.2, 2.4, Cause::Road, 900_000);
        assert!((n.meter.usual().unwrap() - 8.0).abs() < 0.3, "{:?}", n.meter.usual());
        n.run(60, 8.0, 0.0, Cause::Computer, 0);
        assert_eq!(n.meter.cause(), None);
        n.run(30, 3.0, 2.4, Cause::Road, 900_000);
        assert_eq!(n.meter.advice(), Some(2500));
    }

    #[test]
    fn slower_sending_without_a_queue_is_a_trouble_too() {
        let mut n = Net::new();
        n.run(60, 8.0, 0.0, Cause::Computer, 0);
        n.run(20, 5.0, 1.0, Cause::Road, 0);
        assert_eq!(n.meter.cause(), Some(Cause::Road));
    }

    #[test]
    fn computer_is_not_blamed_while_packets_are_lost() {
        let mut n = Net::new();
        n.run(60, 8.0, 0.0, Cause::Computer, 0);
        n.run(60, 2.0, 1.0, Cause::Computer, 0);
        assert_eq!(n.meter.cause(), None);
    }

    #[test]
    fn short_trouble_does_not_paint_the_whole_minute() {
        let mut n = Net::new();
        n.run(60, 8.0, 0.0, Cause::Computer, 0);
        n.run(12, 5.2, 2.4, Cause::Road, 900_000);
        assert_eq!(n.meter.cause(), Some(Cause::Road));
        n.run(70, 8.0, 0.0, Cause::Computer, 0);
        assert!(n.meter.bars().iter().all(|b| !b.bad), "{:?}", n.meter.bars());
    }

    #[test]
    fn first_seconds_do_not_decide_what_is_usual() {
        let mut n = Net::new();
        n.run(3, 1.0, 0.0, Cause::Computer, 0);
        n.run(20, 8.0, 0.0, Cause::Computer, 0);
        assert!(n.meter.usual().unwrap() > 6.5, "{:?}", n.meter.usual());
    }

    #[test]
    fn losses_are_summed_over_the_whole_stream() {
        let mut n = Net::new();
        assert_eq!(n.meter.total_loss(), None);
        n.run(60, 8.0, 1.0, Cause::Computer, 0);
        n.meter.pause();
        n.raw = Raw { rtt: 45, ..Raw::default() };
        n.run(60, 8.0, 3.0, Cause::Computer, 0);
        assert!((n.meter.total_loss().unwrap() - 2.0).abs() < 0.1, "{:?}", n.meter.total_loss());
    }

    #[test]
    fn weak_channel_is_noticed_from_the_very_start() {
        let mut n = Net::new();
        n.run(25, 5.0, 0.4, Cause::Road, 1_000_000);
        assert_eq!(n.meter.cause(), Some(Cause::Road));
        assert_eq!(n.meter.usual(), None, "обычного битрейта ещё не было");
        assert_eq!(n.meter.advice(), Some(4000));
    }

    #[test]
    fn slow_server_and_slow_computer_are_told_apart() {
        let mut n = Net::new();
        n.run(60, 8.0, 0.0, Cause::Computer, 0);
        n.run(20, 3.0, 0.0, Cause::Server, 1_000_000);
        assert_eq!((n.meter.cause(), n.meter.advice()), (Some(Cause::Server), None));

        let mut n = Net::new();
        n.run(60, 8.0, 0.0, Cause::Computer, 0);
        n.run(15, 2.0, 0.0, Cause::Computer, 0);
        assert_eq!(n.meter.cause(), None, "тихая сцена бывает и сама по себе");
        n.run(25, 2.0, 0.0, Cause::Computer, 0);
        assert_eq!(n.meter.cause(), Some(Cause::Computer));
    }

    #[test]
    fn obs_lowering_its_bitrate_after_losses_is_not_a_slow_computer() {
        let mut n = Net::new();
        n.run(60, 8.0, 0.0, Cause::Computer, 0);
        n.run(20, 3.0, 2.0, Cause::Road, 900_000);
        assert_eq!(n.meter.cause(), Some(Cause::Road));
        n.run(60, 3.0, 0.0, Cause::Computer, 0);
        assert_eq!(n.meter.cause(), None);
    }

    #[test]
    fn local_tunnel_hides_losses_but_not_speed() {
        let mut n = Net::new();
        n.raw.rtt = 0;
        n.run(30, 6.0, 0.0, Cause::Computer, 0);
        assert!(n.meter.local() && n.meter.loss().is_none() && n.meter.rtt().is_none());
        assert!((n.meter.speed().unwrap() - 6.0).abs() < 0.05);
    }

    #[test]
    fn new_connection_starts_counting_from_zero_but_remembers_the_usual() {
        let mut n = Net::new();
        n.run(60, 8.0, 0.0, Cause::Computer, 0);
        n.meter.pause();
        assert_eq!(n.meter.speed(), None);
        n.raw = Raw { rtt: 45, ..Raw::default() };
        n.run(3, 8.0, 0.0, Cause::Computer, 0);
        assert!((n.meter.speed().unwrap() - 8.0).abs() < 0.05);
        assert!((n.meter.usual().unwrap() - 8.0).abs() < 0.1);
        assert!((n.meter.average().unwrap() - 8.0).abs() < 0.1);
    }

    #[test]
    fn advised_bitrate_leaves_room() {
        assert_eq!([12.0, 8.0, 5.2, 2.5, 0.3].map(kbit_for), [10500, 7000, 4500, 2000, 1000]);
    }
}
