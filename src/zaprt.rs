//! zaprt — C-ABI runtime for natively compiled Zappr artifacts (§16, §18.1).
//!
//! Compiled programs call these `zaprt_*` entry points from LLVM-generated
//! code; the same archive (crate-type staticlib) carries the native
//! renderer — this crate's Wayland / Win32 backends — so a built artifact
//! needs nothing external but libc. Click/input handlers are compiled
//! function pointers registered on elements and invoked by the event loop
//! with the C ABI `void (*)(ptr env, ptr event_box)`.
//!
//! Element values cross the ABI as 32-byte boxes with tag 9 (UI); a holds
//! the element id in the registry (1-based). The registry keeps every
//! element alive for the process lifetime — the renderer holds the tree,
//! handlers can fire at any time.

use crate::{zap_gui_run, ZInvokeCb, ZKeyCb, ZPairC, ZRefreshCb, ZUiC, ZValC, ZValU, ZVecC,
    Z_BOOL, Z_FLOAT, Z_FUNC, Z_INT, Z_LIST, Z_NOTHING, Z_STR, Z_TUPLE};
use std::cell::RefCell;
use std::ffi::{c_char, c_void, CStr, CString};
use std::sync::{Arc, Mutex, OnceLock};

/// Box tag for UI element values (llgen RUNTIME_LL must agree).
pub const ZAP_UI_TAG: i64 = 9;

/// The runtime box ABI (llgen RUNTIME_LL).
#[repr(C)]
pub struct ZapBox {
    pub rc: i64,
    pub tag: i64,
    pub a: i64,
    pub b: i64,
}

unsafe extern "C" {
    fn malloc(n: usize) -> *mut c_void;
}

unsafe fn box_new(tag: i64, a: i64, b: i64) -> *mut ZapBox {
    unsafe {
        let m = malloc(32) as *mut ZapBox;
        (*m).rc = 1;
        (*m).tag = tag;
        (*m).a = a;
        (*m).b = b;
        m
    }
}

/// The immortal nothing box — same contract as the IR's @zap_nothing.
static ZAPRT_NOTHING: ZapBox = ZapBox { rc: -1, tag: 0, a: 0, b: 0 };

/// Prop values as the native element model sees them (a small subset of
/// the interpreter's Value — props are strings, numbers and bools).
#[derive(Clone, Debug)]
pub enum PropVal {
    Nothing,
    Int(i128),
    Float(f64),
    Bool(bool),
    Str(String),
}

/// A compiled click/input handler: function pointer + capture array.
#[derive(Clone, Copy, Debug)]
pub struct NativeHandler {
    pub fp: usize,
    pub env: usize,
}

/// One UI element in a natively built program.
pub struct NativeEl {
    pub kind: String,
    pub props: Vec<(String, PropVal)>,
    pub children: Vec<Arc<Mutex<NativeEl>>>,
    pub handlers: Vec<(String, NativeHandler)>,
    pub dirty: bool,
}

impl NativeEl {
    fn new(kind: &str) -> Self {
        NativeEl {
            kind: kind.to_string(),
            props: Vec::new(),
            children: Vec::new(),
            handlers: Vec::new(),
            dirty: true,
        }
    }

    fn set(&mut self, name: &str, v: PropVal) {
        if let Some((_, slot)) = self.props.iter_mut().find(|(n, _)| n == name) {
            *slot = v;
        } else {
            self.props.push((name.to_string(), v));
        }
        self.dirty = true;
    }

    fn get(&self, name: &str) -> PropVal {
        self.props
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.clone())
            .unwrap_or(PropVal::Nothing)
    }
}

/// Every element ever created, index+1 = box id. Windows are the first
/// entries; ui.run falls back to the first window when called with nothing.
fn registry() -> &'static Mutex<Vec<Arc<Mutex<NativeEl>>>> {
    static R: OnceLock<Mutex<Vec<Arc<Mutex<NativeEl>>>>> = OnceLock::new();
    R.get_or_init(|| Mutex::new(Vec::new()))
}

fn el_by_id(id: i64) -> Option<Arc<Mutex<NativeEl>>> {
    if id < 1 {
        return None;
    }
    registry().lock().unwrap().get((id - 1) as usize).cloned()
}

fn id_of(el: &Arc<Mutex<NativeEl>>) -> i64 {
    let key = Arc::as_ptr(el) as usize;
    let reg = registry().lock().unwrap();
    for (i, e) in reg.iter().enumerate() {
        if Arc::as_ptr(e) as usize == key {
            return (i + 1) as i64;
        }
    }
    0
}

/* ---------- box <-> PropVal ---------- */

unsafe fn box_to_prop(b: *const ZapBox) -> PropVal {
    unsafe {
        match (*b).tag {
            1 => PropVal::Int(((*b).a as u64 as i128) | (((*b).b as i128) << 64)),
            2 => PropVal::Float(f64::from_bits((*b).a as u64)),
            3 => PropVal::Bool((*b).a != 0),
            4 => {
                let p = (*b).a as *const c_char;
                let n = (*b).b as usize;
                if p.is_null() {
                    PropVal::Str(String::new())
                } else {
                    let bytes = std::slice::from_raw_parts(p as *const u8, n);
                    PropVal::Str(String::from_utf8_lossy(bytes).into_owned())
                }
            }
            _ => PropVal::Nothing,
        }
    }
}

unsafe fn prop_to_box(p: &PropVal) -> *mut ZapBox {
    unsafe {
        match p {
            PropVal::Nothing => &ZAPRT_NOTHING as *const ZapBox as *mut ZapBox,
            PropVal::Int(i) => box_new(1, (*i as u64) as i64, ((*i as u128) >> 64) as u64 as i64),
            PropVal::Float(f) => box_new(2, f.to_bits() as i64, 0),
            PropVal::Bool(b) => {
                if *b {
                    &ZAPRT_TRUE as *const ZapBox as *mut ZapBox
                } else {
                    &ZAPRT_FALSE as *const ZapBox as *mut ZapBox
                }
            }
            PropVal::Str(s) => {
                let bytes = s.as_bytes();
                let buf = malloc(bytes.len() + 1) as *mut u8;
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), buf, bytes.len());
                *buf.add(bytes.len()) = 0;
                box_new(4, buf as i64, bytes.len() as i64)
            }
        }
    }
}

static ZAPRT_TRUE: ZapBox = ZapBox { rc: -1, tag: 3, a: 1, b: 0 };
static ZAPRT_FALSE: ZapBox = ZapBox { rc: -1, tag: 3, a: 0, b: 0 };

fn el_box(el: &Arc<Mutex<NativeEl>>) -> *mut ZapBox {
    let id = id_of(el);
    if id == 0 {
        // unregistered element: register on demand so the id is stable
        registry().lock().unwrap().push(el.clone());
        return el_box(el);
    }
    unsafe { box_new(ZAP_UI_TAG, id, 0) }
}

fn require_ui(b: *const ZapBox) -> Result<Arc<Mutex<NativeEl>>, &'static str> {
    unsafe {
        if (*b).tag != ZAP_UI_TAG {
            return Err("type error: not a ui element");
        }
    }
    el_by_id(unsafe { (*b).a }).ok_or("type error: ui element gone")
}

/* ---------- zaprt_* C entry points (borrowing; args released by codegen) ---------- */

#[unsafe(no_mangle)]
pub unsafe extern "C" fn zaprt_write(p: *const c_char, n: usize, err: i64) {
    unsafe {
        if p.is_null() {
            return;
        }
        let bytes = std::slice::from_raw_parts(p as *const u8, n);
        use std::io::Write;
        let out = std::io::stdout();
        let mut out = out.lock();
        let eout = std::io::stderr();
        let mut eout = eout.lock();
        if err != 0 {
            let _ = eout.write_all(bytes);
            let _ = eout.flush();
        } else {
            let _ = out.write_all(bytes);
            let _ = out.flush();
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn zaprt_ui_window(
    title: *const ZapBox,
    w: *const ZapBox,
    h: *const ZapBox,
) -> *mut ZapBox {
    unsafe {
        let mut el = NativeEl::new("window");
        let t = match box_to_prop(title) {
            PropVal::Str(s) => s,
            other => display_of(&other),
        };
        el.set("title", PropVal::Str(t));
        el.set("width", int_or(&box_to_prop(w), 800));
        el.set("height", int_or(&box_to_prop(h), 600));
        let rc = Arc::new(Mutex::new(el));
        registry().lock().unwrap().push(rc.clone());
        el_box(&rc)
    }
}

fn display_of(p: &PropVal) -> String {
    match p {
        PropVal::Nothing => "nothing".into(),
        PropVal::Int(i) => i.to_string(),
        PropVal::Float(f) => {
            if f.fract() == 0.0 && f.is_finite() {
                format!("{f:.1}")
            } else {
                format!("{f}")
            }
        }
        PropVal::Bool(b) => b.to_string(),
        PropVal::Str(s) => s.clone(),
    }
}

fn int_or(p: &PropVal, d: i128) -> PropVal {
    match p {
        PropVal::Int(i) => PropVal::Int(*i),
        PropVal::Float(f) => PropVal::Int(*f as i128),
        _ => PropVal::Int(d),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn zaprt_ui_add(
    parent: *const ZapBox,
    kind: *const ZapBox,
    arg: *const ZapBox,
) -> *mut ZapBox {
    unsafe {
        let pel = match require_ui(parent) {
            Ok(e) => e,
            Err(m) => return type_panic(m),
        };
        let k = match box_to_prop(kind) {
            PropVal::Str(s) => s,
            _ => return type_panic("type error: ui.add needs a kind string"),
        };
        let mut el = NativeEl::new(&k);
        if !arg.is_null() {
            let v = box_to_prop(arg);
            match k.as_str() {
                "text" | "label" | "button" | "heading" => el.set("text", v),
                "input" => el.set("placeholder", v),
                _ => el.set("value", v),
            }
        }
        let rc = Arc::new(Mutex::new(el));
        registry().lock().unwrap().push(rc.clone());
        pel.lock().unwrap().children.push(rc.clone());
        pel.lock().unwrap().dirty = true;
        el_box(&rc)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn zaprt_ui_set(
    el: *const ZapBox,
    name: *const ZapBox,
    val: *const ZapBox,
) -> *mut ZapBox {
    unsafe {
        let e = match require_ui(el) {
            Ok(e) => e,
            Err(m) => return type_panic(m),
        };
        let n = match box_to_prop(name) {
            PropVal::Str(s) => s,
            _ => return type_panic("type error: property name must be a string"),
        };
        e.lock().unwrap().set(&n, box_to_prop(val));
        &ZAPRT_NOTHING as *const ZapBox as *mut ZapBox
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn zaprt_ui_get(el: *const ZapBox, name: *const ZapBox) -> *mut ZapBox {
    unsafe {
        let e = match require_ui(el) {
            Ok(e) => e,
            Err(m) => return type_panic(m),
        };
        let n = match box_to_prop(name) {
            PropVal::Str(s) => s,
            _ => return type_panic("type error: property name must be a string"),
        };
        let v = e.lock().unwrap().get(&n);
        prop_to_box(&v)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn zaprt_ui_on(
    el: *const ZapBox,
    event: *const ZapBox,
    fnptr: *const c_void,
    env: *const c_void,
) -> *mut ZapBox {
    unsafe {
        let e = match require_ui(el) {
            Ok(e) => e,
            Err(m) => return type_panic(m),
        };
        let ev = match box_to_prop(event) {
            PropVal::Str(s) => s,
            _ => return type_panic("type error: event name must be a string"),
        };
        let h = NativeHandler { fp: fnptr as usize, env: env as usize };
        let mut b = e.lock().unwrap();
        b.handlers.push((ev, h));
        b.dirty = true;
        &ZAPRT_NOTHING as *const ZapBox as *mut ZapBox
    }
}

/// Type errors abort like runtime type panics (§8).
unsafe fn type_panic(msg: &'static str) -> *mut ZapBox {
    unsafe {
        let c = CString::new(msg).unwrap_or_default();
        zaprt_write(c.as_ptr(), c.as_bytes().len(), 1);
        zaprt_write(b"\n\0".as_ptr() as *const c_char, 1, 1);
        std::process::exit(101);
    }
}

/* ---------- ui.run: the event loop ---------- */

thread_local! {
    static HOST_EL: RefCell<Option<Arc<Mutex<NativeEl>>>> = const { RefCell::new(None) };
    static EL_MAP: RefCell<std::collections::HashMap<usize, Arc<Mutex<NativeEl>>>> =
        RefCell::new(std::collections::HashMap::new());
    /// Z_FUNC payloads handed to the renderer, freed on refresh
    static LIVE_FNS: RefCell<Vec<*mut NativeHostFn>> = const { RefCell::new(Vec::new()) };
}
static mut LAST_TREE: *mut ZUiC = std::ptr::null_mut();

struct NativeHostFn {
    h: NativeHandler,
}

fn cstr(s: &str) -> *mut c_char {
    CString::new(s).unwrap_or_default().into_raw()
}

unsafe fn pval_to_zvalc(v: &PropVal) -> ZValC {
    // unsafe fn: touching raw boxes
    {
        let mut z = ZValC {
            tag: Z_NOTHING,
            _pad: 0,
            aux: 0,
            u: ZValU { i: 0 },
        };
        match v {
            PropVal::Int(i) => {
                z.tag = Z_INT;
                z.u.i = *i as i64;
            }
            PropVal::Float(f) => {
                z.tag = Z_FLOAT;
                z.u.f = *f;
            }
            PropVal::Bool(b) => {
                z.tag = Z_BOOL;
                z.u.b = *b as i32;
            }
            PropVal::Str(s) => {
                z.tag = Z_STR;
                z.u.s = cstr(s);
            }
            PropVal::Nothing => {}
        }
        z
    }
}

fn prop_to_pair(name: &str, v: &PropVal) -> ZPairC {
    ZPairC { k: pval_str(name), v: unsafe { pval_to_zvalc(v) } }
}

fn pval_str(s: &str) -> ZValC {
    ZValC {
        tag: Z_STR,
        _pad: 0,
        aux: 0,
        u: ZValU { s: cstr(s) },
    }
}

fn el_to_zui(el: &Arc<Mutex<NativeEl>>) -> *mut ZUiC {
    let e = el.lock().unwrap();
    let props: Vec<ZPairC> = e.props.iter().map(|(n, v)| prop_to_pair(n, v)).collect();
    let pn = props.len();
    let props_ptr = if pn > 0 {
        let mut b = props.into_boxed_slice();
        let p = b.as_mut_ptr();
        std::mem::forget(b);
        p
    } else {
        std::ptr::null_mut()
    };
    let children: Vec<*mut ZUiC> = e.children.iter().map(el_to_zui).collect();
    let cn = children.len();
    let ch_ptr = if cn > 0 {
        let mut b = children.into_boxed_slice();
        let p = b.as_mut_ptr();
        std::mem::forget(b);
        p
    } else {
        std::ptr::null_mut()
    };
    // handlers marshal as (event-name, fn) tuples; the renderer fires
    // only the handlers matching the event that arrived
    let fns: Vec<ZValC> = e
        .handlers
        .iter()
        .map(|(name, h)| {
            let raw = Box::into_raw(Box::new(NativeHostFn { h: *h }));
            LIVE_FNS.with(|l| l.borrow_mut().push(raw));
            let items = vec![pval_str(name), unsafe { fn_to_zvalc(raw) }];
            let n = items.len();
            let ptr = if n > 0 {
                let mut b = items.into_boxed_slice();
                let p = b.as_mut_ptr();
                std::mem::forget(b);
                p
            } else {
                std::ptr::null_mut()
            };
            ZValC {
                tag: Z_TUPLE,
                _pad: 0,
                aux: 0,
                u: ZValU {
                    vec: Box::into_raw(Box::new(ZVecC { v: ptr, n, cap: n })),
                },
            }
        })
        .collect();
    let hn = fns.len();
    let hv_ptr = if hn > 0 {
        let mut b = fns.into_boxed_slice();
        let p = b.as_mut_ptr();
        std::mem::forget(b);
        p
    } else {
        std::ptr::null_mut()
    };
    let handlers = ZValC {
        tag: if hn > 0 { Z_LIST } else { Z_NOTHING },
        _pad: 0,
        aux: 0,
        u: ZValU {
            vec: Box::into_raw(Box::new(ZVecC { v: hv_ptr, n: hn, cap: hn })),
        },
    };
    let p = Box::into_raw(Box::new(ZUiC {
        kind: cstr(&e.kind),
        props: props_ptr,
        pn,
        pcap: pn,
        ch: ch_ptr,
        cn,
        ccap: cn,
        handlers,
    }));
    EL_MAP.with(|m| {
        m.borrow_mut().insert(p as usize, el.clone());
    });
    p
}

unsafe fn fn_to_zvalc(raw: *mut NativeHostFn) -> ZValC {
    {
        ZValC {
            tag: Z_FUNC,
            _pad: 0,
            aux: 0,
            u: ZValU { fnp: raw as *mut c_void },
        }
    }
}

fn marshal(el: &Arc<Mutex<NativeEl>>) -> *mut ZUiC {
    EL_MAP.with(|m| m.borrow_mut().clear());
    el_to_zui(el)
}

unsafe fn free_zvalc(z: *mut ZValC) {
    unsafe {
        if z.is_null() {
            return;
        }
        let tag = (*z).tag;
        let u = std::ptr::read(&(*z).u);
        match tag {
            Z_STR => {
                if !u.s.is_null() {
                    drop(CString::from_raw(u.s));
                }
            }
            Z_TUPLE => {
                if !u.vec.is_null() {
                    let v = &mut *u.vec;
                    if !v.v.is_null() {
                        for i in 0..v.n {
                            free_zvalc(v.v.add(i));
                        }
                        drop(Vec::from_raw_parts(v.v, v.n, v.cap));
                    }
                    drop(Box::from_raw(u.vec));
                }
            }
            Z_FUNC => {
                if !u.fnp.is_null() {
                    // freed wholesale with LIVE_FNS on refresh — nothing here
                }
            }
            _ => {}
        }
    }
}

unsafe fn free_zui(u: *mut ZUiC) {
    unsafe {
        if u.is_null() {
            return;
        }
        let u = &mut *u;
        if !u.kind.is_null() {
            drop(CString::from_raw(u.kind));
        }
        if !u.props.is_null() {
            for i in 0..u.pn {
                let p = &mut *u.props.add(i);
                free_zvalc(&mut p.k);
                free_zvalc(&mut p.v);
            }
            drop(Vec::from_raw_parts(u.props, u.pn, u.pcap));
        }
        if !u.ch.is_null() {
            for i in 0..u.cn {
                free_zui(*u.ch.add(i));
            }
            drop(Vec::from_raw_parts(u.ch, u.cn, u.ccap));
        }
        free_zvalc(&mut u.handlers);
        drop(Box::from_raw(u));
    }
}

fn free_live_fns() {
    LIVE_FNS.with(|l| {
        for p in l.borrow_mut().drain(..) {
            unsafe { drop(Box::from_raw(p)); }
        }
    });
}

fn subtree_dirty(el: &Arc<Mutex<NativeEl>>) -> bool {
    let e = el.lock().unwrap();
    e.dirty || e.children.iter().any(subtree_dirty)
}

fn clear_subtree(el: &Arc<Mutex<NativeEl>>) {
    let kids = {
        let mut e = el.lock().unwrap();
        e.dirty = false;
        e.children.clone()
    };
    for c in kids {
        clear_subtree(&c);
    }
}

unsafe extern "C" fn host_refresh() -> *mut ZUiC {
    unsafe {
        let el = HOST_EL.with(|c| c.borrow().clone());
        let Some(el) = el else { return LAST_TREE };
        if !subtree_dirty(&el) {
            return LAST_TREE;
        }
        clear_subtree(&el);
        if !LAST_TREE.is_null() {
            free_zui(LAST_TREE);
        }
        free_live_fns();
        let t = marshal(&el);
        LAST_TREE = t;
        t
    }
}

type CbFn = unsafe extern "C" fn(*const c_void, *const ZapBox);

unsafe extern "C" fn host_invoke(fv: *const ZValC) {
    unsafe {
        if fv.is_null() {
            return;
        }
        let (tag, fnp) = ((*fv).tag, (*fv).u.fnp);
        if tag != Z_FUNC || fnp.is_null() {
            return;
        }
        let hf = &*(fnp as *const NativeHostFn);
        let f: CbFn = std::mem::transmute(hf.h.fp);
        f(hf.h.env as *const c_void, &ZAPRT_NOTHING as *const ZapBox);
    }
}

/// Key/text event: applies the edit to the focused input's `value` prop,
/// then fires its `input` handlers with the new text (§16.1).
unsafe extern "C" fn host_key(el: *mut ZUiC, text: *const c_char) {
    unsafe {
        if el.is_null() || text.is_null() {
            return;
        }
        let text = CStr::from_ptr(text).to_str().unwrap_or("");
        let arc = EL_MAP.with(|m| m.borrow().get(&(el as usize)).cloned());
        let Some(el_arc) = arc else { return };
        let (kind, handlers) = {
            let e = el_arc.lock().unwrap();
            (e.kind.clone(), e.handlers.clone())
        };
        if kind != "input" {
            return;
        }
        let new = {
            let mut e = el_arc.lock().unwrap();
            let cur = match e.get("value") {
                PropVal::Str(s) => s,
                other => display_of(&other),
            };
            let mut chars: Vec<char> = cur.chars().collect();
            if text == "\u{8}" {
                chars.pop();
            } else {
                chars.extend(text.chars());
            }
            let new: String = chars.into_iter().collect();
            e.set("value", PropVal::Str(new.clone()));
            new
        };
        for (_, h) in handlers.iter().filter(|(n, _)| n == "input") {
            let f: CbFn = std::mem::transmute(h.fp);
            let arg = prop_to_box(&PropVal::Str(new.clone()));
            f(h.env as *const c_void, arg);
            release_box(arg);
        }
    }
}

/// Release a runtime-owned box returned to the runtime (compiled code
/// hands back owned boxes; the runtime drops the reference).
unsafe fn release_box(b: *mut ZapBox) {
    unsafe {
        if b.is_null() {
            return;
        }
        let rc = (*b).rc;
        if rc < 0 {
            return;
        }
        (*b).rc = rc - 1;
    }
}

/// `ui.run(el)` — drives the native renderer until the window closes.
/// Compiled handlers re-enter through their function pointers while
/// this frame is on the stack (single-threaded, like the interpreter's
/// bridge, §16).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn zaprt_ui_run(
    el: *const ZapBox,
    efficient: i64,
    frame_ms: i64,
) -> *mut ZapBox {
    unsafe {
        let win = match require_ui(el) {
            Ok(e) => Some(e),
            Err(_) => registry().lock().unwrap().first().cloned(),
        };
        let Some(win) = win else {
            return &ZAPRT_NOTHING as *const ZapBox as *mut ZapBox;
        };
        HOST_EL.with(|c| *c.borrow_mut() = Some(win.clone()));
        LAST_TREE = marshal(&win);
        let cb: ZInvokeCb = Some(host_invoke);
        let rcb: ZRefreshCb = Some(host_refresh);
        let kcb: ZKeyCb = Some(host_key);
        let r = zap_gui_run(LAST_TREE, cb, rcb, kcb, efficient as i32, frame_ms as i32);
        free_zui(LAST_TREE);
        free_live_fns();
        LAST_TREE = std::ptr::null_mut();
        HOST_EL.with(|c| *c.borrow_mut() = None);
        let _ = r;
        &ZAPRT_NOTHING as *const ZapBox as *mut ZapBox
    }
}
