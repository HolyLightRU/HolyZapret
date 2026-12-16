use crate::packet::{self, Opts, Tcp, Timestamps};
use crate::tls;

pub const FAKE_DEFAULT: &[u8] = include_bytes!("../assets/fake_tls_default.bin");
pub const PATTERN_MAX_RU: &[u8] = include_bytes!("../assets/pattern_max_ru.bin");
pub const PATTERN_4PDA: &[u8] = include_bytes!("../assets/pattern_4pda.bin");
pub const FAKE_NAMES: [&str; 8] = ["max.ru", "fonts.google.com", "gosuslugi.ru", "yandex.ru", "sberbank.ru", "mail.ru", "vk.com", "www.microsoft.com"];
pub const NAME_TRIES: usize = 3;
pub const SNI_POOL: [&str; 8] = ["www.google.com", "www.microsoft.com", "www.bing.com", "yandex.ru", "vk.com", "mail.ru", "www.apple.com", "ok.ru"];
pub const BADSEQ_INCREMENT: i32 = -10000;
pub const BADSEQ_ACK_INCREMENT: i32 = -66000;
const MAX_PART: usize = 1400;
const MIN_SEQOVL: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fooling {
    Ts,
    Badseq,
    Md5sig,
    Ttl,
    Badsum,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Split {
    Pos(usize),
    SniMiddle,
    Random,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Technique {
    pub name: &'static str,
    pub label: &'static str,
    pub fooling: Fooling,
    pub repeats: (usize, usize),
    pub random_sni: bool,
    pub split: Split,
    pub disorder: bool,
    pub whole: bool,
    pub seq_shift: i32,
    pub sni: Option<&'static str>,
    pub seqovl: Option<usize>,
    pub midsld: bool,
    pub decoys: usize,
    pub autottl: bool,
    pub pattern: Option<&'static [u8]>,
    pub wssize: bool,
    pub copy: bool,
    pub pooled: bool,
    pub pause_ms: u16,
    pub rst_first: bool,
    pub blob: Option<&'static [u8]>,
    pub multi: bool,
    pub mid_back: usize,
}

pub const GENERAL: Technique = Technique {
    name: "general",
    label: "как general",
    fooling: Fooling::Ts,
    repeats: (8, 8),
    random_sni: false,
    split: Split::Pos(1),
    disorder: false,
    whole: false,
    seq_shift: BADSEQ_INCREMENT,
    sni: None,
    seqovl: None,
    midsld: false,
    decoys: 0,
    autottl: false,
    pattern: None,
    wssize: false,
    copy: false,
    pooled: false,
    pause_ms: 0,
    rst_first: false,
    blob: None,
    multi: false,
    mid_back: 0,
};
pub const SNI_VK: Technique = Technique { name: "sni-vk", label: "фейк с именем vk.com", sni: Some("vk.com"), ..GENERAL };
pub const SNI_FONTS: Technique = Technique { name: "sni-fonts", label: "фейк с именем fonts.google.com", sni: Some("fonts.google.com"), ..GENERAL };
pub const SNI_MAX: Technique = Technique { name: "sni-max", label: "фейк с именем max.ru", sni: Some("max.ru"), ..GENERAL };
pub const FAKEDSPLIT: Technique =
    Technique { name: "fakedsplit", label: "фейк и ложные части", fooling: Fooling::Badseq, seqovl: Some(0), decoys: 8, ..GENERAL };
pub const FAKEDSPLIT_TTL: Technique =
    Technique { name: "fakedsplit-ttl", label: "ложные части с коротким TTL", fooling: Fooling::Badseq, repeats: (0, 0), seqovl: Some(0), decoys: 8, autottl: true, ..GENERAL };
pub const OVERLAP_2: Technique =
    Technique { name: "overlap-2", label: "наложение 652 после 2 байт", repeats: (0, 0), split: Split::Pos(2), seqovl: Some(652), pattern: Some(PATTERN_MAX_RU), ..GENERAL };
pub const OVERLAP_SLD: Technique =
    Technique { name: "overlap-sld", label: "наложение и разрез домена", repeats: (0, 0), midsld: true, pattern: Some(PATTERN_MAX_RU), ..GENERAL };
pub const FAKE_TS: Technique = Technique { name: "fake-ts", label: "только фейки ts", repeats: (6, 6), whole: true, ..GENERAL };
pub const OVERLAP: Technique = Technique { name: "overlap", label: "наложение без фейка", repeats: (0, 0), pattern: Some(PATTERN_4PDA), ..GENERAL };
pub const OVERLAP_MAX: Technique = Technique { name: "overlap-max", label: "наложение с узором max.ru", pattern: Some(PATTERN_MAX_RU), ..OVERLAP };
pub const FAKE_ONLY: Technique =
    Technique { name: "fake-only", label: "только фейки", fooling: Fooling::Badseq, repeats: (6, 6), whole: true, seq_shift: 2, sni: Some("www.microsoft.com"), ..GENERAL };
pub const PAUSE: Technique = Technique { name: "pause", label: "пауза после фейка", pause_ms: 250, ..GENERAL };
pub const FAKE_RST: Technique = Technique { name: "fake-rst", label: "ложный сброс перед ClientHello", rst_first: true, ..GENERAL };
pub const RST_REPEATS: usize = 2;
pub const POOLED: Technique = Technique { name: "sni-pool", label: "фейк с другим именем", pooled: true, ..GENERAL };
pub const FAKE_COPY: Technique = Technique { name: "fake-copy", label: "фейк — копия ClientHello", copy: true, ..GENERAL };
pub const WSSIZE: Technique = Technique { name: "wssize", label: "сжатое окно", wssize: true, ..GENERAL };
pub const WSS_BYTES: u16 = 256;
pub const WSS_PACKETS: u8 = 64;

pub fn wss_window(scale: Option<u8>) -> u16 {
    match scale {
        Some(s) => (WSS_BYTES >> s.min(15)).max(1),
        None => WSS_BYTES,
    }
}

pub const SPLIT: Technique = Technique { name: "split", label: "разрез без фейков", repeats: (0, 0), seqovl: Some(0), split: Split::SniMiddle, ..GENERAL };
pub const SNI_SPLIT: Technique = Technique { name: "sni-split", label: "разрез по имени сайта", split: Split::SniMiddle, ..GENERAL };
pub const RANDOM: Technique = Technique { name: "random", label: "случайный рисунок", repeats: (6, 10), random_sni: true, split: Split::Random, ..GENERAL };
pub const BADSEQ: Technique = Technique { name: "badseq", label: "фейк с неверным seq", fooling: Fooling::Badseq, ..GENERAL };
pub const MD5SIG: Technique = Technique { name: "md5sig", label: "фейк с подписью md5", fooling: Fooling::Md5sig, ..GENERAL };
pub const TTL: Technique = Technique { name: "ttl", label: "фейк с коротким TTL", fooling: Fooling::Ttl, ..GENERAL };
pub const BADSUM: Technique = Technique { name: "badsum", label: "фейк с неверной суммой", fooling: Fooling::Badsum, ..GENERAL };
pub const DISORDER: Technique = Technique { name: "disorder", label: "части в обратном порядке", disorder: true, ..GENERAL };
pub const NONE: Technique = Technique { name: "none", label: "без обхода", ..GENERAL };
pub const WARP: Technique = Technique { name: "warp", label: "через WARP", ..GENERAL };
pub const TECHNIQUES: [Technique; 25] = [
    GENERAL,
    SNI_SPLIT,
    RANDOM,
    BADSEQ,
    MD5SIG,
    TTL,
    BADSUM,
    DISORDER,
    OVERLAP,
    FAKE_ONLY,
    SNI_VK,
    SNI_FONTS,
    SNI_MAX,
    FAKEDSPLIT,
    FAKEDSPLIT_TTL,
    OVERLAP_MAX,
    OVERLAP_2,
    OVERLAP_SLD,
    FAKE_TS,
    SPLIT,
    WSSIZE,
    POOLED,
    FAKE_COPY,
    PAUSE,
    FAKE_RST,
];
pub const YT_WS: Technique =
    Technique { name: "yt-ws", label: "маленькое окно", fooling: Fooling::Badseq, repeats: (5, 5), blob: Some(&[0; 4]), seqovl: Some(0), disorder: true, midsld: true, multi: true, ..GENERAL };
pub const YT_WS2: Technique = Technique { name: "yt-ws2", label: "маленькое окно, без фейков", repeats: (0, 0), mid_back: 1, ..YT_WS };

pub fn video(name: &str) -> Option<Technique> {
    match name {
        "ws" => Some(YT_WS),
        "ws2" => Some(YT_WS2),
        _ => None,
    }
}

pub fn is_video(tech: &str) -> bool {
    tech.starts_with("yt-")
}

pub const MIN_FAKE_TTL: u8 = 3;
pub const MAX_FAKE_TTL: u8 = 20;

pub fn fake_ttl(hops: Option<u8>) -> Option<u8> {
    hops.filter(|h| *h > MIN_FAKE_TTL).map(|h| (h - 1).min(MAX_FAKE_TTL))
}

impl Technique {
    pub fn by_name(&self) -> bool {
        !self.whole && !self.multi && (self.midsld || self.split == Split::SniMiddle)
    }

    pub fn late_cut(&self, hello: &[u8], first_len: usize) -> Option<usize> {
        let (at, len) = tls::sni_range(hello).filter(|(at, _)| self.by_name() && *at >= first_len)?;
        let pos = if self.split == Split::SniMiddle { at + len.max(2) / 2 } else { midsld(hello)? };
        (pos > at && pos < at + len).then_some(pos)
    }
}

pub fn technique(name: &str) -> Option<Technique> {
    TECHNIQUES.iter().copied().find(|t| t.name.eq_ignore_ascii_case(name))
}

pub fn by_name(name: &str) -> Technique {
    [YT_WS, YT_WS2].into_iter().find(|t| t.name == name).or_else(|| technique(name)).unwrap_or(GENERAL)
}

#[derive(Clone, Debug)]
pub struct Config {
    pub fake: Vec<u8>,
    pub pool: Vec<Vec<u8>>,
    pub ts_increment: i32,
    pub seqovl_pattern: Vec<u8>,
    pub seqovl: usize,
    pub fake_http: Vec<u8>,
    pub fake_voice: Vec<u8>,
    pub fake_game_udp: Vec<u8>,
}

impl Config {
    pub fn general(seqovl_pattern: Vec<u8>) -> Option<Config> {
        if seqovl_pattern.is_empty() {
            return None;
        }
        Some(Config {
            fake: tls::with_sni(FAKE_DEFAULT, "www.google.com")?,
            pool: SNI_POOL.iter().filter_map(|s| tls::with_sni(FAKE_DEFAULT, s)).collect(),
            ts_increment: -600000,
            seqovl_pattern,
            seqovl: 681,
            fake_http: Vec::new(),
            fake_voice: Vec::new(),
            fake_game_udp: Vec::new(),
        })
    }
}

pub fn pick(n: usize, rnd: &mut dyn FnMut(&mut [u8])) -> usize {
    if n <= 1 {
        return 0;
    }
    let mut b = [0u8; 2];
    rnd(&mut b);
    u16::from_be_bytes(b) as usize % n
}

fn base_fake<'a>(cfg: &'a Config, tech: &Technique, rnd: &mut dyn FnMut(&mut [u8])) -> &'a [u8] {
    if tech.random_sni && !cfg.pool.is_empty() { &cfg.pool[pick(cfg.pool.len(), rnd)] } else { &cfg.fake }
}

pub fn fake_from(base: &[u8], hello: &[u8], rnd: &mut dyn FnMut(&mut [u8])) -> Vec<u8> {
    let mut f = base.to_vec();
    let n = f.len();
    if n > 11 {
        rnd(&mut f[11..43.min(n)]);
    }
    let Some(&sid) = f.get(43) else { return f };
    let end = (44 + sid as usize).min(n);
    rnd(&mut f[44.min(end)..end]);
    if let Some(real) = tls::session_id(hello).filter(|s| 44 + s.len() == end) {
        f[44..end].copy_from_slice(real);
    }
    f
}

pub fn copy_fake(hello: &[u8], name: &str) -> Option<Vec<u8>> {
    let f = tls::with_sni(hello, name)?;
    Some(tls::resized(&f, hello.len()).unwrap_or(f))
}

pub fn named_fake(cfg: &Config, tech: &Technique, hello: &[u8], name: &str, rnd: &mut dyn FnMut(&mut [u8])) -> Vec<u8> {
    let template = || tls::with_sni(&cfg.fake, name).unwrap_or_else(|| cfg.fake.clone());
    let base = if tech.copy { copy_fake(hello, name).filter(|c| c.len() >= 44).unwrap_or_else(template) } else { template() };
    fake_from(&base, hello, rnd)
}

pub fn fake_for(cfg: &Config, hello: &[u8], rnd: &mut dyn FnMut(&mut [u8])) -> Vec<u8> {
    fake_from(&cfg.fake, hello, rnd)
}

fn pattern(p: &[u8], n: usize) -> Vec<u8> {
    p.iter().copied().cycle().take(n).collect()
}

pub fn first_ip_id(orig: &Tcp, rnd: &mut dyn FnMut(&mut [u8])) -> u16 {
    if orig.v6 || orig.ip_id != 0 {
        return orig.ip_id;
    }
    let mut b = [0u8; 2];
    rnd(&mut b);
    u16::from_be_bytes(b).max(1)
}

pub fn next_ip_id(id: u16) -> u16 {
    match id.wrapping_add(1) {
        0 => 1,
        v => v,
    }
}

pub fn split_pos(tech: &Technique, hello: &[u8], data_len: usize, rnd: &mut dyn FnMut(&mut [u8])) -> usize {
    let limit = data_len.saturating_sub(1);
    if limit == 0 {
        return 0;
    }
    let pos = match tech.split {
        Split::Pos(p) => p,
        Split::SniMiddle => tls::sni_range(hello).map(|(at, len)| at + len.max(2) / 2).unwrap_or(1),
        Split::Random => {
            let top = tls::sni_range(hello).map(|(at, len)| at + len).unwrap_or(limit).min(limit).max(1);
            1 + pick(top, rnd)
        }
    };
    if pos == 0 || pos > limit { 1 } else { pos }
}

pub struct Out {
    pub packets: Vec<Vec<u8>>,
    pub next_ip_id: u16,
    pub split_pos: usize,
    pub fallback: Option<&'static str>,
    pub fakes: usize,
}

fn fooling_for(tech: &Technique, has_ts: bool, ttl: Option<u8>) -> (Fooling, Option<&'static str>) {
    match tech.fooling {
        Fooling::Ts if !has_ts && ttl.is_some() => (Fooling::Ttl, Some("ttl")),
        Fooling::Ts if !has_ts => (Fooling::Badseq, Some("badseq")),
        Fooling::Ttl if ttl.is_none() && has_ts => (Fooling::Ts, Some("ts")),
        Fooling::Ttl if ttl.is_none() => (Fooling::Badseq, Some("badseq")),
        f => (f, None),
    }
}

pub fn first_segment(orig: &Tcp, hello: &[u8], cfg: &Config, tech: &Technique, hops: Option<u8>, rnd: &mut dyn FnMut(&mut [u8])) -> Option<Out> {
    first_segment_with(orig, hello, cfg, tech, hops, None, rnd)
}

pub fn first_segment_with(
    orig: &Tcp,
    hello: &[u8],
    cfg: &Config,
    tech: &Technique,
    hops: Option<u8>,
    fake_blob: Option<&[u8]>,
    rnd: &mut dyn FnMut(&mut [u8]),
) -> Option<Out> {
    let data = orig.payload();
    if data.len() <= 1 {
        return None;
    }
    let pos = split_pos(tech, hello, data.len(), rnd);
    let mut ip_id = first_ip_id(orig, rnd);
    let (lo, hi) = tech.repeats;
    let repeats = lo + pick(hi.saturating_sub(lo) + 1, rnd);
    let mut packets = Vec::with_capacity(repeats + 2);
    let ttl = fake_ttl(hops);
    let (fooling, fallback) = fooling_for(tech, orig.ts.is_some(), ttl);
    let fallback = fallback.filter(|_| repeats > 0 || tech.decoys > 0);
    let fooled_ts = orig.ts.map(|ts| Timestamps { val: ts.val.wrapping_add(cfg.ts_increment as u32), ecr: ts.ecr });
    let plain = Opts { md5: None, ts: orig.ts };
    let (seq, ack, opts) = match fooling {
        Fooling::Ts => (orig.seq, orig.ack, Opts { md5: None, ts: fooled_ts }),
        Fooling::Ttl => (orig.seq, orig.ack, Opts { md5: None, ts: fooled_ts }),
        Fooling::Badseq => (orig.seq.wrapping_add(tech.seq_shift as u32), orig.ack.wrapping_add(BADSEQ_ACK_INCREMENT as u32), plain),
        Fooling::Md5sig => {
            let mut m = [0u8; 16];
            rnd(&mut m);
            (orig.seq, orig.ack, Opts { md5: Some(m), ts: orig.ts })
        }
        Fooling::Badsum => (orig.seq, orig.ack, plain),
    };
    let shift = seq.wrapping_sub(orig.seq);
    let dress = |pkt: &mut Vec<u8>| {
        if fooling == Fooling::Ttl || tech.autottl {
            if let Some(t) = ttl {
                packet::set_ttl(pkt, t);
            }
        }
        if fooling == Fooling::Badsum {
            packet::break_tcp_sum(pkt);
        }
    };
    if tech.rst_first {
        let mut rst = packet::segment_ex(orig, orig.seq.wrapping_add(BADSEQ_INCREMENT as u32), orig.ack, &plain, ip_id, &[]);
        packet::set_flags(&mut rst, 0x14);
        for _ in 0..RST_REPEATS {
            packets.push(rst.clone());
        }
    }
    if repeats > 0 {
        let fake = match fake_blob {
            Some(f) => f.to_vec(),
            None if tech.copy => named_fake(cfg, tech, hello, tech.sni.unwrap_or("www.google.com"), rnd),
            None => {
                let base = match tech.sni {
                    Some(name) => tls::with_sni(&cfg.fake, name).unwrap_or_else(|| cfg.fake.clone()),
                    None => base_fake(cfg, tech, rnd).to_vec(),
                };
                fake_from(&base, hello, rnd)
            }
        };
        let round: Vec<Vec<u8>> = fake
            .chunks(MAX_PART)
            .enumerate()
            .map(|(i, chunk)| {
                let mut pkt = packet::segment_ex(orig, seq.wrapping_add((i * MAX_PART) as u32), ack, &opts, ip_id, chunk);
                dress(&mut pkt);
                pkt
            })
            .collect();
        for _ in 0..repeats {
            packets.extend(round.iter().cloned());
        }
        if !orig.v6 {
            ip_id = next_ip_id(ip_id);
        }
    }
    let fakes = packets.len();
    if tech.whole {
        for (i, chunk) in data.chunks(MAX_PART).enumerate() {
            packets.push(packet::segment(orig, orig.seq.wrapping_add((i * MAX_PART) as u32), orig.ts, ip_id, chunk));
            if !orig.v6 {
                ip_id = next_ip_id(ip_id);
            }
        }
        return Some(Out { packets, next_ip_id: ip_id, split_pos: data.len(), fallback, fakes });
    }
    let room = MAX_PART.saturating_sub(pos);
    let want = tech.seqovl.unwrap_or(cfg.seqovl);
    let seqovl = if want > 0 && room >= MIN_SEQOVL { want.min(room) } else { 0 };
    let mut part1 = pattern(tech.pattern.unwrap_or(&cfg.seqovl_pattern), seqovl);
    part1.extend_from_slice(&data[..pos]);
    let mut parts = vec![(orig.seq.wrapping_sub(seqovl as u32), part1, pos)];
    match midsld(hello).filter(|m| tech.midsld && *m > pos && *m < data.len()) {
        Some(mid) => {
            parts.push((orig.seq.wrapping_add(pos as u32), data[pos..mid].to_vec(), mid - pos));
            parts.push((orig.seq.wrapping_add(mid as u32), data[mid..].to_vec(), data.len() - mid));
        }
        None => parts.push((orig.seq.wrapping_add(pos as u32), data[pos..].to_vec(), data.len() - pos)),
    }
    if tech.disorder {
        parts.reverse();
    }
    for (s, d, real) in parts {
        let mut decoy = Vec::new();
        if tech.decoys > 0 {
            let at = s.wrapping_add((d.len() - real) as u32).wrapping_add(shift);
            let mut p = packet::segment_ex(orig, at, ack, &opts, ip_id, &vec![0u8; real]);
            dress(&mut p);
            decoy = vec![p; tech.decoys];
        }
        packets.extend(decoy.iter().cloned());
        packets.push(packet::segment(orig, s, orig.ts, ip_id, &d));
        packets.extend(decoy);
        if !orig.v6 {
            ip_id = next_ip_id(ip_id);
        }
    }
    Some(Out { packets, next_ip_id: ip_id, split_pos: pos, fallback, fakes })
}

pub fn multi_disorder(orig: &Tcp, data: &[u8], hello: &[u8], tech: &Technique, rnd: &mut dyn FnMut(&mut [u8])) -> Option<Out> {
    if data.len() <= 1 {
        return None;
    }
    let mut ip_id = first_ip_id(orig, rnd);
    let mut next_id = || {
        let id = ip_id;
        if !orig.v6 {
            ip_id = next_ip_id(ip_id);
        }
        id
    };
    let mut packets = Vec::new();
    if let Some(blob) = tech.blob.filter(|_| tech.repeats.0 > 0) {
        let (seq, ack) = (orig.seq.wrapping_add(tech.seq_shift as u32), orig.ack.wrapping_add(BADSEQ_ACK_INCREMENT as u32));
        let fake = packet::segment_ex(orig, seq, ack, &Opts { md5: None, ts: orig.ts }, next_id(), blob);
        packets = vec![fake; tech.repeats.0];
    }
    let fakes = packets.len();
    let mid = midsld(hello).map(|m| m - tech.mid_back).filter(|m| *m > 1 && *m < data.len());
    let mut edges = vec![0, 1];
    edges.extend(mid);
    edges.push(data.len());
    let mut parts: Vec<(usize, &[u8])> = Vec::new();
    for w in edges.windows(2) {
        parts.extend(data[w[0]..w[1]].chunks(MAX_PART).enumerate().map(|(i, c)| (w[0] + i * MAX_PART, c)));
    }
    for (at, part) in parts.into_iter().rev() {
        packets.push(packet::segment(orig, orig.seq.wrapping_add(at as u32), orig.ts, next_id(), part));
    }
    Some(Out { packets, next_ip_id: next_id(), split_pos: 1, fallback: None, fakes })
}

fn midsld(hello: &[u8]) -> Option<usize> {
    let (at, len) = tls::sni_range(hello)?;
    let host = std::str::from_utf8(&hello[at..at + len]).ok()?.trim_end_matches('.');
    let labels: Vec<&str> = host.split('.').collect();
    let n = labels.len();
    if n < 2 || labels[n - 2].len() < 2 {
        return None;
    }
    let start = host.len() - labels[n - 1].len() - 1 - labels[n - 2].len();
    Some(at + start + labels[n - 2].len() / 2)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packet::tests::sample_v4;

    fn google() -> Vec<u8> {
        std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../bin/tls_clienthello_www_google_com.bin")).unwrap()
    }

    fn zeros(b: &mut [u8]) {
        b.fill(0xAB);
    }

    #[test]
    fn video_techniques_cut_the_whole_hello_in_reverse_order() {
        let host = "rr1---sn-4g5lznl7.googlevideo.com";
        let short = tls::with_sni(FAKE_DEFAULT, host).unwrap();
        let long = tls::with_padding(&short, 1800).unwrap();
        let mut rnd = zeros;
        for hello in [&short, &long] {
            for (tech, fakes) in [(YT_WS, 5), (YT_WS2, 0)] {
                let raw = sample_v4(&hello[..hello.len().min(1400)], true);
                let o = packet::parse(&raw).unwrap();
                let out = multi_disorder(&o, hello, hello, &tech, &mut rnd).unwrap();
                assert_eq!(out.fakes, fakes);
                assert!(out.packets.iter().all(|p| packet::checksums_ok(p)));
                for f in &out.packets[..fakes] {
                    let f = packet::parse(f).unwrap();
                    assert_eq!((f.payload(), f.seq, f.ack), (&[0u8; 4][..], o.seq.wrapping_sub(10000), o.ack.wrapping_sub(66000)));
                }
                let parts: Vec<Tcp> = out.packets[fakes..].iter().map(|p| packet::parse(p).unwrap()).collect();
                assert!(parts.windows(2).all(|w| w[0].seq > w[1].seq), "части идут с конца");
                let back: Vec<u8> = parts.iter().rev().flat_map(|p| p.payload().to_vec()).collect();
                assert_eq!(&back, hello);
                assert_eq!(parts.last().unwrap().payload(), &hello[..1]);
                let mid = midsld(hello).unwrap() - tech.mid_back;
                assert!(parts.iter().any(|p| p.seq == o.seq + mid as u32));
                assert!(parts.iter().all(|p| p.payload().len() <= MAX_PART && !p.payload().windows(11).any(|w| w == b"googlevideo")));
            }
        }
        assert_eq!((by_name("yt-ws2"), by_name("ttl"), by_name("nope")), (YT_WS2, TTL, GENERAL));
        assert!(technique("yt-ws").is_none() && is_video("yt-ws") && !is_video("wssize"));
    }

    #[test]
    fn general_config_matches_winws() {
        let c = Config::general(google()).unwrap();
        assert_eq!((c.fake.len(), GENERAL.repeats, c.ts_increment, c.seqovl, GENERAL.split), (677, (8, 8), -600000, 681, Split::Pos(1)));
        assert_eq!(tls::sni(&c.fake).as_deref(), Some("www.google.com"));
        assert_eq!(pattern(&c.seqovl_pattern, 681), google());
        assert_eq!(pattern(b"ab", 5), b"ababa");
        assert_eq!(c.pool.len(), SNI_POOL.len());
        assert!(c.pool.iter().zip(SNI_POOL).all(|(f, s)| tls::sni(f).as_deref() == Some(s)));
        assert_eq!(technique("SNI-split"), Some(SNI_SPLIT));
        assert_eq!(technique("nope"), None);
    }

    #[test]
    fn fake_gets_random_and_real_session_id() {
        let c = Config::general(google()).unwrap();
        let hello = tls::with_sni(FAKE_DEFAULT, "www.youtube.com").unwrap();
        let mut rnd = zeros;
        let f = fake_for(&c, &hello, &mut rnd);
        assert_eq!(&f[11..43], &[0xAB; 32]);
        assert_eq!(&f[44..76], tls::session_id(&hello).unwrap());
        assert_eq!(tls::sni(&f).as_deref(), Some("www.google.com"));
        let mut short = hello.clone();
        short[43] = 16;
        let f = fake_for(&c, &short, &mut rnd);
        assert_eq!(&f[44..76], &[0xAB; 32]);
    }

    #[test]
    fn general_order_and_fields() {
        let c = Config::general(google()).unwrap();
        let hello = tls::with_sni(FAKE_DEFAULT, "www.youtube.com").unwrap();
        let raw = sample_v4(&hello, true);
        let o = packet::parse(&raw).unwrap();
        let mut rnd = zeros;
        let out = first_segment(&o, &hello, &c, &GENERAL, None, &mut rnd).unwrap();
        assert_eq!(out.fallback, None);
        assert_eq!(out.packets.len(), 10);
        let ps: Vec<Tcp> = out.packets.iter().map(|p| packet::parse(p).unwrap()).collect();
        for f in &ps[..8] {
            assert_eq!((f.seq, f.ip_id, f.payload().len()), (1000, 0x1234, 677));
            assert_eq!(f.ts.unwrap().val, 0x1000u32.wrapping_sub(600000));
        }
        assert_eq!(out.packets[0], out.packets[7]);
        assert_eq!((ps[8].seq, ps[8].ip_id, ps[8].payload().len()), (1000u32.wrapping_sub(681), 0x1235, 682));
        assert_eq!(&ps[8].payload()[..681], &google()[..]);
        assert_eq!(ps[8].payload()[681], 0x16);
        assert_eq!((ps[9].seq, ps[9].ip_id), (1001, 0x1236));
        assert_eq!(ps[9].payload(), &hello[1..]);
        assert_eq!(ps[8].ts, o.ts);
        assert_eq!(out.next_ip_id, 0x1237);
        assert!(out.packets.iter().all(|p| packet::checksums_ok(p)));
    }

    #[test]
    fn no_timestamps_falls_back_and_other_foolings_work() {
        let c = Config::general(google()).unwrap();
        let hello = tls::with_sni(FAKE_DEFAULT, "www.youtube.com").unwrap();
        let raw = sample_v4(&hello, false);
        let o = packet::parse(&raw).unwrap();
        let mut rnd = zeros;
        let out = first_segment(&o, &hello, &c, &GENERAL, None, &mut rnd).unwrap();
        assert_eq!((out.fallback, out.packets.len()), (Some("badseq"), 10));
        let f = packet::parse(&out.packets[0]).unwrap();
        assert_eq!((f.seq, f.ts), (1000u32.wrapping_sub(10000), None));
        let near = first_segment(&o, &hello, &c, &GENERAL, Some(12), &mut rnd).unwrap();
        assert_eq!(near.fallback, Some("ttl"));
        let f = packet::parse(&near.packets[0]).unwrap();
        assert_eq!((f.seq, f.ttl, f.ts), (1000, 11, None));
        assert!(packet::checksums_ok(&near.packets[0]));
        let bad = first_segment(&o, &hello, &c, &BADSEQ, None, &mut rnd).unwrap();
        assert_eq!(bad.fallback, None);
        let f = packet::parse(&bad.packets[0]).unwrap();
        assert_eq!((f.seq, f.ack, f.ts), (1000u32.wrapping_sub(10000), 7777u32.wrapping_sub(66000), None));
        let md5 = first_segment(&o, &hello, &c, &MD5SIG, None, &mut rnd).unwrap();
        let f = packet::parse(&md5.packets[0]).unwrap();
        assert_eq!((f.seq, f.tcp_len), (1000, 40));
        assert_eq!(&md5.packets[0][40..42], &[19, 18]);
        let tiny = sample_v4(b"\x16", true);
        assert!(first_segment(&packet::parse(&tiny).unwrap(), &hello, &c, &GENERAL, None, &mut rnd).is_none());
    }

    #[test]
    fn ttl_badsum_and_disorder() {
        let c = Config::general(google()).unwrap();
        let hello = tls::with_sni(FAKE_DEFAULT, "www.youtube.com").unwrap();
        let raw = sample_v4(&hello, true);
        let o = packet::parse(&raw).unwrap();
        let mut rnd = zeros;
        assert_eq!((fake_ttl(Some(12)), fake_ttl(Some(40)), fake_ttl(Some(3)), fake_ttl(None)), (Some(11), Some(20), None, None));
        let t = first_segment(&o, &hello, &c, &TTL, Some(12), &mut rnd).unwrap();
        assert_eq!(t.fallback, None);
        let f = packet::parse(&t.packets[0]).unwrap();
        assert_eq!((f.seq, f.ttl, f.ts.unwrap().val), (1000, 11, 0x1000u32.wrapping_sub(600000)));
        let parts: Vec<Tcp> = t.packets[8..].iter().map(|p| packet::parse(p).unwrap()).collect();
        assert!(parts.iter().all(|p| p.ttl == 128));
        let far = first_segment(&o, &hello, &c, &TTL, None, &mut rnd).unwrap();
        assert_eq!(far.fallback, Some("ts"));
        assert_eq!(packet::parse(&far.packets[0]).unwrap().ttl, 128);
        let s = first_segment(&o, &hello, &c, &BADSUM, None, &mut rnd).unwrap();
        assert!(!packet::checksums_ok(&s.packets[0]));
        assert!(s.packets[8..].iter().all(|p| packet::checksums_ok(p)));
        let f = packet::parse(&s.packets[0]).unwrap();
        assert_eq!((f.seq, f.ts), (1000, o.ts));
        let d = first_segment(&o, &hello, &c, &DISORDER, None, &mut rnd).unwrap();
        let ps: Vec<Tcp> = d.packets.iter().map(|p| packet::parse(p).unwrap()).collect();
        assert_eq!((ps[8].seq, ps[8].ip_id), (1001, 0x1235));
        assert_eq!((ps[9].seq, ps[9].ip_id, ps[9].payload().len()), (1000u32.wrapping_sub(681), 0x1236, 682));
        assert_eq!(d.next_ip_id, 0x1237);
    }

    #[test]
    fn sni_split_cuts_inside_the_host_name() {
        let c = Config::general(google()).unwrap();
        let hello = tls::with_sni(FAKE_DEFAULT, "www.youtube.com").unwrap();
        let (at, len) = tls::sni_range(&hello).unwrap();
        let raw = sample_v4(&hello, true);
        let o = packet::parse(&raw).unwrap();
        let mut rnd = zeros;
        let out = first_segment(&o, &hello, &c, &SNI_SPLIT, None, &mut rnd).unwrap();
        assert_eq!(out.split_pos, at + len / 2);
        let ps: Vec<Tcp> = out.packets.iter().map(|p| packet::parse(p).unwrap()).collect();
        assert_eq!(ps[8].payload().len(), 681 + out.split_pos);
        assert_eq!(ps[9].seq, 1000 + out.split_pos as u32);
        assert!(!ps[8].payload().windows(15).any(|w| w == b"www.youtube.com"));
        assert!(!ps[9].payload().windows(15).any(|w| w == b"www.youtube.com"));
    }

    #[test]
    fn random_varies_but_stays_valid() {
        let c = Config::general(google()).unwrap();
        let hello = tls::with_sni(FAKE_DEFAULT, "www.youtube.com").unwrap();
        let raw = sample_v4(&hello, true);
        let o = packet::parse(&raw).unwrap();
        let (at, len) = tls::sni_range(&hello).unwrap();
        let mut seed = 1u32;
        let mut rnd = move |b: &mut [u8]| {
            for x in b.iter_mut() {
                seed = seed.wrapping_mul(1103515245).wrapping_add(12345);
                *x = (seed >> 16) as u8;
            }
        };
        let mut names = std::collections::HashSet::new();
        let mut repeats = std::collections::HashSet::new();
        let mut cuts = std::collections::HashSet::new();
        for _ in 0..60 {
            let out = first_segment(&o, &hello, &c, &RANDOM, None, &mut rnd).unwrap();
            let n = out.packets.len() - 2;
            assert!((6..=10).contains(&n));
            repeats.insert(n);
            assert!(out.split_pos >= 1 && out.split_pos <= at + len);
            cuts.insert(out.split_pos);
            names.insert(tls::sni(packet::parse(&out.packets[0]).unwrap().payload()).unwrap());
        }
        assert!(names.len() >= 4 && repeats.len() >= 3 && cuts.len() >= 10, "{names:?} {repeats:?} {}", cuts.len());
    }

    #[test]
    fn big_cut_shrinks_overlap_to_fit_mtu() {
        let c = Config::general(google()).unwrap();
        let mut rnd = zeros;
        let data = vec![0x16u8; 1460];
        let raw = sample_v4(&data, true);
        let o = packet::parse(&raw).unwrap();
        let far = Technique { split: Split::Pos(1200), ..GENERAL };
        let out = first_segment(&o, &data, &c, &far, None, &mut rnd).unwrap();
        let p1 = packet::parse(&out.packets[8]).unwrap();
        assert_eq!(p1.payload().len(), 1400);
        let very = Technique { split: Split::Pos(1380), ..GENERAL };
        let out = first_segment(&o, &data, &c, &very, None, &mut rnd).unwrap();
        assert_eq!(packet::parse(&out.packets[8]).unwrap().payload().len(), 1380);
    }

    #[test]
    fn fake_copy_keeps_the_shape_of_the_real_hello() {
        let c = Config::general(google()).unwrap();
        let real = tls::with_padding(&tls::with_sni(FAKE_DEFAULT, "media.soundcloud.example.com").unwrap(), 900).unwrap();
        let mut rnd = zeros;
        for name in FAKE_NAMES {
            let f = named_fake(&c, &FAKE_COPY, &real, name, &mut rnd);
            assert_eq!((f.len(), tls::sni(&f).as_deref()), (real.len(), Some(name)), "{name}");
            assert_eq!(tls::record_len(&f), Some(f.len()));
            assert_eq!(tls::session_id(&f), tls::session_id(&real));
        }
        let plain = named_fake(&c, &POOLED, &real, "max.ru", &mut rnd);
        assert_eq!((plain.len(), tls::sni(&plain).as_deref()), (c.fake.len() - "www.google.com".len() + "max.ru".len(), Some("max.ru")));
        let long = tls::with_padding(&real, 1800).unwrap();
        let shorter = tls::resized(&long, 1700).unwrap();
        assert_eq!((shorter.len(), tls::record_len(&shorter), tls::sni(&shorter)), (1700, Some(1700), tls::sni(&long)));
        let raw = sample_v4(&long[..1400], true);
        let o = packet::parse(&raw).unwrap();
        let out = first_segment(&o, &long, &c, &FAKE_COPY, None, &mut rnd).unwrap();
        let fakes: Vec<_> = out.packets.iter().map(|p| packet::parse(p).unwrap()).filter(|t| t.ts.map(|x| x.val) != o.ts.map(|x| x.val)).collect();
        assert_eq!(fakes.len(), 2 * GENERAL.repeats.0);
        assert_eq!((fakes[0].seq, fakes[0].payload().len(), fakes[1].seq, fakes[1].payload().len()), (o.seq, 1400, o.seq + 1400, 400));
        assert_eq!(tls::sni(&[fakes[0].payload(), fakes[1].payload()].concat()).as_deref(), Some("www.google.com"));
    }

    #[test]
    fn fake_rst_goes_first_and_cannot_close_the_real_connection() {
        let c = Config::general(google()).unwrap();
        let hello = tls::with_sni(FAKE_DEFAULT, "www.youtube.com").unwrap();
        let raw = sample_v4(&hello, true);
        let o = packet::parse(&raw).unwrap();
        let mut rnd = zeros;
        let out = first_segment(&o, &hello, &c, &FAKE_RST, None, &mut rnd).unwrap();
        let plain = first_segment(&o, &hello, &c, &GENERAL, None, &mut rnd).unwrap();
        assert_eq!((out.packets.len(), out.fakes, plain.fakes), (plain.packets.len() + RST_REPEATS, plain.fakes + RST_REPEATS, GENERAL.repeats.0));
        for p in &out.packets[..RST_REPEATS] {
            let t = packet::parse(p).unwrap();
            assert_eq!((t.flags, t.payload().len(), t.seq, t.ack), (0x14, 0, o.seq.wrapping_add(BADSEQ_INCREMENT as u32), o.ack));
            assert!(packet::checksums_ok(p));
        }
        assert_eq!(&out.packets[RST_REPEATS..], &plain.packets[..]);
    }

    #[test]
    fn ported_alt_techniques_have_their_shape() {
        let c = Config::general(google()).unwrap();
        let hello = tls::with_sni(FAKE_DEFAULT, "www.youtube.com").unwrap();
        let raw = sample_v4(&hello, true);
        let o = packet::parse(&raw).unwrap();
        let mut rnd = zeros;
        let bad_ack = 7777u32.wrapping_sub(66000);

        let out = first_segment(&o, &hello, &c, &SNI_VK, None, &mut rnd).unwrap();
        assert_eq!(out.packets.len(), 10);
        assert_eq!(tls::sni(packet::parse(&out.packets[0]).unwrap().payload()).as_deref(), Some("vk.com"));
        let out = first_segment(&o, &hello, &c, &SNI_FONTS, None, &mut rnd).unwrap();
        assert_eq!(tls::sni(packet::parse(&out.packets[0]).unwrap().payload()).as_deref(), Some("fonts.google.com"));
        let out = first_segment(&o, &hello, &c, &SNI_MAX, None, &mut rnd).unwrap();
        assert_eq!(tls::sni(packet::parse(&out.packets[0]).unwrap().payload()).as_deref(), Some("max.ru"));
        let out = first_segment(&o, &hello, &c, &FAKE_ONLY, None, &mut rnd).unwrap();
        assert_eq!(tls::sni(packet::parse(&out.packets[0]).unwrap().payload()).as_deref(), Some("www.microsoft.com"));

        let out = first_segment(&o, &hello, &c, &FAKEDSPLIT, None, &mut rnd).unwrap();
        assert_eq!(out.packets.len(), 8 + 17 + 17);
        let decoy = packet::parse(&out.packets[8]).unwrap();
        assert_eq!((decoy.seq, decoy.ack, decoy.payload()), (1000u32.wrapping_sub(10000), bad_ack, &[0u8][..]));
        let real = packet::parse(&out.packets[16]).unwrap();
        assert_eq!((real.seq, real.ack, real.payload()), (1000, 7777, &hello[..1]));
        let real2 = packet::parse(&out.packets[33]).unwrap();
        assert_eq!((real2.seq, real2.payload()), (1001, &hello[1..]));
        assert_eq!(packet::parse(&out.packets[25]).unwrap().payload().len(), hello.len() - 1);

        let out = first_segment(&o, &hello, &c, &FAKEDSPLIT_TTL, Some(12), &mut rnd).unwrap();
        assert_eq!(out.packets.len(), 17 + 17);
        let decoy = packet::parse(&out.packets[0]).unwrap();
        assert_eq!((decoy.ttl, decoy.ack), (11, bad_ack));
        assert_eq!(packet::parse(&out.packets[8]).unwrap().payload(), &hello[..1]);

        let out = first_segment(&o, &hello, &c, &OVERLAP_2, None, &mut rnd).unwrap();
        let ps: Vec<Tcp> = out.packets.iter().map(|p| packet::parse(p).unwrap()).collect();
        assert_eq!(ps.len(), 2);
        assert_eq!((ps[0].seq, ps[0].payload().len(), ps[1].seq), (1000u32.wrapping_sub(652), 654, 1002));

        let (at, _) = tls::sni_range(&hello).unwrap();
        let out = first_segment(&o, &hello, &c, &OVERLAP_SLD, None, &mut rnd).unwrap();
        let ps: Vec<Tcp> = out.packets.iter().map(|p| packet::parse(p).unwrap()).collect();
        assert_eq!(ps.len(), 3);
        assert_eq!((ps[0].seq, ps[1].seq, ps[2].seq), (1000u32.wrapping_sub(681), 1001, 1000 + (at + 4 + 3) as u32));
        assert_eq!(&ps[2].payload()[..4], b"tube");
        assert_eq!(&ps[0].payload()[..PATTERN_MAX_RU.len()], PATTERN_MAX_RU);

        let first = |t: &Technique, rnd: &mut dyn FnMut(&mut [u8])| packet::parse(&first_segment(&o, &hello, &c, t, None, rnd).unwrap().packets[0]).unwrap().payload().to_vec();
        let p = first(&OVERLAP, &mut rnd);
        assert_eq!((p.len(), &p[..284], &p[284..568]), (682, PATTERN_4PDA, PATTERN_4PDA));
        let p = first(&OVERLAP_MAX, &mut rnd);
        assert_eq!((&p[..654], &p[654..681]), (PATTERN_MAX_RU, &PATTERN_MAX_RU[..27]));
        let p = first(&OVERLAP_2, &mut rnd);
        assert_eq!((p.len(), &p[..652], &p[652..]), (654, &PATTERN_MAX_RU[..652], &hello[..2]));
        let out = first_segment(&o, &hello, &c, &FAKE_TS, None, &mut rnd).unwrap();
        let ps: Vec<Tcp> = out.packets.iter().map(|p| packet::parse(p).unwrap()).collect();
        assert_eq!(ps.len(), 7);
        assert_eq!(ps[0].ts.unwrap().val, 0x1000u32.wrapping_sub(600000));
        assert_eq!((ps[6].seq, ps[6].payload()), (1000, &hello[..]));
        assert!(out.packets.iter().all(|p| packet::checksums_ok(p)));
    }
}
