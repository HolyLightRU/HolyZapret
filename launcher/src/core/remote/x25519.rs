type Fe = [u64; 5];
const MASK: u64 = (1 << 51) - 1;

fn load(b: &[u8; 32]) -> Fe {
    let w = |i: usize| u64::from_le_bytes(b[i..i + 8].try_into().unwrap_or_default());
    [w(0) & MASK, (w(6) >> 3) & MASK, (w(12) >> 6) & MASK, (w(19) >> 1) & MASK, (w(24) >> 12) & MASK]
}

fn carry(mut f: [u128; 5]) -> Fe {
    for _ in 0..2 {
        for i in 0..4 {
            f[i + 1] += f[i] >> 51;
            f[i] &= MASK as u128;
        }
        f[0] += 19 * (f[4] >> 51);
        f[4] &= MASK as u128;
    }
    [f[0] as u64, f[1] as u64, f[2] as u64, f[3] as u64, f[4] as u64]
}

fn add(a: &Fe, b: &Fe) -> Fe {
    carry(std::array::from_fn(|i| (a[i] + b[i]) as u128))
}

fn sub(a: &Fe, b: &Fe) -> Fe {
    let two_p: Fe = [0xFFFFFFFFFFFDA, 0xFFFFFFFFFFFFE, 0xFFFFFFFFFFFFE, 0xFFFFFFFFFFFFE, 0xFFFFFFFFFFFFE];
    carry(std::array::from_fn(|i| (a[i] + two_p[i] * 2 - b[i]) as u128))
}

fn mul(a: &Fe, b: &Fe) -> Fe {
    let m = |x: u64, y: u64| x as u128 * y as u128;
    let b19: [u64; 5] = std::array::from_fn(|i| b[i] * 19);
    carry([
        m(a[0], b[0]) + m(a[1], b19[4]) + m(a[2], b19[3]) + m(a[3], b19[2]) + m(a[4], b19[1]),
        m(a[0], b[1]) + m(a[1], b[0]) + m(a[2], b19[4]) + m(a[3], b19[3]) + m(a[4], b19[2]),
        m(a[0], b[2]) + m(a[1], b[1]) + m(a[2], b[0]) + m(a[3], b19[4]) + m(a[4], b19[3]),
        m(a[0], b[3]) + m(a[1], b[2]) + m(a[2], b[1]) + m(a[3], b[0]) + m(a[4], b19[4]),
        m(a[0], b[4]) + m(a[1], b[3]) + m(a[2], b[2]) + m(a[3], b[1]) + m(a[4], b[0]),
    ])
}

fn small(a: &Fe, k: u64) -> Fe {
    carry(std::array::from_fn(|i| a[i] as u128 * k as u128))
}

fn invert(z: &Fe) -> Fe {
    let mut r = [1, 0, 0, 0, 0];
    let mut base = *z;
    let mut e: [u8; 32] = [0xff; 32];
    e[0] = 0xeb;
    e[31] = 0x7f;
    for byte in e {
        for bit in 0..8 {
            if (byte >> bit) & 1 == 1 {
                r = mul(&r, &base);
            }
            base = mul(&base, &base);
        }
    }
    r
}

fn store(f: &Fe) -> [u8; 32] {
    let mut t = carry(std::array::from_fn(|i| f[i] as u128));
    let mut q = (t[0] + 19) >> 51;
    for v in &t[1..] {
        q = (v + q) >> 51;
    }
    t[0] += 19 * q;
    for i in 0..4 {
        t[i + 1] += t[i] >> 51;
        t[i] &= MASK;
    }
    t[4] &= MASK;
    let mut out = [0u8; 32];
    let mut acc: u128 = 0;
    let mut bits = 0;
    let mut at = 0;
    for limb in t {
        acc |= (limb as u128) << bits;
        bits += 51;
        while bits >= 8 && at < 32 {
            out[at] = acc as u8;
            acc >>= 8;
            bits -= 8;
            at += 1;
        }
    }
    if at < 32 {
        out[at] = acc as u8;
    }
    out
}

fn swap(c: u64, a: &mut Fe, b: &mut Fe) {
    let m = 0u64.wrapping_sub(c);
    for i in 0..5 {
        let t = m & (a[i] ^ b[i]);
        a[i] ^= t;
        b[i] ^= t;
    }
}

pub fn scalarmult(scalar: &[u8; 32], point: &[u8; 32]) -> [u8; 32] {
    let mut k = *scalar;
    k[0] &= 248;
    k[31] &= 127;
    k[31] |= 64;
    let mut u = *point;
    u[31] &= 127;
    let x1 = load(&u);
    let (mut x2, mut z2, mut x3, mut z3): (Fe, Fe, Fe, Fe) = ([1, 0, 0, 0, 0], [0; 5], x1, [1, 0, 0, 0, 0]);
    let mut swapped = 0u64;
    for t in (0..255).rev() {
        let bit = ((k[t / 8] >> (t % 8)) & 1) as u64;
        swapped ^= bit;
        swap(swapped, &mut x2, &mut x3);
        swap(swapped, &mut z2, &mut z3);
        swapped = bit;
        let a = add(&x2, &z2);
        let aa = mul(&a, &a);
        let b = sub(&x2, &z2);
        let bb = mul(&b, &b);
        let e = sub(&aa, &bb);
        let c = add(&x3, &z3);
        let d = sub(&x3, &z3);
        let da = mul(&d, &a);
        let cb = mul(&c, &b);
        let s = add(&da, &cb);
        x3 = mul(&s, &s);
        let df = sub(&da, &cb);
        z3 = mul(&x1, &mul(&df, &df));
        x2 = mul(&aa, &bb);
        z2 = mul(&e, &add(&aa, &small(&e, 121665)));
    }
    swap(swapped, &mut x2, &mut x3);
    swap(swapped, &mut z2, &mut z3);
    store(&mul(&x2, &invert(&z2)))
}

pub fn public(scalar: &[u8; 32]) -> [u8; 32] {
    let mut nine = [0u8; 32];
    nine[0] = 9;
    scalarmult(scalar, &nine)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(s: &str) -> [u8; 32] {
        let v: Vec<u8> = (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect();
        v.try_into().unwrap()
    }

    #[test]
    fn matches_rfc_7748() {
        assert_eq!(
            scalarmult(&h("a546e36bf0527c9d3b16154b82465edd62144c0ac1fc5a18506a2244ba449ac4"), &h("e6db6867583030db3594c1a424b15f7c726624ec26b3353b10a903a6d0ab1c4c")),
            h("c3da55379de9c6908e94ea4df28d084f32eccf03491c71f754b4075577a28552")
        );
        let alice = h("77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a");
        let bob = h("5dab087e624a8a4b79e17f8b83800ee66f3bb1292618b6fd1c2f8b27ff88e0eb");
        assert_eq!(public(&alice), h("8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a"));
        assert_eq!(public(&bob), h("de9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f"));
        assert_eq!(scalarmult(&alice, &public(&bob)), scalarmult(&bob, &public(&alice)));
    }

    #[test]
    fn agrees_with_ring_for_random_keys() {
        use ring::agreement::{EphemeralPrivateKey, UnparsedPublicKey, X25519, agree_ephemeral};
        let rng = ring::rand::SystemRandom::new();
        for _ in 0..20 {
            let eph = EphemeralPrivateKey::generate(&X25519, &rng).unwrap();
            let theirs: [u8; 32] = eph.compute_public_key().unwrap().as_ref().try_into().unwrap();
            let mine = h("77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a");
            let ring_side = agree_ephemeral(eph, &UnparsedPublicKey::new(&X25519, public(&mine)), |k| k.to_vec()).unwrap();
            assert_eq!(scalarmult(&mine, &theirs).to_vec(), ring_side);
        }
    }
}
