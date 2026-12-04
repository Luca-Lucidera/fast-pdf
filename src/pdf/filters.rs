//! Stream filters other than DCT: predictors, LZW, ASCII85, ASCIIHex, RunLength.

use super::object::Dict;

pub struct PredictorParams {
    pub predictor: i64,
    pub colors: usize,
    pub bpc: usize,
    pub columns: usize,
    pub early_change: i64,
}

impl PredictorParams {
    pub fn from_dict(d: Option<&Dict>) -> PredictorParams {
        let g = |k: &str, def: i64| d.and_then(|d| d.int(k)).unwrap_or(def);
        PredictorParams {
            predictor: g("Predictor", 1),
            colors: g("Colors", 1).clamp(1, 64) as usize,
            bpc: g("BitsPerComponent", 8).clamp(1, 16) as usize,
            columns: g("Columns", 1).max(1) as usize,
            early_change: g("EarlyChange", 1),
        }
    }
}

pub fn apply_predictor(mut data: Vec<u8>, p: &PredictorParams) -> Vec<u8> {
    if p.predictor <= 1 {
        return data;
    }
    let bpp = ((p.colors * p.bpc + 7) / 8).max(1);
    let row = (p.colors * p.bpc * p.columns + 7) / 8;
    if row == 0 {
        return data;
    }
    if p.predictor == 2 {
        // TIFF horizontal differencing.
        if p.bpc == 8 {
            for line in data.chunks_mut(row) {
                for i in bpp..line.len() {
                    line[i] = line[i].wrapping_add(line[i - bpp]);
                }
            }
        } else if p.bpc == 16 {
            for line in data.chunks_mut(row) {
                let mut i = bpp;
                while i + 1 < line.len() {
                    let a = u16::from_be_bytes([line[i - bpp], line[i - bpp + 1]]);
                    let b = u16::from_be_bytes([line[i], line[i + 1]]);
                    let s = a.wrapping_add(b).to_be_bytes();
                    line[i] = s[0];
                    line[i + 1] = s[1];
                    i += 2;
                }
            }
        }
        return data;
    }
    // PNG predictors: each row is prefixed by a filter-type byte.
    let stride = row + 1;
    let rows = data.len() / stride + usize::from(data.len() % stride > 1);
    let mut out = vec![0u8; rows * row];
    for r in 0..rows {
        let src_start = r * stride;
        let ft = data[src_start];
        let avail = (data.len() - src_start - 1).min(row);
        let (prev_rows, cur_rows) = out.split_at_mut(r * row);
        let prev: &[u8] = if r > 0 { &prev_rows[(r - 1) * row..] } else { &[] };
        let cur = &mut cur_rows[..row];
        cur[..avail].copy_from_slice(&data[src_start + 1..src_start + 1 + avail]);
        match ft {
            1 => {
                for i in bpp..row {
                    cur[i] = cur[i].wrapping_add(cur[i - bpp]);
                }
            }
            2 => {
                if r > 0 {
                    for i in 0..row {
                        cur[i] = cur[i].wrapping_add(prev[i]);
                    }
                }
            }
            3 => {
                for i in 0..row {
                    let a = if i >= bpp { cur[i - bpp] as u32 } else { 0 };
                    let b = if r > 0 { prev[i] as u32 } else { 0 };
                    cur[i] = cur[i].wrapping_add(((a + b) / 2) as u8);
                }
            }
            4 => {
                for i in 0..row {
                    let a = if i >= bpp { cur[i - bpp] as i32 } else { 0 };
                    let b = if r > 0 { prev[i] as i32 } else { 0 };
                    let c = if i >= bpp && r > 0 { prev[i - bpp] as i32 } else { 0 };
                    let p = a + b - c;
                    let (pa, pb, pc) = ((p - a).abs(), (p - b).abs(), (p - c).abs());
                    let pred = if pa <= pb && pa <= pc { a } else if pb <= pc { b } else { c };
                    cur[i] = cur[i].wrapping_add(pred as u8);
                }
            }
            _ => {}
        }
    }
    data.clear();
    out
}

pub fn lzw_decode(data: &[u8], early_change: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() * 3);
    // Table entries: (prefix index, byte, length)
    let mut prefix: Vec<u16> = vec![0; 4096];
    let mut suffix: Vec<u8> = vec![0; 4096];
    let mut length: Vec<u16> = vec![0; 4096];
    for i in 0..256 {
        suffix[i] = i as u8;
        length[i] = 1;
    }
    let mut next = 258usize;
    let mut bits = 9u32;
    let mut buf = 0u32;
    let mut cnt = 0u32;
    let mut prev: Option<usize> = None;
    let mut scratch: Vec<u8> = Vec::new();
    let early = usize::from(early_change);
    for &b in data {
        buf = (buf << 8) | b as u32;
        cnt += 8;
        while cnt >= bits {
            let code = ((buf >> (cnt - bits)) & ((1 << bits) - 1)) as usize;
            cnt -= bits;
            if code == 256 {
                next = 258;
                bits = 9;
                prev = None;
                continue;
            }
            if code == 257 {
                return out;
            }
            let emit = |c: usize, out: &mut Vec<u8>, scratch: &mut Vec<u8>, prefix: &[u16], suffix: &[u8], length: &[u16]| -> u8 {
                scratch.clear();
                let mut k = c;
                let mut n = length[c] as usize;
                while n > 0 {
                    scratch.push(suffix[k]);
                    k = prefix[k] as usize;
                    n -= 1;
                }
                scratch.reverse();
                out.extend_from_slice(scratch);
                scratch.first().copied().unwrap_or(0)
            };
            match prev {
                None => {
                    if code < 256 {
                        out.push(code as u8);
                    }
                }
                Some(p) => {
                    if code < next {
                        let first = emit(code, &mut out, &mut scratch, &prefix, &suffix, &length);
                        if next < 4096 {
                            prefix[next] = p as u16;
                            suffix[next] = first;
                            length[next] = length[p] + 1;
                            next += 1;
                        }
                    } else if next < 4096 {
                        // KwKwK case
                        let start = out.len();
                        let first = emit(p, &mut out, &mut scratch, &prefix, &suffix, &length);
                        out.push(first);
                        let _ = start;
                        prefix[next] = p as u16;
                        suffix[next] = first;
                        length[next] = length[p] + 1;
                        next += 1;
                    }
                }
            }
            prev = Some(code.min(4095));
            if next + early >= 4096 {
                bits = 12;
            } else if next + early >= 2048 {
                bits = 12;
            } else if next + early >= 1024 {
                bits = 11;
            } else if next + early >= 512 {
                bits = 10;
            } else {
                bits = 9;
            }
        }
    }
    out
}

pub fn ascii_hex_decode(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() / 2);
    let mut hi: Option<u8> = None;
    for &b in data {
        let v = match b {
            b'0'..=b'9' => b - b'0',
            b'a'..=b'f' => b - b'a' + 10,
            b'A'..=b'F' => b - b'A' + 10,
            b'>' => break,
            _ => continue,
        };
        match hi.take() {
            Some(h) => out.push(h << 4 | v),
            None => hi = Some(v),
        }
    }
    if let Some(h) = hi {
        out.push(h << 4);
    }
    out
}

pub fn ascii85_decode(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() * 4 / 5);
    let mut group = [0u8; 5];
    let mut n = 0;
    let mut i = 0;
    if data.starts_with(b"<~") {
        i = 2;
    }
    while i < data.len() {
        let b = data[i];
        i += 1;
        match b {
            b'~' => break,
            b'z' if n == 0 => out.extend_from_slice(&[0, 0, 0, 0]),
            b'!'..=b'u' => {
                group[n] = b - b'!';
                n += 1;
                if n == 5 {
                    let mut v: u32 = 0;
                    for g in group {
                        v = v.wrapping_mul(85).wrapping_add(g as u32);
                    }
                    out.extend_from_slice(&v.to_be_bytes());
                    n = 0;
                }
            }
            _ => {}
        }
    }
    if n > 1 {
        for g in group.iter_mut().skip(n) {
            *g = 84;
        }
        let mut v: u32 = 0;
        for g in group {
            v = v.wrapping_mul(85).wrapping_add(g as u32);
        }
        out.extend_from_slice(&v.to_be_bytes()[..n - 1]);
    }
    out
}

pub fn run_length_decode(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() * 2);
    let mut i = 0;
    while i < data.len() {
        let l = data[i];
        i += 1;
        if l == 128 {
            break;
        } else if l < 128 {
            let n = l as usize + 1;
            let end = (i + n).min(data.len());
            out.extend_from_slice(&data[i..end]);
            i = end;
        } else if i < data.len() {
            let n = 257 - l as usize;
            out.resize(out.len() + n, data[i]);
            i += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii85() {
        assert_eq!(ascii85_decode(b"87cURD]i,\"Ebo80~>"), b"Hello World!");
    }
    #[test]
    fn hex() {
        assert_eq!(ascii_hex_decode(b"48 65 6C6c 6F>"), b"Hello");
    }
    #[test]
    fn runlength() {
        assert_eq!(run_length_decode(&[2, b'a', b'b', b'c', 254, b'x', 128]), b"abcxxx");
    }
    #[test]
    fn png_up_predictor() {
        let p = PredictorParams { predictor: 12, colors: 1, bpc: 8, columns: 3, early_change: 1 };
        let data = vec![2, 1, 2, 3, 2, 1, 1, 1];
        assert_eq!(apply_predictor(data, &p), vec![1, 2, 3, 2, 3, 4]);
    }
    #[test]
    fn lzw_basic() {
        // "-----A---B" encoded per PDF spec example: 80 0B 60 50 22 0C 0C 85 01
        let enc = [0x80, 0x0B, 0x60, 0x50, 0x22, 0x0C, 0x0C, 0x85, 0x01];
        assert_eq!(lzw_decode(&enc, true), b"-----A---B");
    }
}
