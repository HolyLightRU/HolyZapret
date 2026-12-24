use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use windows_sys::Win32::NetworkManagement::IpHelper as ip;
use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6, IN6_ADDR, IN6_ADDR_0};

pub const DENIED: u32 = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Conn {
    pub local: SocketAddr,
    pub remote: SocketAddr,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Open,
    Closing,
    Dropped,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Row {
    pub conn: Conn,
    pub phase: Phase,
    pub pid: u32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Raw {
    pub acked: u64,
    pub sent: u64,
    pub received: u64,
    pub resent: u64,
    pub rtt: u32,
    pub app_ms: u64,
    pub road_ms: u64,
    pub server_ms: u64,
    pub queue: u64,
}

fn phase(state: u32) -> Option<Phase> {
    match state as i32 {
        ip::MIB_TCP_STATE_ESTAB => Some(Phase::Open),
        ip::MIB_TCP_STATE_FIN_WAIT1 | ip::MIB_TCP_STATE_FIN_WAIT2 | ip::MIB_TCP_STATE_CLOSING | ip::MIB_TCP_STATE_TIME_WAIT => Some(Phase::Closing),
        ip::MIB_TCP_STATE_CLOSE_WAIT | ip::MIB_TCP_STATE_LAST_ACK => Some(Phase::Dropped),
        _ => None,
    }
}

fn num(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn port(b: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([b[at], b[at + 1]])
}

fn v4(b: &[u8], at: usize) -> IpAddr {
    Ipv4Addr::new(b[at], b[at + 1], b[at + 2], b[at + 3]).into()
}

fn v6(b: &[u8], at: usize) -> IpAddr {
    let mut o = [0u8; 16];
    o.copy_from_slice(&b[at..at + 16]);
    Ipv6Addr::from(o).into()
}

fn parse(b: &[u8], six: bool) -> Option<Row> {
    let (state, local, remote, pid) = if six {
        (num(b, 48), (v6(b, 0), port(b, 20)), (v6(b, 24), port(b, 44)), num(b, 52))
    } else {
        (num(b, 0), (v4(b, 4), port(b, 8)), (v4(b, 12), port(b, 16)), num(b, 20))
    };
    Some(Row { conn: Conn { local: local.into(), remote: remote.into() }, phase: phase(state)?, pid })
}

pub fn rows() -> Vec<Row> {
    let mut out = Vec::new();
    for (family, size) in [(AF_INET, 24usize), (AF_INET6, 56usize)] {
        let mut need = 0u32;
        unsafe {
            ip::GetExtendedTcpTable(std::ptr::null_mut(), &mut need, 0, family as u32, ip::TCP_TABLE_OWNER_PID_ALL, 0);
            if need == 0 {
                continue;
            }
            let mut buf = vec![0u8; need as usize + 8192];
            need = buf.len() as u32;
            if ip::GetExtendedTcpTable(buf.as_mut_ptr() as _, &mut need, 0, family as u32, ip::TCP_TABLE_OWNER_PID_ALL, 0) != 0 {
                continue;
            }
            let n = num(&buf, 0) as usize;
            out.extend(buf[4..].chunks_exact(size).take(n).filter_map(|b| parse(b, family == AF_INET6)));
        }
    }
    out
}

enum Line {
    V4(ip::MIB_TCPROW_LH),
    V6(ip::MIB_TCP6ROW),
}

fn line(c: &Conn) -> Option<Line> {
    let wire = |p: u16| p.to_be() as u32;
    match (c.local.ip(), c.remote.ip()) {
        (IpAddr::V4(l), IpAddr::V4(r)) => Some(Line::V4(ip::MIB_TCPROW_LH {
            Anonymous: ip::MIB_TCPROW_LH_0 { State: ip::MIB_TCP_STATE_ESTAB },
            dwLocalAddr: u32::from_ne_bytes(l.octets()),
            dwLocalPort: wire(c.local.port()),
            dwRemoteAddr: u32::from_ne_bytes(r.octets()),
            dwRemotePort: wire(c.remote.port()),
        })),
        (IpAddr::V6(l), IpAddr::V6(r)) => {
            let addr = |a: Ipv6Addr| IN6_ADDR { u: IN6_ADDR_0 { Byte: a.octets() } };
            Some(Line::V6(ip::MIB_TCP6ROW {
                State: ip::MIB_TCP_STATE_ESTAB,
                LocalAddr: addr(l),
                dwLocalScopeId: 0,
                dwLocalPort: wire(c.local.port()),
                RemoteAddr: addr(r),
                dwRemoteScopeId: 0,
                dwRemotePort: wire(c.remote.port()),
            }))
        }
        _ => None,
    }
}

impl Line {
    fn turn_on(&self, kind: ip::TCP_ESTATS_TYPE) -> u32 {
        let on = 1u8;
        unsafe {
            match self {
                Line::V4(r) => ip::SetPerTcpConnectionEStats(r, kind, &on, 0, 1, 0),
                Line::V6(r) => ip::SetPerTcp6ConnectionEStats(r, kind, &on, 0, 1, 0),
            }
        }
    }

    fn get<T: Default>(&self, kind: ip::TCP_ESTATS_TYPE) -> Option<T> {
        let (mut out, mut on) = (T::default(), 0u8);
        let (p, size) = (&mut out as *mut T as *mut u8, std::mem::size_of::<T>() as u32);
        let none = std::ptr::null_mut::<u8>;
        let code = unsafe {
            match self {
                Line::V4(r) => ip::GetPerTcpConnectionEStats(r, kind, &mut on, 0, 1, none(), 0, 0, p, 0, size),
                Line::V6(r) => ip::GetPerTcp6ConnectionEStats(r, kind, &mut on, 0, 1, none(), 0, 0, p, 0, size),
            }
        };
        (code == 0 && on == 1).then_some(out)
    }
}

pub fn enable(c: &Conn) -> u32 {
    let Some(l) = line(c) else { return 87 };
    let kinds = [ip::TcpConnectionEstatsData, ip::TcpConnectionEstatsSndCong, ip::TcpConnectionEstatsPath, ip::TcpConnectionEstatsSendBuff];
    kinds.into_iter().map(|k| l.turn_on(k)).find(|code| *code != 0).unwrap_or(0)
}

pub fn read(c: &Conn) -> Option<Raw> {
    let l = line(c)?;
    let data: ip::TCP_ESTATS_DATA_ROD_v0 = l.get(ip::TcpConnectionEstatsData)?;
    let limit: ip::TCP_ESTATS_SND_CONG_ROD_v0 = l.get(ip::TcpConnectionEstatsSndCong).unwrap_or_default();
    let path: ip::TCP_ESTATS_PATH_ROD_v0 = l.get(ip::TcpConnectionEstatsPath).unwrap_or_default();
    let buff: ip::TCP_ESTATS_SEND_BUFF_ROD_v0 = l.get(ip::TcpConnectionEstatsSendBuff).unwrap_or_default();
    Some(Raw {
        acked: data.ThruBytesAcked,
        sent: data.DataBytesOut,
        received: data.ThruBytesReceived,
        resent: path.BytesRetrans as u64,
        rtt: path.SmoothedRtt,
        app_ms: limit.SndLimTimeSnd as u64,
        road_ms: limit.SndLimTimeCwnd as u64,
        server_ms: limit.SndLimTimeRwin as u64,
        queue: buff.CurAppWQueue as u64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_connection_is_found_with_its_process_and_state() {
        let listener = rayoflight::ports::tcp(Ipv4Addr::LOCALHOST).unwrap();
        let client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        let conn = Conn { local: client.local_addr().unwrap(), remote: client.peer_addr().unwrap() };
        let find = || rows().into_iter().find(|r| r.conn == conn);
        let row = find().unwrap();
        assert_eq!((row.phase, row.pid), (Phase::Open, std::process::id()));
        drop(server);
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert_eq!(find().map(|r| r.phase), Some(Phase::Dropped));
        drop(client);
    }

    #[test]
    fn closing_side_is_told_apart() {
        let listener = rayoflight::ports::tcp(Ipv4Addr::LOCALHOST).unwrap();
        let client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        let conn = Conn { local: client.local_addr().unwrap(), remote: client.peer_addr().unwrap() };
        drop(client);
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert_eq!(rows().into_iter().find(|r| r.conn == conn).map(|r| r.phase), Some(Phase::Closing));
        drop(server);
    }

    #[test]
    fn rows_are_read_field_by_field() {
        let mut b = [0u8; 24];
        b[0] = 5;
        b[4..8].copy_from_slice(&[192, 168, 1, 10]);
        b[8..10].copy_from_slice(&50000u16.to_be_bytes());
        b[12..16].copy_from_slice(&[64, 233, 164, 134]);
        b[16..18].copy_from_slice(&443u16.to_be_bytes());
        b[20..24].copy_from_slice(&77u32.to_le_bytes());
        let r = parse(&b, false).unwrap();
        assert_eq!((r.conn.local.to_string(), r.conn.remote.to_string(), r.pid), ("192.168.1.10:50000".into(), "64.233.164.134:443".into(), 77));
        b[0] = 2;
        assert!(parse(&b, false).is_none(), "слушающий порт не соединение");
        match line(&r.conn).unwrap() {
            Line::V4(l) => assert_eq!((l.dwLocalAddr.to_ne_bytes(), l.dwRemotePort.to_ne_bytes()), ([192, 168, 1, 10], [1, 187, 0, 0])),
            Line::V6(_) => panic!("адрес IPv4"),
        }
        let six = Conn { local: "[2a00::1]:50000".parse().unwrap(), remote: "[2a00:1450::86]:443".parse().unwrap() };
        assert!(matches!(line(&six), Some(Line::V6(_))));
    }

    #[test]
    fn statistics_need_administrator_rights() {
        let listener = rayoflight::ports::tcp(Ipv4Addr::LOCALHOST).unwrap();
        let client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let conn = Conn { local: client.local_addr().unwrap(), remote: client.peer_addr().unwrap() };
        let code = enable(&conn);
        println!("код {code}, данные {:?}", read(&conn));
        assert!(code == 0 || code == DENIED, "{code}");
        assert_eq!(read(&conn).is_some(), code == 0, "без включённого сбора в счётчиках мусор");
    }
}
