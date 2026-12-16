const IV: [u32; 8] = [0x6A09E667, 0xBB67AE85, 0x3C6EF372, 0xA54FF53A, 0x510E527F, 0x9B05688C, 0x1F83D9AB, 0x5BE0CD19];
const PERM: [usize; 16] = [2, 6, 3, 10, 7, 0, 4, 13, 1, 11, 12, 5, 9, 14, 15, 8];
const CHUNK_START: u32 = 1;
const CHUNK_END: u32 = 2;
const ROOT: u32 = 8;
const CONTEXT: u32 = 32;
const MATERIAL: u32 = 64;
const CHUNK: usize = 1024;

fn g(s: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize, x: u32, y: u32) {
    s[a] = s[a].wrapping_add(s[b]).wrapping_add(x);
    s[d] = (s[d] ^ s[a]).rotate_right(16);
    s[c] = s[c].wrapping_add(s[d]);
    s[b] = (s[b] ^ s[c]).rotate_right(12);
    s[a] = s[a].wrapping_add(s[b]).wrapping_add(y);
    s[d] = (s[d] ^ s[a]).rotate_right(8);
    s[c] = s[c].wrapping_add(s[d]);
    s[b] = (s[b] ^ s[c]).rotate_right(7);
}

fn compress(cv: &[u32; 8], block: &[u8; 64], len: u32, flags: u32) -> [u32; 16] {
    let mut m = [0u32; 16];
    for (i, w) in m.iter_mut().enumerate() {
        *w = u32::from_le_bytes([block[4 * i], block[4 * i + 1], block[4 * i + 2], block[4 * i + 3]]);
    }
    let mut s = [cv[0], cv[1], cv[2], cv[3], cv[4], cv[5], cv[6], cv[7], IV[0], IV[1], IV[2], IV[3], 0, 0, len, flags];
    for round in 0..7 {
        if round > 0 {
            let old = m;
            for (i, w) in m.iter_mut().enumerate() {
                *w = old[PERM[i]];
            }
        }
        g(&mut s, 0, 4, 8, 12, m[0], m[1]);
        g(&mut s, 1, 5, 9, 13, m[2], m[3]);
        g(&mut s, 2, 6, 10, 14, m[4], m[5]);
        g(&mut s, 3, 7, 11, 15, m[6], m[7]);
        g(&mut s, 0, 5, 10, 15, m[8], m[9]);
        g(&mut s, 1, 6, 11, 12, m[10], m[11]);
        g(&mut s, 2, 7, 8, 13, m[12], m[13]);
        g(&mut s, 3, 4, 9, 14, m[14], m[15]);
    }
    for i in 0..8 {
        s[i] ^= s[i + 8];
        s[i + 8] ^= cv[i];
    }
    s
}

fn one_chunk(key: &[u32; 8], input: &[u8], flags: u32) -> Option<[u8; 32]> {
    if input.len() > CHUNK {
        return None;
    }
    let blocks = input.len().div_ceil(64).max(1);
    let mut cv = *key;
    let mut out = [0u32; 16];
    for i in 0..blocks {
        let part = &input[(i * 64).min(input.len())..((i + 1) * 64).min(input.len())];
        let mut block = [0u8; 64];
        block[..part.len()].copy_from_slice(part);
        let last = i + 1 == blocks;
        let f = flags | if i == 0 { CHUNK_START } else { 0 } | if last { CHUNK_END | ROOT } else { 0 };
        out = compress(&cv, &block, part.len() as u32, f);
        cv.copy_from_slice(&out[..8]);
    }
    let mut bytes = [0u8; 32];
    for (i, w) in out[..8].iter().enumerate() {
        bytes[4 * i..4 * i + 4].copy_from_slice(&w.to_le_bytes());
    }
    Some(bytes)
}

pub fn derive_key(context: &str, material: &[u8]) -> Option<[u8; 32]> {
    let ck = one_chunk(&IV, context.as_bytes(), CONTEXT)?;
    let mut key = [0u32; 8];
    for (i, w) in key.iter_mut().enumerate() {
        *w = u32::from_le_bytes([ck[4 * i], ck[4 * i + 1], ck[4 * i + 2], ck[4 * i + 3]]);
    }
    one_chunk(&key, material, MATERIAL)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    #[test]
    fn matches_official_test_vectors() {
        let ctx = "BLAKE3 2019-12-27 16:29:52 test vectors context";
        let input = |n: usize| (0..n).map(|i| (i % 251) as u8).collect::<Vec<u8>>();
        for (n, want) in [
            (0, "2cc39783c223154fea8dfb7c1b1660f2ac2dcbd1c1de8277b0b0dd39b7e50d7d"),
            (1, "b3e2e340a117a499c6cf2398a19ee0d29cca2bb7404c73063382693bf66cb06c"),
            (63, "b6451e30b953c206e34644c6803724e9d2725e0893039cfc49584f991f451af3"),
            (64, "a5c4a7053fa86b64746d4bb688d06ad1f02a18fce9afd3e818fefaa7126bf73e"),
        ] {
            assert_eq!(hex(&derive_key(ctx, &input(n)).unwrap()), want, "длина {n}");
        }
        assert!(derive_key(ctx, &input(1025)).is_none());
    }
}
