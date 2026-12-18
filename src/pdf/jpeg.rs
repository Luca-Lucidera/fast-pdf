//! JPEG (DCTDecode) decoder written from scratch: baseline, extended-sequential and progressive
//! Huffman JPEG, 8-bit, 1/3/4 components, arbitrary sampling factors, restart intervals,
//! Adobe APP14 colour transforms and DCT-domain downscaling (1/2, 1/4, 1/8).
//!
//! The hot paths are built for throughput, notably in WebAssembly: a 64-bit bit buffer refilled
//! several bytes at a time, a combined code + magnitude table for short AC codes, DC-only blocks
//! filled without an IDCT, a lane-parallel integer IDCT (`wasm32` SIMD when built with
//! `+simd128`), and one fused upsampling + colour-conversion pass that can write RGBA directly.

pub struct Jpeg {
    pub width: usize,
    pub height: usize,
    pub ncomp: usize,
    /// With `rgba == false`: interleaved samples, `ncomp` bytes per pixel. 3 components are RGB,
    /// 4 are CMYK (as stored: libjpeg convention, i.e. YCCK already converted to CMYK), 1 is gray.
    /// With `rgba == true`: 4 bytes per pixel, `R G B 255` (gray replicated into R, G and B).
    pub data: Vec<u8>,
    pub rgba: bool,
}

/// Pixel layout requested from [`decode_with`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layout {
    /// `ncomp` bytes per pixel.
    Interleaved,
    /// `R G B 255` for 1- and 3-component images (others fall back to `Interleaved`).
    Rgba,
}

const ZIGZAG: [u8; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20, 13, 6, 7, 14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59, 52,
    45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

/// Bits resolved by a single table lookup.
const FAST_BITS: u32 = 9;
const FAST_SIZE: usize = 1 << FAST_BITS;

struct Huff {
    fast: [u16; FAST_SIZE],
    /// AC codes whose code and magnitude bits both fit in `FAST_BITS`:
    /// `value << 8 | run << 4 | total_bits` (0 = not in the table).
    fast_ac: [i16; FAST_SIZE],
    size: [u8; 257],
    values: [u8; 256],
    maxcode: [u32; 18],
    delta: [i32; 17],
    valid: bool,
}

impl Huff {
    fn empty() -> Huff {
        Huff { fast: [0xFFFF; FAST_SIZE], fast_ac: [0; FAST_SIZE], size: [0; 257], values: [0; 256], maxcode: [0; 18], delta: [0; 17], valid: false }
    }
    fn build(counts: &[u8; 16], values: &[u8]) -> Result<Huff, String> {
        let mut h = Huff::empty();
        let mut k = 0usize;
        for i in 0..16 {
            for _ in 0..counts[i] {
                if k >= 256 {
                    return Err("bad huffman table".into());
                }
                h.size[k] = (i + 1) as u8;
                k += 1;
            }
        }
        h.size[k] = 0;
        let total = k;
        let mut codes = [0u32; 256];
        let mut code = 0u32;
        k = 0;
        for j in 1..=16usize {
            h.delta[j] = k as i32 - code as i32;
            if h.size[k] as usize == j {
                while h.size[k] as usize == j {
                    codes[k] = code;
                    code += 1;
                    k += 1;
                }
                if code - 1 >= (1u32 << j) {
                    return Err("bad huffman code lengths".into());
                }
            }
            h.maxcode[j] = code << (16 - j);
            code <<= 1;
        }
        h.maxcode[17] = 0xFFFF_FFFF;
        for i in 0..total {
            let s = h.size[i] as u32;
            if s <= FAST_BITS {
                let c = (codes[i] << (FAST_BITS - s)) as usize;
                let m = 1usize << (FAST_BITS - s);
                for j in 0..m {
                    h.fast[c + j] = i as u16;
                }
            }
        }
        h.values[..values.len().min(256)].copy_from_slice(&values[..values.len().min(256)]);
        // Combined lookup (stb_image style): code, run and the extended magnitude in one step.
        for i in 0..FAST_SIZE {
            let f = h.fast[i];
            if f == 0xFFFF {
                continue;
            }
            let rs = h.values[f as usize];
            let run = (rs >> 4) as i32;
            let mag = (rs & 15) as u32;
            let len = h.size[f as usize] as u32;
            if mag != 0 && len + mag <= FAST_BITS {
                let mut v = (((i << len) & (FAST_SIZE - 1)) >> (FAST_BITS - mag)) as i32;
                if v < 1 << (mag - 1) {
                    v += 1 - (1 << mag);
                }
                if (-128..=127).contains(&v) {
                    h.fast_ac[i] = (v * 256 + run * 16 + (len + mag) as i32) as i16;
                }
            }
        }
        h.valid = true;
        Ok(h)
    }
}

/// MSB-first bit reader over entropy-coded data. Past a marker (or the end) it feeds zeros.
struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    /// Valid bits are the top `cnt` bits.
    buf: u64,
    cnt: u32,
    marker: u8,
}

impl<'a> BitReader<'a> {
    /// Tops the buffer up to at least 57 bits.
    #[inline(always)]
    fn fill(&mut self) {
        if self.marker == 0 && self.pos + 8 <= self.data.len() {
            let mut w = [0u8; 8];
            w.copy_from_slice(&self.data[self.pos..self.pos + 8]);
            let w = u64::from_be_bytes(w);
            // No 0xFF byte (stuffing or marker) among the next 8: take whole bytes at once.
            let x = !w;
            if x.wrapping_sub(0x0101_0101_0101_0101) & !x & 0x8080_8080_8080_8080 == 0 {
                let bytes = ((64 - self.cnt) >> 3) as usize;
                let bits = bytes as u32 * 8;
                let top = if bits == 64 { w } else { w >> (64 - bits) };
                self.buf |= top << (64 - self.cnt - bits);
                self.pos += bytes;
                self.cnt += bits;
                return;
            }
        }
        self.fill_slow();
    }

    fn fill_slow(&mut self) {
        while self.cnt <= 56 {
            let mut b = 0u64;
            if self.marker == 0 && self.pos < self.data.len() {
                let v = self.data[self.pos];
                if v == 0xFF {
                    let mut p = self.pos + 1;
                    while p < self.data.len() && self.data[p] == 0xFF {
                        p += 1;
                    }
                    let n = if p < self.data.len() { self.data[p] } else { 0xD9 };
                    if n == 0 {
                        self.pos = p + 1;
                        b = 0xFF;
                    } else {
                        self.marker = n;
                        self.pos = p + 1;
                    }
                } else {
                    self.pos += 1;
                    b = v as u64;
                }
            }
            self.buf |= b << (56 - self.cnt);
            self.cnt += 8;
        }
    }

    #[inline(always)]
    fn consume(&mut self, n: u32) {
        self.buf <<= n;
        self.cnt -= n;
    }

    #[inline(always)]
    fn bits(&mut self, n: u32) -> u32 {
        if n == 0 {
            return 0;
        }
        if self.cnt < n {
            self.fill();
        }
        let v = (self.buf >> (64 - n)) as u32;
        self.consume(n);
        v
    }

    #[inline(always)]
    fn bit(&mut self) -> bool {
        if self.cnt < 1 {
            self.fill();
        }
        let v = self.buf >> 63 != 0;
        self.consume(1);
        v
    }

    #[inline(always)]
    fn receive_extend(&mut self, n: u32) -> i32 {
        if n == 0 {
            return 0;
        }
        let v = self.bits(n) as i32;
        if v < (1 << (n - 1)) {
            v - (1 << n) + 1
        } else {
            v
        }
    }

    #[inline(always)]
    fn decode(&mut self, h: &Huff) -> Result<u8, String> {
        if self.cnt < 16 {
            self.fill();
        }
        let k = h.fast[(self.buf >> (64 - FAST_BITS)) as usize];
        if k != 0xFFFF {
            self.consume(h.size[k as usize] as u32);
            return Ok(h.values[k as usize]);
        }
        self.decode_long(h)
    }

    /// Decodes a code longer than `FAST_BITS` (at least 16 bits must be buffered).
    #[inline(never)]
    fn decode_long(&mut self, h: &Huff) -> Result<u8, String> {
        let temp = (self.buf >> 48) as u32;
        let mut k = FAST_BITS as usize + 1;
        while k < 17 && temp >= h.maxcode[k] {
            k += 1;
        }
        if k >= 17 {
            return Err("bad huffman code".into());
        }
        let c = (self.buf >> (64 - k)) as i32 + h.delta[k];
        self.consume(k as u32);
        if !(0..256).contains(&c) {
            return Err("bad huffman code".into());
        }
        Ok(h.values[c as usize])
    }

    /// Byte-aligns and consumes a restart marker.
    fn restart(&mut self) {
        self.buf = 0;
        self.cnt = 0;
        if self.marker != 0 {
            // Only a restart marker resumes decoding; anything else (EOI...) ends the data.
            if (0xD0..=0xD7).contains(&self.marker) {
                self.marker = 0;
            }
            return;
        }
        // Scan forward for the next marker.
        while self.pos + 1 < self.data.len() {
            if self.data[self.pos] == 0xFF && (0xD0..=0xD7).contains(&self.data[self.pos + 1]) {
                self.pos += 2;
                return;
            }
            if self.data[self.pos] == 0xFF && self.data[self.pos + 1] != 0 && self.data[self.pos + 1] != 0xFF {
                return;
            }
            self.pos += 1;
        }
    }
}

struct Component {
    id: u8,
    h: usize,
    v: usize,
    tq: usize,
    dc_tbl: usize,
    ac_tbl: usize,
    pred: i32,
    /// Blocks per row / column (padded to whole MCUs).
    bw: usize,
    bh: usize,
    plane: Vec<u8>,
    coefs: Vec<i16>,
}

#[inline(always)]
fn clamp8(v: i32) -> u8 {
    v.clamp(0, 255) as u8
}

/// Four `i32` lanes: `wasm32` SIMD when compiled with `+simd128`, plain arrays otherwise (which
/// LLVM vectorizes on other targets). All arithmetic wraps, like the hardware lanes.
mod lanes {
    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    mod imp {
        use core::arch::wasm32::*;

        #[derive(Clone, Copy)]
        pub struct I4(v128);

        impl I4 {
            #[inline(always)]
            pub fn load(s: &[i32]) -> I4 {
                I4(crate::pdf::simd::load(s))
            }
            #[inline(always)]
            pub fn splat(v: i32) -> I4 {
                I4(i32x4_splat(v))
            }
            #[inline(always)]
            pub fn add(self, o: I4) -> I4 {
                I4(i32x4_add(self.0, o.0))
            }
            #[inline(always)]
            pub fn sub(self, o: I4) -> I4 {
                I4(i32x4_sub(self.0, o.0))
            }
            #[inline(always)]
            pub fn mul(self, c: i32) -> I4 {
                I4(i32x4_mul(self.0, i32x4_splat(c)))
            }
            #[inline(always)]
            pub fn shl(self, n: u32) -> I4 {
                I4(i32x4_shl(self.0, n))
            }
            #[inline(always)]
            pub fn sra(self, n: u32) -> I4 {
                I4(i32x4_shr(self.0, n))
            }
        }

        #[inline(always)]
        pub fn transpose(a: I4, b: I4, c: I4, d: I4) -> [I4; 4] {
            let t0 = i32x4_shuffle::<0, 4, 1, 5>(a.0, b.0);
            let t1 = i32x4_shuffle::<2, 6, 3, 7>(a.0, b.0);
            let t2 = i32x4_shuffle::<0, 4, 1, 5>(c.0, d.0);
            let t3 = i32x4_shuffle::<2, 6, 3, 7>(c.0, d.0);
            [I4(i64x2_shuffle::<0, 2>(t0, t2)), I4(i64x2_shuffle::<1, 3>(t0, t2)), I4(i64x2_shuffle::<0, 2>(t1, t3)), I4(i64x2_shuffle::<1, 3>(t1, t3))]
        }

        /// Saturates the 8 lanes of `lo`, `hi` to `0..=255` and writes them to `out[..8]`.
        #[inline(always)]
        pub fn store_u8(lo: I4, hi: I4, out: &mut [u8]) {
            let w = i16x8_narrow_i32x4(lo.0, hi.0);
            crate::pdf::simd::store64(out, u8x16_narrow_i16x8(w, w));
        }
    }

    #[cfg(not(all(target_arch = "wasm32", target_feature = "simd128")))]
    mod imp {
        #[derive(Clone, Copy)]
        pub struct I4([i32; 4]);

        impl I4 {
            #[inline(always)]
            fn map(self, f: impl Fn(i32) -> i32) -> I4 {
                I4([f(self.0[0]), f(self.0[1]), f(self.0[2]), f(self.0[3])])
            }
            #[inline(always)]
            fn zip(self, o: I4, f: impl Fn(i32, i32) -> i32) -> I4 {
                I4([f(self.0[0], o.0[0]), f(self.0[1], o.0[1]), f(self.0[2], o.0[2]), f(self.0[3], o.0[3])])
            }
            #[inline(always)]
            pub fn load(s: &[i32]) -> I4 {
                I4([s[0], s[1], s[2], s[3]])
            }
            #[inline(always)]
            pub fn splat(v: i32) -> I4 {
                I4([v; 4])
            }
            #[inline(always)]
            pub fn add(self, o: I4) -> I4 {
                self.zip(o, i32::wrapping_add)
            }
            #[inline(always)]
            pub fn sub(self, o: I4) -> I4 {
                self.zip(o, i32::wrapping_sub)
            }
            #[inline(always)]
            pub fn mul(self, c: i32) -> I4 {
                self.map(|v| v.wrapping_mul(c))
            }
            #[inline(always)]
            pub fn shl(self, n: u32) -> I4 {
                self.map(|v| v.wrapping_shl(n))
            }
            #[inline(always)]
            pub fn sra(self, n: u32) -> I4 {
                self.map(|v| v >> n)
            }
        }

        #[inline(always)]
        pub fn transpose(a: I4, b: I4, c: I4, d: I4) -> [I4; 4] {
            let (a, b, c, d) = (a.0, b.0, c.0, d.0);
            [I4([a[0], b[0], c[0], d[0]]), I4([a[1], b[1], c[1], d[1]]), I4([a[2], b[2], c[2], d[2]]), I4([a[3], b[3], c[3], d[3]])]
        }

        /// Saturates the 8 lanes of `lo`, `hi` to `0..=255` and writes them to `out[..8]`.
        #[inline(always)]
        pub fn store_u8(lo: I4, hi: I4, out: &mut [u8]) {
            let o = &mut out[..8];
            for i in 0..4 {
                o[i] = lo.0[i].clamp(0, 255) as u8;
                o[i + 4] = hi.0[i].clamp(0, 255) as u8;
            }
        }
    }

    pub use imp::*;
}

use lanes::I4;

const fn f2f(x: f64) -> i32 {
    (x * 4096.0 + 0.5) as i32
}

/// One jidctint-style 1-D IDCT on 4 lanes at once: returns the even part (`x0..x3`) and the
/// odd part (`t0..t3`); outputs are `x0±t3, x1±t2, x2±t1, x3±t0`.
#[inline(always)]
fn idct_1d(s: &[I4; 8]) -> ([I4; 4], [I4; 4]) {
    let p1 = s[2].add(s[6]).mul(f2f(0.5411961));
    let t2 = p1.add(s[6].mul(-f2f(1.847759065)));
    let t3 = p1.add(s[2].mul(f2f(0.765366865)));
    let t0 = s[0].add(s[4]).shl(12);
    let t1 = s[0].sub(s[4]).shl(12);
    let even = [t0.add(t3), t1.add(t2), t1.sub(t2), t0.sub(t3)];
    let (t0, t1, t2, t3) = (s[7], s[5], s[3], s[1]);
    let p3 = t0.add(t2);
    let p4 = t1.add(t3);
    let p1 = t0.add(t3);
    let p2 = t1.add(t2);
    let p5 = p3.add(p4).mul(f2f(1.175875602));
    let t0 = t0.mul(f2f(0.298631336));
    let t1 = t1.mul(f2f(2.053119869));
    let t2 = t2.mul(f2f(3.072711026));
    let t3 = t3.mul(f2f(1.501321110));
    let p1 = p5.add(p1.mul(-f2f(0.899976223)));
    let p2 = p5.add(p2.mul(-f2f(2.562915447)));
    let p3 = p3.mul(-f2f(1.961570560));
    let p4 = p4.mul(-f2f(0.390180644));
    let odd = [t0.add(p1).add(p3), t1.add(p2).add(p4), t2.add(p2).add(p3), t3.add(p1).add(p4)];
    (even, odd)
}

/// Combines a 1-D IDCT's halves into its 8 outputs, rounded with `bias` and shifted by `shift`.
#[inline(always)]
fn idct_out(even: [I4; 4], odd: [I4; 4], bias: i32, shift: u32) -> [I4; 8] {
    let b = I4::splat(bias);
    let x = [even[0].add(b), even[1].add(b), even[2].add(b), even[3].add(b)];
    [
        x[0].add(odd[3]).sra(shift),
        x[1].add(odd[2]).sra(shift),
        x[2].add(odd[1]).sra(shift),
        x[3].add(odd[0]).sra(shift),
        x[3].sub(odd[0]).sra(shift),
        x[2].sub(odd[1]).sra(shift),
        x[1].sub(odd[2]).sra(shift),
        x[0].sub(odd[3]).sra(shift),
    ]
}

/// Integer 8x8 inverse DCT (jidctint-style, 12-bit constants, columns then rows), four lanes
/// at a time. `d` holds dequantized coefficients in natural order.
fn idct8(d: &[i32; 64], out: &mut [u8], stride: usize) {
    // Pass 1: columns. `cols[h][y]` holds output row `y` for columns `4h..4h+4`.
    let mut cols = [[I4::splat(0); 8]; 2];
    for (h, col) in cols.iter_mut().enumerate() {
        let s: [I4; 8] = std::array::from_fn(|r| I4::load(&d[r * 8 + h * 4..]));
        let (even, odd) = idct_1d(&s);
        *col = idct_out(even, odd, 512, 10);
    }
    // Transpose so that each vector holds one frequency `u` for four rows.
    let mut rows = [[I4::splat(0); 8]; 2];
    for g in 0..2 {
        for h in 0..2 {
            let c = &cols[h];
            let t = lanes::transpose(c[4 * g], c[4 * g + 1], c[4 * g + 2], c[4 * g + 3]);
            rows[g][4 * h..4 * h + 4].copy_from_slice(&t);
        }
    }
    // Pass 2: rows. `res[g][x]` holds column `x` for rows `4g..4g+4`.
    let mut res = [[I4::splat(0); 8]; 2];
    for g in 0..2 {
        let (even, odd) = idct_1d(&rows[g]);
        res[g] = idct_out(even, odd, 65536 + (128 << 17), 17);
    }
    // Transpose back to rows of pixels and store with saturation.
    for g in 0..2 {
        let lo = lanes::transpose(res[g][0], res[g][1], res[g][2], res[g][3]);
        let hi = lanes::transpose(res[g][4], res[g][5], res[g][6], res[g][7]);
        for j in 0..4 {
            let y = 4 * g + j;
            lanes::store_u8(lo[j], hi[j], &mut out[y * stride..]);
        }
    }
}

/// Output of [`idct8`] for a block whose AC coefficients are all zero.
#[inline(always)]
fn dc_only8(dc: i32, out: &mut [u8], stride: usize) {
    let v = clamp8((dc.wrapping_add(4) >> 3).wrapping_add(128));
    for y in 0..8 {
        out[y * stride..y * stride + 8].fill(v);
    }
}

/// Writes one dequantized block at the decoder's output scale (`bs` = 8 >> shift).
#[inline(always)]
fn put_block(block: &[i32; 64], ac: bool, bs: usize, out: &mut [u8], stride: usize) {
    match bs {
        8 if ac => idct8(block, out, stride),
        8 => dc_only8(block[0], out, stride),
        4 => idct_small(block, 4, out, stride),
        2 => idct_small(block, 2, out, stride),
        _ => out[0] = clamp8((block[0].wrapping_add(4) >> 3).wrapping_add(128)),
    }
}

/// Reduced-size inverse DCT using only the lowest NxN frequencies (N = 4 or 2).
fn idct_small(d: &[i32; 64], n: usize, out: &mut [u8], stride: usize) {
    // M[x][u] = 0.5 * C(u) * cos((2x+1) u pi / 2N)
    const M4: [[f32; 4]; 4] = [
        [0.35355338, 0.46193978, 0.35355338, 0.19134171],
        [0.35355338, 0.19134171, -0.35355338, -0.46193978],
        [0.35355338, -0.19134171, -0.35355338, 0.46193978],
        [0.35355338, -0.46193978, 0.35355338, -0.19134171],
    ];
    const M2: [[f32; 4]; 4] = [[0.35355338, 0.35355338, 0.0, 0.0], [0.35355338, -0.35355338, 0.0, 0.0], [0.0; 4], [0.0; 4]];
    let m = if n == 4 { &M4 } else { &M2 };
    let mut tmp = [[0f32; 4]; 4];
    // rows: tmp[v][x] = sum_u M[x][u] * F[v][u]
    for v in 0..n {
        for x in 0..n {
            let mut s = 0.0;
            for u in 0..n {
                s += m[x][u] * d[v * 8 + u] as f32;
            }
            tmp[v][x] = s;
        }
    }
    for y in 0..n {
        for x in 0..n {
            let mut s = 0.0;
            for v in 0..n {
                s += m[y][v] * tmp[v][x];
            }
            out[y * stride + x] = clamp8((s + 128.5).floor() as i32);
        }
    }
}

/// Header facts of a JPEG, read by [`probe`] without touching the entropy-coded data.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Info {
    pub width: usize,
    pub height: usize,
    pub ncomp: usize,
    pub precision: u8,
    /// Start-of-frame marker: 0xC0 baseline, 0xC1 extended sequential, 0xC2 progressive, ...
    pub sof: u8,
}

fn color_transform_for(ncomp: usize, adobe: Option<u8>, ids: &[u8], color_transform: Option<bool>) -> bool {
    match ncomp {
        3 => color_transform.unwrap_or_else(|| match adobe {
            Some(0) => false,
            Some(_) => true,
            None => !(ids[0] == b'R' && ids[1] == b'G' && ids[2] == b'B'),
        }),
        4 => color_transform.unwrap_or(matches!(adobe, Some(2))),
        _ => false,
    }
}

/// Reads the frame header (size, components, precision, SOF type).
pub fn probe(data: &[u8]) -> Option<Info> {
    if data.len() < 4 || data[0] != 0xFF || data[1] != 0xD8 {
        return None;
    }
    let mut info = Info { width: 0, height: 0, ncomp: 0, precision: 0, sof: 0 };
    let mut p = 2usize;
    loop {
        while p < data.len() && data[p] != 0xFF {
            p += 1;
        }
        while p < data.len() && data[p] == 0xFF {
            p += 1;
        }
        if p >= data.len() {
            break;
        }
        let m = data[p];
        p += 1;
        if m == 0 || m == 0x01 || (0xD0..=0xD8).contains(&m) {
            continue;
        }
        if m == 0xD9 || m == 0xDA || p + 2 > data.len() {
            break;
        }
        let len = u16::from_be_bytes([data[p], data[p + 1]]) as usize;
        if len < 2 || p + len > data.len() {
            break;
        }
        let seg = &data[p + 2..p + len];
        match m {
            0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF if info.sof == 0 && seg.len() >= 6 => {
                info.sof = m;
                info.precision = seg[0];
                info.height = u16::from_be_bytes([seg[1], seg[2]]) as usize;
                info.width = u16::from_be_bytes([seg[3], seg[4]]) as usize;
                info.ncomp = seg[5] as usize;
                break;
            }
            _ => {}
        }
        p += len;
    }
    (info.sof != 0).then_some(info)
}

struct Decoder<'a> {
    data: &'a [u8],
    width: usize,
    height: usize,
    comps: Vec<Component>,
    qt: [[u16; 64]; 4],
    dc: [Huff; 4],
    ac: [Huff; 4],
    restart_interval: usize,
    progressive: bool,
    hmax: usize,
    vmax: usize,
    mcux: usize,
    mcuy: usize,
    shift: u32,
    adobe: Option<u8>,
    eob_run: i32,
    got_frame: bool,
}

/// Decodes a JPEG to interleaved samples. `shift` (0..=3) selects a 1/2^shift downscaled
/// decode. `color_transform` overrides the YCbCr/YCCK detection (PDF /ColorTransform).
pub fn decode(data: &[u8], shift: u32, color_transform: Option<bool>) -> Result<Jpeg, String> {
    decode_with(data, shift, color_transform, Layout::Interleaved)
}

/// [`decode`] with a choice of output layout (see [`Layout`]).
pub fn decode_with(data: &[u8], shift: u32, color_transform: Option<bool>, layout: Layout) -> Result<Jpeg, String> {
    let mut d = Decoder {
        data,
        width: 0,
        height: 0,
        comps: Vec::new(),
        qt: [[1; 64]; 4],
        dc: [Huff::empty(), Huff::empty(), Huff::empty(), Huff::empty()],
        ac: [Huff::empty(), Huff::empty(), Huff::empty(), Huff::empty()],
        restart_interval: 0,
        progressive: false,
        hmax: 1,
        vmax: 1,
        mcux: 0,
        mcuy: 0,
        shift: shift.min(3),
        adobe: None,
        eob_run: 0,
        got_frame: false,
    };
    d.run()?;
    d.finish(color_transform, layout)
}

impl<'a> Decoder<'a> {
    fn run(&mut self) -> Result<(), String> {
        let data = self.data;
        if data.len() < 4 || data[0] != 0xFF || data[1] != 0xD8 {
            return Err("not a JPEG".into());
        }
        let mut p = 2usize;
        let mut scans = 0;
        loop {
            // Find next marker.
            while p < data.len() && data[p] != 0xFF {
                p += 1;
            }
            while p < data.len() && data[p] == 0xFF {
                p += 1;
            }
            if p >= data.len() {
                break;
            }
            let m = data[p];
            p += 1;
            if m == 0 || m == 0x01 || (0xD0..=0xD8).contains(&m) {
                continue;
            }
            if m == 0xD9 {
                break;
            }
            if p + 2 > data.len() {
                break;
            }
            let len = u16::from_be_bytes([data[p], data[p + 1]]) as usize;
            if len < 2 || p + len > data.len() {
                if scans > 0 {
                    break;
                }
                return Err("truncated JPEG segment".into());
            }
            let seg = &data[p + 2..p + len];
            match m {
                0xC0 | 0xC1 | 0xC2 => {
                    self.progressive = m == 0xC2;
                    self.frame(seg)?;
                }
                0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF => return Err("unsupported JPEG process (lossless/arithmetic)".into()),
                0xC4 => self.dht(seg)?,
                0xDB => self.dqt(seg)?,
                0xDD => {
                    if seg.len() >= 2 {
                        self.restart_interval = u16::from_be_bytes([seg[0], seg[1]]) as usize;
                    }
                }
                0xEE => {
                    if seg.len() >= 12 && &seg[..5] == b"Adobe" {
                        self.adobe = Some(seg[11]);
                    }
                }
                0xDA => {
                    if !self.got_frame {
                        return Err("SOS before SOF".into());
                    }
                    let end = self.scan(seg, p + len)?;
                    scans += 1;
                    p = end;
                    continue;
                }
                _ => {}
            }
            p += len;
        }
        if scans == 0 {
            return Err("JPEG has no scans".into());
        }
        Ok(())
    }

    fn frame(&mut self, seg: &[u8]) -> Result<(), String> {
        if seg.len() < 6 {
            return Err("bad SOF".into());
        }
        if seg[0] != 8 {
            return Err(format!("unsupported JPEG precision {}", seg[0]));
        }
        self.height = u16::from_be_bytes([seg[1], seg[2]]) as usize;
        self.width = u16::from_be_bytes([seg[3], seg[4]]) as usize;
        let nc = seg[5] as usize;
        if self.width == 0 || self.height == 0 || !(nc == 1 || nc == 3 || nc == 4) || seg.len() < 6 + nc * 3 {
            return Err("bad JPEG frame header".into());
        }
        self.comps.clear();
        for i in 0..nc {
            let s = &seg[6 + i * 3..9 + i * 3];
            let (h, v) = ((s[1] >> 4) as usize, (s[1] & 15) as usize);
            if h == 0 || v == 0 || h > 4 || v > 4 || s[2] > 3 {
                return Err("bad JPEG sampling factors".into());
            }
            self.comps.push(Component { id: s[0], h, v, tq: s[2] as usize, dc_tbl: 0, ac_tbl: 0, pred: 0, bw: 0, bh: 0, plane: Vec::new(), coefs: Vec::new() });
        }
        self.hmax = self.comps.iter().map(|c| c.h).max().unwrap();
        self.vmax = self.comps.iter().map(|c| c.v).max().unwrap();
        self.mcux = (self.width + 8 * self.hmax - 1) / (8 * self.hmax);
        self.mcuy = (self.height + 8 * self.vmax - 1) / (8 * self.vmax);
        let bs = 8usize >> self.shift;
        for c in &mut self.comps {
            c.bw = self.mcux * c.h;
            c.bh = self.mcuy * c.v;
            c.plane = vec![128u8; c.bw * bs * c.bh * bs];
            if self.progressive {
                c.coefs = vec![0i16; c.bw * c.bh * 64];
            }
        }
        self.got_frame = true;
        Ok(())
    }

    fn dqt(&mut self, mut seg: &[u8]) -> Result<(), String> {
        while !seg.is_empty() {
            let pq = seg[0] >> 4;
            let tq = (seg[0] & 15) as usize;
            if tq > 3 {
                return Err("bad DQT".into());
            }
            let need = if pq == 0 { 65 } else { 129 };
            if seg.len() < need {
                return Err("truncated DQT".into());
            }
            for k in 0..64 {
                let v = if pq == 0 { seg[1 + k] as u16 } else { u16::from_be_bytes([seg[1 + 2 * k], seg[2 + 2 * k]]) };
                self.qt[tq][ZIGZAG[k] as usize] = v;
            }
            seg = &seg[need..];
        }
        Ok(())
    }

    fn dht(&mut self, mut seg: &[u8]) -> Result<(), String> {
        while seg.len() >= 17 {
            let tc = seg[0] >> 4;
            let th = (seg[0] & 15) as usize;
            if th > 3 || tc > 1 {
                return Err("bad DHT".into());
            }
            let mut counts = [0u8; 16];
            counts.copy_from_slice(&seg[1..17]);
            let n: usize = counts.iter().map(|c| *c as usize).sum();
            if seg.len() < 17 + n {
                return Err("truncated DHT".into());
            }
            let h = Huff::build(&counts, &seg[17..17 + n])?;
            if tc == 0 {
                self.dc[th] = h;
            } else {
                self.ac[th] = h;
            }
            seg = &seg[17 + n..];
        }
        Ok(())
    }

    fn scan(&mut self, seg: &[u8], start: usize) -> Result<usize, String> {
        if seg.is_empty() {
            return Err("bad SOS".into());
        }
        let ns = seg[0] as usize;
        if ns == 0 || ns > 4 || seg.len() < 1 + ns * 2 + 3 {
            return Err("bad SOS".into());
        }
        let mut order = Vec::with_capacity(ns);
        for i in 0..ns {
            let cs = seg[1 + i * 2];
            let t = seg[2 + i * 2];
            let ci = self.comps.iter().position(|c| c.id == cs).ok_or("SOS references unknown component")?;
            self.comps[ci].dc_tbl = (t >> 4) as usize & 3;
            self.comps[ci].ac_tbl = (t & 15) as usize & 3;
            order.push(ci);
        }
        let ss = seg[1 + ns * 2] as usize;
        let se = (seg[2 + ns * 2] as usize).min(63);
        let ah = (seg[3 + ns * 2] >> 4) as u32;
        let al = (seg[3 + ns * 2] & 15) as u32;
        let mut br = BitReader { data: self.data, pos: start, buf: 0, cnt: 0, marker: 0 };
        for c in &mut self.comps {
            c.pred = 0;
        }
        self.eob_run = 0;
        let bs = 8usize >> self.shift;
        let single = ns == 1;
        let (nx, ny) = if single {
            let c = &self.comps[order[0]];
            let cw = (self.width * c.h + self.hmax - 1) / self.hmax;
            let ch = (self.height * c.v + self.vmax - 1) / self.vmax;
            ((cw + 7) / 8, (ch + 7) / 8)
        } else {
            (self.mcux, self.mcuy)
        };
        let total = nx * ny;
        let mut todo = if self.restart_interval > 0 { self.restart_interval } else { usize::MAX };
        let mut block = [0i32; 64];
        let mut result: Result<(), String> = Ok(());
        'outer: for my in 0..ny {
            for mx in 0..nx {
                for &ci in &order {
                    let (ch, cv) = if single { (1, 1) } else { (self.comps[ci].h, self.comps[ci].v) };
                    for v in 0..cv {
                        for h in 0..ch {
                            let (bx, by) = if single { (mx, my) } else { (mx * ch + h, my * cv + v) };
                            let r = if self.progressive {
                                self.block_progressive(&mut br, ci, bx, by, ss, se, ah, al)
                            } else {
                                self.block_baseline(&mut br, ci, bx, by, bs, &mut block)
                            };
                            if let Err(e) = r {
                                result = Err(e);
                                break 'outer;
                            }
                        }
                    }
                }
                todo -= 1;
                if todo == 0 {
                    if my * nx + mx + 1 < total {
                        br.restart();
                    }
                    for c in &mut self.comps {
                        c.pred = 0;
                    }
                    self.eob_run = 0;
                    todo = self.restart_interval;
                }
            }
        }
        // Tolerate corrupt entropy data: keep what was decoded so far.
        let _ = result;
        // Position at the marker that ended the scan.
        let mut end = br.pos;
        if br.marker != 0 {
            end = br.pos.saturating_sub(2);
        } else {
            // Rewind over whole bytes still buffered; the caller resyncs on the next 0xFF.
            end = end.saturating_sub((br.cnt / 8) as usize);
        }
        Ok(end.max(start))
    }

    /// Decodes one baseline block and writes it into the component plane. `block` must be all
    /// zeros on entry and is left all zeros.
    #[inline(always)]
    fn block_baseline(&mut self, br: &mut BitReader, ci: usize, bx: usize, by: usize, bs: usize, block: &mut [i32; 64]) -> Result<(), String> {
        let comp = &mut self.comps[ci];
        let q = &self.qt[comp.tq];
        let hdc = &self.dc[comp.dc_tbl];
        let hac = &self.ac[comp.ac_tbl];
        if !hdc.valid || !hac.valid {
            return Err("missing huffman table".into());
        }
        let t = br.decode(hdc)? as u32;
        if t > 15 {
            return Err("bad DC code".into());
        }
        let diff = br.receive_extend(t);
        comp.pred = comp.pred.wrapping_add(diff);
        block[0] = comp.pred.wrapping_mul(q[0] as i32);
        // Natural-order positions written, to clear them again after the IDCT.
        let mut written = [0u8; 64];
        let mut nw = 0usize;
        let mut k = 1usize;
        while k < 64 {
            if br.cnt < 16 {
                br.fill();
            }
            let peek = (br.buf >> (64 - FAST_BITS)) as usize;
            let fac = hac.fast_ac[peek];
            if fac != 0 {
                k += ((fac >> 4) & 15) as usize;
                br.consume((fac & 15) as u32);
                if k > 63 {
                    break;
                }
                let zz = ZIGZAG[k] as usize;
                block[zz] = ((fac >> 8) as i32).wrapping_mul(q[zz] as i32);
                written[nw] = zz as u8;
                nw += 1;
                k += 1;
                continue;
            }
            let f = hac.fast[peek];
            let rs = if f != 0xFFFF {
                br.consume(hac.size[f as usize] as u32);
                hac.values[f as usize]
            } else {
                br.decode_long(hac)?
            };
            let r = (rs >> 4) as usize;
            let s = (rs & 15) as u32;
            if s == 0 {
                if r == 15 {
                    k += 16;
                    continue;
                }
                break;
            }
            k += r;
            if k > 63 {
                break;
            }
            let zz = ZIGZAG[k] as usize;
            block[zz] = br.receive_extend(s).wrapping_mul(q[zz] as i32);
            written[nw] = zz as u8;
            nw += 1;
            k += 1;
        }
        let stride = comp.bw * bs;
        let off = by * bs * stride + bx * bs;
        if off + (bs - 1) * stride + bs <= comp.plane.len() {
            put_block(block, nw > 0, bs, &mut comp.plane[off..], stride);
        }
        block[0] = 0;
        for &zz in &written[..nw] {
            block[zz as usize] = 0;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn block_progressive(&mut self, br: &mut BitReader, ci: usize, bx: usize, by: usize, ss: usize, se: usize, ah: u32, al: u32) -> Result<(), String> {
        let comp = &mut self.comps[ci];
        if bx >= comp.bw || by >= comp.bh {
            return Ok(());
        }
        let base = (by * comp.bw + bx) * 64;
        let data = &mut comp.coefs[base..base + 64];
        if ss == 0 {
            // DC scan
            if ah == 0 {
                let hdc = &self.dc[comp.dc_tbl];
                if !hdc.valid {
                    return Err("missing DC table".into());
                }
                let t = br.decode(hdc)? as u32;
                if t > 15 {
                    return Err("bad DC code".into());
                }
                let diff = br.receive_extend(t);
                comp.pred = comp.pred.wrapping_add(diff);
                data[0] = comp.pred.wrapping_shl(al) as i16;
            } else if br.bit() {
                data[0] |= (1 << al) as i16;
            }
            return Ok(());
        }
        let hac = &self.ac[comp.ac_tbl];
        if !hac.valid {
            return Err("missing AC table".into());
        }
        if ah == 0 {
            if self.eob_run > 0 {
                self.eob_run -= 1;
                return Ok(());
            }
            let mut k = ss;
            while k <= se {
                let rs = br.decode(hac)?;
                let r = (rs >> 4) as usize;
                let s = (rs & 15) as u32;
                if s == 0 {
                    if r < 15 {
                        self.eob_run = (1 << r) - 1;
                        if r > 0 {
                            self.eob_run += br.bits(r as u32) as i32;
                        }
                        break;
                    }
                    k += 16;
                } else {
                    k += r;
                    if k > 63 {
                        break;
                    }
                    data[ZIGZAG[k] as usize] = br.receive_extend(s).wrapping_shl(al) as i16;
                    k += 1;
                }
            }
        } else {
            let bit = (1i32 << al) as i16;
            if self.eob_run > 0 {
                self.eob_run -= 1;
                for k in ss..=se {
                    let p = &mut data[ZIGZAG[k] as usize];
                    if *p != 0 && br.bit() && (*p & bit) == 0 {
                        if *p > 0 {
                            *p = p.wrapping_add(bit);
                        } else {
                            *p = p.wrapping_sub(bit);
                        }
                    }
                }
            } else {
                let mut k = ss;
                while k <= se {
                    let rs = br.decode(hac)?;
                    let mut r = (rs >> 4) as i32;
                    let s = (rs & 15) as i32;
                    let mut val: i16 = 0;
                    if s == 0 {
                        if r < 15 {
                            self.eob_run = (1 << r) - 1;
                            if r > 0 {
                                self.eob_run += br.bits(r as u32) as i32;
                            }
                            r = 64;
                        }
                    } else {
                        val = if br.bit() { bit } else { -bit };
                    }
                    while k <= se {
                        let p = &mut data[ZIGZAG[k] as usize];
                        k += 1;
                        if *p != 0 {
                            if br.bit() && (*p & bit) == 0 {
                                if *p > 0 {
                                    *p = p.wrapping_add(bit);
                                } else {
                                    *p = p.wrapping_sub(bit);
                                }
                            }
                        } else {
                            if r == 0 {
                                *p = val;
                                break;
                            }
                            r -= 1;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn finish(mut self, color_transform: Option<bool>, layout: Layout) -> Result<Jpeg, String> {
        let bs = 8usize >> self.shift;
        if self.progressive {
            let mut block = [0i32; 64];
            for c in &mut self.comps {
                let q = &self.qt[c.tq];
                let stride = c.bw * bs;
                for by in 0..c.bh {
                    for bx in 0..c.bw {
                        let base = (by * c.bw + bx) * 64;
                        let co = &c.coefs[base..base + 64];
                        let mut ac = false;
                        for i in 0..64 {
                            block[i] = (co[i] as i32).wrapping_mul(q[i] as i32);
                            ac |= i > 0 && co[i] != 0;
                        }
                        put_block(&block, ac, bs, &mut c.plane[by * bs * stride + bx * bs..], stride);
                    }
                }
                c.coefs = Vec::new();
            }
        }
        let sh = self.shift;
        let out_w = (self.width + (1 << sh) - 1) >> sh;
        let out_h = (self.height + (1 << sh) - 1) >> sh;
        let nc = self.comps.len();
        let ids: Vec<u8> = self.comps.iter().map(|c| c.id).collect();
        let transform = color_transform_for(nc, self.adobe, &ids, color_transform);
        let rgba = layout == Layout::Rgba && (nc == 1 || nc == 3);
        let bpp = if rgba { 4 } else { nc };
        let mut data = vec![0u8; out_w * out_h * bpp];
        // Per-component scratch rows for upsampled components (full-resolution ones are borrowed).
        let mut up: Vec<Vec<u8>> = self.comps.iter().map(|c| if c.h == self.hmax && c.v == self.vmax { Vec::new() } else { vec![0u8; out_w + 2] }).collect();
        let mut tmp: Vec<u16> = vec![0; out_w + 4];
        for (y, o) in data.chunks_exact_mut(out_w * bpp).enumerate() {
            for (c, u) in self.comps.iter().zip(up.iter_mut()) {
                if !u.is_empty() {
                    upsample_row(c, self.hmax, self.vmax, bs, y, out_w, u, &mut tmp);
                }
            }
            let row = |ci: usize| -> &[u8] {
                let c = &self.comps[ci];
                if up[ci].is_empty() {
                    let stride = c.bw * bs;
                    &c.plane[y * stride..y * stride + out_w]
                } else {
                    &up[ci][..out_w]
                }
            };
            match (nc, rgba) {
                (1, false) => o.copy_from_slice(row(0)),
                (1, true) => gray_to_rgba(row(0), o),
                (3, _) => {
                    let (r0, r1, r2) = (row(0), row(1), row(2));
                    match (transform, rgba) {
                        (true, true) => ycc_to_rgba(r0, r1, r2, o),
                        (false, true) => planes_to_rgba(r0, r1, r2, o),
                        (true, false) => {
                            for (((px, &a), &b), &c) in o.chunks_exact_mut(3).zip(r0).zip(r1).zip(r2) {
                                px.copy_from_slice(&ycc(a, b, c));
                            }
                        }
                        (false, false) => {
                            for (((px, &a), &b), &c) in o.chunks_exact_mut(3).zip(r0).zip(r1).zip(r2) {
                                px.copy_from_slice(&[a, b, c]);
                            }
                        }
                    }
                }
                _ => {
                    let (r0, r1, r2, r3) = (row(0), row(1), row(2), row(3));
                    if transform {
                        for ((((px, &a), &b), &c), &k) in o.chunks_exact_mut(4).zip(r0).zip(r1).zip(r2).zip(r3) {
                            let [r, g, b] = ycc(a, b, c);
                            px.copy_from_slice(&[255 - r, 255 - g, 255 - b, k]);
                        }
                    } else {
                        for ((((px, &a), &b), &c), &k) in o.chunks_exact_mut(4).zip(r0).zip(r1).zip(r2).zip(r3) {
                            px.copy_from_slice(&[a, b, c, k]);
                        }
                    }
                }
            }
        }
        Ok(Jpeg { width: out_w, height: out_h, ncomp: nc, data, rgba })
    }
}

#[inline(always)]
fn ycc(y: u8, cb: u8, cr: u8) -> [u8; 3] {
    let y = ((y as i32) << 16) + 32768;
    let cb = cb as i32 - 128;
    let cr = cr as i32 - 128;
    let r = (y + 91881 * cr) >> 16;
    let g = (y - 22554 * cb - 46802 * cr) >> 16;
    let b = (y + 116130 * cb) >> 16;
    [clamp8(r), clamp8(g), clamp8(b)]
}

/// YCbCr rows → RGBA (alpha 255).
fn ycc_to_rgba(y: &[u8], cb: &[u8], cr: &[u8], out: &mut [u8]) {
    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    let done = simd::ycc_to_rgba(y, cb, cr, out);
    #[cfg(not(all(target_arch = "wasm32", target_feature = "simd128")))]
    let done = 0;
    for (((px, &a), &b), &c) in out[done * 4..].chunks_exact_mut(4).zip(&y[done..]).zip(&cb[done..]).zip(&cr[done..]) {
        let [r, g, b] = ycc(a, b, c);
        px.copy_from_slice(&[r, g, b, 255]);
    }
}

/// Three sample rows → RGBA (alpha 255).
fn planes_to_rgba(r: &[u8], g: &[u8], b: &[u8], out: &mut [u8]) {
    for (((px, &r), &g), &b) in out.chunks_exact_mut(4).zip(r).zip(g).zip(b) {
        px.copy_from_slice(&[r, g, b, 255]);
    }
}

/// Gray row → RGBA (alpha 255).
fn gray_to_rgba(g: &[u8], out: &mut [u8]) {
    for (px, &v) in out.chunks_exact_mut(4).zip(g) {
        px.copy_from_slice(&[v, v, v, 255]);
    }
}

#[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
mod simd {
    use crate::pdf::simd::{load, load64, store};
    use core::arch::wasm32::*;

    /// 8 bytes widened to `u16` lanes.
    #[inline(always)]
    fn load8(s: &[u8]) -> v128 {
        u16x8_extend_low_u8x16(load64(s))
    }

    /// Interior part of `h2_fancy` (same arithmetic), 8 source samples (16 outputs) at a time
    /// from source index 1. Returns the first source index left for the scalar loop.
    pub fn h2_fancy_interior(near: &[u8], far: &[u8], out: &mut [u8]) -> usize {
        let cw = near.len().min(far.len());
        let weighted = |i: usize| -> v128 {
            let n = load8(&near[i..i + 8]);
            i16x8_add(i16x8_add(i16x8_add(n, n), n), load8(&far[i..i + 8]))
        };
        let rnd = u16x8_splat(8);
        let mut i = 1;
        while i + 9 <= cw && 2 * i + 16 <= out.len() {
            let m = weighted(i);
            let m3 = i16x8_add(i16x8_add(m, m), m);
            let even = u16x8_shr(i16x8_add(i16x8_add(m3, weighted(i - 1)), rnd), 4);
            let odd = u16x8_shr(i16x8_add(i16x8_add(m3, weighted(i + 1)), rnd), 4);
            let lo = i16x8_shuffle::<0, 8, 1, 9, 2, 10, 3, 11>(even, odd);
            let hi = i16x8_shuffle::<4, 12, 5, 13, 6, 14, 7, 15>(even, odd);
            store(&mut out[2 * i..], u8x16_narrow_i16x8(lo, hi));
            i += 8;
        }
        i
    }

    /// 16 pixels at a time; returns how many leading pixels were converted (the caller finishes
    /// the tail). Same arithmetic as `ycc`, so results are bit-identical.
    pub fn ycc_to_rgba(y: &[u8], cb: &[u8], cr: &[u8], out: &mut [u8]) -> usize {
        let n = y.len().min(cb.len()).min(cr.len()).min(out.len() / 4) & !15;
        let c128 = i32x4_splat(128);
        let half = i32x4_splat(32768);
        let alpha = u8x16_splat(255);
        let mut i = 0;
        while i < n {
            let (yv, bv, rv) = (load(&y[i..]), load(&cb[i..]), load(&cr[i..]));
            // Widen each 16-lane u8 vector into four i32x4 quarters.
            let quarters = |v: v128| -> [v128; 4] {
                let lo = u16x8_extend_low_u8x16(v);
                let hi = u16x8_extend_high_u8x16(v);
                [u32x4_extend_low_u16x8(lo), u32x4_extend_high_u16x8(lo), u32x4_extend_low_u16x8(hi), u32x4_extend_high_u16x8(hi)]
            };
            let (yq, bq, rq) = (quarters(yv), quarters(bv), quarters(rv));
            let mut rr = [i32x4_splat(0); 4];
            let mut gg = [i32x4_splat(0); 4];
            let mut bb = [i32x4_splat(0); 4];
            for q in 0..4 {
                let yy = i32x4_add(i32x4_shl(yq[q], 16), half);
                let cbv = i32x4_sub(bq[q], c128);
                let crv = i32x4_sub(rq[q], c128);
                rr[q] = i32x4_shr(i32x4_add(yy, i32x4_mul(crv, i32x4_splat(91881))), 16);
                gg[q] = i32x4_shr(i32x4_sub(i32x4_sub(yy, i32x4_mul(cbv, i32x4_splat(22554))), i32x4_mul(crv, i32x4_splat(46802))), 16);
                bb[q] = i32x4_shr(i32x4_add(yy, i32x4_mul(cbv, i32x4_splat(116130))), 16);
            }
            // Saturating narrow i32 → i16 → u8 is exactly clamp(0, 255).
            let pack = |v: [v128; 4]| -> v128 { u8x16_narrow_i16x8(i16x8_narrow_i32x4(v[0], v[1]), i16x8_narrow_i32x4(v[2], v[3])) };
            let (r, g, b) = (pack(rr), pack(gg), pack(bb));
            // Interleave to RGBA: (r,g) and (b,a) byte pairs, then 16-bit pairs.
            let rg_lo = u8x16_shuffle::<0, 16, 1, 17, 2, 18, 3, 19, 4, 20, 5, 21, 6, 22, 7, 23>(r, g);
            let rg_hi = u8x16_shuffle::<8, 24, 9, 25, 10, 26, 11, 27, 12, 28, 13, 29, 14, 30, 15, 31>(r, g);
            let ba_lo = u8x16_shuffle::<0, 16, 1, 17, 2, 18, 3, 19, 4, 20, 5, 21, 6, 22, 7, 23>(b, alpha);
            let ba_hi = u8x16_shuffle::<8, 24, 9, 25, 10, 26, 11, 27, 12, 28, 13, 29, 14, 30, 15, 31>(b, alpha);
            let px = [
                i16x8_shuffle::<0, 8, 1, 9, 2, 10, 3, 11>(rg_lo, ba_lo),
                i16x8_shuffle::<4, 12, 5, 13, 6, 14, 7, 15>(rg_lo, ba_lo),
                i16x8_shuffle::<0, 8, 1, 9, 2, 10, 3, 11>(rg_hi, ba_hi),
                i16x8_shuffle::<4, 12, 5, 13, 6, 14, 7, 15>(rg_hi, ba_hi),
            ];
            let o = &mut out[i * 4..i * 4 + 64];
            for (k, v) in px.iter().enumerate() {
                store(&mut o[k * 16..], *v);
            }
            i += 16;
        }
        n
    }
}

/// Produces one full-resolution row of a component (linear "fancy" upsampling for 2x factors).
#[allow(clippy::too_many_arguments)]
fn upsample_row(c: &Component, hmax: usize, vmax: usize, bs: usize, y: usize, out_w: usize, out: &mut [u8], tmp: &mut [u16]) {
    let stride = c.bw * bs;
    let ph = c.bh * bs;
    let row = |r: usize| -> &[u8] {
        let r = r.min(ph - 1);
        &c.plane[r * stride..r * stride + stride]
    };
    if hmax == 2 * c.h && (vmax == 2 * c.v || vmax == c.v) {
        // Valid source samples for this component.
        let cw = ((out_w + 1) / 2).min(stride).max(1);
        // h2v1 is h2v2 with near == far: every weight scales by 4, results are identical.
        let (near, far) = if vmax == 2 * c.v {
            let cy = y / 2;
            let far = if y & 1 == 1 { (cy + 1).min(ph - 1) } else { cy.saturating_sub(1) };
            (row(cy), row(far))
        } else {
            (row(y), row(y))
        };
        h2_fancy(&near[..cw], &far[..cw], out, out_w, &mut tmp[..cw]);
        return;
    }
    // Generic nearest-neighbour.
    let sy = y * c.v / vmax;
    let src = row(sy);
    for (x, o) in out.iter_mut().enumerate().take(out_w) {
        *o = src[(x * c.h / hmax).min(stride - 1)];
    }
}

/// Horizontal 2x "fancy" upsampling of the vertically weighted row `t = 3 * near + far`: each
/// source sample gives two outputs `(3 * t + neighbour + 8) >> 4`, edges replicated.
#[inline(always)]
fn h2_fancy(near: &[u8], far: &[u8], out: &mut [u8], out_w: usize, t: &mut [u16]) {
    let cw = t.len();
    for ((t, &n), &f) in t.iter_mut().zip(near).zip(far) {
        *t = 3 * n as u16 + f as u16;
    }
    let t = &t[..];
    let put = |out: &mut [u8], i: usize, l: u16, m: u16, r: u16| {
        if 2 * i < out_w {
            out[2 * i] = ((3 * m + l + 8) >> 4) as u8;
        }
        if 2 * i + 1 < out_w {
            out[2 * i + 1] = ((3 * m + r + 8) >> 4) as u8;
        }
    };
    if cw == 1 {
        put(out, 0, t[0], t[0], t[0]);
        return;
    }
    put(out, 0, t[0], t[0], t[1]);
    // Interior: both outputs always inside `out_w` (2 * (cw - 1) < out_w).
    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    let start = simd::h2_fancy_interior(near, far, out);
    #[cfg(not(all(target_arch = "wasm32", target_feature = "simd128")))]
    let start = 1;
    if start < cw - 1 {
        for (o, w) in out[2 * start..2 * (cw - 1)].chunks_exact_mut(2).zip(t[start - 1..].windows(3)) {
            let m = 3 * w[1];
            o[0] = ((m + w[0] + 8) >> 4) as u8;
            o[1] = ((m + w[2] + 8) >> 4) as u8;
        }
    }
    put(out, cw - 1, t[cw - 2], t[cw - 1], t[cw - 1]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idct_dc_only() {
        let mut d = [0i32; 64];
        d[0] = 80; // -> 80/8 = 10 above mid-gray
        let mut out = [0u8; 64];
        idct8(&d, &mut out, 8);
        assert!(out.iter().all(|&v| v == 138), "{:?}", &out[..8]);
        let mut o4 = [0u8; 16];
        idct_small(&d, 4, &mut o4, 4);
        assert!(o4.iter().all(|&v| v == 138));
    }

    /// The scalar integer IDCT this decoder used before the lane-parallel one (libjpeg
    /// `jidctint`, 12-bit constants): [`idct8`] must match it exactly.
    fn idct8_scalar(d: &[i32; 64], out: &mut [u8], stride: usize) {
        const fn f2f(x: f64) -> i32 {
            (x * 4096.0 + 0.5) as i32
        }
        fn idct1d(s: [i32; 8]) -> ([i32; 4], [i32; 4]) {
            let p1 = (s[2] + s[6]) * f2f(0.5411961);
            let t2 = p1 + s[6] * -f2f(1.847759065);
            let t3 = p1 + s[2] * f2f(0.765366865);
            let t0 = (s[0] + s[4]) << 12;
            let t1 = (s[0] - s[4]) << 12;
            let x = [t0 + t3, t1 + t2, t1 - t2, t0 - t3];
            let (t0, t1, t2, t3) = (s[7], s[5], s[3], s[1]);
            let (p3, p4, p1, p2) = (t0 + t2, t1 + t3, t0 + t3, t1 + t2);
            let p5 = (p3 + p4) * f2f(1.175875602);
            let p1 = p5 + p1 * -f2f(0.899976223);
            let p2 = p5 + p2 * -f2f(2.562915447);
            let p3 = p3 * -f2f(1.961570560);
            let p4 = p4 * -f2f(0.390180644);
            let t = [t0 * f2f(0.298631336) + p1 + p3, t1 * f2f(2.053119869) + p2 + p4, t2 * f2f(3.072711026) + p2 + p3, t3 * f2f(1.501321110) + p1 + p4];
            (x, t)
        }
        let mut v = [0i32; 64];
        for i in 0..8 {
            let (x, t) = idct1d(std::array::from_fn(|r| d[i + r * 8]));
            for k in 0..4 {
                v[i + k * 8] = (x[k] + 512 + t[3 - k]) >> 10;
                v[i + (7 - k) * 8] = (x[k] + 512 - t[3 - k]) >> 10;
            }
        }
        for r in 0..8 {
            let (x, t) = idct1d(std::array::from_fn(|c| v[r * 8 + c]));
            let bias = 65536 + (128 << 17);
            for k in 0..4 {
                out[r * stride + k] = clamp8((x[k] + bias + t[3 - k]) >> 17);
                out[r * stride + 7 - k] = clamp8((x[k] + bias - t[3 - k]) >> 17);
            }
        }
    }

    fn lcg(seed: &mut u32) -> u32 {
        *seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        *seed >> 8
    }

    #[test]
    fn idct8_matches_scalar_reference() {
        let mut seed = 7u32;
        for case in 0..4000 {
            let mut d = [0i32; 64];
            // Sparse low-frequency blocks (typical), dense blocks, and extreme magnitudes.
            let (count, range) = match case % 4 {
                0 => (6, 64),
                1 => (64, 256),
                2 => (12, 2048),
                _ => (64, 1024),
            };
            for _ in 0..count {
                let i = (lcg(&mut seed) % 64) as usize;
                d[i] = (lcg(&mut seed) % (2 * range + 1)) as i32 - range as i32;
            }
            let (mut a, mut b) = ([0u8; 80], [0u8; 80]);
            idct8(&d, &mut a, 10);
            idct8_scalar(&d, &mut b, 10);
            assert_eq!(a, b, "case {case}: {d:?}");
        }
    }

    #[test]
    fn dc_only_blocks_match_full_idct() {
        for dc in -2100..=2100 {
            let mut d = [0i32; 64];
            d[0] = dc;
            let (mut a, mut b) = ([0u8; 64], [0u8; 64]);
            put_block(&d, false, 8, &mut a, 8);
            idct8_scalar(&d, &mut b, 8);
            assert_eq!(a, b, "dc {dc}");
        }
    }

    /// Test images: 64x48 (37x29 for `odd`) gradients, red = x, green = y, blue = 128, made with
    /// ImageMagick (quality 92) in the layout their name says.
    const FIXTURES: [(&str, &[u8]); 10] = [
        ("rgb420", include_bytes!("testdata/jpeg/rgb420.jpg")),
        ("rgb422", include_bytes!("testdata/jpeg/rgb422.jpg")),
        ("rgb411", include_bytes!("testdata/jpeg/rgb411.jpg")),
        ("rgb440", include_bytes!("testdata/jpeg/rgb440.jpg")),
        ("rgb444_restart", include_bytes!("testdata/jpeg/rgb444_restart.jpg")),
        ("rgb420_progressive", include_bytes!("testdata/jpeg/rgb420_progressive.jpg")),
        ("rgb420_odd", include_bytes!("testdata/jpeg/rgb420_odd.jpg")),
        ("gray", include_bytes!("testdata/jpeg/gray.jpg")),
        ("gray_progressive", include_bytes!("testdata/jpeg/gray_progressive.jpg")),
        ("cmyk", include_bytes!("testdata/jpeg/cmyk.jpg")),
    ];

    fn fnv(data: &[u8]) -> u64 {
        data.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3))
    }

    /// Expected samples of a fixture at (x, y): the source gradient, as gray (Rec. 709 luma) or
    /// as Adobe CMYK (inverted, as stored) for 1 and 4 components.
    fn gradient(n: usize, w: usize, h: usize, x: usize, y: usize) -> Vec<i32> {
        let r = ((x * 255 + (w - 1) / 2) / (w - 1)) as f64;
        let g = ((y * 255 + (h - 1) / 2) / (h - 1)) as f64;
        let b = 128.0;
        match n {
            1 => vec![(0.2126 * r + 0.7152 * g + 0.0722 * b).round() as i32],
            3 => vec![r as i32, g as i32, b as i32],
            _ => {
                let (r, g, b) = (r / 255.0, g / 255.0, b / 255.0);
                let k = 1.0 - r.max(g).max(b);
                let c = |v: f64| (1.0 - v - k) / (1.0 - k);
                [c(r), c(g), c(b), k].iter().map(|v| (255.0 * (1.0 - v)).round() as i32).collect()
            }
        }
    }

    #[test]
    fn fixtures_decode_to_their_gradient() {
        for (name, data) in FIXTURES {
            let j = decode(data, 0, None).unwrap();
            let (w, h, n) = (j.width, j.height, j.ncomp);
            assert_eq!((w, h), if name.ends_with("odd") { (37, 29) } else { (64, 48) }, "{name}");
            assert_eq!(n, if name.starts_with("gray") { 1 } else if name == "cmyk" { 4 } else { 3 }, "{name}");
            let (mut sum, mut max) = (0, 0);
            for y in 0..h {
                for x in 0..w {
                    for (c, e) in gradient(n, w, h, x, y).into_iter().enumerate() {
                        let d = (j.data[(y * w + x) * n + c] as i32 - e).abs();
                        sum += d;
                        max = max.max(d);
                    }
                }
            }
            let mean = sum as f64 / (w * h * n) as f64;
            assert!(mean < 2.5 && max <= 10, "{name}: mean error {mean:.2}, max {max}");
        }
    }

    /// FNV-1a hashes of each fixture's samples at scale 1, 1/2, 1/4 and 1/8, as decoded before
    /// the decoder's hot paths were vectorised (the output is meant to stay bit-identical).
    const GOLDEN: [(&str, [u64; 4]); 10] = [
        ("rgb420", [0xba6a644de53d5d5e, 0x62863ed6f2ea113a, 0x405c6f7213c8229f, 0x74c1eb1807cb1001]),
        ("rgb422", [0xcd1f2e64f3cd8039, 0xfc9cbf37d4e3e563, 0xd7358673576c65d6, 0x3e4bbfd8d837c7ac]),
        ("rgb411", [0x2a9b8b0b07e4ab83, 0xc666cd3dfa49e33f, 0x515bfdbcc18c5170, 0xeb638a3b0bfa1d4a]),
        ("rgb440", [0xc14fc111bb8e0604, 0x4e653a5a63530bfe, 0xca0db74eb298b3e3, 0x810d1da199639492]),
        ("rgb444_restart", [0x30655c10df226e54, 0x11f0cbfdba709a49, 0x22b2046b216e4844, 0xb02188898087db51]),
        ("rgb420_progressive", [0xba6a644de53d5d5e, 0x62863ed6f2ea113a, 0x405c6f7213c8229f, 0x74c1eb1807cb1001]),
        ("rgb420_odd", [0x5a5a9e8cdc7a668a, 0x6364053890f7bb95, 0x511b075bf6a17183, 0x9067182bb4fcc265]),
        ("gray", [0x5ee63cbc222ad562, 0x644c4a7a8e5293a2, 0xfd3b1e29ddc1929b, 0xf1316359aac86947]),
        ("gray_progressive", [0x5ee63cbc222ad562, 0x644c4a7a8e5293a2, 0xfd3b1e29ddc1929b, 0xf1316359aac86947]),
        ("cmyk", [0x837aa1dd374d6c56, 0x1c4a2e91ff4953c1, 0xd6435b0436562cfc, 0xfe378933a0715226]),
    ];

    #[test]
    fn fixtures_match_golden_output() {
        for ((name, data), (golden_name, hashes)) in FIXTURES.iter().zip(GOLDEN) {
            assert_eq!(*name, golden_name);
            for shift in 0..4u32 {
                let j = decode(data, shift, None).unwrap();
                let (w, h): (usize, usize) = if name.ends_with("odd") { (37, 29) } else { (64, 48) };
                assert_eq!((j.width, j.height), (w.div_ceil(1 << shift), h.div_ceil(1 << shift)), "{name} 1/{}", 1 << shift);
                assert_eq!(fnv(&j.data), hashes[shift as usize], "{name} 1/{}", 1 << shift);
            }
        }
    }

    #[test]
    fn rgba_layout_matches_interleaved() {
        for (name, data) in FIXTURES {
            for shift in 0..4 {
                for ct in [None, Some(true), Some(false)] {
                    let a = decode(data, shift, ct).unwrap();
                    let b = decode_with(data, shift, ct, Layout::Rgba).unwrap();
                    assert!(!a.rgba);
                    assert_eq!((a.width, a.height, a.ncomp), (b.width, b.height, b.ncomp));
                    let expected: Vec<u8> = match a.ncomp {
                        1 => a.data.iter().flat_map(|&g| [g, g, g, 255]).collect(),
                        3 => a.data.chunks_exact(3).flat_map(|p| [p[0], p[1], p[2], 255]).collect(),
                        _ => a.data.clone(),
                    };
                    assert_eq!(b.rgba, a.ncomp != 4, "{name}");
                    assert!(b.data == expected, "{name} shift {shift} ct {ct:?}");
                }
            }
        }
    }

    #[test]
    fn color_transform_override() {
        // Without the YCbCr -> RGB transform the 4:4:4 image comes out as raw Y, Cb, Cr.
        let (_, data) = FIXTURES[4];
        let rgb = decode(data, 0, None).unwrap();
        let ycc = decode(data, 0, Some(false)).unwrap();
        assert_eq!(fnv(&decode(data, 0, Some(true)).unwrap().data), fnv(&rgb.data));
        let (r, g, b) = (rgb.data[0] as f64, rgb.data[1] as f64, rgb.data[2] as f64);
        assert!((ycc.data[0] as f64 - (0.299 * r + 0.587 * g + 0.114 * b)).abs() <= 2.0);
        assert!((ycc.data[2] as f64 - (128.0 + 0.5 * r - 0.418688 * g - 0.081312 * b)).abs() <= 2.0);
    }

    #[test]
    fn probe_reads_frame_header() {
        let info = |i: usize| probe(FIXTURES[i].1).unwrap();
        assert_eq!(info(0), Info { width: 64, height: 48, ncomp: 3, precision: 8, sof: 0xC0 });
        assert_eq!(info(5).sof, 0xC2);
        assert_eq!((info(6).width, info(6).height), (37, 29));
        assert_eq!(info(7).ncomp, 1);
        assert_eq!(info(9).ncomp, 4);
        assert_eq!(probe(b""), None);
        assert_eq!(probe(b"\x89PNG\r\n\x1a\n"), None);
        assert_eq!(probe(&FIXTURES[0].1[..20]), None);
    }

    #[test]
    fn corrupt_input_never_panics() {
        let mut seed = 99u32;
        for (_, data) in FIXTURES {
            for cut in (2..data.len()).step_by(37) {
                for layout in [Layout::Interleaved, Layout::Rgba] {
                    let _ = decode_with(&data[..cut], 0, None, layout);
                }
            }
            for _ in 0..60 {
                let mut d = data.to_vec();
                for _ in 0..1 + lcg(&mut seed) % 4 {
                    let i = (lcg(&mut seed) as usize) % d.len();
                    d[i] = lcg(&mut seed) as u8;
                }
                for shift in [0, 2] {
                    let _ = decode_with(&d, shift, None, Layout::Rgba);
                }
            }
        }
    }

    #[test]
    fn idct_matches_reference() {
        // Compare the integer IDCT against a direct floating-point evaluation.
        let mut d = [0i32; 64];
        let mut seed = 12345u32;
        for (i, v) in d.iter_mut().enumerate() {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let r = ((seed >> 16) % 61) as i32 - 30;
            *v = if i < 20 { r * 8 } else { 0 };
        }
        let mut out = [0u8; 64];
        idct8(&d, &mut out, 8);
        for y in 0..8 {
            for x in 0..8 {
                let mut s = 0.0f64;
                for v in 0..8 {
                    for u in 0..8 {
                        let cu = if u == 0 { std::f64::consts::FRAC_1_SQRT_2 } else { 1.0 };
                        let cv = if v == 0 { std::f64::consts::FRAC_1_SQRT_2 } else { 1.0 };
                        s += cu * cv * d[v * 8 + u] as f64 * ((2 * x + 1) as f64 * u as f64 * std::f64::consts::PI / 16.0).cos() * ((2 * y + 1) as f64 * v as f64 * std::f64::consts::PI / 16.0).cos();
                    }
                }
                let expect = (s / 4.0 + 128.0).round().clamp(0.0, 255.0) as i32;
                assert!((out[y * 8 + x] as i32 - expect).abs() <= 1, "({x},{y}) {} vs {}", out[y * 8 + x], expect);
            }
        }
    }
}
