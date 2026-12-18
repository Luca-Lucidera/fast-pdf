//! Cryptography for password-protected PDF files, written from scratch on `std`:
//! MD5, RC4, SHA-256/384/512, AES-128/256 in CBC mode, and the Standard security handler
//! (ISO 32000-1 §7.6 for revisions 2-4, Adobe Supplement / ISO 32000-2 §7.6 for revisions 5-6).

use std::sync::Arc;

use super::document::OpenError;
use super::object::{Dict, Obj};

// ===================================================================== MD5

const MD5_S: [u32; 64] = [
    7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10,
    15, 21, 6, 10, 15, 21,
];

const MD5_K: [u32; 64] = [
    0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613, 0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193, 0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340,
    0x265e5a51, 0xe9b6c7aa, 0xd62f105d, 0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed, 0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122, 0xfde5380c,
    0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa, 0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244, 0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92,
    0xffeff47d, 0x85845dd1, 0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb, 0xeb86d391,
];

/// Merkle–Damgård padding: `0x80`, zeros, then the bit length in `len_bytes` bytes.
fn md_pad(data: &[u8], block: usize, len_bytes: usize, big_endian: bool) -> Vec<u8> {
    let mut msg = Vec::with_capacity(data.len() + 2 * block);
    msg.extend_from_slice(data);
    msg.push(0x80);
    while msg.len() % block != block - len_bytes {
        msg.push(0);
    }
    let bits = (data.len() as u128) * 8;
    if big_endian {
        msg.extend_from_slice(&bits.to_be_bytes()[16 - len_bytes..]);
    } else {
        msg.extend_from_slice(&bits.to_le_bytes()[..len_bytes]);
    }
    msg
}

/// MD5 (RFC 1321).
pub fn md5(data: &[u8]) -> [u8; 16] {
    let mut st: [u32; 4] = [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476];
    for chunk in md_pad(data, 64, 8, false).chunks_exact(64) {
        let mut m = [0u32; 16];
        for (i, w) in chunk.chunks_exact(4).enumerate() {
            m[i] = u32::from_le_bytes([w[0], w[1], w[2], w[3]]);
        }
        let [mut a, mut b, mut c, mut d] = st;
        for i in 0..64 {
            let (f, g) = match i / 16 {
                0 => ((b & c) | (!b & d), i),
                1 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                2 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let tmp = d;
            d = c;
            c = b;
            b = b.wrapping_add(a.wrapping_add(f).wrapping_add(MD5_K[i]).wrapping_add(m[g]).rotate_left(MD5_S[i]));
            a = tmp;
        }
        st[0] = st[0].wrapping_add(a);
        st[1] = st[1].wrapping_add(b);
        st[2] = st[2].wrapping_add(c);
        st[3] = st[3].wrapping_add(d);
    }
    let mut out = [0u8; 16];
    for (i, w) in st.iter().enumerate() {
        out[4 * i..4 * i + 4].copy_from_slice(&w.to_le_bytes());
    }
    out
}

// ===================================================================== RC4

/// RC4 stream cipher (encryption and decryption are the same operation).
pub struct Rc4 {
    s: [u8; 256],
    i: u8,
    j: u8,
}

impl Rc4 {
    pub fn new(key: &[u8]) -> Rc4 {
        let mut s = [0u8; 256];
        for (i, v) in s.iter_mut().enumerate() {
            *v = i as u8;
        }
        if !key.is_empty() {
            let mut j = 0u8;
            for i in 0..256 {
                j = j.wrapping_add(s[i]).wrapping_add(key[i % key.len()]);
                s.swap(i, j as usize);
            }
        }
        Rc4 { s, i: 0, j: 0 }
    }

    pub fn apply(&mut self, data: &mut [u8]) {
        for b in data.iter_mut() {
            self.i = self.i.wrapping_add(1);
            self.j = self.j.wrapping_add(self.s[self.i as usize]);
            self.s.swap(self.i as usize, self.j as usize);
            let k = self.s[self.s[self.i as usize].wrapping_add(self.s[self.j as usize]) as usize];
            *b ^= k;
        }
    }
}

/// One-shot RC4 over a copy of `data`.
pub fn rc4(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut out = data.to_vec();
    Rc4::new(key).apply(&mut out);
    out
}

// =================================================================== SHA-2

/// Round constants of SHA-384/512 (FIPS 180-4). The upper 32 bits of the first 64 entries are
/// exactly the SHA-256 constants, so one table serves the whole family.
const SHA512_K: [u64; 80] = [
    0x428a2f98d728ae22, 0x7137449123ef65cd, 0xb5c0fbcfec4d3b2f, 0xe9b5dba58189dbbc, 0x3956c25bf348b538, 0x59f111f1b605d019, 0x923f82a4af194f9b, 0xab1c5ed5da6d8118, 0xd807aa98a3030242, 0x12835b0145706fbe,
    0x243185be4ee4b28c, 0x550c7dc3d5ffb4e2, 0x72be5d74f27b896f, 0x80deb1fe3b1696b1, 0x9bdc06a725c71235, 0xc19bf174cf692694, 0xe49b69c19ef14ad2, 0xefbe4786384f25e3, 0x0fc19dc68b8cd5b5, 0x240ca1cc77ac9c65,
    0x2de92c6f592b0275, 0x4a7484aa6ea6e483, 0x5cb0a9dcbd41fbd4, 0x76f988da831153b5, 0x983e5152ee66dfab, 0xa831c66d2db43210, 0xb00327c898fb213f, 0xbf597fc7beef0ee4, 0xc6e00bf33da88fc2, 0xd5a79147930aa725,
    0x06ca6351e003826f, 0x142929670a0e6e70, 0x27b70a8546d22ffc, 0x2e1b21385c26c926, 0x4d2c6dfc5ac42aed, 0x53380d139d95b3df, 0x650a73548baf63de, 0x766a0abb3c77b2a8, 0x81c2c92e47edaee6, 0x92722c851482353b,
    0xa2bfe8a14cf10364, 0xa81a664bbc423001, 0xc24b8b70d0f89791, 0xc76c51a30654be30, 0xd192e819d6ef5218, 0xd69906245565a910, 0xf40e35855771202a, 0x106aa07032bbd1b8, 0x19a4c116b8d2d0c8, 0x1e376c085141ab53,
    0x2748774cdf8eeb99, 0x34b0bcb5e19b48a8, 0x391c0cb3c5c95a63, 0x4ed8aa4ae3418acb, 0x5b9cca4f7763e373, 0x682e6ff3d6b2b8a3, 0x748f82ee5defb2fc, 0x78a5636f43172f60, 0x84c87814a1f0ab72, 0x8cc702081a6439ec,
    0x90befffa23631e28, 0xa4506cebde82bde9, 0xbef9a3f7b2c67915, 0xc67178f2e372532b, 0xca273eceea26619c, 0xd186b8c721c0c207, 0xeada7dd6cde0eb1e, 0xf57d4f7fee6ed178, 0x06f067aa72176fba, 0x0a637dc5a2c898a6,
    0x113f9804bef90dae, 0x1b710b35131c471b, 0x28db77f523047d84, 0x32caab7b40c72493, 0x3c9ebe0a15c9bebc, 0x431d67c49c100d4c, 0x4cc5d4becb3e42b6, 0x597f299cfc657e2a, 0x5fcb6fab3ad6faec, 0x6c44198c4a475817,
];

const SHA512_IV: [u64; 8] = [0x6a09e667f3bcc908, 0xbb67ae8584caa73b, 0x3c6ef372fe94f82b, 0xa54ff53a5f1d36f1, 0x510e527fade682d1, 0x9b05688c2b3e6c1f, 0x1f83d9abfb41bd6b, 0x5be0cd19137e2179];
const SHA384_IV: [u64; 8] = [0xcbbb9d5dc1059ed8, 0x629a292a367cd507, 0x9159015a3070dd17, 0x152fecd8f70e5939, 0x67332667ffc00b31, 0x8eb44a8768581511, 0xdb0c2e0d64f98fa7, 0x47b5481dbefa4fa4];

/// Streaming SHA-256 (FIPS 180-4) hasher.
pub struct Sha256 {
    h: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_len: u64,
}

impl Sha256 {
    pub fn new() -> Self {
        let mut h = [0u32; 8];
        for (i, v) in h.iter_mut().enumerate() {
            *v = (SHA512_IV[i] >> 32) as u32;
        }
        Self { h, buf: [0u8; 64], buf_len: 0, total_len: 0 }
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (i, b) in block.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let mut v = self.h;
        for i in 0..64 {
            let s1 = v[4].rotate_right(6) ^ v[4].rotate_right(11) ^ v[4].rotate_right(25);
            let ch = (v[4] & v[5]) ^ (!v[4] & v[6]);
            let t1 = v[7]
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add((SHA512_K[i] >> 32) as u32)
                .wrapping_add(w[i]);
            let s0 = v[0].rotate_right(2) ^ v[0].rotate_right(13) ^ v[0].rotate_right(22);
            let maj = (v[0] & v[1]) ^ (v[0] & v[2]) ^ (v[1] & v[2]);
            let t2 = s0.wrapping_add(maj);
            v = [t1.wrapping_add(t2), v[0], v[1], v[2], v[3].wrapping_add(t1), v[4], v[5], v[6]];
        }
        for i in 0..8 {
            self.h[i] = self.h[i].wrapping_add(v[i]);
        }
    }

    pub fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        for chunk in data.chunks_exact(64) {
            let block: &[u8; 64] = chunk.try_into().unwrap();
            self.compress(block);
        }
        let rem = data.chunks_exact(64).remainder();
        if !rem.is_empty() {
            self.buf[..rem.len()].copy_from_slice(rem);
            self.buf_len = rem.len();
        }
    }

    pub fn finalize(mut self) -> [u8; 32] {
        let bits = (self.total_len as u128) * 8;
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            self.buf[self.buf_len..].fill(0);
            let block = self.buf;
            self.compress(&block);
            self.buf_len = 0;
        }
        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&bits.to_be_bytes()[8..16]);
        let block = self.buf;
        self.compress(&block);
        let mut out = [0u8; 32];
        for (i, v) in self.h.iter().enumerate() {
            out[4 * i..4 * i + 4].copy_from_slice(&v.to_be_bytes());
        }
        out
    }
}

/// SHA-256 (FIPS 180-4).
pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize()
}

fn sha512_core(iv: [u64; 8], data: &[u8]) -> [u8; 64] {
    let mut h = iv;
    let mut w = [0u64; 80];
    for chunk in md_pad(data, 128, 16, true).chunks_exact(128) {
        for (i, b) in chunk.chunks_exact(8).enumerate() {
            w[i] = u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
        }
        for i in 16..80 {
            let s0 = w[i - 15].rotate_right(1) ^ w[i - 15].rotate_right(8) ^ (w[i - 15] >> 7);
            let s1 = w[i - 2].rotate_right(19) ^ w[i - 2].rotate_right(61) ^ (w[i - 2] >> 6);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let mut v = h;
        for i in 0..80 {
            let s1 = v[4].rotate_right(14) ^ v[4].rotate_right(18) ^ v[4].rotate_right(41);
            let ch = (v[4] & v[5]) ^ (!v[4] & v[6]);
            let t1 = v[7].wrapping_add(s1).wrapping_add(ch).wrapping_add(SHA512_K[i]).wrapping_add(w[i]);
            let s0 = v[0].rotate_right(28) ^ v[0].rotate_right(34) ^ v[0].rotate_right(39);
            let maj = (v[0] & v[1]) ^ (v[0] & v[2]) ^ (v[1] & v[2]);
            let t2 = s0.wrapping_add(maj);
            v = [t1.wrapping_add(t2), v[0], v[1], v[2], v[3].wrapping_add(t1), v[4], v[5], v[6]];
        }
        for i in 0..8 {
            h[i] = h[i].wrapping_add(v[i]);
        }
    }
    let mut out = [0u8; 64];
    for (i, v) in h.iter().enumerate() {
        out[8 * i..8 * i + 8].copy_from_slice(&v.to_be_bytes());
    }
    out
}

/// SHA-384 (FIPS 180-4).
pub fn sha384(data: &[u8]) -> [u8; 48] {
    let full = sha512_core(SHA384_IV, data);
    let mut out = [0u8; 48];
    out.copy_from_slice(&full[..48]);
    out
}

/// SHA-512 (FIPS 180-4).
pub fn sha512(data: &[u8]) -> [u8; 64] {
    sha512_core(SHA512_IV, data)
}

// ===================================================================== AES

const fn xtime(x: u8) -> u8 {
    (x << 1) ^ (if x & 0x80 != 0 { 0x1b } else { 0 })
}

const fn gmul(mut a: u8, mut b: u8) -> u8 {
    let mut p = 0u8;
    while b != 0 {
        if b & 1 != 0 {
            p ^= a;
        }
        a = xtime(a);
        b >>= 1;
    }
    p
}

/// The AES S-box, derived at compile time (multiplicative inverse in GF(2^8) + affine map).
const fn gen_sbox() -> [u8; 256] {
    let mut sbox = [0u8; 256];
    let (mut p, mut q) = (1u8, 1u8);
    loop {
        // p := p * 3, q := q / 3, so that q stays the inverse of p.
        p = p ^ xtime(p);
        q ^= q << 1;
        q ^= q << 2;
        q ^= q << 4;
        if q & 0x80 != 0 {
            q ^= 0x09;
        }
        sbox[p as usize] = q ^ q.rotate_left(1) ^ q.rotate_left(2) ^ q.rotate_left(3) ^ q.rotate_left(4) ^ 0x63;
        if p == 1 {
            break;
        }
    }
    sbox[0] = 0x63;
    sbox
}

const fn gen_inv_sbox() -> [u8; 256] {
    let s = gen_sbox();
    let mut inv = [0u8; 256];
    let mut i = 0;
    while i < 256 {
        inv[s[i] as usize] = i as u8;
        i += 1;
    }
    inv
}

/// Encryption T-table: SubBytes + MixColumns of one byte, as a big-endian column.
const fn gen_te() -> [u32; 256] {
    let s = gen_sbox();
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let v = s[i];
        t[i] = ((gmul(v, 2) as u32) << 24) | ((v as u32) << 16) | ((v as u32) << 8) | gmul(v, 3) as u32;
        i += 1;
    }
    t
}

/// Decryption T-table: InvSubBytes + InvMixColumns of one byte.
const fn gen_td() -> [u32; 256] {
    let s = gen_inv_sbox();
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let v = s[i];
        t[i] = ((gmul(v, 14) as u32) << 24) | ((gmul(v, 9) as u32) << 16) | ((gmul(v, 13) as u32) << 8) | gmul(v, 11) as u32;
        i += 1;
    }
    t
}

static SBOX: [u8; 256] = gen_sbox();
static INV_SBOX: [u8; 256] = gen_inv_sbox();
static TE: [u32; 256] = gen_te();
static TD: [u32; 256] = gen_td();

/// AES block cipher (FIPS 197) with a 128, 192 or 256-bit key.
pub struct Aes {
    enc: [u32; 60],
    dec: [u32; 60],
    rounds: usize,
}

#[inline(always)]
fn sub_word(w: u32) -> u32 {
    ((SBOX[(w >> 24) as usize] as u32) << 24) | ((SBOX[((w >> 16) & 0xff) as usize] as u32) << 16) | ((SBOX[((w >> 8) & 0xff) as usize] as u32) << 8) | SBOX[(w & 0xff) as usize] as u32
}

impl Aes {
    /// Expands `key`. Keys of an unexpected size are truncated or zero-padded to the nearest
    /// valid size, so that damaged files can never make the cipher panic.
    pub fn new(key: &[u8]) -> Aes {
        let nk = match key.len() {
            n if n >= 32 => 8,
            n if n >= 24 => 6,
            _ => 4,
        };
        let mut k = [0u8; 32];
        let n = key.len().min(nk * 4);
        k[..n].copy_from_slice(&key[..n]);
        let rounds = nk + 6;
        let mut enc = [0u32; 60];
        for i in 0..nk {
            enc[i] = u32::from_be_bytes([k[4 * i], k[4 * i + 1], k[4 * i + 2], k[4 * i + 3]]);
        }
        let mut rcon = 1u8;
        for i in nk..4 * (rounds + 1) {
            let mut t = enc[i - 1];
            if i % nk == 0 {
                t = sub_word(t.rotate_left(8)) ^ ((rcon as u32) << 24);
                rcon = xtime(rcon);
            } else if nk > 6 && i % nk == 4 {
                t = sub_word(t);
            }
            enc[i] = enc[i - nk] ^ t;
        }
        // Equivalent inverse cipher: reversed round keys, InvMixColumns on the inner ones.
        let mut dec = [0u32; 60];
        for r in 0..=rounds {
            for c in 0..4 {
                let v = enc[4 * (rounds - r) + c];
                dec[4 * r + c] = if r == 0 || r == rounds {
                    v
                } else {
                    TD[SBOX[(v >> 24) as usize] as usize]
                        ^ TD[SBOX[((v >> 16) & 0xff) as usize] as usize].rotate_right(8)
                        ^ TD[SBOX[((v >> 8) & 0xff) as usize] as usize].rotate_right(16)
                        ^ TD[SBOX[(v & 0xff) as usize] as usize].rotate_right(24)
                };
            }
        }
        Aes { enc, dec, rounds }
    }

    pub fn encrypt_block(&self, block: &mut [u8; 16]) {
        let rk = &self.enc;
        let mut s = [0u32; 4];
        for c in 0..4 {
            s[c] = u32::from_be_bytes([block[4 * c], block[4 * c + 1], block[4 * c + 2], block[4 * c + 3]]) ^ rk[c];
        }
        for r in 1..self.rounds {
            let mut t = [0u32; 4];
            for c in 0..4 {
                t[c] = TE[(s[c] >> 24) as usize]
                    ^ TE[((s[(c + 1) & 3] >> 16) & 0xff) as usize].rotate_right(8)
                    ^ TE[((s[(c + 2) & 3] >> 8) & 0xff) as usize].rotate_right(16)
                    ^ TE[(s[(c + 3) & 3] & 0xff) as usize].rotate_right(24)
                    ^ rk[4 * r + c];
            }
            s = t;
        }
        for c in 0..4 {
            let v = ((SBOX[(s[c] >> 24) as usize] as u32) << 24)
                | ((SBOX[((s[(c + 1) & 3] >> 16) & 0xff) as usize] as u32) << 16)
                | ((SBOX[((s[(c + 2) & 3] >> 8) & 0xff) as usize] as u32) << 8)
                | SBOX[(s[(c + 3) & 3] & 0xff) as usize] as u32;
            block[4 * c..4 * c + 4].copy_from_slice(&(v ^ rk[4 * self.rounds + c]).to_be_bytes());
        }
    }

    pub fn decrypt_block(&self, block: &mut [u8; 16]) {
        let rk = &self.dec;
        let mut s = [0u32; 4];
        for c in 0..4 {
            s[c] = u32::from_be_bytes([block[4 * c], block[4 * c + 1], block[4 * c + 2], block[4 * c + 3]]) ^ rk[c];
        }
        for r in 1..self.rounds {
            let mut t = [0u32; 4];
            for c in 0..4 {
                t[c] = TD[(s[c] >> 24) as usize]
                    ^ TD[((s[(c + 3) & 3] >> 16) & 0xff) as usize].rotate_right(8)
                    ^ TD[((s[(c + 2) & 3] >> 8) & 0xff) as usize].rotate_right(16)
                    ^ TD[(s[(c + 1) & 3] & 0xff) as usize].rotate_right(24)
                    ^ rk[4 * r + c];
            }
            s = t;
        }
        for c in 0..4 {
            let v = ((INV_SBOX[(s[c] >> 24) as usize] as u32) << 24)
                | ((INV_SBOX[((s[(c + 3) & 3] >> 16) & 0xff) as usize] as u32) << 16)
                | ((INV_SBOX[((s[(c + 2) & 3] >> 8) & 0xff) as usize] as u32) << 8)
                | INV_SBOX[(s[(c + 1) & 3] & 0xff) as usize] as u32;
            block[4 * c..4 * c + 4].copy_from_slice(&(v ^ rk[4 * self.rounds + c]).to_be_bytes());
        }
    }
}

/// Appends PKCS#7 padding up to the next 16-byte boundary (always 1..=16 bytes).
pub fn pkcs7_pad(data: &mut Vec<u8>) {
    let n = 16 - data.len() % 16;
    data.resize(data.len() + n, n as u8);
}

/// Removes PKCS#7 padding. Invalid padding (damaged file) leaves the data untouched.
pub fn pkcs7_unpad(data: &mut Vec<u8>) -> bool {
    let Some(&n) = data.last() else { return false };
    let n = n as usize;
    if n == 0 || n > 16 || n > data.len() || data[data.len() - n..].iter().any(|&b| b as usize != n) {
        return false;
    }
    data.truncate(data.len() - n);
    true
}

/// AES-CBC encryption. With `pad` the plaintext gets PKCS#7 padding; without it only whole
/// blocks are processed (the callers pass block-aligned data). The IV is not prepended.
pub fn aes_cbc_encrypt(key: &[u8], iv: &[u8; 16], data: &[u8], pad: bool) -> Vec<u8> {
    let aes = Aes::new(key);
    let mut out = Vec::with_capacity(data.len() + 16);
    out.extend_from_slice(data);
    if pad {
        pkcs7_pad(&mut out);
    } else {
        out.truncate(out.len() / 16 * 16);
    }
    let mut prev = *iv;
    for chunk in out.chunks_exact_mut(16) {
        let mut b = [0u8; 16];
        for i in 0..16 {
            b[i] = chunk[i] ^ prev[i];
        }
        aes.encrypt_block(&mut b);
        chunk.copy_from_slice(&b);
        prev = b;
    }
    out
}

/// AES-CBC decryption of whole blocks (a trailing partial block is ignored); `unpad` strips
/// the PKCS#7 padding.
pub fn aes_cbc_decrypt(key: &[u8], iv: &[u8; 16], data: &[u8], unpad: bool) -> Vec<u8> {
    let aes = Aes::new(key);
    let mut out = data[..data.len() / 16 * 16].to_vec();
    let mut prev = *iv;
    for chunk in out.chunks_exact_mut(16) {
        let mut b = [0u8; 16];
        b.copy_from_slice(chunk);
        let cipher = b;
        aes.decrypt_block(&mut b);
        for i in 0..16 {
            chunk[i] = b[i] ^ prev[i];
        }
        prev = cipher;
    }
    if unpad {
        pkcs7_unpad(&mut out);
    }
    out
}

// ============================================= Standard security handler

/// Password padding string of Algorithm 2 (ISO 32000-1 §7.6.3.3).
const PAD: [u8; 32] = [
    0x28, 0xBF, 0x4E, 0x5E, 0x4E, 0x75, 0x8A, 0x41, 0x64, 0x00, 0x4E, 0x56, 0xFF, 0xFA, 0x01, 0x08, 0x2E, 0x2E, 0x00, 0xB6, 0xD0, 0x68, 0x3E, 0x80, 0x2F, 0x0C, 0xA9, 0xFE, 0x64, 0x53, 0x69, 0x7A,
];

/// How the bytes of a string or stream are protected.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Cipher {
    /// Not encrypted (`/Identity` crypt filter or `/CFM /None`).
    Identity,
    /// RC4 with a per-object key (`/CFM /V2` and every V < 4 document).
    Rc4,
    /// AES-128-CBC with a per-object key (`/CFM /AESV2`).
    AesV2,
    /// AES-256-CBC with the file key (`/CFM /AESV3`).
    AesV3,
}

/// Encryption scheme of a newly protected document.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Scheme {
    /// V=5, R=6: AES-256-CBC (ISO 32000-2).
    Aes256,
    /// V=4, R=4: AES-128-CBC through crypt filters (PDF 1.6).
    Aes128,
    /// V=2, R=3: RC4 with a 128-bit key (legacy; only produced by the test-suite).
    #[cfg(test)]
    Rc4_128,
    /// V=1, R=2: RC4 with a 40-bit key (legacy; only produced by the test-suite).
    #[cfg(test)]
    Rc4_40,
}

/// An authenticated Standard security handler: the file key plus the crypt-filter setup.
pub struct SecurityHandler {
    pub version: i64,
    pub revision: i64,
    key: Vec<u8>,
    /// Default cipher of streams (`/StmF`).
    pub stream_cipher: Cipher,
    /// Cipher of strings (`/StrF`).
    pub string_cipher: Cipher,
    /// Named crypt filters of `/CF`, for streams with an explicit `/Crypt` filter.
    named: Vec<(Arc<str>, Cipher)>,
    pub encrypt_metadata: bool,
    /// The `/P` permission flags.
    pub permissions: i32,
    /// True when the supplied password was the owner password.
    pub owner_authenticated: bool,
}

/// Maps one Unicode scalar to its ISO 32000-2 Table D.2 `PDFDocEncoding` byte.
fn pdf_doc_byte(c: char) -> Option<u8> {
    let u = c as u32;
    match u {
        0x0000..=0x0017 | 0x0020..=0x007E | 0x00A1..=0x00AC | 0x00AE..=0x00FF => Some(u as u8),
        0x02D8 => Some(0x18), // BREVE
        0x02C7 => Some(0x19), // CARON
        0x02C6 => Some(0x1A), // MODIFIER LETTER CIRCUMFLEX ACCENT
        0x02D9 => Some(0x1B), // DOT ABOVE
        0x02DD => Some(0x1C), // DOUBLE ACUTE ACCENT
        0x02DB => Some(0x1D), // OGONEK
        0x02DA => Some(0x1E), // RING ABOVE
        0x02DC => Some(0x1F), // SMALL TILDE
        0x2022 => Some(0x80), // BULLET
        0x2020 => Some(0x81), // DAGGER
        0x2021 => Some(0x82), // DOUBLE DAGGER
        0x2026 => Some(0x83), // HORIZONTAL ELLIPSIS
        0x2014 => Some(0x84), // EM DASH
        0x2013 => Some(0x85), // EN DASH
        0x0192 => Some(0x86), // LATIN SMALL LETTER F WITH HOOK
        0x2044 => Some(0x87), // FRACTION SLASH
        0x2039 => Some(0x88), // SINGLE LEFT-POINTING ANGLE QUOTATION MARK
        0x203A => Some(0x89), // SINGLE RIGHT-POINTING ANGLE QUOTATION MARK
        0x2212 => Some(0x8A), // MINUS SIGN
        0x2030 => Some(0x8B), // PER MILLE SIGN
        0x201E => Some(0x8C), // DOUBLE LOW-9 QUOTATION MARK
        0x201C => Some(0x8D), // LEFT DOUBLE QUOTATION MARK
        0x201D => Some(0x8E), // RIGHT DOUBLE QUOTATION MARK
        0x2018 => Some(0x8F), // LEFT SINGLE QUOTATION MARK
        0x2019 => Some(0x90), // RIGHT SINGLE QUOTATION MARK
        0x201A => Some(0x91), // SINGLE LOW-9 QUOTATION MARK
        0x2122 => Some(0x92), // TRADE MARK SIGN
        0xFB01 => Some(0x93), // LATIN SMALL LIGATURE FI
        0xFB02 => Some(0x94), // LATIN SMALL LIGATURE FL
        0x0141 => Some(0x95), // LATIN CAPITAL LETTER L WITH STROKE
        0x0152 => Some(0x96), // LATIN CAPITAL LIGATURE OE
        0x0160 => Some(0x97), // LATIN CAPITAL LETTER S WITH CARON
        0x0178 => Some(0x98), // LATIN CAPITAL LETTER Y WITH DIAERESIS
        0x017D => Some(0x99), // LATIN CAPITAL LETTER Z WITH CARON
        0x0131 => Some(0x9A), // LATIN SMALL LETTER DOTLESS I
        0x0142 => Some(0x9B), // LATIN SMALL LETTER L WITH STROKE
        0x0153 => Some(0x9C), // LATIN SMALL LIGATURE OE
        0x0161 => Some(0x9D), // LATIN SMALL LETTER S WITH CARON
        0x017E => Some(0x9E), // LATIN SMALL LETTER Z WITH CARON
        0x20AC => Some(0xA0), // EURO SIGN
        _ => None,
    }
}

/// Password bytes for revisions 2-4: ISO 32000-2 `PDFDocEncoding` first (used on export and as
/// primary read candidate), with Latin-1 and UTF-8 fallbacks for non-conforming writers.
fn legacy_passwords(pw: &str) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    if let Some(pdf_doc) = pw.chars().map(pdf_doc_byte).collect::<Option<Vec<u8>>>() {
        out.push(pdf_doc);
    }
    if pw.chars().all(|c| (c as u32) < 256) {
        let latin: Vec<u8> = pw.chars().map(|c| c as u32 as u8).collect();
        if !out.contains(&latin) {
            out.push(latin);
        }
    }
    let utf8 = pw.as_bytes().to_vec();
    if !out.contains(&utf8) {
        out.push(utf8);
    }
    out
}

/// RFC 4013 §2.3 / RFC 3454 prohibited output code points (C.1.2, C.2.1, C.2.2, C.3-C.9).
fn is_saslprep_prohibited(c: char) -> bool {
    let u = c as u32;
    matches!(
        u,
        // C.1.2: non-ASCII space characters
        0x00A0 | 0x1680 | 0x2000..=0x200B | 0x202F | 0x205F | 0x3000
        // C.2.1: ASCII control characters
        | 0x0000..=0x001F | 0x007F
        // C.2.2: Non-ASCII control characters
        | 0x0080..=0x009F | 0x06DD | 0x070F | 0x180E | 0x200C..=0x200D
        | 0x2028..=0x2029 | 0x2060..=0x2063 | 0x206A..=0x206F | 0xFEFF
        | 0xFFF9..=0xFFFC | 0x1D173..=0x1D17A
        // C.3: Private use
        | 0xE000..=0xF8FF | 0xF0000..=0xFFFFD | 0x100000..=0x10FFFD
        // C.4: Non-character code points (plus xxFFFE/xxFFFF below)
        | 0xFDD0..=0xFDEF
        // C.6: Inappropriate for plain text
        | 0xFFF9..=0xFFFD
        // C.7: Inappropriate for canonical representation
        | 0x2FF0..=0x2FFB
        // C.8: Change display properties or deprecated
        | 0x0340..=0x0341 | 0x200E..=0x200F | 0x202A..=0x202E
        // C.9: Tagging characters
        | 0xE0001 | 0xE0020..=0xE007F
    ) || (u & 0xFFFE) == 0xFFFE
}

/// RFC 3454 Table A.1: Unassigned code points in Unicode 3.2 (excluding surrogates and non-characters).
const RFC3454_A1: &[(u32, u32)] = &[
    (0x0221, 0x0221), (0x0234, 0x024F), (0x02AE, 0x02AF), (0x02EF, 0x02FF), (0x0350, 0x035F), (0x0370, 0x0373),
    (0x0376, 0x0379), (0x037B, 0x037D), (0x037F, 0x0383), (0x038B, 0x038B), (0x038D, 0x038D), (0x03A2, 0x03A2),
    (0x03CF, 0x03CF), (0x03F7, 0x03FF), (0x0487, 0x0487), (0x04CF, 0x04CF), (0x04F6, 0x04F7), (0x04FA, 0x04FF),
    (0x0510, 0x0530), (0x0557, 0x0558), (0x0560, 0x0560), (0x0588, 0x0588), (0x058B, 0x0590), (0x05A2, 0x05A2),
    (0x05BA, 0x05BA), (0x05C5, 0x05CF), (0x05EB, 0x05EF), (0x05F5, 0x060B), (0x060D, 0x061A), (0x061C, 0x061E),
    (0x0620, 0x0620), (0x063B, 0x063F), (0x0656, 0x065F), (0x06EE, 0x06EF), (0x06FF, 0x06FF), (0x070E, 0x070E),
    (0x072D, 0x072F), (0x074B, 0x077F), (0x07B2, 0x0900), (0x0904, 0x0904), (0x093A, 0x093B), (0x094E, 0x094F),
    (0x0955, 0x0957), (0x0971, 0x0980), (0x0984, 0x0984), (0x098D, 0x098E), (0x0991, 0x0992), (0x09A9, 0x09A9),
    (0x09B1, 0x09B1), (0x09B3, 0x09B5), (0x09BA, 0x09BB), (0x09BD, 0x09BD), (0x09C5, 0x09C6), (0x09C9, 0x09CA),
    (0x09CE, 0x09D6), (0x09D8, 0x09DB), (0x09DE, 0x09DE), (0x09E4, 0x09E5), (0x09FB, 0x0A01), (0x0A03, 0x0A04),
    (0x0A0B, 0x0A0E), (0x0A11, 0x0A12), (0x0A29, 0x0A29), (0x0A31, 0x0A31), (0x0A34, 0x0A34), (0x0A37, 0x0A37),
    (0x0A3A, 0x0A3B), (0x0A3D, 0x0A3D), (0x0A43, 0x0A46), (0x0A49, 0x0A4A), (0x0A4E, 0x0A58), (0x0A5D, 0x0A5D),
    (0x0A5F, 0x0A65), (0x0A75, 0x0A80), (0x0A84, 0x0A84), (0x0A8C, 0x0A8C), (0x0A8E, 0x0A8E), (0x0A92, 0x0A92),
    (0x0AA9, 0x0AA9), (0x0AB1, 0x0AB1), (0x0AB4, 0x0AB4), (0x0ABA, 0x0ABB), (0x0AC6, 0x0AC6), (0x0ACA, 0x0ACA),
    (0x0ACE, 0x0ACF), (0x0AD1, 0x0ADF), (0x0AE1, 0x0AE5), (0x0AF0, 0x0B00), (0x0B04, 0x0B04), (0x0B0D, 0x0B0E),
    (0x0B11, 0x0B12), (0x0B29, 0x0B29), (0x0B31, 0x0B31), (0x0B34, 0x0B35), (0x0B3A, 0x0B3B), (0x0B44, 0x0B46),
    (0x0B49, 0x0B4A), (0x0B4E, 0x0B55), (0x0B58, 0x0B5B), (0x0B5E, 0x0B5E), (0x0B62, 0x0B65), (0x0B71, 0x0B81),
    (0x0B84, 0x0B84), (0x0B8B, 0x0B8D), (0x0B91, 0x0B91), (0x0B96, 0x0B98), (0x0B9B, 0x0B9B), (0x0B9D, 0x0B9D),
    (0x0BA0, 0x0BA2), (0x0BA5, 0x0BA7), (0x0BAB, 0x0BAD), (0x0BB6, 0x0BB6), (0x0BBA, 0x0BBD), (0x0BC3, 0x0BC5),
    (0x0BC9, 0x0BC9), (0x0BCE, 0x0BD6), (0x0BD8, 0x0BE6), (0x0BF3, 0x0C00), (0x0C04, 0x0C04), (0x0C0D, 0x0C0D),
    (0x0C11, 0x0C11), (0x0C29, 0x0C29), (0x0C34, 0x0C34), (0x0C3A, 0x0C3D), (0x0C45, 0x0C45), (0x0C49, 0x0C49),
    (0x0C4E, 0x0C54), (0x0C57, 0x0C5F), (0x0C62, 0x0C65), (0x0C70, 0x0C81), (0x0C84, 0x0C84), (0x0C8D, 0x0C8D),
    (0x0C91, 0x0C91), (0x0CA9, 0x0CA9), (0x0CB4, 0x0CB4), (0x0CBA, 0x0CBD), (0x0CC5, 0x0CC5), (0x0CC9, 0x0CC9),
    (0x0CCE, 0x0CD4), (0x0CD7, 0x0CDD), (0x0CDF, 0x0CDF), (0x0CE2, 0x0CE5), (0x0CF0, 0x0D01), (0x0D04, 0x0D04),
    (0x0D0D, 0x0D0D), (0x0D11, 0x0D11), (0x0D29, 0x0D29), (0x0D3A, 0x0D3D), (0x0D44, 0x0D45), (0x0D49, 0x0D49),
    (0x0D4E, 0x0D56), (0x0D58, 0x0D5F), (0x0D62, 0x0D65), (0x0D70, 0x0D81), (0x0D84, 0x0D84), (0x0D97, 0x0D99),
    (0x0DB2, 0x0DB2), (0x0DBC, 0x0DBC), (0x0DBE, 0x0DBF), (0x0DC7, 0x0DC9), (0x0DCB, 0x0DCE), (0x0DD5, 0x0DD5),
    (0x0DD7, 0x0DD7), (0x0DE0, 0x0DF1), (0x0DF5, 0x0E00), (0x0E3B, 0x0E3E), (0x0E5C, 0x0E80), (0x0E83, 0x0E83),
    (0x0E85, 0x0E86), (0x0E89, 0x0E89), (0x0E8B, 0x0E8C), (0x0E8E, 0x0E93), (0x0E98, 0x0E98), (0x0EA0, 0x0EA0),
    (0x0EA4, 0x0EA4), (0x0EA6, 0x0EA6), (0x0EA8, 0x0EA9), (0x0EAC, 0x0EAC), (0x0EBA, 0x0EBA), (0x0EBE, 0x0EBF),
    (0x0EC5, 0x0EC5), (0x0EC7, 0x0EC7), (0x0ECE, 0x0ECF), (0x0EDA, 0x0EDB), (0x0EDE, 0x0EFF), (0x0F48, 0x0F48),
    (0x0F6B, 0x0F70), (0x0F8C, 0x0F8F), (0x0F98, 0x0F98), (0x0FBD, 0x0FBD), (0x0FCD, 0x0FCE), (0x0FD0, 0x0FFF),
    (0x1022, 0x1022), (0x1028, 0x1028), (0x102B, 0x102B), (0x1033, 0x1035), (0x103A, 0x103F), (0x105A, 0x109F),
    (0x10C6, 0x10CF), (0x10F9, 0x10FA), (0x10FC, 0x10FF), (0x115A, 0x115E), (0x11A3, 0x11A7), (0x11FA, 0x11FF),
    (0x1207, 0x1207), (0x1247, 0x1247), (0x1249, 0x1249), (0x124E, 0x124F), (0x1257, 0x1257), (0x1259, 0x1259),
    (0x125E, 0x125F), (0x1287, 0x1287), (0x1289, 0x1289), (0x128E, 0x128F), (0x12AF, 0x12AF), (0x12B1, 0x12B1),
    (0x12B6, 0x12B7), (0x12BF, 0x12BF), (0x12C1, 0x12C1), (0x12C6, 0x12C7), (0x12CF, 0x12CF), (0x12D7, 0x12D7),
    (0x12EF, 0x12EF), (0x130F, 0x130F), (0x1311, 0x1311), (0x1316, 0x1317), (0x131F, 0x131F), (0x1347, 0x1347),
    (0x135B, 0x1360), (0x137D, 0x139F), (0x13F5, 0x1400), (0x1677, 0x167F), (0x169D, 0x169F), (0x16F1, 0x16FF),
    (0x170D, 0x170D), (0x1715, 0x171F), (0x1737, 0x173F), (0x1754, 0x175F), (0x176D, 0x176D), (0x1771, 0x1771),
    (0x1774, 0x177F), (0x17DD, 0x17DF), (0x17EA, 0x17FF), (0x180F, 0x180F), (0x181A, 0x181F), (0x1878, 0x187F),
    (0x18AA, 0x1DFF), (0x1E9C, 0x1E9F), (0x1EFA, 0x1EFF), (0x1F16, 0x1F17), (0x1F1E, 0x1F1F), (0x1F46, 0x1F47),
    (0x1F4E, 0x1F4F), (0x1F58, 0x1F58), (0x1F5A, 0x1F5A), (0x1F5C, 0x1F5C), (0x1F5E, 0x1F5E), (0x1F7E, 0x1F7F),
    (0x1FB5, 0x1FB5), (0x1FC5, 0x1FC5), (0x1FD4, 0x1FD5), (0x1FDC, 0x1FDC), (0x1FF0, 0x1FF1), (0x1FF5, 0x1FF5),
    (0x1FFF, 0x1FFF), (0x2053, 0x2056), (0x2058, 0x205E), (0x2064, 0x2069), (0x2072, 0x2073), (0x208F, 0x209F),
    (0x20B2, 0x20CF), (0x20EB, 0x20FF), (0x213B, 0x213C), (0x214C, 0x2152), (0x2184, 0x218F), (0x23CF, 0x23FF),
    (0x2427, 0x243F), (0x244B, 0x245F), (0x24FF, 0x24FF), (0x2614, 0x2615), (0x2618, 0x2618), (0x267E, 0x267F),
    (0x268A, 0x2700), (0x2705, 0x2705), (0x270A, 0x270B), (0x2728, 0x2728), (0x274C, 0x274C), (0x274E, 0x274E),
    (0x2753, 0x2755), (0x2757, 0x2757), (0x275F, 0x2760), (0x2795, 0x2797), (0x27B0, 0x27B0), (0x27BF, 0x27CF),
    (0x27EC, 0x27EF), (0x2B00, 0x2E7F), (0x2E9A, 0x2E9A), (0x2EF4, 0x2EFF), (0x2FD6, 0x2FEF), (0x2FFC, 0x2FFF),
    (0x3040, 0x3040), (0x3097, 0x3098), (0x3100, 0x3104), (0x312D, 0x3130), (0x318F, 0x318F), (0x31B8, 0x31EF),
    (0x321D, 0x321F), (0x3244, 0x3250), (0x327C, 0x327E), (0x32CC, 0x32CF), (0x32FF, 0x32FF), (0x3377, 0x337A),
    (0x33DE, 0x33DF), (0x33FF, 0x33FF), (0x4DB6, 0x4DFF), (0x9FA6, 0x9FFF), (0xA48D, 0xA48F), (0xA4C7, 0xABFF),
    (0xD7A4, 0xD7FF), (0xFA2E, 0xFA2F), (0xFA6B, 0xFAFF), (0xFB07, 0xFB12), (0xFB18, 0xFB1C), (0xFB37, 0xFB37),
    (0xFB3D, 0xFB3D), (0xFB3F, 0xFB3F), (0xFB42, 0xFB42), (0xFB45, 0xFB45), (0xFBB2, 0xFBD2), (0xFD40, 0xFD4F),
    (0xFD90, 0xFD91), (0xFDC8, 0xFDCF), (0xFDFD, 0xFDFF), (0xFE10, 0xFE1F), (0xFE24, 0xFE2F), (0xFE47, 0xFE48),
    (0xFE53, 0xFE53), (0xFE67, 0xFE67), (0xFE6C, 0xFE6F), (0xFE75, 0xFE75), (0xFEFD, 0xFEFE), (0xFF00, 0xFF00),
    (0xFFBF, 0xFFC1), (0xFFC8, 0xFFC9), (0xFFD0, 0xFFD1), (0xFFD8, 0xFFD9), (0xFFDD, 0xFFDF), (0xFFE7, 0xFFE7),
    (0xFFEF, 0xFFF8), (0x10000, 0x102FF), (0x1031F, 0x1031F), (0x10324, 0x1032F), (0x1034B, 0x103FF), (0x10426, 0x10427),
    (0x1044E, 0x1CFFF), (0x1D0F6, 0x1D0FF), (0x1D127, 0x1D129), (0x1D1DE, 0x1D3FF), (0x1D455, 0x1D455), (0x1D49D, 0x1D49D),
    (0x1D4A0, 0x1D4A1), (0x1D4A3, 0x1D4A4), (0x1D4A7, 0x1D4A8), (0x1D4AD, 0x1D4AD), (0x1D4BA, 0x1D4BA), (0x1D4BC, 0x1D4BC),
    (0x1D4C1, 0x1D4C1), (0x1D4C4, 0x1D4C4), (0x1D506, 0x1D506), (0x1D50B, 0x1D50C), (0x1D515, 0x1D515), (0x1D51D, 0x1D51D),
    (0x1D53A, 0x1D53A), (0x1D53F, 0x1D53F), (0x1D545, 0x1D545), (0x1D547, 0x1D549), (0x1D551, 0x1D551), (0x1D6A4, 0x1D6A7),
    (0x1D7CA, 0x1D7CD), (0x1D800, 0x1FFFD), (0x2A6D7, 0x2F7FF), (0x2FA1E, 0x2FFFD), (0x30000, 0x3FFFD), (0x40000, 0x4FFFD),
    (0x50000, 0x5FFFD), (0x60000, 0x6FFFD), (0x70000, 0x7FFFD), (0x80000, 0x8FFFD), (0x90000, 0x9FFFD), (0xA0000, 0xAFFFD),
    (0xB0000, 0xBFFFD), (0xC0000, 0xCFFFD), (0xD0000, 0xDFFFD), (0xE0000, 0xE0000), (0xE0002, 0xE001F), (0xE0080, 0xEFFFD),
];

/// RFC 3454 Table D.1: Characters with bidirectional property "R" or "AL" (Unicode 3.2).
const RFC3454_D1: &[(u32, u32)] = &[
    (0x05BE, 0x05BE), (0x05C0, 0x05C0), (0x05C3, 0x05C3), (0x05D0, 0x05EA), (0x05F0, 0x05F4), (0x061B, 0x061B),
    (0x061F, 0x061F), (0x0621, 0x063A), (0x0640, 0x064A), (0x066D, 0x066F), (0x0671, 0x06D5), (0x06DD, 0x06DD),
    (0x06E5, 0x06E6), (0x06FA, 0x06FE), (0x0700, 0x070D), (0x0710, 0x0710), (0x0712, 0x072C), (0x0780, 0x07A5),
    (0x07B1, 0x07B1), (0x200F, 0x200F), (0xFB1D, 0xFB1D), (0xFB1F, 0xFB28), (0xFB2A, 0xFB36), (0xFB38, 0xFB3C),
    (0xFB3E, 0xFB3E), (0xFB40, 0xFB41), (0xFB43, 0xFB44), (0xFB46, 0xFBB1), (0xFBD3, 0xFD3D), (0xFD50, 0xFD8F),
    (0xFD92, 0xFDC7), (0xFDF0, 0xFDFC), (0xFE70, 0xFE74), (0xFE76, 0xFEFC),
];

/// RFC 3454 Table D.2: Characters with bidirectional property "L" (Unicode 3.2).
const RFC3454_D2: &[(u32, u32)] = &[
    (0x0041, 0x005A), (0x0061, 0x007A), (0x00AA, 0x00AA), (0x00B5, 0x00B5), (0x00BA, 0x00BA), (0x00C0, 0x00D6),
    (0x00D8, 0x00F6), (0x00F8, 0x0220), (0x0222, 0x0233), (0x0250, 0x02AD), (0x02B0, 0x02B8), (0x02BB, 0x02C1),
    (0x02D0, 0x02D1), (0x02E0, 0x02E4), (0x02EE, 0x02EE), (0x037A, 0x037A), (0x0386, 0x0386), (0x0388, 0x038A),
    (0x038C, 0x038C), (0x038E, 0x03A1), (0x03A3, 0x03CE), (0x03D0, 0x03F5), (0x0400, 0x0482), (0x048A, 0x04CE),
    (0x04D0, 0x04F5), (0x04F8, 0x04F9), (0x0500, 0x050F), (0x0531, 0x0556), (0x0559, 0x055F), (0x0561, 0x0587),
    (0x0589, 0x0589), (0x0903, 0x0903), (0x0905, 0x0939), (0x093D, 0x0940), (0x0949, 0x094C), (0x0950, 0x0950),
    (0x0958, 0x0961), (0x0964, 0x0970), (0x0982, 0x0983), (0x0985, 0x098C), (0x098F, 0x0990), (0x0993, 0x09A8),
    (0x09AA, 0x09B0), (0x09B2, 0x09B2), (0x09B6, 0x09B9), (0x09BE, 0x09C0), (0x09C7, 0x09C8), (0x09CB, 0x09CC),
    (0x09D7, 0x09D7), (0x09DC, 0x09DD), (0x09DF, 0x09E1), (0x09E6, 0x09F1), (0x09F4, 0x09FA), (0x0A05, 0x0A0A),
    (0x0A0F, 0x0A10), (0x0A13, 0x0A28), (0x0A2A, 0x0A30), (0x0A32, 0x0A33), (0x0A35, 0x0A36), (0x0A38, 0x0A39),
    (0x0A3E, 0x0A40), (0x0A59, 0x0A5C), (0x0A5E, 0x0A5E), (0x0A66, 0x0A6F), (0x0A72, 0x0A74), (0x0A83, 0x0A83),
    (0x0A85, 0x0A8B), (0x0A8D, 0x0A8D), (0x0A8F, 0x0A91), (0x0A93, 0x0AA8), (0x0AAA, 0x0AB0), (0x0AB2, 0x0AB3),
    (0x0AB5, 0x0AB9), (0x0ABD, 0x0AC0), (0x0AC9, 0x0AC9), (0x0ACB, 0x0ACC), (0x0AD0, 0x0AD0), (0x0AE0, 0x0AE0),
    (0x0AE6, 0x0AEF), (0x0B02, 0x0B03), (0x0B05, 0x0B0C), (0x0B0F, 0x0B10), (0x0B13, 0x0B28), (0x0B2A, 0x0B30),
    (0x0B32, 0x0B33), (0x0B36, 0x0B39), (0x0B3D, 0x0B3E), (0x0B40, 0x0B40), (0x0B47, 0x0B48), (0x0B4B, 0x0B4C),
    (0x0B57, 0x0B57), (0x0B5C, 0x0B5D), (0x0B5F, 0x0B61), (0x0B66, 0x0B70), (0x0B83, 0x0B83), (0x0B85, 0x0B8A),
    (0x0B8E, 0x0B90), (0x0B92, 0x0B95), (0x0B99, 0x0B9A), (0x0B9C, 0x0B9C), (0x0B9E, 0x0B9F), (0x0BA3, 0x0BA4),
    (0x0BA8, 0x0BAA), (0x0BAE, 0x0BB5), (0x0BB7, 0x0BB9), (0x0BBE, 0x0BBF), (0x0BC1, 0x0BC2), (0x0BC6, 0x0BC8),
    (0x0BCA, 0x0BCC), (0x0BD7, 0x0BD7), (0x0BE7, 0x0BF2), (0x0C01, 0x0C03), (0x0C05, 0x0C0C), (0x0C0E, 0x0C10),
    (0x0C12, 0x0C28), (0x0C2A, 0x0C33), (0x0C35, 0x0C39), (0x0C41, 0x0C44), (0x0C60, 0x0C61), (0x0C66, 0x0C6F),
    (0x0C82, 0x0C83), (0x0C85, 0x0C8C), (0x0C8E, 0x0C90), (0x0C92, 0x0CA8), (0x0CAA, 0x0CB3), (0x0CB5, 0x0CB9),
    (0x0CBE, 0x0CBE), (0x0CC0, 0x0CC4), (0x0CC7, 0x0CC8), (0x0CCA, 0x0CCB), (0x0CD5, 0x0CD6), (0x0CDE, 0x0CDE),
    (0x0CE0, 0x0CE1), (0x0CE6, 0x0CEF), (0x0D02, 0x0D03), (0x0D05, 0x0D0C), (0x0D0E, 0x0D10), (0x0D12, 0x0D28),
    (0x0D2A, 0x0D39), (0x0D3E, 0x0D40), (0x0D46, 0x0D48), (0x0D4A, 0x0D4C), (0x0D57, 0x0D57), (0x0D60, 0x0D61),
    (0x0D66, 0x0D6F), (0x0D82, 0x0D83), (0x0D85, 0x0D96), (0x0D9A, 0x0DB1), (0x0DB3, 0x0DBB), (0x0DBD, 0x0DBD),
    (0x0DC0, 0x0DC6), (0x0DCF, 0x0DD1), (0x0DD8, 0x0DDF), (0x0DF2, 0x0DF4), (0x0E01, 0x0E30), (0x0E32, 0x0E33),
    (0x0E40, 0x0E46), (0x0E4F, 0x0E5B), (0x0E81, 0x0E82), (0x0E84, 0x0E84), (0x0E87, 0x0E88), (0x0E8A, 0x0E8A),
    (0x0E8D, 0x0E8D), (0x0E94, 0x0E97), (0x0E99, 0x0E9F), (0x0EA1, 0x0EA3), (0x0EA5, 0x0EA5), (0x0EA7, 0x0EA7),
    (0x0EAA, 0x0EAB), (0x0EAD, 0x0EB0), (0x0EB2, 0x0EB3), (0x0EBD, 0x0EBD), (0x0EC0, 0x0EC4), (0x0EC6, 0x0EC6),
    (0x0ED0, 0x0ED9), (0x0EDC, 0x0EDD), (0x0F00, 0x0F17), (0x0F1A, 0x0F34), (0x0F36, 0x0F36), (0x0F38, 0x0F38),
    (0x0F3E, 0x0F47), (0x0F49, 0x0F6A), (0x0F7F, 0x0F7F), (0x0F85, 0x0F85), (0x0F88, 0x0F8B), (0x0FBE, 0x0FC5),
    (0x0FC7, 0x0FCC), (0x0FCF, 0x0FCF), (0x1000, 0x1021), (0x1023, 0x1027), (0x1029, 0x102A), (0x102C, 0x102C),
    (0x1031, 0x1031), (0x1038, 0x1038), (0x1040, 0x1057), (0x10A0, 0x10C5), (0x10D0, 0x10F8), (0x10FB, 0x10FB),
    (0x1100, 0x1159), (0x115F, 0x11A2), (0x11A8, 0x11F9), (0x1200, 0x1206), (0x1208, 0x1246), (0x1248, 0x1248),
    (0x124A, 0x124D), (0x1250, 0x1256), (0x1258, 0x1258), (0x125A, 0x125D), (0x1260, 0x1286), (0x1288, 0x1288),
    (0x128A, 0x128D), (0x1290, 0x12AE), (0x12B0, 0x12B0), (0x12B2, 0x12B5), (0x12B8, 0x12BE), (0x12C0, 0x12C0),
    (0x12C2, 0x12C5), (0x12C8, 0x12CE), (0x12D0, 0x12D6), (0x12D8, 0x12EE), (0x12F0, 0x130E), (0x1310, 0x1310),
    (0x1312, 0x1315), (0x1318, 0x131E), (0x1320, 0x1346), (0x1348, 0x135A), (0x1361, 0x137C), (0x13A0, 0x13F4),
    (0x1401, 0x1676), (0x1681, 0x169A), (0x16A0, 0x16F0), (0x1700, 0x170C), (0x170E, 0x1711), (0x1720, 0x1731),
    (0x1735, 0x1736), (0x1740, 0x1751), (0x1760, 0x176C), (0x176E, 0x1770), (0x1780, 0x17B6), (0x17BE, 0x17C5),
    (0x17C7, 0x17C8), (0x17D4, 0x17DA), (0x17DC, 0x17DC), (0x17E0, 0x17E9), (0x1810, 0x1819), (0x1820, 0x1877),
    (0x1880, 0x18A8), (0x1E00, 0x1E9B), (0x1EA0, 0x1EF9), (0x1F00, 0x1F15), (0x1F18, 0x1F1D), (0x1F20, 0x1F45),
    (0x1F48, 0x1F4D), (0x1F50, 0x1F57), (0x1F59, 0x1F59), (0x1F5B, 0x1F5B), (0x1F5D, 0x1F5D), (0x1F5F, 0x1F7D),
    (0x1F80, 0x1FB4), (0x1FB6, 0x1FBC), (0x1FBE, 0x1FBE), (0x1FC2, 0x1FC4), (0x1FC6, 0x1FCC), (0x1FD0, 0x1FD3),
    (0x1FD6, 0x1FDB), (0x1FE0, 0x1FEC), (0x1FF2, 0x1FF4), (0x1FF6, 0x1FFC), (0x200E, 0x200E), (0x2071, 0x2071),
    (0x207F, 0x207F), (0x2102, 0x2102), (0x2107, 0x2107), (0x210A, 0x2113), (0x2115, 0x2115), (0x2119, 0x211D),
    (0x2124, 0x2124), (0x2126, 0x2126), (0x2128, 0x2128), (0x212A, 0x212D), (0x212F, 0x2131), (0x2133, 0x2139),
    (0x213D, 0x213F), (0x2145, 0x2149), (0x2160, 0x2183), (0x2336, 0x237A), (0x2395, 0x2395), (0x249C, 0x24E9),
    (0x3005, 0x3007), (0x3021, 0x3029), (0x3031, 0x3035), (0x3038, 0x303C), (0x3041, 0x3096), (0x309D, 0x309F),
    (0x30A1, 0x30FA), (0x30FC, 0x30FF), (0x3105, 0x312C), (0x3131, 0x318E), (0x3190, 0x31B7), (0x31F0, 0x321C),
    (0x3220, 0x3243), (0x3260, 0x327B), (0x327F, 0x32B0), (0x32C0, 0x32CB), (0x32D0, 0x32FE), (0x3300, 0x3376),
    (0x337B, 0x33DD), (0x33E0, 0x33FE), (0x3400, 0x4DB5), (0x4E00, 0x9FA5), (0xA000, 0xA48C), (0xAC00, 0xD7A3),
    (0xE000, 0xFA2D), (0xFA30, 0xFA6A), (0xFB00, 0xFB06), (0xFB13, 0xFB17), (0xFF21, 0xFF3A), (0xFF41, 0xFF5A),
    (0xFF66, 0xFFBE), (0xFFC2, 0xFFC7), (0xFFCA, 0xFFCF), (0xFFD2, 0xFFD7), (0xFFDA, 0xFFDC), (0x10300, 0x1031E),
    (0x10320, 0x10323), (0x10330, 0x1034A), (0x10400, 0x10425), (0x10428, 0x1044D), (0x1D000, 0x1D0F5), (0x1D100, 0x1D126),
    (0x1D12A, 0x1D166), (0x1D16A, 0x1D172), (0x1D183, 0x1D184), (0x1D18C, 0x1D1A9), (0x1D1AE, 0x1D1DD), (0x1D400, 0x1D454),
    (0x1D456, 0x1D49C), (0x1D49E, 0x1D49F), (0x1D4A2, 0x1D4A2), (0x1D4A5, 0x1D4A6), (0x1D4A9, 0x1D4AC), (0x1D4AE, 0x1D4B9),
    (0x1D4BB, 0x1D4BB), (0x1D4BD, 0x1D4C0), (0x1D4C2, 0x1D4C3), (0x1D4C5, 0x1D505), (0x1D507, 0x1D50A), (0x1D50D, 0x1D514),
    (0x1D516, 0x1D51C), (0x1D51E, 0x1D539), (0x1D53B, 0x1D53E), (0x1D540, 0x1D544), (0x1D546, 0x1D546), (0x1D54A, 0x1D550),
    (0x1D552, 0x1D6A3), (0x1D6A8, 0x1D7C9), (0x20000, 0x2A6D6), (0x2F800, 0x2FA1D), (0xF0000, 0xFFFFD), (0x100000, 0x10FFFD),
];

fn in_ranges(table: &[(u32, u32)], cp: u32) -> bool {
    table
        .binary_search_by(|&(lo, hi)| {
            if cp < lo {
                std::cmp::Ordering::Greater
            } else if cp > hi {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .is_ok()
}

/// Full RFC 4013 SASLprep (Unicode 3.2):
/// - RFC 3454 Table B.1 deletion & Table C.1.2 non-ASCII space -> ASCII space
/// - Exact Unicode 3.2 NFKC (five Corrigendum #4 code points pre-mapped + Win32 `NormalizeString(KC)`,
///   leaving Table A.1 unassigned code points untouched when `allow_unassigned` is true and rejecting
///   them when `allow_unassigned` is false per RFC 3454 §7)
/// - RFC 4013 §2.3 prohibited output checks (C.1.2, C.2.1, C.2.2, C.3-C.9)
/// - Exact RFC 3454 §6 bidirectional checks using Table D.1 (`RandALCat`) and Table D.2 (`LCat`).
pub fn saslprep(pw: &str, allow_unassigned: bool) -> Result<String, String> {
    let mut normalized = String::with_capacity(pw.len());
    let mut run = String::new();
    let flush = |run: &mut String, out: &mut String| -> Result<(), String> {
        if !run.is_empty() {
            use unicode_normalization::UnicodeNormalization;
            let norm: String = run.nfkc().collect();
            out.push_str(&norm);
            run.clear();
        }
        Ok(())
    };
    for c in pw.chars() {
        match c {
            // RFC 3454 Table B.1: commonly mapped to nothing.
            '\u{00AD}'
            | '\u{034F}'
            | '\u{1806}'
            | '\u{180B}'..='\u{180D}'
            | '\u{200B}'..='\u{200D}'
            | '\u{2060}'
            | '\u{FE00}'..='\u{FE0F}'
            | '\u{FEFF}' => {}
            // RFC 3454 Table C.1.2: non-ASCII spaces mapped to ASCII SPACE.
            '\u{00A0}' | '\u{1680}' | '\u{2000}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}' => run.push(' '),
            // Unicode 3.2 Corrigendum #4: the 5 code points whose NFKC target changed in Unicode 4.0.1+.
            '\u{2F868}' => run.push('\u{2136A}'),
            '\u{2F874}' => run.push('\u{5F33}'),
            '\u{2F91F}' => run.push('\u{43AB}'),
            '\u{2F95F}' => run.push('\u{7AAE}'),
            '\u{2F9BF}' => run.push('\u{4D57}'),
            _ if in_ranges(RFC3454_A1, c as u32) => {
                if !allow_unassigned {
                    return Err("la password contiene caratteri non supportati da SASLprep (Unicode 3.2)".into());
                }
                flush(&mut run, &mut normalized)?;
                normalized.push(c);
            }
            _ => run.push(c),
        }
    }
    flush(&mut run, &mut normalized)?;

    let mut has_randal = false;
    let mut has_l = false;
    let mut first_randal = None;
    let mut last_randal = false;
    for c in normalized.chars() {
        let u = c as u32;
        if is_saslprep_prohibited(c) || (!allow_unassigned && in_ranges(RFC3454_A1, u)) {
            return Err("la password contiene caratteri non consentiti da SASLprep".into());
        }
        let is_r = in_ranges(RFC3454_D1, u);
        let is_l = !is_r && in_ranges(RFC3454_D2, u);
        if first_randal.is_none() {
            first_randal = Some(is_r);
        }
        last_randal = is_r;
        has_randal |= is_r;
        has_l |= is_l;
    }
    if has_randal {
        if has_l {
            return Err("la password mescola caratteri RTL e LTR (non consentito da SASLprep)".into());
        }
        if first_randal != Some(true) || !last_randal {
            return Err("una password con caratteri RTL deve iniziare e terminare con un carattere RTL (SASLprep)".into());
        }
    }
    Ok(normalized)
}

/// Prepares one password for export under `scheme`, enforcing ISO 32000-2 rules:
/// - Intentionally empty passwords (`""`) remain empty.
/// - Legacy revisions require every character to be representable in `PDFDocEncoding`.
/// - AES-256 R6 applies full RFC 4013 SASLprep (stored string: rejects Table A.1 unassigned code
///   points) and rejects nonempty passwords that normalize to empty.
pub fn prepare_export_password(scheme: Scheme, pw: &str) -> Result<Vec<u8>, String> {
    if pw.is_empty() {
        return Ok(Vec::new());
    }
    if scheme == Scheme::Aes256 {
        let prepped = saslprep(pw, false)?;
        if prepped.is_empty() {
            return Err("la password non contiene caratteri validi dopo la normalizzazione".into());
        }
        let mut bytes = prepped.into_bytes();
        bytes.truncate(127);
        Ok(bytes)
    } else {
        pw.chars()
            .map(pdf_doc_byte)
            .collect::<Option<Vec<u8>>>()
            .ok_or_else(|| "la password contiene caratteri non supportati da AES-128 (usa AES-256)".into())
    }
}

/// Password bytes for revisions 5-6 on read: Unicode 3.2 SASLprep (query mode) first, then a
/// modern-Unicode NFKC read-only fallback (for files exported by writers using newer Unicode
/// NFKC tables, e.g. `pin\u{1D2C}` -> `pinA`), then raw UTF-8 and Latin-1 fallbacks.
fn modern_passwords(pw: &str) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let push_trunc = |out: &mut Vec<Vec<u8>>, mut b: Vec<u8>| {
        b.truncate(127);
        if !out.contains(&b) {
            out.push(b);
        }
    };
    if let Ok(prepped) = saslprep(pw, true) {
        push_trunc(&mut out, prepped.into_bytes());
    }
    // Read-only fallback: map RFC 3454 B.1 / C.1.2 and apply OS modern NFKC directly.
    let mapped: String = pw
        .chars()
        .filter_map(|c| match c {
            '\u{00AD}'
            | '\u{034F}'
            | '\u{1806}'
            | '\u{180B}'..='\u{180D}'
            | '\u{200B}'..='\u{200D}'
            | '\u{2060}'
            | '\u{FE00}'..='\u{FE0F}'
            | '\u{FEFF}' => None,
            '\u{00A0}' | '\u{1680}' | '\u{2000}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}' => Some(' '),
            _ => Some(c),
        })
        .collect();
    {
        use unicode_normalization::UnicodeNormalization;
        let modern_nfkc: String = mapped.nfkc().collect();
        push_trunc(&mut out, modern_nfkc.into_bytes());
    }
    push_trunc(&mut out, pw.as_bytes().to_vec());
    if pw.chars().all(|c| (c as u32) < 256) {
        push_trunc(&mut out, pw.chars().map(|c| c as u32 as u8).collect());
    }
    out
}

fn pad_password(pw: &[u8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    let n = pw.len().min(32);
    out[..n].copy_from_slice(&pw[..n]);
    out[n..].copy_from_slice(&PAD[..32 - n]);
    out
}

/// Copies up to 32 bytes of `s`, zero-padding short (damaged) values.
fn fit32(s: &[u8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    let n = s.len().min(32);
    out[..n].copy_from_slice(&s[..n]);
    out
}

/// Algorithm 2: the file encryption key of revisions 2-4.
fn legacy_file_key(padded: &[u8; 32], o: &[u8; 32], p: i32, id0: &[u8], r: i64, key_len: usize, encrypt_metadata: bool) -> Vec<u8> {
    let mut buf = Vec::with_capacity(72 + id0.len());
    buf.extend_from_slice(padded);
    buf.extend_from_slice(o);
    buf.extend_from_slice(&(p as u32).to_le_bytes());
    buf.extend_from_slice(id0);
    if r >= 4 && !encrypt_metadata {
        buf.extend_from_slice(&[0xff; 4]);
    }
    let mut h = md5(&buf);
    if r >= 3 {
        for _ in 0..50 {
            h = md5(&h[..key_len]);
        }
    }
    h[..key_len].to_vec()
}

/// Algorithms 4 and 5: the `/U` value (32 bytes; only the first 16 are significant for R >= 3).
fn legacy_user_value(key: &[u8], id0: &[u8], r: i64) -> [u8; 32] {
    let mut out = [0u8; 32];
    if r == 2 {
        out.copy_from_slice(&rc4(key, &PAD));
    } else {
        let mut buf = PAD.to_vec();
        buf.extend_from_slice(id0);
        let mut x = md5(&buf).to_vec();
        for i in 0..20u8 {
            let k: Vec<u8> = key.iter().map(|b| b ^ i).collect();
            Rc4::new(&k).apply(&mut x);
        }
        out[..16].copy_from_slice(&x);
    }
    out
}

/// Steps a-d of Algorithm 3: the RC4 key derived from the owner password.
fn legacy_owner_key(padded: &[u8; 32], r: i64, key_len: usize) -> Vec<u8> {
    let mut h = md5(padded);
    if r >= 3 {
        for _ in 0..50 {
            h = md5(&h);
        }
    }
    h[..key_len].to_vec()
}

/// Algorithm 3: the `/O` value.
fn legacy_owner_value(owner_padded: &[u8; 32], user_padded: &[u8; 32], r: i64, key_len: usize) -> [u8; 32] {
    let okey = legacy_owner_key(owner_padded, r, key_len);
    let mut o = *user_padded;
    let passes = if r >= 3 { 20u8 } else { 1 };
    for i in 0..passes {
        let k: Vec<u8> = okey.iter().map(|b| b ^ i).collect();
        Rc4::new(&k).apply(&mut o);
    }
    o
}

fn legacy_user_matches(key: &[u8], u: &[u8], id0: &[u8], r: i64) -> bool {
    let expect = legacy_user_value(key, id0, r);
    let n = if r == 2 { 32 } else { 16 };
    u.len() >= n && u[..n] == expect[..n]
}

/// Algorithms 6 and 7: authenticates `pw` as user or owner password. Returns the file key and
/// whether it was the owner password.
#[allow(clippy::too_many_arguments)]
fn legacy_authenticate(pw: &str, o: &[u8], u: &[u8], p: i32, id0: &[u8], r: i64, key_len: usize, encrypt_metadata: bool) -> Option<(Vec<u8>, bool)> {
    let o32 = fit32(o);
    for cand in legacy_passwords(pw) {
        let padded = pad_password(&cand);
        let key = legacy_file_key(&padded, &o32, p, id0, r, key_len, encrypt_metadata);
        if legacy_user_matches(&key, u, id0, r) {
            return Some((key, false));
        }
        // Owner password: recover the (padded) user password from /O, then proceed as above.
        let okey = legacy_owner_key(&padded, r, key_len);
        let mut user = o32;
        let passes = if r >= 3 { 20u8 } else { 1 };
        for i in (0..passes).rev() {
            let k: Vec<u8> = okey.iter().map(|b| b ^ i).collect();
            Rc4::new(&k).apply(&mut user);
        }
        let key = legacy_file_key(&user, &o32, p, id0, r, key_len, encrypt_metadata);
        if legacy_user_matches(&key, u, id0, r) {
            return Some((key, true));
        }
    }
    None
}

/// Algorithm 2.B (ISO 32000-2 §7.6.4.3.4): the hardened hash of revision 6.
fn hash_2b(pw: &[u8], salt: &[u8], udata: &[u8]) -> [u8; 32] {
    let mut k: Vec<u8> = sha256(&[pw, salt, udata].concat()).to_vec();
    let mut round = 0u32;
    loop {
        let mut unit = Vec::with_capacity(pw.len() + k.len() + udata.len());
        unit.extend_from_slice(pw);
        unit.extend_from_slice(&k);
        unit.extend_from_slice(udata);
        let k1 = unit.repeat(64);
        let mut iv = [0u8; 16];
        iv.copy_from_slice(&k[16..32]);
        let e = aes_cbc_encrypt(&k[..16], &iv, &k1, false);
        // The first 16 bytes as a big-endian number modulo 3 (256 ≡ 1 mod 3: a byte sum).
        k = match e[..16].iter().map(|&b| b as u32).sum::<u32>() % 3 {
            0 => sha256(&e).to_vec(),
            1 => sha384(&e).to_vec(),
            _ => sha512(&e).to_vec(),
        };
        round += 1;
        if round >= 64 && e.last().copied().unwrap_or(0) as u32 <= round - 32 {
            break;
        }
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&k[..32]);
    out
}

/// Hash of revisions 5 (plain SHA-256) and 6 (Algorithm 2.B).
fn modern_hash(r: i64, pw: &[u8], salt: &[u8], udata: &[u8]) -> [u8; 32] {
    if r == 5 {
        sha256(&[pw, salt, udata].concat())
    } else {
        hash_2b(pw, salt, udata)
    }
}

/// Algorithms 2.A, 11 and 12: authenticates `pw` against `/U` and `/O` of revisions 5-6 and
/// unwraps the file key from `/UE` or `/OE`.
fn modern_authenticate(pw: &str, o: &[u8], u: &[u8], oe: &[u8], ue: &[u8], r: i64) -> Option<(Vec<u8>, bool)> {
    let zero = [0u8; 16];
    for cand in modern_passwords(pw) {
        if modern_hash(r, &cand, &u[32..40], &[]) == u[..32] {
            let ik = modern_hash(r, &cand, &u[40..48], &[]);
            return Some((aes_cbc_decrypt(&ik, &zero, &ue[..32], false), false));
        }
        if modern_hash(r, &cand, &o[32..40], &u[..48]) == o[..32] {
            let ik = modern_hash(r, &cand, &o[40..48], &u[..48]);
            return Some((aes_cbc_decrypt(&ik, &zero, &oe[..32], false), true));
        }
    }
    None
}

fn name(n: &str) -> Obj {
    Obj::Name(Arc::from(n))
}

fn bytes(b: &[u8]) -> Obj {
    Obj::Str(Arc::from(b))
}

fn dict(entries: Vec<(&str, Obj)>) -> Dict {
    Dict(entries.into_iter().map(|(k, v)| (Arc::from(k), v)).collect())
}

impl SecurityHandler {
    /// Reads an `/Encrypt` dictionary and authenticates `password` (the empty password when
    /// `None`), first as the user password and then as the owner password.
    ///
    /// `id0` is the first element of the trailer `/ID`; `resolve` follows indirect references
    /// (without decrypting anything: strings of the `/Encrypt` dictionary are never encrypted).
    pub fn open(enc: &Dict, id0: &[u8], password: Option<&str>, resolve: &dyn Fn(&Obj) -> Obj) -> Result<SecurityHandler, OpenError> {
        let get = |d: &Dict, k: &str| d.get(k).map(resolve).unwrap_or(Obj::Null);
        let filter = get(enc, "Filter");
        if filter.as_name() != Some("Standard") {
            return Err(OpenError::UnsupportedEncryption(format!("gestore di sicurezza /{}", filter.as_name().unwrap_or("?"))));
        }
        let v = get(enc, "V").as_int().unwrap_or(0);
        let r = get(enc, "R").as_int().unwrap_or(0);
        if !matches!(v, 1 | 2 | 4 | 5) || !(2..=6).contains(&r) || (v == 5) != (r >= 5) {
            return Err(OpenError::UnsupportedEncryption(format!("gestore Standard V={v} R={r}")));
        }
        let string = |k: &str| -> Result<Vec<u8>, OpenError> { get(enc, k).as_str().map(|s| s.to_vec()).ok_or_else(|| OpenError::Other(format!("dizionario /Encrypt non valido: manca /{k}"))) };
        let (o, u) = (string("O")?, string("U")?);
        let mut permissions = get(enc, "P").as_int().unwrap_or(-1) as i32;
        let mut encrypt_metadata = get(enc, "EncryptMetadata").as_bool().unwrap_or(true);

        // Crypt filters (V >= 4); older documents use RC4 for everything.
        let (mut stream_cipher, mut string_cipher) = (Cipher::Rc4, Cipher::Rc4);
        let mut named: Vec<(Arc<str>, Cipher)> = Vec::new();
        if v >= 4 {
            if let Some(cf) = get(enc, "CF").as_dict() {
                for (key, val) in &cf.0 {
                    let entry = resolve(val);
                    let Some(d) = entry.as_dict() else { continue };
                    let cfm = get(d, "CFM");
                    let cipher = match cfm.as_name() {
                        None | Some("None") => Cipher::Identity,
                        Some("V2") => Cipher::Rc4,
                        Some("AESV2") => Cipher::AesV2,
                        Some("AESV3") if v == 5 => Cipher::AesV3,
                        Some(other) => return Err(OpenError::UnsupportedEncryption(format!("filtro di cifratura /{other}"))),
                    };
                    named.push((key.clone(), cipher));
                }
            }
            let pick = |k: &str| match get(enc, k).as_name() {
                None | Some("Identity") => Cipher::Identity,
                Some(n) => named.iter().find(|(k, _)| &**k == n).map(|(_, c)| *c).unwrap_or(Cipher::Identity),
            };
            stream_cipher = pick("StmF");
            string_cipher = pick("StrF");
        }

        // File key length in bytes. V=4 always uses 128-bit keys, whatever /Length says.
        let key_len = match v {
            1 => 5,
            4 => 16,
            5 => 32,
            _ => {
                let mut bits = get(enc, "Length").as_int().unwrap_or(40);
                if (5..=16).contains(&bits) {
                    bits *= 8; // some writers store bytes
                }
                ((bits / 8).clamp(5, 16)) as usize
            }
        };

        let pw = password.unwrap_or("");
        let found = if r >= 5 {
            let (oe, ue) = (string("OE")?, string("UE")?);
            if o.len() < 48 || u.len() < 48 || oe.len() < 32 || ue.len() < 32 {
                return Err(OpenError::Other("dizionario /Encrypt non valido: valori /O /U /OE /UE troppo corti".into()));
            }
            modern_authenticate(pw, &o, &u, &oe, &ue, r)
        } else {
            legacy_authenticate(pw, &o, &u, permissions, id0, r, key_len, encrypt_metadata)
        };
        let Some((key, owner_authenticated)) = found else {
            return Err(if password.is_none() { OpenError::PasswordRequired } else { OpenError::WrongPassword });
        };

        // Algorithm 13: /Perms carries an authenticated copy of /P and /EncryptMetadata.
        if r >= 5 {
            if let Some(perms) = get(enc, "Perms").as_str().filter(|p| p.len() >= 16) {
                let mut b = [0u8; 16];
                b.copy_from_slice(&perms[..16]);
                Aes::new(&key).decrypt_block(&mut b);
                if &b[9..12] == b"adb" {
                    permissions = i32::from_le_bytes([b[0], b[1], b[2], b[3]]);
                    encrypt_metadata = b[8] != b'F';
                }
            }
        }
        Ok(SecurityHandler { version: v, revision: r, key, stream_cipher, string_cipher, named, encrypt_metadata, permissions, owner_authenticated })
    }

    /// Creates the security handler of a new document together with its `/Encrypt` dictionary
    /// (Algorithms 3-5 for [`Scheme::Aes128`], Algorithms 8-10 for [`Scheme::Aes256`]).
    ///
    /// `id0` is the first `/ID` element the file will carry and `rng` a cryptographically
    /// secure random source.
    pub fn create(scheme: Scheme, user_password: &str, owner_password: &str, permissions: i32, id0: &[u8], rng: &mut dyn FnMut(&mut [u8])) -> Result<(SecurityHandler, Dict), String> {
        let upw = prepare_export_password(scheme, user_password)?;
        let opw = prepare_export_password(scheme, owner_password)?;
        if scheme == Scheme::Aes256 {
            let mut key = [0u8; 32];
            rng(&mut key);
            let mut salts = [0u8; 32];
            rng(&mut salts);
            let (uvs, uks, ovs, oks) = (&salts[..8], &salts[8..16], &salts[16..24], &salts[24..]);
            let zero = [0u8; 16];
            // Algorithm 8: /U and /UE.
            let mut u = hash_2b(&upw, uvs, &[]).to_vec();
            u.extend_from_slice(uvs);
            u.extend_from_slice(uks);
            let ue = aes_cbc_encrypt(&hash_2b(&upw, uks, &[]), &zero, &key, false);
            // Algorithm 9: /O and /OE (salted with the complete /U).
            let mut o = hash_2b(&opw, ovs, &u).to_vec();
            o.extend_from_slice(ovs);
            o.extend_from_slice(oks);
            let oe = aes_cbc_encrypt(&hash_2b(&opw, oks, &u), &zero, &key, false);
            // Algorithm 10: /Perms.
            let mut perms = [0u8; 16];
            perms[..4].copy_from_slice(&permissions.to_le_bytes());
            perms[4..8].copy_from_slice(&[0xff; 4]);
            perms[8] = b'T';
            perms[9..12].copy_from_slice(b"adb");
            rng(&mut perms[12..]);
            Aes::new(&key).encrypt_block(&mut perms);
            let cf = dict(vec![("StdCF", Obj::Dict(Arc::new(dict(vec![("Type", name("CryptFilter")), ("AuthEvent", name("DocOpen")), ("CFM", name("AESV3")), ("Length", Obj::Int(32))]))))]);
            let d = dict(vec![
                ("Filter", name("Standard")),
                ("V", Obj::Int(5)),
                ("R", Obj::Int(6)),
                ("Length", Obj::Int(256)),
                ("CF", Obj::Dict(Arc::new(cf))),
                ("StmF", name("StdCF")),
                ("StrF", name("StdCF")),
                ("O", bytes(&o)),
                ("U", bytes(&u)),
                ("OE", bytes(&oe)),
                ("UE", bytes(&ue)),
                ("P", Obj::Int(permissions as i64)),
                ("Perms", bytes(&perms)),
            ]);
            let named = vec![(Arc::from("StdCF"), Cipher::AesV3)];
            let h = SecurityHandler { version: 5, revision: 6, key: key.to_vec(), stream_cipher: Cipher::AesV3, string_cipher: Cipher::AesV3, named, encrypt_metadata: true, permissions, owner_authenticated: true };
            return Ok((h, d));
        }

        let (v, r, key_len, cipher): (i64, i64, usize, Cipher) = match scheme {
            #[cfg(test)]
            Scheme::Rc4_40 => (1, 2, 5, Cipher::Rc4),
            #[cfg(test)]
            Scheme::Rc4_128 => (2, 3, 16, Cipher::Rc4),
            _ => (4, 4, 16, Cipher::AesV2),
        };
        let upad = pad_password(&upw);
        let opad = pad_password(&opw);
        let o = legacy_owner_value(&opad, &upad, r, key_len);
        let key = legacy_file_key(&upad, &o, permissions, id0, r, key_len, true);
        let u = legacy_user_value(&key, id0, r);
        let mut entries = vec![("Filter", name("Standard")), ("V", Obj::Int(v)), ("R", Obj::Int(r))];
        if v >= 2 {
            entries.push(("Length", Obj::Int(key_len as i64 * 8)));
        }
        let mut named = Vec::new();
        if v == 4 {
            let cf = dict(vec![("StdCF", Obj::Dict(Arc::new(dict(vec![("Type", name("CryptFilter")), ("AuthEvent", name("DocOpen")), ("CFM", name("AESV2")), ("Length", Obj::Int(16))]))))]);
            entries.push(("CF", Obj::Dict(Arc::new(cf))));
            entries.push(("StmF", name("StdCF")));
            entries.push(("StrF", name("StdCF")));
            named.push((Arc::from("StdCF"), cipher));
        }
        entries.push(("O", bytes(&o)));
        entries.push(("U", bytes(&u)));
        entries.push(("P", Obj::Int(permissions as i64)));
        let h = SecurityHandler { version: v, revision: r, key, stream_cipher: cipher, string_cipher: cipher, named, encrypt_metadata: true, permissions, owner_authenticated: true };
        Ok((h, dict(entries)))
    }

    /// Cipher of a named crypt filter (`/Crypt` filter with `/DecodeParms << /Name ... >>`).
    pub fn named_cipher(&self, name: &str) -> Cipher {
        if name == "Identity" {
            return Cipher::Identity;
        }
        self.named.iter().find(|(k, _)| &**k == name).map(|(_, c)| *c).unwrap_or(Cipher::Identity)
    }

    /// Algorithm 1: the key of one indirect object (the file key itself for AES-256).
    fn object_key(&self, cipher: Cipher, num: u32, gen: u16) -> Vec<u8> {
        if cipher == Cipher::AesV3 {
            return self.key.clone();
        }
        let mut buf = Vec::with_capacity(self.key.len() + 9);
        buf.extend_from_slice(&self.key);
        buf.extend_from_slice(&num.to_le_bytes()[..3]);
        buf.extend_from_slice(&gen.to_le_bytes());
        if cipher == Cipher::AesV2 {
            buf.extend_from_slice(b"sAlT");
        }
        md5(&buf)[..(self.key.len() + 5).min(16)].to_vec()
    }

    /// Decrypts a string or the raw bytes of a stream belonging to object `num gen`.
    pub fn decrypt(&self, cipher: Cipher, num: u32, gen: u16, data: &[u8]) -> Vec<u8> {
        match cipher {
            Cipher::Identity => data.to_vec(),
            Cipher::Rc4 => rc4(&self.object_key(cipher, num, gen), data),
            Cipher::AesV2 | Cipher::AesV3 => {
                // The first block is the initialisation vector.
                if data.len() < 32 {
                    return Vec::new();
                }
                let mut iv = [0u8; 16];
                iv.copy_from_slice(&data[..16]);
                aes_cbc_decrypt(&self.object_key(cipher, num, gen), &iv, &data[16..], true)
            }
        }
    }

    /// Encrypts a string or the raw bytes of a stream belonging to object `num gen`. For the
    /// AES ciphers `iv` must be fresh random data; it is stored in front of the ciphertext.
    pub fn encrypt(&self, cipher: Cipher, num: u32, gen: u16, data: &[u8], iv: &[u8; 16]) -> Vec<u8> {
        match cipher {
            Cipher::Identity => data.to_vec(),
            Cipher::Rc4 => rc4(&self.object_key(cipher, num, gen), data),
            Cipher::AesV2 | Cipher::AesV3 => {
                let mut out = Vec::with_capacity(data.len() + 32);
                out.extend_from_slice(iv);
                out.extend_from_slice(&aes_cbc_encrypt(&self.object_key(cipher, num, gen), iv, data, true));
                out
            }
        }
    }

    /// Human-readable name of the protection, e.g. `AES-256 (V5 R6)`.
    pub fn describe(&self) -> String {
        let algo = match (self.stream_cipher, self.string_cipher) {
            (Cipher::AesV3, _) | (_, Cipher::AesV3) => "AES-256".to_string(),
            (Cipher::AesV2, _) | (_, Cipher::AesV2) => "AES-128".to_string(),
            (Cipher::Rc4, _) | (_, Cipher::Rc4) => format!("RC4 {} bit", self.key.len() * 8),
            _ => "nessuna (Identity)".to_string(),
        };
        format!("{algo} (V{} R{})", self.version, self.revision)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        let s: Vec<u8> = s.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
        s.chunks(2).map(|p| u8::from_str_radix(std::str::from_utf8(p).unwrap(), 16).unwrap()).collect()
    }

    fn to_hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    #[test]
    fn md5_rfc1321_test_suite() {
        let cases: [(&str, &str); 7] = [
            ("", "d41d8cd98f00b204e9800998ecf8427e"),
            ("a", "0cc175b9c0f1b6a831c399e269772661"),
            ("abc", "900150983cd24fb0d6963f7d28e17f72"),
            ("message digest", "f96b697d7cb7938d525a2f31aaf161d0"),
            ("abcdefghijklmnopqrstuvwxyz", "c3fcd3d76192e4007dfb496cca67e13b"),
            ("ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789", "d174ab98d277d9f5a5611c2c9f419d9f"),
            ("12345678901234567890123456789012345678901234567890123456789012345678901234567890", "57edf4a22be3c955ac49da2e2107b67a"),
        ];
        for (input, expect) in cases {
            assert_eq!(to_hex(&md5(input.as_bytes())), expect, "md5({input:?})");
        }
    }

    #[test]
    fn rc4_known_vectors() {
        // Classic vectors (also listed on the RC4 Wikipedia page).
        assert_eq!(to_hex(&rc4(b"Key", b"Plaintext")), "bbf316e8d940af0ad3");
        assert_eq!(to_hex(&rc4(b"Wiki", b"pedia")), "1021bf0420");
        assert_eq!(to_hex(&rc4(b"Secret", b"Attack at dawn")), "45a01f645fc35b383552544b9bf5");
        // RFC 6229, 40-bit key 0x0102030405: first 32 bytes of key stream.
        let ks = rc4(&hex("0102030405"), &[0u8; 32]);
        assert_eq!(to_hex(&ks), "b2396305f03dc027ccc3524a0a1118a86982944f18fc82d589c403a47a0d0919");
        // RFC 6229, 128-bit key: first 16 bytes of key stream.
        let ks = rc4(&hex("0102030405060708090a0b0c0d0e0f10"), &[0u8; 16]);
        assert_eq!(to_hex(&ks), "9ac7cc9a609d1ef7b2932899cde41b97");
        // Decryption is the same operation.
        assert_eq!(rc4(b"Key", &rc4(b"Key", b"round trip")), b"round trip");
    }

    #[test]
    fn sha256_nist_vectors() {
        assert_eq!(to_hex(&sha256(b"")), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        assert_eq!(to_hex(&sha256(b"abc")), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_eq!(to_hex(&sha256(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq")), "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1");
        assert_eq!(to_hex(&sha256(&vec![b'a'; 1_000_000])), "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0");
    }

    const TWO_BLOCKS: &[u8] = b"abcdefghbcdefghicdefghijdefghijkefghijklfghijklmghijklmnhijklmnoijklmnopjklmnopqklmnopqrlmnopqrsmnopqrstnopqrstu";

    #[test]
    fn sha384_nist_vectors() {
        assert_eq!(to_hex(&sha384(b"")), "38b060a751ac96384cd9327eb1b1e36a21fdb71114be07434c0cc7bf63f6e1da274edebfe76f65fbd51ad2f14898b95b");
        assert_eq!(to_hex(&sha384(b"abc")), "cb00753f45a35e8bb5a03d699ac65007272c32ab0eded1631a8b605a43ff5bed8086072ba1e7cc2358baeca134c825a7");
        assert_eq!(to_hex(&sha384(TWO_BLOCKS)), "09330c33f71147e83d192fc782cd1b4753111b173b3b05d22fa08086e3b0f712fcc7c71a557e2db966c3e9fa91746039");
    }

    #[test]
    fn sha512_nist_vectors() {
        assert_eq!(to_hex(&sha512(b"")), "cf83e1357eefb8bdf1542850d66d8007d620e4050b5715dc83f4a921d36ce9ce47d0d13c5d85f2b0ff8318d2877eec2f63b931bd47417a81a538327af927da3e");
        assert_eq!(to_hex(&sha512(b"abc")), "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f");
        assert_eq!(
            to_hex(&sha512(TWO_BLOCKS)),
            "8e959b75dae313da8cf4f72814fc143f8f7779c6eb9f7fa17299aeadb6889018501d289e4900f7e4331b99dec4b5433ac7d329eeb6dd26545e96e55b874be909"
        );
    }

    #[test]
    fn aes_fips197_block_vectors() {
        let pt = hex("00112233445566778899aabbccddeeff");
        for (key, expect) in [
            ("000102030405060708090a0b0c0d0e0f", "69c4e0d86a7b0430d8cdb78070b4c55a"),
            ("000102030405060708090a0b0c0d0e0f1011121314151617", "dda97ca4864cdfe06eaf70a0ec0d7191"),
            ("000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f", "8ea2b7ca516745bfeafc49904b496089"),
        ] {
            let aes = Aes::new(&hex(key));
            let mut b = [0u8; 16];
            b.copy_from_slice(&pt);
            aes.encrypt_block(&mut b);
            assert_eq!(to_hex(&b), expect);
            aes.decrypt_block(&mut b);
            assert_eq!(b.to_vec(), pt);
        }
        assert_eq!(SBOX[0x00], 0x63);
        assert_eq!(SBOX[0x53], 0xed);
        assert_eq!(INV_SBOX[0xed], 0x53);
    }

    const SP800_38A_PLAIN: &str = "6bc1bee22e409f96e93d7e117393172a ae2d8a571e03ac9c9eb76fac45af8e51 30c81c46a35ce411e5fbc1191a0a52ef f69f2445df4f9b17ad2b417be66c3710";

    #[test]
    fn aes128_cbc_nist_sp800_38a() {
        let key = hex("2b7e151628aed2a6abf7158809cf4f3c");
        let mut iv = [0u8; 16];
        iv.copy_from_slice(&hex("000102030405060708090a0b0c0d0e0f"));
        let plain = hex(SP800_38A_PLAIN);
        let expect = hex("7649abac8119b246cee98e9b12e9197d 5086cb9b507219ee95db113a917678b2 73bed6b8e3c1743b7116e69e22229516 3ff1caa1681fac09120eca307586e1a7");
        let ct = aes_cbc_encrypt(&key, &iv, &plain, false);
        assert_eq!(ct, expect);
        assert_eq!(aes_cbc_decrypt(&key, &iv, &ct, false), plain);
    }

    #[test]
    fn aes256_cbc_nist_sp800_38a() {
        let key = hex("603deb1015ca71be2b73aef0857d77811f352c073b6108d72d9810a30914dff4");
        let mut iv = [0u8; 16];
        iv.copy_from_slice(&hex("000102030405060708090a0b0c0d0e0f"));
        let plain = hex(SP800_38A_PLAIN);
        let expect = hex("f58c4c04d6e5f1ba779eabfb5f7bfbd6 9cfc4e967edb808d679f777bc6702c7d 39f23369a9d9bacfa530e26304231461 b2eb05e2c39be9fcda6c19078c6a9d1b");
        let ct = aes_cbc_encrypt(&key, &iv, &plain, false);
        assert_eq!(ct, expect);
        assert_eq!(aes_cbc_decrypt(&key, &iv, &ct, false), plain);
    }

    #[test]
    fn pkcs7_padding_round_trips_every_length() {
        let key = hex("603deb1015ca71be2b73aef0857d77811f352c073b6108d72d9810a30914dff4");
        let iv = [7u8; 16];
        for len in 0..50usize {
            let plain: Vec<u8> = (0..len).map(|i| (i * 37 + 11) as u8).collect();
            for k in [&key[..16], &key[..]] {
                let ct = aes_cbc_encrypt(k, &iv, &plain, true);
                assert_eq!(ct.len(), (len / 16 + 1) * 16, "always pads to the next block");
                assert_eq!(aes_cbc_decrypt(k, &iv, &ct, true), plain);
            }
        }
        // Padding bytes are the pad length; a full block is added to aligned input.
        let mut v = vec![1u8; 16];
        pkcs7_pad(&mut v);
        assert_eq!(&v[16..], &[16u8; 16]);
        assert!(pkcs7_unpad(&mut v));
        assert_eq!(v, vec![1u8; 16]);
        // Invalid padding is left alone.
        let mut bad = vec![1u8, 2, 3, 0];
        assert!(!pkcs7_unpad(&mut bad));
        assert_eq!(bad.len(), 4);
        let mut bad = vec![9u8; 15];
        bad.push(3);
        assert!(!pkcs7_unpad(&mut bad));
    }

    /// Deterministic "random" source for reproducible tests.
    fn test_rng() -> impl FnMut(&mut [u8]) {
        let mut state = 0x9e3779b97f4a7c15u64;
        move |buf: &mut [u8]| {
            for b in buf.iter_mut() {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                *b = (state >> 24) as u8;
            }
        }
    }

    fn reopen(d: &Dict, id0: &[u8], pw: Option<&str>) -> Result<SecurityHandler, OpenError> {
        SecurityHandler::open(d, id0, pw, &|o: &Obj| o.clone())
    }

    #[test]
    fn standard_handler_round_trips_every_revision() {
        let id0 = b"0123456789abcdef";
        let p = -1340;
        for (scheme, v, r, cipher, key_len) in [
            (Scheme::Rc4_40, 1, 2, Cipher::Rc4, 5),
            (Scheme::Rc4_128, 2, 3, Cipher::Rc4, 16),
            (Scheme::Aes128, 4, 4, Cipher::AesV2, 16),
            (Scheme::Aes256, 5, 6, Cipher::AesV3, 32),
        ] {
            let mut rng = test_rng();
            let (made, d) = SecurityHandler::create(scheme, "utente", "proprietario", p, id0, &mut rng).unwrap();
            assert_eq!((made.version, made.revision, made.key.len()), (v, r, key_len));

            assert!(matches!(reopen(&d, id0, None), Err(OpenError::PasswordRequired)), "{scheme:?}: no password");
            assert!(matches!(reopen(&d, id0, Some("sbagliata")), Err(OpenError::WrongPassword)), "{scheme:?}: wrong password");
            assert!(matches!(reopen(&d, id0, Some("")), Err(OpenError::WrongPassword)), "{scheme:?}: explicit empty password");

            let user = reopen(&d, id0, Some("utente")).unwrap_or_else(|e| panic!("{scheme:?}: user password rejected: {e}"));
            assert_eq!(user.key, made.key);
            assert!(!user.owner_authenticated);
            assert_eq!((user.stream_cipher, user.string_cipher, user.permissions), (cipher, cipher, p));

            let owner = reopen(&d, id0, Some("proprietario")).unwrap_or_else(|e| panic!("{scheme:?}: owner password rejected: {e}"));
            assert_eq!(owner.key, made.key);
            assert!(owner.owner_authenticated);

            // Per-object encryption round-trips, and different objects use different keys.
            let iv = [0x42u8; 16];
            for len in [0usize, 1, 15, 16, 17, 1000] {
                let plain: Vec<u8> = (0..len).map(|i| (i * 7) as u8).collect();
                let ct = made.encrypt(cipher, 12, 0, &plain, &iv);
                assert_eq!(user.decrypt(cipher, 12, 0, &ct), plain, "{scheme:?} len {len}");
                if len >= 16 && cipher != Cipher::AesV3 {
                    assert_ne!(user.decrypt(cipher, 13, 0, &ct), plain, "{scheme:?}: object key depends on the object number");
                    assert_ne!(user.decrypt(cipher, 12, 1, &ct), plain, "{scheme:?}: object key depends on the generation");
                }
            }
        }
    }

    #[test]
    fn empty_user_password_unlocks_without_prompting() {
        let id0 = b"an-id-of-16bytes";
        for scheme in [Scheme::Rc4_40, Scheme::Rc4_128, Scheme::Aes128, Scheme::Aes256] {
            let mut rng = test_rng();
            let (made, d) = SecurityHandler::create(scheme, "", "solo-proprietario", -3904, id0, &mut rng).unwrap();
            let h = reopen(&d, id0, None).unwrap_or_else(|e| panic!("{scheme:?}: {e}"));
            assert_eq!(h.key, made.key);
            assert!(!h.owner_authenticated);
            assert!(reopen(&d, id0, Some("solo-proprietario")).unwrap().owner_authenticated);
        }
    }

    #[test]
    fn non_ascii_passwords_authenticate() {
        let id0 = b"an-id-of-16bytes";
        for scheme in [Scheme::Rc4_40, Scheme::Rc4_128, Scheme::Aes128, Scheme::Aes256] {
            let mut rng = test_rng();
            let (_, d) = SecurityHandler::create(scheme, "caro\u{20AC}", "perch\u{E9}", -4, id0, &mut rng).unwrap();
            assert!(reopen(&d, id0, Some("caro\u{20AC}")).is_ok(), "{scheme:?}");
            assert!(reopen(&d, id0, Some("perch\u{E9}")).unwrap().owner_authenticated, "{scheme:?}");
            assert!(matches!(reopen(&d, id0, Some("caro-euro")), Err(OpenError::WrongPassword)));
        }
        // R5: PDFDocEncoding encodes '€' (U+20AC) as 0xA0 on legacy revisions (matching ISO 32000-2 / MuPDF),
        // and unrepresentable passwords like "東京" are rejected on legacy export (while accepted on AES-256).
        assert_eq!(legacy_passwords("caro\u{20AC}")[0], vec![b'c', b'a', b'r', b'o', 0xA0]);
        for scheme in [Scheme::Rc4_40, Scheme::Rc4_128, Scheme::Aes128] {
            let mut rng = test_rng();
            assert!(SecurityHandler::create(scheme, "\u{6771}\u{4EAC}", "owner", -4, id0, &mut rng).is_err(), "{scheme:?}: reject non-PDFDocEncoding user pw");
            assert!(SecurityHandler::create(scheme, "user", "\u{6771}\u{4EAC}", -4, id0, &mut rng).is_err(), "{scheme:?}: reject non-PDFDocEncoding owner pw");
        }
        {
            let mut rng = test_rng();
            let (_, d) = SecurityHandler::create(Scheme::Aes256, "\u{6771}\u{4EAC}", "owner", -4, id0, &mut rng).unwrap();
            assert!(reopen(&d, id0, Some("\u{6771}\u{4EAC}")).is_ok());
        }
        for (scheme, v, r, key_len) in [(Scheme::Rc4_40, 1i64, 2i64, 5usize), (Scheme::Rc4_128, 2, 3, 16), (Scheme::Aes128, 4, 4, 16)] {
            let mut rng = test_rng();
            let (_, d) = SecurityHandler::create(scheme, "caro\u{20AC}", "owner", -4, id0, &mut rng).unwrap();
            let upad = pad_password(b"caro\xA0");
            let o = fit32(d.get("O").unwrap().as_str().unwrap());
            let expected_key = legacy_file_key(&upad, &o, -4, id0, r, key_len, true);
            let reopened = reopen(&d, id0, Some("caro\u{20AC}")).expect("PDFDocEncoding match");
            assert_eq!((reopened.version, reopened.revision, reopened.key), (v, r, expected_key), "{scheme:?}");
        }
        // R6: AES-256 R6 applies full RFC 4013 SASLprep (NBSP -> space, B.1 deletion, full NFKC
        // composition such as decomposed "Cafe\u{0301}" <-> composed "Café", and RFC 3454 §6 bidi checks).
        let mut rng = test_rng();
        let (_, d) = SecurityHandler::create(Scheme::Aes256, "a b", "owner", -4, id0, &mut rng).unwrap();
        assert!(reopen(&d, id0, Some("a\u{00A0}b")).is_ok(), "NBSP matches ASCII space via SASLprep");
        assert!(reopen(&d, id0, Some("a\u{00AD} b")).is_ok(), "soft hyphen stripped via SASLprep");
        let (_, d_nbsp) = SecurityHandler::create(Scheme::Aes256, "a\u{00A0}b", "owner", -4, id0, &mut rng).unwrap();
        assert!(reopen(&d_nbsp, id0, Some("a b")).is_ok(), "export applies SASLprep");
        // Decomposed "Cafe\u{0301}" normalizes to composed UTF-8 [43, 61, 66, c3, a9] ("Café").
        assert_eq!(saslprep("Cafe\u{0301}", false).unwrap().as_bytes(), b"Caf\xC3\xA9");
        // Unicode 3.2 Corrigendum #4: U+2F868 maps to U+2136A (not Unicode 4.0.1+ U+36FC).
        assert_eq!(saslprep("\u{2F868}", false).unwrap(), "\u{2136A}");
        let (_, d_nfd) = SecurityHandler::create(Scheme::Aes256, "Cafe\u{0301}", "owner", -4, id0, &mut rng).unwrap();
        assert!(reopen(&d_nfd, id0, Some("Caf\u{00E9}")).is_ok(), "composed opens decomposed export");
        let (_, d_nfc) = SecurityHandler::create(Scheme::Aes256, "Caf\u{00E9}", "owner", -4, id0, &mut rng).unwrap();
        assert!(reopen(&d_nfc, id0, Some("Cafe\u{0301}")).is_ok(), "decomposed opens composed export");
        // Bidi validation (RFC 3454 §6): mixed RTL+LTR (including supplementary L like U+20000) and
        // unanchored RTL are rejected; valid RTL passes.
        assert!(saslprep("\u{0627}a\u{0627}", false).is_err(), "mixed RandAL + L prohibited");
        assert!(saslprep("\u{0627}\u{20000}\u{0627}", false).is_err(), "mixed RandAL + supplementary L prohibited");
        assert!(saslprep("\u{0627}1", false).is_err(), "RandAL must end with RandAL");
        assert!(saslprep("\u{0627}1\u{0628}", false).is_ok(), "valid RandAL string passes");
        // RFC 3454 Table A.1: unassigned in Unicode 3.2 (e.g. U+1F600 emoji) rejected on export, allowed on query.
        assert!(saslprep("\u{1F600}", false).is_err(), "unassigned code point rejected for stored strings");
        assert!(saslprep("\u{1F600}", true).is_ok(), "unassigned code point allowed for queries");
        assert!(SecurityHandler::create(Scheme::Aes256, "\u{1F600}", "owner", -4, id0, &mut rng).is_err());
        // R17: modern-NFKC read-only fallback opens files keyed with modern NFKC output (e.g. pin\u{1D2C} -> pinA).
        let (_, d_pina) = SecurityHandler::create(Scheme::Aes256, "pinA", "owner", -4, id0, &mut rng).unwrap();
        assert!(reopen(&d_pina, id0, Some("pin\u{1D2C}")).is_ok(), "modern-NFKC read fallback matches pinA");
        // R12: nonempty passwords that normalize to empty (e.g. soft hyphen only) are rejected on export.
        assert!(SecurityHandler::create(Scheme::Aes256, "\u{00AD}", "owner", -4, id0, &mut rng).is_err());
        assert!(SecurityHandler::create(Scheme::Aes256, "user", "\u{00AD}", -4, id0, &mut rng).is_err());
    }

    #[test]
    fn legacy_key_depends_on_document_id() {
        let mut rng = test_rng();
        let (_, d) = SecurityHandler::create(Scheme::Aes128, "pw", "owner", -4, b"first-id-16bytes", &mut rng).unwrap();
        assert!(reopen(&d, b"first-id-16bytes", Some("pw")).is_ok());
        assert!(matches!(reopen(&d, b"other-id-16bytes", Some("pw")), Err(OpenError::WrongPassword)));
    }

    #[test]
    fn unsupported_handlers_are_reported() {
        let d = dict(vec![("Filter", name("Adobe.PubSec")), ("V", Obj::Int(4))]);
        assert!(matches!(reopen(&d, b"", None), Err(OpenError::UnsupportedEncryption(_))));
        let d = dict(vec![("Filter", name("Standard")), ("V", Obj::Int(3)), ("R", Obj::Int(3)), ("O", bytes(&[0; 32])), ("U", bytes(&[0; 32]))]);
        assert!(matches!(reopen(&d, b"", None), Err(OpenError::UnsupportedEncryption(_))));
        let d = dict(vec![("Filter", name("Standard")), ("V", Obj::Int(2)), ("R", Obj::Int(3))]);
        assert!(matches!(reopen(&d, b"", None), Err(OpenError::Other(_))));
    }

    #[test]
    fn revision_6_hash_matches_reference_value() {
        // Reference values computed independently of this code: Algorithm 2.B written with
        // Python's hashlib for SHA-2 and the OpenSSL command line for AES-128-CBC. The third
        // case needs 75 rounds, which exercises the variable-length termination rule.
        let udata: Vec<u8> = (0..48u8).collect();
        for (pw, salt, udata, expect) in [
            (&b"password"[..], &b"saltsalt"[..], &[][..], "740e2b0a0001ed6b0f587d85f7f61bbd555a36cee3857d5da145243b202112b7"),
            (&b""[..], &[0u8, 1, 2, 3, 4, 5, 6, 7][..], &[][..], "1403c04eb647d2e60452dfc4eb0a5e0cf322e8a83a759eabbd17d498a93ba041"),
            ("caffè-€uro".as_bytes(), &b"12345678"[..], &udata[..], "79262a15d3427758b8cf5ae2578d867addab5a7ec1900aae5326511fea473efb"),
        ] {
            assert_eq!(to_hex(&hash_2b(pw, salt, udata)), expect);
        }
        // Sensitive to every input.
        let h = hash_2b(b"password", b"saltsalt", b"");
        assert_ne!(h, hash_2b(b"passwore", b"saltsalt", b""));
        assert_ne!(h, hash_2b(b"password", b"saltsalu", b""));
        assert_ne!(h, hash_2b(b"password", b"saltsalt", &[0u8; 48]));
    }
}
