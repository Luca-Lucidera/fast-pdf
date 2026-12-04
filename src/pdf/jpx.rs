//! JPEG 2000 (JPXDecode) decoder written from scratch (ISO/IEC 15444-1 Part 1).
//!
//! Supports both JP2 file-format containers (`jp2h`/`ihdr`/`bpcc`/`colr`/`pclr`/`cmap`/`cdef`/
//! `jp2c`) and raw J2K codestreams (`0xFF4F` SOC), all 5 progression orders (`LRCP`, `RLCP`,
//! `RPCL`, `PCRL`, `CPRL`) plus `POC`, `PPM`/`PPT` packed packet headers, `RGN` MaxShift ROI,
//! Tier-1 EBCOT (MQ arithmetic coder, raw bypass, reset, termall, vertically causal, segmark),
//! scalar derived/expounded dequantization, reversible 5/3 and irreversible 9/7 DWT, RCT and ICT
//! multi-component transforms, component subsampling, and grayscale/RGB/sYCC/CMYK/alpha images.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JpxColorSpace {
    Gray,
    Rgb,
    Cmyk,
    Unknown,
}

pub struct JpxImage {
    pub width: usize,
    pub height: usize,
    /// Number of colour components per pixel in `data` (1, 3, or 4; alpha separated into `alpha`).
    pub ncomp: usize,
    pub color_space: JpxColorSpace,
    /// Interleaved 8-bit colour samples (`width * height * ncomp`).
    pub data: Vec<u8>,
    /// Optional 8-bit opacity channel extracted from JP2 `cdef` (`width * height`).
    pub alpha: Option<Vec<u8>>,
    /// True if `alpha` is premultiplied (`cdef` type 2).
    pub alpha_premultiplied: bool,
    /// Optional embedded ICC profile bytes from JP2 `colr` (method 2 or 3).
    pub icc_profile: Option<Vec<u8>>,
}

// ------------------------------------------------------------------------------------------
// Byte-reading & integer math helpers
// ------------------------------------------------------------------------------------------

#[inline]
fn u16_be(b: &[u8], o: usize) -> u16 {
    u16::from_be_bytes([b[o], b[o + 1]])
}

#[inline]
fn u32_be(b: &[u8], o: usize) -> u32 {
    u32::from_be_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

#[inline]
fn u64_be(b: &[u8], o: usize) -> u64 {
    u64::from_be_bytes([b[o], b[o + 1], b[o + 2], b[o + 3], b[o + 4], b[o + 5], b[o + 6], b[o + 7]])
}

#[inline]
fn ceil_div(a: i64, b: i64) -> i64 {
    debug_assert!(b > 0);
    if a >= 0 { (a + b - 1) / b } else { a / b }
}

#[inline]
fn floor_div(a: i64, b: i64) -> i64 {
    debug_assert!(b > 0);
    if a >= 0 { a / b } else { (a - b + 1) / b }
}

#[inline]
fn floor_log2(v: u32) -> u32 {
    if v <= 1 { 0 } else { 31 - v.leading_zeros() }
}

// ------------------------------------------------------------------------------------------
// JP2 container parsing
// ------------------------------------------------------------------------------------------

const JP2_SIG: [u8; 12] = [0x00, 0x00, 0x00, 0x0C, b'j', b'P', b' ', b' ', 0x0D, 0x0A, 0x87, 0x0A];

#[derive(Default)]
struct Jp2Meta {
    enum_cs: Option<u32>,
    icc_profile: Option<Vec<u8>>,
    palette: Option<Jp2Palette>,
    cmap: Vec<(u16, u8, u8)>,
    cdef: Vec<(u16, u16, u16)>,
}

struct Jp2Palette {
    ne: usize,
    npc: usize,
    depths: Vec<(bool, u8)>,
    entries: Vec<i32>,
}

fn parse_jp2<'a>(data: &'a [u8]) -> Result<(&'a [u8], Jp2Meta), String> {
    let mut meta = Jp2Meta::default();
    let mut codestream: Option<&'a [u8]> = None;
    let mut p = 0usize;
    while p + 8 <= data.len() {
        let mut lbox = u32_be(data, p) as u64;
        let tbox = &data[p + 4..p + 8];
        let mut hdr = 8usize;
        if lbox == 1 {
            if p + 16 > data.len() {
                break;
            }
            lbox = u64_be(data, p + 8);
            hdr = 16;
        } else if lbox == 0 {
            lbox = (data.len() - p) as u64;
        }
        if lbox < hdr as u64 {
            break;
        }
        let end = (p as u64 + lbox).min(data.len() as u64) as usize;
        let payload = &data[p + hdr..end];
        match tbox {
            b"jp2h" => parse_jp2h(payload, &mut meta),
            b"jp2c" => {
                if codestream.is_none() {
                    codestream = Some(payload);
                }
            }
            _ => {}
        }
        if end <= p {
            break;
        }
        p = end;
    }
    let cs = codestream.ok_or_else(|| "JP2 container missing jp2c codestream box".to_string())?;
    Ok((cs, meta))
}

fn parse_jp2h(data: &[u8], meta: &mut Jp2Meta) {
    let mut p = 0usize;
    while p + 8 <= data.len() {
        let mut lbox = u32_be(data, p) as u64;
        let tbox = &data[p + 4..p + 8];
        let mut hdr = 8usize;
        if lbox == 1 {
            if p + 16 > data.len() {
                break;
            }
            lbox = u64_be(data, p + 8);
            hdr = 16;
        } else if lbox == 0 {
            lbox = (data.len() - p) as u64;
        }
        if lbox < hdr as u64 {
            break;
        }
        let end = (p as u64 + lbox).min(data.len() as u64) as usize;
        let body = &data[p + hdr..end];
        match tbox {
            b"colr" if body.len() >= 3 => {
                let meth = body[0];
                if meth == 1 && body.len() >= 7 && meta.enum_cs.is_none() {
                    meta.enum_cs = Some(u32_be(body, 3));
                } else if (meth == 2 || meth == 3) && body.len() > 3 && meta.icc_profile.is_none() {
                    meta.icc_profile = Some(body[3..].to_vec());
                }
            }
            b"pclr" if body.len() >= 3 => {
                let ne = u16_be(body, 0) as usize;
                let npc = body[2] as usize;
                if body.len() >= 3 + npc {
                    let mut depths = Vec::with_capacity(npc);
                    for i in 0..npc {
                        let b = body[3 + i];
                        depths.push(((b & 0x80) != 0, (b & 0x7F) + 1));
                    }
                    let mut off = 3 + npc;
                    let mut entries = Vec::with_capacity(ne * npc);
                    'outer: for _ in 0..ne {
                        for &(signed, bits) in &depths {
                            let nbytes = ((bits as usize) + 7) / 8;
                            if off + nbytes > body.len() {
                                break 'outer;
                            }
                            let mut v = 0u32;
                            for k in 0..nbytes {
                                v = (v << 8) | body[off + k] as u32;
                            }
                            off += nbytes;
                            let val = if signed && bits < 32 && (v & (1u32 << (bits - 1))) != 0 {
                                (v | (!0u32 << bits)) as i32
                            } else {
                                v as i32
                            };
                            entries.push(val);
                        }
                    }
                    if entries.len() == ne * npc {
                        meta.palette = Some(Jp2Palette { ne, npc, depths, entries });
                    }
                }
            }
            b"cmap" => {
                let mut off = 0usize;
                while off + 4 <= body.len() {
                    let cmp = u16_be(body, off);
                    let mtyp = body[off + 2];
                    let pcol = body[off + 3];
                    meta.cmap.push((cmp, mtyp, pcol));
                    off += 4;
                }
            }
            b"cdef" if body.len() >= 2 => {
                let n = u16_be(body, 0) as usize;
                let mut off = 2usize;
                for _ in 0..n {
                    if off + 6 > body.len() {
                        break;
                    }
                    meta.cdef.push((u16_be(body, off), u16_be(body, off + 2), u16_be(body, off + 4)));
                    off += 6;
                }
            }
            _ => {}
        }
        if end <= p {
            break;
        }
        p = end;
    }
}

// ------------------------------------------------------------------------------------------
// Codestream header structures
// ------------------------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct CompSiz {
    signed: bool,
    precision: u8,
    dx: u32,
    dy: u32,
}

#[derive(Clone, Debug)]
struct Siz {
    xsiz: u32,
    ysiz: u32,
    xosiz: u32,
    yosiz: u32,
    xtsiz: u32,
    ytsiz: u32,
    xtosiz: u32,
    ytosiz: u32,
    comps: Vec<CompSiz>,
    num_tx: u32,
}

#[derive(Clone, Debug)]
struct CompCoding {
    decomp_levels: u8,
    cblk_w_exp: u8,
    cblk_h_exp: u8,
    cblk_style: u8,
    /// `0` = 9/7 irreversible, `1` = 5/3 reversible.
    transform: u8,
    /// Per-resolution `(ppx, ppy)` exponents (`len == decomp_levels + 1`).
    precinct_sizes: Vec<(u8, u8)>,
}

impl Default for CompCoding {
    fn default() -> Self {
        CompCoding {
            decomp_levels: 0,
            cblk_w_exp: 6,
            cblk_h_exp: 6,
            cblk_style: 0,
            transform: 1,
            precinct_sizes: vec![(15, 15)],
        }
    }
}

#[derive(Clone, Debug)]
struct QuantEntry {
    exp: u8,
    mant: u16,
}

#[derive(Clone, Debug, Default)]
struct CompQuant {
    quant_style: u8,
    guard_bits: u8,
    entries: Vec<QuantEntry>,
}

impl CompQuant {
    /// Returns `(exp, mant)` for subband index `idx` (0 = LL, 1.. = HL, LH, HH per resolution `r = 1..=nl`).
    fn subband_params(&self, idx: usize, nl: u8) -> (u8, u16) {
        if self.entries.is_empty() {
            return (8, 0);
        }
        match self.quant_style {
            1 => {
                // Scalar derived from LL entry.
                let base = &self.entries[0];
                if idx == 0 {
                    (base.exp, base.mant)
                } else {
                    let r = (idx - 1) / 3 + 1;
                    let nb = (nl as usize).saturating_sub(r - 1);
                    let shift = (nl as usize).saturating_sub(nb) as u8;
                    (base.exp.saturating_sub(shift), base.mant)
                }
            }
            _ => {
                let e = self.entries.get(idx).unwrap_or_else(|| self.entries.last().unwrap());
                (e.exp, e.mant)
            }
        }
    }
}

#[derive(Clone, Debug)]
struct PocEntry {
    r_start: u8,
    c_start: u16,
    l_end: u16,
    r_end: u8,
    c_end: u16,
    prog_order: u8,
}

#[derive(Clone, Debug)]
struct CodingParams {
    use_sop: bool,
    use_eph: bool,
    prog_order: u8,
    num_layers: u16,
    mct: u8,
    comp_coding: Vec<CompCoding>,
    comp_quant: Vec<CompQuant>,
    roi_shift: Vec<u8>,
    pocs: Vec<PocEntry>,
}

impl CodingParams {
    fn new(ncomp: usize) -> Self {
        CodingParams {
            use_sop: false,
            use_eph: false,
            prog_order: 0,
            num_layers: 1,
            mct: 0,
            comp_coding: vec![CompCoding::default(); ncomp],
            comp_quant: vec![CompQuant::default(); ncomp],
            roi_shift: vec![0; ncomp],
            pocs: Vec::new(),
        }
    }
}

fn parse_spcod(seg: &[u8], has_precincts: bool) -> Result<CompCoding, String> {
    if seg.len() < 5 {
        return Err("truncated SPcod/SPcoc".into());
    }
    let nl = seg[0].min(32);
    let cblk_w_exp = (seg[1] & 0x0F) + 2;
    let cblk_h_exp = (seg[2] & 0x0F) + 2;
    let cblk_style = seg[3];
    let transform = seg[4];
    let mut precinct_sizes = Vec::with_capacity(nl as usize + 1);
    if has_precincts {
        for r in 0..=(nl as usize) {
            let b = seg.get(5 + r).copied().unwrap_or(0xFF);
            precinct_sizes.push((b & 0x0F, (b >> 4) & 0x0F));
        }
    } else {
        precinct_sizes.resize(nl as usize + 1, (15, 15));
    }
    Ok(CompCoding { decomp_levels: nl, cblk_w_exp, cblk_h_exp, cblk_style, transform, precinct_sizes })
}

fn parse_qcd(seg: &[u8]) -> Result<CompQuant, String> {
    if seg.is_empty() {
        return Err("empty QCD/QCC".into());
    }
    let sqcd = seg[0];
    let quant_style = sqcd & 0x1F;
    let guard_bits = sqcd >> 5;
    let mut entries = Vec::new();
    match quant_style {
        0 => {
            for &b in &seg[1..] {
                entries.push(QuantEntry { exp: b >> 3, mant: 0 });
            }
        }
        1 | 2 => {
            let mut o = 1usize;
            while o + 2 <= seg.len() {
                let v = u16_be(seg, o);
                entries.push(QuantEntry { exp: (v >> 11) as u8, mant: v & 0x07FF });
                o += 2;
            }
        }
        _ => return Err(format!("unsupported quantization style {quant_style}")),
    }
    Ok(CompQuant { quant_style, guard_bits, entries })
}

fn apply_header_marker(mk: u16, seg: &[u8], ncomp: usize, cp: &mut CodingParams, ppt_chunks: Option<&mut Vec<(u8, Vec<u8>)>>, ppm_chunks: Option<&mut Vec<(u8, Vec<u8>)>>) -> Result<(), String> {
    match mk {
        0xFF52 => {
            // COD
            if seg.len() < 10 {
                return Err("truncated COD".into());
            }
            let scod = seg[0];
            cp.use_sop = (scod & 0x02) != 0;
            cp.use_eph = (scod & 0x04) != 0;
            cp.prog_order = seg[1];
            cp.num_layers = u16_be(seg, 2).max(1);
            cp.mct = seg[4];
            let cc = parse_spcod(&seg[5..], (scod & 0x01) != 0)?;
            for slot in &mut cp.comp_coding {
                *slot = cc.clone();
            }
        }
        0xFF53 => {
            // COC
            let (c, off) = if ncomp < 257 {
                if seg.len() < 2 {
                    return Err("truncated COC".into());
                }
                (seg[0] as usize, 1usize)
            } else {
                if seg.len() < 3 {
                    return Err("truncated COC".into());
                }
                (u16_be(seg, 0) as usize, 2usize)
            };
            let scoc = seg[off];
            let cc = parse_spcod(&seg[off + 1..], (scoc & 0x01) != 0)?;
            if c < cp.comp_coding.len() {
                cp.comp_coding[c] = cc;
            }
        }
        0xFF5C => {
            // QCD
            let q = parse_qcd(seg)?;
            for slot in &mut cp.comp_quant {
                *slot = q.clone();
            }
        }
        0xFF5D => {
            // QCC
            let (c, off) = if ncomp < 257 {
                if seg.is_empty() {
                    return Err("truncated QCC".into());
                }
                (seg[0] as usize, 1usize)
            } else {
                if seg.len() < 2 {
                    return Err("truncated QCC".into());
                }
                (u16_be(seg, 0) as usize, 2usize)
            };
            let q = parse_qcd(&seg[off..])?;
            if c < cp.comp_quant.len() {
                cp.comp_quant[c] = q;
            }
        }
        0xFF5E => {
            // RGN
            let (c, off) = if ncomp < 257 {
                if seg.len() < 3 {
                    return Ok(());
                }
                (seg[0] as usize, 1usize)
            } else {
                if seg.len() < 4 {
                    return Ok(());
                }
                (u16_be(seg, 0) as usize, 2usize)
            };
            let srgn = seg[off];
            let shift = seg[off + 1];
            if srgn == 0 && c < cp.roi_shift.len() {
                cp.roi_shift[c] = shift;
            }
        }
        0xFF5F => {
            // POC
            let c_bytes = if ncomp < 257 { 1 } else { 2 };
            let step = 1 + c_bytes + 2 + 1 + c_bytes + 1;
            let mut o = 0usize;
            while o + step <= seg.len() {
                let r_start = seg[o];
                o += 1;
                let c_start = if c_bytes == 1 { seg[o] as u16 } else { u16_be(seg, o) };
                o += c_bytes;
                let l_end = u16_be(seg, o);
                o += 2;
                let r_end = seg[o];
                o += 1;
                let c_end = if c_bytes == 1 { seg[o] as u16 } else { u16_be(seg, o) };
                o += c_bytes;
                let prog_order = seg[o];
                o += 1;
                cp.pocs.push(PocEntry { r_start, c_start, l_end, r_end, c_end, prog_order });
            }
        }
        0xFF60 => {
            // PPM
            if let Some(chunks) = ppm_chunks {
                if !seg.is_empty() {
                    chunks.push((seg[0], seg[1..].to_vec()));
                }
            }
        }
        0xFF61 => {
            // PPT
            if let Some(chunks) = ppt_chunks {
                if !seg.is_empty() {
                    chunks.push((seg[0], seg[1..].to_vec()));
                }
            }
        }
        _ => {}
    }
    Ok(())
}

// ------------------------------------------------------------------------------------------
// Tag tree & Packet header reader (Annex B.10)
// ------------------------------------------------------------------------------------------

struct TagNode {
    value: u32,
    known: bool,
}

struct TagTree {
    levels: Vec<(usize, usize, Vec<TagNode>)>,
}

impl TagTree {
    fn new(w: usize, h: usize) -> Self {
        let mut levels = Vec::new();
        let (mut cw, mut ch) = (w.max(1), h.max(1));
        loop {
            let mut nodes = Vec::with_capacity(cw * ch);
            for _ in 0..cw * ch {
                nodes.push(TagNode { value: 0, known: false });
            }
            levels.push((cw, ch, nodes));
            if cw == 1 && ch == 1 {
                break;
            }
            cw = (cw + 1) / 2;
            ch = (ch + 1) / 2;
        }
        TagTree { levels }
    }

    /// Decodes leaf `(x, y)` up to `thresh`. Returns `(value, known)`.
    fn decode(&mut self, x: usize, y: usize, thresh: u32, pr: &mut PktBitReader<'_>) -> Option<(u32, bool)> {
        let depth = self.levels.len();
        let mut coords = [(0usize, 0usize); 32];
        let (mut cx, mut cy) = (x, y);
        for d in 0..depth.min(32) {
            coords[d] = (cx, cy);
            cx >>= 1;
            cy >>= 1;
        }
        let mut low = 0u32;
        for d in (0..depth.min(32)).rev() {
            let (lw, _, ref mut nodes) = self.levels[d];
            let (nx, ny) = coords[d];
            let node = &mut nodes[ny * lw + nx];
            if node.value < low {
                node.value = low;
            }
            while node.value < thresh && !node.known {
                let bit = pr.read_bit()?;
                if bit == 0 {
                    node.value += 1;
                } else {
                    node.known = true;
                }
            }
            low = node.value;
        }
        let (lw, _, ref nodes) = self.levels[0];
        let leaf = &nodes[y * lw + x];
        Some((leaf.value, leaf.known))
    }
}

/// Bit reader with JPEG 2000 packet-header `0xFF` bit-stuffing (Annex B.10.1).
struct PktBitReader<'a> {
    data: &'a [u8],
    pos: usize,
    cur: u8,
    bits_left: u8,
    skip_msb: bool,
}

impl<'a> PktBitReader<'a> {
    fn new(data: &'a [u8], pos: usize) -> Self {
        PktBitReader { data, pos, cur: 0, bits_left: 0, skip_msb: false }
    }

    #[inline]
    fn read_bit(&mut self) -> Option<u32> {
        if self.bits_left == 0 {
            if self.pos >= self.data.len() {
                return None;
            }
            let b = self.data[self.pos];
            self.pos += 1;
            if self.skip_msb {
                // Previous byte was 0xFF: skip bit 7 (stuffed 0), 7 bits remain.
                self.cur = b << 1;
                self.bits_left = 7;
            } else {
                self.cur = b;
                self.bits_left = 8;
            }
            self.skip_msb = b == 0xFF;
        }
        let bit = ((self.cur >> 7) & 1) as u32;
        self.cur <<= 1;
        self.bits_left -= 1;
        Some(bit)
    }

    fn read_bits(&mut self, n: u32) -> Option<u32> {
        let mut v = 0u32;
        for _ in 0..n {
            v = (v << 1) | self.read_bit()?;
        }
        Some(v)
    }

    fn byte_align(&mut self) {
        self.bits_left = 0;
        if self.skip_msb {
            // Last byte read was 0xFF: consume the following stuffed byte (B.10.1).
            if self.pos < self.data.len() {
                self.pos += 1;
            }
            self.skip_msb = false;
        }
    }

    fn skip_eph(&mut self) {
        if self.pos + 2 <= self.data.len() && self.data[self.pos] == 0xFF && self.data[self.pos + 1] == 0x92 {
            self.pos += 2;
        }
    }
}

fn read_num_passes(pr: &mut PktBitReader<'_>) -> Option<u32> {
    if pr.read_bit()? == 0 {
        return Some(1);
    }
    if pr.read_bit()? == 0 {
        return Some(2);
    }
    let b = pr.read_bits(2)?;
    if b != 3 {
        return Some(3 + b);
    }
    let v = pr.read_bits(5)?;
    if v != 31 {
        return Some(6 + v);
    }
    let w = pr.read_bits(7)?;
    Some(37 + w)
}

// ------------------------------------------------------------------------------------------
// MQ Arithmetic Decoder & Raw Bypass Reader (Annex C & D)
// ------------------------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct QeState {
    qe: u16,
    nmps: u8,
    nlps: u8,
    switch: bool,
}

const QE_TABLE: [QeState; 47] = [
    QeState { qe: 0x5601, nmps: 1, nlps: 1, switch: true },
    QeState { qe: 0x3401, nmps: 2, nlps: 6, switch: false },
    QeState { qe: 0x1801, nmps: 3, nlps: 9, switch: false },
    QeState { qe: 0x0AC1, nmps: 4, nlps: 12, switch: false },
    QeState { qe: 0x0521, nmps: 5, nlps: 29, switch: false },
    QeState { qe: 0x0221, nmps: 38, nlps: 33, switch: false },
    QeState { qe: 0x5601, nmps: 7, nlps: 6, switch: true },
    QeState { qe: 0x5401, nmps: 8, nlps: 14, switch: false },
    QeState { qe: 0x4801, nmps: 9, nlps: 14, switch: false },
    QeState { qe: 0x3801, nmps: 10, nlps: 14, switch: false },
    QeState { qe: 0x3001, nmps: 11, nlps: 17, switch: false },
    QeState { qe: 0x2401, nmps: 12, nlps: 18, switch: false },
    QeState { qe: 0x1C01, nmps: 13, nlps: 20, switch: false },
    QeState { qe: 0x1601, nmps: 29, nlps: 21, switch: false },
    QeState { qe: 0x5601, nmps: 15, nlps: 14, switch: true },
    QeState { qe: 0x5401, nmps: 16, nlps: 14, switch: false },
    QeState { qe: 0x5101, nmps: 17, nlps: 15, switch: false },
    QeState { qe: 0x4801, nmps: 18, nlps: 16, switch: false },
    QeState { qe: 0x3801, nmps: 19, nlps: 17, switch: false },
    QeState { qe: 0x3401, nmps: 20, nlps: 18, switch: false },
    QeState { qe: 0x3001, nmps: 21, nlps: 19, switch: false },
    QeState { qe: 0x2801, nmps: 22, nlps: 19, switch: false },
    QeState { qe: 0x2401, nmps: 23, nlps: 20, switch: false },
    QeState { qe: 0x2201, nmps: 24, nlps: 21, switch: false },
    QeState { qe: 0x1C01, nmps: 25, nlps: 22, switch: false },
    QeState { qe: 0x1801, nmps: 26, nlps: 23, switch: false },
    QeState { qe: 0x1601, nmps: 27, nlps: 24, switch: false },
    QeState { qe: 0x1401, nmps: 28, nlps: 25, switch: false },
    QeState { qe: 0x1201, nmps: 29, nlps: 26, switch: false },
    QeState { qe: 0x1101, nmps: 30, nlps: 27, switch: false },
    QeState { qe: 0x0AC1, nmps: 31, nlps: 28, switch: false },
    QeState { qe: 0x09C1, nmps: 32, nlps: 29, switch: false },
    QeState { qe: 0x08A1, nmps: 33, nlps: 30, switch: false },
    QeState { qe: 0x0521, nmps: 34, nlps: 31, switch: false },
    QeState { qe: 0x0441, nmps: 35, nlps: 32, switch: false },
    QeState { qe: 0x02A1, nmps: 36, nlps: 33, switch: false },
    QeState { qe: 0x0221, nmps: 37, nlps: 34, switch: false },
    QeState { qe: 0x0141, nmps: 38, nlps: 35, switch: false },
    QeState { qe: 0x0111, nmps: 39, nlps: 36, switch: false },
    QeState { qe: 0x0085, nmps: 40, nlps: 37, switch: false },
    QeState { qe: 0x0049, nmps: 41, nlps: 38, switch: false },
    QeState { qe: 0x0025, nmps: 42, nlps: 39, switch: false },
    QeState { qe: 0x0015, nmps: 43, nlps: 40, switch: false },
    QeState { qe: 0x0009, nmps: 44, nlps: 41, switch: false },
    QeState { qe: 0x0005, nmps: 45, nlps: 42, switch: false },
    QeState { qe: 0x0001, nmps: 45, nlps: 43, switch: false },
    QeState { qe: 0x5601, nmps: 46, nlps: 46, switch: false },
];

#[derive(Clone, Copy)]
struct MqCtx {
    state: u8,
    mps: u8,
}

fn init_contexts() -> [MqCtx; 19] {
    let mut c = [MqCtx { state: 0, mps: 0 }; 19];
    c[0].state = 4; // ZC all-zero
    c[17].state = 3; // RL
    c[18].state = 46; // UNI
    c
}

struct MqDecoder<'a> {
    data: &'a [u8],
    bp: usize,
    b: u8,
    a: u32,
    c: u32,
    ct: u32,
}

impl<'a> MqDecoder<'a> {
    fn new(data: &'a [u8]) -> Self {
        let b = data.first().copied().unwrap_or(0xFF);
        let mut mq = MqDecoder { data, bp: 0, b, a: 0x8000, c: (b as u32) << 16, ct: 0 };
        mq.bytein();
        mq.c <<= 7;
        mq.ct -= 7;
        mq.a = 0x8000;
        mq
    }

    #[inline(always)]
    fn bytein(&mut self) {
        if self.b == 0xFF {
            let b1 = self.data.get(self.bp + 1).copied().unwrap_or(0xFF);
            if b1 > 0x8F {
                self.c = self.c.wrapping_add(0xFF00);
                self.ct = 8;
            } else {
                self.bp += 1;
                self.b = b1;
                self.c = self.c.wrapping_add((b1 as u32) << 9);
                self.ct = 7;
            }
        } else {
            self.bp += 1;
            self.b = self.data.get(self.bp).copied().unwrap_or(0xFF);
            self.c = self.c.wrapping_add((self.b as u32) << 8);
            self.ct = 8;
        }
    }

    #[inline(always)]
    fn renormd(&mut self) {
        loop {
            if self.ct == 0 {
                self.bytein();
            }
            self.a <<= 1;
            self.c <<= 1;
            self.ct -= 1;
            if (self.a & 0x8000) != 0 {
                break;
            }
        }
    }

    #[inline(always)]
    fn decode(&mut self, cx: &mut MqCtx) -> u8 {
        let st = QE_TABLE[cx.state as usize];
        let qe = st.qe as u32;
        self.a -= qe;
        let c_high = self.c >> 16;
        let d;
        if c_high < qe {
            // LPS_EXCHANGE
            if self.a < qe {
                d = cx.mps;
                cx.state = st.nmps;
            } else {
                d = 1 - cx.mps;
                if st.switch {
                    cx.mps ^= 1;
                }
                cx.state = st.nlps;
            }
            self.a = qe;
            self.renormd();
        } else {
            self.c -= qe << 16;
            if (self.a & 0x8000) == 0 {
                // MPS_EXCHANGE
                if self.a < qe {
                    d = 1 - cx.mps;
                    if st.switch {
                        cx.mps ^= 1;
                    }
                    cx.state = st.nlps;
                } else {
                    d = cx.mps;
                    cx.state = st.nmps;
                }
                self.renormd();
            } else {
                d = cx.mps;
            }
        }
        d
    }
}

/// Raw bypass bit reader (Annex D.6): MSB-first, skips bit 7 of byte following `0xFF`.
struct RawReader<'a> {
    data: &'a [u8],
    pos: usize,
    cur: u8,
    bits_left: u8,
    skip_msb: bool,
}

impl<'a> RawReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        RawReader { data, pos: 0, cur: 0, bits_left: 0, skip_msb: false }
    }

    #[inline(always)]
    fn read_bit(&mut self) -> u8 {
        if self.bits_left == 0 {
            let b = self.data.get(self.pos).copied().unwrap_or(0);
            if self.pos < self.data.len() {
                self.pos += 1;
            }
            if self.skip_msb {
                self.cur = b << 1;
                self.bits_left = 7;
            } else {
                self.cur = b;
                self.bits_left = 8;
            }
            self.skip_msb = b == 0xFF;
        }
        let bit = (self.cur >> 7) & 1;
        self.cur <<= 1;
        self.bits_left -= 1;
        bit
    }
}

// ------------------------------------------------------------------------------------------
// Tier-1 EBCOT Code-block decoding
// ------------------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum BandType {
    Ll,
    Hl,
    Lh,
    Hh,
}

impl BandType {
    fn log2_gain(self) -> u8 {
        match self {
            BandType::Ll => 0,
            BandType::Hl | BandType::Lh => 1,
            BandType::Hh => 2,
        }
    }
}

struct CodeBlockSeg {
    passes: u32,
    raw: bool,
    data: Vec<u8>,
}

struct CodeBlock {
    x0: usize,
    y0: usize,
    w: usize,
    h: usize,
    included: bool,
    zbp: u32,
    lblock: u32,
    total_passes: u32,
    segs: Vec<CodeBlockSeg>,
}

impl CodeBlock {
    fn new(x0: usize, y0: usize, w: usize, h: usize) -> Self {
        CodeBlock { x0, y0, w, h, included: false, zbp: 0, lblock: 3, total_passes: 0, segs: Vec::new() }
    }
}

const FLAG_SIG: u8 = 0x01;
const FLAG_SIGN: u8 = 0x02;
const FLAG_VISITED: u8 = 0x04;
const FLAG_REFINED: u8 = 0x08;

/// Computes `(h, v, d)` significant neighbor counts for `(x, y)` in a `(w+2) x (h+2)` padded flag grid.
#[inline(always)]
fn neighbor_sig(flags: &[u8], stride: usize, x: usize, y: usize, vsc: bool) -> (u8, u8, u8) {
    let idx = (y + 1) * stride + (x + 1);
    let h = (flags[idx - 1] & FLAG_SIG) + (flags[idx + 1] & FLAG_SIG);
    let up = flags[idx - stride] & FLAG_SIG;
    let ul = flags[idx - stride - 1] & FLAG_SIG;
    let ur = flags[idx - stride + 1] & FLAG_SIG;
    if vsc && (y & 3) == 3 {
        (h, up, ul + ur)
    } else {
        let dn = flags[idx + stride] & FLAG_SIG;
        let dl = flags[idx + stride - 1] & FLAG_SIG;
        let dr = flags[idx + stride + 1] & FLAG_SIG;
        (h, up + dn, ul + ur + dl + dr)
    }
}

#[inline(always)]
fn zc_context(band: BandType, h: u8, v: u8, d: u8) -> usize {
    match band {
        BandType::Ll | BandType::Lh => match (h, v, d) {
            (2, _, _) => 8,
            (1, v, _) if v >= 1 => 7,
            (1, 0, d) if d >= 1 => 6,
            (1, 0, 0) => 5,
            (0, 2, _) => 4,
            (0, 1, _) => 3,
            (0, 0, d) if d >= 2 => 2,
            (0, 0, 1) => 1,
            _ => 0,
        },
        BandType::Hl => match (v, h, d) {
            (2, _, _) => 8,
            (1, h, _) if h >= 1 => 7,
            (1, 0, d) if d >= 1 => 6,
            (1, 0, 0) => 5,
            (0, 2, _) => 4,
            (0, 1, _) => 3,
            (0, 0, d) if d >= 2 => 2,
            (0, 0, 1) => 1,
            _ => 0,
        },
        BandType::Hh => {
            let hv = h + v;
            match (d, hv) {
                (d, _) if d >= 3 => 8,
                (2, hv) if hv >= 1 => 7,
                (2, 0) => 6,
                (1, hv) if hv >= 2 => 5,
                (1, 1) => 4,
                (1, 0) => 3,
                (0, hv) if hv >= 2 => 2,
                (0, 1) => 1,
                _ => 0,
            }
        }
    }
}

#[inline(always)]
fn sc_context(flags: &[u8], stride: usize, x: usize, y: usize, vsc: bool) -> (usize, u8) {
    let contrib = |f: u8| -> i8 {
        if (f & FLAG_SIG) == 0 {
            0
        } else if (f & FLAG_SIGN) != 0 {
            -1
        } else {
            1
        }
    };
    let idx = (y + 1) * stride + (x + 1);
    let hc = (contrib(flags[idx - 1]) + contrib(flags[idx + 1])).clamp(-1, 1);
    let vc_dn = if vsc && (y & 3) == 3 { 0 } else { contrib(flags[idx + stride]) };
    let vc = (contrib(flags[idx - stride]) + vc_dn).clamp(-1, 1);
    match (hc, vc) {
        (1, 1) => (13, 0),
        (1, 0) => (12, 0),
        (1, -1) => (11, 0),
        (0, 1) => (10, 0),
        (0, 0) => (9, 0),
        (0, -1) => (10, 1),
        (-1, 1) => (11, 1),
        (-1, 0) => (12, 1),
        (-1, -1) => (13, 1),
        _ => (9, 0),
    }
}

/// Decodes a single code-block into signed integer magnitudes + per-sample reconstruction info.
/// Returns `(mags, flags, last_pass_kind, end_bp)`:
/// - `mags[y * w + x]`: unsigned magnitude at bit positions `0..mb` (before ROI shift / dequant).
/// - `flags[(y + 1) * (w + 2) + (x + 1)]`: contains `FLAG_SIG`, `FLAG_SIGN`, `FLAG_VISITED`.
/// - `last_pass_kind`: `0` = cleanup, `1` = sigprop, `2` = magref.
/// - `end_bp`: lowest bit-plane index decoded.
fn decode_codeblock(cb: &CodeBlock, band: BandType, mb: u32, cblk_style: u8) -> (Vec<u32>, Vec<u8>, u8, u32) {
    let w = cb.w;
    let h = cb.h;
    let stride = w + 2;
    let mut mags = vec![0u32; w * h];
    let mut flags = vec![0u8; stride * (h + 2)];
    if cb.total_passes == 0 || cb.segs.is_empty() || cb.zbp >= mb {
        return (mags, flags, 0, 0);
    }

    let reset = (cblk_style & 0x02) != 0;
    let vsc = (cblk_style & 0x08) != 0;
    let segmark = (cblk_style & 0x20) != 0;

    let mut ctxs = init_contexts();
    let mut bp: i32 = (mb - 1 - cb.zbp) as i32;
    let mut pass_kind: u8 = 0; // 0 = cleanup (first pass!), 1 = sigprop, 2 = magref
    let mut last_pass_kind: u8 = 0;
    let mut end_bp: u32 = bp.max(0) as u32;

    for seg in &cb.segs {
        if bp < 0 {
            break;
        }
        if seg.raw {
            let mut rr = RawReader::new(&seg.data);
            for _ in 0..seg.passes {
                if bp < 0 {
                    break;
                }
                let bit_val = 1u32 << (bp as u32);
                last_pass_kind = pass_kind;
                end_bp = bp as u32;
                match pass_kind {
                    1 => {
                        // Raw SigProp
                        let mut y0 = 0;
                        while y0 < h {
                            let y1 = (y0 + 4).min(h);
                            for x in 0..w {
                                for y in y0..y1 {
                                    let fi = (y + 1) * stride + (x + 1);
                                    if (flags[fi] & FLAG_SIG) != 0 {
                                        continue;
                                    }
                                    let (hn, vn, dn) = neighbor_sig(&flags, stride, x, y, vsc);
                                    if hn + vn + dn == 0 {
                                        continue;
                                    }
                                    flags[fi] |= FLAG_VISITED;
                                    if rr.read_bit() != 0 {
                                        let sign = rr.read_bit();
                                        flags[fi] |= FLAG_SIG | if sign != 0 { FLAG_SIGN } else { 0 };
                                        mags[y * w + x] |= bit_val;
                                    }
                                }
                            }
                            y0 += 4;
                        }
                        pass_kind = 2;
                    }
                    2 => {
                        // Raw MagRef
                        let mut y0 = 0;
                        while y0 < h {
                            let y1 = (y0 + 4).min(h);
                            for x in 0..w {
                                for y in y0..y1 {
                                    let fi = (y + 1) * stride + (x + 1);
                                    let f = flags[fi];
                                    if (f & FLAG_SIG) == 0 || (f & FLAG_VISITED) != 0 {
                                        continue;
                                    }
                                    if rr.read_bit() != 0 {
                                        mags[y * w + x] |= bit_val;
                                    }
                                    flags[fi] |= FLAG_REFINED;
                                }
                            }
                            y0 += 4;
                        }
                        pass_kind = 0;
                    }
                    _ => {
                        pass_kind = 1;
                        bp -= 1;
                    }
                }
                if reset {
                    ctxs = init_contexts();
                }
            }
        } else {
            let mut mq = MqDecoder::new(&seg.data);
            for _ in 0..seg.passes {
                if bp < 0 {
                    break;
                }
                let bit_val = 1u32 << (bp as u32);
                last_pass_kind = pass_kind;
                end_bp = bp as u32;
                match pass_kind {
                    1 => {
                        // Significance Propagation Pass (Pass 1)
                        let mut y0 = 0;
                        while y0 < h {
                            let y1 = (y0 + 4).min(h);
                            for x in 0..w {
                                for y in y0..y1 {
                                    let fi = (y + 1) * stride + (x + 1);
                                    if (flags[fi] & FLAG_SIG) != 0 {
                                        continue;
                                    }
                                    let (hn, vn, dn) = neighbor_sig(&flags, stride, x, y, vsc);
                                    if hn + vn + dn == 0 {
                                        continue;
                                    }
                                    flags[fi] |= FLAG_VISITED;
                                    let zc = zc_context(band, hn, vn, dn);
                                    if mq.decode(&mut ctxs[zc]) != 0 {
                                        let (sc, xor) = sc_context(&flags, stride, x, y, vsc);
                                        let sign = mq.decode(&mut ctxs[sc]) ^ xor;
                                        flags[fi] |= FLAG_SIG | if sign != 0 { FLAG_SIGN } else { 0 };
                                        mags[y * w + x] |= bit_val;
                                    }
                                }
                            }
                            y0 += 4;
                        }
                        pass_kind = 2;
                    }
                    2 => {
                        // Magnitude Refinement Pass (Pass 2)
                        let mut y0 = 0;
                        while y0 < h {
                            let y1 = (y0 + 4).min(h);
                            for x in 0..w {
                                for y in y0..y1 {
                                    let fi = (y + 1) * stride + (x + 1);
                                    let f = flags[fi];
                                    if (f & FLAG_SIG) == 0 || (f & FLAG_VISITED) != 0 {
                                        continue;
                                    }
                                    let ctx = if (f & FLAG_REFINED) != 0 {
                                        16
                                    } else {
                                        let (hn, vn, dn) = neighbor_sig(&flags, stride, x, y, vsc);
                                        if hn + vn + dn > 0 { 15 } else { 14 }
                                    };
                                    if mq.decode(&mut ctxs[ctx]) != 0 {
                                        mags[y * w + x] |= bit_val;
                                    }
                                    flags[fi] |= FLAG_REFINED;
                                }
                            }
                            y0 += 4;
                        }
                        pass_kind = 0;
                    }
                    _ => {
                        // Cleanup Pass (Pass 3)
                        let mut y0 = 0;
                        while y0 < h {
                            let y1 = (y0 + 4).min(h);
                            let full_stripe = y0 + 4 <= h;
                            for x in 0..w {
                                let mut start_k = 0usize;
                                let can_rl = full_stripe && {
                                    let mut ok = true;
                                    for k in 0..4 {
                                        let y = y0 + k;
                                        let fi = (y + 1) * stride + (x + 1);
                                        if (flags[fi] & (FLAG_SIG | FLAG_VISITED)) != 0 {
                                            ok = false;
                                            break;
                                        }
                                        let (hn, vn, dn) = neighbor_sig(&flags, stride, x, y, vsc);
                                        if hn + vn + dn != 0 {
                                            ok = false;
                                            break;
                                        }
                                    }
                                    ok
                                };
                                if can_rl {
                                    if mq.decode(&mut ctxs[17]) == 0 {
                                        continue;
                                    }
                                    let b1 = mq.decode(&mut ctxs[18]) as usize;
                                    let b0 = mq.decode(&mut ctxs[18]) as usize;
                                    let run = (b1 << 1) | b0;
                                    let y = y0 + run;
                                    let fi = (y + 1) * stride + (x + 1);
                                    let (sc, xor) = sc_context(&flags, stride, x, y, vsc);
                                    let sign = mq.decode(&mut ctxs[sc]) ^ xor;
                                    flags[fi] |= FLAG_SIG | if sign != 0 { FLAG_SIGN } else { 0 };
                                    mags[y * w + x] |= bit_val;
                                    start_k = run + 1;
                                }
                                for y in (y0 + start_k)..y1 {
                                    let fi = (y + 1) * stride + (x + 1);
                                    if (flags[fi] & (FLAG_SIG | FLAG_VISITED)) == 0 {
                                        let (hn, vn, dn) = neighbor_sig(&flags, stride, x, y, vsc);
                                        let zc = zc_context(band, hn, vn, dn);
                                        if mq.decode(&mut ctxs[zc]) != 0 {
                                            let (sc, xor) = sc_context(&flags, stride, x, y, vsc);
                                            let sign = mq.decode(&mut ctxs[sc]) ^ xor;
                                            flags[fi] |= FLAG_SIG | if sign != 0 { FLAG_SIGN } else { 0 };
                                            mags[y * w + x] |= bit_val;
                                        }
                                    }
                                    flags[fi] &= !FLAG_VISITED;
                                }
                            }
                            y0 += 4;
                        }
                        if segmark {
                            for _ in 0..4 {
                                let _ = mq.decode(&mut ctxs[18]);
                            }
                        }
                        pass_kind = 1;
                        bp -= 1;
                    }
                }
                if reset {
                    ctxs = init_contexts();
                }
            }
        }
    }

    (mags, flags, last_pass_kind, end_bp)
}

// ------------------------------------------------------------------------------------------
// Inverse Discrete Wavelet Transform (Annex F): 5/3 reversible & 9/7 irreversible
// ------------------------------------------------------------------------------------------

#[inline(always)]
fn sym_ext(mut i: isize, n: usize) -> usize {
    if n <= 1 {
        return 0;
    }
    let p = 2 * (n as isize - 1);
    i = i.rem_euclid(p);
    if i >= n as isize {
        i = p - i;
    }
    i as usize
}

fn idwt_1d_53(low: &[i32], high: &[i32], i0: i64, out: &mut [i32]) {
    let n = out.len();
    if n == 0 {
        return;
    }
    if n == 1 {
        out[0] = if (i0 & 1) == 0 { low[0] } else { high[0] >> 1 };
        return;
    }
    let cas = (i0 & 1) as usize;
    if cas == 0 {
        for (k, &v) in low.iter().enumerate() {
            out[2 * k] = v;
        }
        for (k, &v) in high.iter().enumerate() {
            out[2 * k + 1] = v;
        }
    } else {
        for (k, &v) in high.iter().enumerate() {
            out[2 * k] = v;
        }
        for (k, &v) in low.iter().enumerate() {
            out[2 * k + 1] = v;
        }
    }
    let even_start = cas;
    let odd_start = 1 - cas;
    // Step 1: update even-global samples.
    let mut i = even_start;
    while i < n {
        let l = out[sym_ext(i as isize - 1, n)];
        let r = out[sym_ext(i as isize + 1, n)];
        out[i] -= (l + r + 2) >> 2;
        i += 2;
    }
    // Step 2: predict odd-global samples.
    let mut i = odd_start;
    while i < n {
        let l = out[sym_ext(i as isize - 1, n)];
        let r = out[sym_ext(i as isize + 1, n)];
        out[i] += (l + r) >> 1;
        i += 2;
    }
}

const ALPHA_97: f64 = -1.586134342059924;
const BETA_97: f64 = -0.052980118572961;
const GAMMA_97: f64 = 0.882911075530934;
const DELTA_97: f64 = 0.443506852043971;
const K_97: f64 = 1.230174104914001;
const INV_K_97: f64 = 1.0 / K_97;

fn idwt_1d_97(low: &[f64], high: &[f64], i0: i64, out: &mut [f64]) {
    let n = out.len();
    if n == 0 {
        return;
    }
    if n == 1 {
        out[0] = if (i0 & 1) == 0 { low[0] } else { high[0] * 0.5 };
        return;
    }
    let cas = (i0 & 1) as usize;
    if cas == 0 {
        for (k, &v) in low.iter().enumerate() {
            out[2 * k] = v * K_97;
        }
        for (k, &v) in high.iter().enumerate() {
            out[2 * k + 1] = v * INV_K_97;
        }
    } else {
        for (k, &v) in high.iter().enumerate() {
            out[2 * k] = v * INV_K_97;
        }
        for (k, &v) in low.iter().enumerate() {
            out[2 * k + 1] = v * K_97;
        }
    }
    let even_start = cas;
    let odd_start = 1 - cas;

    let mut i = even_start;
    while i < n {
        let l = out[sym_ext(i as isize - 1, n)];
        let r = out[sym_ext(i as isize + 1, n)];
        out[i] -= DELTA_97 * (l + r);
        i += 2;
    }
    let mut i = odd_start;
    while i < n {
        let l = out[sym_ext(i as isize - 1, n)];
        let r = out[sym_ext(i as isize + 1, n)];
        out[i] -= GAMMA_97 * (l + r);
        i += 2;
    }
    let mut i = even_start;
    while i < n {
        let l = out[sym_ext(i as isize - 1, n)];
        let r = out[sym_ext(i as isize + 1, n)];
        out[i] -= BETA_97 * (l + r);
        i += 2;
    }
    let mut i = odd_start;
    while i < n {
        let l = out[sym_ext(i as isize - 1, n)];
        let r = out[sym_ext(i as isize + 1, n)];
        out[i] -= ALPHA_97 * (l + r);
        i += 2;
    }
}

fn idwt_2d_53(ll: &[i32], hl: &[i32], lh: &[i32], hh: &[i32], ll_w: usize, hl_w: usize, ll_h: usize, lh_h: usize, x0: i64, y0: i64) -> Vec<i32> {
    let rw = ll_w + hl_w;
    let rh = ll_h + lh_h;
    if rw == 0 || rh == 0 {
        return Vec::new();
    }
    let mut low_rows = vec![0i32; rw * ll_h];
    for y in 0..ll_h {
        let l = &ll[y * ll_w..(y + 1) * ll_w];
        let h = &hl[y * hl_w..(y + 1) * hl_w];
        idwt_1d_53(l, h, x0, &mut low_rows[y * rw..(y + 1) * rw]);
    }
    let mut high_rows = vec![0i32; rw * lh_h];
    for y in 0..lh_h {
        let l = &lh[y * ll_w..(y + 1) * ll_w];
        let h = &hh[y * hl_w..(y + 1) * hl_w];
        idwt_1d_53(l, h, x0, &mut high_rows[y * rw..(y + 1) * rw]);
    }
    let mut out = vec![0i32; rw * rh];
    let mut col_l = vec![0i32; ll_h];
    let mut col_h = vec![0i32; lh_h];
    let mut col_out = vec![0i32; rh];
    for x in 0..rw {
        for y in 0..ll_h {
            col_l[y] = low_rows[y * rw + x];
        }
        for y in 0..lh_h {
            col_h[y] = high_rows[y * rw + x];
        }
        idwt_1d_53(&col_l, &col_h, y0, &mut col_out);
        for y in 0..rh {
            out[y * rw + x] = col_out[y];
        }
    }
    out
}

fn idwt_2d_97(ll: &[f64], hl: &[f64], lh: &[f64], hh: &[f64], ll_w: usize, hl_w: usize, ll_h: usize, lh_h: usize, x0: i64, y0: i64) -> Vec<f64> {
    let rw = ll_w + hl_w;
    let rh = ll_h + lh_h;
    if rw == 0 || rh == 0 {
        return Vec::new();
    }
    let mut low_rows = vec![0.0f64; rw * ll_h];
    for y in 0..ll_h {
        let l = &ll[y * ll_w..(y + 1) * ll_w];
        let h = &hl[y * hl_w..(y + 1) * hl_w];
        idwt_1d_97(l, h, x0, &mut low_rows[y * rw..(y + 1) * rw]);
    }
    let mut high_rows = vec![0.0f64; rw * lh_h];
    for y in 0..lh_h {
        let l = &lh[y * ll_w..(y + 1) * ll_w];
        let h = &hh[y * hl_w..(y + 1) * hl_w];
        idwt_1d_97(l, h, x0, &mut high_rows[y * rw..(y + 1) * rw]);
    }
    let mut out = vec![0.0f64; rw * rh];
    let mut col_l = vec![0.0f64; ll_h];
    let mut col_h = vec![0.0f64; lh_h];
    let mut col_out = vec![0.0f64; rh];
    for x in 0..rw {
        for y in 0..ll_h {
            col_l[y] = low_rows[y * rw + x];
        }
        for y in 0..lh_h {
            col_h[y] = high_rows[y * rw + x];
        }
        idwt_1d_97(&col_l, &col_h, y0, &mut col_out);
        for y in 0..rh {
            out[y * rw + x] = col_out[y];
        }
    }
    out
}

// ------------------------------------------------------------------------------------------
// Tile structures & Tier-2 decoding
// ------------------------------------------------------------------------------------------

struct PrecinctBand {
    cb_x0: usize,
    cb_y0: usize,
    cb_w: usize,
    cb_h: usize,
    inc_tree: TagTree,
    zbp_tree: TagTree,
}

struct Subband {
    band_type: BandType,
    idx: usize,
    w: usize,
    h: usize,
    cb_nx: usize,
    cblks: Vec<CodeBlock>,
    /// One `PrecinctBand` per precinct (`py * num_px + px`) of the owning resolution.
    precincts: Vec<PrecinctBand>,
}

struct Resolution {
    trx0: i64,
    try0: i64,
    ppx: u8,
    ppy: u8,
    num_px: usize,
    num_py: usize,
    subbands: Vec<Subband>,
}

struct TileComp {
    tcx0: i64,
    tcy0: i64,
    tcx1: i64,
    tcy1: i64,
    resolutions: Vec<Resolution>,
}

fn build_tile_comp(tx0: i64, ty0: i64, tx1: i64, ty1: i64, cs: &CompSiz, cc: &CompCoding) -> TileComp {
    let tcx0 = ceil_div(tx0, cs.dx as i64);
    let tcy0 = ceil_div(ty0, cs.dy as i64);
    let tcx1 = ceil_div(tx1, cs.dx as i64);
    let tcy1 = ceil_div(ty1, cs.dy as i64);
    let nl = cc.decomp_levels as usize;
    let mut resolutions = Vec::with_capacity(nl + 1);

    for r in 0..=nl {
        let shift = (nl - r) as u32;
        let denom = 1i64 << shift;
        let trx0 = ceil_div(tcx0, denom);
        let try0 = ceil_div(tcy0, denom);
        let trx1 = ceil_div(tcx1, denom);
        let try1 = ceil_div(tcy1, denom);
        let (ppx, ppy) = cc.precinct_sizes.get(r).copied().unwrap_or((15, 15));
        let (num_px, num_py) = if trx1 > trx0 && try1 > try0 {
            let npx = (ceil_div(trx1, 1i64 << ppx) - floor_div(trx0, 1i64 << ppx)).max(0) as usize;
            let npy = (ceil_div(try1, 1i64 << ppy) - floor_div(try0, 1i64 << ppy)).max(0) as usize;
            (npx, npy)
        } else {
            (0, 0)
        };

        let band_specs: &[(BandType, i64, i64)] = if r == 0 {
            &[(BandType::Ll, 0, 0)]
        } else {
            &[(BandType::Hl, 1, 0), (BandType::Lh, 0, 1), (BandType::Hh, 1, 1)]
        };

        let mut subbands = Vec::with_capacity(band_specs.len());
        let nb = if r == 0 { nl } else { nl - r + 1 };
        let b_denom = 1i64 << nb;
        let xcb = if r == 0 { cc.cblk_w_exp.min(ppx) } else { cc.cblk_w_exp.min(ppx.saturating_sub(1)) };
        let ycb = if r == 0 { cc.cblk_h_exp.min(ppy) } else { cc.cblk_h_exp.min(ppy.saturating_sub(1)) };
        let cb_w_nom = 1i64 << xcb;
        let cb_h_nom = 1i64 << ycb;

        for (bi, &(btype, xo, yo)) in band_specs.iter().enumerate() {
            let sub_idx = if r == 0 { 0 } else { 1 + 3 * (r - 1) + bi };
            let (tbx0, tbx1, tby0, tby1) = if r == 0 {
                (trx0, trx1, try0, try1)
            } else {
                let xoff = xo << (nb - 1);
                let yoff = yo << (nb - 1);
                (
                    ceil_div(tcx0 - xoff, b_denom),
                    ceil_div(tcx1 - xoff, b_denom),
                    ceil_div(tcy0 - yoff, b_denom),
                    ceil_div(tcy1 - yoff, b_denom),
                )
            };
            let bw = (tbx1 - tbx0).max(0) as usize;
            let bh = (tby1 - tby0).max(0) as usize;

            let (cbx0, cbx1, cby0, cby1) = if bw > 0 && bh > 0 {
                (floor_div(tbx0, cb_w_nom), ceil_div(tbx1, cb_w_nom), floor_div(tby0, cb_h_nom), ceil_div(tby1, cb_h_nom))
            } else {
                (0, 0, 0, 0)
            };
            let cb_nx = (cbx1 - cbx0).max(0) as usize;
            let cb_ny = (cby1 - cby0).max(0) as usize;
            let mut cblks = Vec::with_capacity(cb_nx * cb_ny);
            for cy in cby0..cby1 {
                let sy0 = (cy * cb_h_nom).max(tby0);
                let sy1 = ((cy + 1) * cb_h_nom).min(tby1);
                for cx in cbx0..cbx1 {
                    let sx0 = (cx * cb_w_nom).max(tbx0);
                    let sx1 = ((cx + 1) * cb_w_nom).min(tbx1);
                    cblks.push(CodeBlock::new((sx0 - tbx0) as usize, (sy0 - tby0) as usize, (sx1 - sx0) as usize, (sy1 - sy0) as usize));
                }
            }

            let mut precincts = Vec::with_capacity(num_px * num_py);
            let prx_base = floor_div(trx0, 1i64 << ppx);
            let pry_base = floor_div(try0, 1i64 << ppy);
            for py in 0..num_py {
                let py0 = (pry_base + py as i64) << ppy;
                let py1 = py0 + (1i64 << ppy);
                let (spy0, spy1) = if r == 0 { (py0, py1) } else { (ceil_div(py0 - yo, 2), ceil_div(py1 - yo, 2)) };
                let iy0 = spy0.max(tby0);
                let iy1 = spy1.min(tby1);
                for px in 0..num_px {
                    let px0 = (prx_base + px as i64) << ppx;
                    let px1 = px0 + (1i64 << ppx);
                    let (spx0, spx1) = if r == 0 { (px0, px1) } else { (ceil_div(px0 - xo, 2), ceil_div(px1 - xo, 2)) };
                    let ix0 = spx0.max(tbx0);
                    let ix1 = spx1.min(tbx1);
                    if ix0 < ix1 && iy0 < iy1 && cb_nx > 0 && cb_ny > 0 {
                        let pcbx0 = (floor_div(ix0, cb_w_nom) - cbx0).clamp(0, cb_nx as i64) as usize;
                        let pcbx1 = (ceil_div(ix1, cb_w_nom) - cbx0).clamp(0, cb_nx as i64) as usize;
                        let pcby0 = (floor_div(iy0, cb_h_nom) - cby0).clamp(0, cb_ny as i64) as usize;
                        let pcby1 = (ceil_div(iy1, cb_h_nom) - cby0).clamp(0, cb_ny as i64) as usize;
                        let pw = pcbx1.saturating_sub(pcbx0);
                        let ph = pcby1.saturating_sub(pcby0);
                        precincts.push(PrecinctBand {
                            cb_x0: pcbx0,
                            cb_y0: pcby0,
                            cb_w: pw,
                            cb_h: ph,
                            inc_tree: TagTree::new(pw, ph),
                            zbp_tree: TagTree::new(pw, ph),
                        });
                    } else {
                        precincts.push(PrecinctBand { cb_x0: 0, cb_y0: 0, cb_w: 0, cb_h: 0, inc_tree: TagTree::new(1, 1), zbp_tree: TagTree::new(1, 1) });
                    }
                }
            }

            subbands.push(Subband { band_type: btype, idx: sub_idx, w: bw, h: bh, cb_nx, cblks, precincts });
        }

        resolutions.push(Resolution { trx0, try0, ppx, ppy, num_px, num_py, subbands });
    }

    TileComp { tcx0, tcy0, tcx1, tcy1, resolutions }
}

/// Splits `new_passes` starting at `first_pass` into terminated segment chunks according to `cblk_style`.
fn plan_segments(first_pass: u32, new_passes: u32, cblk_style: u8) -> Vec<(u32, bool)> {
    let bypass = (cblk_style & 0x01) != 0;
    let termall = (cblk_style & 0x04) != 0;
    if !bypass && !termall {
        return vec![(new_passes, false)];
    }
    let mut out: Vec<(u32, bool)> = Vec::new();
    for i in 0..new_passes {
        let p = first_pass + i;
        let is_raw = bypass && p >= 10 && ((p - 10) % 3) != 2;
        if termall {
            out.push((1, is_raw));
        } else {
            // BYPASS without TERMALL:
            // passes 0..=9 -> MQ (segment ends at pass 9)
            // passes >= 10: pairs (sigprop, magref) are RAW, cleanup is MQ
            let starts_new = p == 10 || (p > 10 && ((p - 10) % 3 == 0 || (p - 10) % 3 == 2));
            if out.is_empty() || starts_new {
                out.push((1, is_raw));
            } else {
                out.last_mut().unwrap().0 += 1;
            }
        }
    }
    out
}

fn decode_packet(
    tcomps: &mut [TileComp],
    cp: &CodingParams,
    c: usize,
    r: usize,
    p_idx: usize,
    layer: u32,
    hdr_data: &[u8],
    hdr_pos: &mut usize,
    body_data: &[u8],
    body_pos: &mut usize,
    separate_hdr: bool,
) -> bool {
    if !separate_hdr {
        // Optional SOP marker (`0xFF91 0x0004 Nsop`).
        if cp.use_sop && *body_pos + 6 <= body_data.len() && body_data[*body_pos] == 0xFF && body_data[*body_pos + 1] == 0x91 {
            *body_pos += 6;
        }
        *hdr_pos = *body_pos;
    }
    if *hdr_pos >= hdr_data.len() {
        return false;
    }

    let cblk_style = cp.comp_coding[c].cblk_style;
    let res = &mut tcomps[c].resolutions[r];
    if p_idx >= res.num_px * res.num_py {
        return true;
    }

    let mut pr = PktBitReader::new(hdr_data, *hdr_pos);
    let Some(non_empty) = pr.read_bit() else {
        return false;
    };
    if non_empty == 0 {
        pr.byte_align();
        if cp.use_eph {
            pr.skip_eph();
        }
        *hdr_pos = pr.pos;
        if !separate_hdr {
            *body_pos = *hdr_pos;
        }
        return true;
    }

    // Collect (subband_idx, cblk_idx, seg_specs: Vec<(passes, raw, byte_len)>)
    let mut contributions: Vec<(usize, usize, Vec<(u32, bool, usize)>)> = Vec::new();

    for (sb_i, sb) in res.subbands.iter_mut().enumerate() {
        let pb = &mut sb.precincts[p_idx];
        for py in 0..pb.cb_h {
            for px in 0..pb.cb_w {
                let cb_idx = (pb.cb_y0 + py) * sb.cb_nx + (pb.cb_x0 + px);
                let cb = &mut sb.cblks[cb_idx];
                let included_now = if !cb.included {
                    let Some((val, known)) = pb.inc_tree.decode(px, py, layer + 1, &mut pr) else {
                        return false;
                    };
                    if known && val <= layer {
                        cb.included = true;
                        let Some((zbp, _)) = pb.zbp_tree.decode(px, py, u32::MAX, &mut pr) else {
                            return false;
                        };
                        cb.zbp = zbp;
                        true
                    } else {
                        false
                    }
                } else {
                    match pr.read_bit() {
                        Some(b) => b != 0,
                        None => return false,
                    }
                };

                if !included_now {
                    continue;
                }
                let Some(new_passes) = read_num_passes(&mut pr) else {
                    return false;
                };
                while let Some(b) = pr.read_bit() {
                    if b == 1 {
                        cb.lblock += 1;
                    } else {
                        break;
                    }
                }

                let seg_plan = plan_segments(cb.total_passes, new_passes, cblk_style);
                let mut seg_lens = Vec::with_capacity(seg_plan.len());
                for (sp, is_raw) in seg_plan {
                    let nbits = cb.lblock + floor_log2(sp);
                    let Some(slen) = pr.read_bits(nbits) else {
                        return false;
                    };
                    seg_lens.push((sp, is_raw, slen as usize));
                }
                cb.total_passes += new_passes;
                contributions.push((sb_i, cb_idx, seg_lens));
            }
        }
    }

    pr.byte_align();
    if cp.use_eph {
        pr.skip_eph();
    }
    *hdr_pos = pr.pos;
    if !separate_hdr {
        *body_pos = *hdr_pos;
    }

    // Read packet body bytes into code-block segments.
    let termall = (cblk_style & 0x04) != 0;
    let bypass = (cblk_style & 0x01) != 0;
    for (sb_i, cb_idx, seg_lens) in contributions {
        let cb = &mut res.subbands[sb_i].cblks[cb_idx];
        for (sp, is_raw, slen) in seg_lens {
            let end = (*body_pos + slen).min(body_data.len());
            let slice = &body_data[*body_pos..end];
            *body_pos = end;
            // Append to existing segment if continuous (no TERMALL and same coding mode without new boundary).
            let can_append = !termall && !bypass && !cb.segs.is_empty();
            if can_append {
                let last = cb.segs.last_mut().unwrap();
                last.passes += sp;
                last.data.extend_from_slice(slice);
            } else if !termall && bypass && !cb.segs.is_empty() && cb.segs.last().unwrap().raw == is_raw && {
                // Only merge if we haven't crossed a bypass/MQ boundary.
                let prev_total = cb.total_passes - sp;
                !(prev_total == 10 || (prev_total > 10 && ((prev_total - 10) % 3 == 0 || (prev_total - 10) % 3 == 2)))
            } {
                let last = cb.segs.last_mut().unwrap();
                last.passes += sp;
                last.data.extend_from_slice(slice);
            } else {
                cb.segs.push(CodeBlockSeg { passes: sp, raw: is_raw, data: slice.to_vec() });
            }
        }
    }

    true
}

fn decode_tile_packets(
    tcomps: &mut [TileComp],
    siz: &Siz,
    cp: &CodingParams,
    tx0: i64,
    ty0: i64,
    tx1: i64,
    ty1: i64,
    packed_hdrs: Option<&[u8]>,
    body_data: &[u8],
) {
    let ncomp = tcomps.len();
    let max_res = tcomps.iter().map(|tc| tc.resolutions.len()).max().unwrap_or(1);
    let max_layers = cp.num_layers as usize;

    // Track already-decoded (comp, res, precinct, layer) to support multi-POC volumes cleanly.
    let mut seen: Vec<Vec<Vec<u32>>> = (0..ncomp)
        .map(|c| {
            tcomps[c]
                .resolutions
                .iter()
                .map(|res| vec![0u32; res.num_px * res.num_py])
                .collect()
        })
        .collect();

    let (hdr_data, separate_hdr) = match packed_hdrs {
        Some(h) if !h.is_empty() => (h, true),
        _ => (body_data, false),
    };
    let mut hdr_pos = 0usize;
    let mut body_pos = 0usize;

    let pocs: Vec<PocEntry> = if cp.pocs.is_empty() {
        vec![PocEntry {
            r_start: 0,
            c_start: 0,
            l_end: cp.num_layers,
            r_end: max_res as u8,
            c_end: ncomp as u16,
            prog_order: cp.prog_order,
        }]
    } else {
        cp.pocs.clone()
    };

    for poc in &pocs {
        let r0 = poc.r_start as usize;
        let r1 = (poc.r_end as usize).min(max_res);
        let c0 = poc.c_start as usize;
        let c1 = (poc.c_end as usize).min(ncomp);
        let l_end = (poc.l_end as usize).min(max_layers);

        let mut emit = |c: usize, r: usize, p_idx: usize, l: usize, tcomps: &mut [TileComp]| -> bool {
            if c >= ncomp || r >= tcomps[c].resolutions.len() {
                return true;
            }
            if p_idx >= seen[c][r].len() {
                return true;
            }
            if seen[c][r][p_idx] > l as u32 {
                return true;
            }
            seen[c][r][p_idx] = (l + 1) as u32;
            decode_packet(tcomps, cp, c, r, p_idx, l as u32, hdr_data, &mut hdr_pos, body_data, &mut body_pos, separate_hdr)
        };

        match poc.prog_order {
            0 => {
                // LRCP
                'lrcp: for l in 0..l_end {
                    for r in r0..r1 {
                        for c in c0..c1 {
                            if r >= tcomps[c].resolutions.len() {
                                continue;
                            }
                            let np = tcomps[c].resolutions[r].num_px * tcomps[c].resolutions[r].num_py;
                            for p_idx in 0..np {
                                if !emit(c, r, p_idx, l, tcomps) {
                                    break 'lrcp;
                                }
                            }
                        }
                    }
                }
            }
            1 => {
                // RLCP
                'rlcp: for r in r0..r1 {
                    for l in 0..l_end {
                        for c in c0..c1 {
                            if r >= tcomps[c].resolutions.len() {
                                continue;
                            }
                            let np = tcomps[c].resolutions[r].num_px * tcomps[c].resolutions[r].num_py;
                            for p_idx in 0..np {
                                if !emit(c, r, p_idx, l, tcomps) {
                                    break 'rlcp;
                                }
                            }
                        }
                    }
                }
            }
            2 => {
                // RPCL (Annex B.12.1.3)
                'rpcl: for r in r0..r1 {
                    let mut step_x = i64::MAX;
                    let mut step_y = i64::MAX;
                    for c in c0..c1 {
                        if r < tcomps[c].resolutions.len() {
                            let nl = cp.comp_coding[c].decomp_levels as u32;
                            let res = &tcomps[c].resolutions[r];
                            let sx = (siz.comps[c].dx as i64) << (res.ppx as u32 + nl - r as u32).min(30);
                            let sy = (siz.comps[c].dy as i64) << (res.ppy as u32 + nl - r as u32).min(30);
                            step_x = step_x.min(sx.max(1));
                            step_y = step_y.min(sy.max(1));
                        }
                    }
                    if step_x == i64::MAX || step_y == i64::MAX {
                        continue;
                    }
                    let mut y = ty0;
                    while y < ty1 {
                        let mut x = tx0;
                        while x < tx1 {
                            for c in c0..c1 {
                                if r >= tcomps[c].resolutions.len() {
                                    continue;
                                }
                                let nl = cp.comp_coding[c].decomp_levels as u32;
                                let res = &tcomps[c].resolutions[r];
                                if res.num_px == 0 || res.num_py == 0 {
                                    continue;
                                }
                                let sx = (siz.comps[c].dx as i64) << (res.ppx as u32 + nl - r as u32).min(30);
                                let sy = (siz.comps[c].dy as i64) << (res.ppy as u32 + nl - r as u32).min(30);
                                let rx_hit = (x % sx == 0) || (x == tx0 && (res.trx0 << (nl - r as u32)) * (siz.comps[c].dx as i64) % sx != 0);
                                let ry_hit = (y % sy == 0) || (y == ty0 && (res.try0 << (nl - r as u32)) * (siz.comps[c].dy as i64) % sy != 0);
                                if rx_hit && ry_hit {
                                    let px = (floor_div(ceil_div(x, (siz.comps[c].dx as i64) << (nl - r as u32)), 1i64 << res.ppx) - floor_div(res.trx0, 1i64 << res.ppx)) as usize;
                                    let py = (floor_div(ceil_div(y, (siz.comps[c].dy as i64) << (nl - r as u32)), 1i64 << res.ppy) - floor_div(res.try0, 1i64 << res.ppy)) as usize;
                                    if px < res.num_px && py < res.num_py {
                                        let p_idx = py * res.num_px + px;
                                        for l in 0..l_end {
                                            if !emit(c, r, p_idx, l, tcomps) {
                                                break 'rpcl;
                                            }
                                        }
                                    }
                                }
                            }
                            x = if x == tx0 { ((tx0 / step_x) + 1) * step_x } else { x + step_x };
                        }
                        y = if y == ty0 { ((ty0 / step_y) + 1) * step_y } else { y + step_y };
                    }
                }
            }
            3 => {
                // PCRL (Annex B.12.1.4)
                let mut step_x = i64::MAX;
                let mut step_y = i64::MAX;
                for c in c0..c1 {
                    let nl = cp.comp_coding[c].decomp_levels as u32;
                    for r in r0..r1.min(tcomps[c].resolutions.len()) {
                        let res = &tcomps[c].resolutions[r];
                        let sx = (siz.comps[c].dx as i64) << (res.ppx as u32 + nl - r as u32).min(30);
                        let sy = (siz.comps[c].dy as i64) << (res.ppy as u32 + nl - r as u32).min(30);
                        step_x = step_x.min(sx.max(1));
                        step_y = step_y.min(sy.max(1));
                    }
                }
                if step_x < i64::MAX && step_y < i64::MAX {
                    let mut y = ty0;
                    'pcrl: while y < ty1 {
                        let mut x = tx0;
                        while x < tx1 {
                            for c in c0..c1 {
                                let nl = cp.comp_coding[c].decomp_levels as u32;
                                for r in r0..r1.min(tcomps[c].resolutions.len()) {
                                    let res = &tcomps[c].resolutions[r];
                                    if res.num_px == 0 || res.num_py == 0 {
                                        continue;
                                    }
                                    let sx = (siz.comps[c].dx as i64) << (res.ppx as u32 + nl - r as u32).min(30);
                                    let sy = (siz.comps[c].dy as i64) << (res.ppy as u32 + nl - r as u32).min(30);
                                    let rx_hit = (x % sx == 0) || (x == tx0 && (res.trx0 << (nl - r as u32)) * (siz.comps[c].dx as i64) % sx != 0);
                                    let ry_hit = (y % sy == 0) || (y == ty0 && (res.try0 << (nl - r as u32)) * (siz.comps[c].dy as i64) % sy != 0);
                                    if rx_hit && ry_hit {
                                        let px = (floor_div(ceil_div(x, (siz.comps[c].dx as i64) << (nl - r as u32)), 1i64 << res.ppx) - floor_div(res.trx0, 1i64 << res.ppx)) as usize;
                                        let py = (floor_div(ceil_div(y, (siz.comps[c].dy as i64) << (nl - r as u32)), 1i64 << res.ppy) - floor_div(res.try0, 1i64 << res.ppy)) as usize;
                                        if px < res.num_px && py < res.num_py {
                                            let p_idx = py * res.num_px + px;
                                            for l in 0..l_end {
                                                if !emit(c, r, p_idx, l, tcomps) {
                                                    break 'pcrl;
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            x = if x == tx0 { ((tx0 / step_x) + 1) * step_x } else { x + step_x };
                        }
                        y = if y == ty0 { ((ty0 / step_y) + 1) * step_y } else { y + step_y };
                    }
                }
            }
            _ => {
                // CPRL (Annex B.12.1.5)
                'cprl: for c in c0..c1 {
                    let nl = cp.comp_coding[c].decomp_levels as u32;
                    let mut step_x = i64::MAX;
                    let mut step_y = i64::MAX;
                    for r in r0..r1.min(tcomps[c].resolutions.len()) {
                        let res = &tcomps[c].resolutions[r];
                        let sx = (siz.comps[c].dx as i64) << (res.ppx as u32 + nl - r as u32).min(30);
                        let sy = (siz.comps[c].dy as i64) << (res.ppy as u32 + nl - r as u32).min(30);
                        step_x = step_x.min(sx.max(1));
                        step_y = step_y.min(sy.max(1));
                    }
                    if step_x == i64::MAX || step_y == i64::MAX {
                        continue;
                    }
                    let mut y = ty0;
                    while y < ty1 {
                        let mut x = tx0;
                        while x < tx1 {
                            for r in r0..r1.min(tcomps[c].resolutions.len()) {
                                let res = &tcomps[c].resolutions[r];
                                if res.num_px == 0 || res.num_py == 0 {
                                    continue;
                                }
                                let sx = (siz.comps[c].dx as i64) << (res.ppx as u32 + nl - r as u32).min(30);
                                let sy = (siz.comps[c].dy as i64) << (res.ppy as u32 + nl - r as u32).min(30);
                                let rx_hit = (x % sx == 0) || (x == tx0 && (res.trx0 << (nl - r as u32)) * (siz.comps[c].dx as i64) % sx != 0);
                                let ry_hit = (y % sy == 0) || (y == ty0 && (res.try0 << (nl - r as u32)) * (siz.comps[c].dy as i64) % sy != 0);
                                if rx_hit && ry_hit {
                                    let px = (floor_div(ceil_div(x, (siz.comps[c].dx as i64) << (nl - r as u32)), 1i64 << res.ppx) - floor_div(res.trx0, 1i64 << res.ppx)) as usize;
                                    let py = (floor_div(ceil_div(y, (siz.comps[c].dy as i64) << (nl - r as u32)), 1i64 << res.ppy) - floor_div(res.try0, 1i64 << res.ppy)) as usize;
                                    if px < res.num_px && py < res.num_py {
                                        let p_idx = py * res.num_px + px;
                                        for l in 0..l_end {
                                            if !emit(c, r, p_idx, l, tcomps) {
                                                break 'cprl;
                                            }
                                        }
                                    }
                                }
                            }
                            x = if x == tx0 { ((tx0 / step_x) + 1) * step_x } else { x + step_x };
                        }
                        y = if y == ty0 { ((ty0 / step_y) + 1) * step_y } else { y + step_y };
                    }
                }
            }
        }
    }
}

// ------------------------------------------------------------------------------------------
// Tile reconstruction (Tier-1 + Dequant + IDWT + MCT)
// ------------------------------------------------------------------------------------------

enum TilePlane {
    Rev(Vec<i32>),
    Irr(Vec<f64>),
}

fn decode_subband_53(sb: &Subband, mb: u32, cblk_style: u8, roi_shift: u8) -> Vec<i32> {
    let mut out = vec![0i32; sb.w * sb.h];
    let roi_thresh = if roi_shift > 0 && roi_shift < 31 { 1u32 << roi_shift } else { 0 };
    for cb in &sb.cblks {
        if cb.total_passes == 0 || cb.w == 0 || cb.h == 0 {
            continue;
        }
        let (mags, flags, _, _) = decode_codeblock(cb, sb.band_type, mb, cblk_style);
        let stride = cb.w + 2;
        for y in 0..cb.h {
            let dst_row = (cb.y0 + y) * sb.w + cb.x0;
            for x in 0..cb.w {
                let mut m = mags[y * cb.w + x];
                if m == 0 {
                    continue;
                }
                if roi_thresh != 0 && m >= roi_thresh {
                    m >>= roi_shift;
                }
                let neg = (flags[(y + 1) * stride + (x + 1)] & FLAG_SIGN) != 0;
                out[dst_row + x] = if neg { -(m as i32) } else { m as i32 };
            }
        }
    }
    out
}

fn decode_subband_97(sb: &Subband, mb: u32, delta: f64, cblk_style: u8, roi_shift: u8) -> Vec<f64> {
    let mut out = vec![0.0f64; sb.w * sb.h];
    let roi_thresh = if roi_shift > 0 && roi_shift < 31 { 1u32 << roi_shift } else { 0 };
    for cb in &sb.cblks {
        if cb.total_passes == 0 || cb.w == 0 || cb.h == 0 {
            continue;
        }
        let (mags, flags, last_pass, end_bp) = decode_codeblock(cb, sb.band_type, mb, cblk_style);
        let stride = cb.w + 2;
        let half_base = 0.5 * (1u64 << end_bp.min(30)) as f64;
        for y in 0..cb.h {
            let dst_row = (cb.y0 + y) * sb.w + cb.x0;
            for x in 0..cb.w {
                let mut m = mags[y * cb.w + x];
                if m == 0 {
                    continue;
                }
                let f = flags[(y + 1) * stride + (x + 1)];
                let half = if last_pass == 1 && (f & FLAG_VISITED) == 0 {
                    half_base * 2.0
                } else {
                    half_base
                };
                let mut val = m as f64 + half;
                if roi_thresh != 0 && m >= roi_thresh {
                    m >>= roi_shift;
                    val = m as f64 + half / (roi_thresh as f64);
                }
                let scaled = val * delta;
                out[dst_row + x] = if (f & FLAG_SIGN) != 0 { -scaled } else { scaled };
            }
        }
    }
    out
}

fn reconstruct_component(tc: &TileComp, cs: &CompSiz, cc: &CompCoding, cq: &CompQuant, roi_shift: u8) -> TilePlane {
    let nl = cc.decomp_levels as usize;
    let reversible = cc.transform == 1;
    let g = cq.guard_bits as u32;

    if reversible {
        let ll_sb = &tc.resolutions[0].subbands[0];
        let (exp0, _) = cq.subband_params(0, cc.decomp_levels);
        let mb0 = (g + exp0 as u32).saturating_sub(1) + roi_shift as u32;
        let mut cur = decode_subband_53(ll_sb, mb0, cc.cblk_style, roi_shift);
        let mut cur_w = ll_sb.w;
        let mut cur_h = ll_sb.h;

        for r in 1..=nl {
            let res = &tc.resolutions[r];
            let hl_sb = &res.subbands[0];
            let lh_sb = &res.subbands[1];
            let hh_sb = &res.subbands[2];
            let dec = |sb: &Subband| {
                let (exp, _) = cq.subband_params(sb.idx, cc.decomp_levels);
                let mb = (g + exp as u32).saturating_sub(1) + roi_shift as u32;
                decode_subband_53(sb, mb, cc.cblk_style, roi_shift)
            };
            let hl = dec(hl_sb);
            let lh = dec(lh_sb);
            let hh = dec(hh_sb);
            cur = idwt_2d_53(&cur, &hl, &lh, &hh, cur_w, hl_sb.w, cur_h, lh_sb.h, res.trx0, res.try0);
            cur_w += hl_sb.w;
            cur_h += lh_sb.h;
        }
        TilePlane::Rev(cur)
    } else {
        let ll_sb = &tc.resolutions[0].subbands[0];
        let (exp0, mant0) = cq.subband_params(0, cc.decomp_levels);
        let mb0 = (g + exp0 as u32).saturating_sub(1) + roi_shift as u32;
        let rb0 = cs.precision as i32 + BandType::Ll.log2_gain() as i32;
        let delta0 = 2.0_f64.powi(rb0 - exp0 as i32) * (1.0 + mant0 as f64 / 2048.0);
        let mut cur = decode_subband_97(ll_sb, mb0, delta0, cc.cblk_style, roi_shift);
        let mut cur_w = ll_sb.w;
        let mut cur_h = ll_sb.h;

        for r in 1..=nl {
            let res = &tc.resolutions[r];
            let hl_sb = &res.subbands[0];
            let lh_sb = &res.subbands[1];
            let hh_sb = &res.subbands[2];
            let dec = |sb: &Subband| {
                let (exp, mant) = cq.subband_params(sb.idx, cc.decomp_levels);
                let mb = (g + exp as u32).saturating_sub(1) + roi_shift as u32;
                let rb = cs.precision as i32 + sb.band_type.log2_gain() as i32;
                let delta = 2.0_f64.powi(rb - exp as i32) * (1.0 + mant as f64 / 2048.0);
                decode_subband_97(sb, mb, delta, cc.cblk_style, roi_shift)
            };
            let hl = dec(hl_sb);
            let lh = dec(lh_sb);
            let hh = dec(hh_sb);
            cur = idwt_2d_97(&cur, &hl, &lh, &hh, cur_w, hl_sb.w, cur_h, lh_sb.h, res.trx0, res.try0);
            cur_w += hl_sb.w;
            cur_h += lh_sb.h;
        }
        TilePlane::Irr(cur)
    }
}

// ------------------------------------------------------------------------------------------
// Codestream parser & top-level decoder
// ------------------------------------------------------------------------------------------

struct TileAccum {
    cp: CodingParams,
    ppt_chunks: Vec<(u8, Vec<u8>)>,
    data: Vec<u8>,
}

fn decode_codestream(cs: &[u8]) -> Result<(usize, usize, Vec<Vec<u8>>, Vec<CompSiz>), String> {
    if cs.len() < 4 || cs[0] != 0xFF || cs[1] != 0x4F {
        return Err("missing J2K SOC marker (0xFF4F)".into());
    }
    let mut p = 2usize;
    let mut siz: Option<Siz> = None;
    let mut main_cp: Option<CodingParams> = None;
    let mut ppm_chunks: Vec<(u8, Vec<u8>)> = Vec::new();
    let mut tiles: Vec<Option<TileAccum>> = Vec::new();

    // Parse main header markers until first SOT (0xFF90).
    while p + 2 <= cs.len() {
        let mk = u16_be(cs, p);
        if mk == 0xFF90 || mk == 0xFFD9 {
            break;
        }
        p += 2;
        if mk == 0xFF4F || (0xFF30..=0xFF3F).contains(&mk) {
            continue;
        }
        if p + 2 > cs.len() {
            break;
        }
        let mlen = u16_be(cs, p) as usize;
        if mlen < 2 || p + mlen > cs.len() {
            return Err(format!("invalid marker 0x{mk:04X} length {mlen}"));
        }
        let seg = &cs[p + 2..p + mlen];
        p += mlen;

        if mk == 0xFF51 {
            // SIZ
            if seg.len() < 36 {
                return Err("truncated SIZ marker".into());
            }
            let xsiz = u32_be(seg, 2);
            let ysiz = u32_be(seg, 6);
            let xosiz = u32_be(seg, 10);
            let yosiz = u32_be(seg, 14);
            let xtsiz = u32_be(seg, 18).max(1);
            let ytsiz = u32_be(seg, 22).max(1);
            let xtosiz = u32_be(seg, 26);
            let ytosiz = u32_be(seg, 30);
            let csiz = u16_be(seg, 34) as usize;
            if csiz == 0 || seg.len() < 36 + csiz * 3 {
                return Err("invalid SIZ component table".into());
            }
            let mut comps = Vec::with_capacity(csiz);
            for i in 0..csiz {
                let s = seg[36 + i * 3];
                let dx = seg[36 + i * 3 + 1].max(1) as u32;
                let dy = seg[36 + i * 3 + 2].max(1) as u32;
                comps.push(CompSiz { signed: (s & 0x80) != 0, precision: ((s & 0x7F) + 1).clamp(1, 31), dx, dy });
            }
            if xsiz <= xosiz || ysiz <= yosiz {
                return Err("empty J2K image dimensions".into());
            }
            let num_tx = ceil_div(xsiz as i64 - xtosiz as i64, xtsiz as i64).max(1) as u32;
            let num_ty = ceil_div(ysiz as i64 - ytosiz as i64, ytsiz as i64).max(1) as u32;
            let ntiles = (num_tx as usize).saturating_mul(num_ty as usize);
            if ntiles > 65536 {
                return Err("too many J2K tiles".into());
            }
            tiles = (0..ntiles).map(|_| None).collect();
            main_cp = Some(CodingParams::new(csiz));
            siz = Some(Siz { xsiz, ysiz, xosiz, yosiz, xtsiz, ytsiz, xtosiz, ytosiz, comps, num_tx });
        } else if let (Some(sz), Some(cp)) = (&siz, &mut main_cp) {
            apply_header_marker(mk, seg, sz.comps.len(), cp, None, Some(&mut ppm_chunks))?;
        }
    }

    let siz = siz.ok_or_else(|| "missing J2K SIZ marker".to_string())?;
    let main_cp = main_cp.ok_or_else(|| "missing J2K coding params".to_string())?;
    let ncomp = siz.comps.len();

    // Parse all tile-parts (SOT ... SOD ... data ...).
    while p + 2 <= cs.len() {
        let mk = u16_be(cs, p);
        if mk == 0xFFD9 {
            break;
        }
        if mk != 0xFF90 {
            p += 1;
            continue;
        }
        let sot_start = p;
        if p + 12 > cs.len() {
            break;
        }
        let lsot = u16_be(cs, p + 2) as usize;
        let isot = u16_be(cs, p + 4) as usize;
        let psot = u32_be(cs, p + 6) as usize;
        p += 2 + lsot;

        let tp_end = if psot == 0 {
            // Extends until EOC (0xFFD9) or end of stream.
            let mut e = cs.len();
            if e >= 2 && cs[e - 2] == 0xFF && cs[e - 1] == 0xD9 {
                e -= 2;
            }
            e
        } else {
            (sot_start + psot).min(cs.len())
        };

        if isot >= tiles.len() {
            p = tp_end;
            continue;
        }
        let accum = tiles[isot].get_or_insert_with(|| TileAccum { cp: main_cp.clone(), ppt_chunks: Vec::new(), data: Vec::new() });

        // Tile-part header markers until SOD (0xFF93).
        while p + 2 <= tp_end {
            let tmk = u16_be(cs, p);
            p += 2;
            if tmk == 0xFF93 {
                break;
            }
            if p + 2 > tp_end {
                break;
            }
            let tlen = u16_be(cs, p) as usize;
            if tlen < 2 || p + tlen > tp_end {
                break;
            }
            let seg = &cs[p + 2..p + tlen];
            p += tlen;
            apply_header_marker(tmk, seg, ncomp, &mut accum.cp, Some(&mut accum.ppt_chunks), None)?;
        }

        if p <= tp_end {
            accum.data.extend_from_slice(&cs[p..tp_end]);
        }
        p = tp_end;
    }

    // Reassemble PPM packed packet headers per tile-part if present.
    let mut ppm_per_tile: Vec<Vec<u8>> = Vec::new();
    if !ppm_chunks.is_empty() {
        ppm_chunks.sort_by_key(|(z, _)| *z);
        let mut all_ppm = Vec::new();
        for (_, chunk) in ppm_chunks {
            all_ppm.extend_from_slice(&chunk);
        }
        let mut o = 0usize;
        while o + 4 <= all_ppm.len() {
            let nppm = u32_be(&all_ppm, o) as usize;
            o += 4;
            let end = (o + nppm).min(all_ppm.len());
            ppm_per_tile.push(all_ppm[o..end].to_vec());
            o = end;
        }
    }

    let img_w = (siz.xsiz - siz.xosiz) as usize;
    let img_h = (siz.ysiz - siz.yosiz) as usize;
    if img_w == 0 || img_h == 0 || img_w > (1 << 16) || img_h > (1 << 16) {
        return Err(format!("invalid J2K dimensions {img_w}x{img_h}"));
    }

    // Allocate per-component output planes at full image dimensions (subsampled components upsampled on copy).
    let mut comp_planes: Vec<Vec<u8>> = (0..ncomp).map(|_| vec![0u8; img_w * img_h]).collect();

    for (t_idx, slot) in tiles.into_iter().enumerate() {
        let Some(mut accum) = slot else { continue };
        let tx = (t_idx as u32) % siz.num_tx;
        let ty = (t_idx as u32) / siz.num_tx;
        let tx0 = (siz.xtosiz as i64 + tx as i64 * siz.xtsiz as i64).max(siz.xosiz as i64);
        let ty0 = (siz.ytosiz as i64 + ty as i64 * siz.ytsiz as i64).max(siz.yosiz as i64);
        let tx1 = (siz.xtosiz as i64 + (tx as i64 + 1) * siz.xtsiz as i64).min(siz.xsiz as i64);
        let ty1 = (siz.ytosiz as i64 + (ty as i64 + 1) * siz.ytsiz as i64).min(siz.ysiz as i64);
        if tx0 >= tx1 || ty0 >= ty1 {
            continue;
        }

        let mut tcomps: Vec<TileComp> = (0..ncomp)
            .map(|c| build_tile_comp(tx0, ty0, tx1, ty1, &siz.comps[c], &accum.cp.comp_coding[c]))
            .collect();

        // Assemble PPT or PPM packed headers for this tile if present.
        let packed_hdr: Option<Vec<u8>> = if !accum.ppt_chunks.is_empty() {
            accum.ppt_chunks.sort_by_key(|(z, _)| *z);
            let mut v = Vec::new();
            for (_, chunk) in accum.ppt_chunks {
                v.extend_from_slice(&chunk);
            }
            Some(v)
        } else if t_idx < ppm_per_tile.len() {
            Some(ppm_per_tile[t_idx].clone())
        } else {
            None
        };

        decode_tile_packets(&mut tcomps, &siz, &accum.cp, tx0, ty0, tx1, ty1, packed_hdr.as_deref(), &accum.data);

        let mut planes: Vec<TilePlane> = (0..ncomp)
            .map(|c| reconstruct_component(&tcomps[c], &siz.comps[c], &accum.cp.comp_coding[c], &accum.cp.comp_quant[c], accum.cp.roi_shift[c]))
            .collect();

        // Inverse MCT (RCT for 5/3, ICT for 9/7) on first 3 components if same dimensions.
        if accum.cp.mct == 1 && ncomp >= 3 {
            let same_grid = (0..3).all(|c| {
                tcomps[c].tcx0 == tcomps[0].tcx0
                    && tcomps[c].tcx1 == tcomps[0].tcx1
                    && tcomps[c].tcy0 == tcomps[0].tcy0
                    && tcomps[c].tcy1 == tcomps[0].tcy1
            });
            if same_grid {
                let (p0, rest) = planes.split_at_mut(1);
                let (p1, p2) = rest.split_at_mut(1);
                match (&mut p0[0], &mut p1[0], &mut p2[0]) {
                    (TilePlane::Rev(y0), TilePlane::Rev(y1), TilePlane::Rev(y2)) => {
                        for i in 0..y0.len().min(y1.len()).min(y2.len()) {
                            let g = y0[i] - ((y1[i] + y2[i]) >> 2);
                            let r = y2[i] + g;
                            let b = y1[i] + g;
                            y0[i] = r;
                            y1[i] = g;
                            y2[i] = b;
                        }
                    }
                    (TilePlane::Irr(y0), TilePlane::Irr(y1), TilePlane::Irr(y2)) => {
                        for i in 0..y0.len().min(y1.len()).min(y2.len()) {
                            let yy = y0[i];
                            let cb = y1[i];
                            let cr = y2[i];
                            y0[i] = yy + 1.402 * cr;
                            y1[i] = yy - 0.34413 * cb - 0.71414 * cr;
                            y2[i] = yy + 1.772 * cb;
                        }
                    }
                    _ => {}
                }
            }
        }

        // DC level shift, clamp, scale to 8-bit, and copy into image plane (handling subsampling).
        for c in 0..ncomp {
            let cs_c = &siz.comps[c];
            let tc = &tcomps[c];
            let cw = (tc.tcx1 - tc.tcx0).max(0) as usize;
            let ch = (tc.tcy1 - tc.tcy0).max(0) as usize;
            if cw == 0 || ch == 0 {
                continue;
            }
            let max_val = (1i64 << cs_c.precision) - 1;
            let dc_shift = if cs_c.signed { 0i64 } else { 1i64 << (cs_c.precision - 1) };
            let to_u8 = |v: f64| -> u8 {
                let shifted = if cs_c.signed {
                    (v + (1i64 << (cs_c.precision - 1)) as f64).round()
                } else {
                    (v + dc_shift as f64).round()
                };
                let clamped = shifted.clamp(0.0, max_val as f64) as u64;
                if cs_c.precision == 8 {
                    clamped as u8
                } else if cs_c.precision > 8 {
                    (clamped >> (cs_c.precision - 8)) as u8
                } else {
                    ((clamped * 255 + (max_val as u64 / 2)) / max_val as u64) as u8
                }
            };

            let dst = &mut comp_planes[c];
            let dx = cs_c.dx as i64;
            let dy = cs_c.dy as i64;
            let x_off = (tx0 - siz.xosiz as i64) as usize;
            let y_off = (ty0 - siz.yosiz as i64) as usize;
            let tw = (tx1 - tx0) as usize;
            let th = (ty1 - ty0) as usize;

            match &planes[c] {
                TilePlane::Rev(src) => {
                    if dx == 1 && dy == 1 && cw == tw && ch == th {
                        for y in 0..th {
                            let drow = &mut dst[(y_off + y) * img_w + x_off..(y_off + y) * img_w + x_off + tw];
                            let srow = &src[y * cw..y * cw + tw];
                            for (d, &s) in drow.iter_mut().zip(srow) {
                                *d = to_u8(s as f64);
                            }
                        }
                    } else {
                        for y in 0..th {
                            let sy = (floor_div(ty0 + y as i64, dy) - tc.tcy0).clamp(0, ch as i64 - 1) as usize;
                            let drow = &mut dst[(y_off + y) * img_w + x_off..(y_off + y) * img_w + x_off + tw];
                            for x in 0..tw {
                                let sx = (floor_div(tx0 + x as i64, dx) - tc.tcx0).clamp(0, cw as i64 - 1) as usize;
                                drow[x] = to_u8(src[sy * cw + sx] as f64);
                            }
                        }
                    }
                }
                TilePlane::Irr(src) => {
                    if dx == 1 && dy == 1 && cw == tw && ch == th {
                        for y in 0..th {
                            let drow = &mut dst[(y_off + y) * img_w + x_off..(y_off + y) * img_w + x_off + tw];
                            let srow = &src[y * cw..y * cw + tw];
                            for (d, &s) in drow.iter_mut().zip(srow) {
                                *d = to_u8(s);
                            }
                        }
                    } else {
                        for y in 0..th {
                            let sy = (floor_div(ty0 + y as i64, dy) - tc.tcy0).clamp(0, ch as i64 - 1) as usize;
                            let drow = &mut dst[(y_off + y) * img_w + x_off..(y_off + y) * img_w + x_off + tw];
                            for x in 0..tw {
                                let sx = (floor_div(tx0 + x as i64, dx) - tc.tcx0).clamp(0, cw as i64 - 1) as usize;
                                drow[x] = to_u8(src[sy * cw + sx]);
                            }
                        }
                    }
                }
            }
        }
    }

    Ok((img_w, img_h, comp_planes, siz.comps))
}

/// Decodes a JP2 container or raw J2K codestream into 8-bit interleaved colour samples
/// plus optional alpha channel and color-space metadata.
pub fn decode(data: &[u8]) -> Result<JpxImage, String> {
    let (cs, meta) = if data.starts_with(&JP2_SIG) {
        parse_jp2(data)?
    } else if data.len() >= 2 && data[0] == 0xFF && data[1] == 0x4F {
        (data, Jp2Meta::default())
    } else {
        // Fallback: scan for SOC marker `0xFF 0x4F` in case of leading wrapper bytes.
        let pos = data.windows(2).position(|w| w == [0xFF, 0x4F]).ok_or_else(|| "not a JP2 or J2K stream".to_string())?;
        (&data[pos..], Jp2Meta::default())
    };

    let (w, h, mut planes, _comps) = decode_codestream(cs)?;
    let npix = w * h;

    // Apply JP2 palette (`pclr` + `cmap`) if present.
    if let Some(pal) = &meta.palette {
        if !meta.cmap.is_empty() {
            let mut mapped: Vec<Vec<u8>> = Vec::with_capacity(meta.cmap.len());
            for &(cmp, mtyp, pcol) in &meta.cmap {
                let src = planes.get(cmp as usize).ok_or_else(|| "cmap component out of range".to_string())?;
                if mtyp == 0 {
                    mapped.push(src.clone());
                } else {
                    let col = (pcol as usize).min(pal.npc.saturating_sub(1));
                    let (signed, bits) = pal.depths[col];
                    let max_v = ((1i64 << bits) - 1).max(1);
                    let mut out = vec![0u8; npix];
                    for i in 0..npix {
                        let idx = (src[i] as usize).min(pal.ne.saturating_sub(1));
                        let mut v = pal.entries[idx * pal.npc + col] as i64;
                        if signed {
                            v += 1i64 << (bits - 1);
                        }
                        let v = v.clamp(0, max_v);
                        out[i] = if bits == 8 { v as u8 } else { ((v * 255 + max_v / 2) / max_v) as u8 };
                    }
                    mapped.push(out);
                }
            }
            planes = mapped;
        }
    }

    // Apply `cdef` channel reordering & opacity extraction.
    let mut alpha: Option<Vec<u8>> = None;
    let mut alpha_premultiplied = false;
    if !meta.cdef.is_empty() {
        let mut color_slots: Vec<(u16, usize)> = Vec::new();
        for &(cn, typ, asoc) in &meta.cdef {
            let idx = cn as usize;
            if idx >= planes.len() {
                continue;
            }
            match typ {
                0 => color_slots.push((asoc, idx)),
                1 | 2 => {
                    if alpha.is_none() {
                        alpha = Some(planes[idx].clone());
                        alpha_premultiplied = typ == 2;
                    }
                }
                _ => {}
            }
        }
        if !color_slots.is_empty() {
            color_slots.sort_by_key(|&(asoc, idx)| (if asoc == 0 { u16::MAX } else { asoc }, idx));
            planes = color_slots.into_iter().map(|(_, idx)| planes[idx].clone()).collect();
        }
    }

    // Determine colour space and apply sYCC -> sRGB if indicated by JP2 `colr`.
    let mut color_space = match meta.enum_cs {
        Some(16) => JpxColorSpace::Rgb,
        Some(17) => JpxColorSpace::Gray,
        Some(18) => {
            // sYCC -> sRGB
            if planes.len() >= 3 {
                let mut r = vec![0u8; npix];
                let mut g = vec![0u8; npix];
                let mut b = vec![0u8; npix];
                for i in 0..npix {
                    let y = planes[0][i] as f32;
                    let cb = planes[1][i] as f32 - 128.0;
                    let cr = planes[2][i] as f32 - 128.0;
                    r[i] = (y + 1.402 * cr).round().clamp(0.0, 255.0) as u8;
                    g[i] = (y - 0.344136 * cb - 0.714136 * cr).round().clamp(0.0, 255.0) as u8;
                    b[i] = (y + 1.772 * cb).round().clamp(0.0, 255.0) as u8;
                }
                planes[0] = r;
                planes[1] = g;
                planes[2] = b;
            }
            JpxColorSpace::Rgb
        }
        Some(12) => JpxColorSpace::Cmyk,
        _ => match planes.len() {
            1 => JpxColorSpace::Gray,
            3 => JpxColorSpace::Rgb,
            4 => JpxColorSpace::Cmyk,
            _ => JpxColorSpace::Unknown,
        },
    };

    // Handle 2-component grayscale + alpha when no `cdef` was given.
    if planes.len() == 2 && alpha.is_none() && matches!(meta.enum_cs, None | Some(17)) {
        alpha = Some(planes.pop().unwrap());
        color_space = JpxColorSpace::Gray;
    }

    let ncomp = planes.len().max(1);
    let mut interleaved = vec![0u8; npix * ncomp];
    for c in 0..planes.len() {
        let p = &planes[c];
        for i in 0..npix {
            interleaved[i * ncomp + c] = p[i];
        }
    }

    Ok(JpxImage {
        width: w,
        height: h,
        ncomp,
        color_space,
        data: interleaved,
        alpha,
        alpha_premultiplied,
        icc_profile: meta.icc_profile,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Minimal MQ arithmetic encoder (ISO/IEC 15444-1 Annex C.2) for round-trip unit tests.
    struct MqEncoder {
        buf: Vec<u8>,
        a: u32,
        c: u32,
        ct: u32,
        b: Option<u8>,
    }

    impl MqEncoder {
        fn new() -> Self {
            MqEncoder { buf: Vec::new(), a: 0x8000, c: 0, ct: 12, b: None }
        }
        fn byteout(&mut self) {
            if self.b == Some(0xFF) {
                self.buf.push(0xFF);
                self.b = Some((self.c >> 20) as u8);
                self.c &= 0xFFFFF;
                self.ct = 7;
            } else if (self.c & 0x0800_0000) != 0 {
                if let Some(prev) = self.b {
                    let carried = prev.wrapping_add(1);
                    if carried == 0xFF {
                        self.c &= 0x07FF_FFFF;
                        self.buf.push(0xFF);
                        self.b = Some((self.c >> 20) as u8);
                        self.c &= 0xFFFFF;
                        self.ct = 7;
                        return;
                    }
                    self.buf.push(carried);
                }
                self.c &= 0x07FF_FFFF;
                self.b = Some((self.c >> 19) as u8);
                self.c &= 0x7FFFF;
                self.ct = 8;
            } else {
                if let Some(prev) = self.b {
                    self.buf.push(prev);
                }
                self.b = Some((self.c >> 19) as u8);
                self.c &= 0x7FFFF;
                self.ct = 8;
            }
        }
        fn renorme(&mut self) {
            loop {
                self.a <<= 1;
                self.c <<= 1;
                self.ct -= 1;
                if self.ct == 0 {
                    self.byteout();
                }
                if (self.a & 0x8000) != 0 {
                    break;
                }
            }
        }
        fn encode(&mut self, cx: &mut MqCtx, d: u8) {
            let st = QE_TABLE[cx.state as usize];
            let qe = st.qe as u32;
            self.a -= qe;
            if d == cx.mps {
                if (self.a & 0x8000) == 0 {
                    if self.a < qe {
                        self.a = qe;
                    } else {
                        self.c += qe;
                    }
                    cx.state = st.nmps;
                    self.renorme();
                } else {
                    self.c += qe;
                }
            } else {
                if self.a < qe {
                    self.c += qe;
                } else {
                    self.a = qe;
                }
                if st.switch {
                    cx.mps ^= 1;
                }
                cx.state = st.nlps;
                self.renorme();
            }
        }
        fn flush(mut self) -> Vec<u8> {
            let tempc = self.c + self.a;
            self.c |= 0xFFFF;
            if self.c >= tempc {
                self.c -= 0x8000;
            }
            self.c <<= self.ct;
            self.byteout();
            self.c <<= self.ct;
            self.byteout();
            if let Some(last) = self.b {
                if last != 0xFF {
                    self.buf.push(last);
                }
            }
            self.buf
        }
    }

    #[test]
    fn mq_coder_roundtrip() {
        let mut enc = MqEncoder::new();
        let mut e_ctxs = init_contexts();
        let mut pattern = Vec::new();
        let mut state = 0x1234_5678u32;
        for i in 0..2000 {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            let ctx = (i % 19) as usize;
            let bit = ((state >> 24) & 1) as u8;
            pattern.push((ctx, bit));
            enc.encode(&mut e_ctxs[ctx], bit);
        }
        let bytes = enc.flush();

        let mut dec = MqDecoder::new(&bytes);
        let mut d_ctxs = init_contexts();
        for (idx, &(ctx, expected)) in pattern.iter().enumerate() {
            let got = dec.decode(&mut d_ctxs[ctx]);
            assert_eq!(got, expected, "MQ mismatch at symbol {idx}");
        }
    }

    #[test]
    fn dwt_53_exact_roundtrip() {
        for n in [1usize, 2, 3, 4, 5, 7, 8, 13, 16] {
            for i0 in [0i64, 1] {
                let orig: Vec<i32> = (0..n).map(|k| ((k as i32 * 37) % 251) - 125).collect();
                // Forward 5/3 lifting
                let mut y = orig.clone();
                if n > 1 {
                    let cas = (i0 & 1) as usize;
                    let even_start = cas;
                    let odd_start = 1 - cas;
                    let mut i = odd_start;
                    while i < n {
                        let l = y[sym_ext(i as isize - 1, n)];
                        let r = y[sym_ext(i as isize + 1, n)];
                        y[i] -= (l + r) >> 1;
                        i += 2;
                    }
                    let mut i = even_start;
                    while i < n {
                        let l = y[sym_ext(i as isize - 1, n)];
                        let r = y[sym_ext(i as isize + 1, n)];
                        y[i] += (l + r + 2) >> 2;
                        i += 2;
                    }
                } else if (i0 & 1) == 1 {
                    y[0] <<= 1;
                }
                let mut low = Vec::new();
                let mut high = Vec::new();
                for (idx, &v) in y.iter().enumerate() {
                    if ((i0 as usize + idx) & 1) == 0 {
                        low.push(v);
                    } else {
                        high.push(v);
                    }
                }
                let mut rec = vec![0i32; n];
                idwt_1d_53(&low, &high, i0, &mut rec);
                assert_eq!(rec, orig, "5/3 roundtrip failed for n={n}, i0={i0}");
            }
        }
    }

    #[test]
    fn dwt_97_near_exact_roundtrip() {
        for n in [1usize, 2, 3, 4, 5, 8, 15] {
            for i0 in [0i64, 1] {
                let orig: Vec<f64> = (0..n).map(|k| ((k as i32 * 29) % 200) as f64 - 100.0).collect();
                let mut y = orig.clone();
                if n > 1 {
                    let cas = (i0 & 1) as usize;
                    let even_start = cas;
                    let odd_start = 1 - cas;
                    let mut i = odd_start;
                    while i < n {
                        y[i] += ALPHA_97 * (y[sym_ext(i as isize - 1, n)] + y[sym_ext(i as isize + 1, n)]);
                        i += 2;
                    }
                    let mut i = even_start;
                    while i < n {
                        y[i] += BETA_97 * (y[sym_ext(i as isize - 1, n)] + y[sym_ext(i as isize + 1, n)]);
                        i += 2;
                    }
                    let mut i = odd_start;
                    while i < n {
                        y[i] += GAMMA_97 * (y[sym_ext(i as isize - 1, n)] + y[sym_ext(i as isize + 1, n)]);
                        i += 2;
                    }
                    let mut i = even_start;
                    while i < n {
                        y[i] += DELTA_97 * (y[sym_ext(i as isize - 1, n)] + y[sym_ext(i as isize + 1, n)]);
                        i += 2;
                    }
                    let mut i = even_start;
                    while i < n {
                        y[i] *= INV_K_97;
                        i += 2;
                    }
                    let mut i = odd_start;
                    while i < n {
                        y[i] *= K_97;
                        i += 2;
                    }
                } else if (i0 & 1) == 1 {
                    y[0] *= 2.0;
                }
                let mut low = Vec::new();
                let mut high = Vec::new();
                for (idx, &v) in y.iter().enumerate() {
                    if ((i0 as usize + idx) & 1) == 0 {
                        low.push(v);
                    } else {
                        high.push(v);
                    }
                }
                let mut rec = vec![0.0f64; n];
                idwt_1d_97(&low, &high, i0, &mut rec);
                for (a, b) in rec.iter().zip(&orig) {
                    assert!((a - b).abs() < 1e-9, "9/7 roundtrip failed for n={n}, i0={i0}: {a} vs {b}");
                }
            }
        }
    }

    /// Encodes a single `w x h` LL code-block (no DWT, 1 layer) into a valid raw J2K codestream
    /// using our MQ encoder, for end-to-end J2K and JP2 decoding tests.
    fn encode_single_ll_j2k(w: usize, h: usize, comps: &[Vec<i32>], reversible: bool, mct: bool) -> Vec<u8> {
        let ncomp = comps.len();
        let mut cs = Vec::new();
        // SOC
        cs.extend_from_slice(&[0xFF, 0x4F]);
        // SIZ
        let lsiz = (38 + 3 * ncomp) as u16;
        cs.extend_from_slice(&[0xFF, 0x51]);
        cs.extend_from_slice(&lsiz.to_be_bytes());
        cs.extend_from_slice(&0u16.to_be_bytes()); // Rsiz
        cs.extend_from_slice(&(w as u32).to_be_bytes());
        cs.extend_from_slice(&(h as u32).to_be_bytes());
        cs.extend_from_slice(&0u32.to_be_bytes());
        cs.extend_from_slice(&0u32.to_be_bytes());
        cs.extend_from_slice(&(w as u32).to_be_bytes());
        cs.extend_from_slice(&(h as u32).to_be_bytes());
        cs.extend_from_slice(&0u32.to_be_bytes());
        cs.extend_from_slice(&0u32.to_be_bytes());
        cs.extend_from_slice(&(ncomp as u16).to_be_bytes());
        for _ in 0..ncomp {
            cs.extend_from_slice(&[7, 1, 1]); // 8-bit unsigned, 1x1
        }
        // COD: NL=0, cblk 64x64, style=0, transform
        cs.extend_from_slice(&[0xFF, 0x52, 0x00, 0x0C, 0x00, 0x00, 0x00, 0x01, u8::from(mct), 0x00, 0x04, 0x04, 0x00, u8::from(reversible)]);
        // QCD: guard_bits=1
        let mb: u32;
        if reversible {
            // style=0, exp=8 (for 8-bit LL, Mb = 1 + 8 - 1 = 8, or exp=9 for RCT where Cb/Cr reach +-255 -> Mb=9)
            let exp: u8 = if mct { 9 } else { 8 };
            mb = 1 + exp as u32 - 1;
            cs.extend_from_slice(&[0xFF, 0x5C, 0x00, 0x04, (1 << 5) | 0, exp << 3]);
        } else {
            // style=2 (scalar expounded), exp=8, mant=0 => delta = 2^(8-8)*1 = 1.0, Mb=8
            let exp: u16 = 8;
            mb = 1 + exp as u32 - 1;
            let spqcd = exp << 11;
            cs.extend_from_slice(&[0xFF, 0x5C, 0x00, 0x05, (1 << 5) | 2, (spqcd >> 8) as u8, (spqcd & 0xFF) as u8]);
        }

        // Encode each component's single LL code-block using full Tier-1 MQ encoding.
        let mut tile_data = Vec::new();
        for comp in comps {
            let stride = w + 2;
            let mut flags = vec![0u8; stride * (h + 2)];
            let max_mag = comp.iter().map(|v| v.unsigned_abs()).max().unwrap_or(0);
            if max_mag == 0 {
                // Empty packet (bit 0)
                tile_data.push(0x00);
                continue;
            }
            let top_bp = 31 - max_mag.leading_zeros();
            let zbp = (mb - 1).saturating_sub(top_bp);
            let mut enc = MqEncoder::new();
            let mut ctxs = init_contexts();
            let mut num_passes = 0u32;

            for bp_idx in (0..=top_bp).rev() {
                let bit_val = 1u32 << bp_idx;
                if bp_idx < top_bp {
                    // Pass 1: SigProp
                    num_passes += 1;
                    let mut y0 = 0;
                    while y0 < h {
                        let y1 = (y0 + 4).min(h);
                        for x in 0..w {
                            for y in y0..y1 {
                                let fi = (y + 1) * stride + (x + 1);
                                if (flags[fi] & FLAG_SIG) != 0 {
                                    continue;
                                }
                                let (hn, vn, dn) = neighbor_sig(&flags, stride, x, y, false);
                                if hn + vn + dn == 0 {
                                    continue;
                                }
                                flags[fi] |= FLAG_VISITED;
                                let zc = zc_context(BandType::Ll, hn, vn, dn);
                                let v = comp[y * w + x];
                                let sig = u8::from((v.unsigned_abs() & bit_val) != 0);
                                enc.encode(&mut ctxs[zc], sig);
                                if sig != 0 {
                                    let (sc, xor) = sc_context(&flags, stride, x, y, false);
                                    let sign = u8::from(v < 0);
                                    enc.encode(&mut ctxs[sc], sign ^ xor);
                                    flags[fi] |= FLAG_SIG | if sign != 0 { FLAG_SIGN } else { 0 };
                                }
                            }
                        }
                        y0 += 4;
                    }
                    // Pass 2: MagRef
                    num_passes += 1;
                    let mut y0 = 0;
                    while y0 < h {
                        let y1 = (y0 + 4).min(h);
                        for x in 0..w {
                            for y in y0..y1 {
                                let fi = (y + 1) * stride + (x + 1);
                                let f = flags[fi];
                                if (f & FLAG_SIG) == 0 || (f & FLAG_VISITED) != 0 {
                                    continue;
                                }
                                let ctx = if (f & FLAG_REFINED) != 0 {
                                    16
                                } else {
                                    let (hn, vn, dn) = neighbor_sig(&flags, stride, x, y, false);
                                    if hn + vn + dn > 0 { 15 } else { 14 }
                                };
                                let bit = u8::from((comp[y * w + x].unsigned_abs() & bit_val) != 0);
                                enc.encode(&mut ctxs[ctx], bit);
                                flags[fi] |= FLAG_REFINED;
                            }
                        }
                        y0 += 4;
                    }
                }
                // Pass 3: Cleanup
                num_passes += 1;
                let mut y0 = 0;
                while y0 < h {
                    let y1 = (y0 + 4).min(h);
                    let full_stripe = y0 + 4 <= h;
                    for x in 0..w {
                        let mut start_k = 0;
                        let can_rl = full_stripe && (0..4).all(|k| {
                            let y = y0 + k;
                            let fi = (y + 1) * stride + (x + 1);
                            if (flags[fi] & (FLAG_SIG | FLAG_VISITED)) != 0 {
                                return false;
                            }
                            let (hn, vn, dn) = neighbor_sig(&flags, stride, x, y, false);
                            hn + vn + dn == 0
                        });
                        if can_rl {
                            let first_sig = (0..4).position(|k| (comp[(y0 + k) * w + x].unsigned_abs() & bit_val) != 0);
                            match first_sig {
                                None => {
                                    enc.encode(&mut ctxs[17], 0);
                                    continue;
                                }
                                Some(run) => {
                                    enc.encode(&mut ctxs[17], 1);
                                    enc.encode(&mut ctxs[18], ((run >> 1) & 1) as u8);
                                    enc.encode(&mut ctxs[18], (run & 1) as u8);
                                    let y = y0 + run;
                                    let fi = (y + 1) * stride + (x + 1);
                                    let (sc, xor) = sc_context(&flags, stride, x, y, false);
                                    let sign = u8::from(comp[y * w + x] < 0);
                                    enc.encode(&mut ctxs[sc], sign ^ xor);
                                    flags[fi] |= FLAG_SIG | if sign != 0 { FLAG_SIGN } else { 0 };
                                    start_k = run + 1;
                                }
                            }
                        }
                        for y in (y0 + start_k)..y1 {
                            let fi = (y + 1) * stride + (x + 1);
                            if (flags[fi] & (FLAG_SIG | FLAG_VISITED)) == 0 {
                                let (hn, vn, dn) = neighbor_sig(&flags, stride, x, y, false);
                                let zc = zc_context(BandType::Ll, hn, vn, dn);
                                let v = comp[y * w + x];
                                let sig = u8::from((v.unsigned_abs() & bit_val) != 0);
                                enc.encode(&mut ctxs[zc], sig);
                                if sig != 0 {
                                    let (sc, xor) = sc_context(&flags, stride, x, y, false);
                                    let sign = u8::from(v < 0);
                                    enc.encode(&mut ctxs[sc], sign ^ xor);
                                    flags[fi] |= FLAG_SIG | if sign != 0 { FLAG_SIGN } else { 0 };
                                }
                            }
                            flags[fi] &= !FLAG_VISITED;
                        }
                    }
                    y0 += 4;
                }
            }
            let cb_bytes = enc.flush();

            // Write packet header with 0xFF bit-stuffing.
            let mut ph_bits: Vec<u8> = Vec::new();
            ph_bits.push(1); // non-empty
            ph_bits.push(1); // inclusion tree leaf value = 0
            for _ in 0..zbp {
                ph_bits.push(0);
            }
            ph_bits.push(1); // ZBP tree leaf value = zbp
            // num_passes encoding
            match num_passes {
                1 => ph_bits.push(0),
                2 => ph_bits.extend_from_slice(&[1, 0]),
                3..=5 => {
                    ph_bits.extend_from_slice(&[1, 1]);
                    let v = num_passes - 3;
                    ph_bits.push(((v >> 1) & 1) as u8);
                    ph_bits.push((v & 1) as u8);
                }
                6..=36 => {
                    ph_bits.extend_from_slice(&[1, 1, 1, 1]);
                    let v = num_passes - 6;
                    for b in (0..5).rev() {
                        ph_bits.push(((v >> b) & 1) as u8);
                    }
                }
                _ => unreachable!(),
            }
            // lblock increment
            let slen = cb_bytes.len() as u32;
            let needed_bits = (32 - slen.leading_zeros()).max(1);
            let base_bits = 3 + floor_log2(num_passes);
            let inc = needed_bits.saturating_sub(base_bits);
            for _ in 0..inc {
                ph_bits.push(1);
            }
            ph_bits.push(0);
            let total_len_bits = base_bits + inc;
            for b in (0..total_len_bits).rev() {
                ph_bits.push(((slen >> b) & 1) as u8);
            }
            // Pack packet header bits with 0xFF stuffing
            let mut cur = 0u8;
            let mut nbits = 0u8;
            let mut stuffed = false;
            for bit in ph_bits {
                if nbits == 0 && stuffed {
                    // stuffed leading 0 bit
                    cur = 0;
                    nbits = 1;
                    stuffed = false;
                }
                cur = (cur << 1) | bit;
                nbits += 1;
                if nbits == 8 {
                    tile_data.push(cur);
                    stuffed = cur == 0xFF;
                    cur = 0;
                    nbits = 0;
                }
            }
            if nbits > 0 {
                cur <<= 8 - nbits;
                tile_data.push(cur);
                if cur == 0xFF {
                    tile_data.push(0x00);
                }
            } else if stuffed {
                tile_data.push(0x00);
            }
            tile_data.extend_from_slice(&cb_bytes);
        }

        // SOT + SOD + tile_data + EOC
        let psot = (12 + 2 + tile_data.len()) as u32;
        cs.extend_from_slice(&[0xFF, 0x90, 0x00, 0x0A, 0x00, 0x00]);
        cs.extend_from_slice(&psot.to_be_bytes());
        cs.extend_from_slice(&[0x00, 0x01, 0xFF, 0x93]);
        cs.extend_from_slice(&tile_data);
        cs.extend_from_slice(&[0xFF, 0xD9]);
        cs
    }

    fn wrap_jp2(codestream: &[u8], w: u32, h: u32, ncomp: u16, enum_cs: u32) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&JP2_SIG);
        // ftyp
        out.extend_from_slice(&20u32.to_be_bytes());
        out.extend_from_slice(b"ftypjp2 \x00\x00\x00\x00jp2 ");
        // jp2h = ihdr (22) + colr (15)
        let mut jp2h = Vec::new();
        jp2h.extend_from_slice(&22u32.to_be_bytes());
        jp2h.extend_from_slice(b"ihdr");
        jp2h.extend_from_slice(&h.to_be_bytes());
        jp2h.extend_from_slice(&w.to_be_bytes());
        jp2h.extend_from_slice(&ncomp.to_be_bytes());
        jp2h.extend_from_slice(&[7, 7, 0, 0]);
        jp2h.extend_from_slice(&15u32.to_be_bytes());
        jp2h.extend_from_slice(b"colr");
        jp2h.extend_from_slice(&[1, 0, 0]);
        jp2h.extend_from_slice(&enum_cs.to_be_bytes());
        out.extend_from_slice(&((8 + jp2h.len()) as u32).to_be_bytes());
        out.extend_from_slice(b"jp2h");
        out.extend_from_slice(&jp2h);
        // jp2c
        out.extend_from_slice(&((8 + codestream.len()) as u32).to_be_bytes());
        out.extend_from_slice(b"jp2c");
        out.extend_from_slice(codestream);
        out
    }

    #[test]
    fn j2k_lossless_rct_and_jp2_container_decode() {
        let (w, h) = (8usize, 8usize);
        let mut r = Vec::new();
        let mut g = Vec::new();
        let mut b = Vec::new();
        let mut y0 = Vec::new();
        let mut y1 = Vec::new();
        let mut y2 = Vec::new();
        for yy in 0..h {
            for xx in 0..w {
                let rv = ((xx * 32 + yy * 7) % 256) as i32;
                let gv = ((yy * 32 + 20) % 256) as i32;
                let bv = (255 - (xx * 28) % 256) as i32;
                r.push(rv as u8);
                g.push(gv as u8);
                b.push(bv as u8);
                // Centered + Forward RCT
                let (rc, gc, bc) = (rv - 128, gv - 128, bv - 128);
                y0.push((rc + 2 * gc + bc) >> 2);
                y1.push(bc - gc);
                y2.push(rc - gc);
            }
        }
        let j2k = encode_single_ll_j2k(w, h, &[y0, y1, y2], true, true);
        let img = decode(&j2k).expect("raw J2K 5/3 RCT decode");
        assert_eq!((img.width, img.height, img.ncomp, img.color_space), (w, h, 3, JpxColorSpace::Rgb));
        for i in 0..w * h {
            assert_eq!(&img.data[i * 3..i * 3 + 3], &[r[i], g[i], b[i]], "pixel {i}");
        }

        // Wrapped in JP2 container with sRGB colr box.
        let jp2 = wrap_jp2(&j2k, w as u32, h as u32, 3, 16);
        let img2 = decode(&jp2).expect("JP2 container decode");
        assert_eq!(img2.data, img.data);
        assert_eq!(img2.color_space, JpxColorSpace::Rgb);
    }

    #[test]
    fn j2k_irreversible_ict_decode() {
        let (w, h) = (8usize, 8usize);
        let mut expected = Vec::new();
        let mut y0 = Vec::new();
        let mut y1 = Vec::new();
        let mut y2 = Vec::new();
        for yy in 0..h {
            for xx in 0..w {
                let rv = (30 + xx * 25) as f64;
                let gv = (40 + yy * 24) as f64;
                let bv = (220 - xx * 20) as f64;
                expected.push([rv as u8, gv as u8, bv as u8]);
                let (rc, gc, bc) = (rv - 128.0, gv - 128.0, bv - 128.0);
                // Forward ICT
                let yy_v = 0.299 * rc + 0.587 * gc + 0.114 * bc;
                let cb_v = -0.16875 * rc - 0.33126 * gc + 0.5 * bc;
                let cr_v = 0.5 * rc - 0.41869 * gc - 0.08131 * bc;
                y0.push(yy_v.trunc() as i32);
                y1.push(cb_v.trunc() as i32);
                y2.push(cr_v.trunc() as i32);
            }
        }
        let j2k = encode_single_ll_j2k(w, h, &[y0, y1, y2], false, true);
        let img = decode(&j2k).expect("raw J2K 9/7 ICT decode");
        assert_eq!((img.width, img.height, img.ncomp), (w, h, 3));
        for i in 0..w * h {
            for c in 0..3 {
                let diff = img.data[i * 3 + c].abs_diff(expected[i][c]);
                assert!(diff <= 2, "ICT pixel {i} ch {c}: got {} expected {}", img.data[i * 3 + c], expected[i][c]);
            }
        }
    }

    #[test]
    fn jp2_cdef_alpha_and_grayscale_decode() {
        // 4x4 grayscale + opacity wrapped in JP2 with `cdef` defining channel 0 = gray, channel 1 = alpha.
        let (w, h) = (4usize, 4usize);
        let gray: Vec<i32> = (0..16).map(|i| (i * 16) as i32 - 128).collect();
        let alpha: Vec<i32> = (0..16).map(|i| if i % 2 == 0 { 127 } else { -128 }).collect();
        let j2k = encode_single_ll_j2k(w, h, &[gray, alpha], true, false);

        let mut jp2 = Vec::new();
        jp2.extend_from_slice(&JP2_SIG);
        jp2.extend_from_slice(&20u32.to_be_bytes());
        jp2.extend_from_slice(b"ftypjp2 \x00\x00\x00\x00jp2 ");
        let mut jp2h = Vec::new();
        // ihdr
        jp2h.extend_from_slice(&22u32.to_be_bytes());
        jp2h.extend_from_slice(b"ihdr");
        jp2h.extend_from_slice(&(h as u32).to_be_bytes());
        jp2h.extend_from_slice(&(w as u32).to_be_bytes());
        jp2h.extend_from_slice(&2u16.to_be_bytes());
        jp2h.extend_from_slice(&[7, 7, 0, 0]);
        // colr (enumerated Greyscale = 17)
        jp2h.extend_from_slice(&15u32.to_be_bytes());
        jp2h.extend_from_slice(b"colr");
        jp2h.extend_from_slice(&[1, 0, 0]);
        jp2h.extend_from_slice(&17u32.to_be_bytes());
        // cdef: 2 channels (cn=0 typ=0 asoc=1, cn=1 typ=1 asoc=0)
        jp2h.extend_from_slice(&22u32.to_be_bytes());
        jp2h.extend_from_slice(b"cdef");
        jp2h.extend_from_slice(&2u16.to_be_bytes());
        jp2h.extend_from_slice(&[0, 0, 0, 0, 0, 1]);
        jp2h.extend_from_slice(&[0, 1, 0, 1, 0, 0]);
        jp2.extend_from_slice(&((8 + jp2h.len()) as u32).to_be_bytes());
        jp2.extend_from_slice(b"jp2h");
        jp2.extend_from_slice(&jp2h);
        jp2.extend_from_slice(&((8 + j2k.len()) as u32).to_be_bytes());
        jp2.extend_from_slice(b"jp2c");
        jp2.extend_from_slice(&j2k);

        let img = decode(&jp2).expect("JP2 gray+alpha");
        assert_eq!((img.width, img.height, img.ncomp, img.color_space), (4, 4, 1, JpxColorSpace::Gray));
        let a = img.alpha.expect("alpha channel");
        for i in 0..16 {
            assert_eq!(img.data[i], (i * 16) as u8);
            assert_eq!(a[i], if i % 2 == 0 { 255 } else { 0 });
        }
    }

    #[test]
    fn dwt_2d_53_and_97_multilevel_roundtrip() {
        let (w, h) = (11usize, 9usize);
        let orig_53: Vec<i32> = (0..w * h).map(|i| ((i as i32 * 53) % 256) - 128).collect();
        // Forward 1-level 2D 5/3 (vertical then horizontal inverse of HOR_SR then VER_SR)
        let ll_w = (w + 1) / 2;
        let hl_w = w - ll_w;
        let ll_h = (h + 1) / 2;
        let lh_h = h - ll_h;
        // Forward vertical first (since inverse does horizontal then vertical)
        let mut v_low = vec![0i32; w * ll_h];
        let mut v_high = vec![0i32; w * lh_h];
        for x in 0..w {
            let mut col: Vec<i32> = (0..h).map(|y| orig_53[y * w + x]).collect();
            for i in (1..h).step_by(2) {
                col[i] -= (col[sym_ext(i as isize - 1, h)] + col[sym_ext(i as isize + 1, h)]) >> 1;
            }
            for i in (0..h).step_by(2) {
                col[i] += (col[sym_ext(i as isize - 1, h)] + col[sym_ext(i as isize + 1, h)] + 2) >> 2;
            }
            for y in 0..ll_h {
                v_low[y * w + x] = col[2 * y];
            }
            for y in 0..lh_h {
                v_high[y * w + x] = col[2 * y + 1];
            }
        }
        let fwd_h = |rows: &[i32], rh: usize| -> (Vec<i32>, Vec<i32>) {
            let mut l = vec![0i32; ll_w * rh];
            let mut hi = vec![0i32; hl_w * rh];
            for y in 0..rh {
                let mut row = rows[y * w..(y + 1) * w].to_vec();
                for i in (1..w).step_by(2) {
                    row[i] -= (row[sym_ext(i as isize - 1, w)] + row[sym_ext(i as isize + 1, w)]) >> 1;
                }
                for i in (0..w).step_by(2) {
                    row[i] += (row[sym_ext(i as isize - 1, w)] + row[sym_ext(i as isize + 1, w)] + 2) >> 2;
                }
                for x in 0..ll_w {
                    l[y * ll_w + x] = row[2 * x];
                }
                for x in 0..hl_w {
                    hi[y * hl_w + x] = row[2 * x + 1];
                }
            }
            (l, hi)
        };
        let (ll, hl) = fwd_h(&v_low, ll_h);
        let (lh, hh) = fwd_h(&v_high, lh_h);
        let rec = idwt_2d_53(&ll, &hl, &lh, &hh, ll_w, hl_w, ll_h, lh_h, 0, 0);
        assert_eq!(rec, orig_53);

        // Constant DC preservation through 2D 9/7 IDWT
        let dc_ll = vec![42.5f64; ll_w * ll_h];
        let z_hl = vec![0.0f64; hl_w * ll_h];
        let z_lh = vec![0.0f64; ll_w * lh_h];
        let z_hh = vec![0.0f64; hl_w * lh_h];
        let rec_97 = idwt_2d_97(&dc_ll, &z_hl, &z_lh, &z_hh, ll_w, hl_w, ll_h, lh_h, 0, 0);
        assert!(rec_97.iter().all(|&v| (v - 42.5).abs() < 1e-9));
    }
}
