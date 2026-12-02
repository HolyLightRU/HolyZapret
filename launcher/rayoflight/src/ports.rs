use std::io;
use std::net::{Ipv4Addr, TcpListener, UdpSocket};

const FIRST: u16 = 20000;
const COUNT: u16 = 28000;
const TRIES: usize = 30;

fn refused(e: &io::Error) -> bool {
    matches!(e.kind(), io::ErrorKind::PermissionDenied | io::ErrorKind::AddrInUse)
}

fn spare() -> u16 {
    let mut b = [0u8; 2];
    crate::sys::random(&mut b);
    FIRST + u16::from_le_bytes(b) % COUNT
}

fn free<T>(mut bind: impl FnMut(u16) -> io::Result<T>) -> io::Result<T> {
    let mut last = match bind(0) {
        Err(e) if refused(&e) => e,
        r => return r,
    };
    for _ in 0..TRIES {
        match bind(spare()) {
            Err(e) if refused(&e) => last = e,
            r => return r,
        }
    }
    Err(last)
}

pub fn udp(ip: Ipv4Addr) -> io::Result<UdpSocket> {
    free(|port| UdpSocket::bind((ip, port)))
}

pub fn tcp(ip: Ipv4Addr) -> io::Result<TcpListener> {
    free(|port| TcpListener::bind((ip, port)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refused_port_is_replaced_with_another_one() {
        let mut asked = Vec::new();
        let got = free(|p| {
            asked.push(p);
            match asked.len() {
                1 => Err(io::Error::from_raw_os_error(10013)),
                2 => Err(io::Error::from_raw_os_error(10048)),
                _ => Ok(p),
            }
        });
        assert_eq!((asked.len(), asked[0]), (3, 0));
        assert_eq!(got.unwrap(), asked[2]);
        assert!(asked[1..].iter().all(|p| (FIRST..FIRST + COUNT).contains(p)), "{asked:?}");
    }

    #[test]
    fn first_port_and_other_errors_are_kept() {
        let mut n = 0;
        assert_eq!(free(|p| { n += 1; Ok(p) }).unwrap(), 0);
        let e = free(|_| -> io::Result<()> { n += 1; Err(io::Error::from_raw_os_error(10049)) }).unwrap_err();
        assert_eq!((n, e.raw_os_error()), (2, Some(10049)));
        let mut all = 0;
        let e = free(|_| -> io::Result<()> { all += 1; Err(io::Error::from_raw_os_error(10013)) }).unwrap_err();
        assert_eq!((all, e.raw_os_error()), (TRIES + 1, Some(10013)));
    }

    #[test]
    fn real_sockets_open() {
        assert!(udp(Ipv4Addr::LOCALHOST).unwrap().local_addr().unwrap().port() > 0);
        assert!(tcp(Ipv4Addr::LOCALHOST).unwrap().local_addr().unwrap().port() > 0);
    }
}
