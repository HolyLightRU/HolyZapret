use std::io::Read;
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::time::{Duration, Instant};

pub const WANT: u64 = 256 * 1024;
pub const ENOUGH: u64 = 64_000;
pub const FIRST: Duration = Duration::from_secs(6);
pub const STALL: Duration = Duration::from_secs(3);
pub const SLOW: Duration = Duration::from_secs(6);
pub const LIMIT: Duration = Duration::from_secs(12);
const HEAD_MAX: usize = 64 * 1024;
const NO_ANSWER: i32 = 28;
const TRIES: usize = 3;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Volume {
    #[default]
    None,
    Full(u64),
    Slow(u64),
    Short(u64),
    Crawl(u64),
    Stalled(u64, u64),
    Mixed,
}

impl Volume {
    pub fn unproven(&self) -> bool {
        matches!(self, Volume::Short(_) | Volume::Crawl(_) | Volume::Mixed)
    }

    pub fn text(&self) -> Option<String> {
        let kb = |n: &u64| n.div_ceil(1024);
        Some(match self {
            Volume::None | Volume::Full(_) => return None,
            Volume::Slow(n) => format!("медленно, но загрузка шла ({} КБ)", kb(n)),
            Volume::Short(n) => format!("объём не проверен: ответ всего {} КБ", kb(n)),
            Volume::Crawl(n) => format!("объём не проверен: слишком медленно, {} КБ за {} с", kb(n), LIMIT.as_secs()),
            Volume::Stalled(a, b) if kb(a) == kb(b) => format!("загрузка дважды остановилась на {} КБ", kb(a)),
            Volume::Stalled(a, b) => format!("загрузка дважды остановилась: {} и {} КБ", kb(a), kb(b)),
            Volume::Mixed => "объём не проверен: попытки дали разный результат".into(),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Full(u64),
    Slow(u64),
    Short(u64),
    Crawl(u64),
    Stalled(u64),
    Dead,
}

#[derive(Clone, Copy, Debug)]
pub struct Run {
    pub step: Step,
    pub code: u32,
    pub exit: i32,
    pub ms: u32,
}

#[derive(Default)]
struct Head {
    buf: Vec<u8>,
    code: u32,
    done: bool,
}

impl Head {
    fn push(&mut self, data: &[u8]) -> u64 {
        if self.done {
            return data.len() as u64;
        }
        self.buf.extend_from_slice(data);
        loop {
            if self.code > 0 && !self.more() {
                return if self.done { self.rest() } else { 0 };
            }
            let Some(end) = self.buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                if self.buf.len() > HEAD_MAX {
                    self.done = true;
                    return self.rest();
                }
                return 0;
            };
            let code = status(&self.buf[..end]);
            self.buf.drain(..end + 4);
            self.code = code;
            if !(100..200).contains(&code) && !(300..400).contains(&code) {
                self.done = true;
                return self.rest();
            }
        }
    }

    fn more(&mut self) -> bool {
        const MARK: &[u8] = b"HTTP/";
        let n = self.buf.len().min(MARK.len());
        if self.buf[..n] != MARK[..n] {
            self.done = true;
            return false;
        }
        n == MARK.len()
    }

    fn rest(&mut self) -> u64 {
        std::mem::take(&mut self.buf).len() as u64
    }
}

fn status(head: &[u8]) -> u32 {
    let line = head.split(|b| *b == b'\r').next().unwrap_or(&[]);
    let text = String::from_utf8_lossy(line);
    text.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0)
}

#[derive(Default)]
pub struct Meter {
    head: Head,
    got: u64,
    last: Duration,
}

impl Meter {
    pub fn push(&mut self, data: &[u8], at: Duration) -> Option<Step> {
        let n = self.head.push(data);
        if n > 0 {
            self.got += n;
            self.last = at;
        }
        (self.got >= WANT).then_some(Step::Full(self.got))
    }

    pub fn poll(&self, at: Duration) -> Option<Step> {
        if self.got == 0 {
            return (at >= FIRST).then_some(Step::Dead);
        }
        if at.saturating_sub(self.last) >= STALL {
            return Some(Step::Stalled(self.got));
        }
        if at >= SLOW && self.got >= ENOUGH {
            return Some(Step::Slow(self.got));
        }
        (at >= LIMIT).then_some(Step::Crawl(self.got))
    }

    pub fn finish(&self, exit: i32) -> Step {
        match (exit, self.got) {
            (0, n) if n >= ENOUGH => Step::Full(n),
            (0, n) if self.head.code > 0 => Step::Short(n),
            (0, _) => Step::Dead,
            (_, 0) => Step::Dead,
            (_, n) => Step::Stalled(n),
        }
    }

    pub fn code(&self) -> u32 {
        self.head.code
    }
}

pub fn download(url: &str) -> Run {
    let dead = Run { step: Step::Dead, code: 0, exit: -1, ms: 0 };
    let range = format!("0-{}", WANT - 1);
    let start = Instant::now();
    let child = Command::new(crate::core::system_tool("curl.exe"))
        .args(["-s", "-N", "-i", "-L", "-A", "Mozilla/5.0 (Windows NT 10.0; Win64; x64)", "-m", "20", "--range", &range, url])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
    let Ok(mut child) = child else { return dead };
    let Some(mut out) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return dead;
    };
    let (tx, rx) = channel::<Vec<u8>>();
    let reader = std::thread::spawn(move || {
        let mut buf = [0u8; 16 * 1024];
        while let Ok(n) = out.read(&mut buf) {
            if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    let mut meter = Meter::default();
    let mut stopped = None;
    let mut ended = false;
    while stopped.is_none() && !ended {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(data) => stopped = meter.push(&data, start.elapsed()),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => ended = true,
        }
        if stopped.is_none() && !ended {
            stopped = meter.poll(start.elapsed());
        }
    }
    let ms = start.elapsed().as_millis() as u32;
    if stopped.is_some() {
        let _ = child.kill();
    }
    let exit = child.wait().ok().and_then(|s| s.code()).unwrap_or(-1);
    drop(rx);
    let _ = reader.join();
    let exit = match stopped {
        Some(Step::Full(_) | Step::Slow(_)) => 0,
        Some(_) => NO_ANSWER,
        None => exit,
    };
    Run { step: stopped.unwrap_or_else(|| meter.finish(exit)), code: meter.code(), exit, ms }
}

pub fn settle(mut run: impl FnMut() -> Run) -> (Run, Volume) {
    let mut stalls: Vec<u64> = Vec::new();
    let (mut dead, mut good) = (0, 0);
    for _ in 0..TRIES {
        let r = run();
        let volume = match r.step {
            Step::Stalled(n) => {
                if let Some(first) = stalls.first() {
                    return (r, Volume::Stalled(*first, n));
                }
                stalls.push(n);
                continue;
            }
            Step::Dead => {
                dead += 1;
                if dead == 2 && stalls.is_empty() {
                    return (r, Volume::None);
                }
                continue;
            }
            Step::Full(n) => Volume::Full(n),
            Step::Slow(n) => Volume::Slow(n),
            Step::Short(n) => Volume::Short(n),
            Step::Crawl(n) => Volume::Crawl(n),
        };
        good += 1;
        if stalls.is_empty() || good == 2 {
            return (r, volume);
        }
    }
    (Run { step: Step::Dead, code: 0, exit: NO_ANSWER, ms: 0 }, Volume::Mixed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(n: u64) -> Duration {
        Duration::from_millis(n * 100)
    }

    fn body(m: &mut Meter, n: usize, at: Duration) -> Option<Step> {
        m.push(&vec![b'x'; n], at)
    }

    fn started() -> Meter {
        let mut m = Meter::default();
        assert_eq!(m.push(b"HTTP/1.1 206 Partial Content\r\nA: b\r\n\r\n", s(2)), None);
        m
    }

    #[test]
    fn slow_download_is_told_apart_from_a_stopped_one() {
        for kb in [4, 17, 24, 27, 33, 100, 200] {
            let mut m = started();
            body(&mut m, kb * 1024, s(5));
            assert_eq!(m.poll(s(34)), None, "{kb} КБ: ещё рано");
            assert_eq!(m.poll(s(35)), Some(Step::Stalled(kb as u64 * 1024)), "{kb} КБ и тишина — остановка");
        }
        let mut slow = started();
        for t in 1..=12 {
            assert_eq!(slow.poll(s(t * 5 - 1)), None);
            body(&mut slow, 6800, s(t * 5));
        }
        assert_eq!(slow.poll(s(60)), Some(Step::Slow(81_600)), "медленная, но растущая загрузка — не остановка");
        let mut crawl = started();
        for t in 1..=12 {
            body(&mut crawl, 1000, s(t * 10));
            assert_eq!(crawl.poll(s(t * 10)), (t == 12).then_some(Step::Crawl(12_000)), "{t}");
        }
        let mut fast = started();
        assert_eq!(body(&mut fast, WANT as usize, s(9)), Some(Step::Full(WANT)));
        assert_eq!(Meter::default().poll(s(59)), None);
        assert_eq!(Meter::default().poll(s(60)), Some(Step::Dead));
        assert_eq!(started().poll(s(60)), Some(Step::Dead), "заголовки без данных");
    }

    #[test]
    fn short_and_broken_answers_do_not_prove_the_volume() {
        let mut m = Meter::default();
        m.push(b"HTTP/1.1 404 Not Found\r\n\r\n", s(1));
        body(&mut m, 355, s(1));
        assert_eq!((m.finish(0), m.code()), (Step::Short(355), 404));
        assert_eq!(m.finish(56), Step::Stalled(355), "соединение оборвалось на середине");
        let mut m = started();
        body(&mut m, 65_324, s(3));
        assert_eq!(m.finish(0), Step::Full(65_324));
        assert_eq!(started().finish(0), Step::Short(0));
        assert_eq!(started().finish(28), Step::Dead);
        assert_eq!(Meter::default().finish(0), Step::Dead);
        assert_eq!(Meter::default().finish(35), Step::Dead);
    }

    #[test]
    fn redirects_and_split_headers_are_not_counted_as_data() {
        let all = b"HTTP/1.1 301 Moved\r\nLocation: /x\r\n\r\nHTTP/1.1 103 Early\r\n\r\nHTTP/2 206 \r\nX: y\r\n\r\nHTTP/ body";
        for step in [1, 3, 7, all.len()] {
            let mut m = Meter::default();
            for part in all.chunks(step) {
                m.push(part, s(1));
            }
            assert_eq!((m.code(), m.got), (206, 10), "по {step} байт");
        }
        let mut m = Meter::default();
        m.push(b"HTTP/1.1 304 Not Modified\r\n\r\nbody", s(1));
        assert_eq!((m.code(), m.got), (304, 4));
    }

    #[test]
    fn a_stop_must_repeat_and_a_single_one_is_rechecked() {
        use Step::*;
        let go = |steps: &[Step]| {
            let mut it = steps.iter();
            let mut used = 0;
            let (r, v) = settle(|| {
                used += 1;
                Run { step: *it.next().expect("лишняя попытка"), code: 206, exit: 0, ms: 1 }
            });
            assert_eq!(used, steps.len(), "{steps:?}");
            (r.step, v)
        };
        assert_eq!(go(&[Full(WANT)]), (Full(WANT), Volume::Full(WANT)));
        assert_eq!(go(&[Stalled(33_000), Stalled(34_000)]).1, Volume::Stalled(33_000, 34_000));
        assert_eq!(go(&[Stalled(33_000), Full(WANT), Full(WANT)]).1, Volume::Full(WANT), "одна остановка из трёх — случайность");
        assert_eq!(go(&[Stalled(17_000), Full(WANT), Stalled(16_000)]).1, Volume::Stalled(17_000, 16_000));
        assert_eq!(go(&[Stalled(17_000), Dead, Stalled(16_000)]).1, Volume::Stalled(17_000, 16_000));
        assert_eq!(go(&[Stalled(17_000), Dead, Full(WANT)]).1, Volume::Mixed);
        assert_eq!(go(&[Stalled(17_000), Dead, Dead]).1, Volume::Mixed);
        assert_eq!(go(&[Dead, Full(WANT)]).1, Volume::Full(WANT));
        assert_eq!(go(&[Dead, Dead]), (Dead, Volume::None));
        assert_eq!(go(&[Short(355)]).1, Volume::Short(355));
        assert!(Volume::Short(1).unproven() && Volume::Crawl(1).unproven() && Volume::Mixed.unproven());
        assert!(!Volume::Slow(1).unproven() && !Volume::Stalled(1, 1).unproven() && !Volume::None.unproven());
        assert_eq!(Volume::Stalled(33_000, 34_000).text().unwrap(), "загрузка дважды остановилась: 33 и 34 КБ");
    }

    fn serve(head: &'static str, parts: Vec<(usize, u64)>, hold: u64) -> String {
        use std::io::Write;
        let l = rayoflight::ports::tcp(std::net::Ipv4Addr::LOCALHOST).unwrap();
        let url = format!("http://{}/", l.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut c, _) = l.accept().unwrap();
            let _ = c.read(&mut [0u8; 2048]);
            let _ = c.write_all(head.as_bytes());
            for (n, wait) in parts {
                if c.write_all(&vec![b'x'; n]).is_err() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(wait));
            }
            std::thread::sleep(Duration::from_millis(hold));
        });
        url
    }

    #[test]
    fn curl_download_is_stopped_at_the_right_moment() {
        const BIG: &str = "HTTP/1.1 206 Partial Content\r\nContent-Length: 262144\r\n\r\n";
        const GONE: &str = "HTTP/1.1 404 Not Found\r\nContent-Length: 355\r\n\r\n";
        let cases = [
            (BIG, vec![(33_304, 0)], 9000),
            (BIG, vec![(6800, 400); 30], 0),
            (BIG, vec![(20_000, 0)], 0),
            (GONE, vec![(355, 0)], 0),
            (BIG, vec![(262_144, 0)], 0),
        ];
        let jobs: Vec<_> = cases.into_iter().map(|(h, p, hold)| std::thread::spawn(move || download(&serve(h, p, hold)))).collect();
        let r: Vec<Run> = jobs.into_iter().map(|j| j.join().unwrap()).collect();
        assert_eq!((r[0].step, r[0].code), (Step::Stalled(33_304), 206), "{:?}", r[0]);
        assert!((3000..6000).contains(&r[0].ms), "{:?}", r[0]);
        assert!(matches!(r[1].step, Step::Slow(n) if n >= ENOUGH), "{:?}", r[1]);
        assert!(r[1].ms >= 6000, "{:?}", r[1]);
        assert_eq!(r[2].step, Step::Stalled(20_000), "{:?}", r[2]);
        assert_eq!((r[3].step, r[3].code), (Step::Short(355), 404), "{:?}", r[3]);
        assert_eq!(r[4].step, Step::Full(262_144), "{:?}", r[4]);
    }

    #[test]
    #[ignore]
    fn real_downloads_live() {
        let big = download("https://proof.ovh.net/files/1Mb.dat");
        assert!(matches!(big.step, Step::Full(n) if n >= WANT), "{big:?}");
        let small = download("https://example.com/");
        assert!(matches!(small.step, Step::Short(_)), "{small:?}");
        let moved = download("http://github.com/");
        assert!(moved.code == 200 || moved.code == 206, "{moved:?}");
        let none = download("https://no-such-host.invalid/");
        assert_eq!((none.step, none.exit), (Step::Dead, 6));
    }
}
