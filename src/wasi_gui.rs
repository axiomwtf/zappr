//! wasi/web GUI backend: the wasm host cannot block on a native event
//! loop, so `zap_gui_attach` registers the marshalled tree and returns;
//! the loader then drives the loop: `zap_gui_feed` queues pointer
//! events, `zap_gui_step` (called once per animation frame) applies
//! them, re-renders into an exported framebuffer, and reports damage
//! rects for `efficientRedraw`. Everything visual — fonts, glyphs,
//! text layout, selection — is Rust here; the loader only uploads
//! pixels and mirrors the finalized selection to the clipboard.

use super::guifont::{raster_dots, raster_run, CharBox, FontStore};
use super::{diff_damage, fire_click, hit_test, layout_paint, draw_text, TextOut, Gui,
            ZInvokeCb, ZRefreshCb, ZUiC};
use std::cell::UnsafeCell;
use std::collections::HashMap;

const KIND_MOVE: i32 = 0;
const KIND_DOWN: i32 = 1;
const KIND_UP: i32 = 2;

/// Web text engine (§18.1): layout measures with real glyph advances
/// from the Rust font store and records TextOps; paint then rasterizes
/// them into the framebuffer itself (guifont). Project `fonts/*.ttf`
/// win family lookups; anything else resolves to the embedded
/// DejaVu Sans, with the builtin bitmap font as last resort.
struct WebText;
impl TextOut for WebText {
    fn external(&self) -> bool { true }
    fn line_h(&self, px: i32) -> i32 { px + px / 4 }
    fn measure(&self, fam: &str, px: i32, s: &str) -> (i32, i32) {
        let lh = px + px / 4;
        if let Some(f) = fonts().find(fam) {
            let sc = px as f32 / f.upem();
            let w: f32 = s
                .chars()
                .map(|c| f.advance(f.glyph_index(c)) as f32 * sc)
                .sum();
            (w.ceil() as i32 + 1, lh)
        } else {
            let sc = ((px.max(8) + 7) / 8).max(1) as i32;
            (s.chars().count() as i32 * 9 * sc, lh)
        }
    }
}

struct WasiGui {
    root: *mut ZUiC,
    invoke: ZInvokeCb,
    refresh: ZRefreshCb,
    efficient: bool,
    /// frameRate hard lock (§16.2): 0 = auto (every rAF step renders)
    frame_ms: u32,
    /// last frame production time, for the hard lock
    last_frame: Option<std::time::Instant>,
    g: Gui,
    prev: Vec<u32>,
    /// per-char boxes of the last rendered frame — the selection model
    glyphs: Vec<CharBox>,
    /// selection drag: anchor point (down), head follows the pointer
    sel_anchor: Option<(i32, i32)>,
    sel_head: (i32, i32),
    /// active selection highlight rects (fb px), survives mouseup
    sel_rects: Vec<(i32, i32, i32, i32)>,
    events: Vec<(i32, i32, i32)>,
    had_press: bool,
    /// a frame is owed (set by attach and after each event batch)
    pending: bool,
}

struct Shared(UnsafeCell<Option<Box<WasiGui>>>, UnsafeCell<Vec<u32>>,
              UnsafeCell<Vec<u8>>, UnsafeCell<u32>,
              UnsafeCell<Option<FontStore>>,
              UnsafeCell<Option<HashMap<(usize, u16), Vec<Vec<(f32, f32)>>>>>);
unsafe impl Sync for Shared {}
static SHARED: Shared = Shared(UnsafeCell::new(None), UnsafeCell::new(Vec::new()),
                               UnsafeCell::new(Vec::new()), UnsafeCell::new(0),
                               UnsafeCell::new(None), UnsafeCell::new(None));

unsafe fn wg() -> &'static mut WasiGui {
    unsafe { &mut *(*SHARED.0.get()).as_mut().unwrap() }
}

/// lazily parsed `fonts/*.ttf` from the project root
fn fonts() -> &'static FontStore {
    unsafe {
        (*SHARED.4.get()).get_or_insert_with(FontStore::load)
    }
}

fn glyph_cache() -> &'static mut HashMap<(usize, u16), Vec<Vec<(f32, f32)>>> {
    unsafe { (*SHARED.5.get()).get_or_insert_with(HashMap::new) }
}

/// Rasterize the recorded TextOps straight into the framebuffer and
/// collect the per-char boxes selection works over.
unsafe fn paint_texts(g: &mut Gui) -> Vec<CharBox> {
    let mut boxes = Vec::new();
    let texts = std::mem::take(&mut g.texts);
    for (li, op) in texts.iter().enumerate() {
        let line = li as u32;
        match fonts().locate(&op.fam) {
            Some((id, f)) => {
                if op.dot {
                    boxes.extend(raster_dots(&mut g.fb, g.fb_w, g.fb_h, f, id,
                                             glyph_cache(), op.x, op.y, op.px,
                                             &op.s, op.color, line));
                } else {
                    boxes.extend(raster_run(&mut g.fb, g.fb_w, g.fb_h, f, id,
                                            glyph_cache(), op.x, op.y, op.px,
                                            &op.s, op.color, line));
                }
            }
            None => {
                // builtin 8x8 bitmap fallback, scaled to the request
                let sc = ((op.px.max(8) + 7) / 8).max(1) as i32;
                let lh = op.px + op.px / 4;
                let asc = op.px * 3 / 4;
                let mut cx = op.x;
                for ch in op.s.chars() {
                    boxes.push(CharBox { x: cx, y: op.y - asc, w: 9 * sc, h: lh,
                                         line, ch });
                    draw_text(g, cx, op.y - asc, &ch.to_string(), op.color, sc as usize);
                    cx += 9 * sc;
                }
            }
        }
    }
    g.texts = texts;
    boxes
}

/// XOR the selection rects into the framebuffer — 1-bit inversion, the
/// same highlight the native backends get from the compositor
fn apply_selection(g: &mut Gui, rects: &[(i32, i32, i32, i32)]) {
    for &(rx, ry, rw, rh) in rects {
        let x0 = rx.max(0);
        let y0 = ry.max(0);
        let x1 = (rx + rw).min(g.fb_w as i32);
        let y1 = (ry + rh).min(g.fb_h as i32);
        for y in y0..y1 {
            for x in x0..x1 {
                let p = &mut g.fb[y as usize * g.fb_w as usize + x as usize];
                *p ^= 0x00ff_ffff;
            }
        }
    }
}

/// Render the current tree into g.fb and compute damage vs prev.
/// Text is rasterized into the fb first, so pixel diffing covers it
/// like everything else. Returns the number of damage rects.
unsafe fn render_frame(st: &mut WasiGui) -> usize {
    let mut root = st.root;
    unsafe { super::refresh_root(&mut root, st.refresh) };
    st.root = root;
    let w = st.g.fb_w as usize;
    let h = st.g.fb_h as usize;
    if st.g.fb.len() != w * h {
        st.g.fb = vec![0u32; w * h];
        st.prev = vec![0u32; w * h];
    }
    layout_paint(&mut st.g, st.root, &WebText);
    st.glyphs = unsafe { paint_texts(&mut st.g) };
    apply_selection(&mut st.g, &st.sel_rects);
    let rects: Vec<(u32, u32, u32, u32)> = if st.efficient {
        diff_damage(&st.g.fb, &st.prev, w, h)
    } else {
        vec![(0, 0, st.g.fb_w, st.g.fb_h)]
    };
    st.prev.copy_from_slice(&st.g.fb);
    unsafe {
        let d = &mut *SHARED.1.get();
        d.clear();
        for r in &rects {
            d.extend_from_slice(&[r.0, r.1, r.2, r.3]);
        }
    }
    rects.len()
}

/// Compute highlight rects and the selected string from the last
/// frame's char boxes and a drag rect. Lines (TextOps) are ordered by
/// their y; chars within a line by x.
fn selection_from(boxes: &[CharBox], x0: i32, y0: i32, x1: i32, y1: i32)
    -> (Vec<(i32, i32, i32, i32)>, String)
{
    let (rx0, rx1) = (x0.min(x1), x0.max(x1));
    let (ry0, ry1) = (y0.min(y1), y0.max(y1));
    // group selected chars by line, keeping first-seen line order
    let mut lines: Vec<(u32, i32, Vec<(i32, char)>)> = Vec::new();
    let mut rects = Vec::new();
    for b in boxes {
        let bx1 = b.x + b.w;
        let by1 = b.y + b.h;
        if bx1 > rx0 && b.x < rx1 && by1 > ry0 && b.y < ry1 {
            rects.push((b.x, b.y, b.w, b.h));
            match lines.iter_mut().find(|(l, _, _)| *l == b.line) {
                Some((_, _, v)) => v.push((b.x, b.ch)),
                None => lines.push((b.line, b.y, vec![(b.x, b.ch)])),
            }
        }
    }
    lines.sort_by_key(|(_, y, _)| *y);
    let text = lines
        .iter_mut()
        .map(|(_, _, v)| {
            v.sort_by_key(|(x, _)| *x);
            v.iter().map(|(_, c)| c).collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    (rects, text)
}

fn set_selection(st: &mut WasiGui, rects: Vec<(i32, i32, i32, i32)>, text: String) {
    if text != st.sel_text() {
        unsafe {
            let cur = *SHARED.3.get();
            *SHARED.3.get() = cur.wrapping_add(1);
            let b = &mut *SHARED.2.get();
            b.clear();
            b.extend_from_slice(text.as_bytes());
        }
    }
    st.sel_rects = rects;
}

impl WasiGui {
    fn sel_text(&self) -> String {
        unsafe { String::from_utf8_lossy(&*SHARED.2.get()).into_owned() }
    }
}

/// JS calls this once after `_start` resolves; nonzero → GUI mode.
#[unsafe(no_mangle)]
pub extern "C" fn zap_gui_active() -> i32 {
    unsafe { if (*SHARED.0.get()).is_some() { 1 } else { 0 } }
}

/// Called by the interpreter bridge instead of the blocking
/// `zap_gui_run` on wasi. Paints the first frame and returns; the
/// loader owns the event loop from here on.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn zap_gui_attach(
    root: *mut ZUiC,
    invoke: ZInvokeCb,
    refresh: ZRefreshCb,
    w: i32,
    h: i32,
    efficient: i32,
    frame_ms: i32,
) -> i32 {
    unsafe {
        if root.is_null() || (*SHARED.0.get()).is_some() {
            return 0;
        }
        let (w, h) = (w.max(1) as u32, h.max(1) as u32);
        let st = Box::new(WasiGui {
            root,
            invoke,
            refresh,
            efficient: efficient != 0,
            frame_ms: frame_ms.max(0) as u32,
            last_frame: None,
            g: Gui {
                fb_w: w,
                fb_h: h,
                fb: vec![0u32; (w * h) as usize],
                laid: Vec::new(),
                texts: Vec::new(),
                mouse: (-1, -1),
                mouse_down: false,
                hover: None,
                dot_matrix: false,
            },
            prev: vec![0u32; (w * h) as usize],
            glyphs: Vec::new(),
            sel_anchor: None,
            sel_head: (0, 0),
            sel_rects: Vec::new(),
            events: Vec::new(),
            had_press: false,
            pending: true,
        });
        // no pre-render: the first zap_gui_step produces the frame
        // (diffing against the zeroed prev buffer yields full damage)
        *SHARED.0.get() = Some(st);
        1
    }
}

/// Queue a pointer event from the loader. kind: 0=move, 1=down, 2=up;
/// coords are framebuffer pixels.
#[unsafe(no_mangle)]
pub extern "C" fn zap_gui_feed(x: i32, y: i32, kind: i32) {
    unsafe {
        if (*SHARED.0.get()).is_none() {
            return;
        }
        wg().events.push((x, y, kind));
    }
}

/// One animation-frame step: drain queued events (pointer, click,
/// selection drag), re-render if anything changed. Returns the
/// damage-rect count for the frame just produced (0 → nothing new).
#[unsafe(no_mangle)]
pub extern "C" fn zap_gui_step() -> i32 {
    unsafe {
        if (*SHARED.0.get()).is_none() {
            return 0;
        }
        let st = wg();
        // frameRate hard lock (§16.2): rAF may tick faster than the lock —
        // skip steps until the configured interval has passed
        if st.frame_ms > 0 {
            let due = st
                .last_frame
                .map(|t| t.elapsed().as_millis() >= st.frame_ms as u128)
                .unwrap_or(true);
            if !due {
                return 0;
            }
            st.last_frame = Some(std::time::Instant::now());
        }
        if st.events.is_empty() && !st.pending {
            return 0;
        }
        st.pending = false;
        let events = std::mem::take(&mut st.events);
        for (x, y, kind) in events {
            st.g.mouse = (x, y);
            match kind {
                // hover follows the pointer, exactly like the wayland
                // pump — drives both hover styling and the cursor export
                KIND_MOVE => {
                    let hov = hit_test(&st.g, x, y);
                    if hov != st.g.hover {
                        st.g.hover = hov;
                    }
                    if st.sel_anchor.is_some() {
                        st.sel_head = (x, y);
                    }
                }
                KIND_DOWN => {
                    st.g.mouse_down = true;
                    st.had_press = true;
                    // a press starts a new drag: any active selection
                    // clears (rendering drops the highlight next frame)
                    if st.sel_anchor.is_none() {
                        st.sel_anchor = Some((x, y));
                        st.sel_head = (x, y);
                        set_selection(st, Vec::new(), String::new());
                    }
                }
                KIND_UP => {
                    st.g.mouse_down = false;
                    if let Some(a) = st.sel_anchor.take() {
                        let (rects, text) =
                            selection_from(&st.glyphs, a.0, a.1, x, y);
                        set_selection(st, rects, text);
                    }
                    if st.had_press {
                        st.had_press = false;
                        if let Some(el) = hit_test(&st.g, x, y) {
                            fire_click(el, st.invoke);
                        }
                    }
                }
                _ => {}
            }
        }
        let n = render_frame(st);
        n as i32
    }
}

/// Byte pointer to the RGBA-order framebuffer (w*h*4 bytes at
/// `zap_gui_size` dimensions). Pixel format is 0xAARRGGBB stored
/// little-endian → bytes are B,G,R,A; the loader swizzles to RGBA.
#[unsafe(no_mangle)]
pub extern "C" fn zap_gui_fb() -> usize {
    unsafe {
        if (*SHARED.0.get()).is_none() {
            return 0;
        }
        wg().g.fb.as_ptr() as usize
    }
}

/// Packed framebuffer size: low 32 bits = width, high 32 = height.
#[unsafe(no_mangle)]
pub extern "C" fn zap_gui_size() -> u64 {
    unsafe {
        if (*SHARED.0.get()).is_none() {
            return 0;
        }
        let g = &wg().g;
        (g.fb_w as u64) | ((g.fb_h as u64) << 32)
    }
}

/// Pointer to the damage-rect array (x,y,w,h u32 quads).
#[unsafe(no_mangle)]
pub extern "C" fn zap_gui_damage_ptr() -> usize {
    unsafe { (*SHARED.1.get()).as_ptr() as usize }
}

/// Byte pointer to the finalized selection's UTF-8 text. The loader
/// mirrors it to the clipboard when `zap_gui_selection_seq` changes.
#[unsafe(no_mangle)]
pub extern "C" fn zap_gui_selection_ptr() -> usize {
    unsafe { (*SHARED.2.get()).as_ptr() as usize }
}

/// Byte length of the selection text.
#[unsafe(no_mangle)]
pub extern "C" fn zap_gui_selection_len() -> usize {
    unsafe { (*SHARED.2.get()).len() }
}

/// Bumped whenever the selection text changes (including clearing).
#[unsafe(no_mangle)]
pub extern "C" fn zap_gui_selection_seq() -> u32 {
    unsafe { *SHARED.3.get() }
}

/// Cursor the platform should show over the hovered element:
/// 0 = arrow, 1 = hand (over clickables) — same rule as wayland.
/// The loader polls this once per frame and maps it to CSS cursors.
#[unsafe(no_mangle)]
pub extern "C" fn zap_gui_cursor() -> i32 {
    unsafe {
        if (*SHARED.0.get()).is_none() {
            return 0;
        }
        match wg().g.hover {
            Some(el) => super::zui_clickable(el) as i32,
            None => 0,
        }
    }
}

/// Resize the framebuffer (window resize on web). The next
/// zap_gui_step re-lays-out and re-paints at the new size; the diff
/// baseline resets so the full frame reports as damage.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn zap_gui_resize(w: i32, h: i32) {
    unsafe {
        if (*SHARED.0.get()).is_none() {
            return;
        }
        let st = wg();
        let (w, h) = (w.max(1) as u32, h.max(1) as u32);
        if w == st.g.fb_w && h == st.g.fb_h {
            return;
        }
        st.g.fb_w = w;
        st.g.fb_h = h;
        st.g.fb = vec![0u32; (w * h) as usize];
        st.prev = vec![0u32; (w * h) as usize];
        st.g.laid.clear();
        st.g.texts.clear();
        st.glyphs.clear();
        st.sel_rects.clear();
        st.g.mouse = (-1, -1);
        st.g.hover = None;
        st.pending = true;
    }
}
