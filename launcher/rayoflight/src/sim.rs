use crate::desync::{Config, FAKE_DEFAULT};
use crate::flows::{Action, BG_APP, BG_EVERY, BG_IDLE, Engine, Lists, Mode, Outcome, REASM_WAIT, SILENT};
use crate::lists::{Hosts, Nets};
use crate::packet::{self, Tcp};
use crate::tls;
use std::time::{Duration, Instant};

fn be16(b: &[u8], at: usize) -> usize {
    u16::from_be_bytes([b[at], b[at + 1]]) as usize
}

fn hello(sni: &str, pad: usize) -> Vec<u8> {
    let mut h = tls::with_sni(FAKE_DEFAULT, sni).unwrap();
    if pad == 0 {
        return h;
    }
    let mut p = 43;
    p += 1 + h[p] as usize;
    p += 2 + be16(&h, p);
    p += 1 + h[p] as usize;
    let total_at = p;
    let mut ext = vec![0x00, 0x15];
    ext.extend_from_slice(&(pad as u16).to_be_bytes());
    ext.extend(std::iter::repeat_n(0u8, pad));
    let grow = ext.len();
    h.splice(total_at + 2..total_at + 2, ext);
    let add = |h: &mut Vec<u8>, at: usize| {
        let v = (be16(h, at) + grow) as u16;
        h[at..at + 2].copy_from_slice(&v.to_be_bytes());
    };
    add(&mut h, 3);
    add(&mut h, total_at);
    let hs = (((h[6] as usize) << 16) | ((h[7] as usize) << 8) | h[8] as usize) + grow;
    h[6..9].copy_from_slice(&(hs as u32).to_be_bytes()[1..]);
    h
}

fn template(ts: bool) -> Vec<u8> {
    packet::tests::sample_v4(b"x", ts)
}

fn seg(tpl: &[u8], seq: u32, ip_id: u16, data: &[u8]) -> Vec<u8> {
    let t = packet::parse(tpl).unwrap();
    packet::segment(&t, seq, t.ts, ip_id, data)
}

fn engine(hosts: &str, excl_ip: &str) -> Engine<u8> {
    let mut h = Hosts::default();
    h.add_text(hosts);
    let pattern = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../bin/tls_clienthello_www_google_com.bin")).unwrap();
    let lists = Lists { hosts: h, ip_excludes: Nets::parse_text(excl_ip), ..Default::default() };
    let mut n = 0u8;
    Engine::new(
        Config::general(pattern).unwrap(),
        lists,
        Box::new(move |b: &mut [u8]| {
            for x in b.iter_mut() {
                n = n.wrapping_add(37);
                *x = n;
            }
        }),
    )
}

const SIM_HOPS: u8 = 12;

fn server(pkts: &[Vec<u8>], start: u32, ts_recent: Option<u32>) -> Vec<u8> {
    let mut recent = ts_recent;
    let mut buf: Vec<Option<u8>> = Vec::new();
    for p in pkts {
        let t = packet::parse(p).unwrap();
        if t.ttl < SIM_HOPS || !packet::checksums_ok(p) {
            continue;
        }
        if let (Some(r), Some(ts)) = (recent, t.ts) {
            if (ts.val.wrapping_sub(r) as i32) < 0 {
                continue;
            }
        }
        if let Some(ts) = t.ts {
            recent = Some(recent.map_or(ts.val, |r| if (ts.val.wrapping_sub(r) as i32) > 0 { ts.val } else { r }));
        }
        let off = t.seq.wrapping_sub(start) as i32 as i64;
        let mut data = t.payload();
        let mut at = off;
        if at < 0 {
            let cut = (-at) as usize;
            if cut >= data.len() {
                continue;
            }
            data = &data[cut..];
            at = 0;
        }
        let at = at as usize;
        if buf.len() < at + data.len() {
            buf.resize(at + data.len(), None);
        }
        for (i, b) in data.iter().enumerate() {
            buf[at + i].get_or_insert(*b);
        }
    }
    buf.into_iter().map_while(|b| b).collect()
}

fn dpi_first(pkts: &[Vec<u8>]) -> Option<String> {
    pkts.iter().map(|p| packet::parse(p).unwrap()).find(|t| tls::is_client_hello(t.payload())).and_then(|t| tls::sni(t.payload()))
}

fn dpi_stream(pkts: &[Vec<u8>]) -> Option<String> {
    let parsed: Vec<Tcp> = pkts.iter().map(|p| packet::parse(p).unwrap()).filter(|t| !t.payload().is_empty()).collect();
    let base = parsed.first()?.seq;
    let mut buf: Vec<Option<u8>> = Vec::new();
    for t in &parsed {
        let off = t.seq.wrapping_sub(base) as i32;
        if off < 0 {
            continue;
        }
        let at = off as usize;
        if buf.len() < at + t.payload().len() {
            buf.resize(at + t.payload().len(), None);
        }
        for (i, b) in t.payload().iter().enumerate() {
            buf[at + i].get_or_insert(*b);
        }
    }
    let stream: Vec<u8> = buf.into_iter().map_while(|b| b).collect();
    tls::sni(&stream)
}

fn sent(a: Action<u8>) -> Vec<Vec<u8>> {
    match a {
        Action::Send(v) => v.into_iter().map(|(p, _)| p).collect(),
        other => panic!("expected Send, got {other:?}"),
    }
}

#[test]
fn single_packet_hello_fools_dpi_but_reaches_server() {
    let h = hello("www.youtube.com", 0);
    let tpl = template(true);
    let mut e = engine("youtube.com", "");
    let out = sent(e.handle(&seg(&tpl, 1000, 0x1234, &h), 0, Instant::now()));
    assert_eq!(out.len(), 10);
    assert_eq!(server(&out, 1000, Some(0x1000)), h);
    assert_eq!(dpi_first(&out).as_deref(), Some("www.google.com"));
    assert_eq!(dpi_stream(&out).as_deref(), Some("www.google.com"));
    assert_eq!(dpi_first(&[seg(&tpl, 1000, 1, &h)]).as_deref(), Some("www.youtube.com"));
    assert_eq!(e.stats.handled, 1);
}

#[test]
fn resent_client_hello_gets_the_same_technique_without_double_counting() {
    let tpl = template(true);
    let h = hello("www.youtube.com", 0);
    let mut e = engine("youtube.com", "").with_mode(Mode::parse("adaptive").unwrap());
    e.track = true;
    let now = Instant::now();
    e.handle(&syn(&tpl), 0, now);
    let first = sent(e.handle(&seg(&tpl, 1000, 0x10, &h), 0, now));
    assert!(first.len() > 1);
    let counted = (e.stats.handled, e.recent.len(), e.pending());
    for n in 1..=3u64 {
        let again = sent(e.handle(&seg(&tpl, 1000, 0x10, &h), 0, now + Duration::from_millis(300 * n)));
        assert_eq!(again.len(), first.len(), "повтор {n}");
        assert_eq!(server(&again, 1000, Some(0x1000)), h);
        assert_eq!(dpi_first(&again).as_deref(), dpi_first(&first).as_deref());
        assert_eq!(e.stats.resent, n);
    }
    assert_eq!(e.handle(&seg(&tpl, 1000, 0x10, &h), 0, now + Duration::from_secs(2)), Action::Pass);
    assert_eq!((e.stats.handled, e.recent.len(), e.pending()), counted);

    let long = hello("rr1.googlevideo.com", 1300);
    let (a, b) = long.split_at(1200);
    let mut g = engine("googlevideo.com", "");
    g.handle(&syn(&tpl), 0, now);
    assert_eq!(g.handle(&seg(&tpl, 1000, 0x20, a), 1, now), Action::Hold);
    let once = sent(g.handle(&seg(&tpl, 2200, 0x21, b), 2, now));
    assert_eq!(g.handle(&seg(&tpl, 1000, 0x20, a), 1, now + Duration::from_millis(300)), Action::Hold);
    let twice = sent(g.handle(&seg(&tpl, 2200, 0x21, b), 2, now + Duration::from_millis(300)));
    assert_eq!(twice.len(), once.len());
    assert_eq!(server(&twice, 1000, Some(0x1000)), long);
    assert_eq!(dpi_stream(&twice).as_deref(), Some("www.google.com"));
    assert_eq!(g.stats.handled, 1);
}

#[test]
fn two_segment_hello_with_sni_in_second_part() {
    let h = hello("rr1.googlevideo.com", 1300);
    assert_eq!(tls::record_len(&h), Some(h.len()));
    assert_eq!(tls::sni(&h).as_deref(), Some("rr1.googlevideo.com"));
    let tpl = template(true);
    let (a, b) = h.split_at(1200);
    assert_eq!(tls::sni(a), None);
    let mut e = engine("googlevideo.com", "");
    let now = Instant::now();
    assert_eq!(e.handle(&seg(&tpl, 1000, 0x1234, a), 1, now), Action::Hold);
    assert_eq!(e.handle(&seg(&tpl, 1000, 0x1234, a), 1, now), Action::Drop);
    let out = sent(e.handle(&seg(&tpl, 2200, 0x1235, b), 2, now));
    assert_eq!(out.len(), 11);
    let last = packet::parse(&out[10]).unwrap();
    assert_eq!((last.seq, last.ip_id, last.payload()), (2200, 0x1237, b));
    assert!(packet::checksums_ok(&out[10]));
    assert_eq!(server(&out, 1000, Some(0x1000)), h);
    assert_eq!(dpi_stream(&out).as_deref(), Some("www.google.com"));
}

#[test]
fn without_timestamps_falls_back_to_badseq() {
    let h = hello("www.youtube.com", 0);
    let tpl = template(false);
    let mut e = engine("youtube.com", "");
    let out = sent(e.handle(&seg(&tpl, 1000, 0x1234, &h), 0, Instant::now()));
    assert_eq!(out.len(), 10);
    assert_eq!(server(&out, 1000, None), h);
    assert_eq!(dpi_first(&out).as_deref(), Some("www.google.com"));
    assert_eq!((e.stats.no_ts, e.stats.fallback), (1, 1));
}

fn syn(tpl: &[u8]) -> Vec<u8> {
    let mut t = packet::parse(tpl).unwrap();
    t.flags = 0x02;
    packet::segment(&t, 999, t.ts, 1, b"")
}

fn syn_ack(tpl: &[u8], ttl: u8) -> Vec<u8> {
    let mut p = reply(tpl, 0x12, b"");
    packet::set_ttl(&mut p, ttl);
    p
}

#[test]
fn hops_from_syn_ack_drive_the_ttl_fake() {
    for ts in [true, false] {
        let h = hello("www.youtube.com", 0);
        let tpl = template(ts);
        let mut e = engine("youtube.com", "").with_mode(Mode::parse("ttl").unwrap());
        let now = Instant::now();
        assert_eq!(e.handle(&syn(&tpl), 0, now), Action::Pass);
        e.observe(&syn_ack(&tpl, 64 - SIM_HOPS), now);
        let out = sent(e.handle(&seg(&tpl, 1000, 0x1234, &h), 0, now));
        let f = packet::parse(&out[0]).unwrap();
        assert_eq!((f.ttl, f.seq), (SIM_HOPS - 1, 1000));
        assert_eq!(server(&out, 1000, ts.then_some(0x1000)), h);
        assert_eq!(dpi_first(&out).as_deref(), Some("www.google.com"));
        assert_eq!(e.stats.fallback, 0);
    }
    let h = hello("www.youtube.com", 0);
    let tpl = template(false);
    let mut e = engine("youtube.com", "");
    let now = Instant::now();
    let _ = e.handle(&syn(&tpl), 0, now);
    e.observe(&syn_ack(&tpl, 128 - SIM_HOPS), now);
    let out = sent(e.handle(&seg(&tpl, 1000, 0x1234, &h), 0, now));
    assert_eq!(packet::parse(&out[0]).unwrap().ttl, SIM_HOPS - 1);
    assert_eq!(server(&out, 1000, None), h);
    assert_eq!(e.stats.fallback, 1);
}

#[test]
fn unlisted_or_excluded_sites_are_untouched() {
    let tpl = template(true);
    let mut e = engine("youtube.com", "142.250.0.0/16");
    let h = hello("www.youtube.com", 0);
    assert_eq!(e.handle(&seg(&tpl, 1000, 1, &h), 0, Instant::now()), Action::Pass);
    let mut e = engine("youtube.com", "");
    let other = hello("example.org", 1300);
    let (a, b) = other.split_at(1200);
    let pa = seg(&tpl, 1000, 1, a);
    let pb = seg(&tpl, 2200, 2, b);
    assert_eq!(e.handle(&pa, 1, Instant::now()), Action::Hold);
    assert_eq!(sent(e.handle(&pb, 2, Instant::now())), vec![pa, pb]);
    assert_eq!(e.stats.skipped, 1);
}

#[test]
fn later_packets_and_non_tls_pass() {
    let tpl = template(true);
    let mut e = engine("youtube.com", "");
    let h = hello("www.youtube.com", 0);
    let _ = e.handle(&seg(&tpl, 1000, 1, &h), 0, Instant::now());
    assert_eq!(e.handle(&seg(&tpl, 1000 + h.len() as u32, 2, b"\x17\x03\x03\x00\x10data"), 0, Instant::now()), Action::Pass);
    assert_eq!(e.handle(&seg(&tpl, 5000, 3, b"GET / HTTP/1.1\r\n"), 0, Instant::now()), Action::Pass);
}

#[test]
fn stalled_reassembly_is_flushed_unchanged() {
    let tpl = template(true);
    let mut e = engine("googlevideo.com", "");
    let h = hello("rr1.googlevideo.com", 1300);
    let pa = seg(&tpl, 1000, 1, &h[..1200]);
    let t0 = Instant::now();
    assert_eq!(e.handle(&pa, 9, t0), Action::Hold);
    assert!(e.expire(t0 + Duration::from_millis(10)).is_empty());
    assert_eq!(e.expire(t0 + REASM_WAIT), vec![(pa.clone(), 9)]);
    let gap = seg(&tpl, 1000, 1, &h[..1200]);
    let mut e = engine("googlevideo.com", "");
    assert_eq!(e.handle(&gap, 1, t0), Action::Hold);
    let far = seg(&tpl, 9000, 2, b"zz");
    assert_eq!(sent(e.handle(&far, 2, t0)), vec![gap, far]);
}

fn with_apps(hosts: &str, all: &str, skip: &str, app: &'static str) -> Engine<u8> {
    let mut e = engine(hosts, "");
    e.lists_mut().apps = crate::procs::Apps::parse(&[all.to_string()], &[skip.to_string()]);
    e.verbose = true;
    e.with_apps(Box::new(move |_, _| Some(crate::procs::Owner { pid: 77, name: Some(app.to_string()), source: crate::procs::Source::Event })))
}

#[test]
fn whole_app_is_handled_even_off_list() {
    let tpl = template(true);
    let h = hello("example.org", 0);
    let mut e = with_apps("youtube.com", "curl", "", "curl.exe");
    assert_eq!(sent(e.handle(&seg(&tpl, 1000, 1, &h), 0, Instant::now())).len(), 10);
    assert_eq!((e.stats.handled, e.stats.app_all), (1, 1));
    assert_eq!(e.notes, vec!["обработан example.org (curl.exe, pid 77, по событию): вся программа, приём general".to_string()]);
    let mut e = with_apps("youtube.com", "curl", "", "chrome.exe");
    assert_eq!(e.handle(&seg(&tpl, 1000, 1, &h), 0, Instant::now()), Action::Pass);
    assert_eq!(e.notes, vec!["пропущен example.org (chrome.exe, pid 77, по событию): сайта нет в списке".to_string()]);
}

#[test]
fn decisions_are_kept_for_the_live_panel() {
    let tpl = template(true);
    let mut e = with_apps("youtube.com", "", "steam", "chrome.exe").with_clock(|| "12:00:00".to_string());
    e.track = true;
    let _ = e.handle(&seg(&tpl, 1000, 1, &hello("www.youtube.com", 0)), 0, Instant::now());
    let mut other = seg(&tpl, 1000, 1, &hello("example.org", 0));
    other[20..22].copy_from_slice(&50001u16.to_be_bytes());
    packet::fix_checksums(&mut other);
    let _ = e.handle(&other, 0, Instant::now());
    let d: Vec<(bool, &str, Option<&str>)> = e.recent.iter().map(|d| (d.handled, d.why, d.host.as_deref())).collect();
    assert_eq!(d, vec![(true, "сайт в списке", Some("www.youtube.com")), (false, "сайта нет в списке", Some("example.org"))]);
    assert_eq!((e.recent[0].app.as_deref(), e.recent[0].pid, e.recent[0].time.as_str()), (Some("chrome.exe"), Some(77), "12:00:00"));
    let mut quiet = engine("youtube.com", "");
    let _ = quiet.handle(&seg(&tpl, 1000, 1, &hello("www.youtube.com", 0)), 0, Instant::now());
    assert!(quiet.recent.is_empty());
}

#[test]
fn skipped_app_is_never_touched() {
    let tpl = template(true);
    let h = hello("www.youtube.com", 0);
    let mut e = with_apps("youtube.com", "steam", "steam", "steam.exe");
    assert_eq!(e.handle(&seg(&tpl, 1000, 1, &h), 0, Instant::now()), Action::Pass);
    assert_eq!((e.stats.handled, e.stats.app_skipped), (0, 1));
    assert_eq!(e.notes, vec!["пропущен www.youtube.com (steam.exe, pid 77, по событию): программа в исключениях".to_string()]);
    let mut e = with_apps("youtube.com", "", "steam", "chrome.exe");
    assert_eq!(sent(e.handle(&seg(&tpl, 1000, 1, &h), 0, Instant::now())).len(), 10);
}

#[test]
fn site_excludes_beat_whole_app() {
    let tpl = template(true);
    let h = hello("bank.example", 0);
    let mut e = with_apps("youtube.com", "curl", "", "curl.exe");
    e.lists_mut().host_excludes.add("bank.example");
    assert_eq!(e.handle(&seg(&tpl, 1000, 1, &h), 0, Instant::now()), Action::Pass);
    assert_eq!(e.notes, vec!["пропущен bank.example (curl.exe, pid 77, по событию): сайт в исключениях".to_string()]);
}

fn reply(tpl: &[u8], flags: u8, payload: &[u8]) -> Vec<u8> {
    let mut t = packet::parse(tpl).unwrap();
    std::mem::swap(&mut t.src, &mut t.dst);
    std::mem::swap(&mut t.sport, &mut t.dport);
    t.flags = flags;
    packet::segment(&t, 5000, None, 9, payload)
}

fn server_hello() -> Vec<u8> {
    let mut d = vec![0x16, 0x03, 0x03, 0x00, 0x30, 0x02];
    d.resize(0x35, 0);
    d
}

fn with_port(pkt: &[u8], port: u16) -> Vec<u8> {
    let mut p = pkt.to_vec();
    p[20..22].copy_from_slice(&port.to_be_bytes());
    packet::fix_checksums(&mut p);
    p
}

fn first_cut(out: &[Vec<u8>]) -> usize {
    let p = packet::parse(out.last().unwrap()).unwrap();
    (p.seq - 1000) as usize
}

fn with_ack(pkt: &[u8], ack: u32) -> Vec<u8> {
    let mut p = pkt.to_vec();
    let ihl = ((p[0] & 0x0f) as usize) * 4;
    p[ihl + 8..ihl + 12].copy_from_slice(&ack.to_be_bytes());
    packet::fix_checksums(&mut p);
    p
}

#[test]
fn gateway_learns_answer_from_device_ack() {
    let tpl = template(true);
    let h = hello("www.youtube.com", 0);
    let mut e = engine("youtube.com", "");
    e.track = true;
    e.forward = true;
    let t0 = Instant::now();
    let out = sent(e.handle(&seg(&tpl, 1000, 1, &h), 0, t0));
    assert!(out.len() > 2);
    assert_eq!(e.stats.handled, 1);
    let first = packet::parse(&tpl).unwrap();
    assert_eq!(e.recent.back().unwrap().app.as_deref(), Some(format!("{}{}", crate::flows::DEVICE, first.src).as_str()));
    let again = seg(&tpl, 1000, 2, &h);
    let _ = e.handle(&again, 0, t0);
    assert_eq!((e.pending(), e.stats.answered), (1, 0));
    let next = with_ack(&seg(&tpl, 1000 + h.len() as u32, 3, b"\x14\x03\x03\x00\x01\x01"), first.ack.wrapping_add(4000));
    let _ = e.handle(&next, 0, t0);
    assert_eq!((e.pending(), e.stats.answered), (0, 1));
    assert_eq!(e.recent.back().unwrap().outcome, Some(Outcome::Answered));
    let mut silent = engine("youtube.com", "");
    silent.forward = true;
    let _ = silent.handle(&seg(&tpl, 1000, 1, &h), 0, t0);
    let _ = silent.expire(t0 + SILENT);
    assert_eq!((silent.pending(), silent.stats.silent), (0, 1));
}

fn inner_side(pkt: &[u8], port: u16, reply: bool) -> Vec<u8> {
    let mut p = pkt.to_vec();
    let (ip, at) = if reply { (16, 22) } else { (12, 20) };
    p[ip..ip + 4].copy_from_slice(&[192, 168, 137, 67]);
    p[at..at + 2].copy_from_slice(&port.to_be_bytes());
    packet::fix_checksums(&mut p);
    p
}

#[test]
fn hotspot_device_gets_bypass_after_nat_with_real_outcomes() {
    let tpl = template(true);
    let h = hello("www.youtube.com", 0);
    let guests = std::sync::Arc::new(crate::hotspot::Guests::default());
    let mut e = engine("youtube.com", "").with_devices(guests.lookup());
    e.track = true;
    assert!(e.forward);
    let t0 = Instant::now();
    let port = packet::parse(&tpl).unwrap().sport;
    let start = syn(&tpl);
    guests.see_after(&start, t0);
    guests.see_before(&inner_side(&start, 40000, false), t0);
    assert!(matches!(e.handle(&start, 0, t0), Action::Pass));
    let ack = guests.see_reply(&inner_side(&syn_ack(&tpl, 59), 40000, true)).unwrap();
    assert_eq!(packet::parse(&ack).unwrap().dport, port);
    e.observe(&ack, t0);
    let out = sent(e.handle(&seg(&tpl, 1000, 1, &h), 0, t0));
    assert_eq!(dpi_first(&out).as_deref(), Some("www.google.com"));
    assert_eq!(server(&out, 1000, Some(packet::parse(&tpl).unwrap().ts.unwrap().val)), h);
    for mut p in out {
        let ttl = p[8];
        packet::raise_ttl(&mut p);
        assert!(p[8] == ttl + 1 && packet::checksums_ok(&p));
    }
    let last = e.recent.back().unwrap();
    assert_eq!((last.app.as_deref(), last.handled), (Some("устройство 192.168.137.67"), true));
    assert_eq!((e.pending(), e.stats.answered), (1, 0));
    e.observe(&guests.see_reply(&inner_side(&reply(&tpl, 0x18, &server_hello()), 40000, true)).unwrap(), t0);
    assert_eq!((e.pending(), e.stats.answered), (0, 1));

    let second = with_port(&start, 50001);
    guests.see_before(&inner_side(&second, 40001, false), t0);
    guests.see_after(&second, t0);
    let _ = e.handle(&second, 0, t0);
    let _ = e.handle(&with_port(&seg(&tpl, 1000, 1, &h), 50001), 0, t0);
    e.observe(&guests.see_reply(&inner_side(&reply(&tpl, 0x04, b""), 40001, true)).unwrap(), t0);
    assert_eq!((e.pending(), e.stats.answered, e.stats.reset), (0, 1, 1), "сброс виден и относится к своему соединению");

    let _ = e.handle(&with_port(&seg(&tpl, 1000, 1, &h), 50002), 0, t0);
    assert_eq!(e.recent.back().unwrap().app.as_deref(), Some("устройство хот-спота"), "без пары обход всё равно работает");
    assert!(e.recent.back().unwrap().handled);
    assert!(guests.see_reply(&inner_side(&reply(&tpl, 0x04, b""), 40009, true)).is_none());
}

#[test]
fn outcomes_are_counted_per_technique() {
    let tpl = template(true);
    let h = hello("www.youtube.com", 0);
    let mut e = engine("youtube.com", "");
    e.track = true;
    let t0 = Instant::now();
    let _ = e.handle(&seg(&tpl, 1000, 1, &h), 0, t0);
    e.observe(&reply(&tpl, 0x18, &server_hello()), t0);
    let _ = e.handle(&with_port(&seg(&tpl, 1000, 1, &h), 50001), 0, t0);
    let mut rst = reply(&tpl, 0x04, b"");
    rst[22..24].copy_from_slice(&50001u16.to_be_bytes());
    packet::fix_checksums(&mut rst);
    e.observe(&rst, t0);
    let _ = e.handle(&with_port(&seg(&tpl, 1000, 1, &h), 50002), 0, t0);
    assert_eq!(e.pending(), 1);
    let _ = e.expire(t0 + SILENT);
    assert_eq!((e.stats.answered, e.stats.reset, e.stats.silent), (1, 1, 1));
    let g = e.stats.by_tech["general"];
    assert_eq!((g.used, g.answered, g.reset, g.silent), (3, 1, 1, 1));
    let outs: Vec<Option<Outcome>> = e.recent.iter().map(|d| d.outcome).collect();
    assert_eq!(outs, vec![Some(Outcome::Answered), Some(Outcome::Reset), Some(Outcome::Silent)]);
    e.observe(&reply(&tpl, 0x18, b"\x17\x03\x03\x00\x10data"), t0);
    assert_eq!(e.stats.answered, 1);
}

#[test]
fn adaptive_moves_to_next_technique_after_failure() {
    let tpl = template(true);
    let h = hello("www.youtube.com", 0);
    let mut e = engine("youtube.com", "").with_mode(Mode::parse("adaptive").unwrap());
    let t0 = Instant::now();
    let first = sent(e.handle(&seg(&tpl, 1000, 1, &h), 0, t0));
    assert_eq!(first_cut(&first), 1);
    let mut rst = reply(&tpl, 0x04, b"");
    packet::fix_checksums(&mut rst);
    e.observe(&rst, t0);
    assert_eq!(e.memory_of("www.youtube.com").map(|(t, m)| (t, m.fails)), Some(("general", 1)));
    let again = sent(e.handle(&with_port(&seg(&tpl, 1000, 1, &h), 50003), 0, t0));
    assert_eq!(first_cut(&again), 1);
    let mut rst2 = reply(&tpl, 0x04, b"");
    rst2[22..24].copy_from_slice(&50003u16.to_be_bytes());
    packet::fix_checksums(&mut rst2);
    e.observe(&rst2, t0);
    assert_eq!(e.memory_of("www.youtube.com").map(|(t, m)| (t, m.fails)), Some(("sni-split", 2)));
    let second = sent(e.handle(&with_port(&seg(&tpl, 1000, 1, &h), 50001), 0, t0));
    let (at, len) = tls::sni_range(&h).unwrap();
    assert_eq!(first_cut(&second), at + len / 2);
    let mut ok = reply(&tpl, 0x18, &server_hello());
    ok[22..24].copy_from_slice(&50001u16.to_be_bytes());
    packet::fix_checksums(&mut ok);
    e.observe(&ok, t0);
    assert_eq!(e.memory_of("www.youtube.com").map(|(t, m)| (t, m.ok, m.fails)), Some(("sni-split", 1, 2)));
    assert_eq!(e.take_redeemed(), vec![t0, t0]);
    assert!(e.take_redeemed().is_empty());
    let third = sent(e.handle(&with_port(&seg(&tpl, 1000, 1, &h), 50004), 0, t0));
    assert_eq!(first_cut(&third), at + len / 2);
    let mut rst3 = reply(&tpl, 0x04, b"");
    rst3[22..24].copy_from_slice(&50004u16.to_be_bytes());
    packet::fix_checksums(&mut rst3);
    e.observe(&rst3, t0);
    assert_eq!(e.memory_of("www.youtube.com").map(|(t, m)| (t, m.streak)), Some(("sni-split", 1)));
    let saved = e.memory_text();
    assert_eq!(saved, "www.youtube.com\tsni-split\t1\t3\nstat:sni-split\tsni-split\t1\t0\n");
    let fourth = sent(e.handle(&with_port(&seg(&tpl, 1000, 1, &h), 50005), 0, t0));
    assert_eq!(first_cut(&fourth), at + len / 2);
    let mut rst4 = reply(&tpl, 0x04, b"");
    rst4[22..24].copy_from_slice(&50005u16.to_be_bytes());
    packet::fix_checksums(&mut rst4);
    e.observe(&rst4, t0);
    assert_eq!(e.memory_of("www.youtube.com").map(|(t, _)| t), Some("sni-pool"));
    for (port, name) in [(50010u16, "max.ru"), (50011, "fonts.google.com"), (50012, "gosuslugi.ru")] {
        let out = sent(e.handle(&with_port(&seg(&tpl, 1000, 1, &h), port), 0, t0));
        assert_eq!(dpi_first(&out).as_deref(), Some(name));
        let mut rst = reply(&tpl, 0x04, b"");
        rst[22..24].copy_from_slice(&port.to_be_bytes());
        packet::fix_checksums(&mut rst);
        e.observe(&rst, t0);
    }
    assert_eq!(e.memory_of("www.youtube.com").map(|(t, _)| t), Some("none"));
    let raw = with_port(&seg(&tpl, 1000, 1, &h), 50006);
    assert_eq!(e.handle(&raw, 0, t0), Action::Pass);
    let mut ok2 = reply(&tpl, 0x18, &server_hello());
    ok2[22..24].copy_from_slice(&50006u16.to_be_bytes());
    packet::fix_checksums(&mut ok2);
    e.observe(&ok2, t0);
    assert_eq!(e.memory_of("www.youtube.com").map(|(t, m)| (t, m.ok, m.streak)), Some(("none", 2, 0)));
    assert_eq!(e.take_redeemed().len(), 5);
    assert_eq!(e.stats.by_tech["none"].answered, 1);
    let mut fresh = engine("youtube.com", "").with_mode(Mode::parse("adaptive").unwrap());
    assert_eq!(fresh.load_memory(&e.memory_text()), 1);
    assert_eq!(fresh.memory_of("www.youtube.com").map(|(t, _)| t), Some("none"));
    let mut fresh = engine("youtube.com", "").with_mode(Mode::parse("adaptive").unwrap());
    assert_eq!(fresh.load_memory(&saved), 1);
    assert_eq!(fresh.memory_of("www.youtube.com").map(|(t, _)| t), Some("sni-split"));
    assert_eq!(fresh.load_memory("bad line\nx.com\tunknown\t1\t1\n"), 0);
    let mut fixed = engine("youtube.com", "");
    assert_eq!(fixed.load_memory(&saved), 0);
    assert_eq!(fixed.memory_text(), saved, "при ручном приёме память не стирается");
}

#[test]
fn every_technique_keeps_the_server_stream_intact() {
    for name in ["general", "sni-split", "random", "badseq", "md5sig", "ttl", "badsum", "disorder", "overlap", "fake-only", "sni-vk", "sni-fonts", "sni-max", "sni-pool", "fake-copy", "split", "wssize", "fakedsplit", "fakedsplit-ttl", "overlap-max", "overlap-2", "overlap-sld", "fake-ts"] {
        for pad in [0usize, 1300] {
            let tpl = template(true);
            let h = hello("rr1.googlevideo.com", pad);
            let mut e = engine("googlevideo.com", "").with_mode(Mode::parse(name).unwrap());
            let now = Instant::now();
            let out = if pad == 0 {
                sent(e.handle(&seg(&tpl, 1000, 0x1234, &h), 0, now))
            } else {
                let (a, b) = h.split_at(1200);
                assert_eq!(e.handle(&seg(&tpl, 1000, 0x1234, a), 1, now), Action::Hold);
                sent(e.handle(&seg(&tpl, 2200, 0x1235, b), 2, now))
            };
            let kept: Vec<Vec<u8>> = out
                .iter()
                .filter(|p| {
                    let t = packet::parse(p).unwrap();
                    let fake_badseq = t.ack == 7777u32.wrapping_sub(66000);
                    let fake_md5 = p.len() > 41 && p[40] == 19;
                    !fake_badseq && !fake_md5
                })
                .cloned()
                .collect();
            assert_eq!(server(&kept, 1000, Some(0x1000)), h, "{name} pad {pad}");
            assert!(dpi_first(&out).is_none_or(|s| s != "rr1.googlevideo.com"), "{name} pad {pad}");
            assert!(out.iter().all(|p| packet::parse(p).unwrap().payload().len() <= 1400 + 681), "{name} pad {pad}");
        }
    }
}

fn wire(out: &[Vec<u8>], hello: &[u8]) -> Vec<Option<(usize, usize)>> {
    let tpl = packet::parse(&template(true)).unwrap().ts;
    out.iter()
        .map(|p| {
            let t = packet::parse(p).unwrap();
            let md5 = p.len() > 41 && p[40] == 19;
            if t.payload().is_empty() || t.ack != 7777 || t.ts != tpl || md5 || !packet::checksums_ok(p) {
                return None;
            }
            let rel = t.seq.wrapping_sub(1000) as i32;
            let cut = (-rel).max(0) as usize;
            let at = rel.max(0) as usize;
            let data = &t.payload()[cut..];
            assert_eq!(&hello[at..at + data.len()], data, "настоящая часть изменилась");
            Some((at, data.len()))
        })
        .collect()
}

#[test]
fn packets_leave_in_the_planned_order() {
    use crate::desync;
    let tpl = template(true);
    let site = "rr1.googlevideo.com";
    let names = desync::TECHNIQUES.iter().map(|t| t.name).chain(["adaptive"]);
    for name in names {
        for (pad, cut) in [(0usize, 0usize), (1300, 1200), (1300, 1400), (2600, 1400)] {
            let h = hello(site, pad);
            let what = format!("{name}, дополнение {pad}, первый пакет {cut}");
            let mut e = engine("googlevideo.com", "").with_mode(Mode::parse(name).unwrap());
            let now = Instant::now();
            let chunks: Vec<&[u8]> = if cut == 0 { vec![&h[..]] } else { h.chunks(cut).collect() };
            let mut out = Vec::new();
            let mut at = 0u32;
            for (i, c) in chunks.iter().enumerate() {
                let a = e.handle(&seg(&tpl, 1000 + at, 0x1234 + i as u16, c), 0, now);
                at += c.len() as u32;
                if i + 1 < chunks.len() {
                    assert_eq!(a, Action::Hold, "{what}");
                } else {
                    out = sent(a);
                }
            }
            out.extend(e.expire(now + Duration::from_millis(260)).into_iter().map(|(p, _)| p));
            let t = desync::technique(name).unwrap_or(desync::GENERAL);
            let seen = wire(&out, &h);
            let real: Vec<(usize, usize)> = seen.iter().flatten().copied().collect();
            let mut sorted = real.clone();
            sorted.sort();
            let mut next = 0;
            for (at, len) in &sorted {
                assert_eq!(*at, next, "{what}: дыра или повтор, {real:?}");
                next = at + len;
            }
            assert_eq!(next, h.len(), "{what}: ClientHello ушёл не целиком");
            let first_len = chunks[0].len();
            let (head, tail): (Vec<_>, Vec<_>) = real.iter().copied().partition(|(at, _)| *at < first_len);
            assert_eq!(real[..head.len()], head[..], "{what}: второй пакет обогнал первый, {real:?}");
            assert!(tail.windows(2).all(|w| w[0].0 < w[1].0), "{what}: {real:?}");
            let straight = head.windows(2).all(|w| w[0].0 < w[1].0);
            assert_eq!(straight, !t.disorder || head.len() < 2, "{what}: порядок меняется только у «части в обратном порядке», {real:?}");
            if t.decoys == 0 {
                let start = seen.iter().position(|s| s.is_some()).unwrap();
                assert!(seen[start..].iter().all(|s| s.is_some()), "{what}: поддельный пакет ушёл после настоящего");
            }
        }
    }
}

#[test]
fn name_is_split_in_whichever_packet_it_is() {
    let tpl = template(true);
    for (site, pad) in [("rr1.googlevideo.com", 1300usize), ("discord.com", 1300), ("discord.com", 2900)] {
        let h = hello(site, pad);
        let (at, len) = tls::sni_range(&h).unwrap();
        let go = |name: &str, sizes: &[usize]| {
            let mut e = engine("googlevideo.com\ndiscord.com", "").with_mode(Mode::parse(name).unwrap());
            let now = Instant::now();
            let (mut pos, mut out) = (0, Vec::new());
            for (i, n) in sizes.iter().enumerate() {
                let a = e.handle(&seg(&tpl, 1000 + pos as u32, 0x50 + i as u16, &h[pos..pos + n]), 0, now);
                pos += n;
                if pos < h.len() { assert_eq!(a, Action::Hold) } else { out = sent(a) }
            }
            assert_eq!(pos, h.len());
            assert!(out.iter().all(|p| packet::checksums_ok(p)), "{name}");
            assert_eq!(server(&out, 1000, Some(0x1000)), h, "{name}");
            let parts: Vec<(usize, usize)> = wire(&out, &h).into_iter().flatten().collect();
            assert!(parts.windows(2).all(|w| w[0].0 + w[0].1 == w[1].0), "{name}: {parts:?}");
            (parts, (e.stats.name_late, e.stats.name_cut))
        };
        let whole = |parts: &[(usize, usize)]| parts.iter().any(|(p, n)| *p <= at && p + n >= at + len);
        let has = |parts: &[(usize, usize)], x: usize| parts.iter().any(|(p, _)| *p == x);
        let second = |n: usize| if h.len() - n > 1400 { vec![n, 1400, h.len() - n - 1400] } else { vec![n, h.len() - n] };
        for name in ["sni-split", "split"] {
            let (parts, seen) = go(name, &second(1200));
            assert!(!whole(&parts) && has(&parts, at + len / 2), "{name} {site} {pad}: {parts:?}");
            assert!(has(&parts, 1), "{name}: первый пакет режется как раньше, {parts:?}");
            assert_eq!(seen, (1, 1), "{name} {site} {pad}");
        }
        let sld = at + site.rfind('.').unwrap() - site[..site.rfind('.').unwrap()].rsplit('.').next().unwrap().len() + site[..site.rfind('.').unwrap()].rsplit('.').next().unwrap().len() / 2;
        let (parts, seen) = go("overlap-sld", &second(1200));
        assert!(has(&parts, sld) && seen == (1, 1), "{site}: {parts:?}, ждали разрез на {sld}");
        for name in ["general", "sni-pool", "badseq"] {
            let (parts, seen) = go(name, &second(1200));
            assert!(whole(&parts) && seen == (1, 0), "{name} не меняется: {parts:?}");
        }
    }

    let h = hello("discord.com", 600);
    let (at, len) = tls::sni_range(&h).unwrap();
    for (name, first, want) in [("sni-split", at + len, (0, 0)), ("sni-split", at + 3, (0, 0)), ("sni-split", at, (1, 1)), ("sni-split", at - 1, (1, 1))] {
        let mut e = engine("discord.com", "").with_mode(Mode::parse(name).unwrap());
        let now = Instant::now();
        e.handle(&seg(&tpl, 1000, 1, &h[..first]), 0, now);
        let out = sent(e.handle(&seg(&tpl, 1000 + first as u32, 2, &h[first..]), 0, now));
        let parts: Vec<(usize, usize)> = wire(&out, &h).into_iter().flatten().collect();
        assert!(!parts.iter().any(|(p, n)| *p <= at && p + n >= at + len), "{first}: {parts:?}");
        assert_eq!((e.stats.name_late, e.stats.name_cut), want, "{first}: имя уже разделено между пакетами — лишнего разреза нет");
        assert_eq!(server(&out, 1000, Some(0x1000)), h);
    }
    let s = crate::flows::Stats { name_late: 3, name_cut: 2, ..Default::default() };
    assert!(crate::run::stats_line(&s, 0).contains("имя сайта не в первом пакете 3 (разрезано по имени 2)"));
    assert!(!crate::run::stats_line(&Default::default(), 0).contains("не в первом пакете"));
}

#[test]
fn resent_second_packet_keeps_the_name_split() {
    let tpl = template(true);
    let h = hello("discord.com", 1300);
    let (at, len) = tls::sni_range(&h).unwrap();
    let mid = (at + len / 2) as u32;
    let (a, b) = h.split_at(1200);
    let now = Instant::now();
    let run = |name: &str| {
        let mut e = engine("discord.com", "").with_mode(Mode::parse(name).unwrap());
        e.handle(&syn(&tpl), 0, now);
        e.handle(&seg(&tpl, 1000, 0x20, a), 0, now);
        sent(e.handle(&seg(&tpl, 2200, 0x21, b), 0, now));
        e
    };
    let mut e = run("sni-split");
    let counted = (e.stats.handled, e.stats.name_late, e.stats.name_cut, e.recent.len());
    let full = sent_parts(&mut e, &seg(&tpl, 1000, 0x30, a), &seg(&tpl, 2200, 0x31, b), now);
    assert_eq!(server(&full, 1000, Some(0x1000)), h);
    assert!(wire(&full, &h).iter().flatten().any(|(p, _)| *p == mid as usize), "повтор всего запроса");
    for n in 2..=3u64 {
        let parts = sent(e.handle(&seg(&tpl, 2200, 0x40, b), 0, now));
        let t: Vec<_> = parts.iter().map(|p| packet::parse(p).unwrap()).collect();
        assert_eq!((t.len(), t[0].seq, t[1].seq), (2, 2200, 1000 + mid));
        assert_eq!([t[0].payload(), t[1].payload()].concat(), b);
        assert!(t[0].ip_id != t[1].ip_id && parts.iter().all(|p| packet::checksums_ok(p)));
        assert_eq!(e.stats.resent, n);
    }
    assert_eq!(e.handle(&seg(&tpl, 2200, 0x41, b), 0, now), Action::Pass, "после трёх повторов пакет идёт как есть");
    assert_eq!((e.stats.handled, e.stats.name_late, e.stats.name_cut, e.recent.len()), counted);
    let next = 1000 + h.len() as u32;
    let mut e = run("sni-split");
    assert_eq!(e.handle(&seg(&tpl, next, 0x50, &[7; 900]), 0, now), Action::Pass, "следующие данные не режутся");
    assert_eq!(e.handle(&seg(&tpl, 1000 + mid, 0x51, &h[mid as usize..]), 0, now), Action::Pass, "повтор уже отрезанной части не режется");
    let mut e = run("general");
    assert_eq!(e.handle(&seg(&tpl, 2200, 0x40, b), 0, now), Action::Pass, "general не меняется");
}

fn sent_parts(e: &mut Engine<u8>, a: &[u8], b: &[u8], now: Instant) -> Vec<Vec<u8>> {
    assert_eq!(e.handle(a, 0, now), Action::Hold);
    sent(e.handle(b, 0, now))
}

#[test]
fn engine_can_run_without_changing_anything() {
    let tpl = template(true);
    assert!(Mode::parse("none").is_some() && !Mode::is_adaptive("none"));
    for pad in [0usize, 1300] {
        let h = hello("www.youtube.com", pad);
        let mut e = engine("youtube.com", "").with_mode(Mode::parse("none").unwrap());
        let now = Instant::now();
        if pad == 0 {
            assert_eq!(e.handle(&seg(&tpl, 1000, 1, &h), 0, now), Action::Pass);
            continue;
        }
        let parts = [seg(&tpl, 1000, 1, &h[..1200]), seg(&tpl, 2200, 2, &h[1200..])];
        assert_eq!(e.handle(&parts[0], 0, now), Action::Hold);
        assert_eq!(sent(e.handle(&parts[1], 0, now)), parts.map(|p| packet::fixed(&p)).to_vec());
    }
}

#[test]
fn server_without_paws_needs_a_technique_without_ts_fakes() {
    let tpl = template(true);
    let h = hello("soundcloud.com", 0);
    for (name, intact) in [("general", false), ("overlap", true), ("fake-only", true)] {
        let mut e = engine("soundcloud.com", "").with_mode(Mode::parse(name).unwrap());
        let out = sent(e.handle(&seg(&tpl, 1000, 0x1234, &h), 0, Instant::now()));
        let kept: Vec<Vec<u8>> = out.iter().filter(|p| packet::parse(p).unwrap().ack != 7777u32.wrapping_sub(66000)).cloned().collect();
        assert_eq!(server(&kept, 1000, None) == h, intact, "{name}");
        assert!(dpi_first(&out).is_some_and(|s| s != "soundcloud.com"), "{name}");
    }
}

#[test]
fn unlisted_site_joins_autolist_after_two_silences() {
    let tpl = template(true);
    let h = hello("blocked.example", 0);
    let mut e = engine("youtube.com", "");
    e.autolist = true;
    let t0 = Instant::now();
    assert_eq!(e.handle(&seg(&tpl, 1000, 1, &h), 0, t0), Action::Pass);
    assert_eq!(e.pending(), 1);
    let _ = e.expire(t0 + SILENT);
    assert_eq!(e.handle(&with_port(&seg(&tpl, 1000, 1, &h), 50001), 0, t0 + SILENT), Action::Pass);
    let _ = e.expire(t0 + SILENT + SILENT);
    assert_eq!(e.take_auto_new(), vec!["blocked.example".to_string()]);
    assert_eq!(e.stats.auto_added, 1);
    assert_eq!((e.stats.silent, e.stats.answered), (0, 0));
    let out = sent(e.handle(&with_port(&seg(&tpl, 1000, 1, &h), 50002), 0, t0 + SILENT + SILENT));
    assert_eq!(out.len(), 10);
    let fine = hello("fine.example", 0);
    let _ = e.handle(&with_port(&seg(&tpl, 1000, 1, &fine), 50003), 0, t0);
    let mut ok = reply(&tpl, 0x18, &server_hello());
    ok[22..24].copy_from_slice(&50003u16.to_be_bytes());
    packet::fix_checksums(&mut ok);
    e.observe(&ok, t0);
    let _ = e.handle(&with_port(&seg(&tpl, 1000, 1, &fine), 50004), 0, t0);
    let _ = e.expire(t0 + SILENT);
    assert!(e.take_auto_new().is_empty());
    let mut off = engine("youtube.com", "");
    let _ = off.handle(&seg(&tpl, 1000, 1, &h), 0, t0);
    assert_eq!(off.pending(), 0);
    let mut excl = engine("youtube.com", "");
    excl.autolist = true;
    excl.lists_mut().host_excludes.add("blocked.example");
    let _ = excl.handle(&seg(&tpl, 1000, 1, &h), 0, t0);
    assert_eq!(excl.pending(), 0);
}

#[test]
fn syn_marks_start_and_mid_stream_hello_is_ignored() {
    let tpl = template(true);
    let t = packet::parse(&tpl).unwrap();
    let mut syn = packet::segment(&t, 999, t.ts, 1, b"");
    let ip = 20;
    syn[ip + 13] = 0x02;
    packet::fix_checksums(&mut syn);
    let mut e = engine("youtube.com", "");
    assert_eq!(e.handle(&syn, 0, Instant::now()), Action::Pass);
    let h = hello("www.youtube.com", 0);
    assert_eq!(e.handle(&seg(&tpl, 5000, 1, &h), 0, Instant::now()), Action::Pass);
    assert_eq!(e.flows(), 1);
}

mod quic_sim {
    use super::*;
    use crate::desync::SNI_POOL;
    use crate::flows::{GROUP_BLOCK, NO_QUIC, QuicCfg, QuicMode, STRANGE_WAIT, TRIAL_KEEP, VIDEO};
    use crate::quic;

    const DCID: [u8; 8] = [9, 8, 7, 6, 5, 4, 3, 2];

    fn yt_hello() -> Vec<u8> {
        let (_, h) = quic::hello_of(&quic::tests::google()).unwrap();
        quic::with_sni(&h, "www.youtube.com").unwrap()
    }

    fn dgram(hello: &[u8], pn: u64, from: usize, to: usize) -> Vec<u8> {
        let mut frames = Vec::new();
        quic::crypto_frame(&mut frames, from as u64, &hello[from..to]);
        let pkt = quic::seal_initial(&DCID, &[], &[], pn, &frames, quic::MIN_DATAGRAM);
        packet::tests::sample_udp(&pkt)
    }

    fn server_reply(d: &[u8], first: u8) -> Vec<u8> {
        let mut p = d[..28].to_vec();
        p.extend_from_slice(&[first, 0, 0, 0, 1, 0, 0]);
        let total = p.len() as u16;
        p[2..4].copy_from_slice(&total.to_be_bytes());
        let (a, b) = (p[12..16].to_vec(), p[16..20].to_vec());
        p[12..16].copy_from_slice(&b);
        p[16..20].copy_from_slice(&a);
        let (s, t) = (p[20..22].to_vec(), p[22..24].to_vec());
        p[20..22].copy_from_slice(&t);
        p[22..24].copy_from_slice(&s);
        p[24..26].copy_from_slice(&15u16.to_be_bytes());
        packet::fix_checksums(&mut p);
        p
    }

    fn eng(mode: &str) -> Engine<u8> {
        engine("youtube.com", "").with_quic(QuicCfg::new(QuicMode::parse(mode).unwrap(), quic::tests::google()).unwrap())
    }

    fn payload(p: &[u8]) -> Vec<u8> {
        packet::parse_udp(p).unwrap().payload().to_vec()
    }

    #[test]
    fn split_puts_the_name_into_two_initial_datagrams() {
        let h = yt_hello();
        let d = dgram(&h, 3, 0, h.len());
        let mut e = eng("split");
        let out = sent(e.handle(&d, 0, Instant::now()));
        assert_eq!(out.len(), 2);
        let (at, len) = tls::sni_range(&quic::as_record(&h)).unwrap();
        let cut = (at - 5 + len / 2) as u64;
        let mut pns = Vec::new();
        let mut chunks = Vec::new();
        for p in &out {
            assert!(packet::checksums_ok(p));
            let body = payload(p);
            assert!(body.len() >= quic::MIN_DATAGRAM);
            let i = quic::open_initial(&body).unwrap();
            assert_eq!(i.dcid, DCID.to_vec());
            pns.push(i.pn);
            chunks.extend(quic::crypto_chunks(&i.frames).unwrap());
        }
        assert_eq!(pns, vec![2, 3], "последний пакет сохраняет номер оригинала");
        assert_eq!((chunks[0].0, chunks[0].1.len() as u64, chunks[1].0), (0, cut, cut));
        assert_eq!(quic::assemble(&chunks), h);
        assert!(quic::sni(&chunks[0].1).is_none(), "в первом пакете имени целиком нет");
        assert_eq!(e.stats.by_tech["quic-split"].used, 1);
        let first = dgram(&h, 0, 0, h.len());
        let mut e = eng("split");
        let out = sent(e.handle(&first, 0, Instant::now()));
        let pns: Vec<u64> = out.iter().map(|p| quic::open_initial(&payload(p)).unwrap().pn).collect();
        assert_eq!(pns, vec![0, 1]);
    }

    #[test]
    fn like_winws_sends_eleven_google_fakes_first() {
        let d = dgram(&yt_hello(), 0, 0, yt_hello().len());
        let mut e = eng("general");
        let t0 = Instant::now();
        let out = sent(e.handle(&d, 0, t0));
        assert_eq!(out.len(), 12);
        assert!(out[..11].iter().all(|p| payload(p) == quic::tests::google() && packet::checksums_ok(p)));
        assert_eq!(out[11], d);
        assert_eq!(e.pending(), 1);
        e.observe(&server_reply(&d, 0x40), t0);
        assert_eq!(e.pending(), 1);
        e.observe(&server_reply(&d, 0xC1), t0);
        assert_eq!((e.pending(), e.stats.answered), (0, 1));
        assert_eq!(e.stats.by_tech["quic-general"].answered, 1);
        assert_eq!(e.handle(&dgram(&yt_hello(), 1, 0, 10), 0, t0), Action::Pass);
    }

    #[test]
    fn gateway_sees_quic_answer_by_new_connection_id() {
        let h = yt_hello();
        let d = dgram(&h, 0, 0, h.len());
        let t0 = Instant::now();
        let mut e = eng("general");
        e.forward = true;
        let _ = sent(e.handle(&d, 0, t0));
        assert_eq!(e.pending(), 1);
        assert_eq!(e.handle(&dgram(&h, 1, 0, h.len()), 0, t0), Action::Pass);
        assert_eq!((e.pending(), e.stats.answered), (1, 0));
        let mut frames = Vec::new();
        quic::crypto_frame(&mut frames, 0, &[0x14]);
        let moved = packet::tests::sample_udp(&quic::seal_initial(&[1, 2, 3, 4, 5, 6, 7, 8], &[], &[], 2, &frames, quic::MIN_DATAGRAM));
        assert_eq!(e.handle(&moved, 0, t0), Action::Pass);
        assert_eq!((e.pending(), e.stats.answered), (0, 1));
    }

    #[test]
    fn random_fakes_carry_other_names() {
        let h = yt_hello();
        let d = dgram(&h, 0, 0, h.len());
        let mut e = eng("random");
        let out = sent(e.handle(&d, 0, Instant::now()));
        assert!((7..=13).contains(&out.len()));
        assert_eq!(out.last().unwrap(), &d);
        for f in &out[..out.len() - 1] {
            let p = payload(f);
            assert!(p.len() >= quic::MIN_DATAGRAM);
            let (_, fh) = quic::hello_of(&p).unwrap();
            assert!(SNI_POOL.contains(&quic::sni(&fh).unwrap().as_str()));
        }
    }

    #[test]
    fn shuffle_keeps_size_and_hello_but_hides_the_name() {
        let h = yt_hello();
        let d = dgram(&h, 0, 0, h.len());
        let mut e = eng("shuffle");
        let out = sent(e.handle(&d, 0, Instant::now()));
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].len(), d.len());
        assert!(packet::checksums_ok(&out[0]));
        let p = payload(&out[0]);
        let (i, back) = quic::hello_of(&p).unwrap();
        assert_eq!((back, i.pn), (h, 0));
        let chunks = quic::crypto_chunks(&i.frames).unwrap();
        assert!(chunks.len() > 4);
        assert_ne!(chunks[0].0, 0);
        assert!(!chunks.iter().any(|(_, b)| b.windows(15).any(|w| w == b"www.youtube.com")));
    }

    fn from_port(p: &[u8], port: u16) -> Vec<u8> {
        let mut q = p.to_vec();
        q[20..22].copy_from_slice(&port.to_be_bytes());
        packet::fix_checksums(&mut q);
        q
    }

    #[test]
    fn quic_adaptive_walks_to_block_and_stays() {
        let h = yt_hello();
        let base = dgram(&h, 0, 0, h.len());
        let mut e = eng("adaptive");
        let mut t = Instant::now();
        let mut port = 51000u16;
        let mut next = |e: &mut Engine<u8>, t: Instant| {
            port += 1;
            let d = from_port(&base, port);
            (e.handle(&d, 0, t), d)
        };
        for _ in 0..2 {
            let (a, _) = next(&mut e, t);
            assert_eq!(sent(a).len(), 12);
            t += SILENT;
            let _ = e.expire(t);
        }
        assert_eq!(e.quic_memory_of("www.youtube.com").map(|(m, _)| m), Some("quic-random"));
        let (a, d) = next(&mut e, t);
        let out = sent(a);
        assert!(out.len() > 6 && out.last() == Some(&d));
        e.observe(&server_reply(&d, 0xC1), t);
        assert_eq!(e.quic_memory_of("www.youtube.com").map(|(m, x)| (m, x.ok)), Some(("quic-random", 1)));
        for _ in 0..2 {
            let _ = next(&mut e, t);
            t += SILENT;
            let _ = e.expire(t);
        }
        let (a, d) = next(&mut e, t);
        assert_eq!(sent(a), vec![d]);
        t += SILENT;
        let _ = e.expire(t);
        let _ = next(&mut e, t);
        t += SILENT;
        let _ = e.expire(t);
        assert_eq!(e.quic_memory_of("www.youtube.com").map(|(m, _)| m), Some("quic-block"));
        for _ in 0..3 {
            let (a, _) = next(&mut e, t);
            assert_eq!(a, Action::Drop);
        }
        let saved = e.memory_text();
        assert!(saved.contains("www.youtube.com\tquic-block\t1\t"));
        let mut fresh = eng("adaptive");
        assert_eq!(fresh.load_memory(&saved), 1);
        assert_eq!(fresh.quic_memory_of("www.youtube.com").map(|(m, _)| m), Some("quic-block"));
        let mut fixed = eng("general");
        assert_eq!(fixed.load_memory(&saved), 0);
    }

    fn video_dgram(host: &str, port: u16) -> Vec<u8> {
        let h = quic::with_sni(&yt_hello(), host).unwrap();
        from_port(&dgram(&h, 0, 0, h.len()), port)
    }

    fn video_eng() -> Engine<u8> {
        let mut e = engine("youtube.com\ngooglevideo.com", "").with_quic(QuicCfg::new(QuicMode::Adaptive, quic::tests::google()).unwrap());
        e.track = true;
        e
    }

    fn one(e: &mut Engine<u8>, host: &str, port: u16, t: Instant, answer: bool) {
        let d = video_dgram(host, port);
        let _ = e.handle(&d, 0, t);
        if answer {
            e.observe(&server_reply(&d, 0xC1), t);
        } else {
            let _ = e.expire(t + SILENT);
        }
    }

    #[test]
    fn watching_video_never_changes_packets_or_decisions() {
        let t = Instant::now();
        let watch = std::sync::Arc::new(crate::qwatch::Shared::default());
        let run = |mode: QuicMode, watch: Option<std::sync::Arc<crate::qwatch::Shared>>| {
            let mut e = engine("youtube.com\ngooglevideo.com", "").with_quic(QuicCfg::new(mode, quic::tests::google()).unwrap());
            e.track = true;
            e.qwatch = watch;
            let mut out = Vec::new();
            for (i, host) in ["rr1---sn-a.googlevideo.com", "rr4---sn-a.c.youtube.com", "www.youtube.com", "redirector.googlevideo.com"].iter().enumerate() {
                let d = video_dgram(host, 53000 + i as u16);
                out.push(match e.handle(&d, 0, t) {
                    Action::Send(p) => p.into_iter().map(|(p, _)| p).collect(),
                    Action::Drop => vec![b"drop".to_vec()],
                    Action::Pass => vec![b"pass".to_vec()],
                    _ => panic!("неожиданное действие"),
                });
                e.observe(&server_reply(&d, 0xC1), t);
            }
            (out, e.memory_text(), e.recent.iter().map(|d| (d.technique, d.outcome)).collect::<Vec<_>>())
        };
        for mode in [QuicMode::Adaptive, QuicMode::Fake, QuicMode::Pass, QuicMode::Split] {
            assert!(run(mode, None) == run(mode, Some(watch.clone())), "{mode:?}");
        }
        assert_eq!(watch.totals().conns, 8, "только два сервера видео, по одному разу на режим");
        assert!(run(QuicMode::Block, None) == run(QuicMode::Block, Some(watch.clone())));
        assert_eq!(watch.totals().conns, 8, "заглушённый QUIC не считается");
    }

    #[test]
    fn video_cut_after_first_answer_moves_the_shared_quic_step() {
        let t = Instant::now();
        let last = |e: &Engine<u8>| e.recent.iter().last().and_then(|d| d.technique);
        for mode in [QuicMode::Adaptive, QuicMode::Fake] {
            let watch = std::sync::Arc::new(crate::qwatch::Shared::default());
            let mut e = engine("youtube.com\ngooglevideo.com", "").with_quic(QuicCfg::new(mode, quic::tests::google()).unwrap());
            e.track = true;
            e.qwatch = Some(watch.clone());
            let hosts: Vec<String> = (0..3).map(|i| format!("rr{i}---sn-cut.googlevideo.com")).collect();
            for (i, h) in hosts.iter().enumerate() {
                one(&mut e, h, 51000 + i as u16, t, true);
            }
            let first = last(&e);
            for h in &hosts[..2] {
                watch.cut(h, first.unwrap());
            }
            let _ = e.expire(t);
            one(&mut e, "rr7---sn-new.googlevideo.com", 51010, t, true);
            assert_eq!(last(&e), first, "{mode:?}: двух обрывов мало");
            one(&mut e, &hosts[0], 51011, t, true);
            watch.cut(&hosts[2], first.unwrap());
            let _ = e.expire(t);
            one(&mut e, "rr8---sn-new.googlevideo.com", 51012, t, true);
            if mode == QuicMode::Adaptive {
                assert_eq!(last(&e), Some("quic-random"), "три сервера оборвали видео, новый ответ оборванного не отменяет");
                one(&mut e, &hosts[1], 51013, t, true);
                assert_eq!(last(&e), Some("quic-random"), "оборванный сервер больше не держится за свой первый ответ");
            } else {
                assert_eq!(last(&e), first, "без самоподстройки QUIC обрывы ничего не меняют");
            }
            assert!(watch.take_cuts().is_empty());
        }
    }

    #[test]
    fn video_server_quic_block_is_temporary_and_not_saved() {
        let mut t = Instant::now();
        let mut e = video_eng();
        let host = "rr3---sn-stuck.googlevideo.com";
        one(&mut e, "www.youtube.com", 56000, t, true);
        for i in 0..6u16 {
            one(&mut e, host, 56001 + i, t, false);
            t += SILENT;
        }
        assert_eq!(e.quic_memory_of(host).map(|(m, _)| m), Some("quic-block"));
        assert_eq!(e.handle(&video_dgram(host, 56100), 0, t), Action::Drop);
        assert!(!e.memory_text().contains(host), "заглушённый видеосервер в файл не пишется: {}", e.memory_text());
        let mut other = video_eng();
        other.load_memory(&format!("{host}\tquic-block\t0\t7\nwww.gstatic.com\tquic-block\t76\t12\n"));
        assert_eq!((other.quic_memory_of(host).is_none(), other.quic_memory_of("www.gstatic.com").map(|(m, _)| m)), (true, Some("quic-block")), "старые записи видеосерверов не грузим, остальные как были");
        let _ = e.expire(t + GROUP_BLOCK);
        assert_eq!(e.quic_memory_of(host).map(|(m, _)| m), Some("quic-general"), "через 6 ч QUIC к этому серверу пробуется снова");
        assert_ne!(e.handle(&video_dgram(host, 56101), 0, t + GROUP_BLOCK), Action::Drop);
    }

    #[test]
    fn automatic_window_never_blocks_video_quic() {
        let t = Instant::now();
        let host = "rr1---sn-auto.googlevideo.com";
        for (kind, on, blocked) in [("auto", false, false), ("auto", true, false), ("ws", true, true)] {
            let ws = crate::ws::Shared::new(kind).unwrap();
            if on {
                ws.turn_on(t);
            }
            let mut e = video_eng().with_ws(ws);
            let act = e.handle(&video_dgram(host, 55000), 0, t);
            assert_eq!(act == Action::Drop, blocked, "{kind}, включено: {on}");
        }
    }

    #[test]
    fn video_servers_share_quic_experience_but_one_broken_server_does_not_count() {
        let mut t = Instant::now();
        let mut e = video_eng();
        for i in 0..3u16 {
            one(&mut e, &format!("rr{i}---sn-dead.googlevideo.com"), 52000 + i, t, false);
            t += SILENT;
        }
        assert!(!e.memory_text().contains(VIDEO), "без единого ответа это похоже на пропавшую сеть");
        let mut e = video_eng();
        one(&mut e, "www.youtube.com", 52100, t, true);
        for i in 0..3u16 {
            one(&mut e, "rr1---sn-dead.googlevideo.com", 52110 + i, t, false);
            t += SILENT;
        }
        assert!(!e.memory_text().contains(VIDEO), "один сервер не меняет остальных");
        one(&mut e, "www.youtube.com", 52120, t, true);
        one(&mut e, "rr9---sn-live.googlevideo.com", 52121, t, true);
        for i in 2..5u16 {
            one(&mut e, &format!("rr{i}---sn-dead.googlevideo.com"), 52130 + i, t, false);
            t += SILENT;
        }
        assert!(e.memory_text().contains(&format!("{VIDEO}\tquic-random\t")), "{}", e.memory_text());
        let fresh = sent(e.handle(&video_dgram("rr7---sn-new.googlevideo.com", 52200), 0, t));
        assert_ne!(fresh.len(), 1);
        assert_ne!(payload(&fresh[0]), quic::tests::google(), "новый сервер сразу начинает с общего шага");
        assert_eq!(e.recent.back().and_then(|d| d.technique), Some("quic-random"));
        let _ = e.handle(&video_dgram("rr9---sn-live.googlevideo.com", 52201), 0, t);
        assert_eq!(e.recent.back().and_then(|d| d.technique), Some("quic-general"), "рабочий сервер не трогаем");
        let mut back = video_eng();
        back.load_memory(&e.memory_text());
        assert!(back.memory_text().contains(VIDEO));
    }

    #[test]
    fn shared_quic_block_is_temporary() {
        let mut t = Instant::now();
        let mut e = video_eng();
        for step in 0..3u16 {
            one(&mut e, "www.youtube.com", 53000 + step * 100, t, true);
            for i in 0..3u16 {
                one(&mut e, &format!("rr{i}---sn-s{step}.googlevideo.com"), 53001 + step * 100 + i, t, false);
                t += SILENT;
            }
        }
        assert_eq!(e.handle(&video_dgram("rr1---sn-new.googlevideo.com", 53900), 0, t), Action::Drop);
        assert!(!e.memory_text().contains(VIDEO) && !e.memory_text().contains("quic-block"), "{}", e.memory_text());
        t += GROUP_BLOCK;
        let _ = e.expire(t);
        assert_eq!(sent(e.handle(&video_dgram("rr1---sn-new.googlevideo.com", 53901), 0, t)).len(), 12);
    }

    #[test]
    fn quic_can_be_turned_off_for_one_site_only() {
        let t = Instant::now();
        let mut e = eng("general");
        e.lists_mut().hosts.add("example.org");
        let site = vec!["youtube.com".to_string()];
        assert!(e.quic_try(&site, t));
        assert_eq!(e.handle(&video_dgram("www.youtube.com", 54000), 0, t), Action::Drop);
        assert_eq!(sent(e.handle(&video_dgram("notyoutube.example.org", 54001), 0, t)).len(), 12);
        assert!(!e.memory_text().contains(NO_QUIC), "проба не запоминается");
        let _ = e.expire(t + TRIAL_KEEP);
        assert_eq!(sent(e.handle(&video_dgram("www.youtube.com", 54002), 0, t)).len(), 12);
        assert!(e.quic_keep(&site));
        assert!(e.quic_try(&site, t));
        e.quic_back(&site);
        assert!(e.memory_text().contains(NO_QUIC), "отмена пробы не отменяет прежнее решение");
        let text = e.memory_text();
        assert!(text.contains("noquic:youtube.com\tquic-block\t0\t0"));
        let mut other = eng("adaptive");
        assert_eq!(other.load_memory(&text), 0);
        assert_eq!(other.handle(&video_dgram("www.youtube.com", 54003), 0, t), Action::Drop);
        other.quic_back(&site);
        assert_eq!(sent(other.handle(&video_dgram("www.youtube.com", 54004), 0, t)).len(), 12);
        assert!(!other.memory_text().contains(NO_QUIC));
        assert!(!engine("youtube.com", "").quic_try(&site, t), "QUIC не перехватывается");
    }

    #[test]
    fn manual_modes_keep_what_was_learned() {
        let text = "www.youtube.com\tquic-random\t3\t2\n";
        let mut e = eng("block");
        e.load_memory(text);
        assert_eq!(e.memory_text(), text);
        let tcp = "discord.com\tsni-split\t4\t2\nstat:ttl\tttl\t2\t1\nnode:2.17.147\tnone\t5\t0\n";
        let mut e = engine("discord.com", "").with_mode(Mode::parse("general").unwrap());
        e.load_memory(tcp);
        assert_eq!(e.memory_text(), tcp);
    }

    #[test]
    fn results_through_warp_are_not_remembered() {
        let usual = crate::tunnel::Network { own: ["192.0.2.77".parse().unwrap()].into(), tunnel: Default::default() };
        let mut t = Instant::now();
        let d = video_dgram("www.youtube.com", 55000);
        let src = packet::parse_udp(&d).unwrap().src;
        let mut e = eng("adaptive");
        e.set_network(usual.clone());
        one(&mut e, "www.youtube.com", 55001, t, true);
        assert_eq!((e.stats.answered, e.quic_memory_of("www.youtube.com")), (1, None), "новый адрес сначала проверяем");
        e.set_network(crate::tunnel::Network { own: usual.own.clone(), tunnel: [src].into() });
        t += STRANGE_WAIT;
        one(&mut e, "www.youtube.com", 55002, t, true);
        one(&mut e, "www.youtube.com", 55003, t, false);
        e.set_network(usual.clone());
        one(&mut e, "www.youtube.com", 55004, t + STRANGE_WAIT, false);
        assert_eq!(e.quic_memory_of("www.youtube.com"), None, "и сразу после отключения WARP тоже");
        e.set_network(crate::tunnel::Network { own: [src].into(), tunnel: Default::default() });
        one(&mut e, "www.youtube.com", 55005, t, true);
        assert_eq!(e.quic_memory_of("www.youtube.com").map(|(_, m)| m.ok), Some(1));
        let mut odd = eng("adaptive");
        odd.set_network(usual);
        one(&mut odd, "www.youtube.com", 55006, t, true);
        one(&mut odd, "www.youtube.com", 55007, t + STRANGE_WAIT, true);
        assert_eq!(odd.quic_memory_of("www.youtube.com").map(|(_, m)| m.ok), Some(1), "необычный адаптер не выключает самоподстройку");
    }

    #[test]
    fn block_drops_the_whole_flow() {
        let h = yt_hello();
        let mut e = eng("block");
        let now = Instant::now();
        assert_eq!(e.handle(&dgram(&h, 0, 0, h.len()), 0, now), Action::Drop);
        assert_eq!(e.handle(&dgram(&h, 1, 0, h.len()), 0, now), Action::Drop);
        assert_eq!((e.stats.handled, e.pending()), (1, 0));
    }

    #[test]
    fn hello_in_two_datagrams_and_unlisted_sites() {
        let h = yt_hello();
        let mut e = eng("general");
        let now = Instant::now();
        let a = dgram(&h, 1, 150, h.len());
        let b = dgram(&h, 0, 0, 150);
        assert_eq!(e.handle(&a, 1, now), Action::Hold);
        let out = sent(e.handle(&b, 2, now));
        assert_eq!(out.len(), 13);
        assert_eq!((&out[11], &out[12]), (&a, &b));
        let (_, g) = quic::hello_of(&quic::tests::google()).unwrap();
        let mut other = engine("youtube.com", "").with_quic(QuicCfg::new(QuicMode::Fake, quic::tests::google()).unwrap());
        assert_eq!(other.handle(&dgram(&g, 0, 0, g.len()), 0, now), Action::Pass);
        assert_eq!(other.stats.skipped, 1);
        let mut off = engine("youtube.com", "");
        assert_eq!(off.handle(&dgram(&h, 0, 0, h.len()), 0, now), Action::Pass);
    }

    #[test]
    fn stalled_quic_hello_is_released() {
        let h = yt_hello();
        let mut e = eng("general");
        let t0 = Instant::now();
        let part = dgram(&h, 0, 0, 200);
        assert_eq!(e.handle(&part, 7, t0), Action::Hold);
        assert!(e.expire(t0 + Duration::from_millis(100)).is_empty());
        let out = e.expire(t0 + REASM_WAIT);
        assert_eq!(out, vec![(part.clone(), 7)]);
        assert_eq!(e.handle(&dgram(&h, 1, 200, h.len()), 0, t0), Action::Pass);
    }
}

mod general_profiles {
    use super::*;
    use crate::flows::{IDLE, QuicCfg, QuicMode};
    use crate::profiles::{Own, Ports};
    use crate::quic;

    const HTTP_FAKE: &[u8] = b"\x16\x03\x01\x00\x10sferum-fake-bytes";
    const DST: &str = "142.250.74.110/32";

    fn eng(own: &str, hosts: &str, google: &str, ipset: &str) -> Engine<u8> {
        let mut h = Hosts::default();
        h.add_text(hosts);
        let mut g = Hosts::default();
        g.add_text(google);
        let lists = Lists {
            hosts: h,
            google: g,
            ipset: Nets::parse_text(ipset),
            own: Own::parse(own).unwrap(),
            game_tcp: Ports::parse("1024-65535").unwrap(),
            game_udp: Ports::parse("1024-65535").unwrap(),
            ..Default::default()
        };
        let pattern = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../bin/tls_clienthello_www_google_com.bin")).unwrap();
        let mut cfg = Config::general(pattern).unwrap();
        cfg.fake_http = HTTP_FAKE.to_vec();
        cfg.fake_voice = vec![0xAA; 64];
        cfg.fake_game_udp = vec![0xBB; 32];
        let mut n = 0u8;
        Engine::new(
            cfg,
            lists,
            Box::new(move |b: &mut [u8]| {
                for x in b.iter_mut() {
                    n = n.wrapping_add(37);
                    *x = n;
                }
            }),
        )
    }

    fn to_port(p: &[u8], port: u16) -> Vec<u8> {
        let mut q = p.to_vec();
        let at = if q[0] >> 4 == 6 { 40 } else { (q[0] & 0x0f) as usize * 4 };
        q[at + 2..at + 4].copy_from_slice(&port.to_be_bytes());
        packet::fix_checksums(&mut q);
        q
    }

    fn payloads(out: &[Vec<u8>]) -> Vec<Vec<u8>> {
        out.iter().map(|p| packet::parse(p).map(|t| t.payload().to_vec()).unwrap_or_else(|| packet::parse_udp(p).unwrap().payload().to_vec())).collect()
    }

    #[test]
    fn http_on_port_80_uses_the_http_fake() {
        let tpl = to_port(&template(true), 80);
        let req = b"GET / HTTP/1.1\r\nHost: rutracker.org\r\nAccept: */*\r\n\r\n".to_vec();
        let now = Instant::now();
        let mut e = eng("http", "rutracker.org", "", "");
        assert_eq!(e.handle(&syn(&tpl), 0, now), Action::Pass);
        let out = sent(e.handle(&seg(&tpl, 1000, 0x1234, &req), 0, now));
        assert_eq!(out.len(), 10);
        assert!(payloads(&out[..8]).iter().all(|p| p == HTTP_FAKE));
        assert_eq!(server(&out, 1000, Some(0x1000)), req);
        assert_eq!(e.stats.handled, 1);
        let mut off = eng("", "rutracker.org", "", "");
        let _ = off.handle(&syn(&tpl), 0, now);
        assert_eq!(off.handle(&seg(&tpl, 1000, 0x1234, &req), 0, now), Action::Pass);
        let mut other = eng("http", "example.org", "", "");
        let _ = other.handle(&syn(&tpl), 0, now);
        assert_eq!(other.handle(&seg(&tpl, 1000, 0x1234, &req), 0, now), Action::Pass);
        assert_eq!((other.stats.skipped, other.recent.len()), (0, 0));
    }

    #[test]
    fn google_list_zeroes_ip_id() {
        let tpl = template(true);
        let h = hello("www.youtube.com", 0);
        let now = Instant::now();
        let mut e = eng("google", "", "youtube.com", "");
        let out = sent(e.handle(&seg(&tpl, 1000, 0x1234, &h), 0, now));
        assert_eq!(out.len(), 10);
        assert!(out.iter().all(|p| packet::parse(p).unwrap().ip_id == 0 && packet::checksums_ok(p)));
        assert_eq!(server(&out, 1000, Some(0x1000)), h);
        let mut plain = eng("", "", "youtube.com", "");
        assert_eq!(plain.handle(&seg(&tpl, 1000, 0x1234, &h), 0, now), Action::Pass);
    }

    #[test]
    fn late_name_is_split_for_google_gateway_ipv6_and_without_timestamps() {
        let site = "www.youtube.com";
        let h = hello(site, 1300);
        let (at, len) = tls::sni_range(&h).unwrap();
        let mid = 1000 + (at + len / 2) as u32;
        let now = Instant::now();
        let go = |e: &mut Engine<u8>, a: &[u8], b: &[u8]| {
            *e = std::mem::replace(e, eng("google", "", "youtube.com", "")).with_mode(Mode::parse("sni-split").unwrap());
            assert_eq!(e.handle(a, 0, now), Action::Hold);
            let out = sent(e.handle(b, 0, now));
            assert!(out.iter().all(|p| packet::checksums_ok(p)));
            let late: Vec<(u32, u16, usize)> = out.iter().map(|p| packet::parse(p).unwrap()).filter(|t| t.seq >= 2200 && t.seq < 60_000).map(|t| (t.seq, t.ip_id, t.payload().len())).collect();
            assert_eq!(late.iter().map(|l| l.0).collect::<Vec<_>>(), vec![2200, mid], "{late:?}");
            assert_eq!(late.iter().map(|l| l.2).sum::<usize>(), h.len() - 1200);
            assert_eq!((e.stats.name_late, e.stats.name_cut), (1, 1));
            (out, late)
        };
        let tpl = template(true);
        let (a, b) = (seg(&tpl, 1000, 0x1234, &h[..1200]), seg(&tpl, 2200, 0x1235, &h[1200..]));
        let mut pc = eng("google", "", "youtube.com", "");
        let (out, _) = go(&mut pc, &a, &b);
        assert!(out.iter().all(|p| packet::parse(p).unwrap().ip_id == 0), "номера раздаст Windows");
        assert_eq!(server(&out, 1000, Some(0x1000)), h);

        let mut gate = eng("google", "", "youtube.com", "");
        gate.forward = true;
        let (out, late) = go(&mut gate, &a, &b);
        let real: Vec<u16> = out.iter().map(|p| packet::parse(p).unwrap()).filter(|t| t.ts.map(|x| x.val) == Some(0x1000)).map(|t| t.ip_id).collect();
        let mut unique = real.clone();
        unique.sort();
        unique.dedup();
        assert!(unique.len() == real.len() && !real.contains(&0), "в шлюзе номера частей разные: {real:?}, {late:?}");

        let old = template(false);
        let (a, b) = (seg(&old, 1000, 0x1234, &h[..1200]), seg(&old, 2200, 0x1235, &h[1200..]));
        let (out, _) = go(&mut eng("google", "", "youtube.com", ""), &a, &b);
        let kept: Vec<Vec<u8>> = out.into_iter().filter(|p| packet::parse(p).unwrap().ack == 7777).collect();
        assert_eq!(server(&kept, 1000, None), h);

        let mut six = packet::parse(&tpl).unwrap();
        six.v6 = true;
        six.flow = 0x6000_0000;
        (six.src, six.dst) = ("2001:db8::10".parse().unwrap(), "2a00:1450:4010::5d".parse().unwrap());
        let (a, b) = (packet::segment(&six, 1000, six.ts, 0, &h[..1200]), packet::segment(&six, 2200, six.ts, 0, &h[1200..]));
        let (out, _) = go(&mut eng("google", "", "youtube.com", ""), &a, &b);
        assert!(out.iter().all(|p| p[0] >> 4 == 6 && p.len() == 40 + u16::from_be_bytes([p[4], p[5]]) as usize));
    }

    #[test]
    fn discord_media_on_cloudflare_ports() {
        let now = Instant::now();
        let mut e = eng("cf", "", "", "");
        let out = sent(e.handle(&seg(&to_port(&template(true), 2053), 1000, 1, &hello("c-fra08.discord.media", 0)), 0, now));
        assert_eq!(out.len(), 10);
        let other = to_port(&template(true), 2083);
        assert_eq!(e.handle(&seg(&other, 1000, 1, &hello("example.org", 0)), 0, now), Action::Pass);
    }

    #[test]
    fn my_ips_cover_tcp_and_quic() {
        let now = Instant::now();
        let mut e = eng("myip-tcp", "", "", DST);
        assert_eq!(sent(e.handle(&seg(&template(true), 1000, 1, &hello("example.org", 0)), 0, now)).len(), 10);
        let alt = to_port(&template(true), 8443);
        assert_eq!(sent(e.handle(&seg(&alt, 1000, 1, &hello("example.org", 0)), 0, now)).len(), 10);
        let mut none = eng("myip-tcp", "", "", "10.0.0.0/8");
        assert_eq!(none.handle(&seg(&template(true), 1000, 1, &hello("example.org", 0)), 0, now), Action::Pass);
        let (_, g) = quic::hello_of(&quic::tests::google()).unwrap();
        let named = quic::with_sni(&g, "example.org").unwrap();
        let mut frames = Vec::new();
        quic::crypto_frame(&mut frames, 0, &named);
        let d = packet::tests::sample_udp(&quic::seal_initial(&[1, 2, 3, 4, 5, 6, 7, 8], &[], &[], 0, &frames, quic::MIN_DATAGRAM));
        let mut q = eng("myip-quic", "", "", "142.250.1.1/32").with_quic(QuicCfg::new(QuicMode::Fake, quic::tests::google()).unwrap());
        assert_eq!(sent(q.handle(&d, 0, now)).len(), 12);
        let mut q2 = eng("", "", "", "142.250.1.1/32").with_quic(QuicCfg::new(QuicMode::Fake, quic::tests::google()).unwrap());
        assert_eq!(q2.handle(&d, 0, now), Action::Pass);
    }

    #[test]
    fn game_tcp_only_first_packet_to_my_ips() {
        let tpl = to_port(&template(true), 27015);
        let data = vec![0x55u8; 40];
        let now = Instant::now();
        let mut e = eng("game-tcp", "", "", DST);
        let _ = e.handle(&syn(&tpl), 0, now);
        let out = sent(e.handle(&seg(&tpl, 1000, 1, &data), 0, now));
        assert!(payloads(&out[..8]).iter().all(|p| p == HTTP_FAKE));
        assert_eq!(server(&out, 1000, Some(0x1000)), data);
        assert_eq!(e.handle(&seg(&tpl, 1040, 2, &data), 0, now), Action::Pass);
        let mut far = eng("game-tcp", "", "", "10.0.0.0/8");
        let _ = far.handle(&syn(&tpl), 0, now);
        assert_eq!(far.handle(&seg(&tpl, 1000, 1, &data), 0, now), Action::Pass);
        let h = hello("oc.e4mc.link", 0);
        let mut quiet = eng("game-tcp", "e4mc.link", "", "10.0.0.0/8");
        quiet.track = true;
        let _ = quiet.handle(&syn(&tpl), 0, now);
        assert_eq!(quiet.handle(&seg(&tpl, 1000, 1, &h), 0, now), Action::Pass);
        assert!(quiet.recent.is_empty() && quiet.stats.skipped == 0);
        let mut mine = eng("game-tcp", "", "", DST);
        let _ = mine.handle(&syn(&tpl), 0, now);
        let out = sent(mine.handle(&seg(&tpl, 1000, 1, &h), 0, now));
        assert!(payloads(&out[..8]).iter().all(|p| p == HTTP_FAKE));
    }

    #[test]
    fn discord_voice_and_stun_get_fakes() {
        let mut disc = vec![0u8; 74];
        disc[1] = 1;
        disc[3] = 70;
        let d = to_port(&packet::tests::sample_udp(&disc), 19300);
        let now = Instant::now();
        let mut e = eng("voice", "", "", "");
        let out = sent(e.handle(&d, 0, now));
        assert_eq!(out.len(), 7);
        assert!(payloads(&out[..6]).iter().all(|p| p == &vec![0xAA; 64]));
        assert!(out.iter().all(|p| packet::checksums_ok(p)));
        assert_eq!(out[6], d);
        assert_eq!(e.stats.voice, 1);
        let rtp = to_port(&packet::tests::sample_udp(&[0x80u8; 100]), 19300);
        assert_eq!(e.handle(&rtp, 0, now), Action::Pass);
        let mut off = eng("", "", "", "");
        assert_eq!(off.handle(&d, 0, now), Action::Pass);
    }

    #[test]
    fn game_udp_first_two_datagrams() {
        let d = to_port(&packet::tests::sample_udp(&[7u8; 50]), 27015);
        let now = Instant::now();
        let mut e = eng("game-udp", "", "", "142.250.1.1/32");
        for _ in 0..2 {
            let out = sent(e.handle(&d, 0, now));
            assert_eq!(out.len(), 11);
            assert!(payloads(&out[..10]).iter().all(|p| p == &vec![0xBB; 32]));
        }
        assert_eq!(e.handle(&d, 0, now), Action::Pass);
        assert_eq!(e.stats.game_udp, 2);
        let _ = e.expire(now + IDLE);
        assert_eq!(sent(e.handle(&d, 0, now + IDLE)).len(), 11);
        let mut far = eng("game-udp", "", "", "10.0.0.0/8");
        assert_eq!(far.handle(&d, 0, now), Action::Pass);
    }

    fn from_port(port: u16) -> Vec<u8> {
        let mut d = to_port(&packet::tests::sample_udp(&[7u8; 50]), 27015);
        d[20..22].copy_from_slice(&port.to_be_bytes());
        packet::fix_checksums(&mut d);
        d
    }

    fn answer(out: &[u8]) -> Vec<u8> {
        let mut r = out.to_vec();
        let (src, dst) = (r[12..16].to_vec(), r[16..20].to_vec());
        r[12..16].copy_from_slice(&dst);
        r[16..20].copy_from_slice(&src);
        let (sp, dp) = (r[20..22].to_vec(), r[22..24].to_vec());
        r[20..22].copy_from_slice(&dp);
        r[22..24].copy_from_slice(&sp);
        packet::fix_checksums(&mut r);
        r
    }

    #[test]
    fn game_udp_adapts_per_program_without_my_ip() {
        use crate::flows::{Mode, SILENT, udp_key};
        use crate::procs::{Owner, Source};
        let now = Instant::now();
        let mut e = eng("game-udp", "", "", "10.0.0.0/8")
            .with_mode(Mode::parse("adaptive").unwrap())
            .with_udp_apps(Box::new(|_, _| Some(Owner { pid: 7, name: Some("game.exe".into()), source: Source::Table })));
        e.track = true;
        let key = udp_key(Some("game.exe"));
        for i in 0..3u32 {
            let at = now + SILENT * (2 * i);
            assert_eq!(e.handle(&from_port(40001 + i as u16), 0, at), Action::Pass);
            let _ = e.expire(at + SILENT);
        }
        assert_eq!(e.stats.silent, 3);
        assert_eq!(e.udp_memory_of(&key).map(|(t, m)| (t, m.fails)), Some(("udp-fake", 3)));
        let at = now + SILENT * 10;
        let d = from_port(40010);
        let out = sent(e.handle(&d, 0, at));
        assert_eq!(out.len(), 11);
        assert!(payloads(&out[..10]).iter().all(|p| p == &vec![0xBB; 32]));
        e.observe(&answer(&d), at);
        assert_eq!(e.udp_memory_of(&key).map(|(t, m)| (t, m.ok)), Some(("udp-fake", 1)));
        assert_eq!(e.take_redeemed().len(), 3);
        assert_eq!(sent(e.handle(&d, 0, at)).len(), 11);
        assert_eq!(e.handle(&d, 0, at), Action::Pass);
        assert_eq!(e.recent.back().map(|r| (r.host.clone(), r.technique)), Some((Some(key.clone()), Some("udp-fake"))));
        assert!(e.memory_text().contains("udp:game.exe\tudp-fake\t1\t3\n"));
        let mut fresh = eng("game-udp", "", "", "10.0.0.0/8").with_mode(Mode::parse("adaptive").unwrap());
        assert_eq!(fresh.load_memory(&e.memory_text()), 1);
        assert_eq!(fresh.udp_memory_of(&key).map(|(t, _)| t), Some("udp-fake"));
        let mut fixed = eng("game-udp", "", "", "10.0.0.0/8");
        assert_eq!(fixed.handle(&from_port(40020), 0, at), Action::Pass);
        assert!(fixed.udp_memory_of(&key).is_none());
    }

    #[test]
    fn silent_relays_do_not_switch_while_others_answer() {
        use crate::flows::{Mode, SILENT, UDP_WINDOW, udp_key};
        use crate::procs::{Owner, Source};
        let now = Instant::now();
        let mut e = eng("game-udp", "", "", "10.0.0.0/8")
            .with_mode(Mode::parse("adaptive").unwrap())
            .with_udp_apps(Box::new(|_, _| Some(Owner { pid: 7, name: Some("dota2.exe".into()), source: Source::Table })));
        let key = udp_key(Some("dota2.exe"));
        let d = from_port(40100);
        assert_eq!(e.handle(&d, 0, now), Action::Pass);
        e.observe(&answer(&d), now);
        for i in 0..4u32 {
            let at = now + SILENT * (2 * i + 1);
            assert_eq!(e.handle(&from_port(40101 + i as u16), 0, at), Action::Pass);
            let _ = e.expire(at + SILENT);
        }
        assert_eq!(e.udp_memory_of(&key).map(|(t, m)| (t, m.fails)), Some(("udp-none", 4)));
        let later = now + UDP_WINDOW + SILENT * 10;
        assert_eq!(e.handle(&from_port(40200), 0, later), Action::Pass);
        let _ = e.expire(later + SILENT);
        assert_eq!(e.udp_memory_of(&key).map(|(t, _)| t), Some("udp-fake"));
        assert_eq!(sent(e.handle(&from_port(40201), 0, later + SILENT * 2)).len(), 11);
    }

    #[test]
    fn noisy_program_is_left_alone() {
        use crate::flows::{Mode, SILENT};
        let now = Instant::now();
        let mut e = eng("game-udp", "", "", "10.0.0.0/8").with_mode(Mode::parse("adaptive").unwrap());
        e.track = true;
        for i in 0..40u16 {
            assert_eq!(e.handle(&from_port(41000 + i), 0, now), Action::Pass);
        }
        let _ = e.expire(now + SILENT);
        assert_eq!((e.stats.silent, e.recent.len()), (2, 2));
        let later = now + SILENT * 2;
        for i in 0..200u16 {
            assert_eq!(e.handle(&from_port(42000 + i), 0, later), Action::Pass);
        }
        let _ = e.expire(later + SILENT);
        assert_eq!((e.stats.silent, e.recent.len()), (4, 4));
        let _ = e.expire(later + SILENT * 2);
        assert_eq!(e.handle(&from_port(45000), 0, later + SILENT * 2), Action::Pass);
        let _ = e.expire(later + SILENT * 4);
        assert_eq!(e.recent.len(), 4);
    }
}

#[test]
fn background_check_tries_next_technique_without_touching_stats() {
    let tpl = template(true);
    let h = hello("www.youtube.com", 0);
    let mut e = engine("youtube.com", "").with_mode(Mode::parse("adaptive").unwrap());
    e.track = true;
    let t0 = Instant::now();
    for port in [50021u16, 50022] {
        sent(e.handle(&with_port(&seg(&tpl, 1000, 1, &h), port), 0, t0));
        let mut rst = reply(&tpl, 0x04, b"");
        rst[22..24].copy_from_slice(&port.to_be_bytes());
        packet::fix_checksums(&mut rst);
        e.observe(&rst, t0);
    }
    assert_eq!(e.memory_of("www.youtube.com").map(|(t, _)| t), Some("sni-split"));
    assert!(e.bg_targets(t0 + Duration::from_secs(5)).is_empty());
    let later = t0 + BG_IDLE;
    let targets = e.bg_targets(later);
    assert_eq!(targets.iter().map(|t| t.0.as_str()).collect::<Vec<_>>(), vec!["www.youtube.com"]);
    assert!(e.bg_targets(later + Duration::from_secs(1)).is_empty());
    let (handled, reset) = (e.stats.handled, e.stats.reset);
    e.add_bg_port(50030);
    let probe = sent(e.handle(&with_port(&seg(&tpl, 1000, 1, &h), 50030), 0, later));
    assert!(probe.len() > 1);
    let mut ok = reply(&tpl, 0x18, &server_hello());
    ok[22..24].copy_from_slice(&50030u16.to_be_bytes());
    packet::fix_checksums(&mut ok);
    e.observe(&ok, later);
    assert_eq!((e.stats.handled, e.stats.reset, e.stats.answered), (handled, reset, 0));
    assert_eq!(e.take_redeemed().len(), 2);
    assert_eq!(e.recent.back().and_then(|d| d.app.clone()).as_deref(), Some(BG_APP));
    assert_eq!(e.memory_of("www.youtube.com").map(|(t, m)| (t, m.ok)), Some(("sni-split", 1)));
    assert!(e.bg_targets(later + BG_EVERY * 2).is_empty());
}

#[test]
fn background_check_takes_turns_between_sites() {
    let tpl = template(true);
    let mut e = engine("youtube.com", "").with_mode(Mode::parse("adaptive").unwrap());
    e.track = true;
    let t0 = Instant::now();
    for (i, name) in ["a.youtube.com", "b.youtube.com", "c.youtube.com"].iter().enumerate() {
        let port = 50050 + i as u16;
        sent(e.handle(&with_port(&seg(&tpl, 1000, 1, &hello(name, 0)), port), 0, t0));
        let mut rst = reply(&tpl, 0x04, b"");
        rst[22..24].copy_from_slice(&port.to_be_bytes());
        packet::fix_checksums(&mut rst);
        e.observe(&rst, t0);
    }
    let first: Vec<String> = e.bg_targets(t0 + BG_IDLE).into_iter().map(|t| t.0).collect();
    assert_eq!(first.len(), 2);
    let second: Vec<String> = e.bg_targets(t0 + BG_IDLE + BG_EVERY).into_iter().map(|t| t.0).collect();
    let missed = ["a.youtube.com", "b.youtube.com", "c.youtube.com"].into_iter().find(|n| !first.iter().any(|f| f == n)).unwrap();
    assert_eq!(second.first().map(String::as_str), Some(missed));
}

fn answered_flow(e: &mut Engine<u8>, tpl: &[u8], port: u16, site: &str, t0: Instant) -> u32 {
    let h = hello(site, 0);
    e.handle(&with_port(&syn(tpl), port), 0, t0);
    e.observe(&with_port_in(&syn_ack(tpl, 52), port), t0);
    sent(e.handle(&with_port(&seg(tpl, 1000, 1, &h), port), 0, t0));
    let mut ok = reply(tpl, 0x18, &server_hello());
    ok[22..24].copy_from_slice(&port.to_be_bytes());
    packet::fix_checksums(&mut ok);
    e.observe(&ok, t0);
    1000 + h.len() as u32
}

fn with_port_in(pkt: &[u8], port: u16) -> Vec<u8> {
    let mut p = pkt.to_vec();
    p[22..24].copy_from_slice(&port.to_be_bytes());
    packet::fix_checksums(&mut p);
    p
}

fn client_data(tpl: &[u8], port: u16, seq: u32, received: u32, data: &[u8]) -> Vec<u8> {
    with_ack(&with_port(&seg(tpl, seq, 7, data), port), 5001u32.wrapping_add(received))
}

#[test]
fn frozen_download_is_noticed_and_sends_the_site_to_warp() {
    use crate::warp::Shared;
    let tpl = template(true);
    let mut e = engine("rbxcdn.com", "").with_mode(Mode::parse("adaptive").unwrap()).with_warp(Shared::new(40000, vec![]));
    e.track = true;
    e.dns_alt = true;
    let t0 = Instant::now();
    let next = answered_flow(&mut e, &tpl, 50060, "tr.rbxcdn.com", t0);
    assert_eq!((e.stats.answered, e.stats.frozen), (1, 0));
    let req = b"GET /image";
    e.handle(&client_data(&tpl, 50060, next, 3000, req), 0, t0);
    let stuck = 17 * 1024;
    let more = next + req.len() as u32;
    e.handle(&client_data(&tpl, 50060, more, stuck, req), 0, t0 + Duration::from_millis(500));
    for ms in [800u64, 1600, 2900] {
        e.handle(&client_data(&tpl, 50060, more, stuck, req), 0, t0 + Duration::from_millis(500 + ms));
        assert_eq!(e.stats.frozen, 0, "рано: {ms} мс");
    }
    e.handle(&client_data(&tpl, 50060, more, stuck, req), 0, t0 + Duration::from_millis(4000));
    assert_eq!((e.stats.answered, e.stats.frozen), (0, 1));
    assert_eq!(e.stats.by_tech["general"].frozen, 1);
    assert_eq!(e.recent.back().and_then(|d| d.outcome), Some(Outcome::Frozen));
    let dst = packet::parse(&tpl).unwrap().dst;
    assert_eq!(e.avoid("tr.rbxcdn.com", t0), vec![dst]);
    assert!(e.avoid("other.rbxcdn.com", t0).is_empty());
    assert!(e.take_flush());
    assert!(!e.take_flush());
    assert!(e.notes.iter().any(|n| n.contains("заморозка: tr.rbxcdn.com") && n.contains("17 КБ") && n.contains("другой адрес")));
    assert_eq!(e.memory_of("tr.rbxcdn.com").map(|(t, _)| t), Some("general"));
    e.handle(&client_data(&tpl, 50060, more, stuck, req), 0, t0 + Duration::from_secs(6));
    assert_eq!(e.stats.frozen, 1);

    let t1 = t0 + Duration::from_secs(10);
    let next = answered_flow(&mut e, &tpl, 50061, "tr.rbxcdn.com", t1);
    e.handle(&client_data(&tpl, 50061, next, 20 * 1024, b"x"), 0, t1);
    let mut fin = client_data(&tpl, 50061, next + 1, 20 * 1024, b"");
    let ihl = ((fin[0] & 0x0f) as usize) * 4;
    fin[ihl + 13] = 0x11;
    packet::fix_checksums(&mut fin);
    e.handle(&fin, 0, t1 + Duration::from_secs(1));
    e.handle(&fin, 0, t1 + Duration::from_secs(2));
    assert_eq!(e.stats.frozen, 1);
    e.handle(&fin, 0, t1 + Duration::from_secs(5));
    assert_eq!(e.stats.frozen, 2);
    assert_eq!(e.memory_of("tr.rbxcdn.com").map(|(t, _)| t), Some("warp"));
    assert!(e.notes.iter().any(|n| n.contains("через WARP")));
}

#[test]
fn normal_download_and_lost_packet_are_not_a_freeze() {
    let tpl = template(true);
    let mut e = engine("rbxcdn.com", "").with_mode(Mode::parse("adaptive").unwrap());
    e.track = true;
    let t0 = Instant::now();
    let next = answered_flow(&mut e, &tpl, 50070, "tr.rbxcdn.com", t0);
    let req = b"GET /a";
    e.handle(&client_data(&tpl, 50070, next, 3000, req), 0, t0);
    e.handle(&client_data(&tpl, 50070, next, 15 * 1024, req), 0, t0 + Duration::from_millis(300));
    e.handle(&client_data(&tpl, 50070, next + req.len() as u32, 26 * 1024, req), 0, t0 + Duration::from_secs(4));
    e.handle(&client_data(&tpl, 50070, next + 2 * req.len() as u32, 26 * 1024, req), 0, t0 + Duration::from_secs(9));
    assert_eq!(e.stats.frozen, 0);

    let next = answered_flow(&mut e, &tpl, 50071, "tr.rbxcdn.com", t0);
    e.handle(&client_data(&tpl, 50071, next, 4000, req), 0, t0);
    e.handle(&client_data(&tpl, 50071, next, 4000, req), 0, t0 + Duration::from_secs(5));
    assert_eq!(e.stats.frozen, 0, "до 12 КБ это не заморозка");

    let next = answered_flow(&mut e, &tpl, 50073, "tr.rbxcdn.com", t0);
    e.handle(&client_data(&tpl, 50073, next, 19 * 1024, req), 0, t0);
    let idle = next + req.len() as u32;
    for s in [45u64, 46, 47, 90] {
        e.handle(&client_data(&tpl, 50073, idle - 1, 19 * 1024, &[0]), 0, t0 + Duration::from_secs(s));
    }
    assert_eq!(e.stats.frozen, 0, "проверка связи на простое — не заморозка");
    e.handle(&client_data(&tpl, 50073, next, 19 * 1024, req), 0, t0 + Duration::from_secs(95));
    assert_eq!(e.stats.frozen, 0, "один повтор на простаивающем соединении — потерянный пакет, а не заморозка");
    e.handle(&client_data(&tpl, 50073, next, 19 * 1024, req), 0, t0 + Duration::from_millis(95_600));
    assert_eq!(e.stats.frozen, 0, "повторы идут меньше 2 с");
    e.handle(&client_data(&tpl, 50073, next, 19 * 1024, req), 0, t0 + Duration::from_millis(97_100));
    assert_eq!(e.stats.frozen, 1, "повторы данных дольше 2 с — заморозка");
    e.stats.frozen = 0;

    let next = answered_flow(&mut e, &tpl, 50072, "tr.rbxcdn.com", t0);
    e.handle(&client_data(&tpl, 50072, next, 64 * 1024, req), 0, t0);
    e.handle(&client_data(&tpl, 50072, next + req.len() as u32, 17 * 1024, req), 0, t0 + Duration::from_secs(1));
    e.handle(&client_data(&tpl, 50072, next + req.len() as u32, 17 * 1024, req), 0, t0 + Duration::from_secs(5));
    assert_eq!(e.stats.frozen, 0, "после 32 КБ соединение больше не проверяется");
    assert_eq!(e.stats.answered, 3);
}

const INGEST: &str = "a.rtmps.youtube.com";

fn stream_second(e: &mut Engine<u8>, tpl: &[u8], port: u16, seq: &mut u32, received: u32, at: Instant) {
    for _ in 0..750 {
        e.handle(&client_data(tpl, port, *seq, received, &[0x5a; 1400]), 0, at);
        *seq = seq.wrapping_add(1400);
    }
}

fn outage(e: &mut Engine<u8>, tpl: &[u8], port: u16, unanswered: u32, received: u32, at: Instant) {
    for ms in [300u64, 900, 2100, 4500] {
        e.handle(&client_data(tpl, port, unanswered, received, &[0x5a; 1400]), 0, at + Duration::from_millis(ms));
    }
}

#[test]
fn network_outage_during_a_stream_is_not_a_freeze() {
    use crate::flows::{FREEZE_HI, FREEZE_LO};
    use crate::warp::Shared;
    let tpl = template(true);
    let mut e = engine("youtube.com", "").with_mode(Mode::parse("adaptive").unwrap()).with_warp(Shared::new(40000, vec![]));
    e.track = true;
    e.dns_alt = true;
    let mut t = Instant::now();
    for port in [50080u16, 50081, 50082] {
        let mut seq = answered_flow(&mut e, &tpl, port, INGEST, t);
        let mut received = 8600;
        for _ in 0..40 {
            t += Duration::from_secs(1);
            received += 209;
            stream_second(&mut e, &tpl, port, &mut seq, received, t);
        }
        assert!((FREEZE_LO..FREEZE_HI).contains(&received), "{received}");
        outage(&mut e, &tpl, port, seq.wrapping_sub(1400), received, t);
        t += Duration::from_secs(10);
    }
    assert_eq!((e.stats.answered, e.stats.frozen, e.stats.silent), (3, 0, 0));
    assert!(!e.is_frozen(INGEST) && !e.take_flush() && e.avoid(INGEST, t).is_empty());
    assert_eq!(e.memory_of(INGEST).map(|(t, m)| (t, m.ok, m.fails)), Some(("general", 3, 0)));
    let notes: Vec<&String> = e.notes.iter().filter(|n| n.contains("остановка") || n.contains("заморозка")).collect();
    assert_eq!(notes.len(), 3, "{notes:?}");
    assert!(notes.iter().all(|n| n.starts_with("остановка отправки (только запись): a.rtmps.youtube.com") && n.contains("принял 40 МБ за 40 с и замолчал") && n.contains("приём general")), "{notes:?}");
}

#[test]
fn stopped_upload_is_written_down_at_any_moment() {
    let tpl = template(true);
    for received in [9000u32, 20 * 1024, 100 * 1024, 300 * 1024] {
        let mut e = engine("youtube.com", "").with_mode(Mode::parse("adaptive").unwrap());
        let mut t = Instant::now();
        let mut seq = answered_flow(&mut e, &tpl, 50083, INGEST, t);
        for so_far in [8600, received] {
            t += Duration::from_secs(1);
            stream_second(&mut e, &tpl, 50083, &mut seq, so_far, t);
        }
        outage(&mut e, &tpl, 50083, seq.wrapping_sub(1400 * 700), received, t);
        assert_eq!(e.stats.frozen, 0);
        assert_eq!(e.notes.iter().filter(|n| n.starts_with("остановка отправки") && n.contains("принял 1 МБ за 2 с")).count(), 1, "{received}: {:?}", e.notes);
    }
}

#[test]
fn stop_is_named_by_who_was_sending() {
    let tpl = template(true);
    for (requests, received, frozen, note) in [(28u32, 17u32, 1, "заморозка"), (100, 17, 0, "остановка отправки"), (100, 200, 0, "поздняя остановка"), (100, 300, 0, "")] {
        let mut e = engine("rbxcdn.com", "").with_mode(Mode::parse("adaptive").unwrap());
        let t = Instant::now();
        let mut seq = answered_flow(&mut e, &tpl, 50084, "tr.rbxcdn.com", t);
        for i in 0..=requests {
            let so_far = if i < requests { 5 } else { received };
            e.handle(&client_data(&tpl, 50084, seq, so_far * 1024, &[0x47; 1400]), 0, t);
            seq = seq.wrapping_add(1400);
        }
        outage(&mut e, &tpl, 50084, seq.wrapping_sub(1400), received * 1024, t);
        assert_eq!(e.stats.frozen, frozen, "запросов {requests}, получено {received} КБ");
        assert_eq!(e.notes.len(), !note.is_empty() as usize, "запросов {requests}, получено {received} КБ: {:?}", e.notes);
        assert!(e.notes.iter().all(|n| n.starts_with(note)), "запросов {requests}, получено {received} КБ: {:?}", e.notes);
    }
}

#[test]
fn outage_does_not_blame_a_stream_without_bypass() {
    let tpl = template(true);
    let mut e = engine("youtube.com", "").with_mode(Mode::parse("adaptive").unwrap());
    assert_eq!(e.load_memory("a.rtmps.youtube.com\tnone\t0\t0\n"), 1);
    let mut t = Instant::now();
    for (port, closed) in [(50085u16, false), (50086, true), (50087, false)] {
        let h = hello(INGEST, 0);
        e.handle(&with_port(&syn(&tpl), port), 0, t);
        e.observe(&with_port_in(&syn_ack(&tpl, 52), port), t);
        assert_eq!(e.handle(&with_port(&seg(&tpl, 1000, 1, &h), port), 0, t), Action::Pass);
        e.observe(&with_port_in(&reply(&tpl, 0x18, &server_hello()), port), t);
        let mut seq = 1000 + h.len() as u32;
        for _ in 0..5 {
            t += Duration::from_secs(1);
            stream_second(&mut e, &tpl, port, &mut seq, 9000, t);
        }
        if closed {
            let mut fin = client_data(&tpl, port, seq, 9000, b"");
            let ihl = ((fin[0] & 0x0f) as usize) * 4;
            fin[ihl + 13] = 0x11;
            packet::fix_checksums(&mut fin);
            e.handle(&fin, 0, t + Duration::from_secs(2));
        } else {
            outage(&mut e, &tpl, port, seq.wrapping_sub(1400), 9000, t);
        }
        t += Duration::from_secs(10);
    }
    assert_eq!((e.stats.answered, e.stats.silent), (3, 0));
    assert_eq!(e.memory_of(INGEST).map(|(t, m)| (t, m.fails)), Some(("none", 0)));
}

#[test]
fn warp_step_resets_once_then_settles_through_proxy() {
    use crate::warp::Shared;
    let tpl = template(true);
    let h = hello("www.youtube.com", 0);
    let shared = Shared::new(40000, vec!["youtube.com".into()]);
    let mut e = engine("youtube.com", "").with_mode(Mode::parse("adaptive").unwrap()).with_warp(shared.clone());
    e.track = true;
    let t0 = Instant::now();
    let off = sent(e.handle(&with_port(&seg(&tpl, 1000, 1, &h), 50040), 0, t0));
    assert!(off.len() > 1);
    assert!(shared.wanted(t0));
    shared.set_listen(40400);
    shared.set_ready(true);
    let raw = with_port(&seg(&tpl, 1000, 1, &h), 50041);
    let dst = packet::parse(&raw).unwrap().dst;
    match e.handle(&raw, 0, t0) {
        Action::Reject(rst, _) => {
            let r = packet::parse(&rst).unwrap();
            assert_eq!((r.sport, r.dport, r.flags), (443, 50041, 0x14));
        }
        other => panic!("expected Reject, got {other:?}"),
    }
    assert!(shared.has_ip(&dst));
    assert!(sent(e.handle(&with_port(&seg(&tpl, 1000, 1, &h), 50042), 0, t0)).len() > 1);
    e.warp_settle(Some("www.youtube.com".into()), 50043, dst, 443, Outcome::Answered, t0);
    assert_eq!(e.recent.back().map(|d| (d.technique, d.outcome)), Some((Some("warp"), Some(Outcome::Answered))));
    assert_eq!(e.stats.by_tech["warp"].answered, 1);
    let mut plain = engine("youtube.com", "").with_mode(Mode::parse("adaptive").unwrap()).with_warp(Shared::new(40000, vec![]));
    assert!(plain.memory_text().is_empty());
    assert!(plain.load_memory("www.youtube.com\twarp\t3\t16\n") == 1);
    assert_eq!(plain.memory_of("www.youtube.com").map(|(t, _)| t), Some("warp"));
    let mut fixed = engine("youtube.com", "").with_warp(Shared::new(40000, vec![]));
    assert_eq!(fixed.load_memory("www.youtube.com\twarp\t3\t16\n"), 0);
    let mut late = engine("youtube.com", "").with_mode(Mode::parse("adaptive").unwrap());
    assert_eq!(late.load_memory("www.youtube.com\twarp\t3\t16\nmail.ru\tsni-max\t2\t1\n"), 1);
    let late = late.with_warp(Shared::new(40000, vec![]));
    assert_eq!(late.memory_of("www.youtube.com").map(|(t, _)| t), Some("warp"));
    assert_eq!(late.memory_of("mail.ru").map(|(t, _)| t), Some("sni-pool"));
    assert!(late.memory_text().contains("www.youtube.com\twarp"));
}

#[test]
fn subdomain_inherits_seeded_parent_technique() {
    let tpl = template(true);
    let h = hello("www.youtube.com", 0);
    let mut e = engine("youtube.com", "").with_mode(Mode::parse("adaptive").unwrap());
    assert_eq!(e.load_memory("youtube.com\tsni-split\t0\t0\n"), 1);
    let t0 = Instant::now();
    let out = sent(e.handle(&with_port(&seg(&tpl, 1000, 1, &h), 50060), 0, t0));
    let (at, len) = tls::sni_range(&h).unwrap();
    assert_eq!(first_cut(&out), at + len / 2);
    let mut ok = reply(&tpl, 0x18, &server_hello());
    ok[22..24].copy_from_slice(&50060u16.to_be_bytes());
    packet::fix_checksums(&mut ok);
    e.observe(&ok, t0);
    assert_eq!(e.memory_of("www.youtube.com").map(|(t, m)| (t, m.ok)), Some(("sni-split", 1)));
}

#[test]
fn new_subdomain_starts_from_what_works_for_its_siblings() {
    assert_eq!(crate::flows::site_base("style.sndcdn.com"), Some("sndcdn.com"));
    assert_eq!(crate::flows::site_base("kws5.lovetrue.co.uk"), Some("lovetrue.co.uk"));
    assert_eq!(crate::flows::site_base("sndcdn.com"), Some("sndcdn.com"));
    assert_eq!(crate::flows::site_base("localhost"), None);
    let tpl = template(true);
    let mut e = engine("sndcdn.com\nsoundcloud.com\nco.uk", "").with_mode(Mode::parse("adaptive").unwrap());
    let memory = "al.sndcdn.com\tsni-max\t18\t32\na-v2.sndcdn.com\tsni-split\t2\t0\napi-v2.soundcloud.com\tnone\t125\t27\nkws5.lovetrue.co.uk\tsni-max\t3\t0\n";
    assert_eq!(e.load_memory(memory), 4);
    let t0 = Instant::now();
    let fresh = |e: &mut Engine<u8>, host: &str, port: u16| dpi_first(&sent(e.handle(&with_port(&seg(&tpl, 1000, 1, &hello(host, 0)), port), 0, t0)));
    assert_eq!(fresh(&mut e, "style.sndcdn.com", 50070).as_deref(), Some("max.ru"));
    assert_eq!(fresh(&mut e, "m.soundcloud.com", 50071).as_deref(), Some("www.google.com"));
    assert_eq!(fresh(&mut e, "kws5.sadnews.co.uk", 50072).as_deref(), Some("www.google.com"));
}

#[test]
fn new_site_on_a_known_node_starts_from_what_works_there() {
    use crate::flows::node_key;
    assert_eq!(node_key(&"87.253.59.34".parse().unwrap()), "node:87.253.59");
    assert_eq!(node_key(&"2a00:1450:4010:c0e::5b".parse().unwrap()), "node:2a00:1450:4010");
    let tpl = template(true);
    let node = node_key(&packet::parse(&tpl).unwrap().dst);
    let fresh = |e: &mut Engine<u8>, host: &str, port: u16, at: Instant| dpi_first(&sent(e.handle(&with_port(&seg(&tpl, 1000, 1, &hello(host, 0)), port), 0, at)));
    let answer = |e: &mut Engine<u8>, port: u16, at: Instant| {
        let mut ok = reply(&tpl, 0x18, &server_hello());
        ok[22..24].copy_from_slice(&port.to_be_bytes());
        packet::fix_checksums(&mut ok);
        e.observe(&ok, at);
    };
    let lists = "example.com\nexample.org\nexample.net";
    let mut e = engine(lists, "").with_mode(Mode::parse("adaptive").unwrap());
    assert_eq!(e.load_memory("a.example.com\tsni-max\t0\t0\n"), 1);
    let t0 = Instant::now();
    assert_eq!(fresh(&mut e, "a.example.com", 50100, t0).as_deref(), Some("max.ru"));
    answer(&mut e, 50100, t0);
    assert_eq!(fresh(&mut e, "b.example.org", 50101, t0).as_deref(), Some("www.google.com"));
    e.expire(t0 + Duration::from_secs(5));
    assert_eq!(fresh(&mut e, "a.example.com", 50102, t0).as_deref(), Some("max.ru"));
    answer(&mut e, 50102, t0);
    assert!(e.memory_text().contains(&format!("{node}\tsni-pool\t2\t0\n")), "{}", e.memory_text());
    let t1 = t0 + Duration::from_secs(10);
    assert_eq!(fresh(&mut e, "c.example.net", 50103, t1).as_deref(), Some("max.ru"));
    answer(&mut e, 50103, t1);
    assert_eq!(e.memory_of("c.example.net").map(|(t, m)| (t, m.ok)), Some(("sni-pool", 1)));
    assert_eq!(fresh(&mut e, "b.example.org", 50104, t1).as_deref(), Some("www.google.com"));

    let mut e = engine(lists, "").with_mode(Mode::parse("adaptive").unwrap());
    assert_eq!(e.load_memory(&format!("{node}\tsni-max\t5\t0\n")), 0);
    assert_eq!(fresh(&mut e, "b.example.org", 50110, t0).as_deref(), Some("max.ru"));
    e.expire(t0 + Duration::from_secs(5));
    assert_eq!(fresh(&mut e, "b.example.org", 50111, t0 + Duration::from_secs(5)).as_deref(), Some("fonts.google.com"));
    e.expire(t0 + Duration::from_secs(10));
    assert_eq!(fresh(&mut e, "b.example.org", 50112, t0 + Duration::from_secs(10)).as_deref(), Some("www.google.com"));
    assert_eq!(fresh(&mut e, "c.example.net", 50113, t0 + Duration::from_secs(10)).as_deref(), Some("www.google.com"));
    assert!(!e.memory_text().contains(&node), "{}", e.memory_text());
}

#[test]
fn next_technique_is_the_one_that_rescued_other_sites() {
    let tpl = template(true);
    let lists = "example.com\nexample.org\nexample.net";
    let go = |e: &mut Engine<u8>, host: &str, port: u16, flags: u8| {
        let _ = e.handle(&with_port(&seg(&tpl, 1000, 1, &hello(host, 0)), port), 0, Instant::now());
        let body = if flags == 0x18 { server_hello() } else { Vec::new() };
        let mut r = reply(&tpl, flags, &body);
        r[22..24].copy_from_slice(&port.to_be_bytes());
        packet::fix_checksums(&mut r);
        e.observe(&r, Instant::now());
    };
    let mut e = engine(lists, "").with_mode(Mode::parse("adaptive").unwrap());
    for port in 50200..50204u16 {
        go(&mut e, "a.example.com", port, 0x04);
    }
    assert_eq!(e.memory_of("a.example.com").map(|(t, _)| t), Some("sni-pool"));
    go(&mut e, "a.example.com", 50204, 0x18);
    let saved = e.memory_text();
    assert!(saved.contains("stat:sni-pool\tsni-pool\t1\t0\n"), "{saved}");
    assert!(!saved.contains("stat:sni-split"), "{saved}");
    for port in 50210..50212u16 {
        go(&mut e, "b.example.org", port, 0x04);
    }
    assert_eq!(e.memory_of("b.example.org").map(|(t, _)| t), Some("sni-pool"), "мимо sni-split, который уже подвёл");

    let mut fresh = engine(lists, "").with_mode(Mode::parse("adaptive").unwrap());
    assert_eq!(fresh.load_memory("stat:random\trandom\t5\t1\nstat:sni-max\tsni-max\t1\t0\n"), 0);
    for port in 50220..50222u16 {
        go(&mut fresh, "c.example.net", port, 0x04);
    }
    assert_eq!(fresh.memory_of("c.example.net").map(|(t, _)| t), Some("random"));
    for port in 50222..50224u16 {
        go(&mut fresh, "c.example.net", port, 0x04);
    }
    assert_eq!(fresh.memory_of("c.example.net").map(|(t, _)| t), Some("sni-pool"));
    for port in 50224..50227u16 {
        go(&mut fresh, "c.example.net", port, 0x04);
    }
    assert_eq!(fresh.memory_of("c.example.net").map(|(t, _)| t), Some("sni-split"), "без статистики — по порядку круга");
}

#[test]
fn repeated_skips_do_not_flood_recent_decisions() {
    let tpl = template(true);
    let mut e = with_apps("example.com", "", "", "steam.exe");
    e.track = true;
    for port in 50300..50320u16 {
        let _ = e.handle(&with_port(&seg(&tpl, 1000, 1, &hello("oss.eomgames.net", 0)), port), 0, Instant::now());
    }
    let _ = e.handle(&with_port(&seg(&tpl, 1000, 1, &hello("other.test", 0)), 50320), 0, Instant::now());
    assert_eq!(e.recent.iter().filter(|d| d.host.as_deref() == Some("oss.eomgames.net")).count(), 1);
    assert_eq!(e.recent.len(), 2);
    assert_eq!(e.stats.skipped, 21);
    let mut own = with_apps("example.com", "", "", "holyzapret launcher.exe");
    own.track = true;
    let _ = own.handle(&with_port(&seg(&tpl, 1000, 1, &hello("kws1.lovetrue.co.uk", 0)), 50330), 0, Instant::now());
    assert!(own.recent.is_empty());
    let _ = own.handle(&with_port(&seg(&tpl, 1000, 1, &hello("www.example.com", 0)), 50331), 0, Instant::now());
    assert_eq!(own.recent.len(), 1);
}

#[test]
fn plain_split_sends_only_the_real_hello_in_two_parts() {
    let tpl = template(true);
    let h = hello("www.youtube.com", 0);
    let mut e = engine("youtube.com", "").with_mode(Mode::parse("split").unwrap());
    let out = sent(e.handle(&seg(&tpl, 1000, 1, &h), 0, Instant::now()));
    let parts: Vec<(u32, Vec<u8>)> = out.iter().map(|p| packet::parse(p).unwrap()).map(|t| (t.seq, t.payload().to_vec())).collect();
    let (at, len) = tls::sni_range(&h).unwrap();
    assert_eq!(parts.len(), 2);
    assert_eq!((parts[0].0, parts[0].1.len()), (1000, at + len / 2));
    assert_eq!(parts[1].0, 1000 + parts[0].1.len() as u32);
    assert_eq!([parts[0].1.clone(), parts[1].1.clone()].concat(), h);
    assert_eq!(server(&out, 1000, None), h);
}

#[test]
fn small_window_is_held_until_the_client_speaks_again() {
    use crate::desync::{WSS_BYTES, wss_window};
    assert_eq!((wss_window(Some(8)), wss_window(Some(0)), wss_window(Some(14)), wss_window(None)), (1, 256, 1, WSS_BYTES));
    let tpl = template(true);
    let h = hello("www.youtube.com", 0);
    let mut e = engine("youtube.com", "").with_mode(Mode::parse("wssize").unwrap());
    let t0 = Instant::now();
    let out = sent(e.handle(&seg(&tpl, 1000, 1, &h), 0, t0));
    assert!(out.len() > 2);
    assert!(out.iter().all(|p| packet::parse(p).unwrap().win == WSS_BYTES && packet::checksums_ok(p)));
    assert_eq!(server(&out, 1000, Some(0x1000)), h);
    let next = 1000 + h.len() as u32;
    let ack = seg(&tpl, next, 9, b"");
    for _ in 0..3 {
        let o = sent(e.handle(&ack, 0, t0));
        assert_eq!((o.len(), packet::parse(&o[0]).unwrap().win), (1, WSS_BYTES));
    }
    assert_eq!(e.handle(&seg(&tpl, next, 10, b"finished"), 0, t0), Action::Pass);
    assert_eq!(e.handle(&seg(&tpl, next + 8, 11, b""), 0, t0), Action::Pass);
    let mut plain = engine("youtube.com", "").with_mode(Mode::parse("general").unwrap());
    let out = sent(plain.handle(&seg(&tpl, 1000, 1, &h), 0, t0));
    assert!(out.iter().all(|p| packet::parse(p).unwrap().win == 512));
    assert_eq!(plain.handle(&ack, 0, t0), Action::Pass);
}

mod video_window {
    use super::*;
    use crate::desync::{YT_WS, YT_WS2};
    use crate::flows::{QuicCfg, QuicMode};
    use crate::ws::{ANSWER_BYTES, Shared};
    use std::net::{IpAddr, Ipv4Addr};
    use std::sync::Arc;

    const HOST: &str = "rr1---sn-4g5lznl7.googlevideo.com";
    const SERVER: Ipv4Addr = Ipv4Addr::new(142, 250, 74, 110);

    fn tcp(port: u16, seq: u32, ack: u32, flags: u8, win: u16, opts: &[u8], data: &[u8]) -> Vec<u8> {
        let tcp_len = 20 + opts.len();
        let mut p = vec![0u8; 20 + tcp_len + data.len()];
        p[0] = 0x45;
        let total = p.len() as u16;
        p[2..4].copy_from_slice(&total.to_be_bytes());
        p[4..6].copy_from_slice(&7u16.to_be_bytes());
        p[8] = 128;
        p[9] = 6;
        p[12..16].copy_from_slice(&[192, 168, 1, 10]);
        p[16..20].copy_from_slice(&SERVER.octets());
        p[20..22].copy_from_slice(&port.to_be_bytes());
        p[22..24].copy_from_slice(&443u16.to_be_bytes());
        p[24..28].copy_from_slice(&seq.to_be_bytes());
        p[28..32].copy_from_slice(&ack.to_be_bytes());
        p[32] = ((tcp_len / 4) as u8) << 4;
        p[33] = flags;
        p[34..36].copy_from_slice(&win.to_be_bytes());
        p[40..20 + tcp_len].copy_from_slice(opts);
        p[20 + tcp_len..].copy_from_slice(data);
        packet::fix_checksums(&mut p);
        p
    }

    fn syn(port: u16, scale: u8) -> Vec<u8> {
        tcp(port, 999, 0, 0x02, 64240, &[2, 4, 5, 180, 1, 3, 3, scale, 1, 1, 4, 2], b"")
    }

    fn syn_ack(port: u16, scaling: bool) -> Vec<u8> {
        let opts: &[u8] = if scaling { &[2, 4, 5, 180, 1, 3, 3, 8] } else { &[2, 4, 5, 180] };
        let mut p = tcp(port, 4999, 1000, 0x12, 65535, opts, b"");
        let (a, b) = (p[12..16].to_vec(), p[16..20].to_vec());
        p[12..16].copy_from_slice(&b);
        p[16..20].copy_from_slice(&a);
        p[20..22].copy_from_slice(&443u16.to_be_bytes());
        p[22..24].copy_from_slice(&port.to_be_bytes());
        packet::fix_checksums(&mut p);
        p
    }

    fn eng(kind: &str) -> (Engine<u8>, Arc<Shared>) {
        let ws = Shared::new(kind).unwrap();
        let mut e = engine("googlevideo.com\nyoutube.com", "").with_mode(Mode::parse("adaptive").unwrap()).with_ws(ws.clone());
        e.track = true;
        (e, ws)
    }

    fn arm(ws: &Shared) {
        ws.learn(&IpAddr::V4(SERVER), Instant::now());
        assert!(!ws.armed(&IpAddr::V4(SERVER)), "без перехвата подтверждений масштаб не меняем");
        ws.arm(&[SERVER]);
    }

    fn win(p: &[u8]) -> u16 {
        assert!(packet::checksums_ok(p));
        packet::parse(p).unwrap().win
    }

    fn ack_win(ws: &Shared, p: &[u8], now: Instant) -> Option<u16> {
        let t = packet::parse(p).unwrap();
        ws.note(&t, now).map(|r| r.window(t.win))
    }

    #[test]
    fn window_is_tiny_until_the_server_speaks_and_is_restored_after() {
        let now = Instant::now();
        for (kind, name, fakes) in [("ws", YT_WS.name, 5), ("ws2", YT_WS2.name, 0)] {
            let (mut e, ws) = eng(kind);
            let h = hello(HOST, 1200);
            let next = 1000 + h.len() as u32;
            assert_eq!(e.handle(&syn(51000, 8), 0, now), Action::Pass, "адрес ещё неизвестен");
            arm(&ws);
            let s = sent(e.handle(&syn(51001, 8), 0, now));
            let t = packet::parse(&s[0]).unwrap();
            assert_eq!((s.len(), win(&s[0]), packet::wscale(&t), t.seq), (1, 1, Some(1), 999));
            e.observe(&syn_ack(51001, true), now);
            assert_eq!(ack_win(&ws, &tcp(51001, 1000, 5000, 0x10, 1026, &[], b""), now), Some(1));
            let part = |from: usize, to: usize| tcp(51001, 1000 + from as u32, 5000, 0x18, 1026, &[], &h[from..to]);
            assert_eq!(e.handle(&part(0, 1400), 0, now), Action::Hold);
            let out = sent(e.handle(&part(1400, h.len()), 0, now));
            assert!(out.iter().all(|p| win(p) == 1));
            assert_eq!(server(&out[fakes..], 1000, None), h);
            assert_eq!(e.recent.back().and_then(|d| d.technique), Some(name));
            assert_eq!(e.handle(&part(0, 1400), 0, now), Action::Hold);
            let again = sent(e.handle(&part(1400, h.len()), 0, now));
            assert!(again.iter().all(|p| win(p) == 1), "повтор до ответа тоже с маленьким окном");
            assert_eq!(server(&again[fakes..], 1000, None), h);
            assert_eq!(ack_win(&ws, &tcp(51001, next, 5002, 0x10, 1026, &[], b""), now), Some(65535));
            assert_eq!(ack_win(&ws, &tcp(51001, next, 5002, 0x10, 100, &[], b""), now), Some(12800));
            assert_eq!(win(&sent(e.handle(&tcp(51001, next, 5200, 0x18, 100, &[], b"request"), 0, now))[0]), 12800);
            let _ = e.expire(now);
            assert_eq!((e.stats.answered, e.pending()), (0, 1), "двух байт мало, чтобы считать это ответом");
            let _ = ack_win(&ws, &tcp(51001, next, 5000 + ANSWER_BYTES, 0x10, 100, &[], b""), now);
            let _ = e.expire(now + SILENT);
            assert_eq!((e.stats.answered, e.stats.silent, e.pending()), (1, 0, 0));
            assert_eq!(e.memory_of(HOST), None, "самоподстройка на этом не учится");
            assert_eq!(win(&sent(e.handle(&tcp(51001, next + 7, 6000, 0x11, 100, &[], b""), 0, now))[0]), 12800);
            assert_eq!(e.handle(&tcp(51001, next + 8, 6000, 0x14, 0, &[], b""), 0, now), Action::Pass);
            assert_eq!(ack_win(&ws, &tcp(51001, next, 6000, 0x10, 100, &[], b""), now), None);
        }
    }

    #[test]
    fn first_connection_to_a_new_server_is_reopened_with_the_small_window() {
        let now = Instant::now();
        let (mut e, ws) = eng("ws");
        let h = hello(HOST, 1200);
        let part = |port: u16, from: usize, to: usize| tcp(port, 1000 + from as u32, 5000, 0x18, 1026, &[], &h[from..to]);
        assert_eq!(e.handle(&syn(52000, 8), 0, now), Action::Pass);
        assert_eq!(e.handle(&part(52000, 0, 1400), 0, now), Action::Hold);
        assert_eq!(e.handle(&part(52000, 1400, h.len()), 0, now), Action::Hold, "ждём перехвата подтверждений");
        assert_eq!(e.handle(&part(52000, 0, 1400), 0, now), Action::Drop, "повтор не должен уйти открытым");
        assert!(e.expire(now).is_empty() && e.take_rejects().is_empty());
        assert_eq!((e.stats.handled, e.recent.len()), (0, 0));
        ws.arm(&[SERVER]);
        let out = e.expire(now + Duration::from_millis(100));
        let rejects = e.take_rejects();
        assert_eq!((out.len(), rejects.len()), (1, 1));
        let (to_app, to_server) = (packet::parse(&rejects[0].0).unwrap(), packet::parse(&out[0].0).unwrap());
        assert_eq!((to_app.src, to_app.dport, to_app.seq, to_app.flags), (IpAddr::V4(SERVER), 52000, 5000, 0x14));
        assert_eq!((to_server.dst, to_server.sport, to_server.seq, to_server.flags), (IpAddr::V4(SERVER), 52000, 1000, 0x14));
        assert!(to_server.payload().is_empty() && packet::checksums_ok(&out[0].0) && packet::checksums_ok(&rejects[0].0));
        assert_eq!(e.pending(), 0);
        assert_eq!(win(&sent(e.handle(&syn(52001, 8), 0, now + Duration::from_millis(130)))[0]), 1);
        assert_eq!(e.handle(&part(52001, 0, 1400), 0, now), Action::Hold);
        let again = sent(e.handle(&part(52001, 1400, h.len()), 0, now));
        assert_eq!(server(&again[5..], 1000, None), h);
        assert!(e.expire(now).is_empty() && e.take_rejects().is_empty(), "новое соединение уже не сбрасываем");
        assert!(e.notes.iter().any(|n| n.contains("через 30 мс")), "{:?}", e.notes);
        assert!(ws.take_lines()[0].contains("маленьким окном 1 (повторов SYN 0), соединений без него 0, по IPv6 0, сброшено для повтора 1"));
    }

    #[test]
    fn failed_connections_and_untreated_requests_are_visible_in_any_mode() {
        use crate::vtries::{REPLY_WAIT, Tries};
        use std::collections::HashMap;
        let now = Instant::now();
        let h = hello(HOST, 1200);
        for small in [false, true] {
            let (mut e, ws) = if small { let (e, ws) = eng("ws"); (e, Some(ws)) } else { (engine("googlevideo.com", ""), None) };
            let tries = Arc::new(Tries::default());
            let found = Arc::new(crate::vtest::Servers::default());
            found.add(IpAddr::V4(SERVER));
            e.tries = Some(tries.clone());
            e.servers = Some(found.clone());
            if let Some(ws) = &ws {
                arm(ws);
            }
            for _ in 0..3 {
                let _ = e.handle(&syn(53000, 8), 0, now);
            }
            for port in [53001, 53002] {
                let _ = e.handle(&syn(port, 8), 0, now);
                tries.inbound(&syn_ack(port, true));
            }
            assert_eq!(e.handle(&tcp(53001, 1000, 5000, 0x18, 1026, &[], &h[..1400]), 0, now), Action::Hold);
            sent(e.handle(&tcp(53001, 2400, 5000, 0x18, 1026, &[], &h[1400..]), 0, now));
            assert_eq!(e.handle(&tcp(53002, 1000, 5000, 0x18, 1026, &[], &h[..1400]), 0, now), Action::Hold);
            assert_eq!(e.expire(now + REASM_WAIT).len(), 1, "вторая часть не пришла, запрос ушёл как есть");
            let n = tries.view(&found.list(), &HashMap::new(), now + REPLY_WAIT).list[0].clone();
            assert_eq!((n.tries, n.repeats, n.answered, n.silent, n.bare, n.plain), (3, 2, 2, 1, 1, 0), "маленькое окно: {small}");
            if let Some(ws) = &ws {
                assert!(ws.take_lines()[0].contains("маленьким окном 3 (повторов SYN 2)"));
            }
        }
        let mut e = engine("googlevideo.com", "").with_mode(Mode::parse("adaptive").unwrap());
        e.load_memory(&format!("{HOST}\tnone\t3\t0\n"));
        let tries = Arc::new(Tries::default());
        e.tries = Some(tries.clone());
        let _ = e.handle(&syn(53010, 8), 0, now);
        let _ = e.handle(&tcp(53010, 1000, 5000, 0x18, 1026, &[], &hello(HOST, 0)), 0, now);
        let n = tries.view(&[IpAddr::V4(SERVER)], &HashMap::new(), now + REPLY_WAIT).list[0].clone();
        assert_eq!((n.plain, n.bare), (1, 0), "приём «без обхода» — не потерянный запрос");
    }

    #[test]
    fn resets_are_limited_and_never_leave_the_request_hanging() {
        use crate::ws::{AGAIN, HOLD, MAX_RESETS};
        let now = Instant::now();
        let (mut e, ws) = eng("ws2");
        let h = hello(HOST, 0);
        let first = |port: u16| tcp(port, 1000, 5000, 0x18, 1026, &[], &h);
        e.handle(&syn(52100, 8), 0, now);
        assert_eq!(e.handle(&first(52100), 0, now), Action::Hold);
        assert!(e.expire(now + HOLD / 2).is_empty());
        let out: Vec<Vec<u8>> = e.expire(now + HOLD).into_iter().map(|(p, _)| p).collect();
        assert_eq!(server(&out, 1000, None), h, "перехват не включился — запрос уходит как обычно");
        assert!(e.take_rejects().is_empty());
        assert_eq!((e.stats.handled, e.pending()), (1, 1));
        e.handle(&syn(52101, 8), 0, now);
        assert!(!sent(e.handle(&first(52101), 0, now)).is_empty(), "второй раз не ждём");

        let (mut e, ws2) = eng("ws2");
        let ports: Vec<u16> = (0..MAX_RESETS as u16 + 2).map(|i| 52200 + i).collect();
        for p in &ports {
            e.handle(&syn(*p, 8), 0, now);
        }
        ws2.learn(&IpAddr::V4(SERVER), now);
        ws2.arm(&[SERVER]);
        for p in &ports {
            assert_eq!(e.handle(&first(*p), 0, now), Action::Hold);
        }
        let out = e.expire(now + Duration::from_millis(100));
        assert_eq!(e.take_rejects().len(), MAX_RESETS as usize);
        assert!(out.len() > MAX_RESETS as usize, "остальные запросы уходят сразу");
        let _ = e.expire(now + Duration::from_millis(100) + AGAIN);
        assert!(e.notes.iter().any(|n| n.contains("не подключилась")), "{:?}", e.notes);
        drop(ws);
    }

    #[test]
    fn connections_without_a_seen_start_are_not_reset_and_stop_frees_the_request() {
        let now = Instant::now();
        let h = hello(HOST, 0);
        let first = |port: u16| tcp(port, 1000, 5000, 0x18, 1026, &[], &h);
        let (mut e, _ws) = eng("ws");
        assert!(!sent(e.handle(&first(52300), 0, now)).is_empty(), "соединение началось до перехвата");
        e.handle(&syn(52301, 1), 0, now);
        assert!(!sent(e.handle(&first(52301), 0, now)).is_empty(), "маленькое окно тут всё равно не включить");
        e.handle(&syn(52302, 8), 0, now);
        assert_eq!(e.handle(&first(52302), 0, now), Action::Hold);
        assert_eq!(e.drain().len(), 1);
        e.handle(&syn(52303, 8), 0, now);
        assert_eq!(e.handle(&first(52303), 0, now), Action::Hold);
        assert_eq!(e.handle(&tcp(52303, 1600, 5000, 0x14, 0, &[], b""), 0, now), Action::Pass);
        assert!(e.drain().is_empty(), "программа сама закрыла соединение");
    }

    #[test]
    fn traffic_is_counted_apart_with_and_without_the_small_window() {
        let now = Instant::now();
        let (mut e, ws) = eng("ws");
        let h = hello(HOST, 0);
        sent(e.handle(&tcp(52400, 1000, 5000, 0x18, 1026, &[], &h), 0, now));
        arm(&ws);
        sent(e.handle(&syn(52401, 8), 0, now));
        sent(e.handle(&tcp(52401, 1000, 5000, 0x18, 1026, &[], &h), 0, now));
        for (port, total) in [(52400u16, 2_000_000u32), (52401, 7_500_000)] {
            for ack in [5000, 5000 + total / 2, 5000 + total] {
                let _ = ack_win(&ws, &tcp(port, 1000 + h.len() as u32, ack, 0x10, 1026, &[], b""), now);
            }
        }
        let lines = ws.take_lines();
        assert!(lines[1].contains("с маленьким окном 7,5 МБ (подтверждений 3), без него 2,0 МБ (подтверждений 3)"), "{lines:?}");
        assert!(ws.take_lines().is_empty());
    }

    #[test]
    fn silent_video_server_is_a_failure_but_not_a_lesson() {
        let now = Instant::now();
        let (mut e, ws) = eng("ws");
        arm(&ws);
        sent(e.handle(&syn(51010, 8), 0, now));
        sent(e.handle(&tcp(51010, 1000, 5000, 0x18, 1026, &[], &hello(HOST, 0)), 0, now));
        let _ = e.expire(now + SILENT);
        assert_eq!((e.stats.silent, e.stats.answered), (1, 0));
        assert!(e.memory_text().is_empty(), "{}", e.memory_text());
    }

    #[test]
    fn small_window_respects_exclusions_warp_and_odd_connections() {
        use crate::procs::{Apps, Owner, Source};
        let now = Instant::now();
        let (mut e, ws) = eng("ws");
        arm(&ws);
        assert_eq!(e.handle(&syn(51020, 1), 0, now), Action::Pass, "масштаб и так маленький");
        assert_eq!(e.handle(&tcp(51021, 999, 0, 0x02, 64240, &[2, 4, 5, 180], b""), 0, now), Action::Pass);
        sent(e.handle(&syn(51022, 8), 0, now));
        e.observe(&syn_ack(51022, false), now);
        sent(e.handle(&tcp(51022, 1000, 5000, 0x18, 1026, &[], &hello(HOST, 0)), 0, now));
        assert_eq!(ack_win(&ws, &tcp(51022, 1600, 5002, 0x10, 1026, &[], b""), now), Some(1026), "сервер без масштаба: окно не умножаем");
        e.set_network(crate::tunnel::Network { own: Default::default(), tunnel: ["192.168.1.10".parse().unwrap()].into() });
        assert_eq!(e.handle(&syn(51023, 8), 0, now), Action::Pass, "через WARP не нужно");
        let (e2, ws2) = eng("ws");
        arm(&ws2);
        let mut e2 = e2.with_apps(Box::new(|_, _| Some(Owner { pid: 5, name: Some("player.exe".into()), source: Source::Table })));
        e2.lists_mut().apps = Apps::parse(&[], &["player.exe".to_string()]);
        assert_eq!(e2.handle(&syn(51024, 8), 0, now), Action::Pass, "программа из «Не трогать»");
        let mut off = engine("googlevideo.com", "142.250.74.0/24").with_ws(ws2);
        assert_eq!(off.handle(&syn(51025, 8), 0, now), Action::Pass, "адрес в исключениях");
        let out = sent(engine("googlevideo.com", "").handle(&tcp(51026, 1000, 5000, 0x18, 1026, &[], &hello(HOST, 0)), 0, now));
        assert!(out.iter().all(|p| win(p) == 1026), "без настройки ничего не меняется");
    }

    #[test]
    fn other_sites_keep_their_own_technique() {
        let now = Instant::now();
        let (mut e, ws) = eng("ws");
        arm(&ws);
        sent(e.handle(&tcp(51030, 1000, 5000, 0x18, 1026, &[], &hello("www.youtube.com", 0)), 0, now));
        assert_eq!(e.recent.back().and_then(|d| d.technique), Some("general"));
        sent(e.handle(&tcp(51031, 1000, 5000, 0x18, 1026, &[], &hello("redirector.googlevideo.com", 0)), 0, now));
        assert_eq!(e.recent.back().and_then(|d| d.technique), Some("general"));
        sent(e.handle(&syn(51032, 8), 0, now));
        sent(e.handle(&tcp(51032, 1000, 5000, 0x18, 1026, &[], &hello("www.youtube.com", 0)), 0, now));
        assert!(ws.take_lines()[0].contains("к другим сайтам на тех же адресах 1"));
    }

    #[test]
    fn blocked_quic_teaches_the_address_before_tcp() {
        use crate::quic;
        let now = Instant::now();
        let (e, ws) = eng("ws");
        let mut e = e.with_quic(QuicCfg::new(QuicMode::Adaptive, quic::tests::google()).unwrap());
        let quic_to = |host: &str| {
            let (_, h) = quic::hello_of(&quic::tests::google()).unwrap();
            let h = quic::with_sni(&h, host).unwrap();
            let mut frames = Vec::new();
            quic::crypto_frame(&mut frames, 0, &h);
            let mut p = packet::tests::sample_udp(&quic::seal_initial(&[1, 2, 3, 4, 5, 6, 7, 8], &[], &[], 0, &frames, quic::MIN_DATAGRAM));
            p[16..20].copy_from_slice(&SERVER.octets());
            p[21] = host.len() as u8;
            packet::fix_checksums(&mut p);
            p
        };
        assert_eq!(e.handle(&quic_to(HOST), 0, now), Action::Drop);
        ws.arm(&[SERVER]);
        assert!(ws.armed(&IpAddr::V4(SERVER)));
        sent(e.handle(&syn(51040, 8), 0, now));
        assert_eq!(sent(e.handle(&quic_to("www.youtube.com"), 0, now)).len(), 12, "QUIC остальных сайтов работает");

        let found = Arc::new(crate::vtest::Servers::default());
        for cut in [false, true] {
            let mut e = engine("googlevideo.com\nyoutube.com", "").with_quic(QuicCfg::new(QuicMode::Fake, quic::tests::google()).unwrap());
            e.servers = Some(found.clone());
            e.no_video_quic = cut;
            assert_eq!(sent(e.handle(&quic_to("www.youtube.com"), 0, now)).len(), 12);
            let act = e.handle(&quic_to(HOST), 0, now);
            assert_eq!(act == Action::Drop, cut, "в проверке QUIC отключается только у видеосерверов");
            assert_eq!(found.list(), vec![IpAddr::V4(SERVER)]);
        }
        found.clear();
        e.servers = Some(found.clone());
        let _ = e.handle(&tcp(51041, 1000, 5000, 0x18, 1026, &[], &hello("www.youtube.com", 0)), 0, now);
        assert!(found.list().is_empty());
        let _ = e.handle(&tcp(51042, 1000, 5000, 0x18, 1026, &[], &hello(HOST, 0)), 0, now);
        assert_eq!(found.list(), vec![IpAddr::V4(SERVER)]);
    }
}

#[test]
fn download_check_confirms_or_clears_a_freeze() {
    use crate::flows::{Fetch, fetch_verdict};
    assert_eq!(fetch_verdict(64 * 1024, true), Fetch::Passed(64 * 1024));
    assert_eq!(fetch_verdict(40 * 1024, false), Fetch::Passed(40 * 1024));
    assert_eq!(fetch_verdict(17 * 1024, false), Fetch::Stalled(17 * 1024));
    assert_eq!(fetch_verdict(17 * 1024, true), Fetch::Short(17 * 1024));
    assert_eq!(fetch_verdict(900, false), Fetch::Failed);
    let tpl = template(true);
    let mut e = engine("rbxcdn.com", "").with_mode(Mode::parse("adaptive").unwrap());
    e.track = true;
    let t0 = Instant::now();
    let next = answered_flow(&mut e, &tpl, 50400, "tr.rbxcdn.com", t0);
    let req = b"GET /image";
    e.handle(&client_data(&tpl, 50400, next, 17 * 1024, req), 0, t0);
    for ms in [3100u64, 4000, 5300] {
        e.handle(&client_data(&tpl, 50400, next, 17 * 1024, req), 0, t0 + Duration::from_millis(ms));
    }
    assert_eq!(e.stats.frozen, 1);
    assert!(e.is_frozen("tr.rbxcdn.com"));
    assert_eq!(e.freeze_targets(t0 + Duration::from_secs(6)), vec!["tr.rbxcdn.com".to_string()]);
    assert!(e.freeze_targets(t0 + Duration::from_secs(8)).is_empty(), "один сайт проверяется один раз");
    e.freeze_verdict("tr.rbxcdn.com", Fetch::Stalled(17 * 1024));
    assert!(e.is_frozen("tr.rbxcdn.com"));
    assert!(e.notes.iter().any(|n| n.contains("заморозка подтверждена")));
    e.freeze_verdict("tr.rbxcdn.com", Fetch::Passed(64 * 1024));
    assert!(!e.is_frozen("tr.rbxcdn.com"));
    assert!(e.notes.iter().any(|n| n.contains("не подтвердилась")));
}

#[test]
fn reset_is_told_apart_by_its_ttl() {
    use crate::flows::{RstFrom, reset_from};
    assert_eq!(reset_from(3, Some(12)), RstFrom::Filter);
    assert_eq!(reset_from(12, Some(12)), RstFrom::Server);
    assert_eq!(reset_from(11, Some(12)), RstFrom::Server);
    assert_eq!(reset_from(20, Some(12)), RstFrom::Far);
    assert_eq!(reset_from(3, None), RstFrom::Blind);
    let tpl = template(true);
    let mut e = engine("youtube.com", "").with_mode(Mode::parse("adaptive").unwrap());
    let t0 = Instant::now();
    let flow = |e: &mut Engine<u8>, port: u16, rst_ttl: u8| {
        e.handle(&with_port(&syn(&tpl), port), 0, t0);
        e.observe(&with_port_in(&syn_ack(&tpl, 52), port), t0);
        sent(e.handle(&with_port(&seg(&tpl, 1000, 1, &hello("www.youtube.com", 0)), port), 0, t0));
        let mut r = reply(&tpl, 0x04, b"");
        packet::set_ttl(&mut r, rst_ttl);
        e.observe(&with_port_in(&r, port), t0);
    };
    flow(&mut e, 50500, 125);
    flow(&mut e, 50501, 52);
    flow(&mut e, 50502, 52);
    let s = &e.stats;
    assert_eq!((s.rst_filter, s.rst_server, s.rst_far, s.rst_blind, s.reset), (1, 2, 0, 0, 3));
    let notes: Vec<&String> = e.notes.iter().filter(|n| n.starts_with("сброс:")).collect();
    assert_eq!(notes.len(), 1, "по одной строке на сайт");
    assert!(notes[0].contains("от фильтра на пути (узлов до сброса 3, до сервера 12)"), "{}", notes[0]);
    assert!(crate::run::stats_line(&e.stats, 0).contains("сбросы: от фильтра 1, от сервера 2, дальше сервера 0, не определить 0"));
}

#[test]
fn pause_holds_the_real_hello_until_the_ticker_lets_it_go() {
    use crate::desync::GENERAL;
    let tpl = template(true);
    let h = hello("www.youtube.com", 0);
    let mut e = engine("youtube.com", "").with_mode(Mode::parse("pause").unwrap());
    let t0 = Instant::now();
    let now_out = sent(e.handle(&seg(&tpl, 1000, 1, &h), 0, t0));
    assert_eq!(now_out.len(), GENERAL.repeats.0, "сразу уходят только фейки");
    assert_eq!(dpi_first(&now_out).as_deref(), Some("www.google.com"));
    assert!(e.expire(t0 + Duration::from_millis(100)).is_empty());
    let later: Vec<Vec<u8>> = e.expire(t0 + Duration::from_millis(300)).into_iter().map(|(p, _)| p).collect();
    assert_eq!(later.len(), 2);
    assert!(e.expire(t0 + Duration::from_millis(400)).is_empty());
    assert_eq!(server(&[now_out, later].concat(), 1000, Some(0x1000)), h);
    let mut stopped = engine("youtube.com", "").with_mode(Mode::parse("pause").unwrap());
    sent(stopped.handle(&seg(&tpl, 1000, 1, &h), 0, t0));
    assert_eq!(stopped.drain().len(), 2, "при остановке придержанные части уходят сразу");
}

#[test]
fn fake_name_is_learned_per_site_and_remembered() {
    let tpl = template(true);
    let go = |e: &mut Engine<u8>, host: &str, port: u16, flags: u8| {
        let out = sent(e.handle(&with_port(&seg(&tpl, 1000, 1, &hello(host, 0)), port), 0, Instant::now()));
        let body = if flags == 0x18 { server_hello() } else { Vec::new() };
        let mut r = reply(&tpl, flags, &body);
        r[22..24].copy_from_slice(&port.to_be_bytes());
        packet::fix_checksums(&mut r);
        e.observe(&r, Instant::now());
        dpi_first(&out).unwrap_or_default()
    };
    let lists = "example.com\nexample.org";
    let mut e = engine(lists, "").with_mode(Mode::parse("adaptive:sni-pool").unwrap());
    assert_eq!(go(&mut e, "a.example.com", 50600, 0x04), "max.ru");
    assert_eq!(go(&mut e, "a.example.com", 50601, 0x04), "fonts.google.com");
    assert_eq!(go(&mut e, "a.example.com", 50602, 0x18), "gosuslugi.ru");
    assert_eq!(e.memory_of("a.example.com").map(|(t, _)| t), Some("sni-pool"));
    assert_eq!(go(&mut e, "a.example.com", 50603, 0x18), "gosuslugi.ru");
    assert_eq!(go(&mut e, "b.example.org", 50604, 0x18), "gosuslugi.ru", "соседний сайт начинает с имени, которое уже выручало");
    let text = e.memory_text();
    assert!(text.contains("fakename:a.example.com\tgosuslugi.ru\t0\t0\n"), "{text}");
    assert!(text.contains("name:gosuslugi.ru\tsni-pool\t1\t0\n"), "{text}");
    let mut plain = engine(lists, "").with_mode(Mode::parse("adaptive:sni-pool").unwrap());
    assert_eq!(go(&mut plain, "f.example.com", 50605, 0x18), "max.ru");
    assert!(!plain.memory_text().contains("fakename:"), "первое имя без сбоев не запоминается");
    let mut again = engine(lists, "").with_mode(Mode::parse("adaptive").unwrap());
    assert_eq!(again.load_memory(&format!("{text}c.example.org\tsni-fonts\t2\t0\nd.example.org\tsni-max\t1\t0\n")), 4);
    assert_eq!(go(&mut again, "a.example.com", 50610, 0x18), "gosuslugi.ru");
    assert_eq!(again.memory_of("c.example.org").map(|(t, _)| t), Some("sni-pool"));
    assert_eq!(go(&mut again, "c.example.org", 50611, 0x18), "fonts.google.com", "старый sni-fonts переходит в пул со своим именем");
    assert_eq!(go(&mut again, "d.example.org", 50612, 0x18), "max.ru");
    let mut picked = engine(lists, "").with_mode(Mode::parse("adaptive:sni-max").unwrap());
    assert_eq!(picked.load_memory("e.example.org\tsni-max\t1\t0\n"), 1);
    assert_eq!(picked.memory_of("e.example.org").map(|(t, _)| t), Some("sni-max"), "если sni-max выбран подбором, он остаётся как есть");
}

const POOL_SITE: &str = "cdn.example.com";

fn pool_engine() -> Engine<u8> {
    let mut e = engine("example.com", "").with_mode(Mode::parse("adaptive:sni-pool").unwrap());
    e.track = true;
    e
}

fn stall_at(e: &mut Engine<u8>, tpl: &[u8], port: u16, next: u32, kb: u32, t: Instant) {
    let req = b"GET /big";
    let n = e.stats.frozen;
    for ms in [0u64, 1000, 2000, 3500, 4200] {
        e.handle(&client_data(tpl, port, next, kb * 1024, req), 0, t + Duration::from_millis(ms));
    }
    assert_eq!(e.stats.frozen, n + 1, "остановка на {kb} КБ не замечена");
}

fn load_all(e: &mut Engine<u8>, tpl: &[u8], port: u16, next: u32, kb: u32, t: Instant) {
    e.handle(&client_data(tpl, port, next, kb * 1024, b"GET /big"), 0, t);
}

#[test]
fn repeated_stall_changes_the_name_only_for_this_site_and_node() {
    let tpl = template(true);
    let dst = packet::parse(&tpl).unwrap().dst;
    let far: std::net::IpAddr = "203.0.113.9".parse().unwrap();
    let mut e = pool_engine();
    let t0 = Instant::now();
    let at = |s: u64| t0 + Duration::from_secs(s);
    let a = answered_flow(&mut e, &tpl, 51000, POOL_SITE, t0);
    let b = answered_flow(&mut e, &tpl, 51001, POOL_SITE, t0);
    stall_at(&mut e, &tpl, 51000, a, 17, at(1));
    stall_at(&mut e, &tpl, 51001, b, 17, at(2));
    assert_eq!(e.name_at(Some(POOL_SITE), &dst), ("max.ru", false), "сбой сети на соседних соединениях — одна остановка, а не две");

    let c = answered_flow(&mut e, &tpl, 51002, POOL_SITE, at(20));
    stall_at(&mut e, &tpl, 51002, c, 16, at(21));
    assert_eq!(e.name_at(Some(POOL_SITE), &dst), ("fonts.google.com", true));
    assert_eq!(e.name_at(Some(POOL_SITE), &far), ("max.ru", false), "у других адресов сайта имя прежнее");
    assert_eq!(e.name_at(Some("www.example.com"), &dst), ("max.ru", false), "у других сайтов имя прежнее");
    assert!(e.notes.iter().any(|n| n.contains("имя в фейке max.ru — остановка повторилась")), "{:?}", e.notes);
    assert_eq!(e.memory_of(POOL_SITE).map(|(t, m)| (t, m.streak)), Some(("sni-pool", 0)), "приём не меняется");
    assert!(!e.memory_text().contains('@'), "непроверенная замена не сохраняется");

    let d = answered_flow(&mut e, &tpl, 51003, POOL_SITE, at(40));
    assert!(e.memory_text().contains("fakename:cdn.example.com@"));
    let row = |e: &Engine<u8>| e.memory_text().lines().find(|l| l.contains('@')).unwrap_or_default().to_string();
    assert!(row(&e).ends_with("\tfonts.google.com\t0\t0"), "ответ сервера делает имя предварительным: {}", row(&e));
    load_all(&mut e, &tpl, 51003, d, 63, at(41));
    assert!(row(&e).ends_with("\t0\t0"), "63 КБ ещё мало");
    load_all(&mut e, &tpl, 51003, d, 64, at(42));
    assert!(row(&e).ends_with("\tfonts.google.com\t1\t0"), "загрузка подтверждает имя: {}", row(&e));

    let mut again = pool_engine();
    again.load_memory(&e.memory_text());
    assert_eq!(again.name_at(Some(POOL_SITE), &dst), ("fonts.google.com", true));
    assert_eq!(again.name_at(Some(POOL_SITE), &far), ("max.ru", false));
    assert_eq!(row(&again), row(&e), "отметка о загрузке переживает перезапуск");
    for (i, s) in [100u64, 120, 140].into_iter().enumerate() {
        assert_eq!(again.name_at(Some(POOL_SITE), &dst).0, "fonts.google.com", "подтверждённое имя меняется после трёх остановок, сейчас {i}");
        let n = answered_flow(&mut again, &tpl, 51010 + i as u16, POOL_SITE, at(s));
        stall_at(&mut again, &tpl, 51010 + i as u16, n, 20, at(s + 1));
    }
    assert_ne!(again.name_at(Some(POOL_SITE), &dst).0, "fonts.google.com");
}

#[test]
fn single_or_different_stalls_do_not_drop_a_working_name() {
    let tpl = template(true);
    let dst = packet::parse(&tpl).unwrap().dst;
    let t0 = Instant::now();
    let at = |s: u64| t0 + Duration::from_secs(s);
    let mut e = pool_engine();
    for (i, (s, kb)) in [(0u64, 13u32), (20, 30), (40, 18), (60, 31)].into_iter().enumerate() {
        let port = 51100 + i as u16;
        let n = answered_flow(&mut e, &tpl, port, POOL_SITE, at(s));
        stall_at(&mut e, &tpl, port, n, kb, at(s + 1));
        assert_eq!(e.name_at(Some(POOL_SITE), &dst), ("max.ru", false), "остановки на разном объёме: {kb} КБ");
    }

    let mut e = pool_engine();
    for (i, s) in [0u64, 40, 80].into_iter().enumerate() {
        let port = 51120 + 2 * i as u16;
        let n = answered_flow(&mut e, &tpl, port, POOL_SITE, at(s));
        stall_at(&mut e, &tpl, port, n, 17, at(s + 1));
        let n = answered_flow(&mut e, &tpl, port + 1, POOL_SITE, at(s + 20));
        load_all(&mut e, &tpl, port + 1, n, 100, at(s + 21));
    }
    assert_eq!(e.name_at(Some(POOL_SITE), &dst), ("max.ru", false), "между остановками загрузка проходила");

    let mut e = pool_engine();
    for (i, s) in [0u64, 3600].into_iter().enumerate() {
        let n = answered_flow(&mut e, &tpl, 51140 + i as u16, POOL_SITE, at(s));
        stall_at(&mut e, &tpl, 51140 + i as u16, n, 17, at(s + 1));
    }
    assert_eq!(e.name_at(Some(POOL_SITE), &dst), ("max.ru", false), "остановки с разницей в час не складываются");
}

#[test]
fn replacement_name_is_tried_carefully_and_gives_up() {
    let tpl = template(true);
    let t0 = Instant::now();
    let at = |s: u64| t0 + Duration::from_secs(s);
    let mut e = pool_engine();
    for (i, s) in [0u64, 20].into_iter().enumerate() {
        let n = answered_flow(&mut e, &tpl, 51200 + i as u16, POOL_SITE, at(s));
        stall_at(&mut e, &tpl, 51200 + i as u16, n, 17, at(s + 1));
    }
    let before = e.memory_of(POOL_SITE).map(|(t, m)| (t, m.ok, m.fails, m.streak));
    let fail = |e: &mut Engine<u8>, port: u16, t: Instant| {
        e.handle(&with_port(&syn(&tpl), port), 0, t);
        let out = sent(e.handle(&with_port(&seg(&tpl, 1000, 1, &hello(POOL_SITE, 0)), port), 0, t));
        let mut r = reply(&tpl, 0x04, b"");
        r[22..24].copy_from_slice(&port.to_be_bytes());
        packet::fix_checksums(&mut r);
        e.observe(&r, t);
        dpi_first(&out).unwrap_or_default()
    };
    let used: Vec<String> = (0..5u16).map(|i| fail(&mut e, 51210 + i, at(60 + i as u64))).collect();
    assert_eq!(used[..4], ["fonts.google.com", "fonts.google.com", "gosuslugi.ru", "gosuslugi.ru"], "одна неудача ещё не повод менять замену");
    assert_eq!(used[4], "max.ru", "после трёх неподходящих имён возвращаемся к обычному");
    let after = e.memory_of(POOL_SITE).map(|(t, m)| (t, m.ok, m.fails, m.streak)).unwrap();
    let before = before.unwrap();
    assert_eq!((after.0, after.2), (before.0, before.2 + 1), "неудачи замены не портят память сайта, последняя — уже с обычным именем");
    assert!(!e.memory_text().contains('@'));
}

#[test]
fn stalled_name_loses_the_credit_it_got_from_this_site() {
    let tpl = template(true);
    let t0 = Instant::now();
    let at = |s: u64| t0 + Duration::from_secs(s);
    let mut e = pool_engine();
    e.handle(&with_port(&syn(&tpl), 51300), 0, t0);
    sent(e.handle(&with_port(&seg(&tpl, 1000, 1, &hello(POOL_SITE, 0)), 51300), 0, t0));
    let mut r = reply(&tpl, 0x04, b"");
    r[22..24].copy_from_slice(&51300u16.to_be_bytes());
    packet::fix_checksums(&mut r);
    e.observe(&r, t0);
    let n = answered_flow(&mut e, &tpl, 51301, POOL_SITE, at(10));
    assert!(e.memory_text().contains("name:fonts.google.com\tsni-pool\t1\t0\n"));
    assert!(e.memory_text().contains("fakename:cdn.example.com\tfonts.google.com\t0\t0\n"));
    stall_at(&mut e, &tpl, 51301, n, 16, at(11));
    assert!(e.memory_text().contains("name:fonts.google.com\tsni-pool\t"), "после одной остановки доверие прежнее");
    let mut left = 8;
    for i in 0..left {
        let port = 51310 + i as u16;
        let n = answered_flow(&mut e, &tpl, port, POOL_SITE, at(40 + 20 * i as u64));
        let name = e.name_at(Some(POOL_SITE), &packet::parse(&tpl).unwrap().dst).0;
        if name != "fonts.google.com" {
            left = i;
            break;
        }
        stall_at(&mut e, &tpl, port, n, 16, at(41 + 20 * i as u64));
    }
    assert!(left <= 2, "имя должно смениться после повторной остановки");
    let credit: u32 = e.memory_text().lines().find_map(|l| l.strip_prefix("name:fonts.google.com\tsni-pool\t")?.split('\t').next()?.parse().ok()).unwrap_or(0);
    let answers = 1 + left as u32;
    assert!(credit < answers, "зачёт {credit} из {answers} ответов");
    assert!(e.memory_text().contains("fakename:cdn.example.com\tfonts.google.com\t"), "для остальных адресов имя остаётся");
}

#[test]
fn late_stop_is_only_written_down() {
    let tpl = template(true);
    let dst = packet::parse(&tpl).unwrap().dst;
    let t0 = Instant::now();
    let mut e = pool_engine();
    let req = b"GET /big";
    for (port, kb) in [(51400u16, 33u32), (51401, 100), (51402, 300)] {
        let n = answered_flow(&mut e, &tpl, port, POOL_SITE, t0);
        for ms in [0u64, 1000, 2000, 3500, 4200, 6000] {
            e.handle(&client_data(&tpl, port, n, kb * 1024, req), 0, t0 + Duration::from_millis(ms));
        }
    }
    let late: Vec<&String> = e.notes.iter().filter(|n| n.contains("поздняя остановка")).collect();
    assert_eq!(late.len(), 2, "{late:?}");
    assert!(late[0].contains("после 33 КБ") && late[0].contains("имя в фейке max.ru") && late[1].contains("после 100 КБ"), "{late:?}");
    assert_eq!((e.stats.frozen, e.stats.answered), (0, 3));
    assert!(!e.is_frozen(POOL_SITE) && !e.take_flush());
    assert_eq!(e.name_at(Some(POOL_SITE), &dst), ("max.ru", false));
    let n = answered_flow(&mut e, &tpl, 51403, POOL_SITE, t0);
    load_all(&mut e, &tpl, 51403, n, 100, t0);
    e.handle(&client_end(&tpl, 51403, n + 8, 100 * 1024), 0, t0 + Duration::from_secs(1));
    assert_eq!(e.notes.iter().filter(|n| n.contains("поздняя остановка")).count(), 2, "обычная загрузка — не остановка");
}

#[test]
fn adaptive_can_start_from_the_picked_technique() {
    let names = |m: Mode| match m {
        Mode::Adaptive(list) => list.iter().map(|t| t.name).collect::<Vec<_>>(),
        Mode::Fixed(_) => vec![],
    };
    let plain = names(Mode::parse("adaptive").unwrap());
    let max = names(Mode::parse("adaptive:sni-pool").unwrap());
    assert_eq!((max[0], max.len(), max[1]), ("sni-pool", plain.len(), "general"));
    assert_eq!(names(Mode::parse("adaptive:sni-max").unwrap()).len(), plain.len() + 1);
    let extra = names(Mode::parse("adaptive:fakedsplit").unwrap());
    assert_eq!((extra[0], extra.len()), ("fakedsplit", plain.len() + 1));
    assert_eq!(names(Mode::parse("adaptive:").unwrap()), plain);
    assert!(Mode::parse("adaptive:nope").is_none() && Mode::parse("general:ttl").is_none());
    assert!(Mode::is_adaptive("adaptive:ttl") && Mode::is_adaptive("Adaptive") && !Mode::is_adaptive("ttl"));
    let tpl = template(true);
    let mut e = engine("youtube.com", "").with_mode(Mode::parse("adaptive:sni-max").unwrap());
    let out = sent(e.handle(&seg(&tpl, 1000, 1, &hello("www.youtube.com", 0)), 0, Instant::now()));
    assert_eq!(dpi_first(&out).as_deref(), Some("max.ru"));
}

fn answered_plain(e: &mut Engine<u8>, tpl: &[u8], port: u16, site: &str, t0: Instant) -> u32 {
    let h = hello(site, 0);
    e.handle(&with_port(&syn(tpl), port), 0, t0);
    e.observe(&with_port_in(&syn_ack(tpl, 52), port), t0);
    e.handle(&with_port(&seg(tpl, 1000, 1, &h), port), 0, t0);
    let mut ok = reply(tpl, 0x18, &server_hello());
    ok[22..24].copy_from_slice(&port.to_be_bytes());
    packet::fix_checksums(&mut ok);
    e.observe(&ok, t0);
    1000 + h.len() as u32
}

fn client_end(tpl: &[u8], port: u16, seq: u32, received: u32) -> Vec<u8> {
    let mut fin = client_data(tpl, port, seq, received, b"");
    let ihl = ((fin[0] & 0x0f) as usize) * 4;
    fin[ihl + 13] = 0x11;
    packet::fix_checksums(&mut fin);
    fin
}

#[test]
fn app_closing_before_the_answer_is_not_a_failure() {
    let tpl = template(true);
    let site = "discord.com";
    let mut e = engine("discord.com", "").with_mode(Mode::parse("adaptive").unwrap());
    e.track = true;
    let t0 = Instant::now();
    let h = hello(site, 0);
    let mem = |e: &Engine<u8>| e.memory_of(site).map(|(t, m)| (t, m.ok, m.fails));
    let open = |e: &mut Engine<u8>, port: u16, at: Instant| {
        e.handle(&with_port(&syn(&tpl), port), 0, at);
        e.observe(&with_port_in(&syn_ack(&tpl, 52), port), at);
        e.handle(&with_port(&seg(&tpl, 1000, 1, &h), port), 0, at);
    };
    for (i, port) in [50200u16, 50201, 50202].into_iter().enumerate() {
        let at = t0 + Duration::from_secs(i as u64 * 10);
        open(&mut e, port, at);
        e.handle(&client_end(&tpl, port, 1000 + h.len() as u32, 0), 0, at + Duration::from_millis(300));
        let _ = e.expire(at + Duration::from_secs(6));
    }
    assert_eq!((e.stats.silent, e.stats.closed_early), (0, 3), "браузер сам закрыл лишнее соединение");
    assert!(mem(&e).is_none_or(|m| m.0 == "general" && m.2 == 0), "приём не меняется: {:?}", mem(&e));

    let at = t0 + Duration::from_secs(40);
    open(&mut e, 50203, at);
    e.handle(&client_end(&tpl, 50203, 1000 + h.len() as u32, 0), 0, at + Duration::from_secs(3));
    let _ = e.expire(at + Duration::from_secs(6));
    assert_eq!((e.stats.silent, e.stats.closed_early), (1, 3), "долгое ожидание и закрытие — по-прежнему тишина");
}

#[test]
fn handshake_without_bypass_counts_only_when_data_flows() {
    let tpl = template(true);
    let site = "cf-hls-media.sndcdn.com";
    let mut e = engine("sndcdn.com", "").with_mode(Mode::parse("adaptive").unwrap());
    e.load_memory(&format!("{site}	none	0	0
"));
    e.track = true;
    let t0 = Instant::now();
    let ms = |n: u64| t0 + Duration::from_millis(n);
    let fin_msg = [0u8; 80];
    let req = [1u8; 120];
    let mem = |e: &Engine<u8>| e.memory_of(site).map(|(t, m)| (t, m.ok, m.fails));

    let next = answered_plain(&mut e, &tpl, 50080, site, t0);
    assert_eq!(e.stats.answered, 0, "одного рукопожатия на none мало");
    assert_eq!(e.recent.back().and_then(|d| d.outcome), Some(Outcome::Answered));
    e.handle(&client_data(&tpl, 50080, next, 4000, &fin_msg), 0, ms(10));
    e.handle(&client_data(&tpl, 50080, next + 80, 4000, &req), 0, ms(100));
    e.handle(&client_end(&tpl, 50080, next + 200, 4000), 0, ms(5000));
    assert_eq!((e.stats.answered, e.stats.silent), (0, 1), "запрос остался без ответа");
    assert_eq!(e.recent.back().and_then(|d| d.outcome), Some(Outcome::Silent));
    assert_eq!(mem(&e), Some(("none", 0, 1)));

    let t1 = ms(6000);
    let next = answered_plain(&mut e, &tpl, 50081, site, t1);
    e.handle(&client_data(&tpl, 50081, next, 4000, &fin_msg), 0, t1);
    e.handle(&client_data(&tpl, 50081, next + 80, 40 * 1024, &[2u8; 30]), 0, t1 + Duration::from_secs(2));
    assert_eq!(e.stats.answered, 1, "пришло больше 32 КБ");
    assert_eq!(mem(&e), Some(("none", 1, 1)));

    let t2 = ms(10_000);
    let next = answered_plain(&mut e, &tpl, 50082, site, t2);
    e.handle(&client_data(&tpl, 50082, next, 4000, &fin_msg), 0, t2);
    e.handle(&client_data(&tpl, 50082, next + 80, 4000, &req), 0, t2 + Duration::from_millis(50));
    e.handle(&client_data(&tpl, 50082, next + 200, 9000, &[3u8; 24]), 0, t2 + Duration::from_secs(9));
    e.handle(&client_end(&tpl, 50082, next + 224, 9000), 0, t2 + Duration::from_secs(9));
    assert_eq!(e.stats.answered, 2, "короткий ответ виден в счётчиках");
    assert_eq!(mem(&e), Some(("none", 1, 1)), "но приём им не засчитывается и не ругается");

    let t3 = ms(20_000);
    let next = answered_plain(&mut e, &tpl, 50083, site, t3);
    e.handle(&client_end(&tpl, 50083, next, 3000), 0, t3 + Duration::from_secs(3));
    assert_eq!(e.stats.silent, 2, "рукопожатие так и не закончилось");

    let t4 = ms(30_000);
    let next = answered_plain(&mut e, &tpl, 50084, site, t4);
    e.handle(&client_data(&tpl, 50084, next, 4000, &fin_msg), 0, t4);
    e.handle(&client_data(&tpl, 50084, next + 80, 6000, &req), 0, t4 + Duration::from_millis(100));
    for s in [1u64, 2] {
        e.handle(&client_data(&tpl, 50084, next + 80, 6000, &req), 0, t4 + Duration::from_secs(s));
        assert_eq!(e.stats.silent, 2, "рано: {s} с");
    }
    e.handle(&client_data(&tpl, 50084, next + 80, 6000, &req), 0, t4 + Duration::from_secs(4));
    assert_eq!(e.stats.silent, 3, "программа повторяет запрос, сервер молчит");
    assert!(e.memory_of(site).is_some_and(|(t, _)| t != "none"), "после двух сбоев подряд — дальше по кругу");

    let mut e = engine("sndcdn.com", "").with_mode(Mode::parse("adaptive").unwrap());
    e.load_memory(&format!("{site}	none	0	0
"));
    let t5 = Instant::now();
    answered_plain(&mut e, &tpl, 50085, site, t5);
    e.expire(t5 + Duration::from_secs(121));
    assert_eq!(e.stats.answered, 1);
    assert_eq!(e.memory_of(site).map(|(t, m)| (t, m.ok, m.fails)), Some(("none", 0, 0)));
}

fn owned(e: Engine<u8>, name: Option<&'static str>) -> Engine<u8> {
    use crate::procs::{Owner, Source};
    e.with_apps(Box::new(move |_, _| name.map(|n| Owner { pid: 7, name: Some(n.into()), source: Source::Event })))
}

#[test]
fn problem_record_keeps_only_the_chosen_program() {
    use crate::flows::{SILENT, TRACE_MAX, TRACE_TAIL};
    let tpl = template(true);
    let t0 = Instant::now();
    let site = "api-v2.soundcloud.com";
    let mut e = owned(engine("soundcloud.com", "").with_mode(Mode::parse("adaptive").unwrap()), Some("Firefox.exe"));
    e.track = true;
    answered_flow(&mut e, &tpl, 50200, site, t0);
    assert!(e.trace_view(t0).is_none(), "без команды ничего не записывается");
    e.trace_start("a1", "firefox.exe", t0);
    answered_flow(&mut e, &tpl, 50201, site, t0);
    e.handle(&with_port(&seg(&tpl, 1000, 1, &hello(site, 0)), 50202), 0, t0);
    e.trace_dns("www.soundcloud.com", "failed");
    e.trace_dns("www.soundcloud.com", "fixed");
    let mut e = owned(e, Some("steam.exe"));
    answered_flow(&mut e, &tpl, 50203, site, t0);
    let mut e = owned(e, None);
    answered_flow(&mut e, &tpl, 50204, site, t0);
    e.trace_stop("другая", t0);
    assert!(!e.trace_view(t0 + TRACE_TAIL).unwrap().done, "чужая метка запись не останавливает");
    e.trace_stop("a1", t0);
    answered_flow(&mut e, &tpl, 50205, site, t0);
    let _ = e.expire(t0 + SILENT);
    let v = e.trace_view(t0 + TRACE_TAIL).unwrap();
    assert!(v.done);
    assert_eq!(v.dns, vec![("www.soundcloud.com".to_string(), "fixed")]);
    let rows: Vec<_> = v.rows.iter().map(|r| (r.known, r.total, r.answered, r.bad, r.bad_now, r.tech)).collect();
    assert_eq!(rows, vec![(true, 2, 1, 1, 1, Some("general")), (false, 1, 1, 0, 0, Some("general"))]);
    assert!(e.trace_view(t0 + TRACE_TAIL).is_none(), "готовая запись отдаётся один раз");
    e.trace_start("a2", "firefox.exe", t0);
    assert!(e.trace_view(t0 + TRACE_MAX + TRACE_TAIL).is_some());
    e.trace_start("a3", "firefox.exe", t0);
    e.trace_cancel("a3");
    assert!(e.trace_view(t0).is_none());
}

#[test]
fn problem_record_marks_unproven_none() {
    let tpl = template(true);
    let site = "api-v2.soundcloud.com";
    let t0 = Instant::now();
    let mut e = owned(engine("soundcloud.com", "").with_mode(Mode::parse("adaptive").unwrap()), Some("firefox.exe"));
    e.load_memory(&format!("{site}\tnone\t3\t0\n"));
    e.track = true;
    e.trace_start("a1", "firefox.exe", t0);
    answered_plain(&mut e, &tpl, 50210, site, t0);
    let row = |e: &mut Engine<u8>| e.trace_view(t0).unwrap().rows.remove(0);
    assert_eq!((row(&mut e).answered, row(&mut e).unsure), (1, 1));
    let _ = e.expire(t0 + Duration::from_secs(121));
    assert_eq!(row(&mut e).unsure, 1, "короткий ответ так и остался непроверенным");
    let t1 = t0 + Duration::from_secs(130);
    let next = answered_plain(&mut e, &tpl, 50211, site, t1);
    e.handle(&client_data(&tpl, 50211, next, 40 * 1024, &[1u8; 80]), 0, t1);
    assert_eq!((row(&mut e).answered, row(&mut e).unsure), (2, 1), "а этот получил больше 32 КБ");
}

#[test]
fn retry_changes_only_the_asked_site_and_does_not_come_back() {
    let mut e = engine("soundcloud.com", "").with_mode(Mode::parse("adaptive").unwrap());
    e.load_memory("api-v2.soundcloud.com\tnone\t9\t0\nsoundcloud.com\tgeneral\t5\t0\nstore.steampowered.com\tnone\t50\t1\n");
    let (from, first) = e.retry_site("api-v2.soundcloud.com", "none").unwrap();
    assert_eq!((from, first), ("none", "general"));
    assert_eq!(e.memory_of("api-v2.soundcloud.com").map(|(t, m)| (t, m.ok, m.fails)), Some(("general", 0, 0)));
    assert_eq!(e.memory_of("store.steampowered.com").map(|(t, m)| (t, m.ok)), Some(("none", 50)));
    assert_eq!(e.memory_of("soundcloud.com").map(|(t, m)| (t, m.ok)), Some(("general", 5)));
    assert_eq!(e.retry_site("api-v2.soundcloud.com", "none"), Some(("none", "general")), "приём уже сменился, второй раз не трогаем");
    let mut cur = first;
    for _ in 0..7 {
        let (_, next) = e.retry_site("api-v2.soundcloud.com", cur).unwrap();
        assert!(next != "none" && next != cur, "к отброшенному приёму не возвращаемся: {cur} → {next}");
        cur = next;
    }
    assert_eq!(e.retry_site("api-v2.soundcloud.com", "такого-нет"), None);
    let mut fixed = engine("soundcloud.com", "").with_mode(Mode::parse("general").unwrap());
    assert_eq!(fixed.retry_site("soundcloud.com", "general"), None, "при одном выбранном приёме менять нечего");
}

fn video_auto() -> (Engine<u8>, std::sync::Arc<crate::ws::Shared>) {
    let ws = crate::ws::Shared::new(crate::ws::AUTO).unwrap();
    let mut e = engine("googlevideo.com\nyoutube.com", "").with_mode(Mode::parse("adaptive").unwrap()).with_ws(ws.clone());
    e.track = true;
    (e, ws)
}

fn video_stuck(e: &mut Engine<u8>, tpl: &[u8], port: u16, site: &str, t: Instant) {
    let req = [1u8; 120];
    let next = answered_plain(e, tpl, port, site, t);
    e.handle(&client_data(tpl, port, next, 6000, &req), 0, t + Duration::from_millis(100));
    for s in [1u64, 2, 4] {
        e.handle(&client_data(tpl, port, next, 6000, &req), 0, t + Duration::from_secs(s));
    }
}

#[test]
fn video_answer_counts_only_with_data_and_turns_on_the_small_window() {
    let tpl = template(true);
    let (mut e, ws) = video_auto();
    let t0 = Instant::now();
    answered_plain(&mut e, &tpl, 50300, "www.youtube.com", t0);
    assert_eq!(e.stats.answered, 1, "обычный сайт засчитывается по ответу");
    let big = "rr1---sn-good.googlevideo.com";
    let next = answered_plain(&mut e, &tpl, 50301, big, t0);
    assert_eq!(e.stats.answered, 1, "видеосервер ждёт данных");
    e.handle(&client_data(&tpl, 50301, next, 40 * 1024, &[2u8; 30]), 0, t0 + Duration::from_secs(1));
    assert_eq!(e.stats.answered, 2, "пришло больше 32 КБ");
    let mut t = t0 + Duration::from_secs(5);
    for i in 0..3u16 {
        video_stuck(&mut e, &tpl, 50310 + i, &format!("rr{i}---sn-dead.googlevideo.com"), t);
        t += Duration::from_secs(5);
        if i < 2 {
            assert!(!ws.active(), "рано: {i}");
        }
    }
    assert_eq!(e.stats.silent, 3, "рукопожатие прошло, а данные не пошли");
    assert!(ws.active(), "три видеосервера без данных, а сеть жива");
    assert!(e.notes.iter().any(|n| n.contains("включаю маленькое окно")), "{:?}", e.notes);
    assert!(e.memory_of("rr0---sn-dead.googlevideo.com").is_some_and(|(_, m)| m.ok == 0 && m.fails == 1));

    let (mut quiet, qws) = video_auto();
    answered_plain(&mut quiet, &tpl, 50400, "www.youtube.com", t0);
    for i in 0..4u16 {
        let site = format!("rr{i}---sn-pre.googlevideo.com");
        let next = answered_plain(&mut quiet, &tpl, 50410 + i, &site, t0);
        quiet.handle(&client_end(&tpl, 50410 + i, next, 3000), 0, t0 + Duration::from_secs(3));
    }
    assert_eq!(quiet.stats.silent, 0, "заранее открытое и закрытое без запроса соединение — не сбой");
    assert!(!qws.active());

    let (mut dark, dws) = video_auto();
    let mut t = t0;
    for i in 0..4u16 {
        video_stuck(&mut dark, &tpl, 50500 + i, &format!("rr{i}---sn-off.googlevideo.com"), t);
        t += Duration::from_secs(5);
    }
    assert!(!dws.active(), "ничего не ответило — похоже на пропавшую сеть");

}
