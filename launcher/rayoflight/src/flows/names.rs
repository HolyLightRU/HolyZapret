use super::freeze::FREEZE_KEEP;
use super::{Engine, MAX_MEMORY, Mode, NODE, node_key};
use crate::desync;
use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::time::{Duration, Instant};

pub const NAME_PROVEN: u32 = 64 * 1024;
pub const NAME_KEEP: Duration = Duration::from_secs(6 * 3600);
const STALLS: u8 = 2;
const STALLS_PROVEN: u8 = 3;
const MISSES: u8 = 2;
const AT: char = '@';

type Name = &'static str;

#[derive(Clone, Copy, Debug)]
struct Doubt {
    rcv: u32,
    count: u8,
    at: Instant,
}

#[derive(Default)]
pub(super) struct Names {
    here: HashMap<String, Name>,
    proven: HashSet<(String, Name)>,
    credited: HashSet<(String, Name)>,
    doubts: HashMap<(String, Name), Doubt>,
    misses: HashMap<(String, Name), u8>,
    bad: HashMap<String, (Vec<Name>, Instant)>,
}

impl Names {
    fn is_bad(&self, at: &str, name: Name) -> bool {
        self.bad.get(at).is_some_and(|(l, _)| l.contains(&name))
    }

    fn reject(&mut self, at: &str, name: Name, now: Instant) {
        if self.bad.len() >= MAX_MEMORY && !self.bad.contains_key(at) {
            self.bad.clear();
        }
        let (list, since) = self.bad.entry(at.to_string()).or_insert_with(|| (Vec::new(), now));
        *since = now;
        if !list.contains(&name) {
            list.push(name);
        }
        if self.here.get(at) == Some(&name) {
            self.here.remove(at);
        }
        let key = (at.to_string(), name);
        self.proven.remove(&key);
        self.doubts.remove(&key);
        self.misses.remove(&key);
    }

    pub(super) fn credit(&mut self, host: &str, name: Name) {
        if self.credited.len() < MAX_MEMORY {
            self.credited.insert((host.to_string(), name));
        }
    }

    pub(super) fn forget(&mut self, host: &str) {
        let mine = |k: &str| k == host || k.strip_prefix(host).is_some_and(|r| r.starts_with(AT));
        self.here.retain(|k, _| !mine(k));
        self.bad.retain(|k, _| !mine(k));
        self.proven.retain(|(k, _)| !mine(k));
        self.credited.retain(|(k, _)| !mine(k));
        self.doubts.retain(|(k, _), _| !mine(k));
        self.misses.retain(|(k, _), _| !mine(k));
    }

    pub(super) fn expire(&mut self, now: Instant) {
        if !self.bad.is_empty() {
            self.bad.retain(|_, (_, since)| now.saturating_duration_since(*since) < NAME_KEEP);
        }
        if !self.doubts.is_empty() {
            self.doubts.retain(|_, d| now.saturating_duration_since(d.at) < FREEZE_KEEP);
        }
    }

    pub(super) fn proven(&self, key: &str, name: Name) -> bool {
        self.proven.contains(&(key.to_string(), name))
    }

    pub(super) fn rows(&self) -> Vec<(String, Name, bool)> {
        let mut rows: Vec<(String, Name, bool)> = self.here.iter().map(|(k, n)| (k.clone(), *n, self.proven(k, n))).collect();
        rows.sort();
        rows
    }

    pub(super) fn load(&mut self, key: &str, name: Name, proven: bool) -> bool {
        if proven && self.proven.len() < MAX_MEMORY {
            self.proven.insert((key.to_string(), name));
        }
        let local = key.contains(AT);
        if local && self.here.len() < MAX_MEMORY {
            self.here.insert(key.to_string(), name);
        }
        local
    }
}

fn place(host: &str, ip: &IpAddr) -> String {
    let node = node_key(ip);
    format!("{host}{AT}{}", node.strip_prefix(NODE).unwrap_or(&node))
}

fn near(a: u32, b: u32) -> bool {
    a.abs_diff(b) as u64 * 4 <= a.max(b) as u64
}

impl<A: Clone> Engine<A> {
    pub fn name_at(&self, host: Option<&str>, ip: &IpAddr) -> (Name, bool) {
        let usual = self.fake_name(host);
        let (Mode::Adaptive(_), Some(h)) = (&self.mode, host) else { return (usual, false) };
        let at = place(h, ip);
        if let Some(n) = self.names.here.get(&at).filter(|n| !self.names.is_bad(&at, n)) {
            return (n, true);
        }
        let Some((bad, _)) = self.names.bad.get(&at) else { return (usual, false) };
        if bad.len() >= desync::NAME_TRIES || !bad.contains(&usual) {
            return (usual, false);
        }
        let tried = self.tried_names.get(h);
        self.best_name(|n| bad.contains(n) || tried.is_some_and(|t| t.contains(n))).map_or((usual, false), |n| (n, true))
    }

    pub(super) fn best_name(&self, skip: impl Fn(&Name) -> bool) -> Option<Name> {
        let score = |n: &str| {
            let (ok, fails) = self.name_rank.get(n).copied().unwrap_or_default();
            (ok as f32 + 1.0) / ((ok + fails) as f32 + 2.0)
        };
        desync::FAKE_NAMES
            .iter()
            .enumerate()
            .filter(|(_, n)| !skip(n))
            .max_by(|a, b| score(a.1).total_cmp(&score(b.1)).then_with(|| b.0.cmp(&a.0)))
            .map(|(_, n)| *n)
    }

    pub(super) fn swap_answered(&mut self, host: &str, ip: &IpAddr, name: Name) {
        let at = place(host, ip);
        self.names.misses.remove(&(at.clone(), name));
        if !self.names.is_bad(&at, name) && (self.names.here.len() < MAX_MEMORY || self.names.here.contains_key(&at)) {
            self.names.here.insert(at, name);
        }
    }

    pub(super) fn swap_missed(&mut self, host: &str, ip: &IpAddr, name: Name, now: Instant) {
        let at = place(host, ip);
        if self.names.misses.len() >= MAX_MEMORY {
            self.names.misses.clear();
        }
        let n = self.names.misses.entry((at.clone(), name)).or_default();
        *n += 1;
        if *n >= MISSES {
            self.names.reject(&at, name, now);
        }
    }

    pub(super) fn name_proven(&mut self, host: &str, ip: &IpAddr, name: Name) {
        let at = place(host, ip);
        self.names.doubts.remove(&(at.clone(), name));
        let key = if self.names.here.get(&at) == Some(&name) {
            at
        } else if self.site_names.get(host) == Some(&name) {
            host.to_string()
        } else {
            return;
        };
        if self.names.proven.len() < MAX_MEMORY {
            self.names.proven.insert((key, name));
        }
    }

    pub(super) fn name_stalled(&mut self, host: &str, ip: &IpAddr, name: Name, opened: Instant, rcv: u32, now: Instant) -> bool {
        if !matches!(self.mode, Mode::Adaptive(_)) {
            return false;
        }
        let at = place(host, ip);
        if self.names.is_bad(&at, name) {
            return false;
        }
        let trusted = self.names.proven(&at, name) || self.names.proven(host, name);
        let need = if trusted { STALLS_PROVEN } else { STALLS };
        let key = (at.clone(), name);
        if self.names.doubts.len() >= MAX_MEMORY && !self.names.doubts.contains_key(&key) {
            self.names.doubts.clear();
        }
        let count = match self.names.doubts.get_mut(&key).filter(|d| now.saturating_duration_since(d.at) < FREEZE_KEEP) {
            Some(d) if opened < d.at => return false,
            Some(d) => {
                d.count = if near(d.rcv, rcv) { d.count + 1 } else { 1 };
                (d.rcv, d.at) = (rcv, now);
                d.count
            }
            None => {
                self.names.doubts.insert(key, Doubt { rcv, count: 1, at: now });
                1
            }
        };
        if count < need {
            return false;
        }
        self.names.reject(&at, name, now);
        if self.names.credited.remove(&(host.to_string(), name)) {
            if let Some(r) = self.name_rank.get_mut(name) {
                r.0 = r.0.saturating_sub(1);
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_similar_sizes_count_as_the_same_stall() {
        assert!(near(16_000, 15_000) && near(24_000, 18_000) && near(0, 0));
        assert!(!near(13_000, 30_000) && !near(24_000, 17_000));
    }

    #[test]
    fn place_is_the_site_and_its_neighbour_addresses() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        assert_eq!(place("a.com", &ip("87.253.59.34")), "a.com@87.253.59");
        assert_eq!(place("a.com", &ip("87.253.59.200")), "a.com@87.253.59");
        assert_ne!(place("a.com", &ip("87.253.60.34")), place("a.com", &ip("87.253.59.34")));
        assert_eq!(place("a.com", &ip("2a00:1450:4010::1")), "a.com@2a00:1450:4010");
    }

    #[test]
    fn forgetting_a_site_keeps_its_neighbours() {
        let mut n = Names::default();
        let now = Instant::now();
        assert!(n.load("a.com@1.2.3", "vk.com", true) && !n.load("a.com", "max.ru", true));
        assert!(n.load("aa.com@1.2.3", "vk.com", false) && n.load("a.com.ru@1.2.3", "vk.com", false));
        n.reject("a.com@5.6.7", "vk.com", now);
        n.forget("a.com");
        assert_eq!(n.rows(), vec![("a.com.ru@1.2.3".to_string(), "vk.com", false), ("aa.com@1.2.3".to_string(), "vk.com", false)]);
        assert!(n.bad.is_empty() && !n.proven("a.com", "max.ru"));
        n.reject("aa.com@1.2.3", "vk.com", now);
        assert!(n.is_bad("aa.com@1.2.3", "vk.com") && n.rows().len() == 1);
        n.expire(now + NAME_KEEP);
        assert!(n.bad.is_empty(), "через 6 часов имя можно пробовать снова");
    }
}
