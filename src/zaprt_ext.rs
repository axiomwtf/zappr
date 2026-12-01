//! zaprt_ext — spec-parity runtime surface for natively compiled programs.
//!
//! Every builtin namespace, method, conversion and operator that llgen
//! cannot lower structurally is implemented here once, in Rust, against
//! the 32-byte box ABI:
//!
//!   tag 0 nothing, 1 int (i128 in a:b), 2 float (bits in a), 3 bool,
//!   4 str (UTF-8 bytes, a=ptr, b=len), 5 list, 6 map, 7 tuple,
//!   8 func (a=fn ptr), 9 ui, 10 str16 (u16 units), 11 str32 (u32 units),
//!   12 err (a=ptr to {msg,origin} boxes), 13 poison.
//!
//! Ownership: every zaprt_* entry point BORROWS its box arguments (the
//! caller releases them) and returns an OWNED box (rc=1, or an immortal
//! static for nothing/true/false). Helpers that need to keep a value
//! retain it explicitly.

use std::ffi::{c_char, c_void, CStr};
use std::sync::OnceLock;

/* ================= box ABI ================= */

#[repr(C)]
pub struct XBox {
    pub rc: i64,
    pub tag: i64,
    pub a: i64,
    pub b: i64,
}

const T_NOTHING: i64 = 0;
const T_INT: i64 = 1;
const T_FLOAT: i64 = 2;
const T_BOOL: i64 = 3;
const T_STR: i64 = 4;
const T_LIST: i64 = 5;
const T_MAP: i64 = 6;
const T_TUPLE: i64 = 7;
const T_FUNC: i64 = 8;
const T_UI: i64 = 9;
const T_STR16: i64 = 10;
const T_STR32: i64 = 11;
const T_ERR: i64 = 12;
const T_POISON: i64 = 13;

unsafe extern "C" {
    fn malloc(n: usize) -> *mut c_void;
    fn free(p: *mut c_void);
    fn realloc(p: *mut c_void, n: usize) -> *mut c_void;
    fn memcpy(d: *mut c_void, s: *const c_void, n: usize) -> *mut c_void;
}

/* ---- debug malloc interposition (linked with -Wl,--wrap=*) ----
 * ZAP_WATCH=1 at runtime enables a lock-free live-pointer table; any
 * free/realloc of a pointer that was never malloc'd (or was already
 * freed) prints a backtrace and aborts. */

use std::sync::atomic::{AtomicUsize, Ordering};

const TRACK_BITS: usize = 22;
const TRACK_SIZE: usize = 1 << TRACK_BITS;
const TRACK_MASK: usize = TRACK_SIZE - 1;
static TRACK: [AtomicUsize; TRACK_SIZE] = {
    const Z: AtomicUsize = AtomicUsize::new(0);
    [Z; TRACK_SIZE]
};

#[inline]
fn track_slot(p: usize) -> usize {
    // fibonacci hashing on the pointer
    (p.wrapping_mul(0x9E3779B97F4A7C15) >> (64 - TRACK_BITS)) & TRACK_MASK
}

// tag in low bits of the tracked value: ptr is 16-aligned so bits 0-3 are
// free. 1 = libc allocation, 3 = guard-paged allocation.
const TRACK_EMPTY: usize = 0;
const TRACK_TOMB: usize = 2;
const TAG_LIBC: usize = 1;
const TAG_GUARD: usize = 3;

#[derive(Clone, Copy, PartialEq)]
enum Watch { Off, Track, Guard }

fn watch_mode() -> Watch {
    static STATE: AtomicUsize = AtomicUsize::new(0);
    // tri-state: 0 unknown, 1 off, 2 track, 3 guard — getenv does not
    // allocate, so this is safe inside __wrap_malloc
    match STATE.load(Ordering::Relaxed) {
        1 => Watch::Off,
        2 => Watch::Track,
        3 => Watch::Guard,
        _ => {
            let m = unsafe {
                unsafe extern "C" { fn getenv(n: *const c_char) -> *mut c_char; }
                let p = getenv(c"ZAP_WATCH".as_ptr());
                if p.is_null() { 1 } else {
                    let s = std::ffi::CStr::from_ptr(p).to_bytes();
                    if s == b"2" || s.eq_ignore_ascii_case(b"guard") { 3 } else { 2 }
                }
            };
            STATE.store(m, Ordering::Relaxed);
            match m { 2 => Watch::Track, 3 => Watch::Guard, _ => Watch::Off }
        }
    }
}

/// Returns the tag if `p` is live-tracked, else None.
fn track_lookup(p: *mut c_void) -> Option<usize> {
    if p.is_null() { return None; }
    let base = p as usize & !0xFusize;
    let mut i = track_slot(p as usize);
    for _ in 0..TRACK_SIZE {
        let cur = TRACK[i].load(Ordering::Acquire);
        if cur == TRACK_EMPTY { return None; }
        if cur & !0xFusize == base && cur & 0xF != TRACK_TOMB {
            return Some(cur & 0xF);
        }
        i = (i + 1) & TRACK_MASK;
    }
    None
}

fn track_insert_key(key: usize) {
    // hash the base pointer so lookup/remove (which only know the ptr)
    // probe the same slot regardless of the tag bits
    let mut i = track_slot(key & !0xFusize);
    let mut tomb = usize::MAX;
    for _ in 0..TRACK_SIZE {
        let cur = TRACK[i].load(Ordering::Acquire);
        if cur == key { return; }
        if cur == TRACK_EMPTY {
            let at = if tomb != usize::MAX { tomb } else { i };
            let want = if at == i { TRACK_EMPTY } else { TRACK_TOMB };
            if TRACK[at].compare_exchange(want, key, Ordering::AcqRel, Ordering::Acquire).is_ok() {
                return;
            }
            i = track_slot(key & !0xFusize);
            tomb = usize::MAX;
            continue;
        }
        if cur == TRACK_TOMB && tomb == usize::MAX { tomb = i; }
        i = (i + 1) & TRACK_MASK;
    }
}

fn track_remove(p: *mut c_void) -> bool {
    let base = p as usize & !0xFusize;
    let mut i = track_slot(p as usize);
    for _ in 0..TRACK_SIZE {
        let cur = TRACK[i].load(Ordering::Acquire);
        if cur == TRACK_EMPTY { return false; }
        if cur & !0xFusize == base && cur & 0xF != TRACK_TOMB {
            return TRACK[i]
                .compare_exchange(cur, TRACK_TOMB, Ordering::AcqRel, Ordering::Acquire)
                .is_ok();
        }
        i = (i + 1) & TRACK_MASK;
    }
    false
}

fn bad_free(what: &str, p: *mut c_void) -> ! {
    eprintln!("ZAPRT-WATCH: {what} of untracked pointer {p:p}");
    eprintln!("{:?}", std::backtrace::Backtrace::force_capture());
    std::process::abort();
}

/* ---- guard-paged allocation: payload ends exactly at a PROT_NONE page,
 * so any overflow write faults at the offending instruction ---- */

unsafe extern "C" {
    fn mmap(a: *mut c_void, n: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut c_void;
    fn munmap(a: *mut c_void, n: usize) -> i32;
    fn __libc_malloc(n: usize) -> *mut c_void;
    fn __libc_free(p: *mut c_void);
    fn __libc_realloc(p: *mut c_void, n: usize) -> *mut c_void;
    fn __libc_calloc(n: usize, s: usize) -> *mut c_void;
}

const PROT_RW: i32 = 3;
const MAP_PRIV_ANON: i32 = 0x22;
const PAGE: usize = 4096;

/// Header before a guard allocation's payload: {req, base, total}.
/// 32 bytes keeps the payload 16-byte aligned.
#[repr(C)]
struct GuardHdr {
    req: usize,
    base: usize,
    total: usize,
    _pad: usize,
}

const GHDR: usize = 32;

unsafe fn galloc(size: usize) -> *mut c_void {
    unsafe {
        let size16 = (size.max(1) + 15) & !15;
        let payload = size16 + GHDR;
        let usable = (payload + PAGE - 1) & !(PAGE - 1);
        let total = usable + PAGE; // trailing guard page
        let base = mmap(std::ptr::null_mut(), total, PROT_RW, MAP_PRIV_ANON, -1, 0);
        if base as isize == -1 { return __libc_malloc(size); }
        unsafe extern "C" { fn mprotect(a: *mut c_void, n: usize, prot: i32) -> i32; }
        mprotect(base.add(usable) as *mut c_void, PAGE, 0);
        let hdr = base.add(usable - payload) as *mut GuardHdr;
        (*hdr).req = size;
        (*hdr).base = base as usize;
        (*hdr).total = total;
        (hdr as *mut u8).add(GHDR) as *mut c_void
    }
}

unsafe fn gfree(p: *mut c_void) {
    unsafe {
        let hdr = (p as *mut u8).sub(GHDR) as *mut GuardHdr;
        munmap((*hdr).base as *mut c_void, (*hdr).total);
    }
}

#[inline]
fn do_alloc(size: usize, mode: Watch) -> *mut c_void {
    unsafe {
        match mode {
            Watch::Guard => {
                let p = galloc(size);
                track_insert_key(p as usize | TAG_GUARD);
                p
            }
            _ => {
                let p = __libc_malloc(size);
                if mode == Watch::Track { track_insert_key(p as usize | TAG_LIBC); }
                p
            }
        }
    }
}

#[inline]
fn do_calloc(n: usize, s: usize, mode: Watch) -> *mut c_void {
    unsafe {
        if mode == Watch::Guard {
            let p = galloc(n.saturating_mul(s));
            if !p.is_null() { std::ptr::write_bytes(p, 0, n.saturating_mul(s)); }
            track_insert_key(p as usize | TAG_GUARD);
            return p;
        }
        let p = __libc_calloc(n, s);
        if mode == Watch::Track { track_insert_key(p as usize | TAG_LIBC); }
        p
    }
}

#[inline]
fn do_realloc(p: *mut c_void, n: usize, mode: Watch) -> *mut c_void {
    unsafe {
        if p.is_null() { return do_alloc(n, mode); }
        if mode == Watch::Off { return __libc_realloc(p, n); }
        match track_lookup(p) {
            Some(TAG_GUARD) => {
                let old = (*((p as *mut u8).sub(GHDR) as *mut GuardHdr)).req;
                let q = do_alloc(n, mode);
                if !q.is_null() {
                    memcpy(q, p, old.min(n));
                    gfree(p);
                    track_remove(p);
                }
                q
            }
            Some(_) => {
                track_remove(p);
                let q = __libc_realloc(p, n);
                if mode == Watch::Track && !q.is_null() {
                    track_insert_key(q as usize | TAG_LIBC);
                }
                q
            }
            None => __libc_realloc(p, n),
        }
    }
}

#[inline]
fn do_free(p: *mut c_void, mode: Watch) {
    unsafe {
        if p.is_null() { return; }
        match mode {
            Watch::Off => __libc_free(p),
            Watch::Track => {
                if track_lookup(p).is_some() {
                    track_remove(p);
                    __libc_free(p);
                } else {
                    bad_free("free", p);
                }
            }
            Watch::Guard => match track_lookup(p) {
                Some(TAG_GUARD) => {
                    track_remove(p);
                    gfree(p);
                }
                _ => __libc_free(p), // foreign (aligned_alloc etc.)
            },
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wrap_malloc(n: usize) -> *mut c_void {
    do_alloc(n, watch_mode())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wrap_calloc(n: usize, s: usize) -> *mut c_void {
    do_calloc(n, s, watch_mode())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wrap_realloc(p: *mut c_void, n: usize) -> *mut c_void {
    do_realloc(p, n, watch_mode())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wrap_free(p: *mut c_void) {
    do_free(p, watch_mode())
}

static X_NOTHING: XBox = XBox { rc: -1, tag: T_NOTHING, a: 0, b: 0 };
static X_TRUE: XBox = XBox { rc: -1, tag: T_BOOL, a: 1, b: 0 };
static X_FALSE: XBox = XBox { rc: -1, tag: T_BOOL, a: 0, b: 0 };
static X_POISON: XBox = XBox { rc: -1, tag: T_POISON, a: 0, b: 0 };

unsafe fn bx(tag: i64, a: i64, b: i64) -> *mut XBox {
    unsafe {
        let m = malloc(32) as *mut XBox;
        (*m).rc = 1;
        (*m).tag = tag;
        (*m).a = a;
        (*m).b = b;
        m
    }
}

unsafe fn bx_nothing() -> *mut XBox { &X_NOTHING as *const XBox as *mut XBox }
unsafe fn bx_bool(v: bool) -> *mut XBox {
    if v { &X_TRUE as *const XBox as *mut XBox } else { &X_FALSE as *const XBox as *mut XBox }
}
unsafe fn bx_i128(v: i128) -> *mut XBox {
    unsafe { bx(T_INT, v as u64 as i64, ((v as u128) >> 64) as u64 as i64) }
}
unsafe fn bx_i64(v: i64) -> *mut XBox { unsafe { bx_i128(v as i128) } }
unsafe fn bx_f64(v: f64) -> *mut XBox { unsafe { bx(T_FLOAT, v.to_bits() as i64, 0) } }
unsafe fn bx_str_bytes(bytes: &[u8]) -> *mut XBox {
    unsafe {
        let n = bytes.len() + 1;
        let p = malloc(n);
        if !bytes.is_empty() {
            memcpy(p, bytes.as_ptr() as *const c_void, bytes.len());
        }
        *(p as *mut u8).add(bytes.len()) = 0;
        bx(T_STR, p as i64, bytes.len() as i64)
    }
}
unsafe fn bx_str_s(s: &str) -> *mut XBox { unsafe { bx_str_bytes(s.as_bytes()) } }

/// u16-unit payload for str16 boxes (a=ptr, b=unit count).
unsafe fn bx_str16_units(units: &[u16]) -> *mut XBox {
    unsafe {
        let n = units.len() * 2 + 2;
        let p = malloc(n);
        if !units.is_empty() {
            memcpy(p, units.as_ptr() as *const c_void, units.len() * 2);
        }
        *(p as *mut u16).add(units.len()) = 0;
        bx(T_STR16, p as i64, units.len() as i64)
    }
}
unsafe fn bx_str32_units(units: &[u32]) -> *mut XBox {
    unsafe {
        let n = units.len() * 4 + 4;
        let p = malloc(n);
        if !units.is_empty() {
            memcpy(p, units.as_ptr() as *const c_void, units.len() * 4);
        }
        *(p as *mut u32).add(units.len()) = 0;
        bx(T_STR32, p as i64, units.len() as i64)
    }
}

unsafe fn bx_err(msg: &str, origin: &str) -> *mut XBox {
    unsafe {
        let mb = bx_str_s(msg);
        let ob = bx_str_s(origin);
        let pair = malloc(16) as *mut *mut XBox;
        *pair = mb;
        *pair.add(1) = ob;
        bx(T_ERR, pair as i64, 0)
    }
}

unsafe fn retain(b: *mut XBox) {
    unsafe {
        if b.is_null() { return; }
        if (*b).rc != -1 { (*b).rc += 1; }
    }
}

/// Release mirroring the IR `zap_release`, extended for tags 10-13.
unsafe fn release(b: *mut XBox) {
    unsafe {
        if b.is_null() { return; }
        if (*b).rc == -1 { return; }
        (*b).rc -= 1;
        if (*b).rc != 0 { return; }
        match (*b).tag {
            T_STR | T_STR16 | T_STR32 | T_POISON => {
                free((*b).a as *mut c_void);
            }
            T_ERR => {
                let pair = (*b).a as *mut *mut XBox;
                release(*pair);
                release(*pair.add(1));
                free(pair as *mut c_void);
            }
            T_LIST | T_TUPLE => {
                let h = (*b).a as *mut Hdr;
                let n = (*h).len;
                let data = (*h).data as *mut *mut XBox;
                for i in 0..n.max(0) as usize {
                    release(*data.add(i));
                }
                free((*h).data);
                free(h as *mut c_void);
            }
            T_MAP => {
                let h = (*b).a as *mut Hdr;
                let n = (*h).len;
                let data = (*h).data as *mut Pair;
                for i in 0..n.max(0) as usize {
                    release((*data.add(i)).k);
                    release((*data.add(i)).v);
                }
                free((*h).data);
                free(h as *mut c_void);
            }
            _ => {}
        }
        free(b as *mut c_void);
    }
}

#[repr(C)]
struct Hdr { len: i64, cap: i64, data: *mut c_void }
#[repr(C)]
#[derive(Clone, Copy)]
struct Pair { k: *mut XBox, v: *mut XBox }

/* ================= string codecs ================= */

/// Decode any str-like box to a Rust String (lossy, like the interpreter).
unsafe fn s_decode(b: *const XBox) -> String {
    unsafe {
        match (*b).tag {
            T_STR => {
                let p = (*b).a as *const u8;
                let n = (*b).b.max(0) as usize;
                String::from_utf8_lossy(std::slice::from_raw_parts(p, n)).into_owned()
            }
            T_STR16 => {
                let p = (*b).a as *const u16;
                let n = (*b).b.max(0) as usize;
                let u: Vec<u16> = std::slice::from_raw_parts(p, n).to_vec();
                String::from_utf16_lossy(&u)
            }
            T_STR32 => {
                let p = (*b).a as *const u32;
                let n = (*b).b.max(0) as usize;
                let u: Vec<u32> = std::slice::from_raw_parts(p, n).to_vec();
                u.iter()
                    .filter_map(|&c| char::from_u32(c))
                    .collect()
            }
            _ => display_of(b),
        }
    }
}

/// Raw path bytes for `file.*` args — mirrors interp `path_arg_bytes`:
/// a str16 whose units are all <= 0xFF is a byte-string (file.list emits
/// this for non-UTF-8 names); everything else is UTF-8.
unsafe fn path_bytes(b: *const XBox) -> Vec<u8> {
    unsafe {
        match (*b).tag {
            T_STR16 => {
                let p = (*b).a as *const u16;
                let n = (*b).b.max(0) as usize;
                let u = std::slice::from_raw_parts(p, n);
                if u.iter().all(|&c| c <= 0xFF) {
                    return u.iter().map(|&c| c as u8).collect();
                }
                String::from_utf16_lossy(u).into_bytes()
            }
            T_STR32 => {
                let p = (*b).a as *const u32;
                let n = (*b).b.max(0) as usize;
                let u = std::slice::from_raw_parts(p, n);
                u.iter().filter_map(|&c| char::from_u32(c)).collect::<String>().into_bytes()
            }
            T_STR => {
                let p = (*b).a as *const u8;
                let n = (*b).b.max(0) as usize;
                std::slice::from_raw_parts(p, n).to_vec()
            }
            _ => s_decode(b).into_bytes(),
        }
    }
}

#[cfg(unix)]
fn os_path(b: &[u8]) -> std::path::PathBuf {
    use std::os::unix::ffi::OsStringExt;
    std::path::PathBuf::from(std::ffi::OsString::from_vec(b.to_vec()))
}
#[cfg(not(unix))]
fn os_path(b: &[u8]) -> std::path::PathBuf {
    std::path::PathBuf::from(String::from_utf8_lossy(b).into_owned())
}

/// str() auto-pick (§7.2): smallest of UTF-8 bytes, UTF-16 units x2,
/// UTF-32 units x4; ties go to UTF-8.
unsafe fn str_auto(s: &str) -> *mut XBox {
    unsafe {
        let u8len = s.len();
        let u16len = s.encode_utf16().count() * 2;
        let u32len = s.chars().count() * 4;
        if u16len < u8len && u16len <= u32len {
            let u: Vec<u16> = s.encode_utf16().collect();
            bx_str16_units(&u)
        } else if u32len < u8len && u32len < u16len {
            let u: Vec<u32> = s.chars().map(|c| c as u32).collect();
            bx_str32_units(&u)
        } else {
            bx_str_s(s)
        }
    }
}

/* ================= display / typeof / conversions ================= */

unsafe fn display_of(b: *const XBox) -> String {
    unsafe {
        match (*b).tag {
            T_NOTHING => "null".into(),
            T_INT => {
                let v = (((*b).a as u64 as u128) | (((*b).b as u64 as u128) << 64)) as i128;
                v.to_string()
            }
            T_FLOAT => {
                let f = f64::from_bits((*b).a as u64);
                if f.fract() == 0.0 { format!("{f:.1}") } else { format!("{f}") }
            }
            T_BOOL => if (*b).a != 0 { "true" } else { "false" }.into(),
            T_STR | T_STR16 | T_STR32 => s_decode(b),
            T_LIST | T_TUPLE => {
                let h = (*b).a as *mut Hdr;
                let n = (*h).len;
                let data = (*h).data as *mut *mut XBox;
                let inner: Vec<String> = (0..n.max(0) as usize)
                    .map(|i| display_of(*data.add(i)))
                    .collect();
                let sep = ", ";
                if (*b).tag == T_TUPLE {
                    format!("({})", inner.join(sep))
                } else {
                    format!("[{}]", inner.join(sep))
                }
            }
            T_MAP => {
                let h = (*b).a as *mut Hdr;
                let n = (*h).len;
                let data = (*h).data as *mut Pair;
                let inner: Vec<String> = (0..n.max(0) as usize)
                    .map(|i| format!("{}: {}", display_of((*data.add(i)).k), display_of((*data.add(i)).v)))
                    .collect();
                format!("{{{}}}", inner.join(", "))
            }
            T_FUNC => "<fn>".into(),
            T_UI => "<ui>".into(),
            T_ERR => {
                let pair = (*b).a as *mut *mut XBox;
                let msg = display_of(*pair);
                let orig = display_of(*pair.add(1));
                if orig.is_empty() || orig == "Err" {
                    format!("Err({msg})")
                } else {
                    format!("Err({msg} \u{2014} origin: {orig})")
                }
            }
            T_POISON => {
                if (*b).a != 0 {
                    let p = (*b).a as *const u8;
                    let n = (*b).b.max(0) as usize;
                    String::from_utf8_lossy(std::slice::from_raw_parts(p, n)).into_owned()
                } else {
                    "poison".into()
                }
            }
            _ => "<value>".into(),
        }
    }
}

unsafe fn type_name(b: *const XBox) -> &'static str {
    unsafe {
        match (*b).tag {
            T_NOTHING => "nothing",
            T_INT => "int",
            T_FLOAT => "float",
            T_BOOL => "bool",
            T_STR => "str",
            T_STR16 => "str16",
            T_STR32 => "str32",
            T_LIST => "list",
            T_MAP => "map",
            T_TUPLE => "tuple",
            T_FUNC => "func",
            T_UI => "ui",
            T_ERR => "Err",
            T_POISON => "poison",
            _ => "unknown",
        }
    }
}

unsafe fn truthy(b: *const XBox) -> bool {
    unsafe {
        match (*b).tag {
            T_NOTHING | T_ERR | T_POISON => false,
            T_BOOL => (*b).a != 0,
            T_INT => {
                let v = (((*b).a as u64 as u128) | (((*b).b as u64 as u128) << 64)) as i128;
                v != 0
            }
            T_FLOAT => f64::from_bits((*b).a as u64) != 0.0,
            T_STR | T_STR16 | T_STR32 => (*b).b != 0,
            T_LIST | T_TUPLE | T_MAP => {
                let h = (*b).a as *mut Hdr;
                (*h).len != 0
            }
            _ => true,
        }
    }
}

/* ================= collections ================= */

unsafe fn list_len(b: *const XBox) -> i64 {
    unsafe { (*( (*b).a as *mut Hdr )).len }
}
unsafe fn list_get(b: *const XBox, i: i64) -> *mut XBox {
    unsafe {
        let h = (*b).a as *mut Hdr;
        let n = (*h).len;
        if i < 0 || i >= n { return bx_nothing(); }
        let data = (*h).data as *mut *mut XBox;
        let e = *data.add(i as usize);
        retain(e);
        e
    }
}
unsafe fn list_set(b: *mut XBox, i: i64, v: *mut XBox) {
    unsafe {
        let h = (*b).a as *mut Hdr;
        let n = (*h).len;
        if i < 0 || i >= n { return; }
        let data = (*h).data as *mut *mut XBox;
        let slot = data.add(i as usize);
        release(*slot);
        retain(v);
        *slot = v;
    }
}
unsafe fn list_push(b: *mut XBox, v: *mut XBox) {
    unsafe {
        let h = (*b).a as *mut Hdr;
        if (*h).len >= (*h).cap {
            let ncap = if (*h).cap == 0 { 4 } else { (*h).cap * 2 };
            (*h).data = realloc((*h).data, (ncap * 8) as usize);
            (*h).cap = ncap;
        }
        let data = (*h).data as *mut *mut XBox;
        retain(v);
        *data.add((*h).len as usize) = v;
        (*h).len += 1;
    }
}
unsafe fn list_new() -> *mut XBox {
    unsafe {
        let h = malloc(24) as *mut Hdr;
        (*h).len = 0;
        (*h).cap = 0;
        (*h).data = std::ptr::null_mut();
        bx(T_LIST, h as i64, 0)
    }
}
unsafe fn tuple_of(items: Vec<*mut XBox>) -> *mut XBox {
    unsafe {
        let b = list_new();
        for v in items { list_push(b, v); }
        (*b).tag = T_TUPLE;
        b
    }
}

/// Map keys compare by value (§7.3) — same rule as interp `values_equal`.
unsafe fn map_find(h: *mut Hdr, key: *const XBox) -> Option<usize> {
    unsafe {
        let n = (*h).len;
        let data = (*h).data as *mut Pair;
        for i in 0..n.max(0) as usize {
            let k = (*data.add(i)).k;
            if x_equal(k, key) {
                return Some(i);
            }
        }
        None
    }
}
unsafe fn map_get(b: *const XBox, key: *const XBox) -> *mut XBox {
    unsafe {
        let h = (*b).a as *mut Hdr;
        if let Some(i) = map_find(h, key) {
            let data = (*h).data as *mut Pair;
            let v = (*data.add(i)).v;
            retain(v);
            return v;
        }
        bx_nothing()
    }
}
unsafe fn map_set(b: *mut XBox, k: *mut XBox, v: *mut XBox) {
    unsafe {
        let h = (*b).a as *mut Hdr;
        if let Some(i) = map_find(h, k) {
            let data = (*h).data as *mut Pair;
            release((*data.add(i)).v);
            retain(v);
            (*data.add(i)).v = v;
            return;
        }
        if (*h).len >= (*h).cap {
            let ncap = if (*h).cap == 0 { 4 } else { (*h).cap * 2 };
            (*h).data = realloc((*h).data, (ncap * 16) as usize);
            (*h).cap = ncap;
        }
        let data = (*h).data as *mut Pair;
        retain(k);
        retain(v);
        *data.add((*h).len as usize) = Pair { k, v };
        (*h).len += 1;
    }
}
unsafe fn map_new() -> *mut XBox {
    unsafe {
        let h = malloc(24) as *mut Hdr;
        (*h).len = 0;
        (*h).cap = 0;
        (*h).data = std::ptr::null_mut();
        bx(T_MAP, h as i64, 0)
    }
}

/* ================= deep equality (values_equal port) ================= */

unsafe fn x_equal(a: *const XBox, b: *const XBox) -> bool {
    unsafe {
        if a.is_null() || b.is_null() { return a == b; }
        if (*a).tag == T_ERR && (*b).tag == T_ERR {
            let pa = (*a).a as *mut *mut XBox;
            let pb = (*b).a as *mut *mut XBox;
            return display_of(*pa) == display_of(*pb) && display_of(*pa.add(1)) == display_of(*pb.add(1));
        }
        if (*a).tag == T_POISON || (*b).tag == T_POISON { return false; }
        // numbers compare across int/float
        if let (Some(x), Some(y)) = (num_f64(a), num_f64(b)) {
            if (*a).tag == T_INT && (*b).tag == T_INT {
                return int_val(a) == int_val(b);
            }
            return x == y;
        }
        if (*a).tag != (*b).tag {
            // str-likes of different encodings still compare by text
            let as_ = matches!((*a).tag, T_STR | T_STR16 | T_STR32);
            let bs = matches!((*b).tag, T_STR | T_STR16 | T_STR32);
            if as_ && bs { return s_decode(a) == s_decode(b); }
            return false;
        }
        match (*a).tag {
            T_NOTHING => true,
            T_BOOL => (*a).a == (*b).a,
            T_STR | T_STR16 | T_STR32 => s_decode(a) == s_decode(b),
            T_LIST | T_TUPLE | T_MAP => {
                let ha = (*a).a as *mut Hdr;
                let hb = (*b).a as *mut Hdr;
                if (*ha).len != (*hb).len { return false; }
                if (*a).tag == T_MAP {
                    let da = (*ha).data as *mut Pair;
                    let db = (*hb).data as *mut Pair;
                    'outer: for i in 0..(*ha).len.max(0) as usize {
                        for j in 0..(*hb).len.max(0) as usize {
                            if x_equal((*da.add(i)).k, (*db.add(j)).k)
                                && x_equal((*da.add(i)).v, (*db.add(j)).v)
                            {
                                continue 'outer;
                            }
                        }
                        return false;
                    }
                    true
                } else {
                    let da = (*ha).data as *mut *mut XBox;
                    let db = (*hb).data as *mut *mut XBox;
                    for i in 0..(*ha).len.max(0) as usize {
                        if !x_equal(*da.add(i), *db.add(i)) { return false; }
                    }
                    true
                }
            }
            _ => (*a).a == (*b).a && (*a).b == (*b).b,
        }
    }
}

/* ================= argv ================= */

static ARGS: OnceLock<Vec<String>> = OnceLock::new();

#[unsafe(no_mangle)]
pub unsafe extern "C" fn zaprt_args_init(argc: i32, argv: *mut *mut c_char) {
    unsafe {
        let mut v = Vec::new();
        for i in 1..argc.max(0) as usize {
            let p = *argv.add(i);
            if !p.is_null() {
                v.push(CStr::from_ptr(p).to_string_lossy().into_owned());
            }
        }
        let _ = ARGS.set(v);
    }
}

fn cli_args() -> &'static [String] {
    ARGS.get().map(|v| v.as_slice()).unwrap_or(&[])
}

/* ================= str / number helpers ================= */

unsafe fn num_f64(b: *const XBox) -> Option<f64> {
    unsafe {
        match (*b).tag {
            T_INT => {
                let v = (((*b).a as u64 as u128) | (((*b).b as u64 as u128) << 64)) as i128;
                Some(v as f64)
            }
            T_FLOAT => Some(f64::from_bits((*b).a as u64)),
            _ => None,
        }
    }
}
unsafe fn int_val(b: *const XBox) -> Option<i128> {
    unsafe {
        if (*b).tag == T_INT {
            Some((((*b).a as u64 as u128) | (((*b).b as u64 as u128) << 64)) as i128)
        } else {
            None
        }
    }
}

fn trunc_width(v: i128, w: Option<(u32, bool)>) -> i128 {
    match w {
        None => v,
        Some((bits, signed)) => {
            let m = if bits >= 128 { i128::MAX } else { (1i128 << bits) - 1 };
            let u = (v as u128) & (m as u128);
            if signed {
                let sign = 1i128 << (bits - 1);
                if (u as i128) & sign != 0 {
                    (u as i128) - (1i128 << bits)
                } else {
                    u as i128
                }
            } else {
                u as i128
            }
        }
    }
}

fn width_of(desc: &str) -> Option<(u32, bool)> {
    Some(match desc {
        "i8" => (8, true), "i16" => (16, true), "i32" => (32, true), "i64" => (64, true),
        "u8" => (8, false), "u16" => (16, false), "u32" => (32, false), "u64" => (64, false),
        _ => return None,
    })
}

/* ================= extern entry points ================= */

/// String literal / interpolated part constructor — auto-picks encoding.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn zaprt_str_lit(p: *const c_char, len: i64) -> *mut XBox {
    unsafe {
        if p.is_null() || len <= 0 { return str_auto(""); }
        let bytes = std::slice::from_raw_parts(p as *const u8, len as usize);
        let s = String::from_utf8_lossy(bytes).into_owned();
        str_auto(&s)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn zaprt_str_cat(l: *const XBox, r: *const XBox) -> *mut XBox {
    unsafe {
        let mut s = s_decode(l);
        s.push_str(&s_decode(r));
        str_auto(&s)
    }
}

/// Display rendering for print.* and {interp} — always UTF-8 (tag 4) so
/// the IR print path can consume it directly.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn zaprt_str_of(b: *const XBox) -> *mut XBox {
    unsafe { bx_str_s(&display_of(b)) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn zaprt_typeof(b: *const XBox) -> *mut XBox {
    unsafe { bx_str_s(type_name(b)) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn zaprt_len(b: *const XBox) -> *mut XBox {
    unsafe {
        let n = match (*b).tag {
            T_STR | T_STR16 | T_STR32 => s_decode(b).chars().count() as i64,
            T_LIST | T_TUPLE | T_MAP => list_len(b),
            _ => display_of(b).len() as i64,
        };
        bx_i64(n)
    }
}

/* ---- arithmetic (borrow args, owned result) ---- */

macro_rules! arith {
    ($name:ident, $op:tt) => {
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(l: *const XBox, r: *const XBox) -> *mut XBox {
            unsafe {
                if (*l).tag == T_ERR { retain(l as *mut XBox); return l as *mut XBox; }
                if (*r).tag == T_ERR { retain(r as *mut XBox); return r as *mut XBox; }
                if (*l).tag == T_POISON { return &X_POISON as *const XBox as *mut XBox; }
                if (*r).tag == T_POISON { return &X_POISON as *const XBox as *mut XBox; }
                let li = int_val(l);
                let ri = int_val(r);
                if let (Some(a), Some(b)) = (li, ri) {
                    let v = a $op b;
                    return bx_i128(v);
                }
                if let (Some(a), Some(b)) = (num_f64(l), num_f64(r)) {
                    return bx_f64(a $op b);
                }
                if (*l).tag == T_STR || (*l).tag == T_STR16 || (*l).tag == T_STR32 {
                    if (*r).tag == T_STR || (*r).tag == T_STR16 || (*r).tag == T_STR32 {
                        let mut s = s_decode(l);
                        s.push_str(&s_decode(r));
                        return str_auto(&s);
                    }
                }
                bx_err("type error in arithmetic", "operator")
            }
        }
    };
}
arith!(zaprt_add, +);
arith!(zaprt_sub, -);
arith!(zaprt_mul, *);

#[unsafe(no_mangle)]
pub unsafe extern "C" fn zaprt_div(l: *const XBox, r: *const XBox) -> *mut XBox {
    unsafe {
        if (*l).tag == T_ERR { retain(l as *mut XBox); return l as *mut XBox; }
        if (*r).tag == T_ERR { retain(r as *mut XBox); return r as *mut XBox; }
        if int_val(r) == Some(0) {
            return bx_err("divide by zero", "operator");
        }
        if let (Some(a), Some(b)) = (num_f64(l), num_f64(r)) {
            if (*l).tag == T_INT && (*r).tag == T_INT {
                return bx_i128(a as i128 / b as i128);
            }
            return bx_f64(a / b);
        }
        bx_err("type error in division", "operator")
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn zaprt_mod(l: *const XBox, r: *const XBox) -> *mut XBox {
    unsafe {
        if (*l).tag == T_ERR { retain(l as *mut XBox); return l as *mut XBox; }
        if (*r).tag == T_ERR { retain(r as *mut XBox); return r as *mut XBox; }
        if int_val(r) == Some(0) {
            return bx_err("divide by zero", "operator");
        }
        if let (Some(a), Some(b)) = (num_f64(l), num_f64(r)) {
            if (*l).tag == T_INT && (*r).tag == T_INT {
                return bx_i128(a as i128 % b as i128);
            }
            return bx_f64(a % b);
        }
        bx_err("type error in modulo", "operator")
    }
}

/* ---- comparisons: bridge to values_equal for ==/!=, numeric/str order ---- */

#[unsafe(no_mangle)]
pub unsafe extern "C" fn zaprt_eq(l: *const XBox, r: *const XBox) -> *mut XBox {
    unsafe { bx_bool(x_equal(l, r)) }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn zaprt_ne(l: *const XBox, r: *const XBox) -> *mut XBox {
    unsafe { bx_bool(!x_equal(l, r)) }
}

unsafe fn cmp_ord(l: *const XBox, r: *const XBox) -> Option<std::cmp::Ordering> {
    unsafe {
        let li = int_val(l);
        let ri = int_val(r);
        if let (Some(a), Some(b)) = (li, ri) {
            return Some(a.cmp(&b));
        }
        if let (Some(a), Some(b)) = (num_f64(l), num_f64(r)) {
            return a.partial_cmp(&b);
        }
        let ls = matches!((*l).tag, T_STR | T_STR16 | T_STR32);
        let rs = matches!((*r).tag, T_STR | T_STR16 | T_STR32);
        if ls && rs {
            return Some(s_decode(l).cmp(&s_decode(r)));
        }
        None
    }
}

fn ord_of(op: i64, o: std::cmp::Ordering) -> bool {
    use std::cmp::Ordering::*;
    match op {
        0 => o == Less,
        1 => o == Greater,
        2 => o != Greater,
        _ => o != Less,
    }
}

macro_rules! cmpop {
    ($name:ident, $op:expr) => {
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(l: *const XBox, r: *const XBox) -> *mut XBox {
            unsafe {
                let ord = cmp_ord(l, r);
                bx_bool(ord.map(|o| ord_of($op, o)).unwrap_or(false))
            }
        }
    };
}
cmpop!(zaprt_lt, 0);
cmpop!(zaprt_gt, 1);
cmpop!(zaprt_le, 2);
cmpop!(zaprt_ge, 3);

#[unsafe(no_mangle)]
pub unsafe extern "C" fn zaprt_neg(b: *const XBox) -> *mut XBox {
    unsafe {
        if let Some(v) = int_val(b) {
            return bx_i128(v.wrapping_neg());
        }
        if let Some(f) = num_f64(b) {
            if (*b).tag == T_FLOAT { return bx_f64(-f); }
            return bx_f64(-f);
        }
        bx_err("cannot negate value", "negate")
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn zaprt_not(b: *const XBox) -> *mut XBox {
    unsafe { bx_bool(!truthy(b)) }
}

/* ---- conversions: str/int/float/bool/str8/str16/str32 + `as` casts ---- */

unsafe fn conv_int(v: *const XBox) -> *mut XBox {
    unsafe {
        if v.is_null() { return bx_i64(0); }
        if let Some(i) = int_val(v) { return bx_i128(i); }
        if let Some(f) = num_f64(v) { return bx_i128(f as i128); }
        if matches!((*v).tag, T_STR | T_STR16 | T_STR32) {
            let t = s_decode(v).trim().to_string();
            if let Ok(i) = t.parse::<i128>() { return bx_i128(i); }
            if let Ok(f) = t.parse::<f64>() { return bx_i128(f as i128); }
            return bx_i64(0);
        }
        bx_i64(0)
    }
}

unsafe fn conv_float(v: *const XBox) -> *mut XBox {
    unsafe {
        if v.is_null() { return bx_f64(0.0); }
        if let Some(f) = num_f64(v) { return bx_f64(f); }
        if matches!((*v).tag, T_STR | T_STR16 | T_STR32) {
            return bx_f64(s_decode(v).parse().unwrap_or(0.0));
        }
        bx_f64(0.0)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn zaprt_conv(desc: *const XBox, v: *const XBox) -> *mut XBox {
    unsafe {
        let d = s_decode(desc);
        match d.as_str() {
            "str" => str_auto(&display_of(v)),
            "str8" => bx_str_s(&s_decode(v)),
            "str16" => {
                let s = s_decode(v);
                bx_str16_units(&s.encode_utf16().collect::<Vec<u16>>())
            }
            "str32" => {
                let s = s_decode(v);
                bx_str32_units(&s.chars().map(|c| c as u32).collect::<Vec<u32>>())
            }
            "int" => conv_int(v),
            "float" => conv_float(v),
            "bool" => bx_bool(truthy(v)),
            "nothing" | "null" => bx_nothing(),
            _ => {
                if let Some((bits, signed)) = width_of(&d) {
                    if let Some(i) = int_val(v) {
                        return bx_i128(trunc_width(i, Some((bits, signed))));
                    }
                    if let Some(f) = num_f64(v) {
                        return bx_i128(trunc_width(f as i128, Some((bits, signed))));
                    }
                }
                // unknown conversion target: pass through
                retain(v as *mut XBox);
                v as *mut XBox
            }
        }
    }
}

/// `expr as Type` — primitive names convert; anything else is a type
/// assertion: match → value, mismatch → poison.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn zaprt_cast(v: *const XBox, desc: *const XBox) -> *mut XBox {
    unsafe {
        let d = s_decode(desc);
        match d.as_str() {
            "int" | "float" | "str" | "str8" | "str16" | "str32" | "bool" => {
                zaprt_conv(desc, v)
            }
            _ => {
                if fn_type_matches(v, &d) {
                    retain(v as *mut XBox);
                    v as *mut XBox
                } else {
                    let msg = format!("wrongReturnType(expected {d}, got {})", type_name(v));
                    let p = bx_str_s(&msg);
                    bx(T_POISON, (*p).a, (*p).b)
                }
            }
        }
    }
}

/* ---- fnType (§8.1/§8.2) ---- */

fn fn_type_matches(v: *const XBox, desc: &str) -> bool {
    unsafe {
        let d = desc.trim();
        // optional pad: (T, null)
        if d.starts_with('(') && d.ends_with(')') && d.contains(',') {
            let inner = &d[1..d.len() - 1];
            if let Some((t, rest)) = inner.split_once(',') {
                if rest.trim() == "null" || rest.trim() == "nothing" {
                    if (*v).tag == T_NOTHING { return true; }
                    return fn_type_matches(v, t.trim());
                }
            }
        }
        // union: a | b
        if d.contains('|') {
            return d.split('|').any(|p| fn_type_matches(v, p.trim()));
        }
        match d {
            "int" | "i8" | "i16" | "i32" | "i64" | "u8" | "u16" | "u32" | "u64" => {
                (*v).tag == T_INT
            }
            "float" | "f32" | "f64" => (*v).tag == T_FLOAT,
            "bool" => (*v).tag == T_BOOL,
            "str" => matches!((*v).tag, T_STR | T_STR16 | T_STR32),
            "str8" => (*v).tag == T_STR,
            "str16" => (*v).tag == T_STR16,
            "str32" => (*v).tag == T_STR32,
            "nothing" | "null" => (*v).tag == T_NOTHING,
            "Err" | "err" => (*v).tag == T_ERR,
            "list" => (*v).tag == T_LIST,
            "map" => (*v).tag == T_MAP,
            "tuple" => (*v).tag == T_TUPLE,
            "func" | "fn" => (*v).tag == T_FUNC,
            "ui" => (*v).tag == T_UI,
            _ => {
                // list[T] / List(T) / map[K,V]
                let inner = d
                    .strip_prefix("list[")
                    .and_then(|s| s.strip_suffix(']'))
                    .or_else(|| d.strip_prefix("List(").and_then(|s| s.strip_suffix(')')))
                    .or_else(|| d.strip_prefix("list(").and_then(|s| s.strip_suffix(')')));
                if let Some(t) = inner {
                    if (*v).tag == T_LIST {
                        let n = list_len(v);
                        let data = (*( (*v).a as *mut Hdr )).data as *mut *mut XBox;
                        for i in 0..n.max(0) as usize {
                            if !fn_type_matches(*data.add(i), t) { return false; }
                        }
                        return true;
                    }
                    return false;
                }
                let inner = d
                    .strip_prefix("map[")
                    .and_then(|s| s.strip_suffix(']'))
                    .or_else(|| d.strip_prefix("Map(").and_then(|s| s.strip_suffix(')')))
                    .or_else(|| d.strip_prefix("map(").and_then(|s| s.strip_suffix(')')));
                if let Some(kv) = inner {
                    if (*v).tag != T_MAP { return false; }
                    let (kt, vt) = kv.split_once(',').unwrap_or((kv, ""));
                    let h = (*v).a as *mut Hdr;
                    let n = (*h).len;
                    let data = (*h).data as *mut Pair;
                    for i in 0..n.max(0) as usize {
                        if !kt.is_empty() && !fn_type_matches((*data.add(i)).k, kt.trim()) {
                            return false;
                        }
                        if !vt.is_empty() && !fn_type_matches((*data.add(i)).v, vt.trim()) {
                            return false;
                        }
                    }
                    return true;
                }
                false
            }
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn zaprt_fntype(v: *const XBox, desc: *const XBox) -> *mut XBox {
    unsafe {
        let d = s_decode(desc);
        if fn_type_matches(v, &d) {
            retain(v as *mut XBox);
            v as *mut XBox
        } else {
            bx_err(&format!("fnType: expected {d}"), "fnType")
        }
    }
}

/* ---- field access: map.key, err.msg/origin, ui props ---- */

#[unsafe(no_mangle)]
pub unsafe extern "C" fn zaprt_field(obj: *const XBox, name: *const XBox) -> *mut XBox {
    unsafe {
        let n = s_decode(name);
        match (*obj).tag {
            T_MAP => {
                let v = map_get(obj, name);
                if (*v).tag == T_NOTHING {
                    // distinguish missing from stored nothing via find;
                    // `.len` is the field-count accessor when no `len` key
                    let h = (*obj).a as *mut Hdr;
                    if map_find(h, name).is_none() {
                        release(v);
                        if n == "len" {
                            return bx_i64((*h).len);
                        }
                        return bx_err(&format!("no field `{n}` on map"), "field");
                    }
                }
                v
            }
            T_LIST | T_TUPLE => {
                if n == "len" {
                    return bx_i64(list_len(obj));
                }
                bx_err(&format!("no field `{n}` on {}", type_name(obj)), "field")
            }
            T_STR | T_STR16 | T_STR32 => match n.as_str() {
                "len" => bx_i64(s_decode(obj).chars().count() as i64),
                "upper" | "lower" | "trim" => {
                    let empty: *mut *mut XBox = std::ptr::null_mut();
                    zaprt_mcall(obj, name, 0, empty)
                }
                _ => bx_err(&format!("no field `{n}` on str"), "field"),
            },
            T_ERR => match n.as_str() {
                "msg" => {
                    let pair = (*obj).a as *mut *mut XBox;
                    let m = *pair;
                    retain(m);
                    m
                }
                "origin" => {
                    let pair = (*obj).a as *mut *mut XBox;
                    let m = *pair.add(1);
                    retain(m);
                    m
                }
                _ => bx_err(&format!("no field `{n}` on Err"), "field"),
            },
            T_UI => {
                // forward to the GUI runtime's property read (same ABI layout)
                crate::zaprt::zaprt_ui_get(
                    obj as *const crate::zaprt::ZapBox,
                    name as *const crate::zaprt::ZapBox,
                ) as *mut XBox
            }
            _ => bx_err(&format!("cannot access field `{n}` on {}", type_name(obj)), "field"),
        }
    }
}

/* ---- method calls: the full §14 surface ---- */

fn call_fn_ptr(f: *const XBox, arg: *mut XBox) -> *mut XBox {
    unsafe {
        if (*f).tag != T_FUNC { return bx_nothing(); }
        let fp: extern "C" fn(*mut XBox) -> *mut XBox =
            std::mem::transmute((*f).a as usize);
        fp(arg)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn zaprt_mcall(
    obj: *const XBox,
    name: *const XBox,
    argc: i64,
    argv: *mut *mut XBox,
) -> *mut XBox {
    unsafe {
        let m = s_decode(name);
        let arg = |i: usize| -> *const XBox {
            if i < argc.max(0) as usize && !argv.is_null() {
                *argv.add(i)
            } else {
                std::ptr::null()
            }
        };
        let arg_owned = |i: usize| -> *mut XBox {
            let p = arg(i);
            if p.is_null() { bx_nothing() } else { retain(p as *mut XBox); p as *mut XBox }
        };
        // `.fnType(T)` works on ANY value (§8.1) — intercept before dispatch
        if m == "fnType" {
            let d = arg_owned(0);
            if (*d).tag == T_NOTHING && arg(0).is_null() {
                release(d);
                return bx_err("fnType expects a type argument", "fnType");
            }
            let r = zaprt_fntype(obj, d);
            release(d);
            return r;
        }
        match (*obj).tag {
            T_LIST | T_TUPLE => mcall_list(obj, &m, argc, arg, arg_owned),
            T_MAP => mcall_map(obj, &m, argc, arg, arg_owned),
            T_STR | T_STR16 | T_STR32 => mcall_str(obj, &m, argc, arg, arg_owned),
            T_ERR => match m.as_str() {
                "msg" | "origin" => zaprt_field(obj, name),
                _ => bx_err(&format!("no method `{m}` on Err"), "method"),
            },
            _ => bx_err(&format!("no method `{m}` on {}", type_name(obj)), "method"),
        }
    }
}

unsafe fn mcall_list(
    obj: *const XBox,
    m: &str,
    argc: i64,
    arg: impl Fn(usize) -> *const XBox,
    arg_owned: impl Fn(usize) -> *mut XBox,
) -> *mut XBox {
    unsafe {
        let n = list_len(obj);
        match m {
            "len" => bx_i64(n),
            "first" => list_get(obj, 0),
            "last" => list_get(obj, n - 1),
            "at" | "get" => {
                let i = num_f64(arg(0)).unwrap_or(0.0) as i64;
                list_get(obj, i)
            }
            "pop" => {
                let h = (*obj).a as *mut Hdr;
                if (*h).len <= 0 { return bx_nothing(); }
                (*h).len -= 1;
                let data = (*h).data as *mut *mut XBox;
                let e = *data.add((*h).len as usize);
                *data.add((*h).len as usize) = std::ptr::null_mut();
                e
            }
            "push" => {
                let v = arg_owned(0);
                list_push(obj as *mut XBox, v);
                release(v);
                bx_nothing()
            }
            "set" => {
                let i = num_f64(arg(0)).unwrap_or(0.0) as i64;
                let v = arg_owned(1);
                list_set(obj as *mut XBox, i, v);
                release(v);
                bx_nothing()
            }
            "insert" => {
                let mut i = num_f64(arg(0)).unwrap_or(0.0) as i64;
                let v = arg_owned(1);
                let h = (*obj).a as *mut Hdr;
                if i < 0 { i = 0; }
                if i > (*h).len { i = (*h).len; }
                if (*h).len >= (*h).cap {
                    let ncap = if (*h).cap == 0 { 4 } else { (*h).cap * 2 };
                    (*h).data = realloc((*h).data, (ncap * 8) as usize);
                    (*h).cap = ncap;
                }
                let data = (*h).data as *mut *mut XBox;
                // shift right
                for j in ((i as usize)..(*h).len as usize).rev() {
                    *data.add(j + 1) = *data.add(j);
                }
                retain(v);
                *data.add(i as usize) = v;
                (*h).len += 1;
                release(v);
                bx_nothing()
            }
            "remove" => {
                let i = num_f64(arg(0)).unwrap_or(0.0) as i64;
                let h = (*obj).a as *mut Hdr;
                if i < 0 || i >= (*h).len { return bx_nothing(); }
                let data = (*h).data as *mut *mut XBox;
                let e = *data.add(i as usize);
                for j in i as usize..((*h).len - 1) as usize {
                    *data.add(j) = *data.add(j + 1);
                }
                (*h).len -= 1;
                *data.add((*h).len as usize) = std::ptr::null_mut();
                e
            }
            "clear" => {
                let h = (*obj).a as *mut Hdr;
                let data = (*h).data as *mut *mut XBox;
                for i in 0..(*h).len.max(0) as usize {
                    release(*data.add(i));
                }
                (*h).len = 0;
                bx_nothing()
            }
            "reverse" => {
                let h = (*obj).a as *mut Hdr;
                let data = (*h).data as *mut *mut XBox;
                let n = (*h).len.max(0) as usize;
                let mut i = 0usize;
                let mut j = n;
                while i + 1 < j {
                    j -= 1;
                    let t = *data.add(i);
                    *data.add(i) = *data.add(j);
                    *data.add(j) = t;
                    i += 1;
                }
                bx_nothing()
            }
            "contains" => {
                let needle = arg(0);
                if needle.is_null() { return bx_bool(false); }
                let h = (*obj).a as *mut Hdr;
                let data = (*h).data as *mut *mut XBox;
                let mut found = false;
                for i in 0..(*h).len.max(0) as usize {
                    if x_equal(*data.add(i), needle) {
                        found = true;
                        break;
                    }
                }
                bx_bool(found)
            }
            "indexOf" => {
                let needle = arg(0);
                if needle.is_null() { return bx_i64(-1); }
                let h = (*obj).a as *mut Hdr;
                let data = (*h).data as *mut *mut XBox;
                for i in 0..(*h).len.max(0) as usize {
                    if x_equal(*data.add(i), needle) {
                        return bx_i64(i as i64);
                    }
                }
                bx_i64(-1)
            }
            "join" => {
                let sep = if argc > 0 { s_decode(arg(0)) } else { String::new() };
                let h = (*obj).a as *mut Hdr;
                let data = (*h).data as *mut *mut XBox;
                let parts: Vec<String> = (0..(*h).len.max(0) as usize)
                    .map(|i| display_of(*data.add(i)))
                    .collect();
                str_auto(&parts.join(&sep))
            }
            "map" | "filter" => {
                let f = arg(0);
                let keep = m == "filter";
                let out = list_new();
                let h = (*obj).a as *mut Hdr;
                let data = (*h).data as *mut *mut XBox;
                for i in 0..(*h).len.max(0) as usize {
                    let e = *data.add(i);
                    // two owned refs: one consumed by the fn call, one
                    // kept for filter's pass-through
                    retain(e);
                    retain(e);
                    let r = call_fn_ptr(f, e);
                    if keep {
                        if truthy(r) {
                            list_push(out, e);
                        }
                        release(e);
                        release(r);
                    } else {
                        list_push(out, r);
                        release(r);
                        release(e);
                    }
                }
                out
            }
            _ => bx_err(&format!("no method `{m}` on list"), "method"),
        }
    }
}

unsafe fn mcall_map(
    obj: *const XBox,
    m: &str,
    argc: i64,
    arg: impl Fn(usize) -> *const XBox,
    arg_owned: impl Fn(usize) -> *mut XBox,
) -> *mut XBox {
    unsafe {
        let _ = argc;
        match m {
            "len" => bx_i64(list_len(obj)),
            "get" => map_get(obj, arg(0)),
            "set" => {
                let k = arg_owned(0);
                let v = arg_owned(1);
                map_set(obj as *mut XBox, k, v);
                release(k);
                release(v);
                bx_nothing()
            }
            "has" => {
                let k = arg(0);
                if k.is_null() { return bx_bool(false); }
                let h = (*obj).a as *mut Hdr;
                bx_bool(map_find(h, k).is_some())
            }
            "keys" => {
                let out = list_new();
                let h = (*obj).a as *mut Hdr;
                let data = (*h).data as *mut Pair;
                for i in 0..(*h).len.max(0) as usize {
                    let k = (*data.add(i)).k;
                    retain(k);
                    list_push(out, k);
                }
                out
            }
            "values" => {
                let out = list_new();
                let h = (*obj).a as *mut Hdr;
                let data = (*h).data as *mut Pair;
                for i in 0..(*h).len.max(0) as usize {
                    let v = (*data.add(i)).v;
                    retain(v);
                    list_push(out, v);
                }
                out
            }
            "remove" => {
                let k = arg(0);
                if k.is_null() { return bx_nothing(); }
                let h = (*obj).a as *mut Hdr;
                if let Some(i) = map_find(h, k) {
                    let data = (*h).data as *mut Pair;
                    release((*data.add(i)).k);
                    release((*data.add(i)).v);
                    for j in i..((*h).len - 1).max(0) as usize {
                        *data.add(j) = *data.add(j + 1);
                    }
                    (*h).len -= 1;
                }
                bx_nothing()
            }
            "clear" => {
                let h = (*obj).a as *mut Hdr;
                let data = (*h).data as *mut Pair;
                for i in 0..(*h).len.max(0) as usize {
                    release((*data.add(i)).k);
                    release((*data.add(i)).v);
                }
                (*h).len = 0;
                bx_nothing()
            }
            _ => bx_err(&format!("no method `{m}` on map"), "method"),
        }
    }
}

unsafe fn mcall_str(
    obj: *const XBox,
    m: &str,
    argc: i64,
    arg: impl Fn(usize) -> *const XBox,
    arg_owned: impl Fn(usize) -> *mut XBox,
) -> *mut XBox {
    unsafe {
        let _ = arg_owned;
        let s = s_decode(obj);
        let chars: Vec<char> = s.chars().collect();
        match m {
            "len" => bx_i64(chars.len() as i64),
            "at" => {
                let i = num_f64(arg(0)).unwrap_or(0.0) as i64;
                match chars.get(i.max(0) as usize) {
                    Some(c) => str_auto(&c.to_string()),
                    None => bx_nothing(),
                }
            }
            "slice" => {
                // slice(start, len) — len defaults to the remaining chars
                let st = num_f64(arg(0)).unwrap_or(0.0).max(0.0) as usize;
                let st = st.min(chars.len());
                let ln = if argc > 1 {
                    num_f64(arg(1)).unwrap_or(0.0).max(0.0) as usize
                } else {
                    chars.len() - st
                };
                let hi = (st + ln).min(chars.len());
                if st >= hi { return bx_str_s(""); }
                str_auto(&chars[st..hi].iter().collect::<String>())
            }
            "contains" => {
                let needle = if arg(0).is_null() { String::new() } else { s_decode(arg(0)) };
                bx_bool(s.contains(&needle))
            }
            "startsWith" => {
                let p = if arg(0).is_null() { String::new() } else { s_decode(arg(0)) };
                bx_bool(s.starts_with(&p))
            }
            "endsWith" => {
                let p = if arg(0).is_null() { String::new() } else { s_decode(arg(0)) };
                bx_bool(s.ends_with(&p))
            }
            "indexOf" => {
                let p = if arg(0).is_null() { String::new() } else { s_decode(arg(0)) };
                bx_i64(s.find(&p).map(|i| i as i64).unwrap_or(-1))
            }
            "split" => {
                let sep = if arg(0).is_null() { String::new() } else { s_decode(arg(0)) };
                let out = list_new();
                for p in s.split(&sep) {
                    let pb = str_auto(p);
                    list_push(out, pb);
                    release(pb);
                }
                out
            }
            "replace" => {
                let from = if arg(0).is_null() { String::new() } else { s_decode(arg(0)) };
                let to = if arg(1).is_null() { String::new() } else { s_decode(arg(1)) };
                str_auto(&s.replace(&from, &to))
            }
            "upper" => str_auto(&s.to_uppercase()),
            "lower" => str_auto(&s.to_lowercase()),
            "trim" => str_auto(s.trim()),
            _ => bx_err(&format!("no method `{m}` on str"), "method"),
        }
    }
}

/* ---- for..in iteration ---- */

#[unsafe(no_mangle)]
pub unsafe extern "C" fn zaprt_iter_len(b: *const XBox) -> i64 {
    unsafe {
        match (*b).tag {
            T_STR | T_STR16 | T_STR32 => s_decode(b).chars().count() as i64,
            T_LIST | T_TUPLE | T_MAP => list_len(b),
            _ => 0,
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn zaprt_iter_get(b: *const XBox, i: i64) -> *mut XBox {
    unsafe {
        match (*b).tag {
            T_LIST | T_TUPLE => list_get(b, i),
            T_MAP => {
                let h = (*b).a as *mut Hdr;
                let n = (*h).len;
                if i < 0 || i >= n { return bx_nothing(); }
                let data = (*h).data as *mut Pair;
                let p = *data.add(i as usize);
                tuple_of(vec![{
                    retain(p.k);
                    p.k
                }, {
                    retain(p.v);
                    p.v
                }])
            }
            T_STR | T_STR16 | T_STR32 => {
                let s = s_decode(b);
                match s.chars().nth(i.max(0) as usize) {
                    Some(c) => str_auto(&c.to_string()),
                    None => bx_nothing(),
                }
            }
            _ => bx_nothing(),
        }
    }
}

/* ---- args record inside user fns (§9.5 lite: count + rest) ---- */

#[unsafe(no_mangle)]
pub unsafe extern "C" fn zaprt_args_record(n: i64) -> *mut XBox {
    unsafe {
        let b = map_new();
        let ck = bx_str_s("count");
        let cv = bx_i64(n);
        map_set(b, ck, cv);
        release(ck);
        release(cv);
        let rk = bx_str_s("rest");
        let rv = list_new();
        map_set(b, rk, rv);
        release(rk);
        release(rv);
        b
    }
}

/* ---- readInto: write a parsed stdin token into a caller slot ---- */

#[unsafe(no_mangle)]
pub unsafe extern "C" fn zaprt_read_into(slot: *mut *mut XBox) {
    unsafe {
        use std::io::BufRead;
        let stdin = std::io::stdin();
        let mut line = String::new();
        if stdin.lock().read_line(&mut line).is_err() { return; }
        let tok = line.split_whitespace().next().unwrap_or("");
        let v = if let Ok(i) = tok.parse::<i128>() {
            bx_i128(i)
        } else if let Ok(f) = tok.parse::<f64>() {
            bx_f64(f)
        } else {
            str_auto(tok)
        };
        let old = *slot;
        *slot = v;
        release(old);
    }
}

/* ================= builtin namespaces ================= */

fn xerr(msg: impl std::fmt::Display, origin: &str) -> *mut XBox {
    unsafe { bx_err(&msg.to_string(), origin) }
}

fn iso_from_secs(secs: i64) -> String {
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    let (h, m, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if mo <= 2 { y + 1 } else { y };
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}Z")
}

fn now_iso() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    iso_from_secs(secs as i64)
}

#[cfg(unix)]
fn os_name_box(s: &std::ffi::OsStr) -> *mut XBox {
    unsafe {
        use std::os::unix::ffi::OsStrExt;
        let bytes = s.as_bytes();
        if let Ok(t) = std::str::from_utf8(bytes) {
            return str_auto(t);
        }
        bx_str16_units(&bytes.iter().map(|&b| b as u16).collect::<Vec<u16>>())
    }
}
#[cfg(not(unix))]
fn os_name_box(s: &std::ffi::OsStr) -> *mut XBox {
    unsafe { str_auto(&s.to_string_lossy()) }
}

/// file.stat(dir, name, ...) and friends — join args as raw path bytes.
unsafe fn joined_path(args: &[*const XBox]) -> std::path::PathBuf {
    unsafe {
        let comps: Vec<Vec<u8>> = args
            .iter()
            .filter(|a| !a.is_null())
            .map(|a| path_bytes(*a))
            .filter(|b| !b.is_empty())
            .collect();
        if comps.is_empty() {
            return os_path(b"");
        }
        if comps.len() == 1 {
            return os_path(&comps[0]);
        }
        let mut b = comps[0].clone();
        for c in &comps[1..] {
            if !b.ends_with(b"/") {
                b.push(b'/');
            }
            b.extend(c);
        }
        os_path(&b)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn zaprt_call(
    ns: *const XBox,
    name: *const XBox,
    argc: i64,
    argv: *mut *mut XBox,
) -> *mut XBox {
    unsafe {
        let n = s_decode(ns);
        let f = s_decode(name);
        let full = format!("{n}.{f}");
        let arg = |i: usize| -> *const XBox {
            if i < argc.max(0) as usize && !argv.is_null() {
                *argv.add(i)
            } else {
                std::ptr::null()
            }
        };
        let disp = |i: usize| -> String {
            let p = arg(i);
            if p.is_null() { String::new() } else { display_of(p) }
        };
        let path1 = |i: usize| -> std::path::PathBuf {
            let p = arg(i);
            if p.is_null() { os_path(b"") } else { os_path(&path_bytes(p)) }
        };
        match full.as_str() {
            /* ---- env ---- */
            "env.get" => {
                let k = disp(0);
                match std::env::var(&k) {
                    Ok(v) => str_auto(&v),
                    Err(_) => bx_nothing(),
                }
            }
            "env.set" => {
                if argc >= 2 {
                    let k = disp(0);
                    let v = disp(1);
                    unsafe { std::env::set_var(&k, &v) };
                }
                bx_nothing()
            }
            /* ---- print ---- */
            "print.nl" => {
                let mut line = String::new();
                for i in 0..argc.max(0) as usize {
                    if i > 0 { line.push(' '); }
                    line.push_str(&disp(i));
                }
                println!("{line}");
                bx_nothing()
            }
            "print.raw" => {
                for i in 0..argc.max(0) as usize {
                    print!("{}", disp(i));
                }
                use std::io::Write;
                let _ = std::io::stdout().flush();
                bx_nothing()
            }
            "print.err" | "print.errNl" => {
                let mut line = String::new();
                for i in 0..argc.max(0) as usize {
                    if i > 0 { line.push(' '); }
                    line.push_str(&disp(i));
                }
                if full == "print.errNl" { eprintln!("{line}"); } else { eprint!("{line}"); }
                bx_nothing()
            }
            "print.fmt" => {
                for i in 0..argc.max(0) as usize {
                    if i > 0 { print!(" "); }
                    print!("{}", disp(i));
                }
                println!();
                bx_nothing()
            }
            /* ---- clock ---- */
            "clock.nowIso" => bx_str_s(&now_iso()),
            "clock.now" => bx_f64(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs_f64())
                    .unwrap_or(0.0),
            ),
            /* ---- args ---- */
            "args.list" => {
                let out = list_new();
                for s in cli_args() {
                    let b = str_auto(s);
                    list_push(out, b);
                    release(b);
                }
                out
            }
            "args.positional" => {
                let (pos, _) = parse_cli();
                let out = list_new();
                for s in pos {
                    let b = str_auto(&s);
                    list_push(out, b);
                    release(b);
                }
                out
            }
            "args.opts" => {
                let (_, opts) = parse_cli();
                let out = map_new();
                let mut defs: Vec<(String, String)> = Vec::new();
                let d = arg(0);
                if !d.is_null() {
                    // defaults map: {k: v}
                    let h = (*d).a as *mut Hdr;
                    let data = (*h).data as *mut Pair;
                    for i in 0..(*h).len.max(0) as usize {
                        let k = s_decode((*data.add(i)).k);
                        let v = display_of((*data.add(i)).v);
                        defs.push((k, v));
                    }
                }
                for (k, v) in defs {
                    let kb = str_auto(&k);
                    let vb = str_auto(&v);
                    map_set(out, kb, vb);
                    release(kb);
                    release(vb);
                }
                for (k, v) in opts {
                    let kb = str_auto(&k);
                    let vb = match v {
                        Some(s) => str_auto(&s),
                        None => {
                            let t = &X_TRUE as *const XBox as *mut XBox;
                            retain(t);
                            t
                        }
                    };
                    map_set(out, kb, vb);
                    release(kb);
                    release(vb);
                }
                out
            }
            /* ---- math ---- */
            "math.abs" => {
                let v = arg(0);
                if v.is_null() { return bx_nothing(); }
                if let Some(i) = int_val(v) { bx_i128(i.abs()) }
                else if let Some(f) = num_f64(v) { bx_f64(f.abs()) }
                else { retain(v as *mut XBox); v as *mut XBox }
            }
            "math.min" | "math.max" => {
                let mut nums: Vec<f64> = Vec::new();
                for i in 0..argc.max(0) as usize {
                    let p = arg(i);
                    if !p.is_null() {
                        if let Some(f) = num_f64(p) { nums.push(f); }
                    }
                }
                if nums.is_empty() { bx_i64(0) }
                else {
                    nums.sort_by(|a, b| a.partial_cmp(b).unwrap());
                    bx_f64(if full == "math.min" { nums[0] } else { nums[nums.len() - 1] })
                }
            }
            "math.floor" => {
                let f = arg(0);
                if f.is_null() { bx_f64(0.0) } else { bx_f64(num_f64(f).unwrap_or(0.0).floor()) }
            }
            "math.ceil" => {
                let f = arg(0);
                if f.is_null() { bx_f64(0.0) } else { bx_f64(num_f64(f).unwrap_or(0.0).ceil()) }
            }
            "math.sqrt" => {
                let f = arg(0);
                if f.is_null() { bx_f64(0.0) } else { bx_f64(num_f64(f).unwrap_or(0.0).sqrt()) }
            }
            /* ---- json ---- */
            "json.parse" => {
                let s = disp(0);
                let mut jp = JsonP { b: s.as_bytes(), i: 0 };
                jp.ws();
                jp.value()
            }
            "json.stringify" => {
                let p = arg(0);
                if p.is_null() { bx_str_s("null") } else { bx_str_s(&json_stringify_box(p)) }
            }
            /* ---- file ---- */
            "file.read" => {
                let path = path1(0);
                match std::fs::read(&path) {
                    Ok(bytes) => bx_str_s(&String::from_utf8_lossy(&bytes)),
                    Err(e) => xerr(e, "file.read"),
                }
            }
            "file.write" => {
                let path = path1(0);
                let contents = disp(1);
                match std::fs::write(&path, contents.as_bytes()) {
                    Ok(_) => bx_nothing(),
                    Err(e) => xerr(e, "file.write"),
                }
            }
            "file.append" => {
                let path = path1(0);
                let contents = disp(1);
                let r = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&path)
                    .and_then(|mut fh| std::io::Write::write_all(&mut fh, contents.as_bytes()));
                match r {
                    Ok(_) => bx_nothing(),
                    Err(e) => xerr(e, "file.append"),
                }
            }
            "file.list" => {
                let mut args: Vec<*const XBox> = Vec::new();
                for i in 0..argc.max(0) as usize { args.push(arg(i)); }
                let path = joined_path(&args);
                match std::fs::read_dir(&path) {
                    Ok(rd) => {
                        let mut names: Vec<*mut XBox> = rd
                            .flatten()
                            .map(|e| os_name_box(&e.file_name()))
                            .collect();
                        names.sort_by(|a, b| display_of(*a).cmp(&display_of(*b)));
                        let out = list_new();
                        for nb in names {
                            list_push(out, nb);
                            release(nb);
                        }
                        out
                    }
                    Err(e) => xerr(e, "file.list"),
                }
            }
            "file.exists" => {
                let mut args: Vec<*const XBox> = Vec::new();
                for i in 0..argc.max(0) as usize { args.push(arg(i)); }
                let path = joined_path(&args);
                bx_bool(path.exists())
            }
            "file.stat" => {
                let mut args: Vec<*const XBox> = Vec::new();
                for i in 0..argc.max(0) as usize { args.push(arg(i)); }
                let path = joined_path(&args);
                let sm = match std::fs::symlink_metadata(&path) {
                    Ok(m) => m,
                    Err(e) => return xerr(e, "file.stat"),
                };
                let sm_is_link = sm.file_type().is_symlink();
                let m = std::fs::metadata(&path)
                    .or_else(|_| std::fs::symlink_metadata(&path))
                    .unwrap_or(sm);
                let is_link = m.file_type().is_symlink() || sm_is_link;
                let mtime = m
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0);
                #[cfg(unix)]
                let mode = {
                    use std::os::unix::fs::PermissionsExt;
                    m.permissions().mode() & 0o7777
                };
                #[cfg(not(unix))]
                let mode = if m.permissions().readonly() { 0o444 } else { 0o666 };
                let target = if is_link {
                    std::fs::read_link(&path)
                        .ok()
                        .map(|p| os_name_box(p.as_os_str()))
                        .unwrap_or_else(|| {
                            let n = bx_nothing();
                            retain(n);
                            n
                        })
                } else {
                    let n = bx_nothing();
                    retain(n);
                    n
                };
                let out = map_new();
                let mut put = |k: &str, v: *mut XBox| {
                    let kb = bx_str_s(k);
                    map_set(out, kb, v);
                    release(kb);
                    release(v);
                };
                put("size", bx_i64(m.len() as i64));
                put("isDir", bx_bool(m.is_dir()));
                put("isFile", bx_bool(m.is_file()));
                put("isLink", bx_bool(is_link));
                put("mode", bx_i64(mode as i64));
                put("mtime", bx_i64(mtime));
                put("mtimeIso", bx_str_s(&iso_from_secs(mtime)));
                put("target", target);
                out
            }
            "file.mkdir" => {
                let mut args: Vec<*const XBox> = Vec::new();
                for i in 0..argc.max(0) as usize { args.push(arg(i)); }
                let path = joined_path(&args);
                match std::fs::create_dir_all(&path) {
                    Ok(_) => bx_nothing(),
                    Err(e) => xerr(e, "file.mkdir"),
                }
            }
            "file.remove" => {
                let mut args: Vec<*const XBox> = Vec::new();
                for i in 0..argc.max(0) as usize { args.push(arg(i)); }
                let path = joined_path(&args);
                let r = if path.is_dir() {
                    std::fs::remove_dir(&path)
                } else {
                    std::fs::remove_file(&path)
                };
                match r {
                    Ok(_) => bx_nothing(),
                    Err(e) => xerr(e, "file.remove"),
                }
            }
            "file.removeAll" => {
                let mut args: Vec<*const XBox> = Vec::new();
                for i in 0..argc.max(0) as usize { args.push(arg(i)); }
                let path = joined_path(&args);
                let r = if path.is_dir() {
                    std::fs::remove_dir_all(&path)
                } else {
                    std::fs::remove_file(&path)
                };
                match r {
                    Ok(_) => bx_nothing(),
                    Err(e) => xerr(e, "file.removeAll"),
                }
            }
            "file.rename" => {
                let from = path1(0);
                let to = path1(1);
                match std::fs::rename(&from, &to) {
                    Ok(_) => bx_nothing(),
                    Err(e) => xerr(e, "file.rename"),
                }
            }
            "file.copy" => {
                let from = path1(0);
                let to = path1(1);
                match std::fs::copy(&from, &to) {
                    Ok(n) => bx_i64(n as i64),
                    Err(e) => xerr(e, "file.copy"),
                }
            }
            /* ---- shell ---- */
            "shell.run" => {
                let cmd = disp(0);
                match run_shell(&cmd) {
                    Ok(o) => tuple_of(vec![
                        bx_str_s(&o.0),
                        bx_str_s(&o.1),
                        bx_i64(o.2 as i64),
                    ]),
                    Err(e) => xerr(e, "shell.run"),
                }
            }
            "shell.exec" => {
                // argv is already tokenized — always a direct exec, never /bin/sh
                let mut argv: Vec<String> = Vec::new();
                let lb = arg(0);
                if !lb.is_null() && (*lb).tag == T_LIST {
                    let n = list_len(lb);
                    for i in 0..n {
                        let el = list_get(lb, i);
                        argv.push(s_decode(el));
                        release(el);
                    }
                }
                match run_shell_argv(&argv) {
                    Ok(o) => tuple_of(vec![
                        bx_str_s(&o.0),
                        bx_str_s(&o.1),
                        bx_i64(o.2 as i64),
                    ]),
                    Err(e) => xerr(e, "shell.exec"),
                }
            }
            _ => bx_err(&format!("unknown builtin `{full}`"), "builtin"),
        }
    }
}

/// §9.5 CLI parse — port of interp parse_cli_args.
fn parse_cli() -> (Vec<String>, Vec<(String, Option<String>)>) {
    let a: &[String] = cli_args();
    let mut pos = Vec::new();
    let mut opts: Vec<(String, Option<String>)> = Vec::new();
    let mut literal = false;
    let mut i = 0;
    while i < a.len() {
        let t = &a[i];
        if literal {
            pos.push(t.clone());
            i += 1;
            continue;
        }
        if t == "--" {
            literal = true;
            i += 1;
            continue;
        }
        if !t.starts_with('-') || t == "-" {
            pos.push(t.clone());
            i += 1;
            continue;
        }
        if let Some(rest) = t.strip_prefix("--") {
            if let Some(eq) = rest.find('=') {
                opts.push((rest[..eq].to_string(), Some(rest[eq + 1..].to_string())));
                i += 1;
                continue;
            }
        }
        let name = t.strip_prefix("--").or_else(|| t.strip_prefix('-')).unwrap_or(t);
        if name.is_empty() {
            pos.push(t.clone());
            i += 1;
            continue;
        }
        if i + 1 < a.len() {
            let nx = &a[i + 1];
            if !nx.starts_with('-') || nx == "-" {
                opts.push((name.to_string(), Some(nx.clone())));
                i += 2;
                continue;
            }
        }
        opts.push((name.to_string(), None));
        i += 1;
    }
    (pos, opts)
}

/* ================= json (port of interp json_parse_min/stringify) ================= */

struct JsonP<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> JsonP<'a> {
    fn ws(&mut self) {
        while self.i < self.b.len() && self.b[self.i].is_ascii_whitespace() {
            self.i += 1;
        }
    }
    fn peek(&self) -> u8 {
        *self.b.get(self.i).unwrap_or(&0)
    }
    fn value(&mut self) -> *mut XBox {
        unsafe {
            self.ws();
            match self.peek() {
                b'"' => self.string(),
                b'[' => self.array(),
                b'{' => self.object(),
                b't' => { self.i += 4; &X_TRUE as *const XBox as *mut XBox }
                b'f' => { self.i += 5; &X_FALSE as *const XBox as *mut XBox }
                b'n' => { self.i += 4; bx_nothing() }
                _ => self.number(),
            }
        }
    }
    fn string(&mut self) -> *mut XBox {
        unsafe {
            self.i += 1;
            let mut out = String::new();
            while self.i < self.b.len() {
                let c = self.b[self.i];
                self.i += 1;
                if c == b'"' { break; }
                if c == b'\\' && self.i < self.b.len() {
                    let e = self.b[self.i];
                    self.i += 1;
                    match e {
                        b'n' => out.push('\n'),
                        b't' => out.push('\t'),
                        b'r' => out.push('\r'),
                        b'u' => { self.i = (self.i + 4).min(self.b.len()); out.push('?'); }
                        _ => out.push(e as char),
                    }
                } else {
                    out.push(c as char);
                }
            }
            str_auto(&out)
        }
    }
    fn number(&mut self) -> *mut XBox {
        unsafe {
            let start = self.i;
            while self.i < self.b.len()
                && matches!(self.b[self.i], b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E')
            {
                self.i += 1;
            }
            let t = std::str::from_utf8(&self.b[start..self.i]).unwrap_or("0");
            if t.contains(['.', 'e', 'E']) {
                bx_f64(t.parse().unwrap_or(0.0))
            } else if let Ok(i) = t.parse::<i128>() {
                bx_i128(i)
            } else {
                bx_f64(t.parse().unwrap_or(0.0))
            }
        }
    }
    fn array(&mut self) -> *mut XBox {
        unsafe {
            self.i += 1;
            let out = list_new();
            loop {
                self.ws();
                if self.peek() == b']' { self.i += 1; break; }
                let v = self.value();
                list_push(out, v);
                release(v);
                self.ws();
                if self.peek() == b',' { self.i += 1; continue; }
                if self.peek() == b']' { self.i += 1; break; }
                break;
            }
            out
        }
    }
    fn object(&mut self) -> *mut XBox {
        unsafe {
            self.i += 1;
            let out = map_new();
            loop {
                self.ws();
                if self.peek() == b'}' { self.i += 1; break; }
                let k = self.string();
                self.ws();
                if self.peek() == b':' { self.i += 1; }
                let v = self.value();
                map_set(out, k, v);
                release(k);
                release(v);
                self.ws();
                if self.peek() == b',' { self.i += 1; continue; }
                if self.peek() == b'}' { self.i += 1; break; }
                break;
            }
            out
        }
    }
}

unsafe fn json_stringify_box(v: *const XBox) -> String {
    unsafe {
        match (*v).tag {
            T_STR | T_STR16 | T_STR32 => {
                format!("\"{}\"", s_decode(v).replace('"', "\\\""))
            }
            T_INT => {
                let i = (((*v).a as u64 as u128) | (((*v).b as u64 as u128) << 64)) as i128;
                i.to_string()
            }
            T_FLOAT => f64::from_bits((*v).a as u64).to_string(),
            T_BOOL => if (*v).a != 0 { "true" } else { "false" }.into(),
            T_NOTHING => "null".into(),
            T_LIST | T_TUPLE => {
                let h = (*v).a as *mut Hdr;
                let n = (*h).len;
                let data = (*h).data as *mut *mut XBox;
                let inner: Vec<String> = (0..n.max(0) as usize)
                    .map(|i| json_stringify_box(*data.add(i)))
                    .collect();
                format!("[{}]", inner.join(","))
            }
            T_MAP => {
                let h = (*v).a as *mut Hdr;
                let n = (*h).len;
                let data = (*h).data as *mut Pair;
                let inner: Vec<String> = (0..n.max(0) as usize)
                    .map(|i| {
                        format!(
                            "{}:{}",
                            json_stringify_box((*data.add(i)).k),
                            json_stringify_box((*data.add(i)).v)
                        )
                    })
                    .collect();
                format!("{{{}}}", inner.join(","))
            }
            _ => format!("\"{}\"", display_of(v).replace('"', "\\\"")),
        }
    }
}

/* ---- shell.run (port of interp run_shell: direct exec, no /bin/sh) ---- */

fn run_shell_argv(argv: &[String]) -> Result<(String, String, i32), String> {
    let (prog, args) = argv.split_first().ok_or("shell.exec: empty argv")?;
    let out = std::process::Command::new(prog)
        .args(args)
        .output()
        .map_err(|e| format!("shell.exec failed: {e}"))?;
    Ok((
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
        out.status.code().unwrap_or(-1),
    ))
}

fn run_shell(cmd: &str) -> Result<(String, String, i32), String> {
    const META: &[char] = &[
        '|', '&', ';', '<', '>', '`', '$', '(', ')', '{', '}', '*', '?', '[', ']', '\'', '"',
        '\\', '~', '#', '!', '^',
    ];
    let mut argv = cmd.split_whitespace();
    let direct = !cmd.contains(META);
    let prog = if direct { argv.next() } else { None };
    let mut command = match prog {
        Some(p) => {
            let mut c = std::process::Command::new(p);
            c.args(argv);
            c
        }
        None => {
            let mut c = std::process::Command::new("/bin/sh");
            c.arg("-c").arg(cmd);
            c
        }
    };
    let out = command
        .output()
        .map_err(|e| format!("shell.run failed: {e}"))?;
    Ok((
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
        out.status.code().unwrap_or(-1),
    ))
}

/* ---- bare builtins: read/typeof/len/str/int/float/Err/exit/... ---- */

#[unsafe(no_mangle)]
pub unsafe extern "C" fn zaprt_gcall(
    name: *const XBox,
    argc: i64,
    argv: *mut *mut XBox,
) -> *mut XBox {
    unsafe {
        let n = s_decode(name);
        let arg = |i: usize| -> *const XBox {
            if i < argc.max(0) as usize && !argv.is_null() {
                *argv.add(i)
            } else {
                std::ptr::null()
            }
        };
        let first = arg(0);
        match n.as_str() {
            "read" => {
                use std::io::BufRead;
                let stdin = std::io::stdin();
                let mut line = String::new();
                match stdin.lock().read_line(&mut line) {
                    Ok(_) => {
                        let tok = line.split_whitespace().next().unwrap_or("");
                        if let Ok(i) = tok.parse::<i128>() {
                            bx_i128(i)
                        } else if let Ok(f) = tok.parse::<f64>() {
                            bx_f64(f)
                        } else {
                            str_auto(tok)
                        }
                    }
                    Err(e) => xerr(format!("read failed: {e}"), "read"),
                }
            }
            "readDialogue" => {
                let prompt = if first.is_null() { String::new() } else { display_of(first) };
                print!(">: {prompt}");
                use std::io::Write;
                let _ = std::io::stdout().flush();
                use std::io::BufRead;
                let stdin = std::io::stdin();
                let mut line = String::new();
                match stdin.lock().read_line(&mut line) {
                    Ok(0) => std::process::exit(0), // EOF: end the repl
                    Ok(_) => str_auto(line.trim_end()),
                    Err(e) => xerr(format!("read failed: {e}"), "readDialogue"),
                }
            }
            "assert" => {
                let ok = !first.is_null() && truthy(first);
                if !ok {
                    let msg = if arg(1).is_null() {
                        "assertion failed".to_string()
                    } else {
                        display_of(arg(1))
                    };
                    return xerr(format!("assert failed: {msg}"), "assert");
                }
                bx_nothing()
            }
            "typeof" => {
                if first.is_null() { bx_str_s("nothing") } else { bx_str_s(type_name(first)) }
            }
            "len" => {
                if first.is_null() { bx_i64(0) } else { zaprt_len(first) }
            }
            "str" => {
                let s = if first.is_null() { String::new() } else { display_of(first) };
                str_auto(&s)
            }
            "str8" => {
                let s = if first.is_null() { String::new() } else { s_decode(first) };
                bx_str_s(&s)
            }
            "str16" => {
                let s = if first.is_null() { String::new() } else { s_decode(first) };
                bx_str16_units(&s.encode_utf16().collect::<Vec<u16>>())
            }
            "str32" => {
                let s = if first.is_null() { String::new() } else { s_decode(first) };
                bx_str32_units(&s.chars().map(|c| c as u32).collect::<Vec<u32>>())
            }
            "int" => conv_int(first),
            "float" => conv_float(first),
            "bool" => {
                if first.is_null() { &X_FALSE as *const XBox as *mut XBox }
                else { bx_bool(truthy(first)) }
            }
            "Err" => {
                let msg = if first.is_null() { "error".to_string() } else { display_of(first) };
                bx_err(&msg, "Err")
            }
            "exit" => {
                let code = if first.is_null() { 0 } else { int_val(first).unwrap_or(0) as i32 };
                std::process::exit(code);
            }
            "weak" | "channel" | "spawn" | "parallel" | "route" | "nav.go"
            | "onClick" | "onInput" | "readInto" => bx_nothing(),
            _ => bx_err(&format!("unknown builtin `{n}`"), "builtin"),
        }
    }
}
