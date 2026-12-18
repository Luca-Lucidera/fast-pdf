//! Structured, hit-testable text layout for a single PDF page (`PageText`).
//!
//! Built from the content-stream interpreter's positioned glyphs (`RawGlyph`) in page space
//! (points, y down, origin at crop box top-left). Provides:
//! - Orientation-aware line grouping (works for 0°/90°/180°/270° and rotated text) that
//!   respects PDF reading/column order, accounts for `Tc` letter-spacing, deduplicates
//!   faux-bold overprints, and synthesizes missing word spaces
//! - Caret hit-testing (`hit_test` -> `0..=chars.len()`) and character hit-testing
//!   (`char_at` -> `0..chars.len()`) with half-glyph midpoint snapping
//! - Word (double-click, including internal apostrophes) and line (triple-click) expansion
//! - Merged per-line highlight rectangles for crisp, 60 FPS GPU rendering
//! - Clean plain-text extraction for clipboard copy/paste

use super::geom::Rect;

/// One positioned glyph (possibly expanding to multiple Unicode chars for ligatures)
/// emitted by the content-stream interpreter in page space.
#[derive(Clone, Debug)]
pub struct RawGlyph {
    pub text: String,
    /// Baseline origin `(ox, oy)` in page space.
    pub origin: [f32; 2],
    /// Baseline advance end `(ex, ey)` in page space (width of the glyph itself).
    pub end: [f32; 2],
    /// Font em-up vector `(lin[2], lin[3])` in page space.
    pub up: [f32; 2],
    /// Typographic ascent in em units (positive, typically ~0.85).
    pub ascent: f32,
    /// Typographic descent in em units (negative, typically ~-0.22).
    pub descent: f32,
    /// Effective font size in page points.
    pub font_size: f32,
    /// Additional inter-character spacing (`Tc > 0`) in page points along the reading axis.
    pub extra_tc: f32,
    /// Nominal word-space width in page points (`0.0` falls back to `0.25 * font_size`).
    pub space_width: f32,
    /// True when the glyph came from an explicit space character code.
    pub is_space: bool,
}

/// One selectable Unicode character on a page, in reading order.
#[derive(Clone, Debug)]
pub struct TextChar {
    pub ch: char,
    /// Typographic bounding box in page space (points, y down).
    pub rect: Rect,
    /// Midpoint along the baseline in page space (for orientation-independent hit-testing).
    pub mid: [f32; 2],
    /// True when synthesized from a visual horizontal gap between glyphs.
    pub synthetic: bool,
    /// Index of the owning [`TextLine`].
    pub line: usize,
}

/// A contiguous visual line (or single-column line segment) on a page.
#[derive(Clone, Debug)]
pub struct TextLine {
    /// Half-open index range in `PageText::chars`.
    pub start: usize,
    pub end: usize,
    /// Union bounding box of the characters in this line.
    pub rect: Rect,
    /// Baseline origin of the first character on this line.
    pub origin: [f32; 2],
    /// Unit vector pointing along the line's reading direction in page space.
    pub dir: [f32; 2],
    /// Representative baseline y-coordinate (for horizontal lines).
    #[allow(dead_code)]
    pub baseline: f32,
    /// Representative font size in points.
    pub font_size: f32,
}

/// Extracted, hit-testable text of a single PDF page.
#[derive(Clone, Debug, Default)]
pub struct PageText {
    pub chars: Vec<TextChar>,
    pub lines: Vec<TextLine>,
}

/// A caret position inside a document: `offset` is in `0..=page_text.chars.len()`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TextPos {
    pub page: usize,
    pub offset: usize,
}

impl TextPos {
    pub fn new(page: usize, offset: usize) -> Self {
        Self { page, offset }
    }
}

/// Selection endpoints `(anchor, focus)` which may span one or more pages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextSelection {
    pub anchor: TextPos,
    pub focus: TextPos,
}

impl TextSelection {
    pub fn new(anchor: TextPos, focus: TextPos) -> Self {
        Self { anchor, focus }
    }

    pub fn is_empty(&self) -> bool {
        self.anchor == self.focus
    }

    pub fn ordered(&self) -> (TextPos, TextPos) {
        if self.anchor <= self.focus {
            (self.anchor, self.focus)
        } else {
            (self.focus, self.anchor)
        }
    }

    /// Returns the selected half-open character range `start..end` on `page`, if any.
    pub fn page_range(&self, page: usize, char_count: usize) -> Option<(usize, usize)> {
        if self.is_empty() || char_count == 0 {
            return None;
        }
        let (lo, hi) = self.ordered();
        if page < lo.page || page > hi.page {
            return None;
        }
        let start = if page == lo.page { lo.offset.min(char_count) } else { 0 };
        let end = if page == hi.page { hi.offset.min(char_count) } else { char_count };
        (start < end).then_some((start, end))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CharClass {
    Word,
    Space,
    Punct,
}

fn char_class(c: char) -> CharClass {
    if c.is_whitespace() {
        CharClass::Space
    } else if c.is_alphanumeric() || c == '_' {
        CharClass::Word
    } else {
        CharClass::Punct
    }
}

fn is_apostrophe(c: char) -> bool {
    matches!(c, '\'' | '\u{2019}')
}

fn glyph_dir(origin: [f32; 2], end: [f32; 2], up: [f32; 2]) -> [f32; 2] {
    let dx = end[0] - origin[0];
    let dy = end[1] - origin[1];
    let len = dx.hypot(dy);
    if len > 1e-4 {
        return [dx / len, dy / len];
    }
    let ulen = up[0].hypot(up[1]);
    if ulen > 1e-4 {
        [-up[1] / ulen, up[0] / ulen]
    } else {
        [1.0, 0.0]
    }
}

fn glyph_rect(origin: [f32; 2], end: [f32; 2], up: [f32; 2], ascent: f32, descent: f32) -> Rect {
    let mut r = Rect::EMPTY;
    for &(px, py) in &[
        (origin[0] + up[0] * descent, origin[1] + up[1] * descent),
        (origin[0] + up[0] * ascent, origin[1] + up[1] * ascent),
        (end[0] + up[0] * descent, end[1] + up[1] * descent),
        (end[0] + up[0] * ascent, end[1] + up[1] * ascent),
    ] {
        r.add(px, py);
    }
    r
}

fn rect_union(a: Rect, b: Rect) -> Rect {
    if a.is_empty() {
        return b;
    }
    if b.is_empty() {
        return a;
    }
    Rect::new(a.x0.min(b.x0), a.y0.min(b.y0), a.x1.max(b.x1), a.y1.max(b.y1))
}

fn interval_dist(v: f32, lo: f32, hi: f32) -> f32 {
    if v < lo {
        lo - v
    } else if v > hi {
        v - hi
    } else {
        0.0
    }
}

/// True when `a` and `b` overlap by at least 72% along both axes (faux-bold overprint).
fn is_overprint_duplicate(a: Rect, b: Rect) -> bool {
    let aw = (a.x1 - a.x0).max(0.0);
    let ah = (a.y1 - a.y0).max(0.0);
    let bw = (b.x1 - b.x0).max(0.0);
    let bh = (b.y1 - b.y0).max(0.0);
    let min_w = aw.min(bw);
    let min_h = ah.min(bh);
    if min_w <= 1e-3 || min_h <= 1e-3 {
        return false;
    }
    let ox = (a.x1.min(b.x1) - a.x0.max(b.x0)).max(0.0);
    let oy = (a.y1.min(b.y1) - a.y0.max(b.y0)).max(0.0);
    ox >= min_w * 0.72 && oy >= min_h * 0.72
}

impl PageText {
    /// Approximate heap footprint in bytes (for cache accounting).
    pub fn bytes(&self) -> usize {
        self.chars.len() * std::mem::size_of::<TextChar>()
            + self.lines.len() * std::mem::size_of::<TextLine>()
    }

    /// Builds a structured `PageText` from raw positioned glyphs emitted in PDF content order.
    pub fn from_raw(raw: Vec<RawGlyph>) -> PageText {
        let mut chars: Vec<TextChar> = Vec::with_capacity(raw.len());
        let mut lines: Vec<TextLine> = Vec::new();

        let mut last_end: Option<[f32; 2]> = None;
        let mut last_fs: f32 = 0.0;
        let mut last_extra_tc: f32 = 0.0;
        let mut last_space_w: f32 = 0.0;

        for g in raw {
            let expanded: Vec<char> = g
                .text
                .chars()
                .filter(|c| !c.is_control() || *c == '\t')
                .map(|c| if c == '\t' || c == '\u{00A0}' { ' ' } else { c })
                .collect();
            if expanded.is_empty() {
                continue;
            }
            let fs = g.font_size.max(0.5);
            let dir = glyph_dir(g.origin, g.end, g.up);
            let n = expanded.len();
            let dx_tot = g.end[0] - g.origin[0];
            let dy_tot = g.end[1] - g.origin[1];

            for (k, ch) in expanded.into_iter().enumerate() {
                let t0 = k as f32 / n as f32;
                let t1 = (k + 1) as f32 / n as f32;
                let o = [g.origin[0] + dx_tot * t0, g.origin[1] + dy_tot * t0];
                let e = [g.origin[0] + dx_tot * t1, g.origin[1] + dy_tot * t1];
                let mid = [(o[0] + e[0]) * 0.5, (o[1] + e[1]) * 0.5];
                let mut rect = glyph_rect(o, e, g.up, g.ascent, g.descent);
                if rect.is_empty() {
                    let w = (fs * 0.25).max(0.5);
                    rect = Rect::new(o[0], o[1] - fs * 0.8, o[0] + w, o[1] + fs * 0.2);
                }
                let baseline = mid[1];

                // Deduplicate faux-bold overprints (both single-char and full-run redraws)
                // using relative 2D overlap so narrow condensed pairs ("ll", "ii") survive.
                if !ch.is_whitespace() {
                    let win_start = chars.len().saturating_sub(64);
                    let dup = chars[win_start..]
                        .iter()
                        .rev()
                        .any(|prev| prev.ch == ch && !prev.synthetic && is_overprint_duplicate(rect, prev.rect));
                    if dup {
                        continue;
                    }
                }

                // Decide whether this char continues the current line along its reading vector.
                let mut same_line = false;
                let mut gap_along = 0.0f32;
                if let (Some(line), Some(pe)) = (lines.last(), last_end) {
                    let max_fs = fs.max(line.font_size).max(last_fs);
                    let align = dir[0] * line.dir[0] + dir[1] * line.dir[1];
                    if align > 0.85 {
                        let [ux, uy] = line.dir;
                        let along = (o[0] - pe[0]) * ux + (o[1] - pe[1]) * uy;
                        let cross = ((o[0] - line.origin[0]) * (-uy) + (o[1] - line.origin[1]) * ux).abs();
                        if cross <= max_fs * 0.45
                            && along >= -max_fs * 0.45
                            && along <= max_fs * 4.0 + last_extra_tc
                        {
                            same_line = true;
                            gap_along = along;
                        }
                    }
                }

                let line_idx = if same_line {
                    let li = lines.len() - 1;
                    let max_fs = fs.max(lines[li].font_size);
                    let prev_is_space = chars.last().is_some_and(|c| c.ch.is_whitespace());
                    // Subtract explicit `Tc` character spacing so tracked titles don't become "T I T O L O".
                    let net_gap = gap_along - last_extra_tc;
                    let sw = match (last_space_w > 0.0, g.space_width > 0.0) {
                        (true, true) => last_space_w.min(g.space_width),
                        (true, false) => last_space_w,
                        (false, true) => g.space_width,
                        (false, false) => max_fs * 0.25,
                    };
                    let space_thresh = (sw * 0.5).clamp(max_fs * 0.11, max_fs * 0.145);
                    if !prev_is_space && !ch.is_whitespace() && !g.is_space && net_gap > space_thresh {
                        if let Some(pe) = last_end {
                            let sr = glyph_rect(pe, o, g.up, g.ascent, g.descent);
                            let smid = [(pe[0] + o[0]) * 0.5, (pe[1] + o[1]) * 0.5];
                            chars.push(TextChar {
                                ch: ' ',
                                rect: sr,
                                mid: smid,
                                synthetic: true,
                                line: li,
                            });
                            lines[li].rect = rect_union(lines[li].rect, sr);
                            lines[li].end = chars.len();
                        }
                    }
                    li
                } else {
                    let li = lines.len();
                    lines.push(TextLine {
                        start: chars.len(),
                        end: chars.len(),
                        rect,
                        origin: o,
                        dir,
                        baseline,
                        font_size: fs,
                    });
                    li
                };

                chars.push(TextChar {
                    ch,
                    rect,
                    mid,
                    synthetic: false,
                    line: line_idx,
                });

                let ln = &mut lines[line_idx];
                ln.rect = rect_union(ln.rect, rect);
                ln.end = chars.len();
                if fs > ln.font_size {
                    ln.font_size = fs;
                }

                last_end = Some(e);
                last_fs = fs;
                last_extra_tc = if k + 1 == n { g.extra_tc } else { 0.0 };
                last_space_w = g.space_width;
            }
        }

        PageText { chars, lines }
    }

    pub fn is_empty(&self) -> bool {
        self.chars.is_empty()
    }

    /// Returns true when the page-space point `(x, y)` hovers over selectable text.
    pub fn is_over_text(&self, x: f32, y: f32) -> bool {
        self.lines.iter().any(|l| {
            let pad_x = (l.font_size * 0.25).clamp(2.0, 5.0);
            let pad_y = (l.font_size * 0.15).clamp(1.5, 4.0);
            x >= l.rect.x0 - pad_x
                && x <= l.rect.x1 + pad_x
                && y >= l.rect.y0 - pad_y
                && y <= l.rect.y1 + pad_y
        })
    }

    /// Finds the best matching line index for `(x, y)`.
    /// When `snap_page_edges` is true, returns `Err(0)` or `Err(chars.len())` if `(x, y)` is
    /// clearly above the topmost or below the bottommost horizontal line on the page.
    fn pick_line(&self, x: f32, y: f32, snap_page_edges: bool) -> Result<usize, Option<usize>> {
        if self.lines.is_empty() {
            return Err(None);
        }

        // 1. Prefer lines whose cross-axis band contains `(x, y)` (handles multi-column pages).
        let mut best_line: Option<usize> = None;
        let mut best_score = f32::MAX;
        for (i, line) in self.lines.iter().enumerate() {
            let pad = (line.font_size * 0.18).max(1.5);
            let horizontal = line.dir[0].abs() >= line.dir[1].abs();
            let in_band = if horizontal {
                y >= line.rect.y0 - pad && y <= line.rect.y1 + pad
            } else {
                x >= line.rect.x0 - pad && x <= line.rect.x1 + pad
            };
            if in_band {
                let along_d = if horizontal {
                    interval_dist(x, line.rect.x0, line.rect.x1)
                } else {
                    interval_dist(y, line.rect.y0, line.rect.y1)
                };
                let cross_d = if horizontal {
                    (y - (line.rect.y0 + line.rect.y1) * 0.5).abs() * 0.05
                } else {
                    (x - (line.rect.x0 + line.rect.x1) * 0.5).abs() * 0.05
                };
                let score = along_d + cross_d;
                if score < best_score {
                    best_score = score;
                    best_line = Some(i);
                }
            }
        }
        if let Some(i) = best_line {
            return Ok(i);
        }

        // 2. Otherwise pick the closest line (optionally snapping top/bottom page margins).
        if snap_page_edges && self.lines.iter().all(|l| l.dir[0].abs() >= l.dir[1].abs()) {
            let min_y = self.lines.iter().map(|l| l.rect.y0).fold(f32::MAX, f32::min);
            let max_y = self.lines.iter().map(|l| l.rect.y1).fold(f32::MIN, f32::max);
            if y < min_y - 24.0 {
                return Err(Some(0));
            }
            if y > max_y + 24.0 {
                return Err(Some(self.chars.len()));
            }
        }

        let mut best_i = 0usize;
        let mut best_d = f32::MAX;
        for (i, line) in self.lines.iter().enumerate() {
            let dx = interval_dist(x, line.rect.x0, line.rect.x1);
            let dy = interval_dist(y, line.rect.y0, line.rect.y1);
            let score = if line.dir[0].abs() >= line.dir[1].abs() {
                dy * 4.0 + dx
            } else {
                dx * 4.0 + dy
            };
            if score < best_d {
                best_d = score;
                best_i = i;
            }
        }
        Ok(best_i)
    }

    /// Maps a page-space point `(x, y)` to the closest caret offset in `0..=self.chars.len()`.
    ///
    /// Returns `None` only when the page contains no selectable text.
    pub fn hit_test(&self, x: f32, y: f32) -> Option<usize> {
        let line_idx = match self.pick_line(x, y, true) {
            Ok(i) => i,
            Err(edge) => return edge,
        };
        let line = &self.lines[line_idx];
        let [ux, uy] = line.dir;
        let proj = |p: [f32; 2]| p[0] * ux + p[1] * uy;
        let target_p = proj([x, y]);

        let first_p = proj(self.chars[line.start].mid);
        let last_p = proj(self.chars[line.end - 1].mid);
        if target_p < first_p {
            return Some(line.start);
        }
        if target_p > last_p {
            return Some(line.end);
        }

        let mut closest_idx = line.start;
        let mut closest_dist = f32::MAX;
        for i in line.start..line.end {
            let d = (target_p - proj(self.chars[i].mid)).abs();
            if d < closest_dist {
                closest_dist = d;
                closest_idx = i;
            }
        }
        if target_p < proj(self.chars[closest_idx].mid) {
            Some(closest_idx)
        } else {
            Some((closest_idx + 1).min(line.end))
        }
    }

    /// Maps a page-space point `(x, y)` to the closest character index in `0..self.chars.len()`.
    ///
    /// Unlike [`Self::hit_test`] (which returns a caret boundary that may equal `line.end`),
    /// this always returns a character belonging to the hit line (`line.start..line.end`),
    /// so double-clicking the right half of a character or past the end of a line stays on
    /// that character/line instead of jumping to the next word or line.
    pub fn char_at(&self, x: f32, y: f32) -> Option<usize> {
        let line_idx = match self.pick_line(x, y, false) {
            Ok(i) => i,
            Err(_) => return None,
        };
        let line = &self.lines[line_idx];
        let [ux, uy] = line.dir;
        let proj = |p: [f32; 2]| p[0] * ux + p[1] * uy;
        let target_p = proj([x, y]);

        let mut closest_idx = line.start;
        let mut closest_dist = f32::MAX;
        for i in line.start..line.end {
            let d = (target_p - proj(self.chars[i].mid)).abs();
            if d < closest_dist {
                closest_dist = d;
                closest_idx = i;
            }
        }
        Some(closest_idx)
    }

    /// Expands a character index to the enclosing word `(start, end)` on the same line (double-click).
    /// Treats internal apostrophes (`'` / `’`) flanked by word characters as part of the word.
    pub fn word_range(&self, char_idx: usize) -> (usize, usize) {
        if self.chars.is_empty() {
            return (0, 0);
        }
        let idx = char_idx.min(self.chars.len().saturating_sub(1));
        let line = &self.lines[self.chars[idx].line];

        let is_internal_apos = |i: usize| -> bool {
            i > line.start
                && i + 1 < line.end
                && is_apostrophe(self.chars[i].ch)
                && char_class(self.chars[i - 1].ch) == CharClass::Word
                && char_class(self.chars[i + 1].ch) == CharClass::Word
        };

        let cls = if is_internal_apos(idx) {
            CharClass::Word
        } else {
            char_class(self.chars[idx].ch)
        };

        let matches_cls = |i: usize| -> bool {
            let c = char_class(self.chars[i].ch);
            c == cls || (cls == CharClass::Word && is_internal_apos(i))
        };

        let mut start = idx;
        while start > line.start && matches_cls(start - 1) {
            start -= 1;
        }
        let mut end = idx + 1;
        while end < line.end && matches_cls(end) {
            end += 1;
        }
        (start, end)
    }

    /// Expands a character index to the full visual line `(start, end)` (triple-click).
    pub fn line_range(&self, char_idx: usize) -> (usize, usize) {
        if self.chars.is_empty() {
            return (0, 0);
        }
        let idx = char_idx.min(self.chars.len().saturating_sub(1));
        let line = &self.lines[self.chars[idx].line];
        (line.start, line.end)
    }

    /// Computes merged per-line highlight rectangles (in page points) for `start..end`.
    pub fn selection_rects(&self, start: usize, end: usize) -> Vec<Rect> {
        let s = start.min(self.chars.len());
        let e = end.min(self.chars.len());
        if s >= e {
            return Vec::new();
        }
        let mut out: Vec<Rect> = Vec::new();
        let mut cur_line: Option<usize> = None;
        let mut cur_rect = Rect::EMPTY;

        for ch in &self.chars[s..e] {
            let ln = &self.lines[ch.line];
            let horizontal = ln.dir[0].abs() >= ln.dir[1].abs();
            let r = if horizontal {
                Rect::new(ch.rect.x0, ln.rect.y0, ch.rect.x1, ln.rect.y1)
            } else {
                Rect::new(ln.rect.x0, ch.rect.y0, ln.rect.x1, ch.rect.y1)
            };
            match cur_line {
                Some(li) if li == ch.line => {
                    let gap = if horizontal {
                        (r.x0 - cur_rect.x1).max(cur_rect.x0 - r.x1)
                    } else {
                        (r.y0 - cur_rect.y1).max(cur_rect.y0 - r.y1)
                    };
                    if gap > ln.font_size * 2.5 {
                        out.push(cur_rect);
                        cur_rect = r;
                    } else {
                        cur_rect = rect_union(cur_rect, r);
                    }
                }
                _ => {
                    if !cur_rect.is_empty() {
                        out.push(cur_rect);
                    }
                    cur_line = Some(ch.line);
                    cur_rect = r;
                }
            }
        }
        if !cur_rect.is_empty() {
            out.push(cur_rect);
        }
        out
    }

    /// Extracts clean UTF-8 text for the half-open character range `start..end`.
    pub fn extract_text(&self, start: usize, end: usize) -> String {
        let s = start.min(self.chars.len());
        let e = end.min(self.chars.len());
        if s >= e {
            return String::new();
        }
        let mut out = String::with_capacity(e - s + 16);
        let mut prev_line = self.chars[s].line;
        for ch in &self.chars[s..e] {
            if ch.line != prev_line {
                while out.ends_with(' ') {
                    out.pop();
                }
                out.push('\n');
                prev_line = ch.line;
            }
            out.push(ch.ch);
        }
        out
    }

    /// Extracts all text on the page.
    pub fn plain_text(&self) -> String {
        self.extract_text(0, self.chars.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_word_glyphs(word: &str, x0: f32, baseline: f32, fs: f32) -> Vec<RawGlyph> {
        let adv = fs * 0.55;
        word.chars()
            .enumerate()
            .map(|(i, c)| {
                let x = x0 + i as f32 * adv;
                RawGlyph {
                    text: c.to_string(),
                    origin: [x, baseline],
                    end: [x + adv, baseline],
                    up: [0.0, -fs],
                    ascent: 0.85,
                    descent: -0.22,
                    font_size: fs,
                    extra_tc: 0.0,
                    space_width: fs * 0.25,
                    is_space: c == ' ',
                }
            })
            .collect()
    }

    #[test]
    fn double_and_triple_click_stay_on_clicked_word_and_line() {
        let mut raw = Vec::new();
        raw.extend(make_word_glyphs("Alfa", 50.0, 100.0, 12.0));
        raw.extend(make_word_glyphs("Beta", 84.0, 100.0, 12.0));
        raw.extend(make_word_glyphs("Gamma", 50.0, 118.0, 12.0));
        let pt = PageText::from_raw(raw);

        // Right half of the final 'a' of "Alfa" must still select "Alfa", not the space!
        let a_rect = pt.chars[3].rect;
        let right_half_a = a_rect.x0 + (a_rect.x1 - a_rect.x0) * 0.85;
        let idx = pt.char_at(right_half_a, 96.0).unwrap();
        let (ws, we) = pt.word_range(idx);
        assert_eq!(pt.extract_text(ws, we), "Alfa");

        // Right half of the final 'a' of "Beta" (end of line 0) must select "Beta", not "Gamma"!
        let beta_last = pt.lines[0].end - 1;
        let br = pt.chars[beta_last].rect;
        let right_half_beta = br.x0 + (br.x1 - br.x0) * 0.9;
        let idx2 = pt.char_at(right_half_beta, 96.0).unwrap();
        let (ws2, we2) = pt.word_range(idx2);
        assert_eq!(pt.extract_text(ws2, we2), "Beta");

        // Triple-click slightly past the end of line 0 must select line 0, not line 1!
        let idx3 = pt.char_at(br.x1 + 30.0, 96.0).unwrap();
        let (ls, le) = pt.line_range(idx3);
        assert_eq!(pt.extract_text(ls, le), "Alfa Beta");
    }

    #[test]
    fn word_range_includes_internal_italian_apostrophe() {
        let raw = make_word_glyphs("dell'anno 'cit'", 50.0, 100.0, 12.0);
        let pt = PageText::from_raw(raw);

        let (ws, we) = pt.word_range(2); // on 'l' in "dell'anno"
        assert_eq!(pt.extract_text(ws, we), "dell'anno");

        let (ws2, we2) = pt.word_range(4); // directly on '\'' in "dell'anno"
        assert_eq!(pt.extract_text(ws2, we2), "dell'anno");

        let cit_idx = pt.chars.iter().position(|c| c.ch == 'c').unwrap();
        let (ws3, we3) = pt.word_range(cit_idx); // outer quotes excluded
        assert_eq!(pt.extract_text(ws3, we3), "cit");
    }

    #[test]
    fn splits_ligatures_and_deduplicates_faux_bold_without_eating_condensed_pairs() {
        // 1. Condensed "Hello" with narrow 'l' advance must NOT lose the second 'l'
        let mut condensed = Vec::new();
        let mut x = 10.0f32;
        for (c, w) in [('H', 4.0), ('e', 3.5), ('l', 1.2), ('l', 1.2), ('o', 3.5)] {
            condensed.push(RawGlyph {
                text: c.to_string(),
                origin: [x, 50.0],
                end: [x + w, 50.0],
                up: [0.0, -12.0],
                ascent: 0.85,
                descent: -0.22,
                font_size: 12.0,
                extra_tc: 0.0,
                space_width: 3.0,
                is_space: false,
            });
            x += w;
        }
        // 2. Full-string faux-bold overprint of the same "Hello" offset by +0.2pt
        let mut x2 = 10.2f32;
        for (c, w) in [('H', 4.0), ('e', 3.5), ('l', 1.2), ('l', 1.2), ('o', 3.5)] {
            condensed.push(RawGlyph {
                text: c.to_string(),
                origin: [x2, 50.0],
                end: [x2 + w, 50.0],
                up: [0.0, -12.0],
                ascent: 0.85,
                descent: -0.22,
                font_size: 12.0,
                extra_tc: 0.0,
                space_width: 3.0,
                is_space: false,
            });
            x2 += w;
        }
        let pt = PageText::from_raw(condensed);
        assert_eq!(pt.plain_text(), "Hello");
        assert_eq!(pt.lines.len(), 1);

        // 3. Ligature "fi" split + char-level faux-bold duplicate of 'i'
        let raw = vec![
            RawGlyph {
                text: "fi".into(),
                origin: [10.0, 50.0],
                end: [22.0, 50.0],
                up: [0.0, -12.0],
                ascent: 0.85,
                descent: -0.22,
                font_size: 12.0,
                extra_tc: 0.0,
                space_width: 3.0,
                is_space: false,
            },
            RawGlyph {
                text: "i".into(),
                origin: [16.2, 50.1],
                end: [22.2, 50.1],
                up: [0.0, -12.0],
                ascent: 0.85,
                descent: -0.22,
                font_size: 12.0,
                extra_tc: 0.0,
                space_width: 3.0,
                is_space: false,
            },
        ];
        let pt2 = PageText::from_raw(raw);
        assert_eq!(pt2.plain_text(), "fi");
        assert_eq!(pt2.chars.len(), 2);
    }

    #[test]
    fn multi_page_selection_ranges() {
        let sel = TextSelection::new(TextPos::new(2, 4), TextPos::new(0, 10));
        assert_eq!(sel.page_range(0, 20), Some((10, 20)));
        assert_eq!(sel.page_range(1, 15), Some((0, 15)));
        assert_eq!(sel.page_range(2, 30), Some((0, 4)));
        assert_eq!(sel.page_range(3, 10), None);
    }

    #[test]
    fn synthesizes_word_spaces_on_tightly_justified_lines_without_splitting_kerns() {
        let fs = 10.0f32;
        let mut raw = Vec::new();
        let mut x = 72.0f32;
        let push = |raw: &mut Vec<RawGlyph>, ch: char, x: &mut f32, w: f32| {
            raw.push(RawGlyph {
                text: ch.to_string(),
                origin: [*x, 100.0],
                end: [*x + w, 100.0],
                up: [0.0, -fs],
                ascent: 0.85,
                descent: -0.22,
                font_size: fs,
                extra_tc: 0.0,
                space_width: fs * 0.25,
                is_space: false,
            });
            *x += w;
        };
        // "If" + justified gap 0.17em + "you" + justified gap 0.17em + "run" (with 0.02em kern between r and u)
        push(&mut raw, 'I', &mut x, 3.3);
        push(&mut raw, 'f', &mut x, 3.3);
        x += fs * 0.17;
        push(&mut raw, 'y', &mut x, 5.0);
        push(&mut raw, 'o', &mut x, 5.0);
        push(&mut raw, 'u', &mut x, 5.0);
        x += fs * 0.171;
        push(&mut raw, 'r', &mut x, 3.3);
        x += fs * 0.02;
        push(&mut raw, 'u', &mut x, 5.0);
        push(&mut raw, 'n', &mut x, 5.0);

        let pt = PageText::from_raw(raw);
        assert_eq!(pt.plain_text(), "If you run");
    }
}
