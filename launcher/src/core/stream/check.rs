use super::estats::{self, Conn};
use super::pin::HOST;
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore};
use std::collections::HashMap;
use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

pub const RATES: [u32; 4] = [6, 8, 12, 25];
pub const MAX_SERVERS: usize = 6;
pub const SECS: f64 = 4.0;
pub const ROUNDS: usize = 12;
const SPARE: &str = "b.rtmps.youtube.com";
const KNOWN: [[u8; 4]; 8] = [
    [64, 233, 164, 134],
    [173, 194, 222, 134],
    [64, 233, 165, 134],
    [74, 125, 205, 134],
    [142, 250, 150, 134],
    [108, 177, 14, 134],
    [209, 85, 233, 134],
    [173, 194, 73, 134],
];
const CONNECT: Duration = Duration::from_millis(2500);
const HELLO: Duration = Duration::from_millis(4500);
const TAIL: f64 = 0.7;
const CHUNK: usize = 4096;
const FPS: f64 = 60.0;
const ACK_STEP: f64 = 140_000.0;
const SEND_BUFFER: i32 = 2 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Miss {
    Connect,
    Hello,
    Cut,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Server {
    pub ip: IpAddr,
    pub rtt: u32,
    pub result: Option<Result<Speed, Miss>>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Speed {
    pub mbit: f32,
    pub lag: f32,
    pub loss: Option<f32>,
    pub holds: bool,
}

impl Server {
    pub fn holds(&self) -> bool {
        matches!(self.result, Some(Ok(s)) if s.holds)
    }

    pub fn mbit(&self) -> f32 {
        match self.result {
            Some(Ok(s)) => s.mbit,
            _ => 0.0,
        }
    }
}

pub fn rank(list: &mut [Server]) {
    let lossy = |s: &Server| matches!(s.result, Some(Ok(v)) if v.loss.is_some_and(|l| l >= 0.5));
    list.sort_by(|a, b| {
        let ok = |s: &Server| matches!(s.result, Some(Ok(_)));
        b.holds()
            .cmp(&a.holds())
            .then(ok(b).cmp(&ok(a)))
            .then_with(|| if a.holds() { lossy(a).cmp(&lossy(b)).then(a.rtt.cmp(&b.rtt)) } else { b.mbit().total_cmp(&a.mbit()) })
    });
}

fn amf_text(s: &str) -> Vec<u8> {
    let mut out = vec![2];
    out.extend_from_slice(&(s.len() as u16).to_be_bytes());
    out.extend_from_slice(s.as_bytes());
    out
}

fn amf_number(n: f64) -> Vec<u8> {
    let mut out = vec![0];
    out.extend_from_slice(&n.to_be_bytes());
    out
}

fn message(csid: u8, kind: u8, stream: u32, body: &[u8], chunk: usize) -> Vec<u8> {
    let mut out = vec![csid, 0, 0, 0];
    out.extend_from_slice(&(body.len() as u32).to_be_bytes()[1..]);
    out.push(kind);
    out.extend_from_slice(&stream.to_le_bytes());
    for (i, part) in body.chunks(chunk).enumerate() {
        if i > 0 {
            out.push(0xC0 | csid);
        }
        out.extend_from_slice(part);
    }
    out
}

fn opening() -> Vec<u8> {
    let mut connect = amf_text("connect");
    connect.extend(amf_number(1.0));
    connect.push(3);
    for (k, v) in [("app", "live2".to_string()), ("type", "nonprivate".into()), ("flashVer", "FMLE/3.0 (compatible; FMSc/1.0)".into()), ("tcUrl", format!("rtmps://{HOST}:443/live2"))] {
        connect.extend_from_slice(&(k.len() as u16).to_be_bytes());
        connect.extend_from_slice(k.as_bytes());
        connect.extend(amf_text(&v));
    }
    connect.extend_from_slice(&[0, 0, 9]);
    let mut create = amf_text("createStream");
    create.extend(amf_number(4.0));
    create.push(5);
    let mut out = message(3, 20, 0, &connect, 128);
    out.extend(message(2, 1, 0, &(CHUNK as u32).to_be_bytes(), 128));
    out.extend(message(3, 20, 0, &create, CHUNK));
    out
}

#[derive(Default)]
struct Answers {
    buf: Vec<u8>,
    last: HashMap<u16, (usize, u8)>,
    chunk: Option<usize>,
    acked: Option<u32>,
    accepted: bool,
}

impl Answers {
    fn feed(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
        while let Some(used) = self.one() {
            self.buf.drain(..used);
        }
    }

    fn one(&mut self) -> Option<usize> {
        let b = &self.buf;
        let first = *b.first()?;
        let (csid, base) = match first & 63 {
            0 => (64 + *b.get(1)? as u16, 2),
            1 => (64 + *b.get(1)? as u16 + 256 * *b.get(2)? as u16, 3),
            n => (n as u16, 1),
        };
        let fmt = first >> 6;
        let head = [11, 7, 3, 0][fmt as usize];
        let h = b.get(base..base + head)?;
        let (mut size, mut kind) = self.last.get(&csid).copied().unwrap_or_default();
        if fmt < 2 {
            (size, kind) = (u32::from_be_bytes([0, h[3], h[4], h[5]]) as usize, h[6]);
        }
        let long = fmt < 3 && h[..3] == [0xFF; 3];
        let at = base + head + if long { 4 } else { 0 };
        let chunk = self.chunk.unwrap_or(128);
        let total = at + size + size.saturating_sub(1) / chunk;
        let raw = b.get(at..total)?;
        let body: Vec<u8> = raw.chunks(chunk + 1).flat_map(|c| &c[..c.len().min(chunk)]).copied().collect();
        let value = body.get(..4).map(|v| u32::from_be_bytes([v[0], v[1], v[2], v[3]]));
        match (kind, value) {
            (1, Some(n)) if n > 0 => self.chunk = Some(n as usize),
            (3, Some(n)) => self.acked = Some(n),
            (20, _) => self.accepted |= body.windows(7).any(|w| w == b"_result"),
            _ => {}
        }
        self.last.insert(csid, (size, kind));
        Some(total)
    }
}

fn config() -> Arc<ClientConfig> {
    static CONFIG: OnceLock<Arc<ClientConfig>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let roots = RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
            let cfg = ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_safe_default_protocol_versions()
                .expect("TLS 1.2 и 1.3 есть в ring")
                .with_root_certificates(roots)
                .with_no_client_auth();
            Arc::new(cfg)
        })
        .clone()
}

fn widen(s: &TcpStream) {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{SO_SNDBUF, SOL_SOCKET, setsockopt};
    unsafe { setsockopt(s.as_raw_socket() as _, SOL_SOCKET, SO_SNDBUF, &SEND_BUFFER as *const i32 as *const u8, 4) };
}

struct Link {
    sock: TcpStream,
    tls: ClientConnection,
    answers: Answers,
}

fn waits(e: &std::io::Error) -> bool {
    matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted)
}

impl Link {
    fn open(ip: IpAddr) -> Result<Link, Miss> {
        let mut sock = TcpStream::connect_timeout(&SocketAddr::new(ip, 443), CONNECT).map_err(|_| Miss::Connect)?;
        let _ = sock.set_nodelay(true);
        let _ = sock.set_read_timeout(Some(HELLO));
        let _ = sock.set_write_timeout(Some(HELLO));
        widen(&sock);
        let name = ServerName::try_from(HOST).map_err(|_| Miss::Hello)?;
        let mut tls = ClientConnection::new(config(), name).map_err(|_| Miss::Hello)?;
        tls.set_buffer_limit(None);
        while tls.is_handshaking() {
            tls.complete_io(&mut sock).map_err(|_| Miss::Hello)?;
        }
        let mut link = Link { sock, tls, answers: Answers::default() };
        link.greet().map_err(|_| Miss::Hello)?;
        Ok(link)
    }

    fn greet(&mut self) -> std::io::Result<()> {
        let mut hello = vec![0u8; 1537];
        hello[0] = 3;
        getrandom::fill(&mut hello[9..]).map_err(|e| std::io::Error::other(e.to_string()))?;
        let mut s = rustls::Stream::new(&mut self.tls, &mut self.sock);
        s.write_all(&hello)?;
        let mut reply = vec![0u8; 3073];
        s.read_exact(&mut reply)?;
        s.write_all(&reply[1..1537])?;
        s.write_all(&opening())?;
        let until = Instant::now() + HELLO;
        let mut buf = [0u8; 4096];
        while !self.answers.accepted {
            let n = s.read(&mut buf)?;
            if n == 0 || Instant::now() > until {
                return Err(ErrorKind::UnexpectedEof.into());
            }
            self.answers.feed(&buf[..n]);
        }
        Ok(())
    }

    fn turn(&mut self) -> std::io::Result<()> {
        while self.tls.wants_write() {
            match self.tls.write_tls(&mut self.sock) {
                Ok(0) => break,
                Ok(_) => {}
                Err(e) if waits(&e) => break,
                Err(e) => return Err(e),
            }
        }
        match self.tls.read_tls(&mut self.sock) {
            Ok(0) => return Err(ErrorKind::UnexpectedEof.into()),
            Ok(_) => {
                let state = self.tls.process_new_packets().map_err(std::io::Error::other)?;
                let mut plain = vec![0u8; state.plaintext_bytes_to_read()];
                self.tls.reader().read_exact(&mut plain)?;
                self.answers.feed(&plain);
            }
            Err(e) if waits(&e) => {}
            Err(e) => return Err(e),
        }
        Ok(())
    }

    fn measure(&mut self, mbit: f64, secs: f64, stop: &AtomicBool) -> Result<Speed, Miss> {
        let mut picture = vec![0u8; (mbit * 1e6 / 8.0 / FPS) as usize];
        getrandom::fill(&mut picture).map_err(|_| Miss::Cut)?;
        picture[..5].copy_from_slice(&[0x27, 1, 0, 0, 0]);
        let frame = message(4, 9, 1, &picture, CHUNK);
        self.sock.set_nonblocking(true).map_err(|_| Miss::Cut)?;
        let conn = self.sock.local_addr().ok().zip(self.sock.peer_addr().ok()).map(|(local, remote)| Conn { local, remote });
        let watched = conn.filter(|c| estats::enable(c) == 0).and_then(|c| Some((c, estats::read(&c)?)));
        let start = self.answers.acked;
        let (began, mut frames) = (Instant::now(), 0u64);
        let mut marks: Vec<(f64, u32)> = Vec::new();
        loop {
            let t = began.elapsed().as_secs_f64();
            while t < secs && (frames as f64) < t * FPS {
                self.tls.writer().write_all(&frame).map_err(|_| Miss::Cut)?;
                frames += 1;
            }
            self.turn().map_err(|_| Miss::Cut)?;
            if let Some(a) = self.answers.acked.filter(|a| marks.last().is_none_or(|m| m.1 != *a) && Some(*a) != start) {
                marks.push((began.elapsed().as_secs_f64(), a));
            }
            if t >= secs + TAIL || stop.load(Ordering::Relaxed) {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let loss = watched.and_then(|(c, a)| {
            let b = estats::read(&c)?;
            let sent = b.sent.checked_sub(a.sent).filter(|n| *n > 0)?;
            Some(b.resent.saturating_sub(a.resent) as f32 * 100.0 / sent as f32)
        });
        judge(&marks, frames as f64 * frame.len() as f64, secs, mbit).map(|s| Speed { loss, ..s }).ok_or(Miss::Cut)
    }
}

fn judge(marks: &[(f64, u32)], sent: f64, secs: f64, mbit: f64) -> Option<Speed> {
    let warm: Vec<(f64, u32)> = marks.iter().copied().filter(|m| m.0 >= secs / 4.0 && m.0 <= secs).collect();
    let (a, b) = (warm.first()?, warm.last()?);
    if b.0 - a.0 < secs / 4.0 {
        return None;
    }
    let speed = b.1.wrapping_sub(a.1) as f64 * 8.0 / (b.0 - a.0) / 1e6;
    let missing = (sent - marks.last()?.1 as f64 - ACK_STEP).max(0.0);
    let lag = missing * 8.0 / 1e6 / mbit;
    let shown = speed.min(mbit);
    Some(Speed { mbit: shown as f32, lag: lag as f32, loss: None, holds: shown >= mbit * 0.9 && lag < 0.5 })
}

pub fn resolve(host: &str) -> Vec<IpAddr> {
    (host, 443u16).to_socket_addrs().map(|all| all.map(|a| a.ip()).collect()).unwrap_or_default()
}

pub fn addresses() -> Vec<IpAddr> {
    let mut out = resolve(HOST);
    out.extend(resolve(SPARE));
    out.retain(IpAddr::is_ipv4);
    if out.is_empty() {
        out.extend(KNOWN.map(IpAddr::from));
    }
    let mut seen = std::collections::HashSet::new();
    out.retain(|ip| seen.insert(*ip));
    out
}

pub fn nearest(ips: &[IpAddr]) -> Vec<(IpAddr, u32)> {
    let dials: Vec<_> = ips
        .iter()
        .copied()
        .map(|ip| {
            std::thread::spawn(move || {
                let began = Instant::now();
                TcpStream::connect_timeout(&SocketAddr::new(ip, 443), CONNECT).ok().map(|_| (ip, began.elapsed().as_millis().max(1) as u32))
            })
        })
        .collect();
    let mut out: Vec<(IpAddr, u32)> = dials.into_iter().filter_map(|t| t.join().ok().flatten()).collect();
    out.sort_by_key(|(_, ms)| *ms);
    out
}

pub enum Step {
    Stage(String),
    Servers(Vec<Server>),
}

fn answering(ips: &[(IpAddr, u32)], rounds: usize, stop: &AtomicBool, say: &mut dyn FnMut(Step)) -> Vec<(IpAddr, u32)> {
    let mut good: Vec<(IpAddr, u32)> = Vec::new();
    for round in 1..=rounds {
        let rest: Vec<(IpAddr, u32)> = ips.iter().copied().filter(|i| !good.contains(i)).collect();
        let last = !good.is_empty();
        if rest.is_empty() || stop.load(Ordering::Relaxed) {
            break;
        }
        if round > 1 && !last {
            say(Step::Stage(format!("Ищу, как подключиться к YouTube: попытка {round}")));
        }
        let tries: Vec<_> = rest.into_iter().map(|i| std::thread::spawn(move || Link::open(i.0).is_ok().then_some(i))).collect();
        good.extend(tries.into_iter().filter_map(|t| t.join().ok().flatten()));
        if last {
            break;
        }
    }
    good.sort_by_key(|(_, ms)| *ms);
    good
}

pub fn run(kbit: u32, rounds: usize, stop: &AtomicBool, say: &mut dyn FnMut(Step)) -> Vec<Server> {
    say(Step::Stage("Ищу ближайшие серверы YouTube".into()));
    let near: Vec<(IpAddr, u32)> = nearest(&addresses()).into_iter().take(MAX_SERVERS).collect();
    let good = answering(&near, rounds, stop, say);
    let mut list: Vec<Server> = good.iter().map(|(ip, rtt)| Server { ip: *ip, rtt: *rtt, result: None }).collect();
    list.extend(near.iter().filter(|i| !good.contains(i)).map(|(ip, rtt)| Server { ip: *ip, rtt: *rtt, result: Some(Err(Miss::Hello)) }));
    if good.is_empty() {
        return list;
    }
    for i in 0..good.len() {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        say(Step::Stage(format!("Проверяю сервер {} из {}", i + 1, good.len())));
        say(Step::Servers(list.clone()));
        let ip = list[i].ip;
        let link = Link::open(ip).or_else(|_| Link::open(ip));
        list[i].result = Some(link.and_then(|mut l| l.measure(kbit as f64 / 1000.0, SECS, stop)));
    }
    if !stop.load(Ordering::Relaxed) {
        rank(&mut list);
    }
    list
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(last: u8, rtt: u32, result: Option<Result<(f32, bool, Option<f32>), Miss>>) -> Server {
        Server { ip: IpAddr::from([64, 233, 164, last]), rtt, result: result.map(|r| r.map(|(mbit, holds, loss)| Speed { mbit, lag: 0.0, loss, holds })) }
    }

    #[test]
    fn best_server_holds_the_bitrate_and_is_close() {
        let mut list = vec![
            server(1, 20, Some(Err(Miss::Hello))),
            server(2, 78, Some(Ok((5.1, false, None)))),
            server(3, 44, Some(Ok((8.0, true, Some(0.0))))),
            server(4, 42, Some(Ok((7.9, true, None)))),
            server(5, 30, Some(Ok((8.0, true, Some(1.2))))),
            server(6, 25, Some(Ok((6.4, false, None)))),
        ];
        rank(&mut list);
        let order: Vec<u8> = list.iter().map(|s| match s.ip { IpAddr::V4(v) => v.octets()[3], _ => 0 }).collect();
        assert_eq!(order, [4, 3, 5, 6, 2, 1], "держат битрейт, без потерь, ближе, потом самые быстрые, в конце молчащие");
    }

    #[test]
    fn server_answers_are_read_even_in_pieces() {
        let mut wire = message(2, 5, 0, &2_500_000u32.to_be_bytes(), 128);
        let mut reply = amf_text("_result");
        reply.resize(240, 7);
        wire.extend(message(3, 20, 0, &reply, 128));
        wire.extend(message(2, 3, 0, &134_532u32.to_be_bytes(), 128));
        wire.extend([0x82, 0, 0, 9]);
        wire.extend(269_608u32.to_be_bytes());
        for step in [1, 7, 4096] {
            let mut a = Answers::default();
            for part in wire.chunks(step) {
                a.feed(part);
            }
            assert_eq!((a.accepted, a.acked, a.buf.len()), (true, Some(269_608), 0), "по {step} байт");
        }
        let mut a = Answers::default();
        a.feed(&message(4, 18, 1, &[7; 256], 128));
        assert!(a.buf.is_empty(), "размер ровно в два куска");
        a.feed(&message(2, 1, 0, &4096u32.to_be_bytes(), 128));
        a.feed(&message(3, 20, 0, &reply, 4096));
        assert!(a.accepted && a.buf.is_empty(), "сервер может сменить размер куска");
    }

    #[test]
    fn messages_look_like_the_ones_obs_sends() {
        let m = message(4, 9, 1, &[0xAA; 300], 128);
        assert_eq!(m[..12], [4, 0, 0, 0, 0, 1, 44, 9, 1, 0, 0, 0]);
        assert_eq!((m.len(), m[12 + 128], m[12 + 257]), (12 + 300 + 2, 0xC4, 0xC4));
        let open = opening();
        assert!(open.windows(7).any(|w| w == b"connect") && open.windows(5).any(|w| w == b"live2") && open.windows(12).any(|w| w == b"createStream"));
        let mut read = Answers::default();
        read.feed(&open);
        assert!(read.buf.is_empty() && read.chunk == Some(CHUNK), "все сообщения целые");
    }

    #[test]
    fn speed_is_judged_by_what_the_server_received() {
        let feed = |mbit: f64, from: f64, to: f64| -> Vec<(f64, u32)> {
            let per = mbit * 1e6 / 8.0;
            (1..).map(|i| i as f64 * 134_000.0).map(|n| (n / per + 0.05, n as u32)).skip_while(|m| m.0 < from).take_while(|m| m.0 <= to).collect()
        };
        let sent = 8e6 / 8.0 * SECS;
        let good = judge(&feed(8.0, 0.0, SECS + 0.3), sent, SECS, 8.0).unwrap();
        assert!(good.holds && (good.mbit - 8.0).abs() < 0.1 && good.lag < 0.1, "{good:?}");
        let weak = judge(&feed(5.0, 0.0, SECS + 0.7), sent, SECS, 8.0).unwrap();
        assert!(!weak.holds && (weak.mbit - 5.0).abs() < 0.1 && weak.lag > 0.8, "{weak:?}");
        assert_eq!(judge(&feed(8.0, 0.0, 1.5), sent, SECS, 8.0), None, "сервер замолчал на полпути");
        let stuck = judge(&feed(8.0, 0.0, 3.0), sent, SECS, 8.0).unwrap();
        assert!(!stuck.holds && stuck.mbit > 7.5 && stuck.lag > 0.8, "под конец перестал принимать: {stuck:?}");
        assert_eq!(judge(&[], sent, SECS, 8.0), None);
    }

    #[test]
    #[ignore]
    fn whole_check_live() {
        let began = Instant::now();
        let mut stages = Vec::new();
        let list = run(6000, 2, &AtomicBool::new(false), &mut |s| {
            if let Step::Stage(t) = s {
                stages.push(format!("{:.1} с: {t}", began.elapsed().as_secs_f64()));
            }
        });
        println!("{}\nвсего {:.1} с", stages.join("\n"), began.elapsed().as_secs_f64());
        for s in &list {
            println!("{} мс {:?}", s.rtt, s.result);
        }
        assert!(list.len() == MAX_SERVERS && list[0].holds());
        assert!(list.windows(2).all(|w| w[0].holds() >= w[1].holds()));
    }

    #[test]
    #[ignore]
    fn nearest_server_takes_a_stream_live() {
        let near = nearest(&addresses());
        println!("серверов {}, ближайший {} мс", near.len(), near[0].1);
        let mut link = Link::open(near[0].0).unwrap();
        let s = link.measure(6.0, 2.5, &AtomicBool::new(false)).unwrap();
        println!("{s:?}");
        assert!(s.holds, "{s:?}");
    }
}
