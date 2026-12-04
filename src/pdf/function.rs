//! PDF functions: type 0 (sampled), 2 (exponential), 3 (stitching), 4 (PostScript calculator).

use super::document::Document;
use super::object::{Lexer, Obj, Token};

#[derive(Debug)]
pub enum Function {
    Sampled { domain: Vec<[f32; 2]>, range: Vec<[f32; 2]>, size: Vec<usize>, encode: Vec<[f32; 2]>, decode: Vec<[f32; 2]>, samples: Vec<f32>, n_out: usize },
    Exponential { domain: [f32; 2], range: Vec<[f32; 2]>, c0: Vec<f32>, c1: Vec<f32>, n: f32 },
    Stitching { domain: [f32; 2], range: Vec<[f32; 2]>, funcs: Vec<Function>, bounds: Vec<f32>, encode: Vec<[f32; 2]> },
    PostScript { domain: Vec<[f32; 2]>, range: Vec<[f32; 2]>, code: Vec<PsOp> },
    /// An array of single-output functions.
    Multi(Vec<Function>),
    Identity,
}

#[derive(Debug, Clone)]
pub enum PsOp {
    Num(f32),
    Op(&'static str),
    If(Vec<PsOp>),
    IfElse(Vec<PsOp>, Vec<PsOp>),
}

fn pairs(v: Option<Vec<f64>>) -> Vec<[f32; 2]> {
    v.map(|v| v.chunks_exact(2).map(|c| [c[0] as f32, c[1] as f32]).collect()).unwrap_or_default()
}

const PS_OPS: &[&str] = &[
    "abs", "add", "and", "atan", "bitshift", "ceiling", "copy", "cos", "cvi", "cvr", "div", "dup", "eq", "exch", "exp", "false", "floor", "ge", "gt", "idiv", "index", "le", "ln", "log", "lt", "mod",
    "mul", "ne", "neg", "not", "or", "pop", "roll", "round", "sin", "sqrt", "sub", "true", "truncate", "xor",
];

fn parse_ps_block(lx: &mut Lexer, depth: u32) -> Vec<PsOp> {
    let mut out = Vec::new();
    if depth > 32 {
        return out;
    }
    let mut pending: Vec<Vec<PsOp>> = Vec::new();
    loop {
        match lx.next() {
            Token::Eof => break,
            Token::Int(i) => out.push(PsOp::Num(i as f32)),
            Token::Real(r) => out.push(PsOp::Num(r as f32)),
            Token::Keyword(k) => match &k[..] {
                b"{" => pending.push(parse_ps_block(lx, depth + 1)),
                b"}" => break,
                b"if" => {
                    if let Some(b) = pending.pop() {
                        out.push(PsOp::If(b));
                    }
                    pending.clear();
                }
                b"ifelse" => {
                    if pending.len() >= 2 {
                        let b2 = pending.pop().unwrap();
                        let b1 = pending.pop().unwrap();
                        out.push(PsOp::IfElse(b1, b2));
                    }
                    pending.clear();
                }
                other => {
                    if let Some(name) = PS_OPS.iter().find(|n| n.as_bytes() == other) {
                        out.push(PsOp::Op(name));
                    }
                }
            },
            _ => {}
        }
    }
    out
}

fn ps_exec(code: &[PsOp], st: &mut Vec<f32>) {
    for op in code {
        match op {
            PsOp::Num(n) => st.push(*n),
            PsOp::If(b) => {
                if st.pop().unwrap_or(0.0) != 0.0 {
                    ps_exec(b, st);
                }
            }
            PsOp::IfElse(a, b) => {
                if st.pop().unwrap_or(0.0) != 0.0 {
                    ps_exec(a, st);
                } else {
                    ps_exec(b, st);
                }
            }
            PsOp::Op(name) => {
                let pop = |st: &mut Vec<f32>| st.pop().unwrap_or(0.0);
                let b2f = |b: bool| if b { 1.0 } else { 0.0 };
                match *name {
                    "abs" => {
                        let a = pop(st);
                        st.push(a.abs())
                    }
                    "add" => {
                        let b = pop(st);
                        let a = pop(st);
                        st.push(a + b)
                    }
                    "sub" => {
                        let b = pop(st);
                        let a = pop(st);
                        st.push(a - b)
                    }
                    "mul" => {
                        let b = pop(st);
                        let a = pop(st);
                        st.push(a * b)
                    }
                    "div" => {
                        let b = pop(st);
                        let a = pop(st);
                        st.push(if b != 0.0 { a / b } else { 0.0 })
                    }
                    "idiv" => {
                        let b = pop(st) as i64;
                        let a = pop(st) as i64;
                        st.push(if b != 0 { (a / b) as f32 } else { 0.0 })
                    }
                    "mod" => {
                        let b = pop(st) as i64;
                        let a = pop(st) as i64;
                        st.push(if b != 0 { (a % b) as f32 } else { 0.0 })
                    }
                    "neg" => {
                        let a = pop(st);
                        st.push(-a)
                    }
                    "ceiling" => {
                        let a = pop(st);
                        st.push(a.ceil())
                    }
                    "floor" => {
                        let a = pop(st);
                        st.push(a.floor())
                    }
                    "round" => {
                        let a = pop(st);
                        st.push((a + 0.5).floor())
                    }
                    "truncate" | "cvi" => {
                        let a = pop(st);
                        st.push(a.trunc())
                    }
                    "cvr" => {}
                    "sqrt" => {
                        let a = pop(st);
                        st.push(a.max(0.0).sqrt())
                    }
                    "sin" => {
                        let a = pop(st);
                        st.push(a.to_radians().sin())
                    }
                    "cos" => {
                        let a = pop(st);
                        st.push(a.to_radians().cos())
                    }
                    "atan" => {
                        let den = pop(st);
                        let num = pop(st);
                        let mut d = num.atan2(den).to_degrees();
                        if d < 0.0 {
                            d += 360.0;
                        }
                        st.push(d)
                    }
                    "exp" => {
                        let e = pop(st);
                        let b = pop(st);
                        st.push(b.powf(e))
                    }
                    "ln" => {
                        let a = pop(st);
                        st.push(a.max(1e-30).ln())
                    }
                    "log" => {
                        let a = pop(st);
                        st.push(a.max(1e-30).log10())
                    }
                    "eq" => {
                        let b = pop(st);
                        let a = pop(st);
                        st.push(b2f(a == b))
                    }
                    "ne" => {
                        let b = pop(st);
                        let a = pop(st);
                        st.push(b2f(a != b))
                    }
                    "gt" => {
                        let b = pop(st);
                        let a = pop(st);
                        st.push(b2f(a > b))
                    }
                    "ge" => {
                        let b = pop(st);
                        let a = pop(st);
                        st.push(b2f(a >= b))
                    }
                    "lt" => {
                        let b = pop(st);
                        let a = pop(st);
                        st.push(b2f(a < b))
                    }
                    "le" => {
                        let b = pop(st);
                        let a = pop(st);
                        st.push(b2f(a <= b))
                    }
                    "and" => {
                        let b = pop(st) as i64;
                        let a = pop(st) as i64;
                        st.push((a & b) as f32)
                    }
                    "or" => {
                        let b = pop(st) as i64;
                        let a = pop(st) as i64;
                        st.push((a | b) as f32)
                    }
                    "xor" => {
                        let b = pop(st) as i64;
                        let a = pop(st) as i64;
                        st.push((a ^ b) as f32)
                    }
                    "not" => {
                        let a = pop(st);
                        st.push(b2f(a == 0.0))
                    }
                    "bitshift" => {
                        let s = pop(st) as i64;
                        let a = pop(st) as i64;
                        st.push(if s >= 0 { a.wrapping_shl(s as u32) } else { a >> (-s).min(63) } as f32)
                    }
                    "true" => st.push(1.0),
                    "false" => st.push(0.0),
                    "pop" => {
                        pop(st);
                    }
                    "exch" => {
                        let n = st.len();
                        if n >= 2 {
                            st.swap(n - 1, n - 2);
                        }
                    }
                    "dup" => {
                        if let Some(&a) = st.last() {
                            st.push(a);
                        }
                    }
                    "copy" => {
                        let n = pop(st).max(0.0) as usize;
                        let len = st.len();
                        if n <= len {
                            st.extend_from_within(len - n..);
                        }
                    }
                    "index" => {
                        let n = pop(st).max(0.0) as usize;
                        let len = st.len();
                        if n < len {
                            st.push(st[len - 1 - n]);
                        }
                    }
                    "roll" => {
                        let j = pop(st) as i64;
                        let n = pop(st).max(0.0) as usize;
                        let len = st.len();
                        if n > 0 && n <= len {
                            let j = j.rem_euclid(n as i64) as usize;
                            st[len - n..].rotate_right(j);
                        }
                    }
                    _ => {}
                }
            }
        }
        if st.len() > 512 {
            st.truncate(512);
        }
    }
}

impl Function {
    pub fn parse(doc: &Document, obj: &Obj) -> Option<Function> {
        Self::parse_depth(doc, obj, 0)
    }

    fn parse_depth(doc: &Document, obj: &Obj, depth: u32) -> Option<Function> {
        if depth > 8 {
            return None;
        }
        let obj = doc.resolve(obj);
        if let Obj::Array(a) = &obj {
            let fs: Vec<Function> = a.iter().filter_map(|o| Self::parse_depth(doc, o, depth + 1)).collect();
            return if fs.is_empty() { None } else { Some(Function::Multi(fs)) };
        }
        if obj.as_name() == Some("Identity") {
            return Some(Function::Identity);
        }
        let d = obj.as_dict()?;
        let domain = pairs(doc.get_nums(d, "Domain"));
        let range = pairs(doc.get_nums(d, "Range"));
        match doc.get_int(d, "FunctionType")? {
            0 => {
                let s = obj.as_stream()?;
                let size: Vec<usize> = doc.get_nums(d, "Size")?.iter().map(|v| (*v as usize).max(1)).collect();
                let bps = doc.get_int(d, "BitsPerSample").unwrap_or(8) as u32;
                let n_out = range.len().max(1);
                let m = size.len();
                let mut encode = pairs(doc.get_nums(d, "Encode"));
                if encode.len() < m {
                    encode = size.iter().map(|s| [0.0, (*s - 1) as f32]).collect();
                }
                let mut decode = pairs(doc.get_nums(d, "Decode"));
                if decode.len() < n_out {
                    decode = range.clone();
                }
                let bytes = doc.stream_bytes(s);
                let total: usize = size.iter().product::<usize>() * n_out;
                let mut samples = Vec::with_capacity(total);
                let maxv = ((1u64 << bps.min(32)) - 1) as f32;
                let mut bitpos = 0usize;
                for _ in 0..total {
                    let mut v: u64 = 0;
                    for _ in 0..bps {
                        let byte = bytes.get(bitpos / 8).copied().unwrap_or(0);
                        v = (v << 1) | ((byte >> (7 - bitpos % 8)) & 1) as u64;
                        bitpos += 1;
                    }
                    samples.push(v as f32 / maxv);
                }
                Some(Function::Sampled { domain, range, size, encode, decode, samples, n_out })
            }
            2 => {
                let c0: Vec<f32> = doc.get_nums(d, "C0").map(|v| v.iter().map(|x| *x as f32).collect()).unwrap_or_else(|| vec![0.0]);
                let c1: Vec<f32> = doc.get_nums(d, "C1").map(|v| v.iter().map(|x| *x as f32).collect()).unwrap_or_else(|| vec![1.0]);
                let n = doc.get_num(d, "N").unwrap_or(1.0) as f32;
                Some(Function::Exponential { domain: domain.first().copied().unwrap_or([0.0, 1.0]), range, c0, c1, n })
            }
            3 => {
                let fa = doc.get(d, "Functions");
                let funcs: Vec<Function> = fa.as_array()?.iter().filter_map(|o| Self::parse_depth(doc, o, depth + 1)).collect();
                let bounds: Vec<f32> = doc.get_nums(d, "Bounds").unwrap_or_default().iter().map(|x| *x as f32).collect();
                let mut encode = pairs(doc.get_nums(d, "Encode"));
                while encode.len() < funcs.len() {
                    encode.push([0.0, 1.0]);
                }
                if funcs.is_empty() {
                    return None;
                }
                Some(Function::Stitching { domain: domain.first().copied().unwrap_or([0.0, 1.0]), range, funcs, bounds, encode })
            }
            4 => {
                let s = obj.as_stream()?;
                let bytes = doc.stream_bytes(s);
                let mut lx = Lexer::new(&bytes, 0);
                // Skip the opening brace.
                loop {
                    match lx.next() {
                        Token::Keyword(k) if k == b"{" => break,
                        Token::Eof => return None,
                        _ => {}
                    }
                }
                let code = parse_ps_block(&mut lx, 0);
                Some(Function::PostScript { domain, range, code })
            }
            _ => None,
        }
    }

    pub fn eval(&self, input: &[f32], out: &mut Vec<f32>) {
        out.clear();
        match self {
            Function::Identity => out.extend_from_slice(input),
            Function::Multi(fs) => {
                let mut tmp = Vec::new();
                for f in fs {
                    f.eval(input, &mut tmp);
                    out.push(tmp.first().copied().unwrap_or(0.0));
                }
            }
            Function::Exponential { domain, range, c0, c1, n } => {
                let x = input.first().copied().unwrap_or(0.0).clamp(domain[0], domain[1]);
                let p = if *n == 1.0 { x } else { x.max(0.0).powf(*n) };
                for i in 0..c0.len() {
                    let c1v = c1.get(i).copied().unwrap_or(1.0);
                    let mut v = c0[i] + p * (c1v - c0[i]);
                    if let Some(r) = range.get(i) {
                        v = v.clamp(r[0], r[1]);
                    }
                    out.push(v);
                }
            }
            Function::Stitching { domain, range, funcs, bounds, encode } => {
                let x = input.first().copied().unwrap_or(0.0).clamp(domain[0], domain[1]);
                let k = funcs.len();
                let mut i = 0;
                while i < k - 1 && i < bounds.len() && x >= bounds[i] {
                    i += 1;
                }
                let lo = if i == 0 { domain[0] } else { bounds[i - 1] };
                let hi = if i < bounds.len() { bounds[i] } else { domain[1] };
                let e = encode[i];
                let t = if hi > lo { e[0] + (x - lo) / (hi - lo) * (e[1] - e[0]) } else { e[0] };
                funcs[i].eval(&[t], out);
                for (v, r) in out.iter_mut().zip(range.iter()) {
                    *v = v.clamp(r[0], r[1]);
                }
            }
            Function::PostScript { domain, range, code } => {
                let mut st: Vec<f32> = Vec::with_capacity(16);
                for (i, v) in input.iter().enumerate() {
                    let d = domain.get(i).copied().unwrap_or([0.0, 1.0]);
                    st.push(v.clamp(d[0], d[1]));
                }
                ps_exec(code, &mut st);
                let n = range.len();
                let skip = st.len().saturating_sub(n);
                for (i, r) in range.iter().enumerate() {
                    let v = st.get(skip + i).copied().unwrap_or(0.0);
                    out.push(v.clamp(r[0], r[1]));
                }
            }
            Function::Sampled { domain, range, size, encode, decode, samples, n_out } => {
                let m = size.len().min(8);
                let mut idx0 = [0usize; 8];
                let mut frac = [0f32; 8];
                for i in 0..m {
                    let d = domain.get(i).copied().unwrap_or([0.0, 1.0]);
                    let x = input.get(i).copied().unwrap_or(0.0).clamp(d[0], d[1]);
                    let e = encode[i];
                    let mut t = if d[1] > d[0] { e[0] + (x - d[0]) / (d[1] - d[0]) * (e[1] - e[0]) } else { e[0] };
                    t = t.clamp(0.0, (size[i] - 1) as f32);
                    let i0 = (t.floor() as usize).min(size[i].saturating_sub(2).max(0));
                    idx0[i] = if size[i] == 1 { 0 } else { i0 };
                    frac[i] = if size[i] == 1 { 0.0 } else { t - i0 as f32 };
                }
                for o in 0..*n_out {
                    let mut acc = 0.0f32;
                    for corner in 0..(1usize << m) {
                        let mut w = 1.0f32;
                        let mut index = 0usize;
                        let mut stride = 1usize;
                        for i in 0..m {
                            let bit = (corner >> i) & 1;
                            w *= if bit == 1 { frac[i] } else { 1.0 - frac[i] };
                            index += (idx0[i] + bit).min(size[i] - 1) * stride;
                            stride *= size[i];
                        }
                        if w != 0.0 {
                            acc += w * samples.get(index * n_out + o).copied().unwrap_or(0.0);
                        }
                    }
                    let dc = decode.get(o).copied().unwrap_or([0.0, 1.0]);
                    let mut v = dc[0] + acc * (dc[1] - dc[0]);
                    if let Some(r) = range.get(o) {
                        v = v.clamp(r[0], r[1]);
                    }
                    out.push(v);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn postscript_calculator() {
        let src = b"{ dup 0.5 gt { 1 exch sub } { 2 mul } ifelse exch }";
        let mut lx = Lexer::new(src, 0);
        lx.next();
        let code = parse_ps_block(&mut lx, 0);
        let f = Function::PostScript { domain: vec![[0.0, 1.0], [0.0, 1.0]], range: vec![[0.0, 2.0], [0.0, 2.0]], code };
        let mut out = Vec::new();
        f.eval(&[0.1, 0.75], &mut out);
        // 0.1 0.75 -> (0.75 > 0.5) -> 0.1 0.25 -> exch -> 0.25 0.1
        assert_eq!(out.len(), 2);
        assert!((out[0] - 0.25).abs() < 1e-6 && (out[1] - 0.1).abs() < 1e-6, "{out:?}");
    }

    #[test]
    fn exponential() {
        let f = Function::Exponential { domain: [0.0, 1.0], range: vec![], c0: vec![0.0, 1.0], c1: vec![1.0, 0.0], n: 1.0 };
        let mut out = Vec::new();
        f.eval(&[0.25], &mut out);
        assert_eq!(out, vec![0.25, 0.75]);
    }
}
