//! CCITTFaxDecode (ITU-T T.4 Group 3 1D/2D and ITU-T T.6 Group 4 2D) decoder written from scratch.
//!
//! Produces packed 1-bit-per-pixel rows (MSB first, byte-padded per row), matching PDF ISO 32000-1
//! section 7.4.6 (`CCITTFaxDecode` / `CCF`).

use std::sync::OnceLock;

#[derive(Clone, Debug)]
pub struct CcittParams {
    /// `< 0`: Group 4 2D (T.6); `== 0`: Group 3 1D (T.4); `> 0`: Group 3 2D (T.4).
    pub k: i64,
    pub end_of_line: bool,
    pub encoded_byte_align: bool,
    pub columns: usize,
    pub rows: usize,
    pub end_of_block: bool,
    pub black_is_1: bool,
    pub damaged_rows_before_error: usize,
}

impl Default for CcittParams {
    fn default() -> Self {
        CcittParams {
            k: 0,
            end_of_line: false,
            encoded_byte_align: false,
            columns: 1728,
            rows: 0,
            end_of_block: true,
            black_is_1: false,
            damaged_rows_before_error: 0,
        }
    }
}

// ------------------------------------------------------------------------------------------
// Huffman tables (ITU-T T.4 Tables 1/T.4 & 2/T.4, max code length = 13 bits)
// ------------------------------------------------------------------------------------------

/// Entry in a 13-bit flat lookup table:
/// - `len == 0`: invalid / EOL prefix (all-zero prefix >= 8 bits)
/// - `val == VAL_EOL`: EOL marker (`000000000001`)
/// - `val < 64`: terminating run length
/// - `val >= 64`: make-up run length (multiple of 64)
#[derive(Clone, Copy)]
struct LutEntry {
    val: u16,
    len: u8,
}

const VAL_INVALID: u16 = 0xFFFF;
const VAL_EOL: u16 = 0xFFFE;

// (run_length, code_bits, bit_len)
const WHITE_TERM: [(u16, u16, u8); 64] = [
    (0, 0b00110101, 8),
    (1, 0b000111, 6),
    (2, 0b0111, 4),
    (3, 0b1000, 4),
    (4, 0b1011, 4),
    (5, 0b1100, 4),
    (6, 0b1110, 4),
    (7, 0b1111, 4),
    (8, 0b10011, 5),
    (9, 0b10100, 5),
    (10, 0b00111, 5),
    (11, 0b01000, 5),
    (12, 0b001000, 6),
    (13, 0b000011, 6),
    (14, 0b110100, 6),
    (15, 0b110101, 6),
    (16, 0b101010, 6),
    (17, 0b101011, 6),
    (18, 0b0100111, 7),
    (19, 0b0001100, 7),
    (20, 0b0001000, 7),
    (21, 0b0010111, 7),
    (22, 0b0000011, 7),
    (23, 0b0000100, 7),
    (24, 0b0101000, 7),
    (25, 0b0101011, 7),
    (26, 0b0010011, 7),
    (27, 0b0100100, 7),
    (28, 0b0011000, 7),
    (29, 0b00000010, 8),
    (30, 0b00000011, 8),
    (31, 0b00011010, 8),
    (32, 0b00011011, 8),
    (33, 0b00010010, 8),
    (34, 0b00010011, 8),
    (35, 0b00010100, 8),
    (36, 0b00010101, 8),
    (37, 0b00010110, 8),
    (38, 0b00010111, 8),
    (39, 0b00101000, 8),
    (40, 0b00101001, 8),
    (41, 0b00101010, 8),
    (42, 0b00101011, 8),
    (43, 0b00101100, 8),
    (44, 0b00101101, 8),
    (45, 0b00000100, 8),
    (46, 0b00000101, 8),
    (47, 0b00001010, 8),
    (48, 0b00001011, 8),
    (49, 0b01010010, 8),
    (50, 0b01010011, 8),
    (51, 0b01010100, 8),
    (52, 0b01010101, 8),
    (53, 0b00100100, 8),
    (54, 0b00100101, 8),
    (55, 0b01011000, 8),
    (56, 0b01011001, 8),
    (57, 0b01011010, 8),
    (58, 0b01011011, 8),
    (59, 0b01001010, 8),
    (60, 0b01001011, 8),
    (61, 0b00110010, 8),
    (62, 0b00110011, 8),
    (63, 0b00110100, 8),
];

const WHITE_MAKEUP: [(u16, u16, u8); 27] = [
    (64, 0b11011, 5),
    (128, 0b10010, 5),
    (192, 0b010111, 6),
    (256, 0b0110111, 7),
    (320, 0b00110110, 8),
    (384, 0b00110111, 8),
    (448, 0b01100100, 8),
    (512, 0b01100101, 8),
    (576, 0b01101000, 8),
    (640, 0b01100111, 8),
    (704, 0b011001100, 9),
    (768, 0b011001101, 9),
    (832, 0b011010010, 9),
    (896, 0b011010011, 9),
    (960, 0b011010100, 9),
    (1024, 0b011010101, 9),
    (1088, 0b011010110, 9),
    (1152, 0b011010111, 9),
    (1216, 0b011011000, 9),
    (1280, 0b011011001, 9),
    (1344, 0b011011010, 9),
    (1408, 0b011011011, 9),
    (1472, 0b010011000, 9),
    (1536, 0b010011001, 9),
    (1600, 0b010011010, 9),
    (1664, 0b011000, 6),
    (1728, 0b010011011, 9),
];

const BLACK_TERM: [(u16, u16, u8); 64] = [
    (0, 0b0000110111, 10),
    (1, 0b010, 3),
    (2, 0b11, 2),
    (3, 0b10, 2),
    (4, 0b011, 3),
    (5, 0b0011, 4),
    (6, 0b0010, 4),
    (7, 0b00011, 5),
    (8, 0b000101, 6),
    (9, 0b000100, 6),
    (10, 0b0000100, 7),
    (11, 0b0000101, 7),
    (12, 0b0000111, 7),
    (13, 0b00000100, 8),
    (14, 0b00000111, 8),
    (15, 0b000011000, 9),
    (16, 0b0000010111, 10),
    (17, 0b0000011000, 10),
    (18, 0b0000001000, 10),
    (19, 0b00001100111, 11),
    (20, 0b00001101000, 11),
    (21, 0b00001101100, 11),
    (22, 0b00000110111, 11),
    (23, 0b00000101000, 11),
    (24, 0b00000010111, 11),
    (25, 0b00000011000, 11),
    (26, 0b000011001010, 12),
    (27, 0b000011001011, 12),
    (28, 0b000011001100, 12),
    (29, 0b000011001101, 12),
    (30, 0b000001101000, 12),
    (31, 0b000001101001, 12),
    (32, 0b000001101010, 12),
    (33, 0b000001101011, 12),
    (34, 0b000011010010, 12),
    (35, 0b000011010011, 12),
    (36, 0b000011010100, 12),
    (37, 0b000011010101, 12),
    (38, 0b000011010110, 12),
    (39, 0b000011010111, 12),
    (40, 0b000001101100, 12),
    (41, 0b000001101101, 12),
    (42, 0b000011011010, 12),
    (43, 0b000011011011, 12),
    (44, 0b000001010100, 12),
    (45, 0b000001010101, 12),
    (46, 0b000001010110, 12),
    (47, 0b000001010111, 12),
    (48, 0b000001100100, 12),
    (49, 0b000001100101, 12),
    (50, 0b000001010010, 12),
    (51, 0b000001010011, 12),
    (52, 0b000000100100, 12),
    (53, 0b000000110111, 12),
    (54, 0b000000111000, 12),
    (55, 0b000000100111, 12),
    (56, 0b000000101000, 12),
    (57, 0b000001011000, 12),
    (58, 0b000001011001, 12),
    (59, 0b000000101011, 12),
    (60, 0b000000101100, 12),
    (61, 0b000001011010, 12),
    (62, 0b000001100110, 12),
    (63, 0b000001100111, 12),
];

const BLACK_MAKEUP: [(u16, u16, u8); 27] = [
    (64, 0b0000001111, 10),
    (128, 0b000011001000, 12),
    (192, 0b000011001001, 12),
    (256, 0b000001011011, 12),
    (320, 0b000000110011, 12),
    (384, 0b000000110100, 12),
    (448, 0b000000110101, 12),
    (512, 0b0000001101100, 13),
    (576, 0b0000001101101, 13),
    (640, 0b0000001001010, 13),
    (704, 0b0000001001011, 13),
    (768, 0b0000001001100, 13),
    (832, 0b0000001001101, 13),
    (896, 0b0000001110010, 13),
    (960, 0b0000001110011, 13),
    (1024, 0b0000001110100, 13),
    (1088, 0b0000001110101, 13),
    (1152, 0b0000001110110, 13),
    (1216, 0b0000001110111, 13),
    (1280, 0b0000001010010, 13),
    (1344, 0b0000001010011, 13),
    (1408, 0b0000001010100, 13),
    (1472, 0b0000001010101, 13),
    (1536, 0b0000001011010, 13),
    (1600, 0b0000001011011, 13),
    (1664, 0b0000001100100, 13),
    (1728, 0b0000001100101, 13),
];

const EXT_MAKEUP: [(u16, u16, u8); 13] = [
    (1792, 0b00000001000, 11),
    (1856, 0b00000001100, 11),
    (1920, 0b00000001101, 11),
    (1984, 0b000000010010, 12),
    (2048, 0b000000010011, 12),
    (2112, 0b000000010100, 12),
    (2176, 0b000000010101, 12),
    (2240, 0b000000010110, 12),
    (2304, 0b000000010111, 12),
    (2368, 0b000000011100, 12),
    (2432, 0b000000011101, 12),
    (2496, 0b000000011110, 12),
    (2560, 0b000000011111, 12),
];

struct Tables {
    white: Box<[LutEntry; 8192]>,
    black: Box<[LutEntry; 8192]>,
}

fn fill_lut(lut: &mut [LutEntry; 8192], entries: &[(u16, u16, u8)]) {
    for &(val, code, len) in entries {
        let shift = 13 - len as usize;
        let base = (code as usize) << shift;
        let count = 1usize << shift;
        for slot in &mut lut[base..base + count] {
            *slot = LutEntry { val, len };
        }
    }
}

fn tables() -> &'static Tables {
    static TABLES: OnceLock<Tables> = OnceLock::new();
    TABLES.get_or_init(|| {
        let mut white = Box::new([LutEntry { val: VAL_INVALID, len: 0 }; 8192]);
        let mut black = Box::new([LutEntry { val: VAL_INVALID, len: 0 }; 8192]);
        fill_lut(&mut white, &WHITE_TERM);
        fill_lut(&mut white, &WHITE_MAKEUP);
        fill_lut(&mut white, &EXT_MAKEUP);
        fill_lut(&mut white, &[(VAL_EOL, 0b0000_0000_0001, 12)]);
        fill_lut(&mut black, &BLACK_TERM);
        fill_lut(&mut black, &BLACK_MAKEUP);
        fill_lut(&mut black, &EXT_MAKEUP);
        fill_lut(&mut black, &[(VAL_EOL, 0b0000_0000_0001, 12)]);
        Tables { white, black }
    })
}

// ------------------------------------------------------------------------------------------
// MSB-first bit reader
// ------------------------------------------------------------------------------------------

struct BitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
    total_bits: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        BitReader { data, bit_pos: 0, total_bits: data.len() * 8 }
    }

    #[inline]
    fn eof(&self) -> bool {
        self.bit_pos >= self.total_bits
    }

    #[inline]
    fn remaining(&self) -> usize {
        self.total_bits.saturating_sub(self.bit_pos)
    }

    /// Peeks up to `n` bits (1..=24), right-padded with 0 bits past EOF.
    #[inline]
    fn peek(&self, n: u32) -> u32 {
        let byte_idx = self.bit_pos >> 3;
        let bit_off = self.bit_pos & 7;
        let mut v = 0u32;
        for k in 0..4 {
            let b = self.data.get(byte_idx + k).copied().unwrap_or(0) as u32;
            v = (v << 8) | b;
        }
        (v << bit_off) >> (32 - n)
    }

    #[inline]
    fn skip(&mut self, n: usize) {
        self.bit_pos = (self.bit_pos + n).min(self.total_bits);
    }

    #[inline]
    fn read_bit(&mut self) -> Option<u32> {
        if self.bit_pos >= self.total_bits {
            return None;
        }
        let b = self.data[self.bit_pos >> 3];
        let bit = ((b >> (7 - (self.bit_pos & 7))) & 1) as u32;
        self.bit_pos += 1;
        Some(bit)
    }

    #[inline]
    fn byte_align(&mut self) {
        let rem = self.bit_pos & 7;
        if rem != 0 {
            self.bit_pos = (self.bit_pos + (8 - rem)).min(self.total_bits);
        }
    }

    /// Checks whether the next bits form an EOL (`0{>=11}1`). If so, consumes it and returns `true`.
    fn try_consume_eol(&mut self) -> bool {
        let save = self.bit_pos;
        let mut zeros = 0usize;
        while let Some(b) = self.read_bit() {
            if b == 0 {
                zeros += 1;
            } else {
                if zeros >= 11 {
                    return true;
                }
                self.bit_pos = save;
                return false;
            }
        }
        self.bit_pos = save;
        false
    }

    /// Scans forward until an EOL (`0{>=11}1`) is consumed. Returns `false` if EOF is reached first.
    fn sync_eol(&mut self) -> bool {
        let mut zeros = 0usize;
        while let Some(b) = self.read_bit() {
            if b == 0 {
                zeros += 1;
            } else if zeros >= 11 {
                return true;
            } else {
                zeros = 0;
            }
        }
        false
    }

    /// Peeks whether the stream is at a Group 4 EOFB (`000000000001 000000000001`, allowing fill 0s).
    fn at_eofb(&self) -> bool {
        let mut pos = self.bit_pos;
        let mut zeros = 0usize;
        while pos < self.total_bits {
            let b = (self.data[pos >> 3] >> (7 - (pos & 7))) & 1;
            pos += 1;
            if b == 0 {
                zeros += 1;
            } else {
                if zeros < 11 {
                    return false;
                }
                // Check second EOL immediately following.
                if pos + 12 > self.total_bits {
                    return false;
                }
                let mut z2 = 0;
                for _ in 0..11 {
                    let b2 = (self.data[pos >> 3] >> (7 - (pos & 7))) & 1;
                    pos += 1;
                    if b2 == 0 {
                        z2 += 1;
                    } else {
                        return false;
                    }
                }
                let last = (self.data[pos >> 3] >> (7 - (pos & 7))) & 1;
                return z2 == 11 && last == 1;
            }
        }
        false
    }
}

// ------------------------------------------------------------------------------------------
// 1D & 2D decoding helpers
// ------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RunResult {
    Len(usize),
    Eol,
    Err,
}

fn read_run(br: &mut BitReader<'_>, black: bool) -> RunResult {
    let lut = if black { &tables().black } else { &tables().white };
    let mut total = 0usize;
    loop {
        if br.eof() {
            return RunResult::Err;
        }
        let peek = br.peek(13) as usize;
        let e = lut[peek];
        if e.len == 0 {
            // Could be EOL with extra leading fill zeros (`00000000000...1`).
            if br.try_consume_eol() {
                return RunResult::Eol;
            }
            return RunResult::Err;
        }
        if br.remaining() < e.len as usize {
            return RunResult::Err;
        }
        br.skip(e.len as usize);
        if e.val == VAL_EOL {
            return RunResult::Eol;
        }
        total += e.val as usize;
        if e.val < 64 {
            return RunResult::Len(total);
        }
    }
}

/// Pushes a colour-transition coordinate onto `changes`, merging zero-length runs so `changes`
/// stays strictly increasing (`even` = white->black, `odd` = black->white).
#[inline]
fn push_change(changes: &mut Vec<usize>, pos: usize) {
    if changes.last() == Some(&pos) {
        changes.pop();
    } else {
        changes.push(pos);
    }
}

/// Decodes one 1-D Modified Huffman scan line into `cur_changes`.
/// Returns `Ok(true)` on normal completion, `Ok(false)` on empty EOL/EOF, `Err(())` on malformed code.
fn decode_1d_line(br: &mut BitReader<'_>, columns: usize, cur_changes: &mut Vec<usize>) -> Result<bool, ()> {
    cur_changes.clear();
    let mut pos = 0usize;
    let mut black = false;
    while pos < columns {
        match read_run(br, black) {
            RunResult::Len(run) => {
                pos = (pos + run).min(columns);
                if pos < columns {
                    push_change(cur_changes, pos);
                }
                black = !black;
            }
            RunResult::Eol => {
                return if pos == 0 { Ok(false) } else { Ok(true) };
            }
            RunResult::Err => {
                return Err(());
            }
        }
    }
    Ok(true)
}

#[derive(Clone, Copy, Debug)]
enum Mode2D {
    Pass,
    Horiz,
    Vert(isize),
    Uncompressed,
    Eol,
    Err,
}

fn read_mode_2d(br: &mut BitReader<'_>) -> Mode2D {
    if br.eof() {
        return Mode2D::Err;
    }
    let p = br.peek(12);
    // 1 -> V(0)
    if (p & 0x800) != 0 {
        br.skip(1);
        return Mode2D::Vert(0);
    }
    // 011 -> VR(1), 010 -> VL(1)
    if (p & 0x400) != 0 {
        if br.remaining() < 3 {
            return Mode2D::Err;
        }
        br.skip(3);
        return if (p & 0x200) != 0 { Mode2D::Vert(1) } else { Mode2D::Vert(-1) };
    }
    // 001 -> Horizontal
    if (p & 0x200) != 0 {
        if br.remaining() < 3 {
            return Mode2D::Err;
        }
        br.skip(3);
        return Mode2D::Horiz;
    }
    // 0001 -> Pass
    if (p & 0x100) != 0 {
        if br.remaining() < 4 {
            return Mode2D::Err;
        }
        br.skip(4);
        return Mode2D::Pass;
    }
    // 000011 -> VR(2), 000010 -> VL(2)
    if (p & 0x080) != 0 {
        if br.remaining() < 6 {
            return Mode2D::Err;
        }
        br.skip(6);
        return if (p & 0x040) != 0 { Mode2D::Vert(2) } else { Mode2D::Vert(-2) };
    }
    // 0000011 -> VR(3), 0000010 -> VL(3)
    if (p & 0x040) != 0 {
        if br.remaining() < 7 {
            return Mode2D::Err;
        }
        br.skip(7);
        return if (p & 0x020) != 0 { Mode2D::Vert(3) } else { Mode2D::Vert(-3) };
    }
    // 0000001111 -> Extension (uncompressed mode)
    if (p & 0x020) != 0 {
        if (p >> 2) == 0b0000_0011_11 && br.remaining() >= 10 {
            br.skip(10);
            return Mode2D::Uncompressed;
        }
        return Mode2D::Err;
    }
    // >= 7 leading zeros -> check EOL (`0{>=11}1`).
    if br.try_consume_eol() {
        return Mode2D::Eol;
    }
    Mode2D::Err
}

/// Finds `(b1, b2)` on `ref_changes` (terminated by sentinel `columns, columns`) strictly to the
/// right of `a0` with `b1` having colour opposite to `a0_black`.
#[inline]
fn find_b1_b2(ref_changes: &[usize], ref_idx: &mut usize, a0: isize, a0_black: bool, columns: usize) -> (usize, usize) {
    let mut i = *ref_idx;
    // Step back if a previous VL(-) moved a0 left of ref_changes[i - 1].
    while i > 0 && (ref_changes[i - 1] as isize) > a0 {
        i -= 1;
    }
    // Advance until strictly right of a0.
    while i < ref_changes.len() && (ref_changes[i] as isize) <= a0 {
        i += 1;
    }
    *ref_idx = i;
    // Even index in ref_changes is a transition TO black (opposite of white);
    // odd index is a transition TO white (opposite of black).
    let want_odd = usize::from(a0_black);
    if i < ref_changes.len() && (i & 1) != want_odd {
        i += 1;
    }
    let b1 = ref_changes.get(i).copied().unwrap_or(columns);
    let b2 = ref_changes.get(i + 1).copied().unwrap_or(columns);
    (b1, b2)
}

/// Decodes one 2-D scan line (T.6 Group 4 or T.4 Group 3 2D) using `ref_changes`.
/// Returns `Ok(true)` on normal line, `Ok(false)` on EOL/EOFB at start of line, `Err(())` on error.
fn decode_2d_line(br: &mut BitReader<'_>, columns: usize, ref_changes: &[usize], cur_changes: &mut Vec<usize>) -> Result<bool, ()> {
    cur_changes.clear();
    let mut a0: isize = -1;
    let mut a0_black = false;
    let mut ref_idx = 0usize;

    while a0 < columns as isize {
        match read_mode_2d(br) {
            Mode2D::Pass => {
                let (_, b2) = find_b1_b2(ref_changes, &mut ref_idx, a0, a0_black, columns);
                if b2 >= columns {
                    a0 = columns as isize;
                } else {
                    a0 = b2 as isize;
                }
            }
            Mode2D::Horiz => {
                let a0_pos = a0.max(0) as usize;
                let r1 = match read_run(br, a0_black) {
                    RunResult::Len(v) => v,
                    _ => return Err(()),
                };
                let r2 = match read_run(br, !a0_black) {
                    RunResult::Len(v) => v,
                    _ => return Err(()),
                };
                let a1 = (a0_pos + r1).min(columns);
                if a1 < columns {
                    push_change(cur_changes, a1);
                }
                let a2 = (a1 + r2).min(columns);
                if a2 < columns {
                    push_change(cur_changes, a2);
                }
                a0 = a2 as isize;
            }
            Mode2D::Vert(delta) => {
                let (b1, _) = find_b1_b2(ref_changes, &mut ref_idx, a0, a0_black, columns);
                let a0_pos = a0.max(0) as isize;
                let a1 = (b1 as isize + delta).clamp(a0_pos, columns as isize) as usize;
                if a1 < columns {
                    push_change(cur_changes, a1);
                    a0_black = !a0_black;
                }
                a0 = a1 as isize;
            }
            Mode2D::Uncompressed => {
                // ITU-T T.6 uncompressed mode (Table 2/T.6): exit codes 0000001T..00000000001T.
                let mut pos = a0.max(0) as usize;
                let mut cur_black = a0_black;
                let emit_pix = |pos: &mut usize, cur_black: &mut bool, is_black: bool, changes: &mut Vec<usize>| {
                    if *pos < columns {
                        if is_black != *cur_black {
                            push_change(changes, *pos);
                            *cur_black = is_black;
                        }
                        *pos += 1;
                    }
                };
                loop {
                    let mut zeros = 0usize;
                    while let Some(b) = br.read_bit() {
                        if b == 0 {
                            zeros += 1;
                        } else {
                            break;
                        }
                        if zeros > 11 {
                            return Err(());
                        }
                    }
                    if zeros <= 5 {
                        for _ in 0..zeros {
                            emit_pix(&mut pos, &mut cur_black, false, cur_changes);
                        }
                        if zeros < 5 {
                            emit_pix(&mut pos, &mut cur_black, true, cur_changes);
                        }
                    } else if (6..=10).contains(&zeros) {
                        for _ in 0..(zeros - 6) {
                            emit_pix(&mut pos, &mut cur_black, false, cur_changes);
                        }
                        let next_black = br.read_bit().ok_or(())? != 0;
                        if next_black != cur_black && pos < columns {
                            push_change(cur_changes, pos);
                            cur_black = next_black;
                        }
                        a0 = pos as isize;
                        a0_black = cur_black;
                        break;
                    } else {
                        return Err(());
                    }
                    if pos >= columns {
                        a0 = columns as isize;
                        break;
                    }
                }
            }
            Mode2D::Eol => {
                return if a0 < 0 { Ok(false) } else { Ok(true) };
            }
            Mode2D::Err => {
                return Err(());
            }
        }
    }
    Ok(true)
}

/// Packs a line's changing elements (`even` = start of black, `odd` = start of white) into
/// `row_bytes` MSB-first packed 1-bit pixels.
///
/// Per PDF ISO 32000-1 Table 11:
/// - `black_is_1 == false` (default): white -> bit `1`, black -> bit `0`.
/// - `black_is_1 == true`:            black -> bit `1`, white -> bit `0`.
fn pack_row(changes: &[usize], columns: usize, black_is_1: bool, out: &mut Vec<u8>) {
    let row_bytes = (columns + 7) / 8;
    let start = out.len();
    let white_fill = if black_is_1 { 0x00u8 } else { 0xFFu8 };
    out.resize(start + row_bytes, white_fill);
    let row = &mut out[start..start + row_bytes];

    let mut i = 0usize;
    while i < changes.len() {
        let b0 = changes[i].min(columns);
        let b1 = changes.get(i + 1).copied().unwrap_or(columns).min(columns);
        if b0 < b1 {
            set_run(row, b0, b1, black_is_1);
        }
        i += 2;
    }
}

#[inline]
fn set_run(row: &mut [u8], start: usize, end: usize, set_one: bool) {
    let first_byte = start >> 3;
    let last_byte = (end - 1) >> 3;
    let first_mask = 0xFFu8 >> (start & 7);
    let last_mask = 0xFFu8 << (7 - ((end - 1) & 7));
    if first_byte == last_byte {
        let mask = first_mask & last_mask;
        if set_one {
            row[first_byte] |= mask;
        } else {
            row[first_byte] &= !mask;
        }
    } else {
        if set_one {
            row[first_byte] |= first_mask;
            for b in &mut row[first_byte + 1..last_byte] {
                *b = 0xFF;
            }
            row[last_byte] |= last_mask;
        } else {
            row[first_byte] &= !first_mask;
            for b in &mut row[first_byte + 1..last_byte] {
                *b = 0x00;
            }
            row[last_byte] &= !last_mask;
        }
    }
}

/// Safety cap on decoded CCITT bytes to prevent oversized PDF metadata from triggering OOM.
pub const MAX_DECODED_BYTES: usize = 64 << 20;

/// Decodes a CCITT-encoded bitstream according to `params`.
///
/// Per ISO 32000-1 Table 11, when `end_of_block` is `true`, EOFB/RTC terminates decoding and
/// overrides `rows`. When `end_of_block` is `false` and `rows > 0`, at most `rows` lines are decoded.
pub fn decode(data: &[u8], params: &CcittParams) -> Vec<u8> {
    let cols = params.columns.max(1);
    let row_bytes = (cols + 7) / 8;
    let max_safe_rows = MAX_DECODED_BYTES / row_bytes.max(1);
    if max_safe_rows == 0 {
        return Vec::new();
    }
    let row_limit = if !params.end_of_block && params.rows > 0 {
        Some(params.rows.min(max_safe_rows))
    } else {
        None
    };
    let cap_rows = row_limit.unwrap_or(256).min(max_safe_rows).min(4096);
    let mut out = Vec::with_capacity(cap_rows.saturating_mul(row_bytes));

    let mut br = BitReader::new(data);
    let mut ref_changes: Vec<usize> = vec![cols, cols];
    let mut cur_changes: Vec<usize> = Vec::with_capacity(64);
    let mut rows_decoded = 0usize;
    let mut damaged_rows = 0usize;

    // Group 4 (K < 0)
    if params.k < 0 {
        while !br.eof() && rows_decoded < max_safe_rows {
            if let Some(lim) = row_limit {
                if rows_decoded >= lim {
                    break;
                }
            }
            let start_bit = br.bit_pos;
            if params.encoded_byte_align && rows_decoded > 0 {
                br.byte_align();
            }
            if params.end_of_block && br.at_eofb() {
                break;
            }
            match decode_2d_line(&mut br, cols, &ref_changes, &mut cur_changes) {
                Ok(true) => {
                    pack_row(&cur_changes, cols, params.black_is_1, &mut out);
                    rows_decoded += 1;
                    ref_changes.clear();
                    ref_changes.extend_from_slice(&cur_changes);
                    ref_changes.push(cols);
                    ref_changes.push(cols);
                }
                Ok(false) => {
                    // Encountered EOL/EOFB at line start.
                    if params.end_of_block || br.eof() || br.bit_pos == start_bit {
                        break;
                    }
                }
                Err(()) => {
                    // Emit partial line if we made progress, then stop (G4 has no per-line EOL resync).
                    if !cur_changes.is_empty() && row_limit.map(|lim| rows_decoded < lim).unwrap_or(true) {
                        pack_row(&cur_changes, cols, params.black_is_1, &mut out);
                    }
                    break;
                }
            }
        }
        return out;
    }

    // Group 3 1D (K == 0) and Group 3 2D (K > 0)
    let mut consecutive_eols = 0usize;
    let mut seen_first_eol = false;

    while !br.eof() && rows_decoded < max_safe_rows {
        if let Some(lim) = row_limit {
            if rows_decoded >= lim {
                break;
            }
        }
        let start_bit = br.bit_pos;
        if params.encoded_byte_align && !params.end_of_line && (rows_decoded > 0 || seen_first_eol) {
            br.byte_align();
        }

        // Consume EOL before the line if expected or present.
        let got_eol = br.try_consume_eol();
        if got_eol {
            seen_first_eol = true;
        } else if params.end_of_line && rows_decoded == 0 {
            // Some streams put leading fill bits before the very first EOL.
            if br.sync_eol() {
                seen_first_eol = true;
            } else {
                break;
            }
        }

        // Determine 1D vs 2D for this line.
        let is_1d = if params.k == 0 {
            true
        } else {
            // Group 3 2D: 1-bit tag after EOL (1 = 1D, 0 = 2D).
            match br.read_bit() {
                Some(1) => true,
                Some(0) => false,
                _ => break,
            }
        };

        // Check for consecutive empty EOLs (RTC = 6 EOLs in G3).
        if params.end_of_block && br.peek(12) == 0b0000_0000_0001 {
            consecutive_eols += 1;
            if consecutive_eols >= 2 && rows_decoded > 0 {
                // RTC sequence reached.
                break;
            }
            continue;
        }
        consecutive_eols = 0;

        let res = if is_1d {
            decode_1d_line(&mut br, cols, &mut cur_changes)
        } else {
            decode_2d_line(&mut br, cols, &ref_changes, &mut cur_changes)
        };

        match res {
            Ok(true) => {
                pack_row(&cur_changes, cols, params.black_is_1, &mut out);
                rows_decoded += 1;
                ref_changes.clear();
                ref_changes.extend_from_slice(&cur_changes);
                ref_changes.push(cols);
                ref_changes.push(cols);
            }
            Ok(false) => {
                if params.end_of_block || br.eof() || br.bit_pos == start_bit {
                    break;
                }
            }
            Err(()) => {
                damaged_rows += 1;
                if params.end_of_line && damaged_rows <= params.damaged_rows_before_error {
                    // Resync to next EOL and repeat previous line (or blank).
                    let prev_len = ref_changes.len().saturating_sub(2);
                    pack_row(&ref_changes[..prev_len], cols, params.black_is_1, &mut out);
                    rows_decoded += 1;
                    if !br.sync_eol() {
                        break;
                    }
                    // Consume tag bit if K > 0 and EOL already consumed by sync_eol?
                    // Actually next iteration will check `try_consume_eol`, which won't match
                    // since we already consumed it; wait: rewind 12 bits would be messy, so
                    // handle the synced line on the next loop by marking `got_eol` via peeking.
                    // Better: only sync if not at EOF.
                } else {
                    break;
                }
            }
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Simple MSB-first bit writer for constructing CCITT test bitstreams.
    struct BitWriter {
        data: Vec<u8>,
        cur: u8,
        bits: u8,
    }

    impl BitWriter {
        fn new() -> Self {
            BitWriter { data: Vec::new(), cur: 0, bits: 0 }
        }
        fn put(&mut self, val: u32, len: u8) {
            for i in (0..len).rev() {
                self.cur = (self.cur << 1) | (((val >> i) & 1) as u8);
                self.bits += 1;
                if self.bits == 8 {
                    self.data.push(self.cur);
                    self.cur = 0;
                    self.bits = 0;
                }
            }
        }
        fn byte_align(&mut self) {
            if self.bits != 0 {
                self.cur <<= 8 - self.bits;
                self.data.push(self.cur);
                self.cur = 0;
                self.bits = 0;
            }
        }
        fn finish(mut self) -> Vec<u8> {
            self.byte_align();
            self.data
        }
        fn put_run(&mut self, mut run: usize, black: bool) {
            while run >= 64 {
                let (code, len) = if run >= 1792 {
                    let idx = ((run.min(2560) - 1792) / 64).min(EXT_MAKEUP.len() - 1);
                    let (v, c, l) = EXT_MAKEUP[idx];
                    run -= v as usize;
                    (c, l)
                } else {
                    let idx = (run / 64) - 1;
                    let tbl = if black { &BLACK_MAKEUP } else { &WHITE_MAKEUP };
                    let (v, c, l) = tbl[idx];
                    run -= v as usize;
                    (c, l)
                };
                self.put(code as u32, len);
            }
            let tbl = if black { &BLACK_TERM } else { &WHITE_TERM };
            let (_, c, l) = tbl[run];
            self.put(c as u32, l);
        }
        fn put_eol(&mut self) {
            self.put(0b0000_0000_0001, 12);
        }
    }

    #[test]
    fn huffman_tables_satisfy_kraft_without_overlap() {
        for (name, term, makeup) in [
            ("white", &WHITE_TERM[..], &WHITE_MAKEUP[..]),
            ("black", &BLACK_TERM[..], &BLACK_MAKEUP[..]),
        ] {
            let mut seen = vec![false; 8192];
            let mut count = 0usize;
            for &(val, code, len) in term.iter().chain(makeup.iter()).chain(EXT_MAKEUP.iter()) {
                assert!((1..=13).contains(&len), "{name} val {val} bad len {len}");
                let shift = 13 - len as usize;
                let base = (code as usize) << shift;
                let span = 1usize << shift;
                for s in base..base + span {
                    assert!(!seen[s], "{name} collision at val={val} code={code:b}/{len}");
                    seen[s] = true;
                }
                count += span;
            }
            // The remaining prefix is `00000000` (8 zeros -> 2^(13-8) = 32 slots, reserved for EOL/fill).
            assert_eq!(count + 32, 8192, "{name} Kraft sum mismatch: {count} + 32 != 8192");
            assert!(seen[..32].iter().all(|&x| !x), "{name} overlaps EOL prefix");
        }
    }

    #[test]
    fn group4_modes_and_black_is_1() {
        // 16x4 image:
        // Row 0: 4 white, 4 black, 8 white   -> 0b1111_0000, 0b1111_1111 (when BlackIs1=false)
        // Row 1: 3 white, 6 black, 7 white   -> VL(1) at 4->3, VR(1) at 8->9
        // Row 2: 16 white                    -> Pass over [3,9], then V(0) to 16
        // Row 3: 16 black                    -> Horiz(0 white, 16 black)
        let mut bw = BitWriter::new();
        // Row 0: ref is all white (b1=16). Horiz(4W, 4B), then V(0) to 16.
        bw.put(0b001, 3); // H
        bw.put_run(4, false);
        bw.put_run(4, true);
        bw.put(0b1, 1); // V(0) -> 16
        // Row 1: ref has changes [4, 8]. VL(1) -> 3, VR(1) -> 9, V(0) -> 16.
        bw.put(0b010, 3); // VL(1)
        bw.put(0b011, 3); // VR(1)
        bw.put(0b1, 1); // V(0)
        // Row 2: ref has changes [3, 9]. Pass -> a0=9 (white), V(0) -> 16.
        bw.put(0b0001, 4); // Pass
        bw.put(0b1, 1); // V(0)
        // Row 3: ref is all white. Horiz(0W, 16B).
        bw.put(0b001, 3); // H
        bw.put_run(0, false);
        bw.put_run(16, true);
        // EOFB
        bw.put_eol();
        bw.put_eol();
        let bytes = bw.finish();

        let p = CcittParams { k: -1, columns: 16, rows: 4, black_is_1: false, ..Default::default() };
        let dec = decode(&bytes, &p);
        assert_eq!(dec, vec![
            0b1111_0000, 0b1111_1111,
            0b1110_0000, 0b0111_1111,
            0b1111_1111, 0b1111_1111,
            0b0000_0000, 0b0000_0000,
        ]);

        // Same stream with BlackIs1 = true should be bitwise inverted.
        let p_inv = CcittParams { black_is_1: true, ..p };
        let dec_inv = decode(&bytes, &p_inv);
        let expected_inv: Vec<u8> = dec.iter().map(|b| !b).collect();
        assert_eq!(dec_inv, expected_inv);
    }

    #[test]
    fn group3_1d_and_encoded_byte_align() {
        // 8x2: row 0 = 2W, 4B, 2W; row 1 = 0W, 8B; byte-aligned per line.
        let mut bw = BitWriter::new();
        bw.put_run(2, false);
        bw.put_run(4, true);
        bw.put_run(2, false);
        bw.byte_align();
        bw.put_run(0, false);
        bw.put_run(8, true);
        let bytes = bw.finish();

        let p = CcittParams {
            k: 0,
            columns: 8,
            rows: 2,
            encoded_byte_align: true,
            end_of_block: false,
            black_is_1: true,
            ..Default::default()
        };
        assert_eq!(decode(&bytes, &p), vec![0b0011_1100, 0b1111_1111]);
    }

    #[test]
    fn group3_2d_mixed_lines() {
        // 8x2:
        // Line 0 (1D): 1W, 6B, 1W
        // Line 1 (2D): VR(1) on b1=1 -> 2, VL(1) on b1=7 -> 6, V(0) -> 8 => 2W, 4B, 2W
        let mut bw = BitWriter::new();
        bw.put_eol();
        bw.put(1, 1); // 1D tag
        bw.put_run(1, false);
        bw.put_run(6, true);
        bw.put_run(1, false);
        bw.put_eol();
        bw.put(0, 1); // 2D tag
        bw.put(0b011, 3); // VR(1)
        bw.put(0b010, 3); // VL(1)
        bw.put(0b1, 1); // V(0)
        // RTC (6x EOL+1)
        for _ in 0..6 {
            bw.put_eol();
            bw.put(1, 1);
        }
        let bytes = bw.finish();

        let p = CcittParams {
            k: 2,
            columns: 8,
            rows: 0,
            end_of_line: true,
            end_of_block: true,
            black_is_1: true,
            ..Default::default()
        };
        assert_eq!(decode(&bytes, &p), vec![0b0111_1110, 0b0011_1100]);
    }

    #[test]
    fn long_runs_with_makeup_codes() {
        // 2000-pixel row: 1900W + 100B
        let mut bw = BitWriter::new();
        bw.put_run(1900, false);
        bw.put_run(100, true);
        let bytes = bw.finish();

        let p = CcittParams {
            k: 0,
            columns: 2000,
            rows: 1,
            end_of_block: false,
            black_is_1: true,
            ..Default::default()
        };
        let dec = decode(&bytes, &p);
        assert_eq!(dec.len(), 250);
        // First 1900 bits = 237 bytes (1896 bits) + 4 zero bits, then 4 one bits + 12 bytes of 0xFF (96 bits).
        assert!(dec[..237].iter().all(|&b| b == 0));
        assert_eq!(dec[237], 0x0F);
        assert!(dec[238..250].iter().all(|&b| b == 0xFF));
    }

    #[test]
    fn end_of_block_overrides_rows_and_bounds_oversized_metadata() {
        // Two-row G4 stream terminated by EOFB: row 0 = 4W+4B, row 1 = 4W+4B (V(0), V(0)).
        let mut bw = BitWriter::new();
        bw.put(0b001, 3); // H
        bw.put_run(4, false);
        bw.put_run(4, true);
        bw.put(0b1, 1); // V(0) -> 4
        bw.put(0b1, 1); // V(0) -> 8
        bw.put_eol();
        bw.put_eol();
        let bytes = bw.finish();

        // With EndOfBlock=true, EOFB determines length (2 rows) regardless of /Rows 1 or /Rows 5.
        let p_r1 = CcittParams { k: -1, columns: 8, rows: 1, end_of_block: true, black_is_1: false, ..Default::default() };
        assert_eq!(decode(&bytes, &p_r1), vec![0b1111_0000, 0b1111_0000]);

        let p_r5 = CcittParams { rows: 5, ..p_r1.clone() };
        assert_eq!(decode(&bytes, &p_r5), vec![0b1111_0000, 0b1111_0000]);

        // With EndOfBlock=false, /Rows caps output to 1 row.
        let p_nob = CcittParams { rows: 1, end_of_block: false, ..p_r1 };
        assert_eq!(decode(&bytes, &p_nob), vec![0b1111_0000]);

        // Oversized metadata does not overflow or abort.
        let p_huge = CcittParams { k: -1, columns: 1 << 20, rows: 1 << 20, end_of_block: false, ..Default::default() };
        assert!(decode(&[], &p_huge).is_empty());
    }

    #[test]
    fn group3_1d_with_eol_and_damaged_row_recovery() {
        // 8x3: row 0 valid (8B), row 1 corrupted, row 2 valid (4W, 4B).
        let mut bw = BitWriter::new();
        bw.put_eol();
        bw.put_run(0, false);
        bw.put_run(8, true);
        bw.put_eol();
        // Corrupted row: 8 zeros + 1 is invalid (neither a Huffman code nor an 11-zero EOL).
        bw.put(0b0000_0000_1, 9);
        bw.put_eol();
        bw.put_run(4, false);
        bw.put_run(4, true);
        bw.put_eol();
        let bytes = bw.finish();

        let p = CcittParams {
            k: 0,
            columns: 8,
            rows: 3,
            end_of_line: true,
            end_of_block: false,
            black_is_1: true,
            damaged_rows_before_error: 1,
            ..Default::default()
        };
        let dec = decode(&bytes, &p);
        assert_eq!(dec.len(), 3);
        assert_eq!(dec[0], 0b1111_1111);
        assert_eq!(dec[2], 0b0000_1111);
    }
}
