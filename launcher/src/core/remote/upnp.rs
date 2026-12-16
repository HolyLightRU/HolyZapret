use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

const SSDP: &str = "239.255.255.250:1900";
const WAIT: Duration = Duration::from_secs(3);
const HTTP: Duration = Duration::from_secs(5);
const KINDS: [&str; 2] = ["WANIPConnection", "WANPPPConnection"];
pub const LEASE: u32 = 3600;
const DESCRIPTION: &str = "HolyZapret";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Router {
    pub control: String,
    pub service: String,
    pub local: Ipv4Addr,
}

fn header<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    text.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.trim().eq_ignore_ascii_case(name).then(|| v.trim())
    })
}

fn host_of(url: &str) -> Option<(String, String)> {
    let rest = url.strip_prefix("http://")?;
    let (host, path) = rest.split_once('/').map_or((rest, ""), |(h, p)| (h, p));
    Some((host.to_string(), format!("/{path}")))
}

fn lan_host(host: &str) -> Option<SocketAddr> {
    let addr: SocketAddr = host.parse().or_else(|_| format!("{host}:80").parse()).ok()?;
    matches!(addr.ip(), IpAddr::V4(v) if v.is_private()).then_some(addr)
}

fn tag<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    let open = xml.find(&format!("<{name}>"))? + name.len() + 2;
    let close = xml[open..].find(&format!("</{name}>"))? + open;
    Some(xml[open..close].trim())
}

pub fn find_service(xml: &str, base: &str) -> Option<(String, String)> {
    let base = tag(xml, "URLBase").map(str::to_string).unwrap_or_else(|| base.to_string());
    let base = base.trim_end_matches('/').to_string();
    for kind in KINDS {
        let mut rest = xml;
        while let Some(at) = rest.find("<service>") {
            let block = &rest[at..];
            let end = block.find("</service>").map_or(block.len(), |e| e + 10);
            let block = &block[..end];
            rest = &rest[at + end..];
            let Some(service) = tag(block, "serviceType").filter(|t| t.contains(kind)) else { continue };
            let Some(control) = tag(block, "controlURL") else { continue };
            let url = if control.starts_with("http://") {
                control.to_string()
            } else {
                format!("{base}/{}", control.trim_start_matches('/'))
            };
            return Some((url, service.to_string()));
        }
    }
    None
}

fn http(addr: SocketAddr, request: &str) -> Option<String> {
    use std::io::{Read, Write};
    let mut s = std::net::TcpStream::connect_timeout(&addr, HTTP).ok()?;
    s.set_read_timeout(Some(HTTP)).ok()?;
    s.write_all(request.as_bytes()).ok()?;
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    while out.len() < 256 * 1024 {
        match s.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => out.extend_from_slice(&buf[..n]),
        }
    }
    String::from_utf8(out).ok()
}

fn get(url: &str) -> Option<String> {
    let (host, path) = host_of(url)?;
    let addr = lan_host(&host)?;
    let text = http(addr, &format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"))?;
    text.split_once("\r\n\r\n").map(|(_, b)| b.to_string())
}

fn soap(r: &Router, action: &str, args: &str) -> Option<(u16, String)> {
    let (host, path) = host_of(&r.control)?;
    let addr = lan_host(&host)?;
    let body = format!(
        "<?xml version=\"1.0\"?><s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><s:Body><u:{action} xmlns:u=\"{}\">{args}</u:{action}></s:Body></s:Envelope>",
        r.service
    );
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: {host}\r\nContent-Type: text/xml; charset=\"utf-8\"\r\nSOAPAction: \"{}#{action}\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        r.service,
        body.len()
    );
    let text = http(addr, &req)?;
    let code = text.split_whitespace().nth(1)?.parse().ok()?;
    Some((code, text))
}

fn routed_ipv4() -> Option<Ipv4Addr> {
    let probe = UdpSocket::bind("0.0.0.0:0").ok()?;
    probe.connect("8.8.8.8:53").ok()?;
    match probe.local_addr().ok()? {
        SocketAddr::V4(a) if !a.ip().is_unspecified() => Some(*a.ip()),
        _ => None,
    }
}

fn send_from(sock: &UdpSocket, me: Ipv4Addr) {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{IP_MULTICAST_IF, IPPROTO_IP, setsockopt};
    let addr = me.octets();
    unsafe {
        setsockopt(sock.as_raw_socket() as usize, IPPROTO_IP, IP_MULTICAST_IF, addr.as_ptr(), 4);
    }
}

pub fn discover() -> Option<Router> {
    let me = routed_ipv4();
    let sock = UdpSocket::bind((me.unwrap_or(Ipv4Addr::UNSPECIFIED), 0)).ok()?;
    if let Some(me) = me {
        send_from(&sock, me);
    }
    sock.set_read_timeout(Some(Duration::from_millis(300))).ok()?;
    for st in ["urn:schemas-upnp-org:device:InternetGatewayDevice:1", "urn:schemas-upnp-org:service:WANIPConnection:1", "urn:schemas-upnp-org:device:InternetGatewayDevice:2"] {
        let msg = format!("M-SEARCH * HTTP/1.1\r\nHOST: {SSDP}\r\nMAN: \"ssdp:discover\"\r\nMX: 2\r\nST: {st}\r\n\r\n");
        let _ = sock.send_to(msg.as_bytes(), SSDP);
    }
    let until = Instant::now() + WAIT;
    let mut seen = Vec::new();
    let mut buf = [0u8; 2048];
    while Instant::now() < until {
        let Ok((n, from)) = sock.recv_from(&mut buf) else { continue };
        let text = String::from_utf8_lossy(&buf[..n]).to_string();
        let Some(loc) = header(&text, "location").map(str::to_string) else { continue };
        if seen.contains(&loc) {
            continue;
        }
        seen.push(loc.clone());
        let Some((host, _)) = host_of(&loc) else { continue };
        let Some(addr) = lan_host(&host).filter(|a| a.ip() == from.ip()) else { continue };
        let Some(xml) = get(&loc) else { continue };
        let Some((control, service)) = find_service(&xml, &format!("http://{host}")) else { continue };
        let probe = UdpSocket::bind("0.0.0.0:0").ok()?;
        if probe.connect(addr).is_err() {
            continue;
        }
        let Ok(SocketAddr::V4(me)) = probe.local_addr() else { continue };
        return Some(Router { control, service, local: *me.ip() });
    }
    None
}

pub fn external_ip(r: &Router) -> Option<IpAddr> {
    let (code, text) = soap(r, "GetExternalIPAddress", "")?;
    if code != 200 {
        return None;
    }
    tag(&text, "NewExternalIPAddress")?.parse().ok()
}

pub fn map(r: &Router, port: u16) -> Result<(), String> {
    map_one(r, port, "TCP")?;
    let _ = map_one(r, port, "UDP");
    Ok(())
}

fn map_one(r: &Router, port: u16, proto: &str) -> Result<(), String> {
    let args = |lease: u32| {
        format!(
            "<NewRemoteHost></NewRemoteHost><NewExternalPort>{port}</NewExternalPort><NewProtocol>{proto}</NewProtocol><NewInternalPort>{port}</NewInternalPort><NewInternalClient>{}</NewInternalClient><NewEnabled>1</NewEnabled><NewPortMappingDescription>{DESCRIPTION}</NewPortMappingDescription><NewLeaseDuration>{lease}</NewLeaseDuration>",
            r.local
        )
    };
    let mut last = String::from("роутер не ответил");
    for lease in [LEASE, 0] {
        match soap(r, "AddPortMapping", &args(lease)) {
            Some((200, _)) => return Ok(()),
            Some((_, text)) => last = tag(&text, "errorDescription").map_or_else(|| "роутер отказал".to_string(), |d| format!("роутер отказал: {d}")),
            None => {}
        }
    }
    Err(last)
}

pub fn unmap(r: &Router, port: u16) {
    for proto in ["TCP", "UDP"] {
        let _ = soap(r, "DeletePortMapping", &format!("<NewRemoteHost></NewRemoteHost><NewExternalPort>{port}</NewExternalPort><NewProtocol>{proto}</NewProtocol>"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn router_description_gives_the_control_address() {
        let xml = r#"<root><device><serviceList>
<service><serviceType>urn:schemas-upnp-org:service:Layer3Forwarding:1</serviceType><controlURL>/l3f</controlURL></service>
</serviceList><deviceList><device><serviceList>
<service><serviceType>urn:schemas-upnp-org:service:WANPPPConnection:1</serviceType><controlURL>/ppp</controlURL></service>
<service><serviceType>urn:schemas-upnp-org:service:WANIPConnection:1</serviceType><controlURL>/upnp/control/WANIPConn1</controlURL></service>
</serviceList></device></deviceList></device></root>"#;
        assert_eq!(
            find_service(xml, "http://192.168.1.1:5000"),
            Some(("http://192.168.1.1:5000/upnp/control/WANIPConn1".into(), "urn:schemas-upnp-org:service:WANIPConnection:1".into()))
        );
        let ppp_only = xml.replace("WANIPConnection", "Other");
        assert_eq!(find_service(&ppp_only, "http://192.168.1.1:5000").map(|(u, _)| u), Some("http://192.168.1.1:5000/ppp".into()));
        let with_base = format!("<URLBase>http://10.0.0.1:1900/</URLBase>{xml}");
        assert_eq!(find_service(&with_base, "http://x").map(|(u, _)| u), Some("http://10.0.0.1:1900/upnp/control/WANIPConn1".into()));
    }

    #[test]
    fn only_routers_in_the_home_network_are_asked() {
        assert_eq!(header("HTTP/1.1 200 OK\r\nLOCATION: http://192.168.1.1:1900/igd.xml\r\n", "location"), Some("http://192.168.1.1:1900/igd.xml"));
        assert!(lan_host("192.168.1.1:1900").is_some());
        assert!(lan_host("8.8.8.8:80").is_none());
        assert!(lan_host("router.example:80").is_none());
        assert_eq!(host_of("http://192.168.0.1:80/ctl"), Some(("192.168.0.1:80".into(), "/ctl".into())));
        assert!(host_of("https://192.168.0.1/").is_none());
    }

    #[test]
    #[ignore]
    fn real_router_answers_live() {
        let r = discover().expect("роутер с UPnP не найден");
        let ext = external_ip(&r);
        println!("служба {} внешний адрес есть: {} белый: {:?}", r.service, ext.is_some(), ext.map(|i| crate::core::lanproxy::public(&i)));
    }
}
