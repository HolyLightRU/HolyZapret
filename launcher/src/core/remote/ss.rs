use super::blake3;
use ring::aead::{AES_128_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncRead, AsyncReadExt};

pub const METHOD: &str = "2022-blake3-aes-128-gcm";
pub const KEY: usize = 16;
const SALT: usize = 16;
const TAG: usize = 16;
const CONTEXT: &str = "shadowsocks 2022 session subkey";
const FIXED: usize = 1 + 8 + 2;
const MAX_PAD: usize = 900;
pub const MAX_CHUNK: usize = 0xFFFF;
const SKEW: u64 = 30;
const SALT_KEEP: Duration = Duration::from_secs(60);
const MAX_SALTS: usize = 200_000;
const CLIENT: u8 = 0;
const SERVER: u8 = 1;

pub fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

pub struct Cipher {
    key: LessSafeKey,
    n: u128,
}

impl Cipher {
    pub fn new(psk: &[u8; KEY], salt: &[u8]) -> Option<Cipher> {
        let mut material = Vec::with_capacity(KEY + salt.len());
        material.extend_from_slice(psk);
        material.extend_from_slice(salt);
        let sub = blake3::derive_key(CONTEXT, &material)?;
        let key = UnboundKey::new(&AES_128_GCM, &sub[..KEY]).ok()?;
        Some(Cipher { key: LessSafeKey::new(key), n: 0 })
    }

    fn nonce(&mut self) -> Nonce {
        let b = self.n.to_le_bytes();
        self.n += 1;
        let mut n = [0u8; 12];
        n.copy_from_slice(&b[..12]);
        Nonce::assume_unique_for_key(n)
    }

    pub fn seal(&mut self, data: &[u8]) -> Vec<u8> {
        let mut v = Vec::with_capacity(data.len() + TAG);
        v.extend_from_slice(data);
        let nonce = self.nonce();
        let _ = self.key.seal_in_place_append_tag(nonce, Aad::empty(), &mut v);
        v
    }

    pub fn open(&mut self, mut buf: Vec<u8>) -> Option<Vec<u8>> {
        let nonce = self.nonce();
        let n = self.key.open_in_place(nonce, Aad::empty(), &mut buf).ok()?.len();
        buf.truncate(n);
        Some(buf)
    }
}

#[derive(Default)]
pub struct Salts(Mutex<HashMap<[u8; SALT], Instant>>);

impl Salts {
    fn fresh(&self, salt: [u8; SALT], now: Instant) -> bool {
        let Ok(mut m) = self.0.lock() else { return false };
        if m.len() >= MAX_SALTS / 2 {
            m.retain(|_, t| now.saturating_duration_since(*t) < SALT_KEEP);
        }
        if m.len() >= MAX_SALTS {
            return false;
        }
        if m.get(&salt).is_some_and(|t| now.saturating_duration_since(*t) < SALT_KEEP) {
            return false;
        }
        m.insert(salt, now);
        true
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Reject {
    Short,
    Key,
    Kind,
    Time,
    Replay,
    Header,
}

pub struct Request {
    pub host: String,
    pub port: u16,
    pub payload: Vec<u8>,
    pub salt: [u8; SALT],
    pub reader: Cipher,
}

pub fn address(b: &[u8]) -> Option<(String, u16, usize)> {
    let (host, at) = match *b.first()? {
        1 => {
            let a = b.get(1..5)?;
            (std::net::Ipv4Addr::new(a[0], a[1], a[2], a[3]).to_string(), 5)
        }
        3 => {
            let n = *b.get(1)? as usize;
            let name = std::str::from_utf8(b.get(2..2 + n)?).ok()?;
            if name.is_empty() || !name.bytes().all(|c| c.is_ascii_alphanumeric() || b"-._".contains(&c)) {
                return None;
            }
            (name.to_ascii_lowercase(), 2 + n)
        }
        4 => {
            let a: [u8; 16] = b.get(1..17)?.try_into().ok()?;
            (std::net::Ipv6Addr::from(a).to_string(), 17)
        }
        _ => return None,
    };
    let port = u16::from_be_bytes(b.get(at..at + 2)?.try_into().ok()?);
    (port != 0).then_some((host, port, at + 2))
}

#[cfg(test)]
pub fn encode_address(host: &str, port: u16) -> Vec<u8> {
    let mut v = Vec::new();
    match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(a)) => {
            v.push(1);
            v.extend_from_slice(&a.octets());
        }
        Ok(std::net::IpAddr::V6(a)) => {
            v.push(4);
            v.extend_from_slice(&a.octets());
        }
        Err(_) => {
            v.push(3);
            v.push(host.len().min(255) as u8);
            v.extend_from_slice(&host.as_bytes()[..host.len().min(255)]);
        }
    }
    v.extend_from_slice(&port.to_be_bytes());
    v
}

fn variable(b: &[u8]) -> Option<(String, u16, Vec<u8>)> {
    let (host, port, at) = address(b)?;
    let pad = u16::from_be_bytes(b.get(at..at + 2)?.try_into().ok()?) as usize;
    if pad > MAX_PAD {
        return None;
    }
    let payload = b.get(at + 2 + pad..)?.to_vec();
    if payload.is_empty() && pad == 0 {
        return None;
    }
    Some((host, port, payload))
}

pub async fn accept<S: AsyncRead + Unpin>(s: &mut S, psk: &[u8; KEY], salts: &Salts, now: u64) -> Result<Request, Reject> {
    let mut first = [0u8; SALT + FIXED + TAG];
    s.read_exact(&mut first).await.map_err(|_| Reject::Short)?;
    let salt: [u8; SALT] = first[..SALT].try_into().map_err(|_| Reject::Short)?;
    let mut reader = Cipher::new(psk, &salt).ok_or(Reject::Key)?;
    let head = reader.open(first[SALT..].to_vec()).ok_or(Reject::Key)?;
    if head[0] != CLIENT {
        return Err(Reject::Kind);
    }
    let ts = u64::from_be_bytes(head[1..9].try_into().map_err(|_| Reject::Short)?);
    if ts.abs_diff(now) > SKEW {
        return Err(Reject::Time);
    }
    if !salts.fresh(salt, Instant::now()) {
        return Err(Reject::Replay);
    }
    let len = u16::from_be_bytes([head[9], head[10]]) as usize;
    let mut rest = vec![0u8; len + TAG];
    s.read_exact(&mut rest).await.map_err(|_| Reject::Short)?;
    let body = reader.open(rest).ok_or(Reject::Key)?;
    let (host, port, payload) = variable(&body).ok_or(Reject::Header)?;
    Ok(Request { host, port, payload, salt, reader })
}

pub async fn read_chunk<S: AsyncRead + Unpin>(s: &mut S, c: &mut Cipher) -> std::io::Result<Option<Vec<u8>>> {
    let mut head = [0u8; 2 + TAG];
    let mut got = 0;
    while got < head.len() {
        let n = s.read(&mut head[got..]).await?;
        if n == 0 {
            if got == 0 {
                return Ok(None);
            }
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        got += n;
    }
    let bad = || std::io::Error::new(std::io::ErrorKind::InvalidData, "неверный ключ или испорченные данные");
    let len = c.open(head.to_vec()).ok_or_else(bad)?;
    let len = u16::from_be_bytes([len[0], len[1]]) as usize;
    let mut body = vec![0u8; len + TAG];
    s.read_exact(&mut body).await?;
    c.open(body).map(Some).ok_or_else(bad)
}

pub struct Writer {
    cipher: Cipher,
    first: Option<([u8; SALT], [u8; SALT])>,
}

impl Writer {
    pub fn new(psk: &[u8; KEY], request_salt: [u8; SALT], salt: [u8; SALT]) -> Option<Writer> {
        Some(Writer { cipher: Cipher::new(psk, &salt)?, first: Some((salt, request_salt)) })
    }

    pub fn encode(&mut self, data: &[u8], now: u64) -> Vec<u8> {
        let mut out = Vec::with_capacity(data.len() + 128);
        for (i, part) in data.chunks(MAX_CHUNK).enumerate() {
            let len = (part.len() as u16).to_be_bytes();
            match self.first.take().filter(|_| i == 0) {
                Some((salt, req)) => {
                    let mut head = Vec::with_capacity(1 + 8 + SALT + 2);
                    head.push(SERVER);
                    head.extend_from_slice(&now.to_be_bytes());
                    head.extend_from_slice(&req);
                    head.extend_from_slice(&len);
                    out.extend_from_slice(&salt);
                    out.extend_from_slice(&self.cipher.seal(&head));
                }
                None => out.extend_from_slice(&self.cipher.seal(&len)),
            }
            out.extend_from_slice(&self.cipher.seal(part));
        }
        out
    }
}

const UDP_HEADER: usize = 16;
const UDP_WINDOW: u64 = 128;
const UDP_MAX_PAD: usize = 900;

pub struct HeaderKey(aes::Aes128);

impl HeaderKey {
    pub fn new(psk: &[u8; KEY]) -> HeaderKey {
        use aes::cipher::KeyInit;
        HeaderKey(aes::Aes128::new(psk.into()))
    }

    fn open(&self, b: &[u8]) -> Option<[u8; UDP_HEADER]> {
        use aes::cipher::BlockDecrypt;
        let mut h: [u8; UDP_HEADER] = b.get(..UDP_HEADER)?.try_into().ok()?;
        self.0.decrypt_block((&mut h).into());
        Some(h)
    }

    fn seal(&self, h: &mut [u8; UDP_HEADER]) {
        use aes::cipher::BlockEncrypt;
        self.0.encrypt_block(h.into());
    }
}

pub fn packet_key(psk: &[u8; KEY], session: u64) -> Option<LessSafeKey> {
    let mut material = psk.to_vec();
    material.extend_from_slice(&session.to_be_bytes());
    let sub = blake3::derive_key(CONTEXT, &material)?;
    Some(LessSafeKey::new(UnboundKey::new(&AES_128_GCM, &sub[..KEY]).ok()?))
}

fn packet_nonce(h: &[u8; UDP_HEADER]) -> Nonce {
    let mut n = [0u8; 12];
    n.copy_from_slice(&h[4..]);
    Nonce::assume_unique_for_key(n)
}

pub fn packet_ids(hk: &HeaderKey, pkt: &[u8]) -> Option<(u64, u64, [u8; UDP_HEADER])> {
    let h = hk.open(pkt)?;
    Some((u64::from_be_bytes(h[..8].try_into().ok()?), u64::from_be_bytes(h[8..].try_into().ok()?), h))
}

pub struct Datagram {
    pub host: String,
    pub port: u16,
    pub payload: Vec<u8>,
}

pub fn open_packet(key: &LessSafeKey, h: &[u8; UDP_HEADER], pkt: &[u8], now: u64) -> Result<Datagram, Reject> {
    let mut body = pkt.get(UDP_HEADER..).ok_or(Reject::Short)?.to_vec();
    let n = key.open_in_place(packet_nonce(h), Aad::empty(), &mut body).map_err(|_| Reject::Key)?.len();
    body.truncate(n);
    if body.len() < 11 {
        return Err(Reject::Short);
    }
    if body[0] != CLIENT {
        return Err(Reject::Kind);
    }
    let ts = u64::from_be_bytes(body[1..9].try_into().map_err(|_| Reject::Short)?);
    if ts.abs_diff(now) > SKEW {
        return Err(Reject::Time);
    }
    let pad = u16::from_be_bytes([body[9], body[10]]) as usize;
    if pad > UDP_MAX_PAD {
        return Err(Reject::Header);
    }
    let rest = body.get(11 + pad..).ok_or(Reject::Header)?;
    let (host, port, at) = address(rest).ok_or(Reject::Header)?;
    Ok(Datagram { host, port, payload: rest[at..].to_vec() })
}

pub fn ip_address(a: std::net::SocketAddr) -> Vec<u8> {
    let mut v = Vec::with_capacity(19);
    match a.ip() {
        std::net::IpAddr::V4(ip) => {
            v.push(1);
            v.extend_from_slice(&ip.octets());
        }
        std::net::IpAddr::V6(ip) => match ip.to_ipv4_mapped() {
            Some(ip) => {
                v.push(1);
                v.extend_from_slice(&ip.octets());
            }
            None => {
                v.push(4);
                v.extend_from_slice(&ip.octets());
            }
        },
    }
    v.extend_from_slice(&a.port().to_be_bytes());
    v
}

#[allow(clippy::too_many_arguments)]
pub fn seal_reply(hk: &HeaderKey, key: &LessSafeKey, server: u64, id: u64, client: u64, from: std::net::SocketAddr, payload: &[u8], now: u64) -> Vec<u8> {
    let mut h = [0u8; UDP_HEADER];
    h[..8].copy_from_slice(&server.to_be_bytes());
    h[8..].copy_from_slice(&id.to_be_bytes());
    let mut body = Vec::with_capacity(payload.len() + 64);
    body.push(SERVER);
    body.extend_from_slice(&now.to_be_bytes());
    body.extend_from_slice(&client.to_be_bytes());
    body.extend_from_slice(&0u16.to_be_bytes());
    body.extend_from_slice(&ip_address(from));
    body.extend_from_slice(payload);
    let _ = key.seal_in_place_append_tag(packet_nonce(&h), Aad::empty(), &mut body);
    hk.seal(&mut h);
    let mut out = h.to_vec();
    out.extend(body);
    out
}

#[derive(Default)]
pub struct Window {
    top: u64,
    seen: u128,
    started: bool,
}

impl Window {
    pub fn fresh(&self, id: u64) -> bool {
        if !self.started || id > self.top {
            return true;
        }
        let back = self.top - id;
        back < UDP_WINDOW && self.seen & (1u128 << back) == 0
    }

    pub fn mark(&mut self, id: u64) {
        if !self.started {
            (self.started, self.top, self.seen) = (true, id, 1);
            return;
        }
        if id > self.top {
            let shift = id - self.top;
            self.seen = if shift >= UDP_WINDOW { 0 } else { self.seen << shift };
            self.seen |= 1;
            self.top = id;
        } else {
            self.seen |= 1u128 << (self.top - id);
        }
    }
}

#[cfg(test)]
pub mod client {
    use super::*;

    pub fn hello(psk: &[u8; KEY], salt: [u8; SALT], host: &str, port: u16, pad: usize, payload: &[u8], ts: u64) -> (Vec<u8>, Cipher) {
        let mut c = Cipher::new(psk, &salt).unwrap();
        let mut var = encode_address(host, port);
        var.extend_from_slice(&(pad as u16).to_be_bytes());
        var.extend(std::iter::repeat_n(7u8, pad));
        var.extend_from_slice(payload);
        let mut head = vec![CLIENT];
        head.extend_from_slice(&ts.to_be_bytes());
        head.extend_from_slice(&(var.len() as u16).to_be_bytes());
        let mut out = salt.to_vec();
        out.extend(c.seal(&head));
        out.extend(c.seal(&var));
        (out, c)
    }

    pub fn chunk(c: &mut Cipher, data: &[u8]) -> Vec<u8> {
        let mut out = c.seal(&(data.len() as u16).to_be_bytes());
        out.extend(c.seal(data));
        out
    }

    pub fn response(psk: &[u8; KEY], request_salt: [u8; SALT], mut b: &[u8]) -> Option<Vec<u8>> {
        let mut c = Cipher::new(psk, b.get(..SALT)?)?;
        b = &b[SALT..];
        let head = c.open(b.get(..1 + 8 + SALT + 2 + TAG)?.to_vec())?;
        if head[0] != SERVER || head[9..9 + SALT] != request_salt || head[1..9].iter().all(|x| *x == 0) {
            return None;
        }
        let mut len = u16::from_be_bytes([head[25], head[26]]) as usize;
        b = &b[1 + 8 + SALT + 2 + TAG..];
        let mut out = Vec::new();
        loop {
            out.extend(c.open(b.get(..len + TAG)?.to_vec())?);
            b = &b[len + TAG..];
            if b.is_empty() {
                return Some(out);
            }
            let l = c.open(b.get(..2 + TAG)?.to_vec())?;
            len = u16::from_be_bytes([l[0], l[1]]) as usize;
            b = &b[2 + TAG..];
        }
    }

    pub fn udp(psk: &[u8; KEY], session: u64, id: u64, host: &str, port: u16, pad: usize, payload: &[u8], ts: u64) -> Vec<u8> {
        let mut h = [0u8; UDP_HEADER];
        h[..8].copy_from_slice(&session.to_be_bytes());
        h[8..].copy_from_slice(&id.to_be_bytes());
        let mut body = vec![CLIENT];
        body.extend_from_slice(&ts.to_be_bytes());
        body.extend_from_slice(&(pad as u16).to_be_bytes());
        body.extend(std::iter::repeat_n(0u8, pad));
        body.extend(encode_address(host, port));
        body.extend_from_slice(payload);
        let key = packet_key(psk, session).unwrap();
        key.seal_in_place_append_tag(packet_nonce(&h), Aad::empty(), &mut body).unwrap();
        HeaderKey::new(psk).seal(&mut h);
        let mut out = h.to_vec();
        out.extend(body);
        out
    }

    pub fn udp_reply(psk: &[u8; KEY], client: u64, pkt: &[u8]) -> Option<(u64, u64, std::net::SocketAddr, Vec<u8>)> {
        let (server, id, h) = packet_ids(&HeaderKey::new(psk), pkt)?;
        let key = packet_key(psk, server)?;
        let mut body = pkt.get(UDP_HEADER..)?.to_vec();
        let n = key.open_in_place(packet_nonce(&h), Aad::empty(), &mut body).ok()?.len();
        body.truncate(n);
        if body[0] != SERVER || u64::from_be_bytes(body[9..17].try_into().ok()?) != client {
            return None;
        }
        let pad = u16::from_be_bytes([body[17], body[18]]) as usize;
        let rest = &body[19 + pad..];
        let (host, port, at) = address(rest)?;
        Some((server, id, std::net::SocketAddr::new(host.parse().ok()?, port), rest[at..].to_vec()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PSK: [u8; KEY] = [9u8; KEY];

    fn run<T>(f: impl std::future::Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(f)
    }

    #[test]
    fn request_is_read_and_answer_is_readable_by_the_client() {
        let salts = Salts::default();
        let now = unix_now();
        let (mut wire, mut c) = client::hello(&PSK, [1; SALT], "www.youtube.com", 443, 0, b"\x16\x03\x01hello", now);
        wire.extend(client::chunk(&mut c, b"more"));
        let mut r: &[u8] = &wire;
        let mut req = run(accept(&mut r, &PSK, &salts, now)).ok().unwrap();
        assert_eq!((req.host.as_str(), req.port, req.payload.as_slice()), ("www.youtube.com", 443, &b"\x16\x03\x01hello"[..]));
        assert_eq!(run(read_chunk(&mut r, &mut req.reader)).unwrap().as_deref(), Some(&b"more"[..]));
        assert_eq!(run(read_chunk(&mut r, &mut req.reader)).unwrap(), None);
        let mut w = Writer::new(&PSK, req.salt, [2; SALT]).unwrap();
        let big = vec![5u8; MAX_CHUNK + 10];
        let mut answer = w.encode(b"first", now);
        answer.extend(w.encode(&big, now));
        let mut want = b"first".to_vec();
        want.extend(&big);
        assert_eq!(client::response(&PSK, req.salt, &answer), Some(want));
        assert!(client::response(&PSK, [3; SALT], &answer).is_none(), "ответ привязан к своему запросу");
    }

    #[test]
    fn wrong_key_old_time_replay_and_empty_header_are_refused() {
        let salts = Salts::default();
        let now = unix_now();
        let try_one = |wire: Vec<u8>, psk: &[u8; KEY]| {
            let mut r: &[u8] = &wire;
            run(accept(&mut r, psk, &salts, now)).err()
        };
        assert_eq!(try_one(client::hello(&PSK, [4; SALT], "a.com", 443, 0, b"x", now).0, &[8; KEY]), Some(Reject::Key));
        assert_eq!(try_one(client::hello(&PSK, [5; SALT], "a.com", 443, 0, b"x", now - 31).0, &PSK), Some(Reject::Time));
        assert_eq!(try_one(client::hello(&PSK, [6; SALT], "a.com", 443, 0, b"x", now + 29).0, &PSK), None);
        assert_eq!(try_one(client::hello(&PSK, [6; SALT], "a.com", 443, 0, b"x", now).0, &PSK), Some(Reject::Replay));
        assert_eq!(try_one(client::hello(&PSK, [7; SALT], "a.com", 443, 0, b"", now).0, &PSK), Some(Reject::Header));
        assert_eq!(try_one(client::hello(&PSK, [8; SALT], "a.com", 443, 901, b"", now).0, &PSK), Some(Reject::Header));
        assert_eq!(try_one(client::hello(&PSK, [9; SALT], "a.com", 443, 900, b"", now).0, &PSK), None);
        assert_eq!(try_one(vec![0u8; 20], &PSK), Some(Reject::Short));
        let mut bad = client::hello(&PSK, [10; SALT], "a.com", 443, 0, b"x", now).0;
        let last = bad.len() - 1;
        bad[last] ^= 1;
        assert_eq!(try_one(bad, &PSK), Some(Reject::Key));
    }

    #[test]
    fn addresses_of_every_kind_are_read_and_odd_names_refused() {
        for (h, p) in [("1.2.3.4", 80u16), ("2001:db8::1", 443), ("discord.com", 443)] {
            let b = encode_address(h, p);
            assert_eq!(address(&b), Some((h.to_string(), p, b.len())));
        }
        assert!(address(&encode_address("bad host", 443)).is_none());
        assert!(address(&encode_address("a.com", 0)).is_none());
        assert!(address(&[9, 1, 2]).is_none());
    }

    #[test]
    fn datagram_goes_both_ways_and_replays_are_caught() {
        let now = unix_now();
        let hk = HeaderKey::new(&PSK);
        let pkt = client::udp(&PSK, 77, 0, "8.8.8.8", 53, 12, b"dns?", now);
        let (sid, pid, h) = packet_ids(&hk, &pkt).unwrap();
        assert_eq!((sid, pid), (77, 0));
        let key = packet_key(&PSK, sid).unwrap();
        let d = open_packet(&key, &h, &pkt, now).ok().unwrap();
        assert_eq!((d.host.as_str(), d.port, d.payload.as_slice()), ("8.8.8.8", 53, &b"dns?"[..]));
        let wrong = packet_ids(&HeaderKey::new(&[1; KEY]), &pkt).unwrap();
        assert!(packet_key(&[1; KEY], wrong.0).is_none_or(|k| open_packet(&k, &wrong.2, &pkt, now).is_err()), "чужой ключ не открывает");
        let old = client::udp(&PSK, 77, 1, "8.8.8.8", 53, 0, b"x", now - 31);
        let (_, _, h) = packet_ids(&hk, &old).unwrap();
        assert_eq!(open_packet(&key, &h, &old, now).err(), Some(Reject::Time));
        let server_key = packet_key(&PSK, 9000).unwrap();
        let from: std::net::SocketAddr = "8.8.8.8:53".parse().unwrap();
        let back = seal_reply(&hk, &server_key, 9000, 0, 77, from, b"answer", now);
        assert_eq!(client::udp_reply(&PSK, 77, &back), Some((9000, 0, from, b"answer".to_vec())));
        assert!(client::udp_reply(&PSK, 78, &back).is_none(), "ответ привязан к сессии клиента");
        let mut w = Window::default();
        for id in [0u64, 1, 5, 3] {
            assert!(w.fresh(id));
            w.mark(id);
        }
        assert!(!w.fresh(3) && !w.fresh(5) && w.fresh(4) && w.fresh(500));
        w.mark(500);
        assert!(!w.fresh(1), "слишком старый номер не принимаем");
    }
}
