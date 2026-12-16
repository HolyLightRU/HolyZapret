use super::x25519;
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use tokio::io::{AsyncRead, AsyncReadExt};

const X25519: u16 = 0x001d;
const HYBRID: u16 = 0x11ec;
const HYBRID_LEN: usize = 1184 + 32;
const MAX_HELLO: usize = 16 * 1024;
pub const MAX_SKEW: u64 = 600;

pub struct Hello {
    pub raw: Vec<u8>,
    pub sni: Option<String>,
    pub random: [u8; 32],
    pub session: Vec<u8>,
    pub share: Option<[u8; 32]>,
    pub tls13: bool,
}

fn be16(b: &[u8], at: usize) -> Option<usize> {
    Some(u16::from_be_bytes([*b.get(at)?, *b.get(at + 1)?]) as usize)
}

pub async fn read_records<S: AsyncRead + Unpin>(s: &mut S) -> std::io::Result<(Vec<u8>, Vec<u8>)> {
    let bad = || std::io::Error::new(std::io::ErrorKind::InvalidData, "не TLS");
    let mut wire = Vec::new();
    let mut hs = Vec::new();
    loop {
        let mut head = [0u8; 5];
        s.read_exact(&mut head).await?;
        wire.extend_from_slice(&head);
        if head[0] != 0x16 {
            return Err(bad());
        }
        let len = u16::from_be_bytes([head[3], head[4]]) as usize;
        let mut body = vec![0u8; len];
        s.read_exact(&mut body).await?;
        wire.extend_from_slice(&body);
        hs.extend_from_slice(&body);
        if hs.len() >= 4 {
            let need = 4 + (((hs[1] as usize) << 16) | ((hs[2] as usize) << 8) | hs[3] as usize);
            if need > MAX_HELLO {
                return Err(bad());
            }
            if hs.len() >= need {
                hs.truncate(need);
                return Ok((wire, hs));
            }
        }
        if wire.len() > MAX_HELLO + 64 {
            return Err(bad());
        }
    }
}

pub fn parse(hs: &[u8]) -> Option<Hello> {
    if *hs.first()? != 1 {
        return None;
    }
    let random: [u8; 32] = hs.get(6..38)?.try_into().ok()?;
    let sid_len = *hs.get(38)? as usize;
    let session = hs.get(39..39 + sid_len)?.to_vec();
    let mut p = 39 + sid_len;
    p += 2 + be16(hs, p)?;
    p += 1 + *hs.get(p)? as usize;
    let end = p + 2 + be16(hs, p)?;
    p += 2;
    let mut hello = Hello { raw: hs.to_vec(), sni: None, random, session, share: None, tls13: false };
    let mut hybrid = None;
    while p + 4 <= end.min(hs.len()) {
        let kind = be16(hs, p)? as u16;
        let len = be16(hs, p + 2)?;
        let data = hs.get(p + 4..p + 4 + len)?;
        match kind {
            0 if data.len() > 5 && data[2] == 0 => {
                let n = be16(data, 3)?;
                hello.sni = std::str::from_utf8(data.get(5..5 + n)?).ok().map(|s| s.to_ascii_lowercase());
            }
            43 => hello.tls13 = data.get(1..).is_some_and(|v| v.chunks(2).any(|c| c == [3, 4])),
            51 => {
                let mut q = 2;
                while q + 4 <= data.len() {
                    let group = be16(data, q)? as u16;
                    let n = be16(data, q + 2)?;
                    let key = data.get(q + 4..q + 4 + n)?;
                    if group == X25519 && n == 32 && hello.share.is_none() {
                        hello.share = key.try_into().ok();
                    }
                    if group == HYBRID && n == HYBRID_LEN && hybrid.is_none() {
                        hybrid = key[1184..].try_into().ok();
                    }
                    q += 4 + n;
                }
            }
            _ => {}
        }
        p += 4 + len;
    }
    hello.share = hello.share.or(hybrid);
    Some(hello)
}

fn hkdf(shared: &[u8; 32], salt: &[u8]) -> Option<[u8; 32]> {
    struct L;
    impl ring::hkdf::KeyType for L {
        fn len(&self) -> usize {
            32
        }
    }
    let prk = ring::hkdf::Salt::new(ring::hkdf::HKDF_SHA256, salt).extract(shared);
    let okm = prk.expand(&[b"REALITY"], L).ok()?;
    let mut out = [0u8; 32];
    okm.fill(&mut out).ok()?;
    Some(out)
}

pub struct Auth {
    pub key: [u8; 32],
    pub time: u64,
    pub short: [u8; 8],
}

pub fn open(h: &Hello, private: &[u8; 32]) -> Option<Auth> {
    if h.session.len() != 32 || !h.tls13 {
        return None;
    }
    let shared = x25519::scalarmult(private, &h.share?);
    if shared.iter().all(|b| *b == 0) {
        return None;
    }
    let key = hkdf(&shared, &h.random[..20])?;
    let aead = LessSafeKey::new(UnboundKey::new(&AES_256_GCM, &key).ok()?);
    let mut aad = h.raw.clone();
    aad[39..71].fill(0);
    let mut sealed = h.session.clone();
    let nonce = Nonce::try_assume_unique_for_key(&h.random[20..32]).ok()?;
    let plain = aead.open_in_place(nonce, Aad::from(&aad), &mut sealed).ok()?;
    let time = u32::from_be_bytes(plain.get(4..8)?.try_into().ok()?) as u64;
    let short: [u8; 8] = plain.get(8..16)?.try_into().ok()?;
    Some(Auth { key, time, short })
}

fn der(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut v = vec![tag];
    match body.len() {
        n if n < 0x80 => v.push(n as u8),
        n if n < 0x100 => v.extend_from_slice(&[0x81, n as u8]),
        n => v.extend_from_slice(&[0x82, (n >> 8) as u8, n as u8]),
    }
    v.extend_from_slice(body);
    v
}

fn bits(b: &[u8]) -> Vec<u8> {
    let mut v = vec![0u8];
    v.extend_from_slice(b);
    der(0x03, &v)
}

pub fn certificate(public: &[u8; 32], signature: &[u8]) -> Vec<u8> {
    let alg = der(0x30, &[0x06, 0x03, 0x2b, 0x65, 0x70]);
    let mut tbs = der(0xa0, &[0x02, 0x01, 0x02]);
    tbs.extend(der(0x02, &[0x01]));
    tbs.extend(&alg);
    tbs.extend(der(0x30, &[]));
    let mut validity = der(0x17, b"250101000000Z");
    validity.extend(der(0x17, b"350101000000Z"));
    tbs.extend(der(0x30, &validity));
    tbs.extend(der(0x30, &[]));
    let mut spki = alg.clone();
    spki.extend(bits(public));
    tbs.extend(der(0x30, &spki));
    let mut cert = der(0x30, &tbs);
    cert.extend(alg);
    cert.extend(bits(signature));
    der(0x30, &cert)
}

pub fn signed(auth_key: &[u8; 32], public: &[u8; 32]) -> Vec<u8> {
    let tag = ring::hmac::sign(&ring::hmac::Key::new(ring::hmac::HMAC_SHA512, auth_key), public);
    certificate(public, tag.as_ref())
}

#[cfg(test)]
pub mod client {
    use super::*;

    pub fn hello(server_public: &[u8; 32], client_secret: &[u8; 32], sni: &str, short: [u8; 8], time: u32, random: [u8; 32]) -> Vec<u8> {
        let mut ext = Vec::new();
        let mut push = |kind: u16, data: &[u8]| {
            ext.extend_from_slice(&kind.to_be_bytes());
            ext.extend_from_slice(&(data.len() as u16).to_be_bytes());
            ext.extend_from_slice(data);
        };
        let mut name = vec![0u8, 0, 0];
        name.extend_from_slice(&(sni.len() as u16).to_be_bytes());
        name.extend_from_slice(sni.as_bytes());
        let l = (name.len() - 2) as u16;
        name[..2].copy_from_slice(&l.to_be_bytes());
        push(0, &name);
        push(43, &[2, 3, 4]);
        let mut share = Vec::new();
        share.extend_from_slice(&36u16.to_be_bytes());
        share.extend_from_slice(&X25519.to_be_bytes());
        share.extend_from_slice(&32u16.to_be_bytes());
        share.extend_from_slice(&x25519::public(client_secret));
        push(51, &share);
        let mut body = vec![3, 3];
        body.extend_from_slice(&random);
        body.push(32);
        body.extend_from_slice(&[0u8; 32]);
        body.extend_from_slice(&[0, 2, 0x13, 0x01, 1, 0]);
        body.extend_from_slice(&(ext.len() as u16).to_be_bytes());
        body.extend(ext);
        let mut hs = vec![1, 0, (body.len() >> 8) as u8, body.len() as u8];
        hs.extend(body);
        let shared = x25519::scalarmult(client_secret, server_public);
        let key = hkdf(&shared, &random[..20]).unwrap();
        let mut plain = vec![1u8, 8, 0, 0];
        plain.extend_from_slice(&time.to_be_bytes());
        plain.extend_from_slice(&short);
        let aead = LessSafeKey::new(UnboundKey::new(&AES_256_GCM, &key).unwrap());
        aead.seal_in_place_append_tag(Nonce::try_assume_unique_for_key(&random[20..]).unwrap(), Aad::from(hs.clone()), &mut plain).unwrap();
        hs[39..71].copy_from_slice(&plain);
        let mut rec = vec![0x16, 3, 1, (hs.len() >> 8) as u8, hs.len() as u8];
        rec.extend(hs);
        rec
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn real_client_key_is_recognised_and_strangers_are_not() {
        let server = [7u8; 32];
        let public = x25519::public(&server);
        let rec = client::hello(&public, &[9u8; 32], "vk.ru", *b"\x12\x34\0\0\0\0\0\0", 1_700_000_000, [5u8; 32]);
        let mut r: &[u8] = &rec;
        let (wire, hs) = tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(read_records(&mut r)).unwrap();
        assert_eq!(wire, rec);
        let h = parse(&hs).unwrap();
        assert_eq!(h.sni.as_deref(), Some("vk.ru"));
        let a = open(&h, &server).unwrap();
        assert_eq!((a.time, a.short), (1_700_000_000, *b"\x12\x34\0\0\0\0\0\0"));
        assert!(open(&h, &[8u8; 32]).is_none(), "чужой ключ сервера не открывает");
        let mut spoiled = h.raw.clone();
        spoiled[100] ^= 1;
        assert!(parse(&spoiled).and_then(|h| open(&h, &server)).is_none(), "подменённый ClientHello не проходит");
    }

    #[test]
    fn certificate_is_valid_der_with_hmac_signature() {
        let cert = signed(&[1u8; 32], &[2u8; 32]);
        assert_eq!(cert[0], 0x30);
        let (head, len) = match cert[1] {
            0x81 => (3, cert[2] as usize),
            0x82 => (4, be16(&cert, 2).unwrap()),
            n => (2, n as usize),
        };
        assert_eq!(cert.len(), head + len);
        let tag = ring::hmac::sign(&ring::hmac::Key::new(ring::hmac::HMAC_SHA512, &[1u8; 32]), &[2u8; 32]);
        assert_eq!(&cert[cert.len() - 64..], tag.as_ref());
        assert!(cert.windows(32).any(|w| w == [2u8; 32]));
    }
}
