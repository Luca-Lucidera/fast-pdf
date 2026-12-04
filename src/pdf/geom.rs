//! Geometry primitives: affine matrices, rectangles and vector paths.

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Matrix {
    pub a: f64,
    pub b: f64,
    pub c: f64,
    pub d: f64,
    pub e: f64,
    pub f: f64,
}

impl Matrix {
    pub const IDENTITY: Matrix = Matrix { a: 1.0, b: 0.0, c: 0.0, d: 1.0, e: 0.0, f: 0.0 };

    pub const fn new(a: f64, b: f64, c: f64, d: f64, e: f64, f: f64) -> Matrix {
        Matrix { a, b, c, d, e, f }
    }
    pub fn translate(tx: f64, ty: f64) -> Matrix {
        Matrix::new(1.0, 0.0, 0.0, 1.0, tx, ty)
    }
    /// `self` applied first, then `o` (PDF: self × o).
    pub fn then(&self, o: &Matrix) -> Matrix {
        Matrix {
            a: self.a * o.a + self.b * o.c,
            b: self.a * o.b + self.b * o.d,
            c: self.c * o.a + self.d * o.c,
            d: self.c * o.b + self.d * o.d,
            e: self.e * o.a + self.f * o.c + o.e,
            f: self.e * o.b + self.f * o.d + o.f,
        }
    }
    #[inline]
    pub fn apply(&self, x: f64, y: f64) -> (f64, f64) {
        (self.a * x + self.c * y + self.e, self.b * x + self.d * y + self.f)
    }
    pub fn det(&self) -> f64 {
        self.a * self.d - self.b * self.c
    }
    /// Mean linear scale factor (sqrt of |det|).
    pub fn mean_scale(&self) -> f64 {
        self.det().abs().sqrt()
    }
    pub fn to_f32(&self) -> [f32; 6] {
        [self.a as f32, self.b as f32, self.c as f32, self.d as f32, self.e as f32, self.f as f32]
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
}

impl Rect {
    pub const EMPTY: Rect = Rect { x0: f32::MAX, y0: f32::MAX, x1: f32::MIN, y1: f32::MIN };
    pub fn new(x0: f32, y0: f32, x1: f32, y1: f32) -> Rect {
        Rect { x0, y0, x1, y1 }
    }
    pub fn is_empty(&self) -> bool {
        !(self.x1 > self.x0 && self.y1 > self.y0)
    }
    pub fn add(&mut self, x: f32, y: f32) {
        self.x0 = self.x0.min(x);
        self.y0 = self.y0.min(y);
        self.x1 = self.x1.max(x);
        self.y1 = self.y1.max(y);
    }
    pub fn intersect(&self, o: &Rect) -> Rect {
        Rect { x0: self.x0.max(o.x0), y0: self.y0.max(o.y0), x1: self.x1.min(o.x1), y1: self.y1.min(o.y1) }
    }
    pub fn inflate(&self, d: f32) -> Rect {
        Rect { x0: self.x0 - d, y0: self.y0 - d, x1: self.x1 + d, y1: self.y1 + d }
    }
    pub fn intersects(&self, o: &Rect) -> bool {
        self.x0 < o.x1 && o.x0 < self.x1 && self.y0 < o.y1 && o.y0 < self.y1
    }
}

/// Integer pixel rectangle (half-open).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IRect {
    pub x0: i32,
    pub y0: i32,
    pub x1: i32,
    pub y1: i32,
}

impl IRect {
    pub fn new(x0: i32, y0: i32, x1: i32, y1: i32) -> IRect {
        IRect { x0, y0, x1, y1 }
    }
    pub fn is_empty(&self) -> bool {
        self.x1 <= self.x0 || self.y1 <= self.y0
    }
    pub fn intersect(&self, o: &IRect) -> IRect {
        IRect { x0: self.x0.max(o.x0), y0: self.y0.max(o.y0), x1: self.x1.min(o.x1), y1: self.y1.min(o.y1) }
    }
    pub fn width(&self) -> i32 {
        (self.x1 - self.x0).max(0)
    }
    pub fn height(&self) -> i32 {
        (self.y1 - self.y0).max(0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Verb {
    Move,
    Line,
    Quad,
    Cubic,
    Close,
}

/// A vector path. Coordinates are interpreted by the consumer (page space or glyph space).
#[derive(Clone, Debug, Default)]
pub struct Path {
    pub verbs: Vec<Verb>,
    pub pts: Vec<[f32; 2]>,
}

impl Path {
    pub fn new() -> Path {
        Path::default()
    }
    pub fn is_empty(&self) -> bool {
        self.verbs.is_empty()
    }
    pub fn clear(&mut self) {
        self.verbs.clear();
        self.pts.clear();
    }
    pub fn move_to(&mut self, x: f32, y: f32) {
        // Collapse consecutive moves.
        if self.verbs.last() == Some(&Verb::Move) {
            *self.pts.last_mut().unwrap() = [x, y];
            return;
        }
        self.verbs.push(Verb::Move);
        self.pts.push([x, y]);
    }
    pub fn line_to(&mut self, x: f32, y: f32) {
        if self.verbs.is_empty() {
            return self.move_to(x, y);
        }
        self.verbs.push(Verb::Line);
        self.pts.push([x, y]);
    }
    pub fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        if self.verbs.is_empty() {
            self.move_to(x1, y1);
        }
        self.verbs.push(Verb::Quad);
        self.pts.push([x1, y1]);
        self.pts.push([x, y]);
    }
    pub fn cubic_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        if self.verbs.is_empty() {
            self.move_to(x1, y1);
        }
        self.verbs.push(Verb::Cubic);
        self.pts.push([x1, y1]);
        self.pts.push([x2, y2]);
        self.pts.push([x, y]);
    }
    pub fn close(&mut self) {
        if !self.verbs.is_empty() && self.verbs.last() != Some(&Verb::Close) {
            self.verbs.push(Verb::Close);
        }
    }
    pub fn last_point(&self) -> Option<[f32; 2]> {
        self.pts.last().copied()
    }
    pub fn bounds(&self) -> Rect {
        let mut r = Rect::EMPTY;
        for p in &self.pts {
            r.add(p[0], p[1]);
        }
        r
    }
    pub fn transformed(&self, m: &Matrix) -> Path {
        let pts = self
            .pts
            .iter()
            .map(|p| {
                let (x, y) = m.apply(p[0] as f64, p[1] as f64);
                [x as f32, y as f32]
            })
            .collect();
        Path { verbs: self.verbs.clone(), pts }
    }
    /// If the path is a single axis-aligned rectangle, returns it.
    pub fn as_rect(&self) -> Option<Rect> {
        let n = self.verbs.len();
        if !(4..=6).contains(&n) || self.verbs[0] != Verb::Move {
            return None;
        }
        let mut pts: Vec<[f32; 2]> = Vec::with_capacity(5);
        let mut pi = 0;
        for v in &self.verbs {
            match v {
                Verb::Move | Verb::Line => {
                    pts.push(self.pts[pi]);
                    pi += 1;
                }
                Verb::Close => {}
                _ => return None,
            }
        }
        if pts.len() == 5 {
            if (pts[4][0] - pts[0][0]).abs() > 1e-3 || (pts[4][1] - pts[0][1]).abs() > 1e-3 {
                return None;
            }
            pts.pop();
        }
        if pts.len() != 4 {
            return None;
        }
        let eq = |a: f32, b: f32| (a - b).abs() < 1e-3;
        let ok = (eq(pts[0][1], pts[1][1]) && eq(pts[1][0], pts[2][0]) && eq(pts[2][1], pts[3][1]) && eq(pts[3][0], pts[0][0]))
            || (eq(pts[0][0], pts[1][0]) && eq(pts[1][1], pts[2][1]) && eq(pts[2][0], pts[3][0]) && eq(pts[3][1], pts[0][1]));
        if !ok {
            return None;
        }
        let mut r = Rect::EMPTY;
        for p in &pts {
            r.add(p[0], p[1]);
        }
        Some(r)
    }
}
