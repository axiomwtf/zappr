//! guifont.rs — pure-Rust TrueType engine for the wasm GUI (§18.1).
//!
//! The web host has no fontconfig/freetype, and since the loader
//! carries no text logic, no browser fonts either: project
//! `fonts/*.ttf` ride in the archive (pack.rs ships non-source files),
//! this module parses them and rasterizes glyphs straight into the
//! framebuffer. Family names derive from file stems the same way
//! everywhere: the weight suffix after `-` is dropped, the rest is
//! camel-split ("JetBrainsMono" → "JetBrains Mono").
//!
//! Coverage is analytic per scanline (exact x crossings, nonzero
//! winding) with 4 vertical sub-samples, so glyph edges are antialiased
//! against any background without a second pass.

use std::collections::HashMap;
use std::path::PathBuf;

/// Built-in default face: every app gets real text even with no
/// `fonts/` directory. Project fonts load first and win family
/// lookups; this is the fallback for anything they do not cover.
const DEJAVU_SANS: &[u8] = include_bytes!("fonts/DejaVuSans.ttf");

fn u16at(b: &[u8], p: usize) -> u16 {
    u16::from_be_bytes([b[p], b[p + 1]])
}
fn i16at(b: &[u8], p: usize) -> i16 {
    i16::from_be_bytes([b[p], b[p + 1]])
}
fn u32at(b: &[u8], p: usize) -> u32 {
    u32::from_be_bytes([b[p], b[p + 1], b[p + 2], b[p + 3]])
}
/// f2dot14 — the 16-bit signed fixed used by composite transforms
fn f2dot14(b: &[u8], p: usize) -> f32 {
    i16at(b, p) as f32 / 16384.0
}

pub struct Font {
    data: Vec<u8>,
    upem: u16,
    num_glyphs: u16,
    num_hmetrics: u16,
    long_loca: bool,
    cmap: usize,
    loca: usize,
    glyf: usize,
    glyf_len: usize,
    hmtx: usize,
}

impl Font {
    pub fn parse(data: Vec<u8>) -> Option<Font> {
        if data.len() < 12 || &data[0..4] != &[0x00, 0x01, 0x00, 0x00] {
            return None;
        }
        let n = u16at(&data, 4) as usize;
        let table = |tag: &[u8; 4]| -> Option<(usize, usize)> {
            for i in 0..n {
                let rec = 12 + i * 16;
                if rec + 16 > data.len() {
                    return None;
                }
                if &data[rec..rec + 4] == tag {
                    let off = u32at(&data, rec + 8) as usize;
                    let len = u32at(&data, rec + 12) as usize;
                    if off + len <= data.len() {
                        return Some((off, len));
                    }
                    return None;
                }
            }
            None
        };
        let head = table(b"head")?;
        let maxp = table(b"maxp")?;
        let hhea = table(b"hhea")?;
        let hmtx = table(b"hmtx")?.0;
        let cmap = table(b"cmap")?.0;
        let loca = table(b"loca")?.0;
        let glyf = table(b"glyf")?;
        if data.len() < loca + 2 || data.len() < hmtx + 2 {
            return None;
        }
        Some(Font {
            upem: u16at(&data, head.0 + 18).max(16),
            num_glyphs: u16at(&data, maxp.0 + 4),
            num_hmetrics: u16at(&data, hhea.0 + 34),
            long_loca: i16at(&data, head.0 + 50) != 0,
            cmap,
            loca,
            glyf: glyf.0,
            glyf_len: glyf.1,
            hmtx,
            data,
        })
    }

    pub fn upem(&self) -> f32 {
        self.upem as f32
    }

    /// advance width in font units for a glyph id
    pub fn advance(&self, gid: u16) -> u16 {
        if self.num_hmetrics == 0 {
            return 0;
        }
        let i = (gid as usize).min(self.num_hmetrics as usize - 1);
        if self.hmtx + i * 4 + 2 > self.data.len() {
            return 0;
        }
        u16at(&self.data, self.hmtx + i * 4)
    }

    /// unicode → glyph id through the best cmap subtable (format 12
    /// preferred, then 4; anything else maps everything to .notdef)
    pub fn glyph_index(&self, c: char) -> u16 {
        let cp = c as u32;
        let Some(st) = self.subtable() else { return 0 };
        if st + 2 > self.data.len() {
            return 0;
        }
        match u16at(&self.data, st) {
            4 => self.cmap4(cp),
            12 => self.cmap12(cp),
            _ => 0,
        }
    }

    fn subtable(&self) -> Option<usize> {
        let nt = u16at(&self.data, self.cmap + 2) as usize;
        // score: (3,10) and (0,4+) are full unicode; (3,1) is BMP
        let mut best: Option<(i32, usize)> = None;
        for i in 0..nt {
            let rec = self.cmap + 4 + i * 8;
            if rec + 8 > self.data.len() {
                break;
            }
            let pid = u16at(&self.data, rec);
            let eid = u16at(&self.data, rec + 2);
            let off = self.cmap + u32at(&self.data, rec + 4) as usize;
            let score = match (pid, eid) {
                (3, 10) => 3,
                (0, e) if e > 3 => 2,
                (3, 1) | (0, _) => 1,
                _ => 0,
            };
            if off + 4 <= self.data.len() && best.map(|(s, _)| score > s).unwrap_or(true) {
                best = Some((score, off));
            }
        }
        best.map(|(_, off)| off)
    }

    fn cmap4(&self, cp: u32) -> u16 {
        let Some(st) = self.subtable() else { return 0 };
        if st + 14 > self.data.len() {
            return 0;
        }
        let seg = (u16at(&self.data, st + 6) / 2) as usize;
        if seg == 0 {
            return 0;
        }
        let ends = st + 14;
        let starts = ends + seg * 2 + 2;
        let deltas = starts + seg * 2;
        let ranges = deltas + seg * 2;
        for i in 0..seg {
            if ends + i * 2 + 2 > self.data.len() {
                break;
            }
            let end = u16at(&self.data, ends + i * 2);
            if (cp as u32) > end as u32 {
                continue;
            }
            let start = u16at(&self.data, starts + i * 2);
            if (cp as u32) < start as u32 {
                return 0;
            }
            let delta = i16at(&self.data, deltas + i * 2) as i32;
            let ro = u16at(&self.data, ranges + i * 2) as usize;
            if ro == 0 {
                return ((cp as i32 + delta) & 0xffff) as u16;
            }
            let addr = ranges + i * 2 + ro + (cp as usize - start as usize) * 2;
            if addr + 2 > self.data.len() {
                return 0;
            }
            let g = u16at(&self.data, addr);
            if g == 0 {
                return 0;
            }
            return ((g as i32 + delta) & 0xffff) as u16;
        }
        0
    }

    fn cmap12(&self, cp: u32) -> u16 {
        let Some(st) = self.subtable() else { return 0 };
        if st + 16 > self.data.len() {
            return 0;
        }
        let n = u32at(&self.data, st + 12) as usize;
        for i in 0..n {
            let g = st + 16 + i * 12;
            if g + 12 > self.data.len() {
                break;
            }
            let s = u32at(&self.data, g);
            let e = u32at(&self.data, g + 4);
            if cp >= s && cp <= e {
                return (u32at(&self.data, g + 8) + (cp - s)) as u16;
            }
        }
        0
    }

    /// byte range of glyph `gid` inside glyf
    fn glyph_range(&self, gid: u16) -> (usize, usize) {
        let i = gid as usize;
        let at = |k: usize| -> usize {
            if self.long_loca {
                if self.loca + k * 4 + 4 > self.data.len() {
                    return 0;
                }
                u32at(&self.data, self.loca + k * 4) as usize
            } else {
                if self.loca + k * 2 + 2 > self.data.len() {
                    return 0;
                }
                u16at(&self.data, self.loca + k * 2) as usize * 2
            }
        };
        let (s, e) = (at(i), at(i + 1));
        (self.glyf + s.min(self.glyf_len), self.glyf + e.min(self.glyf_len))
    }

    /// flattened polyline contours of a glyph, in font units,
    /// transformed by the 2×3 matrix `m` = [a b c d e f] (row-major,
    /// x' = a·x + c·y + e). Quadratics are flattened 6-fold, which is
    /// smooth at any size the UI asks for. Composites recurse.
    pub fn outline(
        &self,
        gid: u16,
        m: &[f32; 6],
        depth: u32,
        out: &mut Vec<Vec<(f32, f32)>>,
    ) {
        if depth > 4 || gid >= self.num_glyphs.max(1) {
            return;
        }
        let (s, e) = self.glyph_range(gid);
        if s >= e || e > self.data.len() {
            return;
        }
        let nc = i16at(&self.data, s) as i32;
        if nc >= 0 {
            let nc = nc as usize;
            if s + 10 + nc * 2 > e {
                return;
            }
            let ends: Vec<usize> =
                (0..nc).map(|i| u16at(&self.data, s + 10 + i * 2) as usize).collect();
            let npts = match ends.last() {
                Some(&n) => n + 1,
                None => return,
            };
            let mut p = s + 10 + nc * 2;
            if p + 2 > e {
                return;
            }
            let il = u16at(&self.data, p) as usize;
            p += 2 + il;
            // flags, with the repeat expansion
            let mut flags: Vec<u8> = Vec::with_capacity(npts);
            while flags.len() < npts {
                if p >= e {
                    return;
                }
                let f = self.data[p];
                p += 1;
                flags.push(f);
                if f & 0x08 != 0 {
                    if p >= e {
                        return;
                    }
                    let rep = self.data[p];
                    p += 1;
                    for _ in 0..rep {
                        if flags.len() < npts {
                            flags.push(f);
                        }
                    }
                }
            }
            // x deltas, then y deltas (accumulated)
            let mut xs: Vec<i32> = Vec::with_capacity(npts);
            let mut ys: Vec<i32> = Vec::with_capacity(npts);
            let (mut x, mut y) = (0i32, 0i32);
            for &f in &flags {
                match (f & 0x02 != 0, f & 0x10 != 0) {
                    (true, true) => {
                        x += self.data.get(p).copied().unwrap_or(0) as i32;
                        p += 1;
                    }
                    (true, false) => {
                        x -= self.data.get(p).copied().unwrap_or(0) as i32;
                        p += 1;
                    }
                    (false, false) => {
                        x += i16at(&self.data, p) as i32;
                        p += 2;
                    }
                    _ => {}
                }
                xs.push(x);
            }
            for &f in &flags {
                match (f & 0x04 != 0, f & 0x20 != 0) {
                    (true, true) => {
                        y += self.data.get(p).copied().unwrap_or(0) as i32;
                        p += 1;
                    }
                    (true, false) => {
                        y -= self.data.get(p).copied().unwrap_or(0) as i32;
                        p += 1;
                    }
                    (false, false) => {
                        y += i16at(&self.data, p) as i32;
                        p += 2;
                    }
                    _ => {}
                }
                ys.push(y);
            }
            let mut s0 = 0usize;
            for &end in &ends {
                if end >= npts {
                    break;
                }
                let pts: Vec<(f32, f32)> = (s0..=end)
                    .map(|i| (xs[i] as f32, ys[i] as f32))
                    .collect();
                let on: Vec<bool> = (s0..=end).map(|i| flags[i] & 0x01 != 0).collect();
                emit_contour(&pts, &on, m, out);
                s0 = end + 1;
            }
        } else {
            // composite: stack of transformed components
            let mut p = s + 10;
            loop {
                if p + 4 > e {
                    return;
                }
                let fl = u16at(&self.data, p);
                let cg = u16at(&self.data, p + 2);
                p += 4;
                let (a1, a2) = if fl & 0x0001 != 0 {
                    if p + 4 > e {
                        return;
                    }
                    let a = i16at(&self.data, p) as i32;
                    let b = i16at(&self.data, p + 2) as i32;
                    p += 4;
                    (a, b)
                } else {
                    if p + 2 > e {
                        return;
                    }
                    let a = self.data[p] as i8 as i32;
                    let b = self.data[p + 1] as i8 as i32;
                    p += 2;
                    (a, b)
                };
                let mut m2 = [1.0f32, 0.0, 0.0, 1.0, 0.0, 0.0];
                if fl & 0x0008 != 0 {
                    let sc = f2dot14(&self.data, p);
                    p += 2;
                    m2 = [sc, 0.0, 0.0, sc, 0.0, 0.0];
                } else if fl & 0x0040 != 0 {
                    let sx = f2dot14(&self.data, p);
                    let sy = f2dot14(&self.data, p + 2);
                    p += 4;
                    m2 = [sx, 0.0, 0.0, sy, 0.0, 0.0];
                } else if fl & 0x0080 != 0 {
                    m2 = [
                        f2dot14(&self.data, p),
                        f2dot14(&self.data, p + 2),
                        f2dot14(&self.data, p + 4),
                        f2dot14(&self.data, p + 6),
                        0.0,
                        0.0,
                    ];
                    p += 8;
                }
                if fl & 0x0002 != 0 {
                    m2[4] += a1 as f32;
                    m2[5] += a2 as f32;
                } else {
                    return; // point-matching components: not worth it
                }
                let mm = mat_mul(m, &m2);
                self.outline(cg, &mm, depth + 1, out);
                if fl & 0x0020 == 0 {
                    break;
                }
            }
        }
    }
}

fn mat_mul(m1: &[f32; 6], m2: &[f32; 6]) -> [f32; 6] {
    [
        m1[0] * m2[0] + m1[2] * m2[1],
        m1[1] * m2[0] + m1[3] * m2[1],
        m1[0] * m2[2] + m1[2] * m2[3],
        m1[1] * m2[2] + m1[3] * m2[3],
        m1[0] * m2[4] + m1[2] * m2[5] + m1[4],
        m1[1] * m2[4] + m1[3] * m2[5] + m1[5],
    ]
}

fn mid(a: (f32, f32), b: (f32, f32)) -> (f32, f32) {
    ((a.0 + b.0) / 2.0, (a.1 + b.1) / 2.0)
}

fn flatten_quad(out: &mut Vec<(f32, f32)>, p0: (f32, f32), p1: (f32, f32), p2: (f32, f32)) {
    const N: usize = 6;
    for k in 1..=N {
        let t = k as f32 / N as f32;
        let u = 1.0 - t;
        out.push((
            u * u * p0.0 + 2.0 * u * t * p1.0 + t * t * p2.0,
            u * u * p0.1 + 2.0 * u * t * p1.1 + t * t * p2.1,
        ));
    }
}

/// TrueType point list → polyline: on-curve points are lines, off-curve
/// points are quadratic controls with implied midpoints between two
/// consecutive off points.
fn emit_contour(pts: &[(f32, f32)], on: &[bool], m: &[f32; 6], out: &mut Vec<Vec<(f32, f32)>>) {
    let n = pts.len();
    if n == 0 {
        return;
    }
    let t = |p: (f32, f32)| (m[0] * p.0 + m[2] * p.1 + m[4], m[1] * p.0 + m[3] * p.1 + m[5]);
    let mut path: Vec<(f32, f32)> = Vec::new();
    match on.iter().position(|&o| o) {
        Some(si) => {
            let start = t(pts[si]);
            path.push(start);
            // Walk the contour consuming exactly n points: +1 for an
            // on-curve point or an off-curve control whose successor is
            // also off-curve, +2 when an off-curve control is closed by
            // an on-curve point — except when that on-curve point is si
            // itself (already counted as the start), which closes the
            // contour for +1. Terminating on `j == si` is wrong: si can
            // be consumed as a quad endpoint mid-walk, leaving j to
            // cycle forever (the old capacity-overflow hang) or
            // truncating the contour into a bogus closing edge.
            let mut j = (si + 1) % n;
            let mut consumed = 1usize; // si itself
            while consumed < n {
                if on[j] {
                    path.push(t(pts[j]));
                    j = (j + 1) % n;
                    consumed += 1;
                } else {
                    let k = (j + 1) % n;
                    let ctrl = t(pts[j]);
                    let end = if on[k] { t(pts[k]) } else { mid(t(pts[j]), t(pts[k])) };
                    let last = *path.last().unwrap();
                    flatten_quad(&mut path, last, ctrl, end);
                    if on[k] {
                        consumed += if k == si { 1 } else { 2 };
                        j = (k + 1) % n;
                    } else {
                        j = k;
                        consumed += 1;
                    }
                }
            }
            if *path.last().unwrap() != start {
                path.push(start);
            }
        }
        None => {
            // all points off-curve: start at the implied midpoint
            let s0 = mid(t(pts[n - 1]), t(pts[0]));
            path.push(s0);
            for i in 0..n {
                let cur = t(pts[i]);
                let nxt_i = (i + 1) % n;
                let nxt = if nxt_i == 0 { s0 } else { t(pts[nxt_i]) };
                let end = mid(cur, nxt);
                let last = *path.last().unwrap();
                flatten_quad(&mut path, last, cur, end);
            }
        }
    }
    if path.len() >= 3 {
        out.push(path);
    }
}

/* ---------------- the store ---------------- */

pub struct FontStore {
    fonts: Vec<(String, Font)>,
}

impl FontStore {
    /// load `fonts/*.ttf` from the project root (the archive mount on
    /// wasm; the project dir natively). Sorted for determinism.
    /// Resolved against the loaded project root — cwd is not the
    /// project on artifact runs or inside the WASI filesystem.
    pub fn load() -> FontStore {
        let dir = crate::project_root()
            .map(|r| r.join("fonts"))
            .unwrap_or_else(|| PathBuf::from("fonts"));
        let mut paths: Vec<PathBuf> = std::fs::read_dir(&dir)
            .map(|rd| {
                rd.flatten()
                    .map(|e| e.path())
                    .filter(|p| p.extension().map(|x| x == "ttf").unwrap_or(false))
                    .collect()
            })
            .unwrap_or_default();
        paths.sort();
        let mut fonts = Vec::new();
        for path in paths {
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let fam = family_from_stem(stem);
            if let Ok(data) = std::fs::read(&path) {
                if let Some(f) = Font::parse(data) {
                    fonts.push((fam, f));
                }
            }
        }
        // embedded default last: project faces win `locate` lookups
        if let Some(f) = Font::parse(DEJAVU_SANS.to_vec()) {
            fonts.push(("DejaVu Sans".to_string(), f));
        }
        FontStore { fonts }
    }

    pub fn is_empty(&self) -> bool {
        self.fonts.is_empty()
    }

    pub fn find(&self, fam: &str) -> Option<&Font> {
        self.locate(fam).map(|(_, f)| f)
    }

    /// family → (store index, font); the index keys the outline cache.
    /// Unknown families resolve to the embedded DejaVu Sans default —
    /// the bitmap fallback only exists for a store with no fonts at all.
    pub fn locate(&self, fam: &str) -> Option<(usize, &Font)> {
        self.fonts
            .iter()
            .enumerate()
            .find(|(_, (f, _))| f.eq_ignore_ascii_case(fam))
            .or_else(|| {
                self.fonts
                    .iter()
                    .enumerate()
                    .find(|(_, (f, _))| f.eq_ignore_ascii_case("dejavu sans"))
            })
            .map(|(i, (_, f))| (i, f))
    }
}

/// "JetBrainsMono-ExtraBold" → "JetBrains Mono": drop the weight
/// suffix, camel-split the base
fn family_from_stem(stem: &str) -> String {
    let base = stem.split('-').next().unwrap_or(stem);
    let mut fam = String::new();
    for (i, ch) in base.chars().enumerate() {
        if i > 0 && ch.is_ascii_uppercase() {
            fam.push(' ');
        }
        fam.push(ch);
    }
    fam
}

/* ---------------- rasterization ---------------- */

/// one selectable character instance, in framebuffer pixels
#[derive(Clone, Copy)]
pub struct CharBox {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    /// index of the TextOp (line) this char belongs to
    pub line: u32,
    pub ch: char,
}

/// Rasterize one text run into the framebuffer (0xFFrrggbb pixels),
/// pen at `x0`, baseline at `y`. Returns per-char boxes for selection.
/// `cache` memoizes flattened outlines per (font id, glyph id).
pub fn raster_run(
    fb: &mut [u32],
    fbw: u32,
    fbh: u32,
    font: &Font,
    font_id: usize,
    cache: &mut HashMap<(usize, u16), Vec<Vec<(f32, f32)>>>,
    x0: i32,
    baseline: i32,
    px: i32,
    s: &str,
    color: u32,
    line: u32,
) -> Vec<CharBox> {
    let scale = px as f32 / font.upem();
    // ascent matches lib.rs baseline_y so text sits exactly where
    // layout reserved room for it
    let asc = px * 3 / 4;
    let lh = px + px / 4;
    let mut boxes = Vec::with_capacity(s.chars().count());
    let mut pen = x0 as f32;
    for ch in s.chars() {
        let gid = font.glyph_index(ch);
        let adv = font.advance(gid) as f32 * scale;
        let w = (adv.ceil() as i32).max(1);
        boxes.push(CharBox { x: pen as i32, y: baseline - asc, w, h: lh, line, ch });
        if !ch.is_whitespace() && gid != 0 && adv > 0.0 {
            let polys = cache
                .entry((font_id, gid))
                .or_insert_with(|| {
                    let mut out = Vec::new();
                    font.outline(gid, &[1.0, 0.0, 0.0, 1.0, 0.0, 0.0], 0, &mut out);
                    out
                })
                .clone();
            let mut edges: Vec<(f32, f32, f32, f32)> = Vec::new();
            for poly in &polys {
                for i in 0..poly.len() {
                    let a = poly[i];
                    let b = poly[(i + 1) % poly.len()];
                    edges.push((
                        pen + a.0 * scale,
                        baseline as f32 - a.1 * scale,
                        pen + b.0 * scale,
                        baseline as f32 - b.1 * scale,
                    ));
                }
            }
            raster_edges(fb, fbw, fbh, &edges, color);
        }
        pen += adv;
    }
    boxes
}

/// Dot-matrix text — the axiom.site look: every glyph is sampled onto
/// a 7×13 grid (one advance wide, ascender-to-descender tall) and drawn
/// as round dots. A cell lights when the glyph covers ≥45% of it; dots
/// are 0.86 of a pitch across. Same pen/baseline contract as
/// `raster_run`, and the same per-char boxes for selection.
pub fn raster_dots(
    fb: &mut [u32],
    fbw: u32,
    fbh: u32,
    font: &Font,
    font_id: usize,
    cache: &mut HashMap<(usize, u16), Vec<Vec<(f32, f32)>>>,
    x0: i32,
    baseline: i32,
    px: i32,
    s: &str,
    color: u32,
    line: u32,
) -> Vec<CharBox> {
    const COLS: usize = 7;
    const ROWS: usize = 13;
    /// em distance from the grid top down to the baseline
    const TOP_EM: f32 = 0.8;
    /// coverage fraction that lights a cell
    const COV_MIN: f32 = 0.45;
    /// mask pixels per dot cell — the site's 140px sample ≈ 12/cell,
    /// 8 keeps curves honest without burning wasm cycles
    const SS: usize = 8;
    /// dot diameter as a fraction of the cell pitch (radius = half).
    /// The site's stroke is .86 of pitch; our grids verify cell-for-cell
    /// against freetype, so the letterforms are right — the dots just
    /// need enough ink to read at UI sizes. 0.40 radius = 0.80 pitch
    /// diameter: bold like the site, still a visible gap between dots.
    const DOT_F: f32 = 0.40;

    let scale = px as f32 / font.upem();
    let upem = font.upem();
    let mw = (COLS * SS) as u32;
    let mh = (ROWS * SS) as u32;
    let mut mask = vec![0u32; (mw * mh) as usize];
    let mut boxes = Vec::with_capacity(s.chars().count());
    let mut pen = x0 as f32;
    for ch in s.chars() {
        let gid = font.glyph_index(ch);
        let adv = font.advance(gid) as f32 * scale;
        let cell_px = adv / COLS as f32;
        let grid_h = cell_px * ROWS as f32;
        let grid_top = baseline as f32 - TOP_EM * px as f32;
        boxes.push(CharBox {
            x: pen as i32,
            y: grid_top.floor() as i32,
            w: (adv.ceil() as i32).max(1),
            h: grid_h.ceil() as i32,
            line,
            ch,
        });
        if ch.is_whitespace() || gid == 0 || adv <= 1.0 || cell_px <= 0.0 {
            pen += adv;
            continue;
        }
        // font units → mask px: the grid is adv_em wide, so 1em is
        // SS*COLS/adv_em mask px; y flips with the baseline TOP_EM
        // below the grid top
        let adv_em = (adv / px.max(1) as f32).max(0.01);
        let k = (SS * COLS) as f32 / adv_em;
        let m = [k / upem, 0.0, 0.0, -k / upem, 0.0, TOP_EM * k];
        let polys = cache
            .entry((font_id, gid))
            .or_insert_with(|| {
                let mut out = Vec::new();
                font.outline(gid, &[1.0, 0.0, 0.0, 1.0, 0.0, 0.0], 0, &mut out);
                out
            })
            .clone();
        let mut edges: Vec<(f32, f32, f32, f32)> = Vec::new();
        for poly in &polys {
            for i in 0..poly.len() {
                let a = poly[i];
                let b = poly[(i + 1) % poly.len()];
                let tx = |p: (f32, f32)| {
                    (m[0] * p.0 + m[2] * p.1 + m[4], m[1] * p.0 + m[3] * p.1 + m[5])
                };
                let (ax, ay) = tx(a);
                let (bx, by) = tx(b);
                edges.push((ax, ay, bx, by));
            }
        }
        for v in mask.iter_mut() {
            *v = 0;
        }
        raster_edges(&mut mask, mw, mh, &edges, 0xffffff);
        // floor keeps dots visible when the cell pitch drops under ~1px
        // (nav/button sizes): below that a "dot" is a faint sub-pixel
        // smudge, not a circle
        let r = (DOT_F * cell_px).max(0.45);
        for row in 0..ROWS {
            for col in 0..COLS {
                let mut sum = 0u32;
                for yy in row * SS..(row + 1) * SS {
                    let base = yy * mw as usize + col * SS;
                    for xx in 0..SS {
                        sum += (mask[base + xx] >> 16) & 255;
                    }
                }
                if sum as f32 / (SS * SS * 255) as f32 >= COV_MIN {
                    let cx = pen + (col as f32 + 0.5) * cell_px;
                    let cy = grid_top + (row as f32 + 0.5) * cell_px;
                    dot_px(fb, fbw, fbh, cx, cy, r, color);
                }
            }
        }
        pen += adv;
    }
    boxes
}

/// one round dot, 4×4 sub-sampled coverage blended over the fb —
/// the SVG round-cap equivalent
fn dot_px(fb: &mut [u32], fbw: u32, fbh: u32, cx: f32, cy: f32, r: f32, color: u32) {
    if r <= 0.0 {
        return;
    }
    let x0 = (cx - r).floor().max(0.0) as i32;
    let x1 = (cx + r).ceil().min(fbw as f32) as i32;
    let y0 = (cy - r).floor().max(0.0) as i32;
    let y1 = (cy + r).ceil().min(fbh as f32) as i32;
    let r2 = r * r;
    let (cr, cg, cb) =
        (((color >> 16) & 255) as f32, ((color >> 8) & 255) as f32, (color & 255) as f32);
    for y in y0..y1 {
        for x in x0..x1 {
            let mut cov = 0f32;
            for sy in 0..4 {
                for sx in 0..4 {
                    let dx = x as f32 + (sx as f32 + 0.5) / 4.0 - cx;
                    let dy = y as f32 + (sy as f32 + 0.5) / 4.0 - cy;
                    if dx * dx + dy * dy <= r2 {
                        cov += 1.0 / 16.0;
                    }
                }
            }
            if cov <= 0.0 {
                continue;
            }
            let p = &mut fb[y as usize * fbw as usize + x as usize];
            let d = *p;
            let dr = ((d >> 16) & 255) as f32;
            let dg = ((d >> 8) & 255) as f32;
            let db = (d & 255) as f32;
            let rr = (dr + (cr - dr) * cov) as u32;
            let gg = (dg + (cg - dg) * cov) as u32;
            let bb = (db + (cb - db) * cov) as u32;
            *p = 0xff00_0000 | (rr << 16) | (gg << 8) | bb;
        }
    }
}

/// analytic scanline fill: exact x crossings, nonzero winding, 4
/// vertical sub-samples → alpha coverage per pixel, blended over the
/// existing framebuffer content
fn raster_edges(fb: &mut [u32], fbw: u32, fbh: u32, edges: &[(f32, f32, f32, f32)], color: u32) {
    if edges.is_empty() || fbw == 0 || fbh == 0 {
        return;
    }
    let (mut y0f, mut y1f) = (f32::MAX, f32::MIN);
    for &(_, ey0, _, ey1) in edges {
        y0f = y0f.min(ey0).min(ey1);
        y1f = y1f.max(ey0).max(ey1);
    }
    let y0 = (y0f.floor() as i32).max(0);
    let y1 = (y1f.ceil() as i32).min(fbh as i32 - 1);
    if y0 > y1 {
        return;
    }
    let mut row = vec![0f32; fbw as usize];
    let mut xs: Vec<f32> = Vec::new();
    let mut dirs: Vec<i32> = Vec::new();
    let (cr, cg, cb) = (((color >> 16) & 255) as f32, ((color >> 8) & 255) as f32, (color & 255) as f32);
    for py in y0..=y1 {
        for v in row.iter_mut() {
            *v = 0.0;
        }
        for s in 0..4 {
            let yy = py as f32 + (s as f32 + 0.5) / 4.0;
            xs.clear();
            dirs.clear();
            for &(ex0, ey0, ex1, ey1) in edges {
                if (ey0 <= yy) != (ey1 <= yy) {
                    let t = (yy - ey0) / (ey1 - ey0);
                    xs.push(ex0 + t * (ex1 - ex0));
                    dirs.push(if ey1 > ey0 { 1 } else { -1 });
                }
            }
            // nonzero winding over x-sorted crossings
            let mut idx: Vec<usize> = (0..xs.len()).collect();
            idx.sort_by(|&a, &b| xs[a].partial_cmp(&xs[b]).unwrap_or(std::cmp::Ordering::Equal));
            let mut acc = 0i32;
            let mut span = 0f32;
            for &i in &idx {
                let before = acc;
                acc += dirs[i];
                if before == 0 && acc != 0 {
                    span = xs[i];
                } else if before != 0 && acc == 0 {
                    add_span(&mut row, span, xs[i], 0.25, fbw);
                }
            }
        }
        for x in 0..fbw as usize {
            let cov = row[x];
            if cov <= 0.0 {
                continue;
            }
            let cov = cov.min(1.0);
            let p = &mut fb[py as usize * fbw as usize + x];
            let d = *p;
            let dr = ((d >> 16) & 255) as f32;
            let dg = ((d >> 8) & 255) as f32;
            let db = (d & 255) as f32;
            let r = (dr + (cr - dr) * cov) as u32;
            let g = (dg + (cg - dg) * cov) as u32;
            let b = (db + (cb - db) * cov) as u32;
            *p = 0xff00_0000 | (r << 16) | (g << 8) | b;
        }
    }
}

fn add_span(row: &mut [f32], xa: f32, xb: f32, w: f32, fbw: u32) {
    if xb <= xa {
        return;
    }
    let x0 = xa.floor().max(0.0);
    let x1 = xb.ceil().min(fbw as f32);
    if x1 <= x0 {
        return;
    }
    for px in x0 as usize..x1 as usize {
        let lo = xa.max(px as f32);
        let hi = xb.min(px as f32 + 1.0);
        if hi > lo {
            row[px] += (hi - lo) * w;
        }
    }
}
