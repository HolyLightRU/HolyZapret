use super::reality;
use super::server::{Dial, Stats, outside};
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpStream, UdpSocket};
use tokio::time::timeout;

const HANDSHAKE: Duration = Duration::from_secs(20);
const UDP_IDLE: Duration = Duration::from_secs(120);
const CMD_TCP: u8 = 1;
const CMD_UDP: u8 = 2;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Keys {
    pub private: [u8; 32],
    pub short: [u8; 8],
    pub uuid: [u8; 16],
    pub sni: String,
}

struct Rewind<S> {
    pre: Vec<u8>,
    at: usize,
    inner: S,
}

impl<S: AsyncRead + Unpin> AsyncRead for Rewind<S> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        if self.at < self.pre.len() {
            let n = (self.pre.len() - self.at).min(buf.remaining());
            let at = self.at;
            buf.put_slice(&self.pre[at..at + n]);
            self.at += n;
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Rewind<S> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

fn signing_key() -> Option<&'static (Vec<u8>, [u8; 32])> {
    static KEY: OnceLock<Option<(Vec<u8>, [u8; 32])>> = OnceLock::new();
    KEY.get_or_init(|| {
        use ring::signature::KeyPair;
        let rng = ring::rand::SystemRandom::new();
        let doc = ring::signature::Ed25519KeyPair::generate_pkcs8(&rng).ok()?;
        let pair = ring::signature::Ed25519KeyPair::from_pkcs8(doc.as_ref()).ok()?;
        Some((doc.as_ref().to_vec(), pair.public_key().as_ref().try_into().ok()?))
    })
    .as_ref()
}

#[derive(Debug)]
struct AlwaysEd25519(Arc<dyn rustls::sign::SigningKey>);

impl rustls::sign::SigningKey for AlwaysEd25519 {
    fn choose_scheme(&self, _offered: &[rustls::SignatureScheme]) -> Option<Box<dyn rustls::sign::Signer>> {
        self.0.choose_scheme(&[rustls::SignatureScheme::ED25519])
    }
    fn algorithm(&self) -> rustls::SignatureAlgorithm {
        self.0.algorithm()
    }
}

#[derive(Debug)]
struct OneCert(Arc<rustls::sign::CertifiedKey>);

impl rustls::server::ResolvesServerCert for OneCert {
    fn resolve(&self, _hello: rustls::server::ClientHello<'_>) -> Option<Arc<rustls::sign::CertifiedKey>> {
        Some(self.0.clone())
    }
}

fn tls_config(auth_key: &[u8; 32]) -> anyhow::Result<Arc<rustls::ServerConfig>> {
    use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
    let (pkcs8, public) = signing_key().ok_or_else(|| anyhow::anyhow!("нет ключа Ed25519"))?;
    let cert = CertificateDer::from(reality::signed(auth_key, public));
    let key = rustls::crypto::ring::sign::any_eddsa_type(&PrivatePkcs8KeyDer::from(pkcs8.clone()))?;
    let certified = rustls::sign::CertifiedKey::new(vec![cert], Arc::new(AlwaysEd25519(key)));
    let mut p = rustls::crypto::ring::default_provider();
    p.kx_groups = vec![rustls::crypto::ring::kx_group::X25519];
    let cfg = rustls::ServerConfig::builder_with_provider(Arc::new(p))
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(OneCert(Arc::new(certified))));
    Ok(Arc::new(cfg))
}

pub fn accepted(keys: &Keys, h: &reality::Hello, now: u64) -> Result<[u8; 32], &'static str> {
    if h.sni.as_deref() != Some(keys.sni.as_str()) {
        return Err("другое имя сайта (старая ссылка или обычный браузер)");
    }
    if !h.tls13 {
        return Err("без TLS 1.3");
    }
    if h.share.is_none() {
        return Err("нет ключа X25519 в ClientHello");
    }
    if h.session.len() != 32 {
        return Err("нет данных Reality в ClientHello");
    }
    let a = reality::open(h, &keys.private).ok_or("неверный ключ Reality (старая ссылка?)")?;
    if a.short != keys.short {
        return Err("чужой shortId (старая ссылка?)");
    }
    if a.time.abs_diff(now) > reality::MAX_SKEW {
        return Err("часы телефона расходятся больше чем на 10 минут");
    }
    Ok(a.key)
}

async fn pass_to_site(mut s: TcpStream, wire: Vec<u8>, sni: &str) {
    let Ok(Ok(mut site)) = timeout(Duration::from_secs(10), TcpStream::connect((sni, 443))).await else {
        let _ = s.set_zero_linger();
        return;
    };
    if site.write_all(&wire).await.is_err() {
        return;
    }
    let _ = timeout(Duration::from_secs(600), tokio::io::copy_bidirectional(&mut s, &mut site)).await;
}

fn address(b: &[u8]) -> Option<(u16, String, usize)> {
    let port = u16::from_be_bytes([*b.first()?, *b.get(1)?]);
    let (host, used) = match *b.get(2)? {
        1 => (std::net::Ipv4Addr::from(<[u8; 4]>::try_from(b.get(3..7)?).ok()?).to_string(), 7),
        2 => {
            let n = *b.get(3)? as usize;
            let name = std::str::from_utf8(b.get(4..4 + n)?).ok()?;
            if name.is_empty() || !name.bytes().all(|c| c.is_ascii_alphanumeric() || b"-._".contains(&c)) {
                return None;
            }
            (name.to_ascii_lowercase(), 4 + n)
        }
        3 => (std::net::Ipv6Addr::from(<[u8; 16]>::try_from(b.get(3..19)?).ok()?).to_string(), 19),
        _ => return None,
    };
    (port != 0).then_some((port, host, used))
}

pub struct Request {
    pub udp: bool,
    pub host: String,
    pub port: u16,
}

pub async fn read_request<S: AsyncRead + Unpin>(s: &mut S, uuid: &[u8; 16]) -> Option<Request> {
    let mut head = [0u8; 18];
    s.read_exact(&mut head).await.ok()?;
    if head[0] != 0 || head[1..17] != uuid[..] {
        return None;
    }
    let mut addons = vec![0u8; head[17] as usize];
    s.read_exact(&mut addons).await.ok()?;
    if !addons.is_empty() {
        return None;
    }
    let mut cmd = [0u8; 4];
    s.read_exact(&mut cmd).await.ok()?;
    let mut rest = cmd[1..].to_vec();
    let need = match cmd[3] {
        1 => 4,
        2 => {
            let mut n = [0u8; 1];
            s.read_exact(&mut n).await.ok()?;
            rest.push(n[0]);
            n[0] as usize
        }
        3 => 16,
        _ => return None,
    };
    let mut addr = vec![0u8; need];
    s.read_exact(&mut addr).await.ok()?;
    rest.extend(addr);
    let (port, host, _) = address(&rest)?;
    match cmd[0] {
        CMD_TCP => Some(Request { udp: false, host, port }),
        CMD_UDP => Some(Request { udp: true, host, port }),
        _ => None,
    }
}

async fn udp_target(host: &str, port: u16) -> Option<SocketAddr> {
    let addr = match host.parse::<IpAddr>() {
        Ok(ip) => SocketAddr::new(ip, port),
        Err(_) => timeout(Duration::from_secs(5), tokio::net::lookup_host((host, port))).await.ok()?.ok()?.find(SocketAddr::is_ipv4)?,
    };
    (addr.is_ipv4() && outside(&addr.ip())).then_some(addr)
}

async fn udp_relay<S: AsyncRead + AsyncWrite + Unpin>(tls: S, to: SocketAddr, stats: Arc<Stats>, ip: IpAddr) {
    let Ok(sock) = UdpSocket::bind("0.0.0.0:0").await else { return };
    let sock = Arc::new(sock);
    let (mut r, mut w) = tokio::io::split(tls);
    let (s1, st) = (sock.clone(), stats.clone());
    let up = async move {
        loop {
            let mut len = [0u8; 2];
            if timeout(UDP_IDLE, r.read_exact(&mut len)).await.ok().and_then(Result::ok).is_none() {
                break;
            }
            let mut pkt = vec![0u8; u16::from_be_bytes(len) as usize];
            if r.read_exact(&mut pkt).await.is_err() {
                break;
            }
            if s1.send_to(&pkt, to).await.is_ok() {
                st.up.fetch_add(pkt.len() as u64, Ordering::Relaxed);
            }
        }
    };
    let down = async move {
        let mut buf = vec![0u8; 65535];
        loop {
            let Ok(Ok((n, from))) = timeout(UDP_IDLE, sock.recv_from(&mut buf)).await else { break };
            if from != to {
                continue;
            }
            let mut out = (n as u16).to_be_bytes().to_vec();
            out.extend_from_slice(&buf[..n]);
            if w.write_all(&out).await.is_err() {
                break;
            }
            stats.down.fetch_add(n as u64, Ordering::Relaxed);
            stats.device(ip, |d| d.down += n as u64);
        }
    };
    tokio::select! {
        _ = up => {}
        _ = down => {}
    }
}

pub async fn session(mut s: TcpStream, ip: IpAddr, keys: Arc<Keys>, stats: Arc<Stats>, dial: Dial) {
    let (wire, hs) = match timeout(HANDSHAKE, reality::read_records(&mut s)).await {
        Ok(Ok(r)) => r,
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::InvalidData => {
            stats.refuse("не TLS (например, профиль Shadowsocks на этот порт)");
            let _ = s.set_zero_linger();
            return;
        }
        _ => {
            stats.cut_early(ip);
            let _ = s.set_zero_linger();
            return;
        }
    };
    let auth = reality::parse(&hs).ok_or("непонятный ClientHello").and_then(|h| accepted(&keys, &h, super::ss::unix_now()));
    let key = match auth {
        Ok(k) => k,
        Err(why) => {
            stats.refuse(why);
            pass_to_site(s, wire, &keys.sni).await;
            return;
        }
    };
    let cfg = match tls_config(&key) {
        Ok(c) => c,
        Err(e) => {
            stats.error(format!("Reality: {e}"));
            return;
        }
    };
    let acceptor = tokio_rustls::TlsAcceptor::from(cfg);
    let mut tls = match timeout(HANDSHAKE, acceptor.accept(Rewind { pre: wire, at: 0, inner: s })).await {
        Ok(Ok(t)) => t,
        Ok(Err(e)) => {
            stats.error(format!("Reality: рукопожатие TLS не прошло: {e}"));
            return;
        }
        Err(_) => {
            stats.error("Reality: телефон не закончил рукопожатие TLS".into());
            return;
        }
    };
    let Some(req) = timeout(HANDSHAKE, read_request(&mut tls, &keys.uuid)).await.ok().flatten() else {
        stats.error("VLESS: неверный идентификатор или неподдерживаемый запрос (например, flow или mux в ссылке)".into());
        return;
    };
    let _open = stats.open(ip);
    if req.udp {
        let Some(to) = udp_target(&req.host, req.port).await else { return };
        if tls.write_all(&[0, 0]).await.is_err() {
            return;
        }
        udp_relay(tls, to, stats.clone(), ip).await;
        return;
    }
    let mut up = match dial(req.host.clone(), req.port).await {
        Ok(u) => u,
        Err(e) => {
            stats.error(e.to_string());
            return;
        }
    };
    if tls.write_all(&[0, 0]).await.is_err() {
        return;
    }
    if let Ok(Ok((a, b))) = timeout(Duration::from_secs(24 * 3600), tokio::io::copy_bidirectional(&mut tls, &mut up)).await {
        stats.up.fetch_add(a, Ordering::Relaxed);
        stats.down.fetch_add(b, Ordering::Relaxed);
        stats.device(ip, |d| d.down += b);
    }
}

#[cfg(test)]
pub mod client {
    pub fn request(uuid: &[u8; 16], udp: bool, host: &str, port: u16) -> Vec<u8> {
        let mut v = vec![0u8];
        v.extend_from_slice(uuid);
        v.push(0);
        v.push(if udp { 2 } else { 1 });
        v.extend_from_slice(&port.to_be_bytes());
        match host.parse::<std::net::IpAddr>() {
            Ok(std::net::IpAddr::V4(a)) => {
                v.push(1);
                v.extend_from_slice(&a.octets());
            }
            Ok(std::net::IpAddr::V6(a)) => {
                v.push(3);
                v.extend_from_slice(&a.octets());
            }
            Err(_) => {
                v.push(2);
                v.push(host.len() as u8);
                v.extend_from_slice(host.as_bytes());
            }
        }
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vless_request_is_read_and_wrong_id_refused() {
        let id = [4u8; 16];
        let run = |b: Vec<u8>, id: [u8; 16]| {
            let mut r: &[u8] = &b;
            tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(read_request(&mut r, &id))
        };
        let r = run(client::request(&id, false, "discord.com", 443), id).unwrap();
        assert_eq!((r.udp, r.host.as_str(), r.port), (false, "discord.com", 443));
        let r = run(client::request(&id, true, "8.8.8.8", 53), id).unwrap();
        assert_eq!((r.udp, r.host.as_str(), r.port), (true, "8.8.8.8", 53));
        let r = run(client::request(&id, false, "2001:db8::1", 80), id).unwrap();
        assert_eq!(r.host, "2001:db8::1");
        assert!(run(client::request(&id, false, "a.com", 443), [5u8; 16]).is_none());
        let mut mux = client::request(&id, false, "a.com", 443);
        mux[18] = 3;
        assert!(run(mux, id).is_none(), "mux не поддерживаем");
    }

    #[test]
    #[ignore]
    fn stranger_gets_the_real_site_live() {
        let keys = Arc::new(Keys { private: [7; 32], short: [1; 8], uuid: [2; 16], sni: "vk.ru".into() });
        let h = super::super::server::start_mode("127.0.0.1", 0, super::super::server::Mode::Vless(keys), super::super::server::internet()).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
            let cfg = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(roots)
                .with_no_client_auth();
            let s = TcpStream::connect(("127.0.0.1", h.port)).await.unwrap();
            let name = rustls::pki_types::ServerName::try_from("vk.ru").unwrap();
            let mut tls = tokio_rustls::TlsConnector::from(Arc::new(cfg)).connect(name, s).await.expect("настоящий сертификат vk.ru должен пройти проверку");
            tls.write_all(b"HEAD / HTTP/1.1\r\nHost: vk.ru\r\nConnection: close\r\n\r\n").await.unwrap();
            let mut buf = vec![0u8; 64];
            let n = tls.read(&mut buf).await.unwrap();
            assert!(buf[..n].starts_with(b"HTTP/1.1"), "{:?}", String::from_utf8_lossy(&buf[..n]));
        });
        assert_eq!(h.stats.refused.load(Ordering::Relaxed), 1);
    }
}
