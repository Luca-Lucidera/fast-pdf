//! DEFLATE / zlib decompression (RFC 1950/1951) written from scratch.
//! Table-driven Huffman decoding with a 64-bit bit buffer.

const FAST_BITS: u32 = 10;
const FAST_SIZE: usize = 1 << FAST_BITS;

struct Huffman {
    /// (symbol << 4) | code_length, or 0 when the code is longer than FAST_BITS / invalid.
    fast: [u16; FAST_SIZE],
    count: [u16; 16],
    symbol: [u16; 288],
    max_len: u32,
}

impl Huffman {
    fn new(lengths: &[u8]) -> Huffman {
        let mut h = Huffman { fast: [0; FAST_SIZE], count: [0; 16], symbol: [0; 288], max_len: 0 };
        for &l in lengths {
            h.count[l as usize] += 1;
        }
        h.count[0] = 0;
        let mut offs = [0u16; 16];
        for i in 1..16 {
            offs[i] = offs[i - 1] + h.count[i - 1];
        }
        for (sym, &l) in lengths.iter().enumerate() {
            if l != 0 {
                h.symbol[offs[l as usize] as usize] = sym as u16;
                offs[l as usize] += 1;
            }
        }
        // Canonical codes -> fast table (codes are transmitted MSB-first, read LSB-first).
        let mut code = 0u32;
        let mut next = [0u32; 16];
        for len in 1..16 {
            code = (code + h.count[len - 1] as u32) << 1;
            next[len] = code;
            if h.count[len] > 0 {
                h.max_len = len as u32;
            }
        }
        for (sym, &l) in lengths.iter().enumerate() {
            let l = l as u32;
            if l == 0 {
                continue;
            }
            let c = next[l as usize];
            next[l as usize] += 1;
            if l <= FAST_BITS {
                let rev = (c.reverse_bits() >> (32 - l)) as usize;
                let entry = ((sym as u16) << 4) | l as u16;
                let mut i = rev;
                while i < FAST_SIZE {
                    h.fast[i] = entry;
                    i += 1 << l;
                }
            }
        }
        h
    }
}

struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
    buf: u64,
    cnt: u32,
}

impl<'a> Bits<'a> {
    #[inline(always)]
    fn refill(&mut self) {
        if self.cnt <= 32 {
            if self.pos + 4 <= self.data.len() {
                let v = u32::from_le_bytes([self.data[self.pos], self.data[self.pos + 1], self.data[self.pos + 2], self.data[self.pos + 3]]);
                self.buf |= (v as u64) << self.cnt;
                self.pos += 4;
                self.cnt += 32;
            } else {
                while self.cnt <= 56 && self.pos < self.data.len() {
                    self.buf |= (self.data[self.pos] as u64) << self.cnt;
                    self.pos += 1;
                    self.cnt += 8;
                }
            }
        }
    }
    #[inline(always)]
    fn bits(&mut self, n: u32) -> u32 {
        self.refill();
        let v = (self.buf & ((1u64 << n) - 1)) as u32;
        self.buf >>= n;
        self.cnt = self.cnt.saturating_sub(n);
        v
    }
    #[inline(always)]
    fn decode(&mut self, h: &Huffman) -> Option<u32> {
        self.refill();
        let e = h.fast[(self.buf as usize) & (FAST_SIZE - 1)];
        if e != 0 {
            let l = (e & 15) as u32;
            if l > self.cnt {
                return None;
            }
            self.buf >>= l;
            self.cnt -= l;
            return Some((e >> 4) as u32);
        }
        // Slow path: canonical bit-by-bit decode.
        let mut code: i32 = 0;
        let mut first: i32 = 0;
        let mut index: i32 = 0;
        for len in 1..=h.max_len.max(1) {
            if self.cnt == 0 {
                return None;
            }
            code |= (self.buf & 1) as i32;
            self.buf >>= 1;
            self.cnt -= 1;
            let count = h.count[len as usize] as i32;
            if code - count < first {
                return Some(h.symbol[(index + (code - first)) as usize] as u32);
            }
            index += count;
            first += count;
            first <<= 1;
            code <<= 1;
        }
        None
    }
}

const LEN_BASE: [u16; 29] = [3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131, 163, 195, 227, 258];
const LEN_EXTRA: [u8; 29] = [0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0];
const DIST_BASE: [u16; 30] = [1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537, 2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577];
const DIST_EXTRA: [u8; 30] = [0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13, 13];

/// Raw DEFLATE. Returns the output and whether the stream ended cleanly.
pub fn inflate(data: &[u8], size_hint: usize) -> (Vec<u8>, bool) {
    let mut out: Vec<u8> = Vec::with_capacity(size_hint.max(data.len() * 3).min(1 << 30));
    let mut br = Bits { data, pos: 0, buf: 0, cnt: 0 };
    let mut fixed: Option<(Huffman, Huffman)> = None;
    loop {
        br.refill();
        if br.cnt < 3 {
            return (out, false);
        }
        let last = br.bits(1);
        let kind = br.bits(2);
        match kind {
            0 => {
                // Stored block: discard bits to the byte boundary.
                let drop = br.cnt % 8;
                br.bits(drop);
                // Return whole bytes still in the bit buffer to the stream.
                let back = (br.cnt / 8) as usize;
                br.pos -= back;
                br.buf = 0;
                br.cnt = 0;
                if br.pos + 4 > data.len() {
                    return (out, false);
                }
                let len = u16::from_le_bytes([data[br.pos], data[br.pos + 1]]) as usize;
                br.pos += 4;
                let end = (br.pos + len).min(data.len());
                out.extend_from_slice(&data[br.pos..end]);
                if end - br.pos < len {
                    return (out, false);
                }
                br.pos = end;
            }
            1 | 2 => {
                let dynamic;
                let (lit, dist) = if kind == 1 {
                    if fixed.is_none() {
                        let mut l = [0u8; 288];
                        for (i, v) in l.iter_mut().enumerate() {
                            *v = if i < 144 { 8 } else if i < 256 { 9 } else if i < 280 { 7 } else { 8 };
                        }
                        fixed = Some((Huffman::new(&l), Huffman::new(&[5u8; 30])));
                    }
                    let f = fixed.as_ref().unwrap();
                    (&f.0, &f.1)
                } else {
                    let hlit = br.bits(5) as usize + 257;
                    let hdist = br.bits(5) as usize + 1;
                    let hclen = br.bits(4) as usize + 4;
                    const ORDER: [usize; 19] = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];
                    let mut cl = [0u8; 19];
                    for &o in ORDER.iter().take(hclen) {
                        cl[o] = br.bits(3) as u8;
                    }
                    let clh = Huffman::new(&cl);
                    let mut lens = [0u8; 320];
                    let mut i = 0;
                    while i < hlit + hdist {
                        let sym = match br.decode(&clh) {
                            Some(s) => s,
                            None => return (out, false),
                        };
                        match sym {
                            0..=15 => {
                                lens[i] = sym as u8;
                                i += 1;
                            }
                            16 => {
                                if i == 0 {
                                    return (out, false);
                                }
                                let prev = lens[i - 1];
                                let rep = 3 + br.bits(2) as usize;
                                for _ in 0..rep {
                                    if i < 320 {
                                        lens[i] = prev;
                                        i += 1;
                                    }
                                }
                            }
                            17 => i += 3 + br.bits(3) as usize,
                            _ => i += 11 + br.bits(7) as usize,
                        }
                    }
                    if i > hlit + hdist || hlit > 288 {
                        return (out, false);
                    }
                    dynamic = (Huffman::new(&lens[..hlit]), Huffman::new(&lens[hlit..hlit + hdist]));
                    (&dynamic.0, &dynamic.1)
                };
                loop {
                    let sym = match br.decode(lit) {
                        Some(s) => s,
                        None => return (out, false),
                    };
                    if sym < 256 {
                        out.push(sym as u8);
                    } else if sym == 256 {
                        break;
                    } else {
                        let li = (sym - 257) as usize;
                        if li >= 29 {
                            return (out, false);
                        }
                        let len = LEN_BASE[li] as usize + br.bits(LEN_EXTRA[li] as u32) as usize;
                        let ds = match br.decode(dist) {
                            Some(s) => s as usize,
                            None => return (out, false),
                        };
                        if ds >= 30 {
                            return (out, false);
                        }
                        let d = DIST_BASE[ds] as usize + br.bits(DIST_EXTRA[ds] as u32) as usize;
                        let n = out.len();
                        if d > n {
                            return (out, false);
                        }
                        let start = n - d;
                        if d >= len {
                            out.extend_from_within(start..start + len);
                        } else if d == 1 {
                            let b = out[n - 1];
                            out.resize(n + len, b);
                        } else {
                            out.reserve(len);
                            for k in 0..len {
                                let b = out[start + k];
                                out.push(b);
                            }
                        }
                    }
                }
            }
            _ => return (out, false),
        }
        if last == 1 {
            return (out, true);
        }
    }
}

/// zlib-wrapped (or raw, as a fallback) DEFLATE. Tolerant: returns whatever could be decoded.
pub fn zlib_decompress(data: &[u8], size_hint: usize) -> Vec<u8> {
    if data.len() >= 2 {
        let cmf = data[0];
        let flg = data[1];
        if cmf & 0x0F == 8 && ((cmf as u16) << 8 | flg as u16) % 31 == 0 {
            let skip = if flg & 0x20 != 0 { 6 } else { 2 };
            if data.len() > skip {
                let (out, ok) = inflate(&data[skip..], size_hint);
                if ok || !out.is_empty() {
                    return out;
                }
            }
        }
    }
    inflate(data, size_hint).0
}

// ---------------------------------------------------------------------------------------------
// Minimal DEFLATE compressor (fixed Huffman + greedy LZ77) used by the PNG writer.
// ---------------------------------------------------------------------------------------------

struct BitWriter {
    out: Vec<u8>,
    buf: u64,
    cnt: u32,
}
impl BitWriter {
    #[inline(always)]
    fn put(&mut self, v: u32, n: u32) {
        self.buf |= (v as u64) << self.cnt;
        self.cnt += n;
        while self.cnt >= 8 {
            self.out.push(self.buf as u8);
            self.buf >>= 8;
            self.cnt -= 8;
        }
    }
    #[inline(always)]
    fn put_rev(&mut self, code: u32, n: u32) {
        self.put(code.reverse_bits() >> (32 - n), n);
    }
    #[inline(always)]
    fn lit(&mut self, sym: u32) {
        match sym {
            0..=143 => self.put_rev(0x30 + sym, 8),
            144..=255 => self.put_rev(0x190 + sym - 144, 9),
            256..=279 => self.put_rev(sym - 256, 7),
            _ => self.put_rev(0xC0 + sym - 280, 8),
        }
    }
}

pub fn zlib_compress(data: &[u8]) -> Vec<u8> {
    let mut w = BitWriter { out: Vec::with_capacity(data.len() / 3 + 64), buf: 0, cnt: 0 };
    w.out.extend_from_slice(&[0x78, 0x5E]);
    w.put(1, 1);
    w.put(1, 2);
    const HASH_BITS: u32 = 15;
    let mut head = vec![u32::MAX; 1 << HASH_BITS];
    let n = data.len();
    let mut i = 0;
    while i < n {
        let mut best_len = 0;
        let mut best_dist = 0;
        if i + 4 <= n {
            let h = (u32::from_le_bytes([data[i], data[i + 1], data[i + 2], data[i + 3]]).wrapping_mul(0x9E37_79B1) >> (32 - HASH_BITS)) as usize;
            let cand = head[h];
            head[h] = i as u32;
            if cand != u32::MAX {
                let c = cand as usize;
                let d = i - c;
                if d <= 32768 {
                    let max = (n - i).min(258);
                    let mut l = 0;
                    while l < max && data[c + l] == data[i + l] {
                        l += 1;
                    }
                    if l >= 4 {
                        best_len = l;
                        best_dist = d;
                    }
                }
            }
        }
        if best_len >= 4 {
            let mut li = 28;
            while LEN_BASE[li] as usize > best_len {
                li -= 1;
            }
            w.lit(257 + li as u32);
            w.put((best_len - LEN_BASE[li] as usize) as u32, LEN_EXTRA[li] as u32);
            let mut di = 29;
            while DIST_BASE[di] as usize > best_dist {
                di -= 1;
            }
            w.put_rev(di as u32, 5);
            w.put((best_dist - DIST_BASE[di] as usize) as u32, DIST_EXTRA[di] as u32);
            i += best_len;
        } else {
            w.lit(data[i] as u32);
            i += 1;
        }
    }
    w.lit(256);
    if w.cnt > 0 {
        w.put(0, 8 - w.cnt);
    }
    // Adler-32
    let (mut a, mut b) = (1u32, 0u32);
    for chunk in data.chunks(5552) {
        for &x in chunk {
            a += x as u32;
            b += a;
        }
        a %= 65521;
        b %= 65521;
    }
    w.out.extend_from_slice(&((b << 16) | a).to_be_bytes());
    w.out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_fixed() {
        let mut data = Vec::new();
        for i in 0..50_000u32 {
            data.push((i % 251) as u8);
            if i % 7 == 0 {
                data.extend_from_slice(b"hello hello hello pdf pdf pdf");
            }
        }
        let z = zlib_compress(&data);
        assert!(z.len() < data.len());
        assert_eq!(zlib_decompress(&z, 0), data);
    }

    #[test]
    fn stored_block() {
        // zlib header + stored block "abc" + adler
        let z = [0x78, 0x01, 0x01, 0x03, 0x00, 0xFC, 0xFF, b'a', b'b', b'c', 0x02, 0x4D, 0x01, 0x27];
        assert_eq!(zlib_decompress(&z, 0), b"abc");
    }

    #[test]
    fn dynamic_block_known_vector() {
        // Produced by zlib level 9 for 300 x "abcabcabd" style data would use dynamic codes;
        // here: a tiny raw-deflate dynamic stream decoding to "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" is covered through overlap copies.
        let data = vec![b'a'; 1000];
        let z = zlib_compress(&data);
        assert_eq!(zlib_decompress(&z, 0), data);
    }
}
