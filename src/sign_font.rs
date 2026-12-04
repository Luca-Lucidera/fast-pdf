//! Single-stroke vector fonts for typed signatures ("Digita").
//!
//! Two styles are available: **Corsivo** (a slanted, joined calligraphic hand) and
//! **Stampatello** (a clean upright editorial sans). Both are pure pen paths: a glyph is a list
//! of polylines, so typed signatures stay vector all the way down to the PDF content stream.
//!
//! The glyph data are the Hershey *Script Simplex* and *Roman Simplex* stroke fonts in the
//! compact `.jhf` encoding (each coordinate is one ASCII character, offset from `R`).
//!
//! Acknowledgements required by the Hershey distribution terms:
//! - The Hershey Fonts were originally created by Dr. A. V. Hershey while working at the
//!   U. S. National Bureau of Standards.
//! - The format of the font data was originally created by James Hurt, Cognition, Inc.,
//!   900 Technology Park Drive, Billerica, MA 01821 (mit-eddie!ci-dandelion!hurt).
//!
//! Accented Latin letters are not part of the Hershey set: they are composed here from the
//! base glyph plus a pen-drawn accent.

/// A point in font units (y grows downwards).
pub type Pt = (f32, f32);

/// Y of the baseline, in font units.
pub const BASELINE: f32 = 9.0;
/// Y of the top of capital letters, in font units.
pub const CAP_TOP: f32 = -12.0;
/// Height of a capital letter, in font units.
pub const CAP_HEIGHT: f32 = BASELINE - CAP_TOP;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum TypedStyle {
    /// Slanted calligraphic handwriting.
    Corsivo,
    /// Clean upright editorial capitals and lowercase.
    Stampatello,
}

impl TypedStyle {
    pub const ALL: [TypedStyle; 2] = [TypedStyle::Corsivo, TypedStyle::Stampatello];

    pub fn label(self) -> &'static str {
        match self {
            TypedStyle::Corsivo => "Corsivo",
            TypedStyle::Stampatello => "Stampatello",
        }
    }

    /// Pen diameter that suits the style, in font units.
    pub fn pen_width(self) -> f32 {
        match self {
            TypedStyle::Corsivo => 1.05,
            TypedStyle::Stampatello => 1.2,
        }
    }

    fn table(self) -> &'static [&'static str; 96] {
        match self {
            TypedStyle::Corsivo => &SCRIPT_SIMPLEX,
            TypedStyle::Stampatello => &ROMAN_SIMPLEX,
        }
    }

    /// Top of lowercase letters without ascenders, in font units.
    fn x_top(self) -> f32 {
        match self {
            TypedStyle::Corsivo => 0.0,
            TypedStyle::Stampatello => -5.0,
        }
    }
}

/// Pen paths of a line of text, in font units, starting at x = 0.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TextLayout {
    /// Polylines; a single-point polyline is a dot.
    pub strokes: Vec<Vec<Pt>>,
    /// Total advance width.
    pub advance: f32,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Accent {
    Grave,
    Acute,
    Circumflex,
    Diaeresis,
    Tilde,
    Cedilla,
}

struct Glyph {
    left: f32,
    right: f32,
    strokes: Vec<Vec<Pt>>,
}

fn decode(body: &str) -> Glyph {
    let b = body.as_bytes();
    let coord = |c: u8| c as f32 - b'R' as f32;
    let mut g = Glyph { left: 0.0, right: 0.0, strokes: Vec::new() };
    if b.len() < 2 {
        return g;
    }
    g.left = coord(b[0]);
    g.right = coord(b[1]);
    let mut cur: Vec<Pt> = Vec::new();
    for pair in b[2..].chunks_exact(2) {
        if pair[0] == b' ' && pair[1] == b'R' {
            if !cur.is_empty() {
                g.strokes.push(std::mem::take(&mut cur));
            }
        } else {
            cur.push((coord(pair[0]), coord(pair[1])));
        }
    }
    if !cur.is_empty() {
        g.strokes.push(cur);
    }
    g
}

fn ascii_glyph(style: TypedStyle, ch: char) -> Option<Glyph> {
    let code = ch as u32;
    if !(32..127).contains(&code) {
        return None;
    }
    Some(decode(style.table()[(code - 32) as usize]))
}

/// Splits a character into the ASCII glyph that carries it and an optional accent.
fn decompose(ch: char) -> Option<(char, Option<Accent>)> {
    use Accent::*;
    let r = match ch {
        ' '..='~' => (ch, None),
        '\u{00A0}' => (' ', None),
        '\u{2018}' | '\u{2019}' | '\u{02BC}' | '\u{00B4}' => ('\'', None),
        '\u{201C}' | '\u{201D}' => ('"', None),
        '\u{2010}'..='\u{2015}' => ('-', None),
        'à' => ('a', Some(Grave)),
        'á' => ('a', Some(Acute)),
        'â' => ('a', Some(Circumflex)),
        'ä' => ('a', Some(Diaeresis)),
        'ã' => ('a', Some(Tilde)),
        'è' => ('e', Some(Grave)),
        'é' => ('e', Some(Acute)),
        'ê' => ('e', Some(Circumflex)),
        'ë' => ('e', Some(Diaeresis)),
        'ì' => ('i', Some(Grave)),
        'í' => ('i', Some(Acute)),
        'î' => ('i', Some(Circumflex)),
        'ï' => ('i', Some(Diaeresis)),
        'ò' => ('o', Some(Grave)),
        'ó' => ('o', Some(Acute)),
        'ô' => ('o', Some(Circumflex)),
        'ö' => ('o', Some(Diaeresis)),
        'õ' => ('o', Some(Tilde)),
        'ù' => ('u', Some(Grave)),
        'ú' => ('u', Some(Acute)),
        'û' => ('u', Some(Circumflex)),
        'ü' => ('u', Some(Diaeresis)),
        'ñ' => ('n', Some(Tilde)),
        'ç' => ('c', Some(Cedilla)),
        'À' => ('A', Some(Grave)),
        'Á' => ('A', Some(Acute)),
        'Â' => ('A', Some(Circumflex)),
        'Ä' => ('A', Some(Diaeresis)),
        'Ã' => ('A', Some(Tilde)),
        'È' => ('E', Some(Grave)),
        'É' => ('E', Some(Acute)),
        'Ê' => ('E', Some(Circumflex)),
        'Ë' => ('E', Some(Diaeresis)),
        'Ì' => ('I', Some(Grave)),
        'Í' => ('I', Some(Acute)),
        'Î' => ('I', Some(Circumflex)),
        'Ï' => ('I', Some(Diaeresis)),
        'Ò' => ('O', Some(Grave)),
        'Ó' => ('O', Some(Acute)),
        'Ô' => ('O', Some(Circumflex)),
        'Ö' => ('O', Some(Diaeresis)),
        'Õ' => ('O', Some(Tilde)),
        'Ù' => ('U', Some(Grave)),
        'Ú' => ('U', Some(Acute)),
        'Û' => ('U', Some(Circumflex)),
        'Ü' => ('U', Some(Diaeresis)),
        'Ñ' => ('N', Some(Tilde)),
        'Ç' => ('C', Some(Cedilla)),
        _ => return None,
    };
    Some(r)
}

/// Whether `ch` can be drawn by the stroke fonts.
pub fn is_supported(ch: char) -> bool {
    decompose(ch).is_some()
}

/// Pen strokes of an accent sitting above (or, for the cedilla, below) a glyph.
/// `ax` is the horizontal anchor and `top` the highest point of the base glyph.
fn accent_strokes(accent: Accent, ax: f32, top: f32) -> Vec<Vec<Pt>> {
    let y = top - 2.4;
    match accent {
        Accent::Grave => vec![vec![(ax - 2.4, y - 4.2), (ax + 1.0, y)]],
        Accent::Acute => vec![vec![(ax - 1.0, y), (ax + 2.4, y - 4.2)]],
        Accent::Circumflex => vec![vec![(ax - 3.0, y), (ax, y - 3.6), (ax + 3.0, y)]],
        Accent::Diaeresis => vec![vec![(ax - 2.6, y - 1.6)], vec![(ax + 2.6, y - 1.6)]],
        Accent::Tilde => vec![vec![(ax - 4.0, y - 0.8), (ax - 2.0, y - 2.8), (ax, y - 1.8), (ax + 2.0, y - 0.8), (ax + 4.0, y - 2.8)]],
        Accent::Cedilla => vec![vec![(ax, BASELINE), (ax - 0.4, BASELINE + 2.2), (ax + 1.4, BASELINE + 3.0), (ax + 1.2, BASELINE + 4.8), (ax - 1.6, BASELINE + 5.4)]],
    }
}

fn glyph_for(style: TypedStyle, ch: char) -> Option<Glyph> {
    let (base, accent) = decompose(ch)?;
    let mut g = ascii_glyph(style, base)?;
    let Some(accent) = accent else { return Some(g) };
    if base == 'i' && accent != Accent::Cedilla {
        // Dotless i: the accent replaces the dot.
        let limit = style.x_top() - 1.0;
        g.strokes.retain(|s| s.iter().any(|p| p.1 >= limit));
    }
    let top = g.strokes.iter().flatten().map(|p| p.1).fold(f32::MAX, f32::min);
    let top = if top == f32::MAX { style.x_top() } else { top };
    // Anchor on the horizontal centre of the upper part of the letter, so slanted
    // glyphs carry their accent where the stroke actually ends.
    let band: Vec<f32> = g.strokes.iter().flatten().filter(|p| p.1 <= top + 3.5).map(|p| p.0).collect();
    let ax = if accent == Accent::Cedilla {
        let low: Vec<f32> = g.strokes.iter().flatten().filter(|p| p.1 >= BASELINE - 1.5).map(|p| p.0).collect();
        if low.is_empty() { (g.left + g.right) * 0.5 } else { (low.iter().copied().fold(f32::MAX, f32::min) + low.iter().copied().fold(f32::MIN, f32::max)) * 0.5 }
    } else if band.is_empty() {
        (g.left + g.right) * 0.5
    } else {
        (band.iter().copied().fold(f32::MAX, f32::min) + band.iter().copied().fold(f32::MIN, f32::max)) * 0.5
    };
    let lean = if style == TypedStyle::Corsivo && accent != Accent::Cedilla { 1.2 } else { 0.0 };
    g.strokes.extend(accent_strokes(accent, ax + lean, top));
    Some(g)
}

/// Lays out one line of text. Unsupported characters are skipped.
pub fn layout_text(text: &str, style: TypedStyle) -> TextLayout {
    let mut out = TextLayout::default();
    let mut pen = 0.0f32;
    for ch in text.chars() {
        let Some(g) = glyph_for(style, ch) else { continue };
        for s in g.strokes {
            out.strokes.push(s.into_iter().map(|(x, y)| (pen + x - g.left, y)).collect());
        }
        pen += g.right - g.left;
    }
    out.advance = pen;
    out
}

/// Hershey Script Simplex, ASCII 32..=127 (`.jhf` bodies: bearings pair, then vertex pairs).
#[rustfmt::skip]
const SCRIPT_SIMPLEX: [&str; 96] = [
    r#"JZ"#, // space
    r#"MXUFTGRS RUGRS RUFVGRS RPYOZP[QZPY"#, // !
    r#"I[PFNM RQFNM RYFWM RZFWM"#, // "
    r#"H]SBLb RYBRb RLOZO RKUYU"#, // #
    r#"H]TBL_ RYBQ_ RZJYKZL[K[JZHYGVFRFOGMIMKNMONVRXT RMKOMVQWRXTXWWYVZS[O[LZKYJWJVKULVKW"#, // $
    r#"F^[FI[ RNFPHPJOLMMKMIKIIJGLFNFPGSHVHYG[F RWTUUTWTYV[X[ZZ[X[VYTWT"#, // %
    r#"E_\N[O\P]O]N\M[MYNWPRXPZN[K[HZGXGVHTISKRPPROTMUKUITGRFPGOIOLPRQUSXUZW[Y[ZYZX RK[IZHXHVITJSPP ROLPQQTSWUYWZYZZY"#, // &
    r#"MXUHTGUFVGVHUJSL"#, // '
    r#"KZZBVESHQKOONTNXO]P`Qb RVESIQMPPOUOZP_Qb"#, // (
    r#"JYSBTDUGVLVPUUSYQ\N_Jb RSBTEUJUOTTSWQ[N_"#, // )
    r#"J[TFTR ROIYO RYIOO"#, // *
    r#"E_RIR[ RIR[R"#, // +
    r#"MXP[OZPYQZQ[P]N_"#, // ,
    r#"E_IR[R"#, // -
    r#"MWRYQZR[SZRY"#, // .
    r#"G]_BEb"#, // /
    r#"H]TFQGOIMLLOKSKVLYMZO[Q[TZVXXUYRZNZKYHXGVFTF RTFRGPINLMOLSLVMYO[ RQ[SZUXWUXRYNYKXHVF"#, // 0
    r#"H]TJO[ RVFP[ RVFSIPKNL RUIQKNL"#, // 1
    r#"H]OJPKOLNKNJOHPGSFVFYGZIZKYMWOTQPSMUKWI[ RVFXGYIYKXMVOPS RJYKXMXRZUZWYXW RMXR[U[WZXW"#, // 2
    r#"H]OJPKOLNKNJOHPGSFVFYGZIZKYMVOSP RVFXGYIYKXMVO RQPSPVQWRXTXWWYVZS[O[LZKYJWJVKULVKW RSPUQVRWTWWVYUZS["#, // 3
    r#"H]XGR[ RYFS[ RYFJUZU"#, // 4
    r#"H]QFLP RQF[F RQGVG[F RLPMOPNSNVOWPXRXUWXUZR[O[LZKYJWJVKULVKW RSNUOVPWRWUVXTZR["#, // 5
    r#"H]YIXJYKZJZIYGWFTFQGOIMLLOKSKWLYMZO[R[UZWXXVXSWQVPTOQOOPMRLT RTFRGPINLMOLSLXMZ RR[TZVXWVWRVP"#, // 6
    r#"H]NFLL R[FZIXLSRQUPWO[ RXLRRPUOWN[ RMIPFRFWI RNHPGRGWIYIZH[F"#, // 7
    r#"H]SFPGOHNJNMOOQPTPXOYNZLZIYGVFSF RSFQGPHOJOMPOQP RTPWOXNYLYIXGVF RQPMQKSJUJXKZN[R[VZWYXWXTWRVQTP RQPNQLSKUKXLZN[ RR[UZVYWWWSVQ"#, // 8
    r#"H]YMXOVQTRQROQNPMNMKNIPGSFVFXGYHZJZNYRXUVXTZQ[N[LZKXKWLVMWLX ROQNONKOIQGSF RXGYIYNXRWUUXSZQ["#, // 9
    r#"MXSMRNSOTNSM RPYOZP[QZ"#, // :
    r#"MXSMRNSOTNSM RP[OZPYQZQ[P]N_"#, // ;
    r#"F^ZIJRZ["#, // <
    r#"E_IO[O RIU[U"#, // =
    r#"F^JIZRJ["#, // >
    r#"H]OJPKOLNKNJOHPGSFWFZG[I[KZMYNSPQQQSRTTT RWFYGZIZKYMXNVO RPYOZP[QZPY"#, // ?
    r#"E`WNVLTKQKOLNMMPMSNUPVSVUUVS RQKOMNPNSOUPV RWKVSVUXVZV\T]Q]O\L[JYHWGTFQFNGLHJJILHOHRIUJWLYNZQ[T[WZYYZX RXKWSWUXV"#, // @
    r#"G[G[IZLWOSSLVFV[UXSUQSNQLQKRKTLVNXQZT[Y["#, // A
    r#"F]SHTITLSPRSQUOXMZK[J[IZIWJRKOLMNJPHRGUFXFZG[I[KZMYNWOTP RSPTPWQXRYTYWXYWZU[R[PZOX"#, // B
    r#"H\TLTMUNWNYMZKZIYGWFTFQGOIMLLNKRKVLYMZO[Q[TZVXWV"#, // C
    r#"G^TFRGQIPMOSNVMXKZI[G[FZFXGWIWKXMZP[S[VZXXZT[O[KZHYGWFTFRHRJSMUPWRZT\U"#, // D
    r#"H\VJVKWLYLZKZIYGVFRFOGNINLONPOSPPPMQLRKTKWLYMZP[S[VZXXYV"#, // E
    r#"H\RLPLNKMINGQFTFXG[G]F RXGVNTTRXPZN[L[JZIXIVJULUNV RQPZP"#, // F
    r#"G^G[IZMVPQQNRJRGQFPFOGNINLONQOUOXNYMZKZQYVXXVZS[O[LZJXIVIT"#, // G
    r#"F^MMKLJJJIKGMFNFPGQIQKPONULYJ[H[GZGX RMRVOXN[L]J^H^G]F\FZHXLVRUWUZV[W[YZZY\V"#, // H
    r#"IZWVUTSQROQLQIRGSFUFVGWIWLVQTVSXQZO[M[KZJXJVKUMUOV"#, // I
    r#"JYT^R[PVOPOJPGRFTFUGVJVMURR[PaOdNfLgKfKdLaN^P\SZWX"#, // J
    r#"F^MMKLJJJIKGMFNFPGQIQKPONULYJ[H[GZGX R^I^G]F\FZGXIVLTNROPO RROSQSXTZU[V[XZYY[V"#, // K
    r#"I\MRORSQVOXMYKYHXFVFUGTISNRSQVPXNZL[J[IZIXJWLWNXQZT[V[YZ[X"#, // L
    r#"@aEMCLBJBICGEFFFHGIIIKHPGTE[ RGTJLLHMGOFPFRGSISKRPQTO[ RQTTLVHWGYFZF\G]I]K\PZWZZ[[\[^Z_YaV"#, // M
    r#"E]JMHLGJGIHGJFKFMGNINKMPLTJ[ RLTOLQHRGTFVFXGYIYKXPVWVZW[X[ZZ[Y]V"#, // N
    r#"H]TFQGOIMLLNKRKVLYMZO[Q[TZVXXUYSZOZKYHXGVFTFRHRKSNUQWSZU\V"#, // O
    r#"F_SHTITLSPRSQUOXMZK[J[IZIWJRKOLMNJPHRGUFZF\G]H^J^M]O\PZQWQUPTO"#, // P
    r#"H^ULTNSOQPOPNNNLOIQGTFWFYGZIZMYPWSSWPYNZK[I[HZHXIWKWMXPZS[V[YZ[X"#, // Q
    r#"F_SHTITLSPRSQUOXMZK[J[IZIWJRKOLMNJPHRGUFYF[G\H]J]M\O[PYQVQSPTQUSUXVZX[ZZ[Y]V"#, // R
    r#"H\H[JZLXOTQQSMTJTGSFRFQGPIPKQMSOVQXSYUYWXYWZT[P[MZKXJVJT"#, // S
    r#"H[RLPLNKMINGQFTFXG[G]F RXGVNTTRXPZN[L[JZIXIVJULUNV"#, // T
    r#"E]JMHLGJGIHGJFKFMGNINKMOLRKVKXLZN[P[RZSYUUXMZF RXMWQVWVZW[X[ZZ[Y]V"#, // U
    r#"F]KMILHJHIIGKFLFNGOIOKNOMRLVLYM[O[QZTWVTXPYMZIZGYFXFWGVIVKWNYP[Q"#, // V
    r#"C_HMFLEJEIFGHFIFKGLILLK[ RUFK[ RUFS[ RaF_G\JYNVTS["#, // W
    r#"F^NLLLKKKILGNFPFRGSISLQUQXRZT[V[XZYXYVXUVU R]I]G\FZFXGVITLPUNXLZJ[H[GZGX"#, // X
    r#"F]KMILHJHIIGKFLFNGOIOKNOMRLVLXMZN[P[RZTXVUWSYM R[FYMVWT]RbPfNgMfMdNaP^S[VY[V"#, // Y
    r#"H]ULTNSOQPOPNNNLOIQGTFWFYGZIZMYPWTTWPZN[K[JZJXKWNWPXQYR[R^QaPcNfLgKfKdLaN^Q[TYZV"#, // Z
    r#"KYOBOb RPBPb ROBVB RObVb"#, // [
    r#"KYKFY^"#, // backslash
    r#"KYTBTb RUBUb RNBUB RNbUb"#, // ]
    r#"JZPLRITL RMORJWO RRJR["#, // ^
    r#"JZJ]Z]"#, // _
    r#"MXVFTHSJSKTLUKTJ"#, // `
    r#"L\UUTSRRPRNSMTLVLXMZO[Q[SZTXVRUWUZV[W[YZZY\V"#, // a
    r#"M[MVOSRNSLTITGSFQGPIOMNTNZO[P[RZTXUUURVVWWYW[V"#, // b
    r#"MXTTTSSRQROSNTMVMXNZP[S[VYXV"#, // c
    r#"L\UUTSRRPRNSMTLVLXMZO[Q[SZTXZF RVRUWUZV[W[YZZY\V"#, // d
    r#"NXOYQXRWSUSSRRQROSNUNXOZQ[S[UZVYXV"#, // e
    r#"OWOVSQUNVLWIWGVFTGSIQQNZKaJdJfKgMfNcOZP[R[TZUYWV"#, // f
    r#"L[UUTSRRPRNSMTLVLXMZO[Q[SZTY RVRTYPdOfMgLfLdMaP^S\U[XY[V"#, // g
    r#"M\MVOSRNSLTITGSFQGPIOMNSM[ RM[NXOVQSSRURVSVUUXUZV[W[YZZY\V"#, // h
    r#"PWSMSNTNTMSM RPVRRPXPZQ[R[TZUYWV"#, // i
    r#"PWSMSNTNTMSM RPVRRLdKfIgHfHdIaL^O\Q[TYWV"#, // j
    r#"M[MVOSRNSLTITGSFQGPIOMNSM[ RM[NXOVQSSRURVSVUTVQV RQVSWTZU[V[XZYY[V"#, // k
    r#"OWOVQSTNULVIVGUFSGRIQMPTPZQ[R[TZUYWV"#, // l
    r#"E^EVGSIRJSJTIXH[ RIXJVLSNRPRQSQTPXO[ RPXQVSSURWRXSXUWXWZX[Y[[Z\Y^V"#, // m
    r#"J\JVLSNROSOTNXM[ RNXOVQSSRURVSVUUXUZV[W[YZZY\V"#, // n
    r#"LZRRPRNSMTLVLXMZO[Q[SZTYUWUUTSRRQSQURWTXWXYWZV"#, // o
    r#"KZKVMSNQMUGg RMUNSPRRRTSUUUWTYSZQ[ RMZO[R[UZWYZV"#, // p
    r#"L[UUTSRRPRNSMTLVLXMZO[Q[SZ RVRUUSZPaOdOfPgRfScS\U[XY[V"#, // q
    r#"MZMVOSPQPSSSTTTVSYSZT[U[WZXYZV"#, // r
    r#"NYNVPSQQQSSVTXTZR[ RNZP[T[VZWYYV"#, // s
    r#"OXOVQSSO RVFPXPZQ[S[UZVYXV RPNWN"#, // t
    r#"L[LVNRLXLZM[O[QZSXUU RVRTXTZU[V[XZYY[V"#, // u
    r#"L[LVNRMWMZN[O[RZTXUUUR RURVVWWYW[V"#, // v
    r#"I^LRJTIWIYJ[L[NZPX RRRPXPZQ[S[UZWXXUXR RXRYVZW\W^V"#, // w
    r#"JZJVLSNRPRQSQZR[U[XYZV RWSVRTRSSOZN[L[KZ"#, // x
    r#"L[LVNRLXLZM[O[QZSXUU RVRPdOfMgLfLdMaP^S\U[XY[V"#, // y
    r#"LZLVNSPRRRTTTVSXQZN[P\Q^QaPdOfMgLfLdMaP^S\WYZV"#, // z
    r#"KYTBRCQDPFPHQJRKSMSOQQ RRCQEQGRISJTLTNSPORSTTVTXSZR[Q]Q_Ra RQSSUSWRYQZP\P^Q`RaTb"#, // {
    r#"NVRBRb"#, // |
    r#"KYPBRCSDTFTHSJRKQMQOSQ RRCSESGRIQJPLPNQPURQTPVPXQZR[S]S_Ra RSSQUQWRYSZT\T^S`RaPb"#, // }
    r#"F^IUISJPLONOPPTSVTXTZS[Q RISJQLPNPPQTTVUXUZT[Q[O"#, // ~
    r#"KYQFOGNINKOMQNSNUMVKVIUGSFQF"#, // del
];

/// Hershey Roman Simplex, ASCII 32..=127 (`.jhf` bodies: bearings pair, then vertex pairs).
#[rustfmt::skip]
const ROMAN_SIMPLEX: [&str; 96] = [
    r#"JZ"#, // space
    r#"MWRFRT RRYQZR[SZRY"#, // !
    r#"JZNFNM RVFVM"#, // "
    r#"H]SBLb RYBRb RLOZO RKUYU"#, // #
    r#"H\PBP_ RTBT_ RYIWGTFPFMGKIKKLMMNOOUQWRXSYUYXWZT[P[MZKX"#, // $
    r#"F^[FI[ RNFPHPJOLMMKMIKIIJGLFNFPGSHVHYG[F RWTUUTWTYV[X[ZZ[X[VYTWT"#, // %
    r#"E_\O\N[MZMYNXPVUTXRZP[L[JZIYHWHUISJRQNRMSKSIRGPFNGMIMKNNPQUXWZY[[[\Z\Y"#, // &
    r#"MWRHQGRFSGSIRKQL"#, // '
    r#"KYVBTDRGPKOPOTPYR]T`Vb"#, // (
    r#"KYNBPDRGTKUPUTTYR]P`Nb"#, // )
    r#"JZRLRX RMOWU RWOMU"#, // *
    r#"E_RIR[ RIR[R"#, // +
    r#"NVSWRXQWRVSWSYQ["#, // ,
    r#"E_IR[R"#, // -
    r#"NVRVQWRXSWRV"#, // .
    r#"G][BIb"#, // /
    r#"H\QFNGLJKOKRLWNZQ[S[VZXWYRYOXJVGSFQF"#, // 0
    r#"H\NJPISFS["#, // 1
    r#"H\LKLJMHNGPFTFVGWHXJXLWNUQK[Y["#, // 2
    r#"H\MFXFRNUNWOXPYSYUXXVZS[P[MZLYKW"#, // 3
    r#"H\UFKTZT RUFU["#, // 4
    r#"H\WFMFLOMNPMSMVNXPYSYUXXVZS[P[MZLYKW"#, // 5
    r#"H\XIWGTFRFOGMJLOLTMXOZR[S[VZXXYUYTXQVOSNRNOOMQLT"#, // 6
    r#"H\YFO[ RKFYF"#, // 7
    r#"H\PFMGLILKMMONSOVPXRYTYWXYWZT[P[MZLYKWKTLRNPQOUNWMXKXIWGTFPF"#, // 8
    r#"H\XMWPURRSQSNRLPKMKLLINGQFRFUGWIXMXRWWUZR[P[MZLX"#, // 9
    r#"NVROQPRQSPRO RRVQWRXSWRV"#, // :
    r#"NVROQPRQSPRO RSWRXQWRVSWSYQ["#, // ;
    r#"F^ZIJRZ["#, // <
    r#"E_IO[O RIU[U"#, // =
    r#"F^JIZRJ["#, // >
    r#"I[LKLJMHNGPFTFVGWHXJXLWNVORQRT RRYQZR[SZRY"#, // ?
    r#"E`WNVLTKQKOLNMMPMSNUPVSVUUVS RQKOMNPNSOUPV RWKVSVUXVZV\T]Q]O\L[JYHWGTFQFNGLHJJILHOHRIUJWLYNZQ[T[WZYYZX RXKWSWUXV"#, // @
    r#"I[RFJ[ RRFZ[ RMTWT"#, // A
    r#"G\KFK[ RKFTFWGXHYJYLXNWOTP RKPTPWQXRYTYWXYWZT[K["#, // B
    r#"H]ZKYIWGUFQFOGMILKKNKSLVMXOZQ[U[WZYXZV"#, // C
    r#"G\KFK[ RKFRFUGWIXKYNYSXVWXUZR[K["#, // D
    r#"H[LFL[ RLFYF RLPTP RL[Y["#, // E
    r#"HZLFL[ RLFYF RLPTP"#, // F
    r#"H]ZKYIWGUFQFOGMILKKNKSLVMXOZQ[U[WZYXZVZS RUSZS"#, // G
    r#"G]KFK[ RYFY[ RKPYP"#, // H
    r#"NVRFR["#, // I
    r#"JZVFVVUYTZR[P[NZMYLVLT"#, // J
    r#"G\KFK[ RYFKT RPOY["#, // K
    r#"HYLFL[ RL[X["#, // L
    r#"F^JFJ[ RJFR[ RZFR[ RZFZ["#, // M
    r#"G]KFK[ RKFY[ RYFY["#, // N
    r#"G]PFNGLIKKJNJSKVLXNZP[T[VZXXYVZSZNYKXIVGTFPF"#, // O
    r#"G\KFK[ RKFTFWGXHYJYMXOWPTQKQ"#, // P
    r#"G]PFNGLIKKJNJSKVLXNZP[T[VZXXYVZSZNYKXIVGTFPF RSWY]"#, // Q
    r#"G\KFK[ RKFTFWGXHYJYLXNWOTPKP RRPY["#, // R
    r#"H\YIWGTFPFMGKIKKLMMNOOUQWRXSYUYXWZT[P[MZKX"#, // S
    r#"JZRFR[ RKFYF"#, // T
    r#"G]KFKULXNZQ[S[VZXXYUYF"#, // U
    r#"I[JFR[ RZFR["#, // V
    r#"F^HFM[ RRFM[ RRFW[ R\FW["#, // W
    r#"H\KFY[ RYFK["#, // X
    r#"I[JFRPR[ RZFRP"#, // Y
    r#"H\YFK[ RKFYF RK[Y["#, // Z
    r#"KYOBOb RPBPb ROBVB RObVb"#, // [
    r#"KYKFY^"#, // backslash
    r#"KYTBTb RUBUb RNBUB RNbUb"#, // ]
    r#"JZRDJR RRDZR"#, // ^
    r#"I[Ib[b"#, // _
    r#"NVSKQMQORPSORNQO"#, // `
    r#"I\XMX[ RXPVNTMQMONMPLSLUMXOZQ[T[VZXX"#, // a
    r#"H[LFL[ RLPNNPMSMUNWPXSXUWXUZS[P[NZLX"#, // b
    r#"I[XPVNTMQMONMPLSLUMXOZQ[T[VZXX"#, // c
    r#"I\XFX[ RXPVNTMQMONMPLSLUMXOZQ[T[VZXX"#, // d
    r#"I[LSXSXQWOVNTMQMONMPLSLUMXOZQ[T[VZXX"#, // e
    r#"MYWFUFSGRJR[ ROMVM"#, // f
    r#"I\XMX]W`VaTbQbOa RXPVNTMQMONMPLSLUMXOZQ[T[VZXX"#, // g
    r#"I\MFM[ RMQPNRMUMWNXQX["#, // h
    r#"NVQFRGSFREQF RRMR["#, // i
    r#"MWRFSGTFSERF RSMS^RaPbNb"#, // j
    r#"IZMFM[ RWMMW RQSX["#, // k
    r#"NVRFR["#, // l
    r#"CaGMG[ RGQJNLMOMQNRQR[ RRQUNWMZM\N]Q]["#, // m
    r#"I\MMM[ RMQPNRMUMWNXQX["#, // n
    r#"I\QMONMPLSLUMXOZQ[T[VZXXYUYSXPVNTMQM"#, // o
    r#"H[LMLb RLPNNPMSMUNWPXSXUWXUZS[P[NZLX"#, // p
    r#"I\XMXb RXPVNTMQMONMPLSLUMXOZQ[T[VZXX"#, // q
    r#"KXOMO[ ROSPPRNTMWM"#, // r
    r#"J[XPWNTMQMNNMPNRPSUTWUXWXXWZT[Q[NZMX"#, // s
    r#"MYRFRWSZU[W[ ROMVM"#, // t
    r#"I\MMMWNZP[S[UZXW RXMX["#, // u
    r#"JZLMR[ RXMR["#, // v
    r#"G]JMN[ RRMN[ RRMV[ RZMV["#, // w
    r#"J[MMX[ RXMM["#, // x
    r#"JZLMR[ RXMR[P_NaLbKb"#, // y
    r#"J[XMM[ RMMXM RM[X["#, // z
    r#"KYTBRCQDPFPHQJRKSMSOQQ RRCQEQGRISJTLTNSPORSTTVTXSZR[Q]Q_Ra RQSSUSWRYQZP\P^Q`RaTb"#, // {
    r#"NVRBRb"#, // |
    r#"KYPBRCSDTFTHSJRKQMQOSQ RRCSESGRIQJPLPNQPURQTPVPXQZR[S]S_Ra RSSQUQWRYSZT\T^S`RaPb"#, // }
    r#"F^IUISJPLONOPPTSVTXTZS[Q RISJQLPNPPQTTVUXUZT[Q[O"#, // ~
    r#"JZJFJ[K[KFLFL[M[MFNFN[O[OFPFP[Q[QFRFR[S[SFTFT[U[UFVFV[W[WFXFX[Y[YFZFZ["#, // del
];
