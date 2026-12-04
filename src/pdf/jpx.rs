//! JPEG 2000 (JPXDecode) decoder written from scratch (ISO/IEC 15444-1 Part 1).
//!
//! Supports both JP2 file-format containers (`jp2h`/`ihdr`/`bpcc`/`colr`/`pclr`/`cmap`/`cdef`/
//! `jp2c`) and raw J2K codestreams (`0xFF4F` SOC), all 5 progression orders (`LRCP`, `RLCP`,
//! `RPCL`, `PCRL`, `CPRL`) plus `POC`, `PPM`/`PPT` packed packet headers, `RGN` MaxShift ROI,
//! Tier-1 EBCOT (MQ arithmetic coder, raw bypass, reset, termall, vertically causal, segmark),
//! scalar derived/expounded dequantization, reversible 5/3 and irreversible 9/7 DWT, RCT and ICT
//! multi-component transforms, component subsampling, and grayscale/RGB/sYCC/CMYK/alpha images.

use std::collections::HashMap;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JpxColorSpace {
    Gray,
    Rgb,
    Cmyk,
    Unknown,
}

/// Aggregate byte budget for JPX plane and output allocations.
pub const MAX_DECODED_BYTES: usize = 128 << 20;

#[derive(Clone, Copy, Debug)]
pub struct DecodeOptions {
    /// Apply JP2 container colour conversions (such as sYCC -> sRGB) when PDF omits `/ColorSpace`.
    pub use_container_cs: bool,
    /// Preserve raw integer indices and skip JP2 `pclr`/`cmap` expansion for PDF `/Indexed` images.
    pub indexed: bool,
    /// PDF `/SMaskInData` value (`0`: ignore opacity, `1`: straight opacity, `2`: preblended opacity).
    pub smask_in_data: u8,
    /// Expected number of colour components from an explicit PDF `/ColorSpace` (if any).
    pub expected_color_comps: Option<usize>,
}

impl Default for DecodeOptions {
    fn default() -> Self {
        DecodeOptions { use_container_cs: true, indexed: false, smask_in_data: 0, expected_color_comps: None }
    }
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
    /// True if premultiplication was already undone inside `jpx::decode` (e.g. before sYCC -> sRGB).
    pub unpremultiplied: bool,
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
    entries: Vec<i64>,
}

fn parse_jp2<'a>(data: &'a [u8]) -> Result<(&'a [u8], Jp2Meta), String> {
    let mut meta = Jp2Meta::default();
    let mut codestream: Option<&'a [u8]> = None;
    let mut p = 0usize;
    while p + 8 <= data.len() {
        let mut lbox = u32_be(data, p) as u64;
        let tbox = &data[p + 4..p + 8];
        let mut hdr = 8usize;
        let rem = (data.len() - p) as u64;
        if lbox == 1 {
            if p + 16 > data.len() {
                break;
            }
            lbox = u64_be(data, p + 8);
            hdr = 16;
        } else if lbox == 0 {
            lbox = rem;
        }
        if lbox < hdr as u64 {
            break;
        }
        let end = p + lbox.min(rem) as usize;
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
        let rem = (data.len() - p) as u64;
        if lbox == 1 {
            if p + 16 > data.len() {
                break;
            }
            lbox = u64_be(data, p + 8);
            hdr = 16;
        } else if lbox == 0 {
            lbox = rem;
        }
        if lbox < hdr as u64 {
            break;
        }
        let end = p + lbox.min(rem) as usize;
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
                // ITU-T T.800 §I.5.3.4: NE in 1..=1024, NPC in 1..=255, B^i bit depth in 1..=38.
                if (1..=1024).contains(&ne) && npc >= 1 && body.len() >= 3 + npc {
                    let mut depths = Vec::with_capacity(npc);
                    let mut valid = true;
                    for i in 0..npc {
                        let b = body[3 + i];
                        let bits = (b & 0x7F) + 1;
                        if bits > 38 {
                            valid = false;
                            break;
                        }
                        depths.push(((b & 0x80) != 0, bits));
                    }
                    if valid {
                        let mut off = 3 + npc;
                        let mut entries = Vec::with_capacity(ne * npc);
                        'outer: for _ in 0..ne {
                            for &(signed, bits) in &depths {
                                let nbytes = ((bits as usize) + 7) / 8;
                                if off + nbytes > body.len() {
                                    break 'outer;
                                }
                                let mut v = 0u64;
                                for k in 0..nbytes {
                                    v = (v << 8) | body[off + k] as u64;
                                }
                                off += nbytes;
                                let mask = (1u64 << bits) - 1;
                                let v = v & mask;
                                let val = if signed && (v & (1u64 << (bits - 1))) != 0 {
                                    (v | (!0u64 << bits)) as i64
                                } else {
                                    v as i64
                                };
                                entries.push(val);
                            }
                        }
                        if entries.len() == ne * npc {
                            meta.palette = Some(Jp2Palette { ne, npc, depths, entries });
                        }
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
    default_coding: Arc<CompCoding>,
    comp_coding: HashMap<usize, Arc<CompCoding>>,
    default_quant: Arc<CompQuant>,
    comp_quant: HashMap<usize, Arc<CompQuant>>,
    roi_shift: HashMap<usize, u8>,
    pocs: Vec<PocEntry>,
}

impl CodingParams {
    fn new() -> Self {
        CodingParams {
            use_sop: false,
            use_eph: false,
            prog_order: 0,
            num_layers: 1,
            mct: 0,
            default_coding: Arc::new(CompCoding::default()),
            comp_coding: HashMap::new(),
            default_quant: Arc::new(CompQuant::default()),
            comp_quant: HashMap::new(),
            roi_shift: HashMap::new(),
            pocs: Vec::new(),
        }
    }

    #[inline]
    fn coding(&self, c: usize) -> &CompCoding {
        self.comp_coding.get(&c).unwrap_or(&self.default_coding)
    }

    #[inline]
    fn quant(&self, c: usize) -> &CompQuant {
        self.comp_quant.get(&c).unwrap_or(&self.default_quant)
    }

    #[inline]
    fn roi(&self, c: usize) -> u8 {
        self.roi_shift.get(&c).copied().unwrap_or(0)
    }

    fn approx_bytes(&self) -> usize {
        std::mem::size_of::<CodingParams>()
            + self.comp_coding.len() * 64
            + self.comp_quant.len() * 64
            + self.roi_shift.len() * 16
            + self.pocs.len() * std::mem::size_of::<PocEntry>()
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

/// Max subbands for max decomposition levels (NL <= 32 => 1 + 3*32 = 97).
const MAX_QUANT_ENTRIES: usize = 97;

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
            let count = seg.len() - 1;
            if count > MAX_QUANT_ENTRIES {
                return Err("excessive QCD/QCC entries".into());
            }
            entries.reserve(count);
            for &b in &seg[1..] {
                entries.push(QuantEntry { exp: b >> 3, mant: 0 });
            }
        }
        1 => {
            if seg.len() < 3 || seg.len() > 3 {
                return Err("invalid scalar-derived QCD/QCC length".into());
            }
            let v = u16_be(seg, 1);
            entries.push(QuantEntry { exp: (v >> 11) as u8, mant: v & 0x07FF });
        }
        2 => {
            let count = (seg.len() - 1) / 2;
            if count > MAX_QUANT_ENTRIES {
                return Err("excessive QCD/QCC entries".into());
            }
            entries.reserve(count);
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

fn charge_meta(retained: &mut usize, bytes: usize, msg: &str) -> Result<(), String> {
    *retained = retained.checked_add(bytes).ok_or_else(|| msg.to_string())?;
    if *retained > MAX_DECODED_BYTES {
        return Err(msg.to_string());
    }
    Ok(())
}

fn apply_header_marker(
    mk: u16,
    seg: &[u8],
    ncomp: usize,
    cp: &mut CodingParams,
    ppt_chunks: Option<&mut Vec<(u8, Vec<u8>)>>,
    ppm_chunks: Option<&mut Vec<(u8, Vec<u8>)>>,
    retained_meta_bytes: &mut usize,
) -> Result<(), String> {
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
            let cc = Arc::new(parse_spcod(&seg[5..], (scod & 0x01) != 0)?);
            cp.default_coding = cc;
            cp.comp_coding.clear();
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
            let cc = Arc::new(parse_spcod(&seg[off + 1..], (scoc & 0x01) != 0)?);
            if c < ncomp {
                cp.comp_coding.insert(c, cc);
            }
        }
        0xFF5C => {
            // QCD
            let q = Arc::new(parse_qcd(seg)?);
            cp.default_quant = q;
            cp.comp_quant.clear();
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
            let q = Arc::new(parse_qcd(&seg[off..])?);
            if c < ncomp {
                cp.comp_quant.insert(c, q);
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
            if srgn == 0 && c < ncomp {
                cp.roi_shift.insert(c, shift);
            }
        }
        0xFF5F => {
            // POC
            let c_bytes = if ncomp < 257 { 1 } else { 2 };
            let step = 1 + c_bytes + 2 + 1 + c_bytes + 1;
            let n_entries = seg.len() / step;
            let poc_bytes = n_entries.checked_mul(std::mem::size_of::<PocEntry>()).ok_or_else(|| "J2K POC metadata overflow".to_string())?;
            charge_meta(retained_meta_bytes, poc_bytes, "J2K POC metadata exceeds decode memory budget")?;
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
                    let bytes = std::mem::size_of::<(u8, Vec<u8>)>()
                        .checked_add(seg.len() - 1)
                        .ok_or_else(|| "J2K PPM metadata overflow".to_string())?;
                    charge_meta(retained_meta_bytes, bytes, "J2K PPM metadata exceeds decode memory budget")?;
                    chunks.push((seg[0], seg[1..].to_vec()));
                }
            }
        }
        0xFF61 => {
            // PPT
            if let Some(chunks) = ppt_chunks {
                if !seg.is_empty() {
                    let bytes = std::mem::size_of::<(u8, Vec<u8>)>()
                        .checked_add(seg.len() - 1)
                        .ok_or_else(|| "J2K PPT metadata overflow".to_string())?;
                    charge_meta(retained_meta_bytes, bytes, "J2K PPT metadata exceeds decode memory budget")?;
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
fn decode_codeblock(cb: &CodeBlock, band: BandType, mb: u32, cblk_style: u8) -> (Vec<u64>, Vec<u8>, u8, u32) {
    let w = cb.w;
    let h = cb.h;
    let stride = w + 2;
    let mut mags = vec![0u64; w * h];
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
                let bit_val = 1u64.checked_shl(bp as u32).unwrap_or(0);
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
                let bit_val = 1u64.checked_shl(bp as u32).unwrap_or(0);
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

const MAX_TILE_CBLKS: usize = 1 << 18;
const MAX_TILE_PRECINCTS: usize = 1 << 18;
const MAX_TILE_STRUCT_BYTES: usize = 32 << 20;
const MAX_CBLK_PASSES: u32 = 256;

fn charge_budget(budget: &mut usize, bytes: usize, msg: &str) -> Result<(), String> {
    *budget = budget.checked_sub(bytes).ok_or_else(|| msg.to_string())?;
    Ok(())
}

fn tag_tree_bytes(w: usize, h: usize) -> Option<usize> {
    let (mut cw, mut ch) = (w.max(1), h.max(1));
    let mut total = 0usize;
    loop {
        let nodes = cw.checked_mul(ch)?.checked_mul(std::mem::size_of::<TagNode>())?;
        total = total.checked_add(std::mem::size_of::<(usize, usize, Vec<TagNode>)>())?.checked_add(nodes)?;
        if cw == 1 && ch == 1 {
            break;
        }
        cw = (cw + 1) / 2;
        ch = (ch + 1) / 2;
    }
    Some(total)
}

fn build_tile_comp(
    tx0: i64,
    ty0: i64,
    tx1: i64,
    ty1: i64,
    cs: &CompSiz,
    cc: &CompCoding,
    cblk_budget: &mut usize,
    prec_budget: &mut usize,
    struct_budget: &mut usize,
) -> Result<TileComp, String> {
    let tcx0 = ceil_div(tx0, cs.dx as i64);
    let tcy0 = ceil_div(ty0, cs.dy as i64);
    let tcx1 = ceil_div(tx1, cs.dx as i64);
    let tcy1 = ceil_div(ty1, cs.dy as i64);
    let nl = cc.decomp_levels as usize;
    let res_bytes = (nl + 1).checked_mul(std::mem::size_of::<Resolution>()).ok_or_else(|| "J2K resolution budget overflow".to_string())?;
    charge_budget(struct_budget, res_bytes, "J2K tile structural metadata exceeds budget")?;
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
        let nprec = num_px.checked_mul(num_py).ok_or_else(|| "J2K precinct count overflow".to_string())?;

        let band_specs: &[(BandType, i64, i64)] = if r == 0 {
            &[(BandType::Ll, 0, 0)]
        } else {
            &[(BandType::Hl, 1, 0), (BandType::Lh, 0, 1), (BandType::Hh, 1, 1)]
        };

        let sb_bytes = band_specs.len().checked_mul(std::mem::size_of::<Subband>()).ok_or_else(|| "J2K subband budget overflow".to_string())?;
        charge_budget(struct_budget, sb_bytes, "J2K tile structural metadata exceeds budget")?;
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
            let ncblks = cb_nx.checked_mul(cb_ny).ok_or_else(|| "J2K code-block count overflow".to_string())?;
            *cblk_budget = cblk_budget.checked_sub(ncblks).ok_or_else(|| "J2K tile code-block budget exceeded".to_string())?;
            *prec_budget = prec_budget.checked_sub(nprec).ok_or_else(|| "J2K tile precinct budget exceeded".to_string())?;
            let cblk_bytes = ncblks.checked_mul(std::mem::size_of::<CodeBlock>()).ok_or_else(|| "J2K code-block budget overflow".to_string())?;
            let prec_bytes = nprec.checked_mul(std::mem::size_of::<PrecinctBand>()).ok_or_else(|| "J2K precinct budget overflow".to_string())?;
            charge_budget(struct_budget, cblk_bytes, "J2K tile structural metadata exceeds budget")?;
            charge_budget(struct_budget, prec_bytes, "J2K tile structural metadata exceeds budget")?;

            let mut cblks = Vec::with_capacity(ncblks);
            for cy in cby0..cby1 {
                let sy0 = (cy * cb_h_nom).max(tby0);
                let sy1 = ((cy + 1) * cb_h_nom).min(tby1);
                for cx in cbx0..cbx1 {
                    let sx0 = (cx * cb_w_nom).max(tbx0);
                    let sx1 = ((cx + 1) * cb_w_nom).min(tbx1);
                    cblks.push(CodeBlock::new((sx0 - tbx0) as usize, (sy0 - tby0) as usize, (sx1 - sx0) as usize, (sy1 - sy0) as usize));
                }
            }

            let mut precincts = Vec::with_capacity(nprec);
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
                        let tt_bytes = tag_tree_bytes(pw, ph).and_then(|b| b.checked_mul(2)).ok_or_else(|| "J2K tag tree budget overflow".to_string())?;
                        charge_budget(struct_budget, tt_bytes, "J2K tile structural metadata exceeds budget")?;
                        precincts.push(PrecinctBand {
                            cb_x0: pcbx0,
                            cb_y0: pcby0,
                            cb_w: pw,
                            cb_h: ph,
                            inc_tree: TagTree::new(pw, ph),
                            zbp_tree: TagTree::new(pw, ph),
                        });
                    } else {
                        let tt_bytes = tag_tree_bytes(1, 1).and_then(|b| b.checked_mul(2)).ok_or_else(|| "J2K tag tree budget overflow".to_string())?;
                        charge_budget(struct_budget, tt_bytes, "J2K tile structural metadata exceeds budget")?;
                        precincts.push(PrecinctBand { cb_x0: 0, cb_y0: 0, cb_w: 0, cb_h: 0, inc_tree: TagTree::new(1, 1), zbp_tree: TagTree::new(1, 1) });
                    }
                }
            }

            subbands.push(Subband { band_type: btype, idx: sub_idx, w: bw, h: bh, cb_nx, cblks, precincts });
        }

        resolutions.push(Resolution { trx0, try0, ppx, ppy, num_px, num_py, subbands });
    }

    Ok(TileComp { tcx0, tcy0, tcx1, tcy1, resolutions })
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
    seg_budget: &mut usize,
) -> Result<bool, String> {
    if !separate_hdr {
        // Optional SOP marker (`0xFF91 0x0004 Nsop`).
        if cp.use_sop && *body_pos + 6 <= body_data.len() && body_data[*body_pos] == 0xFF && body_data[*body_pos + 1] == 0x91 {
            *body_pos += 6;
        }
        *hdr_pos = *body_pos;
    }
    if *hdr_pos >= hdr_data.len() {
        return Ok(false);
    }

    let cblk_style = cp.coding(c).cblk_style;
    let res = &mut tcomps[c].resolutions[r];
    if p_idx >= res.num_px * res.num_py {
        return Ok(true);
    }

    let mut pr = PktBitReader::new(hdr_data, *hdr_pos);
    let Some(non_empty) = pr.read_bit() else {
        return Ok(false);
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
        return Ok(true);
    }

    // Collect (subband_idx, cblk_idx, first_pass, seg_specs: Vec<(passes, raw, byte_len)>)
    let mut contributions: Vec<(usize, usize, u32, Vec<(u32, bool, usize)>)> = Vec::new();
    let mut pkt_tmp_budget = MAX_TILE_STRUCT_BYTES;

    for (sb_i, sb) in res.subbands.iter_mut().enumerate() {
        let pb = &mut sb.precincts[p_idx];
        for py in 0..pb.cb_h {
            for px in 0..pb.cb_w {
                let cb_idx = (pb.cb_y0 + py) * sb.cb_nx + (pb.cb_x0 + px);
                let cb = &mut sb.cblks[cb_idx];
                let included_now = if !cb.included {
                    let Some((val, known)) = pb.inc_tree.decode(px, py, layer + 1, &mut pr) else {
                        return Ok(false);
                    };
                    if known && val <= layer {
                        cb.included = true;
                        let Some((zbp, _)) = pb.zbp_tree.decode(px, py, u32::MAX, &mut pr) else {
                            return Ok(false);
                        };
                        cb.zbp = zbp;
                        true
                    } else {
                        false
                    }
                } else {
                    match pr.read_bit() {
                        Some(b) => b != 0,
                        None => return Ok(false),
                    }
                };

                if !included_now {
                    continue;
                }
                let Some(new_passes) = read_num_passes(&mut pr) else {
                    return Ok(false);
                };
                while let Some(b) = pr.read_bit() {
                    if b == 1 {
                        cb.lblock = cb.lblock.checked_add(1).ok_or_else(|| "J2K Lblock overflow".to_string())?;
                        if cb.lblock > 32 {
                            return Err("J2K Lblock exceeds limit".into());
                        }
                    } else {
                        break;
                    }
                }

                let first_pass = cb.total_passes;
                if first_pass.checked_add(new_passes).map_or(true, |tot| tot > MAX_CBLK_PASSES) {
                    return Err("J2K code-block pass count exceeds limit".into());
                }
                let seg_plan = plan_segments(first_pass, new_passes, cblk_style);
                let tmp_bytes = std::mem::size_of::<(usize, usize, u32, Vec<(u32, bool, usize)>)>()
                    .checked_add(seg_plan.len().saturating_mul(std::mem::size_of::<(u32, bool, usize)>()))
                    .ok_or_else(|| "J2K packet metadata overflow".to_string())?;
                charge_budget(&mut pkt_tmp_budget, tmp_bytes, "J2K packet header exceeds metadata budget")?;
                let mut seg_lens = Vec::with_capacity(seg_plan.len());
                for (sp, is_raw) in seg_plan {
                    let nbits = cb.lblock + floor_log2(sp);
                    let Some(slen) = pr.read_bits(nbits) else {
                        return Ok(false);
                    };
                    seg_lens.push((sp, is_raw, slen as usize));
                }
                cb.total_passes += new_passes;
                contributions.push((sb_i, cb_idx, first_pass, seg_lens));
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

    // Read packet body bytes into code-block segments, charging descriptors and payloads against `seg_budget`.
    let termall = (cblk_style & 0x04) != 0;
    let bypass = (cblk_style & 0x01) != 0;
    for (sb_i, cb_idx, first_pass, seg_lens) in contributions {
        let cb = &mut res.subbands[sb_i].cblks[cb_idx];
        let mut pass_cursor = first_pass;
        for (sp, is_raw, slen) in seg_lens {
            let end = body_pos.saturating_add(slen).min(body_data.len());
            let slice = &body_data[*body_pos..end];
            *body_pos = end;
            // Append to existing segment if continuous (no TERMALL and same coding mode without new boundary).
            let starts_new = pass_cursor == 10 || (pass_cursor > 10 && ((pass_cursor - 10) % 3 == 0 || (pass_cursor - 10) % 3 == 2));
            let can_append = !termall && !cb.segs.is_empty() && (!bypass || (cb.segs.last().unwrap().raw == is_raw && !starts_new));
            if can_append {
                charge_budget(seg_budget, slice.len(), "J2K code-block segments exceed decode memory budget")?;
                let last = cb.segs.last_mut().unwrap();
                last.passes += sp;
                last.data.extend_from_slice(slice);
            } else {
                let bytes = std::mem::size_of::<CodeBlockSeg>()
                    .checked_add(slice.len())
                    .ok_or_else(|| "J2K code-block segment budget overflow".to_string())?;
                charge_budget(seg_budget, bytes, "J2K code-block segments exceed decode memory budget")?;
                cb.segs.push(CodeBlockSeg { passes: sp, raw: is_raw, data: slice.to_vec() });
            }
            pass_cursor += sp;
        }
    }

    Ok(true)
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
) -> Result<(), String> {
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
    let mut seg_budget = MAX_DECODED_BYTES;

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

        let mut emit = |c: usize, r: usize, p_idx: usize, l: usize, tcomps: &mut [TileComp]| -> Result<bool, String> {
            if c >= ncomp || r >= tcomps[c].resolutions.len() {
                return Ok(true);
            }
            if p_idx >= seen[c][r].len() {
                return Ok(true);
            }
            if seen[c][r][p_idx] > l as u32 {
                return Ok(true);
            }
            seen[c][r][p_idx] = (l + 1) as u32;
            decode_packet(tcomps, cp, c, r, p_idx, l as u32, hdr_data, &mut hdr_pos, body_data, &mut body_pos, separate_hdr, &mut seg_budget)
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
                                if !emit(c, r, p_idx, l, tcomps)? {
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
                                if !emit(c, r, p_idx, l, tcomps)? {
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
                            let nl = cp.coding(c).decomp_levels as u32;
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
                                let nl = cp.coding(c).decomp_levels as u32;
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
                                            if !emit(c, r, p_idx, l, tcomps)? {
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
                    let nl = cp.coding(c).decomp_levels as u32;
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
                                let nl = cp.coding(c).decomp_levels as u32;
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
                                                if !emit(c, r, p_idx, l, tcomps)? {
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
                    let nl = cp.coding(c).decomp_levels as u32;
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
                                            if !emit(c, r, p_idx, l, tcomps)? {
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
    Ok(())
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
    let roi_thresh = if roi_shift > 0 && roi_shift < 63 { 1u64 << roi_shift } else { 0 };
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
                let m_i32 = m.min(i32::MAX as u64) as i32;
                out[dst_row + x] = if neg { -m_i32 } else { m_i32 };
            }
        }
    }
    out
}

fn decode_subband_97(sb: &Subband, mb: u32, delta: f64, cblk_style: u8, roi_shift: u8) -> Vec<f64> {
    let mut out = vec![0.0f64; sb.w * sb.h];
    let roi_thresh = if roi_shift > 0 && roi_shift < 63 { 1u64 << roi_shift } else { 0 };
    for cb in &sb.cblks {
        if cb.total_passes == 0 || cb.w == 0 || cb.h == 0 {
            continue;
        }
        let (mags, flags, last_pass, end_bp) = decode_codeblock(cb, sb.band_type, mb, cblk_style);
        let stride = cb.w + 2;
        let half_base = 0.5 * (1u64 << end_bp.min(62)) as f64;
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
    /// `None` shares `main_cp` without cloning; populated only when a tile-part overrides markers.
    cp: Option<CodingParams>,
    ppt_chunks: Vec<(u8, Vec<u8>)>,
    ppm_hdrs: Vec<u8>,
    data: Vec<u8>,
}

enum RawPlane {
    U8(Vec<u8>),
    /// Full-range rounded integer samples prior to DC-shift/clamping (for `pclr`/`cmap` components).
    I32(Vec<i32>),
}

fn scale_sample_u8(clamped: u64, precision: u8) -> u8 {
    let max_val = (1u64 << precision) - 1;
    if precision == 8 {
        clamped as u8
    } else if precision > 8 {
        (clamped >> (precision - 8)) as u8
    } else {
        ((clamped * 255 + (max_val / 2)) / max_val) as u8
    }
}

fn raw_i32_to_u8(v: i32, precision: u8) -> u8 {
    let max_val = (1i64 << precision) - 1;
    let dc_shift = 1i64 << (precision - 1);
    let clamped = (v as i64 + dc_shift).clamp(0, max_val) as u64;
    scale_sample_u8(clamped, precision)
}

fn decode_codestream(cs: &[u8], raw_i32_comps: &[bool], index_comps: &[bool]) -> Result<(usize, usize, Vec<RawPlane>, Vec<CompSiz>), String> {
    if cs.len() < 4 || cs[0] != 0xFF || cs[1] != 0x4F {
        return Err("missing J2K SOC marker (0xFF4F)".into());
    }
    let mut p = 2usize;
    let mut siz: Option<Siz> = None;
    let mut main_cp: Option<CodingParams> = None;
    let mut ppm_chunks: Vec<(u8, Vec<u8>)> = Vec::new();
    let mut tiles: Vec<Option<TileAccum>> = Vec::new();
    let mut retained_meta_bytes = 0usize;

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
            // Validate aggregate image plane budget immediately in SIZ before allocating tiles or parsing SOTs.
            let img_w = (xsiz - xosiz) as usize;
            let img_h = (ysiz - yosiz) as usize;
            if img_w == 0 || img_h == 0 || img_w > (1 << 16) || img_h > (1 << 16) {
                return Err(format!("invalid J2K dimensions {img_w}x{img_h}"));
            }
            let npix = img_w.checked_mul(img_h).ok_or_else(|| "J2K image dimensions overflow".to_string())?;
            let mut total_plane_bytes = 0usize;
            for c in 0..csiz {
                let bpp = if raw_i32_comps.get(c).copied().unwrap_or(false) { 4usize } else { 1usize };
                let bytes = npix.checked_mul(bpp).ok_or_else(|| "J2K plane size overflow".to_string())?;
                total_plane_bytes = total_plane_bytes.checked_add(bytes).ok_or_else(|| "J2K decode budget overflow".to_string())?;
                if total_plane_bytes > MAX_DECODED_BYTES {
                    return Err("J2K image exceeds decode memory budget".into());
                }
            }
            let num_tx = ceil_div(xsiz as i64 - xtosiz as i64, xtsiz as i64).max(1) as u32;
            let num_ty = ceil_div(ysiz as i64 - ytosiz as i64, ytsiz as i64).max(1) as u32;
            let ntiles = (num_tx as usize).saturating_mul(num_ty as usize);
            if ntiles > 65536 {
                return Err("too many J2K tiles".into());
            }
            let tiles_bytes = ntiles.checked_mul(std::mem::size_of::<Option<TileAccum>>()).ok_or_else(|| "J2K tile table overflow".to_string())?;
            charge_meta(&mut retained_meta_bytes, tiles_bytes, "J2K tile table exceeds decode memory budget")?;
            tiles = (0..ntiles).map(|_| None).collect();
            main_cp = Some(CodingParams::new());
            siz = Some(Siz { xsiz, ysiz, xosiz, yosiz, xtsiz, ytsiz, xtosiz, ytosiz, comps, num_tx });
        } else if let (Some(sz), Some(cp)) = (&siz, &mut main_cp) {
            apply_header_marker(mk, seg, sz.comps.len(), cp, None, Some(&mut ppm_chunks), &mut retained_meta_bytes)?;
        }
    }

    let siz = siz.ok_or_else(|| "missing J2K SIZ marker".to_string())?;
    let main_cp = main_cp.ok_or_else(|| "missing J2K coding params".to_string())?;
    let ncomp = siz.comps.len();

    // Reassemble PPM packed packet headers in tile-part SOT codestream order (ITU-T T.800 §A.7.4),
    // charging all temporary and retained storage against `retained_meta_bytes` before allocating.
    let mut ppm_entries: Vec<Vec<u8>> = Vec::new();
    if !ppm_chunks.is_empty() {
        ppm_chunks.sort_by_key(|(z, _)| *z);
        let ppm_chunks_bytes: usize = ppm_chunks
            .iter()
            .map(|(_, c)| std::mem::size_of::<(u8, Vec<u8>)>().saturating_add(c.len()))
            .sum();
        let total_ppm_bytes: usize = ppm_chunks.iter().map(|(_, c)| c.len()).sum();
        charge_meta(&mut retained_meta_bytes, total_ppm_bytes, "J2K PPM reassembly exceeds decode memory budget")?;
        let mut all_ppm = Vec::with_capacity(total_ppm_bytes);
        for (_, chunk) in ppm_chunks {
            all_ppm.extend_from_slice(&chunk);
        }
        retained_meta_bytes = retained_meta_bytes.saturating_sub(ppm_chunks_bytes);
        let mut o = 0usize;
        while o + 4 <= all_ppm.len() {
            let nppm = u32_be(&all_ppm, o) as usize;
            o += 4;
            let end = o.saturating_add(nppm).min(all_ppm.len());
            let entry_bytes = std::mem::size_of::<Vec<u8>>()
                .checked_add(end - o)
                .ok_or_else(|| "J2K PPM entry overflow".to_string())?;
            charge_meta(&mut retained_meta_bytes, entry_bytes, "J2K PPM entries exceed decode memory budget")?;
            ppm_entries.push(all_ppm[o..end].to_vec());
            o = end;
        }
        drop(all_ppm);
        retained_meta_bytes = retained_meta_bytes.saturating_sub(total_ppm_bytes);
    }
    let mut ppm_idx = 0usize;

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
        if lsot != 10 || sot_start + 2 + lsot > cs.len() {
            return Err("invalid J2K SOT marker length".into());
        }
        let isot = u16_be(cs, p + 4) as usize;
        let psot = u32_be(cs, p + 6) as usize;
        let hdr_start = sot_start + 2 + lsot;

        let tp_end = if psot == 0 {
            // Extends until EOC (0xFFD9) or end of stream.
            let mut e = cs.len();
            if e >= 2 && cs[e - 2] == 0xFF && cs[e - 1] == 0xD9 {
                e -= 2;
            }
            if e < hdr_start {
                return Err("truncated J2K tile-part".into());
            }
            e
        } else {
            if psot < 2 + lsot {
                return Err("invalid J2K tile-part length Psot".into());
            }
            let e = sot_start.checked_add(psot).ok_or_else(|| "J2K Psot overflow".to_string())?.min(cs.len());
            if e < hdr_start {
                return Err("truncated J2K tile-part".into());
            }
            e
        };
        p = hdr_start;

        let sot_ppm = ppm_entries.get_mut(ppm_idx).map(std::mem::take);
        ppm_idx += 1;

        if isot >= tiles.len() {
            if let Some(hdr) = sot_ppm {
                retained_meta_bytes = retained_meta_bytes.saturating_sub(hdr.len());
            }
            p = tp_end;
            continue;
        }
        let accum = tiles[isot].get_or_insert_with(|| TileAccum { cp: None, ppt_chunks: Vec::new(), ppm_hdrs: Vec::new(), data: Vec::new() });
        if let Some(hdr) = sot_ppm {
            if accum.ppm_hdrs.is_empty() {
                accum.ppm_hdrs = hdr;
            } else {
                charge_meta(&mut retained_meta_bytes, hdr.len(), "J2K tile metadata exceeds decode memory budget")?;
                accum.ppm_hdrs.extend_from_slice(&hdr);
                retained_meta_bytes = retained_meta_bytes.saturating_sub(hdr.len());
            }
        }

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
                return Err("invalid J2K tile-part header marker length".into());
            }
            let seg = &cs[p + 2..p + tlen];
            p += tlen;
            if tmk == 0xFF61 {
                if !seg.is_empty() {
                    let bytes = std::mem::size_of::<(u8, Vec<u8>)>()
                        .checked_add(seg.len() - 1)
                        .ok_or_else(|| "J2K PPT metadata overflow".to_string())?;
                    charge_meta(&mut retained_meta_bytes, bytes, "J2K PPT metadata exceeds decode memory budget")?;
                    accum.ppt_chunks.push((seg[0], seg[1..].to_vec()));
                }
            } else if matches!(tmk, 0xFF52 | 0xFF53 | 0xFF5C | 0xFF5D | 0xFF5E | 0xFF5F) {
                if accum.cp.is_none() {
                    charge_meta(&mut retained_meta_bytes, main_cp.approx_bytes(), "J2K tile-header overrides exceed decode memory budget")?;
                }
                charge_meta(&mut retained_meta_bytes, seg.len(), "J2K tile-header overrides exceed decode memory budget")?;
                let tcp = accum.cp.get_or_insert_with(|| main_cp.clone());
                apply_header_marker(tmk, seg, ncomp, tcp, None, None, &mut retained_meta_bytes)?;
            }
        }

        if p <= tp_end {
            charge_meta(&mut retained_meta_bytes, tp_end - p, "J2K tile-part data exceeds decode memory budget")?;
            accum.data.extend_from_slice(&cs[p..tp_end]);
        }
        if tp_end <= sot_start {
            return Err("J2K SOT did not advance".into());
        }
        p = tp_end;
    }

    let img_w = (siz.xsiz - siz.xosiz) as usize;
    let img_h = (siz.ysiz - siz.yosiz) as usize;
    let npix = img_w * img_h;

    // Allocate per-component output planes (keep full-range i32 for palette-mapped components).
    let mut comp_planes: Vec<RawPlane> = (0..ncomp)
        .map(|c| {
            if raw_i32_comps.get(c).copied().unwrap_or(false) {
                RawPlane::I32(vec![0i32; npix])
            } else {
                RawPlane::U8(vec![0u8; npix])
            }
        })
        .collect();

    for (t_idx, slot) in tiles.into_iter().enumerate() {
        let Some(mut accum) = slot else { continue };
        let cp = accum.cp.as_ref().unwrap_or(&main_cp);
        let tx = (t_idx as u32) % siz.num_tx;
        let ty = (t_idx as u32) / siz.num_tx;
        let tx0 = (siz.xtosiz as i64 + tx as i64 * siz.xtsiz as i64).max(siz.xosiz as i64);
        let ty0 = (siz.ytosiz as i64 + ty as i64 * siz.ytsiz as i64).max(siz.yosiz as i64);
        let tx1 = (siz.xtosiz as i64 + (tx as i64 + 1) * siz.xtsiz as i64).min(siz.xsiz as i64);
        let ty1 = (siz.ytosiz as i64 + (ty as i64 + 1) * siz.ytsiz as i64).min(siz.ysiz as i64);
        if tx0 >= tx1 || ty0 >= ty1 {
            continue;
        }

        // Check tile working-buffer budget BEFORE constructing code-blocks, precincts, and tag trees.
        let mut tile_work_bytes = 0usize;
        for c in 0..ncomp {
            let cw = (ceil_div(tx1, siz.comps[c].dx as i64) - ceil_div(tx0, siz.comps[c].dx as i64)).max(0) as usize;
            let ch = (ceil_div(ty1, siz.comps[c].dy as i64) - ceil_div(ty0, siz.comps[c].dy as i64)).max(0) as usize;
            let elem = if cp.coding(c).transform == 1 { 4usize } else { 8usize };
            let bytes = cw.checked_mul(ch).and_then(|n| n.checked_mul(elem)).ok_or_else(|| "J2K tile size overflow".to_string())?;
            tile_work_bytes = tile_work_bytes.checked_add(bytes).ok_or_else(|| "J2K tile budget overflow".to_string())?;
            if tile_work_bytes > MAX_DECODED_BYTES {
                return Err("J2K tile exceeds decode memory budget".into());
            }
        }
        let mut cblk_budget = MAX_TILE_CBLKS;
        let mut prec_budget = MAX_TILE_PRECINCTS;
        let mut struct_budget = MAX_TILE_STRUCT_BYTES;
        let tc_bytes = ncomp.checked_mul(std::mem::size_of::<TileComp>()).ok_or_else(|| "J2K tile-comp budget overflow".to_string())?;
        charge_budget(&mut struct_budget, tc_bytes, "J2K tile structural metadata exceeds budget")?;
        let mut tcomps: Vec<TileComp> = Vec::with_capacity(ncomp);
        for c in 0..ncomp {
            tcomps.push(build_tile_comp(tx0, ty0, tx1, ty1, &siz.comps[c], cp.coding(c), &mut cblk_budget, &mut prec_budget, &mut struct_budget)?);
        }

        // Assemble PPT or PPM packed headers for this tile if present.
        let packed_hdr: Option<Vec<u8>> = if !accum.ppt_chunks.is_empty() {
            accum.ppt_chunks.sort_by_key(|(z, _)| *z);
            let mut v = Vec::new();
            for (_, chunk) in accum.ppt_chunks {
                v.extend_from_slice(&chunk);
            }
            Some(v)
        } else if !accum.ppm_hdrs.is_empty() {
            Some(std::mem::take(&mut accum.ppm_hdrs))
        } else {
            None
        };

        decode_tile_packets(&mut tcomps, &siz, cp, tx0, ty0, tx1, ty1, packed_hdr.as_deref(), &accum.data)?;

        let mut planes: Vec<TilePlane> = (0..ncomp)
            .map(|c| reconstruct_component(&tcomps[c], &siz.comps[c], cp.coding(c), cp.quant(c), cp.roi(c)))
            .collect();

        // Inverse MCT (RCT for 5/3, ICT for 9/7) on first 3 components if same dimensions.
        if cp.mct == 1 && ncomp >= 3 {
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
            let dc_shift = (1i64 << (cs_c.precision - 1)) as f64;
            let preserve_idx = index_comps.get(c).copied().unwrap_or(false);
            let to_u8 = |v: f64| -> u8 {
                if preserve_idx {
                    let s = if cs_c.signed { v } else { v + dc_shift };
                    s.round().clamp(0.0, max_val.min(255) as f64) as u8
                } else {
                    let clamped = (v + dc_shift).round().clamp(0.0, max_val as f64) as u64;
                    scale_sample_u8(clamped, cs_c.precision)
                }
            };

            let dx = cs_c.dx as i64;
            let dy = cs_c.dy as i64;
            let x_off = (tx0 - siz.xosiz as i64) as usize;
            let y_off = (ty0 - siz.yosiz as i64) as usize;
            let tw = (tx1 - tx0) as usize;
            let th = (ty1 - ty0) as usize;
            let direct_copy = dx == 1 && dy == 1 && cw == tw && ch == th;

            let sample_f64 = |sx: usize, sy: usize| -> f64 {
                match &planes[c] {
                    TilePlane::Rev(src) => src[sy * cw + sx] as f64,
                    TilePlane::Irr(src) => src[sy * cw + sx],
                }
            };

            match &mut comp_planes[c] {
                RawPlane::U8(dst) => {
                    for y in 0..th {
                        let sy = if direct_copy { y } else { (floor_div(ty0 + y as i64, dy) - tc.tcy0).clamp(0, ch as i64 - 1) as usize };
                        let drow = &mut dst[(y_off + y) * img_w + x_off..(y_off + y) * img_w + x_off + tw];
                        for x in 0..tw {
                            let sx = if direct_copy { x } else { (floor_div(tx0 + x as i64, dx) - tc.tcx0).clamp(0, cw as i64 - 1) as usize };
                            drow[x] = to_u8(sample_f64(sx, sy));
                        }
                    }
                }
                RawPlane::I32(dst) => {
                    for y in 0..th {
                        let sy = if direct_copy { y } else { (floor_div(ty0 + y as i64, dy) - tc.tcy0).clamp(0, ch as i64 - 1) as usize };
                        let drow = &mut dst[(y_off + y) * img_w + x_off..(y_off + y) * img_w + x_off + tw];
                        for x in 0..tw {
                            let sx = if direct_copy { x } else { (floor_div(tx0 + x as i64, dx) - tc.tcx0).clamp(0, cw as i64 - 1) as usize };
                            drow[x] = sample_f64(sx, sy).round().clamp(i32::MIN as f64, i32::MAX as f64) as i32;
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
pub fn decode(data: &[u8], opts: DecodeOptions) -> Result<JpxImage, String> {
    let (cs, meta) = if data.starts_with(&JP2_SIG) {
        parse_jp2(data)?
    } else if data.len() >= 2 && data[0] == 0xFF && data[1] == 0x4F {
        (data, Jp2Meta::default())
    } else {
        // Fallback: scan for SOC marker `0xFF 0x4F` in case of leading wrapper bytes.
        let pos = data.windows(2).position(|w| w == [0xFF, 0x4F]).ok_or_else(|| "not a JP2 or J2K stream".to_string())?;
        (&data[pos..], Jp2Meta::default())
    };

    // Preserve full-range integer samples for components referenced through JP2 `pclr`/`cmap`
    // (unless PDF `/Indexed` supplies the palette directly).
    let apply_jp2_palette = !opts.indexed && meta.palette.is_some() && !meta.cmap.is_empty();
    let mut raw_i32_comps = Vec::new();
    if apply_jp2_palette {
        for &(cmp, mtyp, _) in &meta.cmap {
            if mtyp != 0 {
                let ci = cmp as usize;
                if raw_i32_comps.len() <= ci {
                    raw_i32_comps.resize(ci + 1, false);
                }
                raw_i32_comps[ci] = true;
            }
        }
    }

    // In PDF `/Indexed` mode, preserve unscaled integer values ONLY for the index channel(s)
    // so any opacity channel (`cdef` typ=1/2 or second component) still normalizes by its bit depth.
    let mut index_comps = Vec::new();
    if opts.indexed {
        let mut saw_color = false;
        for &(cn, typ, _) in &meta.cdef {
            if typ == 0 {
                let ci = cn as usize;
                if index_comps.len() <= ci {
                    index_comps.resize(ci + 1, false);
                }
                index_comps[ci] = true;
                saw_color = true;
            }
        }
        if !saw_color {
            index_comps.push(true);
        }
    }

    let (w, h, raw_planes, comps) = decode_codestream(cs, &raw_i32_comps, &index_comps)?;
    let npix = w * h;

    // Apply JP2 palette (`pclr` + `cmap`) on full-range samples, preserving exact range for direct channels too.
    let mut planes: Vec<Vec<u8>> = if apply_jp2_palette {
        let pal = meta.palette.as_ref().unwrap();
        let mapped_bytes = npix.checked_mul(meta.cmap.len()).ok_or_else(|| "JP2 cmap size overflow".to_string())?;
        if mapped_bytes > MAX_DECODED_BYTES {
            return Err("JP2 palette expansion exceeds decode memory budget".into());
        }
        let mut mapped: Vec<Vec<u8>> = Vec::with_capacity(meta.cmap.len());
        for &(cmp, mtyp, pcol) in &meta.cmap {
            let ci = cmp as usize;
            let src = raw_planes.get(ci).ok_or_else(|| "cmap component out of range".to_string())?;
            if mtyp == 0 {
                let direct = match src {
                    RawPlane::U8(v) => v.clone(),
                    RawPlane::I32(v) => v.iter().map(|&s| raw_i32_to_u8(s, comps[ci].precision)).collect(),
                };
                mapped.push(direct);
            } else {
                let col = pcol as usize;
                if pal.ne == 0 || col >= pal.npc {
                    return Err("invalid JP2 palette column reference".into());
                }
                let (signed, bits) = pal.depths[col];
                let max_v = (1u64 << bits) - 1;
                let idx_dc = if comps[ci].signed { 0i64 } else { 1i64 << (comps[ci].precision - 1) };
                let max_idx = (pal.ne - 1) as i64;
                let mut out = vec![0u8; npix];
                for i in 0..npix {
                    let idx = match src {
                        RawPlane::I32(v) => (v[i] as i64 + idx_dc).clamp(0, max_idx) as usize,
                        RawPlane::U8(v) => (v[i] as usize).min(max_idx as usize),
                    };
                    let mut v = pal.entries[idx * pal.npc + col];
                    if signed {
                        v += 1i64 << (bits - 1);
                    }
                    let u = v.clamp(0, max_v as i64) as u64;
                    out[i] = if bits == 8 {
                        u as u8
                    } else if bits > 8 {
                        (u >> (bits - 8)) as u8
                    } else {
                        ((u * 255 + max_v / 2) / max_v) as u8
                    };
                }
                mapped.push(out);
            }
        }
        mapped
    } else {
        raw_planes
            .into_iter()
            .enumerate()
            .map(|(c, p)| match p {
                RawPlane::U8(v) => v,
                RawPlane::I32(v) => v.into_iter().map(|s| raw_i32_to_u8(s, comps[c].precision)).collect(),
            })
            .collect()
    };

    // Apply `cdef` channel reordering & opacity extraction (validating budget before cloning planes).
    let mut alpha: Option<Vec<u8>> = None;
    let mut alpha_premultiplied = false;
    if !meta.cdef.is_empty() {
        let mut color_slots: Vec<(u16, usize)> = Vec::new();
        let mut alpha_slot: Option<(usize, bool)> = None;
        for &(cn, typ, asoc) in &meta.cdef {
            let idx = cn as usize;
            if idx >= planes.len() {
                continue;
            }
            match typ {
                0 => color_slots.push((asoc, idx)),
                1 | 2 => {
                    if alpha_slot.is_none() {
                        alpha_slot = Some((idx, typ == 2));
                    }
                }
                _ => {}
            }
        }
        let out_planes = if color_slots.is_empty() { planes.len() } else { color_slots.len() };
        let needed = npix.checked_mul(out_planes + usize::from(alpha_slot.is_some())).ok_or_else(|| "JP2 cdef size overflow".to_string())?;
        if needed > MAX_DECODED_BYTES {
            return Err("JP2 cdef channel mapping exceeds decode memory budget".into());
        }
        if let Some((idx, pre)) = alpha_slot {
            alpha = Some(planes[idx].clone());
            alpha_premultiplied = pre;
        }
        if !color_slots.is_empty() {
            color_slots.sort_by_key(|&(asoc, idx)| (if asoc == 0 { u16::MAX } else { asoc }, idx));
            planes = color_slots.into_iter().map(|(_, idx)| planes[idx].clone()).collect();
        }
    }

    // Determine colour space and apply sYCC -> sRGB only when container colour space is in effect.
    // Per ITU-T T.800 §I.5.3.6 eq. I-5, undo preblending on the stored Y/Cb/Cr samples before
    // centering chroma around 128 and converting to RGB.
    let mut unpremultiplied = false;
    let mut color_space = match meta.enum_cs {
        Some(16) => JpxColorSpace::Rgb,
        Some(17) => JpxColorSpace::Gray,
        Some(18) => {
            if opts.use_container_cs && !opts.indexed && planes.len() >= 3 {
                let undo_pre = opts.smask_in_data != 0 && (opts.smask_in_data == 2 || alpha_premultiplied) && alpha.is_some();
                let a_ref = alpha.as_deref();
                let mut r = vec![0u8; npix];
                let mut g = vec![0u8; npix];
                let mut b = vec![0u8; npix];
                for i in 0..npix {
                    let mut y = planes[0][i] as f32;
                    let mut cb_u = planes[1][i] as f32;
                    let mut cr_u = planes[2][i] as f32;
                    if undo_pre {
                        let a = a_ref.unwrap()[i] as f32;
                        if a > 0.0 && a < 255.0 {
                            let inv = 255.0 / a;
                            y = (y * inv).clamp(0.0, 255.0);
                            cb_u = (cb_u * inv).clamp(0.0, 255.0);
                            cr_u = (cr_u * inv).clamp(0.0, 255.0);
                        }
                    }
                    let cb = cb_u - 128.0;
                    let cr = cr_u - 128.0;
                    r[i] = (y + 1.402 * cr).round().clamp(0.0, 255.0) as u8;
                    g[i] = (y - 0.344136 * cb - 0.714136 * cr).round().clamp(0.0, 255.0) as u8;
                    b[i] = (y + 1.772 * cb).round().clamp(0.0, 255.0) as u8;
                }
                planes[0] = r;
                planes[1] = g;
                planes[2] = b;
                if undo_pre {
                    unpremultiplied = true;
                }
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

    // Extract a trailing opacity plane when no `cdef` was given:
    // - explicit PDF `/ColorSpace` + `/SMaskInData != 0` with `expected + 1` components (e.g. raw RGBA under `/DeviceRGB`);
    // - 2-component grayscale/indexed + opacity.
    if alpha.is_none() {
        if opts.smask_in_data != 0 && opts.expected_color_comps.map_or(false, |exp| exp > 0 && planes.len() == exp + 1) {
            alpha = Some(planes.pop().unwrap());
            color_space = match planes.len() {
                1 => JpxColorSpace::Gray,
                3 => JpxColorSpace::Rgb,
                4 => JpxColorSpace::Cmyk,
                _ => JpxColorSpace::Unknown,
            };
        } else if planes.len() == 2 && ((!opts.indexed && matches!(meta.enum_cs, None | Some(17))) || (opts.indexed && opts.smask_in_data != 0)) {
            alpha = Some(planes.pop().unwrap());
            if !opts.indexed {
                color_space = JpxColorSpace::Gray;
            }
        }
    }

    let ncomp = planes.len().max(1);
    let out_bytes = npix.checked_mul(ncomp).ok_or_else(|| "J2K output size overflow".to_string())?;
    if out_bytes > MAX_DECODED_BYTES {
        return Err("J2K output exceeds decode memory budget".into());
    }
    let mut interleaved = vec![0u8; out_bytes];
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
        unpremultiplied,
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

    // Independently OpenJPEG-encoded fixtures exercising multi-level DWT, RPCL/RLCP progression,
    // 5/3 lossless, 9/7 lossy, JP2 `cdef` alpha, 2-bit `pclr`/`cmap` palette, and sYCC `colr`.
    const FIX_53_RPCL_J2K: &[u8] = &[
        0xFF, 0x4F, 0xFF, 0x51, 0x00, 0x2F, 0x00, 0x00, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00,
        0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x03, 0x07, 0x01, 0x01, 0x07, 0x01, 0x01, 0x07, 0x01, 0x01, 0xFF, 0x52, 0x00, 0x0C, 0x00, 0x02, 0x00, 0x01, 0x00,
        0x02, 0x04, 0x04, 0x00, 0x01, 0xFF, 0x5C, 0x00, 0x0A, 0x40, 0x40, 0x48, 0x48, 0x50, 0x48, 0x48, 0x50, 0xFF, 0x64, 0x00, 0x25, 0x00, 0x01, 0x43, 0x72, 0x65, 0x61, 0x74, 0x65, 0x64,
        0x20, 0x62, 0x79, 0x20, 0x4F, 0x70, 0x65, 0x6E, 0x4A, 0x50, 0x45, 0x47, 0x20, 0x76, 0x65, 0x72, 0x73, 0x69, 0x6F, 0x6E, 0x20, 0x32, 0x2E, 0x35, 0x2E, 0x34, 0xFF, 0x90, 0x00, 0x0A,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x94, 0x00, 0x01, 0xFF, 0x93, 0xC3, 0xE7, 0x02, 0x09, 0xC3, 0xE7, 0x04, 0x05, 0xBF, 0xC3, 0xE7, 0x02, 0x07, 0xC7, 0xDA, 0x05, 0x0F, 0xA8, 0x0A, 0x7E,
        0x60, 0x40, 0x02, 0xB7, 0x04, 0x7F, 0x05, 0x9B, 0xC3, 0xEA, 0x02, 0x87, 0xD4, 0x05, 0x0F, 0xB4, 0x08, 0x04, 0x5F, 0x04, 0x73, 0x05, 0xDF, 0xC0, 0xF9, 0x01, 0x43, 0xEA, 0x02, 0x8F,
        0xC0, 0x08, 0x00, 0x3F, 0x04, 0x1F, 0x04, 0x3F, 0xC3, 0xEA, 0x05, 0x8F, 0xB4, 0x16, 0x7E, 0x60, 0xC0, 0x0B, 0xB4, 0x77, 0xAF, 0xEF, 0x0E, 0x9B, 0xB3, 0x4F, 0x61, 0x0A, 0x62, 0x34,
        0x40, 0x4C, 0xF7, 0xCF, 0xC0, 0x16, 0x1F, 0x50, 0x2C, 0xFC, 0xC1, 0x80, 0x0A, 0xAB, 0x29, 0xE1, 0x82, 0x0D, 0x75, 0xCA, 0x17, 0x3F, 0x0C, 0x3B, 0xB0, 0x5B, 0x8E, 0xCB, 0xCF, 0xC0,
        0x1A, 0x3E, 0xD0, 0x58, 0xFC, 0x01, 0x80, 0x03, 0x7D, 0xCE, 0xE8, 0x08, 0xDF, 0x04, 0xEB, 0x17, 0x6F, 0x2B, 0x02, 0x48, 0x50, 0x15, 0x0A, 0x7F, 0xFF, 0xD9,
    ];

    const FIX_97_RLCP_JP2: &[u8] = &[
        0x00, 0x00, 0x00, 0x0C, 0x6A, 0x50, 0x20, 0x20, 0x0D, 0x0A, 0x87, 0x0A, 0x00, 0x00, 0x00, 0x14, 0x66, 0x74, 0x79, 0x70, 0x6A, 0x70, 0x32, 0x20, 0x00, 0x00, 0x00, 0x00, 0x6A, 0x70,
        0x32, 0x20, 0x00, 0x00, 0x00, 0x2D, 0x6A, 0x70, 0x32, 0x68, 0x00, 0x00, 0x00, 0x16, 0x69, 0x68, 0x64, 0x72, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x04, 0x00, 0x03, 0x07, 0x07,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x0F, 0x63, 0x6F, 0x6C, 0x72, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0xB1, 0x6A, 0x70, 0x32, 0x63, 0xFF, 0x4F, 0xFF, 0x51, 0x00,
        0x2F, 0x00, 0x00, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x03, 0x07, 0x01, 0x01, 0x07, 0x01, 0x01, 0x07, 0x01, 0x01, 0xFF, 0x52, 0x00, 0x0C, 0x00, 0x01, 0x00, 0x01, 0x00, 0x02, 0x04, 0x04, 0x00, 0x00,
        0xFF, 0x5C, 0x00, 0x11, 0x42, 0x5F, 0x52, 0x50, 0x05, 0x50, 0x05, 0x50, 0x47, 0x57, 0xD3, 0x57, 0xD3, 0x57, 0x62, 0xFF, 0x64, 0x00, 0x25, 0x00, 0x01, 0x43, 0x72, 0x65, 0x61, 0x74,
        0x65, 0x64, 0x20, 0x62, 0x79, 0x20, 0x4F, 0x70, 0x65, 0x6E, 0x4A, 0x50, 0x45, 0x47, 0x20, 0x76, 0x65, 0x72, 0x73, 0x69, 0x6F, 0x6E, 0x20, 0x32, 0x2E, 0x35, 0x2E, 0x34, 0xFF, 0x90,
        0x00, 0x0A, 0x00, 0x00, 0x00, 0x00, 0x00, 0x2C, 0x00, 0x01, 0xFF, 0x93, 0x80, 0x80, 0x80, 0x91, 0xF7, 0x81, 0x00, 0x08, 0x8F, 0x80, 0x80, 0x91, 0xE0, 0xC0, 0x0A, 0x62, 0x13, 0xC7,
        0x83, 0x44, 0x40, 0x0D, 0x7B, 0x4E, 0x0C, 0x32, 0xC4, 0x40, 0x03, 0x82, 0xFF, 0xD9,
    ];

    const FIX_RGBA_CDEF_JP2: &[u8] = &[
        0x00, 0x00, 0x00, 0x0C, 0x6A, 0x50, 0x20, 0x20, 0x0D, 0x0A, 0x87, 0x0A, 0x00, 0x00, 0x00, 0x14, 0x66, 0x74, 0x79, 0x70, 0x6A, 0x70, 0x32, 0x20, 0x00, 0x00, 0x00, 0x00, 0x6A, 0x70,
        0x32, 0x20, 0x00, 0x00, 0x00, 0x4F, 0x6A, 0x70, 0x32, 0x68, 0x00, 0x00, 0x00, 0x16, 0x69, 0x68, 0x64, 0x72, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x02, 0x00, 0x04, 0x07, 0x07,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x0F, 0x63, 0x6F, 0x6C, 0x72, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0x22, 0x63, 0x64, 0x65, 0x66, 0x00, 0x04, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x02, 0x00, 0x02, 0x00, 0x00, 0x00, 0x03, 0x00, 0x03, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0xD7, 0x6A, 0x70, 0x32, 0x63, 0xFF,
        0x4F, 0xFF, 0x51, 0x00, 0x32, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00,
        0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x04, 0x07, 0x01, 0x01, 0x07, 0x01, 0x01, 0x07, 0x01, 0x01, 0x07, 0x01, 0x01, 0xFF, 0x52, 0x00, 0x0C, 0x00, 0x00, 0x00,
        0x01, 0x00, 0x01, 0x04, 0x04, 0x00, 0x01, 0xFF, 0x5C, 0x00, 0x07, 0x40, 0x40, 0x48, 0x48, 0x50, 0xFF, 0x64, 0x00, 0x25, 0x00, 0x01, 0x43, 0x72, 0x65, 0x61, 0x74, 0x65, 0x64, 0x20,
        0x62, 0x79, 0x20, 0x4F, 0x70, 0x65, 0x6E, 0x4A, 0x50, 0x45, 0x47, 0x20, 0x76, 0x65, 0x72, 0x73, 0x69, 0x6F, 0x6E, 0x20, 0x32, 0x2E, 0x35, 0x2E, 0x34, 0xFF, 0x90, 0x00, 0x0A, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x59, 0x00, 0x01, 0xFF, 0x93, 0xC0, 0xF8, 0x41, 0x08, 0xC3, 0xE7, 0x04, 0x09, 0x7F, 0xC7, 0xD4, 0x04, 0x05, 0xCB, 0xC3, 0xE7, 0x02, 0x07, 0xC3, 0xEA, 0x02,
        0x81, 0xF2, 0x01, 0x9F, 0x98, 0x10, 0x05, 0xBF, 0x08, 0x01, 0x89, 0xCF, 0xC0, 0x0A, 0x1F, 0x50, 0x14, 0x7E, 0x00, 0x40, 0x04, 0x2B, 0x09, 0x6F, 0x08, 0xAB, 0xC7, 0xDA, 0x05, 0x3F,
        0x00, 0x28, 0xFC, 0x00, 0x80, 0x08, 0x9F, 0x04, 0x7B, 0x08, 0x47, 0xCF, 0xC0, 0x0A, 0x0F, 0x9C, 0x0C, 0x7E, 0x00, 0x20, 0x05, 0x87, 0x09, 0x03, 0xFF, 0xD9,
    ];

    const FIX_PAL2_JP2: &[u8] = &[
        0x00, 0x00, 0x00, 0x0C, 0x6A, 0x50, 0x20, 0x20, 0x0D, 0x0A, 0x87, 0x0A, 0x00, 0x00, 0x00, 0x14, 0x66, 0x74, 0x79, 0x70, 0x6A, 0x70, 0x32, 0x20, 0x00, 0x00, 0x00, 0x00, 0x6A, 0x70,
        0x32, 0x20, 0x00, 0x00, 0x00, 0x5B, 0x6A, 0x70, 0x32, 0x68, 0x00, 0x00, 0x00, 0x16, 0x69, 0x68, 0x64, 0x72, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x04, 0x00, 0x01, 0x01, 0x07,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x0F, 0x63, 0x6F, 0x6C, 0x72, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0x1A, 0x70, 0x63, 0x6C, 0x72, 0x00, 0x04, 0x03, 0x07, 0x07,
        0x07, 0xFF, 0x00, 0x00, 0x00, 0xFF, 0x00, 0x00, 0x00, 0xFF, 0xFF, 0xFF, 0x00, 0x00, 0x00, 0x00, 0x14, 0x63, 0x6D, 0x61, 0x70, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x01, 0x00,
        0x00, 0x01, 0x02, 0x00, 0x00, 0x00, 0x85, 0x6A, 0x70, 0x32, 0x63, 0xFF, 0x4F, 0xFF, 0x51, 0x00, 0x29, 0x00, 0x00, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x01, 0x01, 0x01, 0xFF, 0x52, 0x00, 0x0C,
        0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x04, 0x04, 0x00, 0x01, 0xFF, 0x5C, 0x00, 0x04, 0x40, 0x40, 0xFF, 0x64, 0x00, 0x25, 0x00, 0x01, 0x43, 0x72, 0x65, 0x61, 0x74, 0x65, 0x64, 0x20,
        0x62, 0x79, 0x20, 0x4F, 0x70, 0x65, 0x6E, 0x4A, 0x50, 0x45, 0x47, 0x20, 0x76, 0x65, 0x72, 0x73, 0x69, 0x6F, 0x6E, 0x20, 0x32, 0x2E, 0x35, 0x2E, 0x34, 0xFF, 0x90, 0x00, 0x0A, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x13, 0x00, 0x01, 0xFF, 0x93, 0xC0, 0x74, 0x20, 0x06, 0x69, 0xFF, 0xD9,
    ];

    const FIX_SYCC_JP2: &[u8] = &[
        0x00, 0x00, 0x00, 0x0C, 0x6A, 0x50, 0x20, 0x20, 0x0D, 0x0A, 0x87, 0x0A, 0x00, 0x00, 0x00, 0x14, 0x66, 0x74, 0x79, 0x70, 0x6A, 0x70, 0x32, 0x20, 0x00, 0x00, 0x00, 0x00, 0x6A, 0x70,
        0x32, 0x20, 0x00, 0x00, 0x00, 0x2D, 0x6A, 0x70, 0x32, 0x68, 0x00, 0x00, 0x00, 0x16, 0x69, 0x68, 0x64, 0x72, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x03, 0x07, 0x07,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x0F, 0x63, 0x6F, 0x6C, 0x72, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x12, 0x00, 0x00, 0x00, 0x93, 0x6A, 0x70, 0x32, 0x63, 0xFF, 0x4F, 0xFF, 0x51, 0x00,
        0x2F, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x03, 0x07, 0x01, 0x01, 0x07, 0x01, 0x01, 0x07, 0x01, 0x01, 0xFF, 0x52, 0x00, 0x0C, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x04, 0x04, 0x00, 0x01,
        0xFF, 0x5C, 0x00, 0x04, 0x40, 0x40, 0xFF, 0x64, 0x00, 0x25, 0x00, 0x01, 0x43, 0x72, 0x65, 0x61, 0x74, 0x65, 0x64, 0x20, 0x62, 0x79, 0x20, 0x4F, 0x70, 0x65, 0x6E, 0x4A, 0x50, 0x45,
        0x47, 0x20, 0x76, 0x65, 0x72, 0x73, 0x69, 0x6F, 0x6E, 0x20, 0x32, 0x2E, 0x35, 0x2E, 0x34, 0xFF, 0x90, 0x00, 0x0A, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1B, 0x00, 0x01, 0xFF, 0x93, 0xC7,
        0xD4, 0x02, 0x07, 0xC1, 0xF2, 0x01, 0x07, 0xC7, 0xD4, 0x04, 0x04, 0x5F, 0xFF, 0xD9,
    ];

    #[test]
    fn openjpeg_multilevel_53_rpcl_and_97_rlcp_decode() {
        let expected_53: &[u8] = &[
            10, 20, 30, 40, 80, 120, 180, 50, 10, 250, 240, 230,
            30, 60, 90, 100, 150, 200, 210, 110, 40, 15, 220, 85,
            255, 0, 128, 0, 255, 64, 64, 32, 255, 128, 128, 128,
            90, 180, 45, 200, 50, 175, 25, 75, 225, 240, 200, 10,
        ];
        let img53 = decode(FIX_53_RPCL_J2K, DecodeOptions::default()).expect("OpenJPEG 5/3 RPCL NL=2");
        assert_eq!((img53.width, img53.height, img53.ncomp, img53.color_space), (4, 4, 3, JpxColorSpace::Rgb));
        assert_eq!(img53.data, expected_53);

        let ref_97: &[u8] = &[
            76, 118, 23, 86, 136, 233, 163, 77, 16, 255, 225, 247,
            92, 87, 69, 155, 169, 188, 178, 73, 93, 29, 199, 137,
            255, 26, 127, 80, 231, 133, 82, 58, 187, 73, 163, 1,
            126, 194, 138, 231, 58, 122, 0, 133, 205, 99, 191, 0,
        ];
        let img97 = decode(FIX_97_RLCP_JP2, DecodeOptions::default()).expect("OpenJPEG 9/7 RLCP NL=2 JP2");
        assert_eq!((img97.width, img97.height, img97.ncomp, img97.color_space), (4, 4, 3, JpxColorSpace::Rgb));
        for (i, (&got, &exp)) in img97.data.iter().zip(ref_97).enumerate() {
            assert!(got.abs_diff(exp) <= 1, "9/7 sample {i}: got {got}, expected {exp}");
        }
    }

    #[test]
    fn jp2_cdef_rgba_palette_2bit_sycc_indexed_and_budget() {
        // Real OpenJPEG 2x2 RGBA JP2 with `cdef` opacity channel.
        let rgba = decode(FIX_RGBA_CDEF_JP2, DecodeOptions::default()).expect("RGBA JP2");
        assert_eq!((rgba.width, rgba.height, rgba.ncomp), (2, 2, 3));
        assert_eq!(rgba.data, vec![255, 0, 10, 0, 255, 20, 30, 40, 255, 200, 100, 50]);
        assert_eq!(rgba.alpha.as_deref(), Some(&[255, 0, 128, 64][..]));

        // 2-bit, 4-colour JP2 palette preserves unscaled indices 0..3 before palette lookup.
        let pal = decode(FIX_PAL2_JP2, DecodeOptions::default()).expect("2-bit palette JP2");
        assert_eq!((pal.width, pal.height, pal.ncomp), (4, 1, 3));
        assert_eq!(pal.data, vec![255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 0]);

        // Indexed PDF mode skips JP2 palette expansion and preserves raw integer indices 0..3.
        let idx_only = decode(FIX_PAL2_JP2, DecodeOptions { use_container_cs: false, indexed: true, smask_in_data: 0, expected_color_comps: Some(1) }).expect("indexed 2-bit");
        assert_eq!((idx_only.width, idx_only.height, idx_only.ncomp), (4, 1, 1));
        assert_eq!(idx_only.data, vec![0, 1, 2, 3]);

        // JP2 sYCC `colr` converts when container colour space is enabled, and preserves raw samples when overridden by PDF `/ColorSpace`.
        let sycc_raw = decode(FIX_SYCC_JP2, DecodeOptions { use_container_cs: false, indexed: false, smask_in_data: 0, expected_color_comps: Some(3) }).expect("sYCC raw");
        assert_eq!(sycc_raw.data, vec![96, 120, 164]);
        let sycc_conv = decode(FIX_SYCC_JP2, DecodeOptions::default()).expect("sYCC converted");
        assert!(sycc_conv.data[0].abs_diff(146) <= 1 && sycc_conv.data[1].abs_diff(73) <= 1 && sycc_conv.data[2].abs_diff(82) <= 1);

        // Premultiplied sYCC (`cdef` typ=2, Y=50, Cb=64, Cr=64, alpha=128 per ITU-T T.800 eq. I-5)
        // must divide stored Y/Cb/Cr by alpha/255 BEFORE centering chroma, yielding neutral grey ~100.
        const FIX_SYCC_PRE_JP2: &[u8] = &[
            0x00, 0x00, 0x00, 0x0C, 0x6A, 0x50, 0x20, 0x20, 0x0D, 0x0A, 0x87, 0x0A, 0x00, 0x00, 0x00, 0x14, 0x66, 0x74, 0x79, 0x70, 0x6A, 0x70, 0x32, 0x20, 0x00, 0x00, 0x00, 0x00,
            0x6A, 0x70, 0x32, 0x20, 0x00, 0x00, 0x00, 0x4F, 0x6A, 0x70, 0x32, 0x68, 0x00, 0x00, 0x00, 0x16, 0x69, 0x68, 0x64, 0x72, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01,
            0x00, 0x04, 0x07, 0x07, 0x00, 0x00, 0x00, 0x00, 0x00, 0x0F, 0x63, 0x6F, 0x6C, 0x72, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x12, 0x00, 0x00, 0x00, 0x22, 0x63, 0x64, 0x65,
            0x66, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x02, 0x00, 0x02, 0x00, 0x00, 0x00, 0x03, 0x00, 0x03, 0x00, 0x02, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x97, 0x6A, 0x70, 0x32, 0x63, 0xFF, 0x4F, 0xFF, 0x51, 0x00, 0x32, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x04, 0x07, 0x01, 0x01, 0x07, 0x01, 0x01, 0x07,
            0x01, 0x01, 0x07, 0x01, 0x01, 0xFF, 0x52, 0x00, 0x0C, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x04, 0x04, 0x00, 0x01, 0xFF, 0x5C, 0x00, 0x04, 0x40, 0x40, 0xFF, 0x64, 0x00,
            0x25, 0x00, 0x01, 0x43, 0x72, 0x65, 0x61, 0x74, 0x65, 0x64, 0x20, 0x62, 0x79, 0x20, 0x4F, 0x70, 0x65, 0x6E, 0x4A, 0x50, 0x45, 0x47, 0x20, 0x76, 0x65, 0x72, 0x73, 0x69,
            0x6F, 0x6E, 0x20, 0x32, 0x2E, 0x35, 0x2E, 0x34, 0xFF, 0x90, 0x00, 0x0A, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1C, 0x00, 0x01, 0xFF, 0x93, 0xCF, 0xB4, 0x08, 0x06, 0xCF, 0xCF,
            0xB4, 0x04, 0x07, 0xCF, 0xB4, 0x04, 0x07, 0x80, 0xFF, 0xD9,
        ];
        let sycc_pre = decode(FIX_SYCC_PRE_JP2, DecodeOptions { use_container_cs: true, indexed: false, smask_in_data: 2, expected_color_comps: None }).expect("sYCC premultiplied");
        assert!(sycc_pre.unpremultiplied);
        assert_eq!(sycc_pre.alpha.as_deref(), Some(&[128u8][..]));
        assert!(
            sycc_pre.data.iter().all(|&c| c.abs_diff(100) <= 2),
            "expected neutral grey ~100, got {:?}",
            sycc_pre.data
        );

        // Oversized aggregate J2K dimensions (32768x32768x3) are rejected before allocation.
        let mut huge = Vec::new();
        huge.extend_from_slice(&[0xFF, 0x4F, 0xFF, 0x51, 0x00, 47, 0x00, 0x00]);
        huge.extend_from_slice(&32768u32.to_be_bytes());
        huge.extend_from_slice(&32768u32.to_be_bytes());
        huge.extend_from_slice(&0u32.to_be_bytes());
        huge.extend_from_slice(&0u32.to_be_bytes());
        huge.extend_from_slice(&32768u32.to_be_bytes());
        huge.extend_from_slice(&32768u32.to_be_bytes());
        huge.extend_from_slice(&0u32.to_be_bytes());
        huge.extend_from_slice(&0u32.to_be_bytes());
        huge.extend_from_slice(&3u16.to_be_bytes());
        huge.extend_from_slice(&[7, 1, 1, 7, 1, 1, 7, 1, 1, 0xFF, 0xD9]);
        assert!(decode(&huge, DecodeOptions::default()).is_err());

        // Malformed SOT with Psot < 12 must return Err rather than looping infinitely.
        let mut bad_sot = Vec::new();
        bad_sot.extend_from_slice(&[0xFF, 0x4F, 0xFF, 0x51, 0x00, 41, 0x00, 0x00]);
        for v in [1u32, 1, 0, 0, 1, 1, 0, 0] {
            bad_sot.extend_from_slice(&v.to_be_bytes());
        }
        bad_sot.extend_from_slice(&1u16.to_be_bytes());
        bad_sot.extend_from_slice(&[7, 1, 1]);
        bad_sot.extend_from_slice(&[0xFF, 0x90, 0x00, 0x0A, 0x00, 0x00, 0x00, 0x00, 0x00, 0x04, 0x00, 0x01, 0xFF, 0xD9]);
        assert!(decode(&bad_sot, DecodeOptions::default()).is_err());

        // Raw 2-component Indexed J2K with /SMaskInData 1: comp 0 preserves 2-bit index, comp 1 normalizes to opacity.
        let mut idx2 = Vec::new();
        idx2.extend_from_slice(&[0xFF, 0x4F, 0xFF, 0x51, 0x00, 44, 0x00, 0x00]);
        for v in [1u32, 1, 0, 0, 1, 1, 0, 0] {
            idx2.extend_from_slice(&v.to_be_bytes());
        }
        idx2.extend_from_slice(&2u16.to_be_bytes());
        // Both comps 2-bit unsigned (empty packets decode centered 0 -> +2 = raw 2; opacity scales 2/3 -> 170).
        idx2.extend_from_slice(&[1, 1, 1, 1, 1, 1]);
        idx2.extend_from_slice(&[0xFF, 0x52, 0x00, 0x0C, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x04, 0x04, 0x00, 0x01]);
        idx2.extend_from_slice(&[0xFF, 0x5C, 0x00, 0x04, 0x20, 0x10]);
        idx2.extend_from_slice(&[0xFF, 0x90, 0x00, 0x0A, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x01, 0xFF, 0x93, 0x00, 0x00, 0xFF, 0xD9]);
        let idx2_img = decode(&idx2, DecodeOptions { use_container_cs: false, indexed: true, smask_in_data: 1, expected_color_comps: Some(1) }).expect("indexed 2-comp");
        assert_eq!(idx2_img.ncomp, 1);
        assert_eq!(idx2_img.data, vec![2]);
        assert_eq!(idx2_img.alpha.as_deref(), Some(&[170u8][..]));

        // R21: Raw 4-component J2K with explicit `/DeviceRGB` (expected_color_comps = 3) + `/SMaskInData 1`
        // extracts the 4th component as opacity instead of defaulting to CMYK.
        let mut rgba4 = Vec::new();
        rgba4.extend_from_slice(&[0xFF, 0x4F, 0xFF, 0x51, 0x00, 50, 0x00, 0x00]);
        for v in [1u32, 1, 0, 0, 1, 1, 0, 0] {
            rgba4.extend_from_slice(&v.to_be_bytes());
        }
        rgba4.extend_from_slice(&4u16.to_be_bytes());
        rgba4.extend_from_slice(&[7, 1, 1, 7, 1, 1, 7, 1, 1, 7, 1, 1]);
        rgba4.extend_from_slice(&[0xFF, 0x52, 0x00, 0x0C, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x04, 0x04, 0x00, 0x01]);
        rgba4.extend_from_slice(&[0xFF, 0x5C, 0x00, 0x04, 0x20, 0x40]);
        rgba4.extend_from_slice(&[0xFF, 0x90, 0x00, 0x0A, 0x00, 0x00, 0x00, 0x00, 0x00, 0x12, 0x00, 0x01, 0xFF, 0x93, 0x00, 0x00, 0x00, 0x00, 0xFF, 0xD9]);
        let rgba4_img = decode(&rgba4, DecodeOptions { use_container_cs: false, indexed: false, smask_in_data: 1, expected_color_comps: Some(3) }).expect("raw 4-comp RGB+alpha");
        assert_eq!((rgba4_img.ncomp, rgba4_img.color_space), (3, JpxColorSpace::Rgb));
        assert_eq!(rgba4_img.alpha.as_deref(), Some(&[128u8][..]));

        // R17: Overflowing JP2 extended box length (`xlbox = u64::MAX`) returns Err without panicking.
        let mut ovf_jp2 = Vec::new();
        ovf_jp2.extend_from_slice(&JP2_SIG);
        ovf_jp2.extend_from_slice(&1u32.to_be_bytes());
        ovf_jp2.extend_from_slice(b"jp2h");
        ovf_jp2.extend_from_slice(&u64::MAX.to_be_bytes());
        ovf_jp2.extend_from_slice(&1u32.to_be_bytes());
        ovf_jp2.extend_from_slice(b"colr");
        ovf_jp2.extend_from_slice(&u64::MAX.to_be_bytes());
        assert!(decode(&ovf_jp2, DecodeOptions::default()).is_err());

        // R20: High bit-plane index (`mb >= 32` via large RGN shift) decodes safely without shift-overflow panic.
        let mut cb_hi = CodeBlock::new(0, 0, 2, 2);
        cb_hi.included = true;
        cb_hi.total_passes = 1;
        cb_hi.segs.push(CodeBlockSeg { passes: 1, raw: false, data: vec![0xFF, 0xFF] });
        let (mags_hi, _, _, _) = decode_codeblock(&cb_hi, BandType::Ll, 45, 0);
        assert_eq!(mags_hi.len(), 4);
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
