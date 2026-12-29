use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Network {
    pub own: HashSet<IpAddr>,
    pub tunnel: HashSet<IpAddr>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Adapter {
    pub name: String,
    pub about: String,
    pub ips: Vec<(IpAddr, u8)>,
    pub index: u32,
    pub mtu: u32,
    pub metric: u32,
    pub router: bool,
}

pub fn is_warp(name: &str, about: &str) -> bool {
    [name, about].iter().any(|t| {
        let t: String = t.to_lowercase().chars().filter(|c| c.is_alphanumeric()).collect();
        t.contains("cloudflarewarp")
    })
}

pub fn sort(rows: Vec<Adapter>) -> Network {
    let mut net = Network::default();
    for a in rows {
        let set = if is_warp(&a.name, &a.about) { &mut net.tunnel } else { &mut net.own };
        set.extend(a.ips.into_iter().map(|(ip, _)| ip));
    }
    net.own.retain(|ip| !net.tunnel.contains(ip));
    net
}

unsafe fn wide(p: *const u16) -> String {
    if p.is_null() {
        return String::new();
    }
    unsafe {
        let len = (0..512).take_while(|i| *p.add(*i) != 0).count();
        String::from_utf16_lossy(std::slice::from_raw_parts(p, len))
    }
}

pub fn network() -> Option<Network> {
    adapters().map(sort)
}

pub fn adapters() -> Option<Vec<Adapter>> {
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GAA_FLAG_INCLUDE_GATEWAYS, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST, GetAdaptersAddresses, IP_ADAPTER_ADDRESSES_LH,
    };
    use windows_sys::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6, AF_UNSPEC, SOCKADDR_IN, SOCKADDR_IN6};
    const OVERFLOW: u32 = 111;
    let flags = GAA_FLAG_INCLUDE_GATEWAYS | GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_DNS_SERVER | GAA_FLAG_SKIP_MULTICAST;
    let mut size = 32 * 1024u32;
    for _ in 0..4 {
        let mut buf = vec![0u64; (size as usize).div_ceil(8)];
        let first = buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH;
        match unsafe { GetAdaptersAddresses(AF_UNSPEC as u32, flags, std::ptr::null_mut(), first, &mut size) } {
            0 => {}
            OVERFLOW => continue,
            _ => return None,
        }
        let mut rows = Vec::new();
        let mut at = first as *const IP_ADAPTER_ADDRESSES_LH;
        while !at.is_null() {
            let a = unsafe { &*at };
            at = a.Next;
            if a.OperStatus != IfOperStatusUp {
                continue;
            }
            let mut ips = Vec::new();
            let mut u = a.FirstUnicastAddress;
            while !u.is_null() {
                let addr = unsafe { &*u };
                u = addr.Next;
                let sa = addr.Address.lpSockaddr;
                if sa.is_null() {
                    continue;
                }
                match unsafe { (*sa).sa_family } {
                    AF_INET => {
                        let v4 = unsafe { std::ptr::read_unaligned(sa as *const SOCKADDR_IN) };
                        ips.push((IpAddr::V4(Ipv4Addr::from(u32::from_be(unsafe { v4.sin_addr.S_un.S_addr }))), addr.OnLinkPrefixLength));
                    }
                    AF_INET6 => {
                        let v6 = unsafe { std::ptr::read_unaligned(sa as *const SOCKADDR_IN6) };
                        ips.push((IpAddr::V6(Ipv6Addr::from(unsafe { v6.sin6_addr.u.Byte })), addr.OnLinkPrefixLength));
                    }
                    _ => {}
                }
            }
            let mut router = false;
            let mut g = a.FirstGatewayAddress;
            while !g.is_null() {
                let addr = unsafe { &*g };
                g = addr.Next;
                let sa = addr.Address.lpSockaddr;
                router |= !sa.is_null() && unsafe { (*sa).sa_family } == AF_INET;
            }
            let index = unsafe { a.Anonymous1.Anonymous.IfIndex };
            rows.push(unsafe { Adapter { name: wide(a.FriendlyName), about: wide(a.Description), ips, index, mtu: a.Mtu, metric: a.Ipv4Metric, router } });
        }
        return Some(rows);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warp_adapter_is_told_apart_from_the_usual_ones() {
        assert!(is_warp("CloudflareWARP", ""));
        assert!(is_warp("Подключение 3", "Cloudflare WARP Interface Tunnel"));
        assert!(!is_warp("Ethernet", "Realtek PCIe GbE Family Controller"));
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        let row = |name: &str, ips: &[&str]| Adapter { name: name.into(), about: "".into(), ips: ips.iter().map(|s| (ip(s), 24)).collect(), ..Default::default() };
        let net = sort(vec![row("Ethernet", &["192.168.1.10", "172.16.0.2"]), row("CloudflareWARP", &["172.16.0.2", "2606:4700:110::2"])]);
        assert_eq!(net.own, HashSet::from([ip("192.168.1.10")]));
        assert_eq!(net.tunnel.len(), 2);
    }

    #[test]
    fn this_computer_has_addresses() {
        let net = network().expect("адаптеры читаются");
        assert!(net.own.contains(&ip_loopback()), "{net:?}");
    }

    fn ip_loopback() -> IpAddr {
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    }
}
