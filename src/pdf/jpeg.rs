//! JPEG (DCTDecode) decoder written from scratch: baseline, extended-sequential and progressive
//! Huffman JPEG, 8-bit, 1/3/4 components, arbitrary sampling factors, restart intervals,
//! Adobe APP14 colour transforms and DCT-domain downscaling (1/2, 1/4, 1/8).

pub struct Jpeg {
    pub width: usize,
    pub height: usize,
    pub ncomp: usize,
    /// Interleaved samples, `ncomp` bytes per pixel. 3 components are RGB, 4 are CMYK
    /// (as stored: libjpeg convention, i.e. YCCK already converted to CMYK), 1 is gray.
    pub data: Vec<u8>,
}

const ZIGZAG: [u8; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20, 13, 6, 7, 14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59, 52,
    45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

struct Huff {
    fast: [u16; 512],
    size: [u8; 257],
    values: [u8; 256],
    maxcode: [u32; 18],
    delta: [i32; 17],
    valid: bool,
}

impl Huff {
    fn empty() -> Huff {
        Huff { fast: [0xFFFF; 512], size: [0; 257], values: [0; 256], maxcode: [0; 18], delta: [0; 17], valid: false }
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
            let s = h.size[i] as usize;
            if s <= 9 {
                let c = (codes[i] << (9 - s)) as usize;
                let m = 1usize << (9 - s);
                for j in 0..m {
                    h.fast[c + j] = i as u16;
                }
            }
        }
        h.values[..values.len().min(256)].copy_from_slice(&values[..values.len().min(256)]);
        h.valid = true;
        Ok(h)
    }
}

struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    buf: u32,
    cnt: i32,
    marker: u8,
}

impl<'a> BitReader<'a> {
    #[inline(always)]
    fn fill(&mut self) {
        while self.cnt <= 24 {
            let mut b = 0u32;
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
                    b = v as u32;
                }
            }
            self.buf |= b << (24 - self.cnt);
            self.cnt += 8;
        }
    }
    #[inline(always)]
    fn bits(&mut self, n: u32) -> u32 {
        if n == 0 {
            return 0;
        }
        if self.cnt < n as i32 {
            self.fill();
        }
        let v = self.buf >> (32 - n);
        self.buf <<= n;
        self.cnt -= n as i32;
        v
    }
    #[inline(always)]
    fn bit(&mut self) -> bool {
        if self.cnt < 1 {
            self.fill();
        }
        let v = self.buf & 0x8000_0000 != 0;
        self.buf <<= 1;
        self.cnt -= 1;
        v
    }
    #[inline(always)]
    fn receive_extend(&mut self, n: u32) -> i32 {
        if n == 0 {
            return 0;
        }
        let v = self.bits(n) as i32;
        if v < (1 << (n - 1)) { v - (1 << n) + 1 } else { v }
    }
    #[inline(always)]
    fn decode(&mut self, h: &Huff) -> Result<u8, String> {
        if self.cnt < 16 {
            self.fill();
        }
        let c = (self.buf >> 23) as usize;
        let k = h.fast[c];
        if k != 0xFFFF {
            let s = h.size[k as usize] as u32;
            self.buf <<= s;
            self.cnt -= s as i32;
            return Ok(h.values[k as usize]);
        }
        let temp = self.buf >> 16;
        let mut k = 10usize;
        while k < 17 && temp >= h.maxcode[k] {
            k += 1;
        }
        if k >= 17 {
            return Err("bad huffman code".into());
        }
        let c = ((self.buf >> (32 - k)) as i32 & ((1 << k) - 1)) + h.delta[k];
        self.buf <<= k;
        self.cnt -= k as i32;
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
    if (v as u32) > 255 {
        if v < 0 { 0 } else { 255 }
    } else {
        v as u8
    }
}

/// Integer 8x8 inverse DCT (jidctint-style, 12-bit constants).
fn idct8(d: &[i32; 64], out: &mut [u8], stride: usize) {
    const fn f2f(x: f64) -> i32 {
        (x * 4096.0 + 0.5) as i32
    }
    #[inline(always)]
    fn idct1d(s0: i32, s1: i32, s2: i32, s3: i32, s4: i32, s5: i32, s6: i32, s7: i32) -> (i32, i32, i32, i32, i32, i32, i32, i32) {
        let p2 = s2;
        let p3 = s6;
        let p1 = (p2 + p3) * f2f(0.5411961);
        let t2 = p1 + p3 * (-f2f(1.847759065));
        let t3 = p1 + p2 * f2f(0.765366865);
        let p2 = s0;
        let p3 = s4;
        let t0 = (p2 + p3) << 12;
        let t1 = (p2 - p3) << 12;
        let x0 = t0 + t3;
        let x3 = t0 - t3;
        let x1 = t1 + t2;
        let x2 = t1 - t2;
        let t0 = s7;
        let t1 = s5;
        let t2 = s3;
        let t3 = s1;
        let p3 = t0 + t2;
        let p4 = t1 + t3;
        let p1 = t0 + t3;
        let p2 = t1 + t2;
        let p5 = (p3 + p4) * f2f(1.175875602);
        let t0 = t0 * f2f(0.298631336);
        let t1 = t1 * f2f(2.053119869);
        let t2 = t2 * f2f(3.072711026);
        let t3 = t3 * f2f(1.501321110);
        let p1 = p5 + p1 * (-f2f(0.899976223));
        let p2 = p5 + p2 * (-f2f(2.562915447));
        let p3 = p3 * (-f2f(1.961570560));
        let p4 = p4 * (-f2f(0.390180644));
        let t3 = t3 + p1 + p4;
        let t2 = t2 + p2 + p3;
        let t1 = t1 + p2 + p4;
        let t0 = t0 + p1 + p3;
        (x0, x1, x2, x3, t0, t1, t2, t3)
    }
    let mut v = [0i32; 64];
    for i in 0..8 {
        if d[i + 8] == 0 && d[i + 16] == 0 && d[i + 24] == 0 && d[i + 32] == 0 && d[i + 40] == 0 && d[i + 48] == 0 && d[i + 56] == 0 {
            let dc = d[i] << 2;
            for r in 0..8 {
                v[i + r * 8] = dc;
            }
        } else {
            let (x0, x1, x2, x3, t0, t1, t2, t3) = idct1d(d[i], d[i + 8], d[i + 16], d[i + 24], d[i + 32], d[i + 40], d[i + 48], d[i + 56]);
            let (x0, x1, x2, x3) = (x0 + 512, x1 + 512, x2 + 512, x3 + 512);
            v[i] = (x0 + t3) >> 10;
            v[i + 56] = (x0 - t3) >> 10;
            v[i + 8] = (x1 + t2) >> 10;
            v[i + 48] = (x1 - t2) >> 10;
            v[i + 16] = (x2 + t1) >> 10;
            v[i + 40] = (x2 - t1) >> 10;
            v[i + 24] = (x3 + t0) >> 10;
            v[i + 32] = (x3 - t0) >> 10;
        }
    }
    for r in 0..8 {
        let s = &v[r * 8..r * 8 + 8];
        let (x0, x1, x2, x3, t0, t1, t2, t3) = idct1d(s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]);
        let bias = 65536 + (128 << 17);
        let (x0, x1, x2, x3) = (x0 + bias, x1 + bias, x2 + bias, x3 + bias);
        let o = &mut out[r * stride..r * stride + 8];
        o[0] = clamp8((x0 + t3) >> 17);
        o[7] = clamp8((x0 - t3) >> 17);
        o[1] = clamp8((x1 + t2) >> 17);
        o[6] = clamp8((x1 - t2) >> 17);
        o[2] = clamp8((x2 + t1) >> 17);
        o[5] = clamp8((x2 - t1) >> 17);
        o[3] = clamp8((x3 + t0) >> 17);
        o[4] = clamp8((x3 - t0) >> 17);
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

/// Decodes a JPEG. `shift` (0..=3) selects a 1/2^shift downscaled decode.
/// `color_transform` overrides the YCbCr/YCCK detection (PDF /ColorTransform).
pub fn decode(data: &[u8], shift: u32, color_transform: Option<bool>) -> Result<Jpeg, String> {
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
    d.finish(color_transform)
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
            // Rewind over unread whole bytes still in the bit buffer is unnecessary: resync on 0xFF.
            end = end.saturating_sub((br.cnt.max(0) / 8) as usize);
        }
        Ok(end.max(start))
    }

    #[inline(always)]
    fn block_baseline(&mut self, br: &mut BitReader, ci: usize, bx: usize, by: usize, bs: usize, block: &mut [i32; 64]) -> Result<(), String> {
        let comp = &mut self.comps[ci];
        let q = &self.qt[comp.tq];
        let hdc = &self.dc[comp.dc_tbl];
        let hac = &self.ac[comp.ac_tbl];
        if !hdc.valid || !hac.valid {
            return Err("missing huffman table".into());
        }
        *block = [0i32; 64];
        let t = br.decode(hdc)? as u32;
        if t > 15 {
            return Err("bad DC code".into());
        }
        let diff = br.receive_extend(t);
        comp.pred += diff;
        block[0] = comp.pred * q[0] as i32;
        let mut k = 1usize;
        while k < 64 {
            let rs = br.decode(hac)?;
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
            block[zz] = br.receive_extend(s) * q[zz] as i32;
            k += 1;
        }
        let stride = comp.bw * bs;
        let off = by * bs * stride + bx * bs;
        if off + (bs - 1) * stride + bs > comp.plane.len() {
            return Ok(());
        }
        let out = &mut comp.plane[off..];
        match bs {
            8 => idct8(block, out, stride),
            4 => idct_small(block, 4, out, stride),
            2 => idct_small(block, 2, out, stride),
            _ => out[0] = clamp8(((block[0] + 4) >> 3) + 128),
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
                comp.pred += diff;
                data[0] = (comp.pred << al) as i16;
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
                    data[ZIGZAG[k] as usize] = (br.receive_extend(s) << al) as i16;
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
                            *p += bit;
                        } else {
                            *p -= bit;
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
                                    *p += bit;
                                } else {
                                    *p -= bit;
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

    fn finish(mut self, color_transform: Option<bool>) -> Result<Jpeg, String> {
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
                        for i in 0..64 {
                            block[i] = co[i] as i32 * q[i] as i32;
                        }
                        let out = &mut c.plane[by * bs * stride + bx * bs..];
                        match bs {
                            8 => idct8(&block, out, stride),
                            4 => idct_small(&block, 4, out, stride),
                            2 => idct_small(&block, 2, out, stride),
                            _ => out[0] = clamp8(((block[0] + 4) >> 3) + 128),
                        }
                    }
                }
                c.coefs = Vec::new();
            }
        }
        let sh = self.shift;
        let out_w = (self.width + (1 << sh) - 1) >> sh;
        let out_h = (self.height + (1 << sh) - 1) >> sh;
        let nc = self.comps.len();
        let transform = match nc {
            3 => color_transform.unwrap_or_else(|| match self.adobe {
                Some(0) => false,
                Some(_) => true,
                None => !(self.comps[0].id == b'R' && self.comps[1].id == b'G' && self.comps[2].id == b'B'),
            }),
            4 => color_transform.unwrap_or(matches!(self.adobe, Some(2))),
            _ => false,
        };
        let mut data = vec![0u8; out_w * out_h * nc];
        let mut rows: Vec<Vec<u8>> = (0..nc).map(|_| vec![0u8; out_w + 2]).collect();
        let mut tmp: Vec<i32> = vec![0; out_w + 4];
        for y in 0..out_h {
            for (ci, c) in self.comps.iter().enumerate() {
                upsample_row(c, self.hmax, self.vmax, bs, y, out_w, &mut rows[ci], &mut tmp);
            }
            let o = &mut data[y * out_w * nc..(y + 1) * out_w * nc];
            match nc {
                1 => o.copy_from_slice(&rows[0][..out_w]),
                3 => {
                    let (r0, r1, r2) = (&rows[0][..out_w], &rows[1][..out_w], &rows[2][..out_w]);
                    if transform {
                        for (x, px) in o.chunks_exact_mut(3).enumerate() {
                            let (r, g, b) = ycc(r0[x], r1[x], r2[x]);
                            px[0] = r;
                            px[1] = g;
                            px[2] = b;
                        }
                    } else {
                        for (x, px) in o.chunks_exact_mut(3).enumerate() {
                            px[0] = r0[x];
                            px[1] = r1[x];
                            px[2] = r2[x];
                        }
                    }
                }
                _ => {
                    let (r0, r1, r2, r3) = (&rows[0][..out_w], &rows[1][..out_w], &rows[2][..out_w], &rows[3][..out_w]);
                    if transform {
                        for (x, px) in o.chunks_exact_mut(4).enumerate() {
                            let (r, g, b) = ycc(r0[x], r1[x], r2[x]);
                            px[0] = 255 - r;
                            px[1] = 255 - g;
                            px[2] = 255 - b;
                            px[3] = r3[x];
                        }
                    } else {
                        for (x, px) in o.chunks_exact_mut(4).enumerate() {
                            px[0] = r0[x];
                            px[1] = r1[x];
                            px[2] = r2[x];
                            px[3] = r3[x];
                        }
                    }
                }
            }
        }
        Ok(Jpeg { width: out_w, height: out_h, ncomp: nc, data })
    }
}

#[inline(always)]
fn ycc(y: u8, cb: u8, cr: u8) -> (u8, u8, u8) {
    let y = ((y as i32) << 16) + 32768;
    let cb = cb as i32 - 128;
    let cr = cr as i32 - 128;
    let r = (y + 91881 * cr) >> 16;
    let g = (y - 22554 * cb - 46802 * cr) >> 16;
    let b = (y + 116130 * cb) >> 16;
    (clamp8(r), clamp8(g), clamp8(b))
}

/// Produces one full-resolution row of a component (linear "fancy" upsampling for 2x factors).
#[allow(clippy::too_many_arguments)]
fn upsample_row(c: &Component, hmax: usize, vmax: usize, bs: usize, y: usize, out_w: usize, out: &mut [u8], tmp: &mut [i32]) {
    let stride = c.bw * bs;
    let ph = c.bh * bs;
    let row = |r: usize| -> &[u8] { &c.plane[r.min(ph - 1) * stride..r.min(ph - 1) * stride + stride] };
    if c.h == hmax && c.v == vmax {
        let n = out_w.min(stride);
        out[..n].copy_from_slice(&row(y)[..n]);
        return;
    }
    if hmax == 2 * c.h && (vmax == 2 * c.v || vmax == c.v) {
        // Valid source samples for this component.
        let cw = ((out_w + 1) / 2).min(stride).max(1);
        if vmax == 2 * c.v {
            let cy = y / 2;
            let ch = ((ph).max(1)) - 1;
            let far = if y & 1 == 1 { (cy + 1).min(ch) } else { cy.saturating_sub(1) };
            let (near, far) = (row(cy), row(far));
            for i in 0..cw {
                tmp[i] = 3 * near[i] as i32 + far[i] as i32;
            }
            for i in 0..cw {
                let t = tmp[i];
                let l = tmp[i.saturating_sub(1)];
                let r = tmp[(i + 1).min(cw - 1)];
                if 2 * i < out_w {
                    out[2 * i] = ((3 * t + l + 8) >> 4) as u8;
                }
                if 2 * i + 1 < out_w {
                    out[2 * i + 1] = ((3 * t + r + 8) >> 4) as u8;
                }
            }
        } else {
            let src = row(y);
            for i in 0..cw {
                let t = src[i] as i32;
                let l = src[i.saturating_sub(1)] as i32;
                let r = src[(i + 1).min(cw - 1)] as i32;
                if 2 * i < out_w {
                    out[2 * i] = ((3 * t + l + 2) >> 2) as u8;
                }
                if 2 * i + 1 < out_w {
                    out[2 * i + 1] = ((3 * t + r + 2) >> 2) as u8;
                }
            }
        }
        return;
    }
    // Generic nearest-neighbour.
    let sy = y * c.v / vmax;
    let src = row(sy);
    for (x, o) in out.iter_mut().enumerate().take(out_w) {
        *o = src[(x * c.h / hmax).min(stride - 1)];
    }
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

    #[test]
    fn ycc_gray_is_identity() {
        assert_eq!(ycc(100, 128, 128), (100, 100, 100));
        assert_eq!(ycc(255, 128, 128), (255, 255, 255));
    }
}
