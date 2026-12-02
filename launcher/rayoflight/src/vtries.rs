use crate::packet::{self, Tcp};
use crate::ws::Key;
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

pub const REPLY_WAIT: Duration = Duration::from_secs(3);
pub const HELLO_WAIT: Duration = Duration::from_secs(1);
const MAX_TRIES: usize = 4096;
const SYN: u8 = 0x02;
const RST: u8 = 0x04;
const ACK: u8 = 0x10;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hello {
    Seen,
    Treated,
    Plain,
}

struct Try {
    first: Instant,
    syns: u32,
    answered: bool,
    refused: bool,
    hello: Option<(Hello, Instant)>,
    reset: bool,
    own: bool,
}

impl Try {
    fn new(now: Instant) -> Try {
        Try { first: now, syns: 0, answered: false, refused: false, hello: None, reset: false, own: false }
    }
}

#[derive(Default)]
struct Inner {
    now: HashMap<Key, Try>,
    past: Vec<(IpAddr, Try)>,
    missed: u64,
}

impl Inner {
    fn full(&self) -> bool {
        self.now.len() + self.past.len() >= MAX_TRIES
    }
}

#[derive(Default)]
pub struct Tries(Mutex<Inner>);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Net {
    pub n: usize,
    pub v6: bool,
    pub tries: u32,
    pub repeats: u32,
    pub answered: u32,
    pub refused: u32,
    pub silent: u32,
    pub waiting: u32,
    pub idle: u32,
    pub bare: u32,
    pub plain: u32,
    pub reset: u32,
    pub bytes: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Nets {
    pub list: Vec<Net>,
    pub other_silent: u32,
    pub missed: u64,
}

impl Tries {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn syn(&self, key: Key, own: bool, now: Instant) {
        let mut s = self.lock();
        if s.now.get(&key).is_some_and(|t| t.answered || t.hello.is_some()) {
            if let Some(t) = s.now.remove(&key) {
                s.past.push((key.2, t));
            }
        }
        if s.full() && !s.now.contains_key(&key) {
            s.missed += 1;
            return;
        }
        let t = s.now.entry(key).or_insert_with(|| Try::new(now));
        t.syns += 1;
        t.own |= own;
    }

    pub fn hello(&self, key: &Key, what: Hello, now: Instant) {
        let mut s = self.lock();
        if s.full() && !s.now.contains_key(key) {
            s.missed += 1;
            return;
        }
        let t = s.now.entry(*key).or_insert_with(|| Try::new(now));
        match what {
            Hello::Seen if t.hello.is_some() => {}
            _ => t.hello = Some((what, now)),
        }
    }

    pub fn own(&self, key: &Key) {
        if let Some(t) = self.lock().now.get_mut(key) {
            t.own = true;
        }
    }

    pub fn reset(&self, key: &Key) {
        if let Some(t) = self.lock().now.get_mut(key) {
            t.reset = true;
        }
    }

    pub fn inbound(&self, raw: &[u8]) {
        if packet::is_udp(raw) {
            return;
        }
        if let Some(t) = packet::parse(raw).filter(|t| t.flags & (SYN | RST) != 0) {
            self.reply(&t);
        }
    }

    fn reply(&self, t: &Tcp) {
        let mut s = self.lock();
        let Some(f) = s.now.get_mut(&(t.dst, t.dport, t.src, t.sport)) else { return };
        if t.flags & (SYN | ACK) == SYN | ACK {
            f.answered = true;
        } else if t.flags & RST != 0 && !f.answered {
            f.refused = true;
        }
    }

    pub fn view(&self, servers: &[IpAddr], bytes: &HashMap<IpAddr, u64>, now: Instant) -> Nets {
        let s = self.lock();
        let mut out = Nets { missed: s.missed, ..Default::default() };
        let mut nets: Vec<Net> = servers.iter().enumerate().map(|(i, ip)| Net { n: i + 1, v6: ip.is_ipv6(), bytes: bytes.get(ip).copied().unwrap_or(0), ..Default::default() }).collect();
        let place: HashMap<&IpAddr, usize> = servers.iter().enumerate().map(|(i, ip)| (ip, i)).collect();
        let all = s.now.iter().map(|(k, t)| (&k.2, t)).chain(s.past.iter().map(|(ip, t)| (ip, t)));
        for (ip, t) in all.filter(|(_, t)| !t.own) {
            let quiet = t.syns > 0 && !t.answered && !t.refused;
            let late = now.saturating_duration_since(t.first) >= REPLY_WAIT;
            let Some(&i) = place.get(ip) else {
                out.other_silent += (quiet && late) as u32;
                continue;
            };
            let n = &mut nets[i];
            if t.syns > 0 {
                n.tries += 1;
                n.repeats += t.syns - 1;
                n.answered += t.answered as u32;
                n.refused += (t.refused && !t.answered) as u32;
                n.silent += (quiet && late) as u32;
                n.waiting += (quiet && !late) as u32;
                n.idle += (t.answered && t.hello.is_none()) as u32;
            }
            n.reset += t.reset as u32;
            match t.hello {
                Some((Hello::Plain, _)) => n.plain += 1,
                Some((Hello::Seen, at)) if !t.reset && now.saturating_duration_since(at) >= HELLO_WAIT => n.bare += 1,
                _ => {}
            }
        }
        out.list = nets.into_iter().filter(|n| n.tries + n.bare + n.plain + n.reset > 0 || n.bytes > 0).collect();
        out
    }
}

pub fn json(nets: &Nets) -> String {
    let rows: Vec<String> = nets
        .list
        .iter()
        .map(|n| {
            format!(
                "{{\"n\":{},\"v6\":{},\"tries\":{},\"repeats\":{},\"answered\":{},\"refused\":{},\"silent\":{},\"waiting\":{},\"idle\":{},\"bare\":{},\"plain\":{},\"reset\":{},\"bytes\":{}}}",
                n.n, n.v6, n.tries, n.repeats, n.answered, n.refused, n.silent, n.waiting, n.idle, n.bare, n.plain, n.reset, n.bytes
            )
        })
        .collect();
    format!("\"nets\":[{}],\"other_silent\":{},\"missed\":{}", rows.join(","), nets.other_silent, nets.missed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    fn reply(key: &Key, flags: u8) -> Vec<u8> {
        let mut p = packet::tests::sample_v4(b"", false);
        let (IpAddr::V4(us), IpAddr::V4(them)) = (key.0, key.2) else { panic!() };
        p[12..16].copy_from_slice(&them.octets());
        p[16..20].copy_from_slice(&us.octets());
        p[20..22].copy_from_slice(&443u16.to_be_bytes());
        p[22..24].copy_from_slice(&key.1.to_be_bytes());
        p[33] = flags;
        p
    }

    #[test]
    fn every_attempt_gets_one_honest_result() {
        let t0 = Instant::now();
        let late = t0 + REPLY_WAIT;
        let (a, b) = (ip("173.194.0.1"), ip("173.194.0.2"));
        let key = |port: u16, to: IpAddr| (ip("192.168.1.10"), port, to, 443);
        let t = Tries::default();
        for port in 1..=8 {
            t.syn(key(port, a), false, t0);
        }
        t.syn(key(1, a), false, t0);
        t.syn(key(1, a), false, t0);
        t.inbound(&reply(&key(2, a), 0x14));
        t.inbound(&reply(&key(3, a), 0x14));
        t.inbound(&reply(&key(3, a), 0x12));
        for port in 4..=8 {
            t.inbound(&reply(&key(port, a), 0x12));
        }
        t.inbound(&reply(&key(4, a), 0x14));
        t.hello(&key(4, a), Hello::Seen, t0);
        t.hello(&key(4, a), Hello::Treated, t0);
        t.hello(&key(4, a), Hello::Seen, t0);
        t.hello(&key(5, a), Hello::Seen, t0);
        t.hello(&key(6, a), Hello::Plain, t0);
        t.hello(&key(7, a), Hello::Seen, t0);
        t.reset(&key(7, a));
        t.syn(key(9, b), true, t0);
        t.syn(key(10, ip("1.1.1.1")), false, t0);
        let n = t.view(&[b, a], &HashMap::new(), late);
        assert_eq!(n.list.len(), 1, "соединения самого движка не считаются: {n:?}");
        let want = Net { n: 2, tries: 8, repeats: 2, answered: 6, refused: 1, silent: 1, idle: 2, bare: 1, plain: 1, reset: 1, ..Default::default() };
        assert_eq!((n.list[0].clone(), n.other_silent), (want.clone(), 1));
        assert_eq!(want.tries, want.answered + want.refused + want.silent);
        let early = t.view(&[b, a], &HashMap::from([(b, 7)]), t0);
        assert_eq!((early.list[1].silent, early.list[1].waiting, early.list[1].bare, early.other_silent), (0, 1, 0, 0));
        assert_eq!((early.list[0].n, early.list[0].bytes), (1, 7));
        assert!(!json(&n).contains("173.194"));
    }

    #[test]
    fn reused_port_is_a_new_attempt_and_old_results_stay() {
        let t0 = Instant::now();
        let key = (ip("192.168.1.10"), 5000, ip("173.194.0.1"), 443);
        let t = Tries::default();
        t.syn(key, false, t0);
        t.inbound(&reply(&key, 0x12));
        t.hello(&key, Hello::Treated, t0);
        t.syn(key, false, t0);
        let n = t.view(&[key.2], &HashMap::new(), t0 + REPLY_WAIT).list[0].clone();
        assert_eq!((n.tries, n.repeats, n.answered, n.silent), (2, 0, 1, 1));
        let before = (ip("192.168.1.10"), 5001, ip("173.194.0.1"), 443);
        t.hello(&before, Hello::Seen, t0);
        let n = t.view(&[key.2], &HashMap::new(), t0 + REPLY_WAIT).list[0].clone();
        assert_eq!((n.tries, n.bare), (2, 1), "запрос в старом соединении — не новая попытка");
        for port in 0..MAX_TRIES as u16 + 10 {
            t.syn((key.0, port, key.2, 80), false, t0);
        }
        assert!(t.view(&[], &HashMap::new(), t0).missed > 0);
    }
}
