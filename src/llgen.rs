//! llgen.rs — native LLVM backend (§18.1).
//!
//! `zap build` compiles the program: reachable Zappr functions lower to
//! LLVM IR, llvm-sys parses + verifies the module and emits a native
//! object through the target machine, and the system clang links it.
//! The artifact is plain machine code — no interpreter, no packed
//! archive, no host binary, nothing external at run time but libc.
//!
//! Value model: every value is a refcounted 32-byte box
//! `{i64 rc, i64 tag, i64 a, i64 b}` allocated on the heap.
//!   NOTHING=0, INT=1 (i128 in a:b), FLOAT=2 (bits in a), BOOL=3,
//!   STR=4 (a = NUL-terminated bytes, b = len), LIST=5, MAP=6,
//!   TUPLE=7 (a = ptr to {len, cap, data}), FUNC=8 (a = fn ptr).
//! The runtime — boxing, refcounting, dynamic arithmetic, strings,
//! lists, maps, printing — is emitted as LLVM IR into the same module;
//! there is no C, no JavaScript, nothing but what this file generates.
//! Tagged constants (@zap_nothing/true/false) carry rc = -1: immortal,
//! retain and release are no-ops on them.
//!
//! Ownership discipline (codegen side): every expression evaluates to
//! an OWNED box. Storing into a slot/list/map/return/arg transfers it.
//! Consuming helpers (arithmetic, str_of, print…) release their args;
//! borrowed helpers (truthy, list_len, list_get…) do not — the codegen
//! releases those temporaries itself after use.

use crate::parser::{BinOp, Expr, ForPat, Item, ReassignOp, Stmt, StrPart, UnOp};
use crate::project::Project;
use std::path::Path;


// ================= runtime IR =================

/// The runtime as LLVM IR — emitted once into every compiled module.
const RUNTIME_LL: &str = r#"
@zap_nothing = global {i64, i64, i64, i64} {i64 -1, i64 0, i64 0, i64 0}
@zap_true     = global {i64, i64, i64, i64} {i64 -1, i64 3, i64 1, i64 0}
@zap_false    = global {i64, i64, i64, i64} {i64 -1, i64 3, i64 0, i64 0}

declare ptr @malloc(i64)
declare void @free(ptr)
declare i64 @strlen(ptr)
declare ptr @memcpy(ptr, ptr, i64)
declare i32 @snprintf(ptr, i64, ptr, ...)
declare i64 @strtoll(ptr, ptr, i32)
declare double @strtod(ptr, ptr)
declare i32 @strcmp(ptr, ptr)
declare void @exit(i32)
; stdout/stderr go through the runtime archive — no libc FILE symbols
; in generated code (portable across glibc and msvcrt, §18.1)
declare void @zaprt_write(ptr %p, i64 %n, i64 %err)
; native GUI runtime (§16): element values are boxes with tag 9 (UI),
; a = element id in the runtime registry. All-zaprt ABI: boxes in, box out.
declare ptr @zaprt_ui_window(ptr %title, ptr %w, ptr %h)
declare ptr @zaprt_ui_add(ptr %parent, ptr %kind, ptr %arg)
declare ptr @zaprt_ui_set(ptr %el, ptr %name, ptr %val)
declare ptr @zaprt_ui_get(ptr %el, ptr %name)
declare ptr @zaprt_ui_on(ptr %el, ptr %event, ptr %fnptr, ptr %env)
declare ptr @zaprt_ui_run(ptr %el, i64 %efficient, i64 %frame_ms)
; ---- spec-parity surface (§7-§14): implemented once in zaprt_ext ----
declare ptr @zaprt_str_lit(ptr, i64)
declare ptr @zaprt_str_cat(ptr, ptr)
declare ptr @zaprt_str_of(ptr)
declare ptr @zaprt_typeof(ptr)
declare ptr @zaprt_len(ptr)
declare ptr @zaprt_add(ptr, ptr)
declare ptr @zaprt_sub(ptr, ptr)
declare ptr @zaprt_mul(ptr, ptr)
declare ptr @zaprt_div(ptr, ptr)
declare ptr @zaprt_mod(ptr, ptr)
declare ptr @zaprt_eq(ptr, ptr)
declare ptr @zaprt_ne(ptr, ptr)
declare ptr @zaprt_lt(ptr, ptr)
declare ptr @zaprt_gt(ptr, ptr)
declare ptr @zaprt_le(ptr, ptr)
declare ptr @zaprt_ge(ptr, ptr)
declare ptr @zaprt_neg(ptr)
declare ptr @zaprt_not(ptr)
declare ptr @zaprt_conv(ptr, ptr)
declare ptr @zaprt_cast(ptr, ptr)
declare ptr @zaprt_field(ptr, ptr)
declare ptr @zaprt_mcall(ptr, ptr, i64, ptr)
declare ptr @zaprt_call(ptr, ptr, i64, ptr)
declare ptr @zaprt_gcall(ptr, i64, ptr)
declare ptr @zaprt_fntype(ptr, ptr)
declare i64 @zaprt_iter_len(ptr)
declare ptr @zaprt_iter_get(ptr, i64)
declare ptr @zaprt_args_record(i64)
declare void @zaprt_args_init(i32, ptr)
declare void @zaprt_read_into(ptr)

@.m_ovf   = private constant [28 x i8] c"zap: int overflow (bigints)\00"
@.m_type  = private constant [18 x i8] c"zap: type error: \00"
@.m_nl    = private constant [2 x i8] c"\0a\00"
@.m_big   = private constant [32 x i8] c"zap: int too large to stringify\00"
@.m_divz  = private constant [20 x i8] c"zap: divide by zero\00"
@.m_oob   = private constant [25 x i8] c"zap: index out of bounds\00"
@.m_nokey = private constant [23 x i8] c"zap: map key not found\00"
@.m_iter  = private constant [40 x i8] c"zap: for..in needs a list, tuple or str\00"
@.m_count = private constant [38 x i8] c"zap: count loop bound must be numeric\00"
@.m_add   = private constant [2 x i8] c"+\00"
@.m_sub   = private constant [2 x i8] c"-\00"
@.m_mul   = private constant [2 x i8] c"*\00"
@.m_div   = private constant [2 x i8] c"/\00"
@.m_mod   = private constant [2 x i8] c"%\00"
@.m_neg   = private constant [7 x i8] c"negate\00"
@.m_not   = private constant [4 x i8] c"not\00"
@.m_len   = private constant [4 x i8] c"len\00"
@.m_tint  = private constant [4 x i8] c"int\00"
@.m_tflt  = private constant [6 x i8] c"float\00"
@.m_exit  = private constant [27 x i8] c"zap: exit code must be int\00"
@.s_true  = private constant [5 x i8] c"true\00"
@.s_false = private constant [6 x i8] c"false\00"
@.s_other = private constant [8 x i8] c"<value>\00"
@.tn_nothing = private constant [8 x i8] c"nothing\00"
@.tn_int  = private constant [4 x i8] c"int\00"
@.tn_float = private constant [6 x i8] c"float\00"
@.tn_bool = private constant [5 x i8] c"bool\00"
@.tn_str  = private constant [4 x i8] c"str\00"
@.tn_list = private constant [5 x i8] c"list\00"
@.tn_map  = private constant [4 x i8] c"map\00"
@.tn_tuple = private constant [6 x i8] c"tuple\00"
@.tn_func = private constant [5 x i8] c"func\00"
@.tn_ui = private constant [3 x i8] c"ui\00"
@.tn_unknown = private constant [8 x i8] c"unknown\00"

declare {i128, i1} @llvm.sadd.with.overflow.i128(i128, i128)
declare double @llvm.floor.f64(double)
declare {i128, i1} @llvm.ssub.with.overflow.i128(i128, i128)
declare {i128, i1} @llvm.smul.with.overflow.i128(i128, i128)

; ---- allocation + box construction (internal, borrowed nothing) ----
define internal ptr @zap_new(i64 %tag, i64 %a, i64 %b) {
  %m = call ptr @malloc(i64 32)
  %rc = getelementptr {i64, i64, i64, i64}, ptr %m, i64 0, i32 0
  store i64 1, ptr %rc
  %tp = getelementptr {i64, i64, i64, i64}, ptr %m, i64 0, i32 1
  store i64 %tag, ptr %tp
  %ap = getelementptr {i64, i64, i64, i64}, ptr %m, i64 0, i32 2
  store i64 %a, ptr %ap
  %bp = getelementptr {i64, i64, i64, i64}, ptr %m, i64 0, i32 3
  store i64 %b, ptr %bp
  ret ptr %m
}

define internal i64 @zap_tag(ptr %v) {
  %tp = getelementptr {i64, i64, i64, i64}, ptr %v, i64 0, i32 1
  %t = load i64, ptr %tp
  ret i64 %t
}

define internal ptr @zap_new_int(i64 %lo, i64 %hi) {
  %r = call ptr @zap_new(i64 1, i64 %lo, i64 %hi)
  ret ptr %r
}

define internal ptr @zap_new_f64(double %d) {
  %b = bitcast double %d to i64
  %r = call ptr @zap_new(i64 2, i64 %b, i64 0)
  ret ptr %r
}

define internal ptr @zap_new_str(ptr %data, i64 %len) {
  %len1 = add i64 %len, 1
  %copy = call ptr @malloc(i64 %len1)
  %has = icmp sgt i64 %len, 0
  br i1 %has, label %cp, label %nul
cp:
  call ptr @memcpy(ptr %copy, ptr %data, i64 %len)
  br label %nul
nul:
  %np = getelementptr i8, ptr %copy, i64 %len
  store i8 0, ptr %np
  %cpv = ptrtoint ptr %copy to i64
  %r = call ptr @zap_new(i64 4, i64 %cpv, i64 %len)
  ret ptr %r
}

define internal ptr @zap_new_func(ptr %sym) {
  %s = ptrtoint ptr %sym to i64
  %r = call ptr @zap_new(i64 8, i64 %s, i64 0)
  ret ptr %r
}

define internal ptr @zap_str_data(ptr %v) {
  %ap = getelementptr {i64, i64, i64, i64}, ptr %v, i64 0, i32 2
  %ai = load i64, ptr %ap
  %p = inttoptr i64 %ai to ptr
  ret ptr %p
}

define internal i64 @zap_str_len(ptr %v) {
  %bp = getelementptr {i64, i64, i64, i64}, ptr %v, i64 0, i32 3
  %n = load i64, ptr %bp
  ret i64 %n
}

define internal ptr @zap_list_hdr(ptr %v) {
  %ap = getelementptr {i64, i64, i64, i64}, ptr %v, i64 0, i32 2
  %ai = load i64, ptr %ap
  %p = inttoptr i64 %ai to ptr
  ret ptr %p
}

define internal ptr @zap_map_hdr(ptr %v) {
  %ap = getelementptr {i64, i64, i64, i64}, ptr %v, i64 0, i32 2
  %ai = load i64, ptr %ap
  %p = inttoptr i64 %ai to ptr
  ret ptr %p
}

define internal i1 @zap_truthy(ptr %v) {
  %t = call i64 @zap_tag(ptr %v)
  switch i64 %t, label %other [
    i64 0, label %f0
    i64 1, label %i1
    i64 2, label %f2
    i64 3, label %b3
    i64 4, label %s4
    i64 10, label %s4
    i64 11, label %s4
    i64 12, label %f0
    i64 13, label %f0
    i64 5, label %c5
    i64 6, label %c5
    i64 7, label %c5
  ]
f0:
  ret i1 false
b3:
  %bp = getelementptr {i64, i64, i64, i64}, ptr %v, i64 0, i32 2
  %bv = load i64, ptr %bp
  %rb = icmp ne i64 %bv, 0
  ret i1 %rb
i1:
  %ip = getelementptr {i64, i64, i64, i64}, ptr %v, i64 0, i32 2
  %x = load i128, ptr %ip, align 16
  %z = icmp eq i128 %x, 0
  %ri = xor i1 %z, true
  ret i1 %ri
f2:
  %fp = getelementptr {i64, i64, i64, i64}, ptr %v, i64 0, i32 2
  %fi = load i64, ptr %fp
  %d = bitcast i64 %fi to double
  %dz = fcmp une double %d, 0.0
  ret i1 %dz
s4:
  %n = call i64 @zap_str_len(ptr %v)
  %nz = icmp ne i64 %n, 0
  ret i1 %nz
c5:
  %hdr = call ptr @zap_list_hdr(ptr %v)
  %lp = getelementptr {i64, i64, ptr}, ptr %hdr, i64 0, i32 0
  %ln = load i64, ptr %lp
  %lnz = icmp ne i64 %ln, 0
  ret i1 %lnz
other:
  ret i1 true
}

define void @zap_retain(ptr %v) {
  %rc = getelementptr {i64, i64, i64, i64}, ptr %v, i64 0, i32 0
  %n = load i64, ptr %rc
  %imm = icmp eq i64 %n, -1
  br i1 %imm, label %out, label %inc
inc:
  %n1 = add i64 %n, 1
  store i64 %n1, ptr %rc
  br label %out
out:
  ret void
}

define void @zap_release(ptr %v) {
  %rc = getelementptr {i64, i64, i64, i64}, ptr %v, i64 0, i32 0
  %n = load i64, ptr %rc
  %imm = icmp eq i64 %n, -1
  br i1 %imm, label %out, label %dec
dec:
  %n1 = sub i64 %n, 1
  store i64 %n1, ptr %rc
  %dead = icmp eq i64 %n1, 0
  br i1 %dead, label %dofree, label %out
dofree:
  %t = call i64 @zap_tag(ptr %v)
  switch i64 %t, label %plain [
    i64 4, label %freestr
    i64 10, label %freestr
    i64 11, label %freestr
    i64 13, label %freestr
    i64 12, label %freeerr
    i64 5, label %freelist
    i64 6, label %freemap
    i64 7, label %freelist
  ]
freestr:
  %ap = getelementptr {i64, i64, i64, i64}, ptr %v, i64 0, i32 2
  %ai = load i64, ptr %ap
  %data = inttoptr i64 %ai to ptr
  call void @free(ptr %data)
  br label %plain
freeerr:
  ; err payload: malloc'd {msg, origin} box pair
  %ep = getelementptr {i64, i64, i64, i64}, ptr %v, i64 0, i32 2
  %ei = load i64, ptr %ep
  %epa = inttoptr i64 %ei to ptr
  %ek = getelementptr {ptr, ptr}, ptr %epa, i64 0, i32 0
  %ekv = load ptr, ptr %ek
  call void @zap_release(ptr %ekv)
  %ev = getelementptr {ptr, ptr}, ptr %epa, i64 0, i32 1
  %evv = load ptr, ptr %ev
  call void @zap_release(ptr %evv)
  call void @free(ptr %epa)
  br label %plain
freemap:
  ; maps store {ptr k, ptr v} pairs (16 bytes each) — release each
  %mp = getelementptr {i64, i64, i64, i64}, ptr %v, i64 0, i32 2
  %mi = load i64, ptr %mp
  %mhdr = inttoptr i64 %mi to ptr
  %mlp = getelementptr {i64, i64, ptr}, ptr %mhdr, i64 0, i32 0
  %mlen = load i64, ptr %mlp
  %mdp = getelementptr {i64, i64, ptr}, ptr %mhdr, i64 0, i32 2
  %mda = load ptr, ptr %mdp
  br label %mloop
mloop:
  %mi2 = phi i64 [ 0, %freemap ], [ %minc, %mnext ]
  %mdone = icmp sge i64 %mi2, %mlen
  br i1 %mdone, label %mfin, label %mbody
mbody:
  %moff = mul i64 %mi2, 16
  %mep = getelementptr i8, ptr %mda, i64 %moff
  %mkp = getelementptr {ptr, ptr}, ptr %mep, i64 0, i32 0
  %mk = load ptr, ptr %mkp
  call void @zap_release(ptr %mk)
  %mvp = getelementptr {ptr, ptr}, ptr %mep, i64 0, i32 1
  %mv = load ptr, ptr %mvp
  call void @zap_release(ptr %mv)
  br label %mnext
mnext:
  %minc = add i64 %mi2, 1
  br label %mloop
mfin:
  call void @free(ptr %mda)
  call void @free(ptr %mhdr)
  br label %plain
freelist:
  %lp = getelementptr {i64, i64, i64, i64}, ptr %v, i64 0, i32 2
  %li = load i64, ptr %lp
  %lhdr = inttoptr i64 %li to ptr
  %llp = getelementptr {i64, i64, ptr}, ptr %lhdr, i64 0, i32 0
  %llen = load i64, ptr %llp
  %ldp = getelementptr {i64, i64, ptr}, ptr %lhdr, i64 0, i32 2
  %lda = load ptr, ptr %ldp
  br label %lloop
lloop:
  %li2 = phi i64 [ 0, %freelist ], [ %linc, %lnext ]
  %ldone = icmp sge i64 %li2, %llen
  br i1 %ldone, label %lfin, label %lbody
lbody:
  %loff = mul i64 %li2, 8
  %lep = getelementptr i8, ptr %lda, i64 %loff
  %el = load ptr, ptr %lep
  call void @zap_release(ptr %el)
  br label %lnext
lnext:
  %linc = add i64 %li2, 1
  br label %lloop
lfin:
  call void @free(ptr %lda)
  call void @free(ptr %lhdr)
  br label %plain
plain:
  call void @free(ptr %v)
  br label %out
out:
  ret void
}

define internal void @zap_panic(ptr %msg) {
  %l = call i64 @strlen(ptr %msg)
  call void @zaprt_write(ptr %msg, i64 %l, i64 1)
  call void @zaprt_write(ptr @.m_nl, i64 1, i64 1)
  call void @exit(i32 101)
  unreachable
}

define internal void @zap_type_panic(ptr %what, ptr %l, ptr %r) {
  call void @zaprt_write(ptr @.m_type, i64 17, i64 1)
  %l2 = call i64 @strlen(ptr %what)
  call void @zaprt_write(ptr %what, i64 %l2, i64 1)
  call void @zaprt_write(ptr @.m_nl, i64 1, i64 1)
  call void @exit(i32 101)
  unreachable
}

define internal double @zap_to_f(ptr %v, i64 %t) {
  %isf = icmp eq i64 %t, 2
  br i1 %isf, label %f, label %i
f:
  %d = call double @zap_unbox_f(ptr %v)
  ret double %d
i:
  %ap = getelementptr {i64, i64, i64, i64}, ptr %v, i64 0, i32 2
  %x = load i128, ptr %ap, align 16
  %d2 = sitofp i128 %x to double
  ret double %d2
}

define internal double @zap_unbox_f(ptr %v) {
  %ap = getelementptr {i64, i64, i64, i64}, ptr %v, i64 0, i32 2
  %ai = load i64, ptr %ap
  %d = bitcast i64 %ai to double
  ret double %d
}

define internal void @zap_load_i128(ptr %v, ptr %outp) {
  %ap = getelementptr {i64, i64, i64, i64}, ptr %v, i64 0, i32 2
  %x = load i128, ptr %ap, align 16
  store i128 %x, ptr %outp
  ret void
}

define internal ptr @zap_store_i128(i128 %x) {
  %sp = alloca i128, align 16
  store i128 %x, ptr %sp
  %lo = load i64, ptr %sp
  %hip = getelementptr i64, ptr %sp, i64 1
  %hi = load i64, ptr %hip
  %r = call ptr @zap_new_int(i64 %lo, i64 %hi)
  ret ptr %r
}

; ---------- arithmetic ----------

; ---------- arithmetic ----------
; consuming: release both params, return an owned box

define ptr @zap_add(ptr %l, ptr %r) {
entry:
  %lt = call i64 @zap_tag(ptr %l)
  %rt = call i64 @zap_tag(ptr %r)
  %li = icmp eq i64 %lt, 1
  %ri = icmp eq i64 %rt, 1
  %bothint = and i1 %li, %ri
  br i1 %bothint, label %int, label %dispatch

int:
  %lap = getelementptr {i64, i64, i64, i64}, ptr %l, i64 0, i32 2
  %rap = getelementptr {i64, i64, i64, i64}, ptr %r, i64 0, i32 2
  %a = load i128, ptr %lap, align 16
  %b = load i128, ptr %rap, align 16
  %ov = call {i128, i1} @llvm.sadd.with.overflow.i128(i128 %a, i128 %b)
  %s = extractvalue {i128, i1} %ov, 0
  %of = extractvalue {i128, i1} %ov, 1
  br i1 %of, label %ovpanic, label %ibox

ovpanic:
  call void @zap_panic(ptr @.m_ovf)
  unreachable

ibox:
  %res = call ptr @zap_store_i128(i128 %s)
  call void @zap_release(ptr %l)
  call void @zap_release(ptr %r)
  ret ptr %res

dispatch:
  %lf = icmp eq i64 %lt, 2
  %rf = icmp eq i64 %rt, 2
  %anyf = or i1 %lf, %rf
  br i1 %anyf, label %flt, label %chks

flt:
  %d1 = call double @zap_to_f(ptr %l, i64 %lt)
  %d2 = call double @zap_to_f(ptr %r, i64 %rt)
  %ds = fadd double %d1, %d2
  %fres = call ptr @zap_new_f64(double %ds)
  call void @zap_release(ptr %l)
  call void @zap_release(ptr %r)
  ret ptr %fres

chks:
  %ls = icmp eq i64 %lt, 4
  %rs = icmp eq i64 %rt, 4
  %anys = or i1 %ls, %rs
  br i1 %anys, label %str, label %bad

str:
  %s1 = call ptr @zap_str_of(ptr %l)
  %s2 = call ptr @zap_str_of(ptr %r)
  %sres = call ptr @zap_str_cat(ptr %s1, ptr %s2)
  ret ptr %sres

bad:
  call void @zap_type_panic(ptr @.m_add, ptr %l, ptr %r)
  unreachable
}

; shared body for sub/mul/div/mod: dispatch to the op on i128, f64 or str
define ptr @zap_sub(ptr %l, ptr %r) {
entry:
  %lt = call i64 @zap_tag(ptr %l)
  %rt = call i64 @zap_tag(ptr %r)
  %li = icmp eq i64 %lt, 1
  %ri = icmp eq i64 %rt, 1
  %bothint = and i1 %li, %ri
  br i1 %bothint, label %int, label %dispatch

int:
  %lap = getelementptr {i64, i64, i64, i64}, ptr %l, i64 0, i32 2
  %rap = getelementptr {i64, i64, i64, i64}, ptr %r, i64 0, i32 2
  %a = load i128, ptr %lap, align 16
  %b = load i128, ptr %rap, align 16
  %ov = call {i128, i1} @llvm.ssub.with.overflow.i128(i128 %a, i128 %b)
  %s = extractvalue {i128, i1} %ov, 0
  %of = extractvalue {i128, i1} %ov, 1
  br i1 %of, label %ovpanic, label %ibox

ovpanic:
  call void @zap_panic(ptr @.m_ovf)
  unreachable

ibox:
  %res = call ptr @zap_store_i128(i128 %s)
  call void @zap_release(ptr %l)
  call void @zap_release(ptr %r)
  ret ptr %res

dispatch:
  %lf = icmp eq i64 %lt, 2
  %rf = icmp eq i64 %rt, 2
  %anyf = or i1 %lf, %rf
  br i1 %anyf, label %flt, label %bad

flt:
  %d1 = call double @zap_to_f(ptr %l, i64 %lt)
  %d2 = call double @zap_to_f(ptr %r, i64 %rt)
  %ds = fsub double %d1, %d2
  %fres = call ptr @zap_new_f64(double %ds)
  call void @zap_release(ptr %l)
  call void @zap_release(ptr %r)
  ret ptr %fres

bad:
  call void @zap_type_panic(ptr @.m_sub, ptr %l, ptr %r)
  unreachable
}

define ptr @zap_mul(ptr %l, ptr %r) {
entry:
  %lt = call i64 @zap_tag(ptr %l)
  %rt = call i64 @zap_tag(ptr %r)
  %li = icmp eq i64 %lt, 1
  %ri = icmp eq i64 %rt, 1
  %bothint = and i1 %li, %ri
  br i1 %bothint, label %int, label %dispatch

int:
  %lap = getelementptr {i64, i64, i64, i64}, ptr %l, i64 0, i32 2
  %rap = getelementptr {i64, i64, i64, i64}, ptr %r, i64 0, i32 2
  %a = load i128, ptr %lap, align 16
  %b = load i128, ptr %rap, align 16
  %ov = call {i128, i1} @llvm.smul.with.overflow.i128(i128 %a, i128 %b)
  %s = extractvalue {i128, i1} %ov, 0
  %of = extractvalue {i128, i1} %ov, 1
  br i1 %of, label %ovpanic, label %ibox

ovpanic:
  call void @zap_panic(ptr @.m_ovf)
  unreachable

ibox:
  %res = call ptr @zap_store_i128(i128 %s)
  call void @zap_release(ptr %l)
  call void @zap_release(ptr %r)
  ret ptr %res

dispatch:
  %lf = icmp eq i64 %lt, 2
  %rf = icmp eq i64 %rt, 2
  %anyf = or i1 %lf, %rf
  br i1 %anyf, label %flt, label %bad

flt:
  %d1 = call double @zap_to_f(ptr %l, i64 %lt)
  %d2 = call double @zap_to_f(ptr %r, i64 %rt)
  %ds = fmul double %d1, %d2
  %fres = call ptr @zap_new_f64(double %ds)
  call void @zap_release(ptr %l)
  call void @zap_release(ptr %r)
  ret ptr %fres

bad:
  call void @zap_type_panic(ptr @.m_mul, ptr %l, ptr %r)
  unreachable
}

; div/mod: i128 hardware divide traps on INT_MIN / -1 and / 0 — check first

define internal ptr @zap_divmod(ptr %l, ptr %r, i1 %ismod) {
entry:
  %lt = call i64 @zap_tag(ptr %l)
  %rt = call i64 @zap_tag(ptr %r)
  %li = icmp eq i64 %lt, 1
  %ri = icmp eq i64 %rt, 1
  %bothint = and i1 %li, %ri
  br i1 %bothint, label %int, label %dispatch

int:
  %lap = getelementptr {i64, i64, i64, i64}, ptr %l, i64 0, i32 2
  %rap = getelementptr {i64, i64, i64, i64}, ptr %r, i64 0, i32 2
  %a = load i128, ptr %lap, align 16
  %b = load i128, ptr %rap, align 16
  %z = icmp eq i128 %b, 0
  br i1 %z, label %zpanic, label %chkmin
zpanic:
  call void @zap_panic(ptr @.m_divz)
  unreachable
chkmin:
  %ismin = icmp eq i128 %a, -170141183460469231731687303715884105728
  %m1 = icmp eq i128 %b, -1
  %trap = and i1 %ismin, %m1
  br i1 %trap, label %ovpanic, label %doop
doop:
  br i1 %ismod, label %domod, label %dodiv
domod:
  %s1 = srem i128 %a, %b
  br label %ibox
dodiv:
  %s2 = sdiv i128 %a, %b
  br label %ibox
ovpanic:
  call void @zap_panic(ptr @.m_ovf)
  unreachable
ibox:
  %s = phi i128 [ %s1, %domod ], [ %s2, %dodiv ]
  %res = call ptr @zap_store_i128(i128 %s)
  call void @zap_release(ptr %l)
  call void @zap_release(ptr %r)
  ret ptr %res

dispatch:
  %lf = icmp eq i64 %lt, 2
  %rf = icmp eq i64 %rt, 2
  %anyf = or i1 %lf, %rf
  br i1 %anyf, label %flt, label %bad

flt:
  %d1 = call double @zap_to_f(ptr %l, i64 %lt)
  %d2 = call double @zap_to_f(ptr %r, i64 %rt)
  br i1 %ismod, label %fmod, label %fdiv
fmod:
  %dsm = frem double %d1, %d2
  br label %fbox
fdiv:
  %dsd = fdiv double %d1, %d2
  br label %fbox
fbox:
  %dx = phi double [ %dsm, %fmod ], [ %dsd, %fdiv ]
  %fres = call ptr @zap_new_f64(double %dx)
  call void @zap_release(ptr %l)
  call void @zap_release(ptr %r)
  ret ptr %fres

bad:
  %nm = select i1 %ismod, ptr @.m_mod, ptr @.m_div
  call void @zap_type_panic(ptr %nm, ptr %l, ptr %r)
  unreachable
}

define ptr @zap_div(ptr %l, ptr %r) {
  %r2 = call ptr @zap_divmod(ptr %l, ptr %r, i1 0)
  ret ptr %r2
}

define ptr @zap_mod(ptr %l, ptr %r) {
  %r2 = call ptr @zap_divmod(ptr %l, ptr %r, i1 1)
  ret ptr %r2
}

; ---------- comparison: returns an owned bool box ----------

define internal i1 @zap_cmp_raw(ptr %l, ptr %r, i32 %op) {
  ; op: 0=eq 1=ne 2=lt 3=gt 4=le 5=ge — no release
  %lt = call i64 @zap_tag(ptr %l)
  %rt = call i64 @zap_tag(ptr %r)
  %li = icmp eq i64 %lt, 1
  %ri = icmp eq i64 %rt, 1
  %bothint = and i1 %li, %ri
  br i1 %bothint, label %int, label %dispatch

int:
  %lap = getelementptr {i64, i64, i64, i64}, ptr %l, i64 0, i32 2
  %rap = getelementptr {i64, i64, i64, i64}, ptr %r, i64 0, i32 2
  %a = load i128, ptr %lap, align 16
  %b = load i128, ptr %rap, align 16
  switch i32 %op, label %ieq [
    i32 1, label %ine
    i32 2, label %ilt
    i32 3, label %igt
    i32 4, label %ile
    i32 5, label %ige
  ]
ieq:
  %x0 = icmp eq i128 %a, %b
  ret i1 %x0
ine:
  %x1 = icmp ne i128 %a, %b
  ret i1 %x1
ilt:
  %x2 = icmp slt i128 %a, %b
  ret i1 %x2
igt:
  %x3 = icmp sgt i128 %a, %b
  ret i1 %x3
ile:
  %x4 = icmp sle i128 %a, %b
  ret i1 %x4
ige:
  %x5 = icmp sge i128 %a, %b
  ret i1 %x5

dispatch:
  %lf = icmp eq i64 %lt, 2
  %rf = icmp eq i64 %rt, 2
  %anyf = or i1 %lf, %rf
  %lb = icmp eq i64 %lt, 3
  %rb = icmp eq i64 %rt, 3
  %bothb = and i1 %lb, %rb
  %numcmp = or i1 %anyf, %bothb
  br i1 %numcmp, label %flt, label %chks

flt:
  %d1 = call double @zap_to_f(ptr %l, i64 %lt)
  %d2 = call double @zap_to_f(ptr %r, i64 %rt)
  switch i32 %op, label %feq [
    i32 1, label %fne
    i32 2, label %flt2
    i32 3, label %fgt
    i32 4, label %fle
    i32 5, label %fge
  ]
feq:
  %y0 = fcmp oeq double %d1, %d2
  ret i1 %y0
fne:
  %y1 = fcmp one double %d1, %d2
  ret i1 %y1
flt2:
  %y2 = fcmp olt double %d1, %d2
  ret i1 %y2
fgt:
  %y3 = fcmp ogt double %d1, %d2
  ret i1 %y3
fle:
  %y4 = fcmp ole double %d1, %d2
  ret i1 %y4
fge:
  %y5 = fcmp oge double %d1, %d2
  ret i1 %y5

chks:
  %ls = icmp eq i64 %lt, 4
  %rs = icmp eq i64 %rt, 4
  %bothstr = and i1 %ls, %rs
  br i1 %bothstr, label %str, label %ptrcmp

str:
  %s1 = call ptr @zap_str_data(ptr %l)
  %s2 = call ptr @zap_str_data(ptr %r)
  %c = call i32 @strcmp(ptr %s1, ptr %s2)
  %cz = icmp eq i32 %c, 0
  %cn = icmp slt i32 %c, 0
  %cg = icmp sgt i32 %c, 0
  switch i32 %op, label %seq [
    i32 1, label %sne
    i32 2, label %slt
    i32 3, label %sgt
    i32 4, label %sle
    i32 5, label %sge
  ]
seq:
  ret i1 %cz
sne:
  %z1 = xor i1 %cz, true
  ret i1 %z1
slt:
  ret i1 %cn
sgt:
  ret i1 %cg
sle:
  %z4 = xor i1 %cg, true
  ret i1 %z4
sge:
  %z5 = xor i1 %cn, true
  ret i1 %z5

ptrcmp:
  %eqp = icmp eq ptr %l, %r
  %isne = icmp eq i32 %op, 1
  %isneeq = icmp eq i32 %op, 0
  %r1 = and i1 %isne, %eqp
  %r0 = xor i1 %r1, true
  %r2 = select i1 %isne, i1 %r0, i1 %eqp
  ; identity comparison for everything else (lists, maps, funcs, nulls)
  ret i1 %r2
}

define ptr @zap_eq(ptr %l, ptr %r) {
  %b = call i1 @zap_cmp_raw(ptr %l, ptr %r, i32 0)
  call void @zap_release(ptr %l)
  call void @zap_release(ptr %r)
  %res = select i1 %b, ptr @zap_true, ptr @zap_false
  ret ptr %res
}

define ptr @zap_ne(ptr %l, ptr %r) {
  %b = call i1 @zap_cmp_raw(ptr %l, ptr %r, i32 1)
  call void @zap_release(ptr %l)
  call void @zap_release(ptr %r)
  %res = select i1 %b, ptr @zap_true, ptr @zap_false
  ret ptr %res
}

define ptr @zap_lt(ptr %l, ptr %r) {
  %b = call i1 @zap_cmp_raw(ptr %l, ptr %r, i32 2)
  call void @zap_release(ptr %l)
  call void @zap_release(ptr %r)
  %res = select i1 %b, ptr @zap_true, ptr @zap_false
  ret ptr %res
}

define ptr @zap_gt(ptr %l, ptr %r) {
  %b = call i1 @zap_cmp_raw(ptr %l, ptr %r, i32 3)
  call void @zap_release(ptr %l)
  call void @zap_release(ptr %r)
  %res = select i1 %b, ptr @zap_true, ptr @zap_false
  ret ptr %res
}

define ptr @zap_le(ptr %l, ptr %r) {
  %b = call i1 @zap_cmp_raw(ptr %l, ptr %r, i32 4)
  call void @zap_release(ptr %l)
  call void @zap_release(ptr %r)
  %res = select i1 %b, ptr @zap_true, ptr @zap_false
  ret ptr %res
}

define ptr @zap_ge(ptr %l, ptr %r) {
  %b = call i1 @zap_cmp_raw(ptr %l, ptr %r, i32 5)
  call void @zap_release(ptr %l)
  call void @zap_release(ptr %r)
  %res = select i1 %b, ptr @zap_true, ptr @zap_false
  ret ptr %res
}

; ---------- unary ----------

define ptr @zap_neg(ptr %v) {
entry:
  %t = call i64 @zap_tag(ptr %v)
  %i = icmp eq i64 %t, 1
  br i1 %i, label %int, label %chkf
int:
  %ap = getelementptr {i64, i64, i64, i64}, ptr %v, i64 0, i32 2
  %a = load i128, ptr %ap, align 16
  %ov = call {i128, i1} @llvm.ssub.with.overflow.i128(i128 0, i128 %a)
  %s = extractvalue {i128, i1} %ov, 0
  %of = extractvalue {i128, i1} %ov, 1
  br i1 %of, label %ovpanic, label %ibox
ovpanic:
  call void @zap_panic(ptr @.m_ovf)
  unreachable
ibox:
  %res = call ptr @zap_store_i128(i128 %s)
  call void @zap_release(ptr %v)
  ret ptr %res
chkf:
  %f = icmp eq i64 %t, 2
  br i1 %f, label %flt, label %bad
flt:
  %d = call double @zap_unbox_f(ptr %v)
  %dn = fneg double %d
  %fres = call ptr @zap_new_f64(double %dn)
  call void @zap_release(ptr %v)
  ret ptr %fres
bad:
  call void @zap_type_panic(ptr @.m_neg, ptr %v, ptr %v)
  unreachable
}

define ptr @zap_not(ptr %v) {
entry:
  %t = call i64 @zap_tag(ptr %v)
  %b = icmp eq i64 %t, 3
  br i1 %b, label %bool, label %bad
bool:
  %ap = getelementptr {i64, i64, i64, i64}, ptr %v, i64 0, i32 2
  %a = load i64, ptr %ap
  %isT = icmp ne i64 %a, 0
  %res = select i1 %isT, ptr @zap_false, ptr @zap_true
  call void @zap_release(ptr %v)
  ret ptr %res
bad:
  call void @zap_type_panic(ptr @.m_not, ptr %v, ptr %v)
  unreachable
}

; ---------- string conversion (consuming) ----------

@.fmt_d = private unnamed_addr constant [5 x i8] c"%lld\00"
@.fmt_u = private unnamed_addr constant [5 x i8] c"%llu\00"
@.fmt_g = private unnamed_addr constant [3 x i8] c"%g\00"
@.fmt_f1 = private unnamed_addr constant [5 x i8] c"%.1f\00"
@.fmt_pg = private unnamed_addr constant [5 x i8] c"%.*g\00"

define ptr @zap_str_of(ptr %v) {
entry:
  %t = call i64 @zap_tag(ptr %v)
  switch i64 %t, label %bad [
    i64 1, label %int
    i64 2, label %flt
    i64 3, label %bool
    i64 4, label %str
  ]
int:
  %ap = getelementptr {i64, i64, i64, i64}, ptr %v, i64 0, i32 2
  %x = load i128, ptr %ap, align 16
  %sp = alloca i128, align 16
  store i128 %x, ptr %sp
  %lo = load i64, ptr %sp
  %hip = getelementptr i64, ptr %sp, i64 1
  %hi = load i64, ptr %hip
  %fp = alloca [48 x i8]
  %hiz = icmp eq i64 %hi, 0
  %him1 = icmp eq i64 %hi, -1
  %loneg = icmp slt i64 %lo, 0
  %neg64 = and i1 %him1, %loneg
  br i1 %hiz, label %pos64, label %chk64
pos64:
  %np = call i32 @snprintf(ptr %fp, i64 47, ptr @.fmt_d, i64 %lo)
  %np64 = sext i32 %np to i64
  br label %donestr
chk64:
  br i1 %neg64, label %neg64b, label %toobig
neg64b:
  %mag = sub i64 0, %lo
  store i8 45, ptr %fp
  %body = getelementptr i8, ptr %fp, i64 1
  %nn = call i32 @snprintf(ptr %body, i64 46, ptr @.fmt_u, i64 %mag)
  %nn1 = add i32 %nn, 1
  %nn64 = sext i32 %nn1 to i64
  br label %donestr
toobig:
  call void @zap_panic(ptr @.m_big)
  unreachable
donestr:
  %len64 = phi i64 [ %np64, %pos64 ], [ %nn64, %neg64b ]
  %res = call ptr @zap_new_str(ptr %fp, i64 %len64)
  call void @zap_release(ptr %v)
  ret ptr %res
flt:
  %d = call double @zap_unbox_f(ptr %v)
  %fp2 = alloca [340 x i8]
  %fl = call double @llvm.floor.f64(double %d)
  %dint = fcmp oeq double %d, %fl
  br i1 %dint, label %fltfix, label %fltshort
fltfix:
  %n2 = call i32 @snprintf(ptr %fp2, i64 339, ptr @.fmt_f1, double %d)
  br label %fltdone
fltshort:
  %prec = phi i64 [ 1, %flt ], [ %pn, %fltstep ]
  %pc = trunc i64 %prec to i32
  %n3 = call i32 @snprintf(ptr %fp2, i64 339, ptr @.fmt_pg, i32 %pc, double %d)
  %back = call double @strtod(ptr %fp2, ptr null)
  %rok = fcmp oeq double %back, %d
  %pn = add i64 %prec, 1
  %maxed = icmp uge i64 %pn, 18
  %fin = or i1 %rok, %maxed
  br i1 %fin, label %fltdone, label %fltstep
fltstep:
  br label %fltshort
fltdone:
  %lenp = phi i32 [ %n2, %fltfix ], [ %n3, %fltshort ]
  %len2 = sext i32 %lenp to i64
  %res2 = call ptr @zap_new_str(ptr %fp2, i64 %len2)
  call void @zap_release(ptr %v)
  ret ptr %res2
bool:
  %bp = getelementptr {i64, i64, i64, i64}, ptr %v, i64 0, i32 2
  %bv = load i64, ptr %bp
  %isT = icmp ne i64 %bv, 0
  %sptr = select i1 %isT, ptr @.s_true, ptr @.s_false
  %slen = select i1 %isT, i64 4, i64 5
  %res3 = call ptr @zap_new_str(ptr %sptr, i64 %slen)
  call void @zap_release(ptr %v)
  ret ptr %res3
str:
  call void @zap_retain(ptr %v)
  ret ptr %v
bad:
  ; lists/tuples/maps: shallow display is interp's job — native prints a marker
  call void @zap_retain(ptr %v)
  %dres = call ptr @zap_new_str(ptr @.s_other, i64 9)
  call void @zap_release(ptr %v)
  ret ptr %dres
}

; consuming both: concat
define ptr @zap_str_cat(ptr %l, ptr %r) {
entry:
  %lp = call ptr @zap_str_data(ptr %l)
  %rp = call ptr @zap_str_data(ptr %r)
  %ll = call i64 @zap_str_len(ptr %l)
  %rl = call i64 @zap_str_len(ptr %r)
  %tot = add i64 %ll, %rl
  %tot1 = add i64 %tot, 1
  %buf = call ptr @malloc(i64 %tot1)
  call ptr @memcpy(ptr %buf, ptr %lp, i64 %ll)
  %rp2 = getelementptr i8, ptr %buf, i64 %ll
  call ptr @memcpy(ptr %rp2, ptr %rp, i64 %rl)
  %np = getelementptr i8, ptr %buf, i64 %tot
  store i8 0, ptr %np
  %bp = ptrtoint ptr %buf to i64
  %res = call ptr @zap_new(i64 4, i64 %bp, i64 %tot)
  call void @zap_release(ptr %l)
  call void @zap_release(ptr %r)
  ret ptr %res
}

; ---------- list helpers ----------
; transfer semantics: zap_list_from takes ownership of the n boxed elems stored consecutively at elems (each 8-byte ptr); caller must not free them

define internal ptr @zap_list_from(i64 %n, ptr %elems) {
  %cap0 = icmp eq i64 %n, 0
  %cap = select i1 %cap0, i64 4, i64 %n
  %hdrsize = mul i64 %cap, 8
  %data = call ptr @malloc(i64 %hdrsize)
  %copysz = mul i64 %n, 8
  %c1 = icmp sgt i64 %copysz, 0
  br i1 %c1, label %cp, label %nocp
cp:
  call ptr @memcpy(ptr %data, ptr %elems, i64 %copysz)
  br label %nocp
nocp:
  %hdr = call ptr @malloc(i64 24)
  %hp = getelementptr {i64, i64, ptr}, ptr %hdr, i64 0, i32 0
  store i64 %n, ptr %hp
  %hp2 = getelementptr {i64, i64, ptr}, ptr %hdr, i64 0, i32 1
  store i64 %cap, ptr %hp2
  %hp3 = getelementptr {i64, i64, ptr}, ptr %hdr, i64 0, i32 2
  store ptr %data, ptr %hp3
  %hpv = ptrtoint ptr %hdr to i64
  %r = call ptr @zap_new(i64 5, i64 %hpv, i64 %n)
  ret ptr %r
}

define ptr @zap_list_len(ptr %v) {
  %hdr = call ptr @zap_list_hdr(ptr %v)
  %lp = getelementptr {i64, i64, ptr}, ptr %hdr, i64 0, i32 0
  %n = load i64, ptr %lp
  %nx = sext i64 %n to i128
  %res = call ptr @zap_store_i128(i128 %nx)
  ret ptr %res
}

define ptr @zap_list_get(ptr %v, ptr %iv) {
  %hdr = call ptr @zap_list_hdr(ptr %v)
  %lp = getelementptr {i64, i64, ptr}, ptr %hdr, i64 0, i32 0
  %n = load i64, ptr %lp
  %iap = getelementptr {i64, i64, i64, i64}, ptr %iv, i64 0, i32 2
  %i = load i128, ptr %iap, align 16
  %ii = trunc i128 %i to i64
  %neg = icmp slt i64 %ii, 0
  %adj = add i64 %ii, %n
  %idx = select i1 %neg, i64 %adj, i64 %ii
  %oob = icmp sge i64 %idx, %n
  %negz = icmp slt i64 %idx, 0
  %bad = or i1 %oob, %negz
  br i1 %bad, label %panic, label %ok
panic:
  call void @zap_panic(ptr @.m_oob)
  unreachable
ok:
  %dp = getelementptr {i64, i64, ptr}, ptr %hdr, i64 0, i32 2
  %da = load ptr, ptr %dp
  %ep = getelementptr ptr, ptr %da, i64 %idx
  %el = load ptr, ptr %ep
  call void @zap_retain(ptr %el)
  ret ptr %el
}

; consuming: append v to list (both owned)
define ptr @zap_list_add(ptr %v, ptr %nv) {
  %hdr = call ptr @zap_list_hdr(ptr %v)
  %lp = getelementptr {i64, i64, ptr}, ptr %hdr, i64 0, i32 0
  %n = load i64, ptr %lp
  %cp = getelementptr {i64, i64, ptr}, ptr %hdr, i64 0, i32 1
  %cap = load i64, ptr %cp
  %full = icmp sge i64 %n, %cap
  br i1 %full, label %grow, label %put
grow:
  %ncap = mul i64 %cap, 2
  %ncap2 = select i1 %full, i64 %ncap, i64 %cap
  %ncap3 = icmp sge i64 %ncap2, 1
  %ncap4 = select i1 %ncap3, i64 %ncap2, i64 4
  %growsz = mul i64 %ncap4, 8
  %newdata = call ptr @malloc(i64 %growsz)
  %dp = getelementptr {i64, i64, ptr}, ptr %hdr, i64 0, i32 2
  %da = load ptr, ptr %dp
  %copysz = mul i64 %n, 8
  call ptr @memcpy(ptr %newdata, ptr %da, i64 %copysz)
  call void @free(ptr %da)
  store ptr %newdata, ptr %dp
  store i64 %ncap4, ptr %cp
  br label %put
put:
  %dp2 = getelementptr {i64, i64, ptr}, ptr %hdr, i64 0, i32 2
  %da2 = load ptr, ptr %dp2
  %ep = getelementptr ptr, ptr %da2, i64 %n
  store ptr %nv, ptr %ep
  %n1 = add i64 %n, 1
  store i64 %n1, ptr %lp
  ret ptr %v
}

; consuming: set element, returns the list
define ptr @zap_list_set(ptr %v, ptr %iv, ptr %nv) {
  %hdr = call ptr @zap_list_hdr(ptr %v)
  %lp = getelementptr {i64, i64, ptr}, ptr %hdr, i64 0, i32 0
  %n = load i64, ptr %lp
  %iap = getelementptr {i64, i64, i64, i64}, ptr %iv, i64 0, i32 2
  %i = load i128, ptr %iap, align 16
  %ii = trunc i128 %i to i64
  %oob = icmp sge i64 %ii, %n
  %neg = icmp slt i64 %ii, 0
  %bad = or i1 %oob, %neg
  br i1 %bad, label %panic, label %ok
panic:
  call void @zap_panic(ptr @.m_oob)
  unreachable
ok:
  %dp = getelementptr {i64, i64, ptr}, ptr %hdr, i64 0, i32 2
  %da = load ptr, ptr %dp
  %ep = getelementptr ptr, ptr %da, i64 %ii
  %old = load ptr, ptr %ep
  call void @zap_release(ptr %old)
  store ptr %nv, ptr %ep
  call void @zap_release(ptr %iv)
  ret ptr %v
}

; ---------- map helpers ----------
; map data: array of 16-byte {ptr key, ptr val}, linear scan on eq

define internal ptr @zap_map_from(i64 %n, ptr %pairs) {
  %cap = icmp sge i64 %n, 1
  %cap2 = select i1 %cap, i64 %n, i64 4
  %sz = mul i64 %cap2, 16
  %data = call ptr @malloc(i64 %sz)
  %copysz = mul i64 %n, 16
  %c1 = icmp sgt i64 %copysz, 0
  br i1 %c1, label %cp, label %nocp
cp:
  call ptr @memcpy(ptr %data, ptr %pairs, i64 %copysz)
  br label %nocp
nocp:
  %hdr = call ptr @malloc(i64 24)
  %hp = getelementptr {i64, i64, ptr}, ptr %hdr, i64 0, i32 0
  store i64 %n, ptr %hp
  %hp2 = getelementptr {i64, i64, ptr}, ptr %hdr, i64 0, i32 1
  store i64 %cap2, ptr %hp2
  %hp3 = getelementptr {i64, i64, ptr}, ptr %hdr, i64 0, i32 2
  store ptr %data, ptr %hp3
  %hpv = ptrtoint ptr %hdr to i64
  %r = call ptr @zap_new(i64 6, i64 %hpv, i64 %n)
  ret ptr %r
}

define ptr @zap_map_len(ptr %v) {
  %hdr = call ptr @zap_map_hdr(ptr %v)
  %lp = getelementptr {i64, i64, ptr}, ptr %hdr, i64 0, i32 0
  %n = load i64, ptr %lp
  %nx = sext i64 %n to i128
  %res = call ptr @zap_store_i128(i128 %nx)
  ret ptr %res
}

define ptr @zap_map_get(ptr %v, ptr %k) {
entry:
  %hdr = call ptr @zap_map_hdr(ptr %v)
  %lp = getelementptr {i64, i64, ptr}, ptr %hdr, i64 0, i32 0
  %n = load i64, ptr %lp
  %dp = getelementptr {i64, i64, ptr}, ptr %hdr, i64 0, i32 2
  %da = load ptr, ptr %dp
  br label %loop
loop:
  %i = phi i64 [ 0, %entry ], [ %inc, %next ]
  br label %check
check:
  %done = icmp sge i64 %i, %n
  br i1 %done, label %miss, label %cmp
cmp:
  %off = mul i64 %i, 16
  %ep = getelementptr i8, ptr %da, i64 %off
  %kp = getelementptr {ptr, ptr}, ptr %ep, i64 0, i32 0
  %kk = load ptr, ptr %kp
  %eq = call i1 @zap_cmp_raw(ptr %kk, ptr %k, i32 0)
  br i1 %eq, label %hit, label %next
hit:
  %vp = getelementptr {ptr, ptr}, ptr %ep, i64 0, i32 1
  %vv = load ptr, ptr %vp
  call void @zap_retain(ptr %vv)
  ret ptr %vv
next:
  %inc = add i64 %i, 1
  br label %loop
miss:
  ret ptr @zap_nothing
}

; consuming: insert or replace; returns the map
define ptr @zap_map_set(ptr %v, ptr %k, ptr %nv) {
entry:
  %hdr = call ptr @zap_map_hdr(ptr %v)
  %lp = getelementptr {i64, i64, ptr}, ptr %hdr, i64 0, i32 0
  %n = load i64, ptr %lp
  %dp = getelementptr {i64, i64, ptr}, ptr %hdr, i64 0, i32 2
  %da = load ptr, ptr %dp
  br label %loop
loop:
  %i = phi i64 [ 0, %entry ], [ %inc, %next ]
  br label %check
check:
  %done = icmp sge i64 %i, %n
  br i1 %done, label %append, label %cmp
cmp:
  %off = mul i64 %i, 16
  %ep = getelementptr i8, ptr %da, i64 %off
  %kp = getelementptr {ptr, ptr}, ptr %ep, i64 0, i32 0
  %kk = load ptr, ptr %kp
  %eq = call i1 @zap_cmp_raw(ptr %kk, ptr %k, i32 0)
  br i1 %eq, label %replace, label %next
replace:
  %vp = getelementptr {ptr, ptr}, ptr %ep, i64 0, i32 1
  %old = load ptr, ptr %vp
  call void @zap_release(ptr %old)
  store ptr %nv, ptr %vp
  call void @zap_release(ptr %k)
  ret ptr %v
next:
  %inc = add i64 %i, 1
  br label %loop
append:
  %cp = getelementptr {i64, i64, ptr}, ptr %hdr, i64 0, i32 1
  %cap = load i64, ptr %cp
  %full = icmp sge i64 %n, %cap
  br i1 %full, label %grow, label %put
grow:
  %ncap = mul i64 %cap, 2
  %ncap2 = icmp sge i64 %ncap, 4
  %ncap3 = select i1 %ncap2, i64 %ncap, i64 4
  %sz = mul i64 %ncap3, 16
  %newdata = call ptr @malloc(i64 %sz)
  %copysz = mul i64 %n, 16
  call ptr @memcpy(ptr %newdata, ptr %da, i64 %copysz)
  call void @free(ptr %da)
  store ptr %newdata, ptr %dp
  store i64 %ncap3, ptr %cp
  br label %put
put:
  %dp2 = getelementptr {i64, i64, ptr}, ptr %hdr, i64 0, i32 2
  %da2 = load ptr, ptr %dp2
  %off2 = mul i64 %n, 16
  %ep2 = getelementptr i8, ptr %da2, i64 %off2
  %kp2 = getelementptr {ptr, ptr}, ptr %ep2, i64 0, i32 0
  store ptr %k, ptr %kp2
  %vp2 = getelementptr {ptr, ptr}, ptr %ep2, i64 0, i32 1
  store ptr %nv, ptr %vp2
  %n1 = add i64 %n, 1
  store i64 %n1, ptr %lp
  ret ptr %v
}

; ---------- string methods (borrowed) ----------

define ptr @zap_str_upper(ptr %v) {
entry:
  %p = call ptr @zap_str_data(ptr %v)
  %n = call i64 @zap_str_len(ptr %v)
  %buf = call ptr @malloc(i64 %n)
  br label %loop
loop:
  %i = phi i64 [ 0, %entry ], [ %inc, %next ]
  br label %check
check:
  %done = icmp sge i64 %i, %n
  br i1 %done, label %fin, label %body
body:
  %cp = getelementptr i8, ptr %p, i64 %i
  %c = load i8, ptr %cp
  %lowa = icmp uge i8 %c, 97
  %lowz = icmp ule i8 %c, 122
  %islow = and i1 %lowa, %lowz
  %up = sub i8 %c, 32
  %c2 = select i1 %islow, i8 %up, i8 %c
  %bp = getelementptr i8, ptr %buf, i64 %i
  store i8 %c2, ptr %bp
  br label %next
next:
  %inc = add i64 %i, 1
  br label %loop
fin:
  %res = call ptr @zap_new_str(ptr %buf, i64 %n)
  ret ptr %res
}

define ptr @zap_str_lower(ptr %v) {
entry:
  %p = call ptr @zap_str_data(ptr %v)
  %n = call i64 @zap_str_len(ptr %v)
  %buf = call ptr @malloc(i64 %n)
  br label %loop
loop:
  %i = phi i64 [ 0, %entry ], [ %inc, %next ]
  br label %check
check:
  %done = icmp sge i64 %i, %n
  br i1 %done, label %fin, label %body
body:
  %cp = getelementptr i8, ptr %p, i64 %i
  %c = load i8, ptr %cp
  %upa = icmp uge i8 %c, 65
  %upz = icmp ule i8 %c, 90
  %isup = and i1 %upa, %upz
  %lo = add i8 %c, 32
  %c2 = select i1 %isup, i8 %lo, i8 %c
  %bp = getelementptr i8, ptr %buf, i64 %i
  store i8 %c2, ptr %bp
  br label %next
next:
  %inc = add i64 %i, 1
  br label %loop
fin:
  %res = call ptr @zap_new_str(ptr %buf, i64 %n)
  ret ptr %res
}

; UTF-8 aware iteration: chars counted by lead bytes (0xC0..0xFF start a
; multi-byte sequence; continuation bytes are 0x80..0xBF)

define internal i64 @zap_str_chars(ptr %v) {
entry:
  %p = call ptr @zap_str_data(ptr %v)
  %n = call i64 @zap_str_len(ptr %v)
  br label %loop
loop:
  %i = phi i64 [ 0, %entry ], [ %ni, %body ]
  %cnt = phi i64 [ 0, %entry ], [ %ncnt, %body ]
  %done = icmp sge i64 %i, %n
  br i1 %done, label %fin, label %body
body:
  %cp = getelementptr i8, ptr %p, i64 %i
  %c = load i8, ptr %cp
  %islead = icmp uge i8 %c, -64
  %one = zext i1 %islead to i64
  %ncnt = add i64 %cnt, 1
  %ni0 = add i64 %i, 1
  %ni = add i64 %ni0, %one
  br label %loop
fin:
  ret i64 %cnt
}

define internal ptr @zap_str_char_at(ptr %v, i64 %want) {
entry:
  %p = call ptr @zap_str_data(ptr %v)
  %n = call i64 @zap_str_len(ptr %v)
  br label %loop
loop:
  %i = phi i64 [ 0, %entry ], [ %ni, %next ]
  %cnt = phi i64 [ 0, %entry ], [ %ncnt, %next ]
  %done = icmp sge i64 %i, %n
  br i1 %done, label %miss, label %body
body:
  %cp = getelementptr i8, ptr %p, i64 %i
  %c = load i8, ptr %cp
  %islead = icmp uge i8 %c, -64
  %one = zext i1 %islead to i64
  %hit = icmp eq i64 %cnt, %want
  %ncnt = add i64 %cnt, 1
  %ni0 = add i64 %i, 1
  %ni = add i64 %ni0, %one
  br i1 %hit, label %take, label %next
take:
  %len = sub i64 %ni, %i
  %res = call ptr @zap_new_str(ptr %cp, i64 %len)
  ret ptr %res
next:
  br label %loop
miss:
  call void @zap_panic(ptr @.m_oob)
  unreachable
}

; uniform for..in iteration over str / list / tuple

define internal i64 @zap_iter_len(ptr %v) {
entry:
  %t = call i64 @zap_tag(ptr %v)
  switch i64 %t, label %bad [
    i64 5, label %lst
    i64 6, label %lst
    i64 7, label %lst
  ]
lst:
  %hdr = call ptr @zap_list_hdr(ptr %v)
  %lp = getelementptr {i64, i64, ptr}, ptr %hdr, i64 0, i32 0
  %n2 = load i64, ptr %lp
  ret i64 %n2
bad:
  call void @zap_panic(ptr @.m_iter)
  unreachable
}

define internal ptr @zap_iter_get(ptr %v, i64 %i) {
entry:
  %t = call i64 @zap_tag(ptr %v)
  %is6 = icmp eq i64 %t, 6
  br i1 %is6, label %map, label %lst
lst:
  %iw = sext i64 %i to i128
  %ib = call ptr @zap_store_i128(i128 %iw)
  %el = call ptr @zap_list_get(ptr %v, ptr %ib)
  call void @zap_release(ptr %ib)
  ret ptr %el
map:
  ; maps yield (k, v) tuples, in insertion order — interp parity
  %hdr = call ptr @zap_map_hdr(ptr %v)
  %dp = getelementptr {i64, i64, ptr}, ptr %hdr, i64 0, i32 2
  %data = load ptr, ptr %dp
  %pe = getelementptr {ptr, ptr}, ptr %data, i64 %i
  %kp = getelementptr {ptr, ptr}, ptr %pe, i64 0, i32 0
  %vp = getelementptr {ptr, ptr}, ptr %pe, i64 0, i32 1
  %k = load ptr, ptr %kp
  %vv = load ptr, ptr %vp
  call void @zap_retain(ptr %k)
  call void @zap_retain(ptr %vv)
  %sz = mul i64 2, 8
  %data2 = call ptr @malloc(i64 %sz)
  %s0 = getelementptr ptr, ptr %data2, i64 0
  store ptr %k, ptr %s0
  %s1 = getelementptr ptr, ptr %data2, i64 1
  store ptr %vv, ptr %s1
  %hdr2 = call ptr @malloc(i64 24)
  %h0 = getelementptr {i64, i64, ptr}, ptr %hdr2, i64 0, i32 0
  store i64 2, ptr %h0
  %h1 = getelementptr {i64, i64, ptr}, ptr %hdr2, i64 0, i32 1
  store i64 2, ptr %h1
  %h2 = getelementptr {i64, i64, ptr}, ptr %hdr2, i64 0, i32 2
  store ptr %data2, ptr %h2
  %hv = ptrtoint ptr %hdr2 to i64
  %tb = call ptr @zap_new(i64 7, i64 %hv, i64 2)
  ret ptr %tb
}

; count-loop bound: int or float, negative clamps to 0

define internal i64 @zap_count(ptr %v) {
entry:
  %t = call i64 @zap_tag(ptr %v)
  switch i64 %t, label %bad [
    i64 1, label %int
    i64 2, label %flt
  ]
int:
  %ip = getelementptr {i64, i64, i64, i64}, ptr %v, i64 0, i32 2
  %x = load i128, ptr %ip, align 16
  %xi = trunc i128 %x to i64
  br label %fin
flt:
  %fp = getelementptr {i64, i64, i64, i64}, ptr %v, i64 0, i32 2
  %fi = load i64, ptr %fp
  %d = bitcast i64 %fi to double
  %di = fptosi double %d to i64
  br label %fin
fin:
  %n = phi i64 [ %xi, %int ], [ %di, %flt ]
  %neg = icmp slt i64 %n, 0
  %nz = sub i64 0, %n
  %r = select i1 %neg, i64 %nz, i64 %n
  ret i64 %r
bad:
  call void @zap_panic(ptr @.m_count)
  unreachable
}

; ---------- builtin conversions ----------

define ptr @zap_len(ptr %v) {
entry:
  %t = call i64 @zap_tag(ptr %v)
  switch i64 %t, label %bad [
    i64 4, label %str
    i64 5, label %list
    i64 6, label %map
    i64 7, label %list
  ]
str:
  %n = call i64 @zap_str_len(ptr %v)
  br label %box
list:
  %hdr = call ptr @zap_list_hdr(ptr %v)
  %lp = getelementptr {i64, i64, ptr}, ptr %hdr, i64 0, i32 0
  %n2 = load i64, ptr %lp
  br label %box
map:
  %hdr2 = call ptr @zap_map_hdr(ptr %v)
  %mp = getelementptr {i64, i64, ptr}, ptr %hdr2, i64 0, i32 0
  %n3 = load i64, ptr %mp
  br label %box
box:
  %nv = phi i64 [ %n, %str ], [ %n2, %list ], [ %n3, %map ]
  %nvx = sext i64 %nv to i128
  %res = call ptr @zap_store_i128(i128 %nvx)
  ret ptr %res
bad:
  call void @zap_type_panic(ptr @.m_len, ptr %v, ptr %v)
  unreachable
}

define ptr @zap_typeof(ptr %v) {
entry:
  %t = call i64 @zap_tag(ptr %v)
  switch i64 %t, label %other [
    i64 0, label %r0
    i64 1, label %r1
    i64 2, label %r2
    i64 3, label %r3
    i64 4, label %r4
    i64 5, label %r5
    i64 6, label %r6
    i64 7, label %r7
    i64 8, label %r8
    i64 9, label %r9
  ]
r0:
  br label %mk
r1:
  br label %mk
r2:
  br label %mk
r3:
  br label %mk
r4:
  br label %mk
r5:
  br label %mk
r6:
  br label %mk
r7:
  br label %mk
r8:
  br label %mk
r9:
  br label %mk
other:
  br label %mk
mk:
  %nm = phi ptr [ @.tn_nothing, %r0 ],
             [ @.tn_int, %r1 ],
             [ @.tn_float, %r2 ],
             [ @.tn_bool, %r3 ],
             [ @.tn_str, %r4 ],
             [ @.tn_list, %r5 ],
             [ @.tn_map, %r6 ],
             [ @.tn_tuple, %r7 ],
             [ @.tn_func, %r8 ],
             [ @.tn_ui, %r9 ],
             [ @.tn_unknown, %other ]
  %ln = phi i64 [ 7, %r0 ], [ 3, %r1 ], [ 5, %r2 ], [ 4, %r3 ], [ 3, %r4 ], [ 4, %r5 ], [ 3, %r6 ], [ 5, %r7 ], [ 4, %r8 ], [ 2, %r9 ], [ 8, %other ]
  %res = call ptr @zap_new_str(ptr %nm, i64 %ln)
  ret ptr %res
}

define ptr @zap_to_int(ptr %v) {
entry:
  %t = call i64 @zap_tag(ptr %v)
  switch i64 %t, label %bad [
    i64 1, label %int
    i64 2, label %flt
    i64 4, label %str
    i64 3, label %bool
  ]
int:
  call void @zap_retain(ptr %v)
  ret ptr %v
flt:
  %d = call double @zap_unbox_f(ptr %v)
  %x = fptosi double %d to i128
  br label %box
str:
  %p = call ptr @zap_str_data(ptr %v)
  %x2 = call i64 @strtoll(ptr %p, ptr null, i32 10)
  %x2w = sext i64 %x2 to i128
  br label %box
bool:
  %bp = getelementptr {i64, i64, i64, i64}, ptr %v, i64 0, i32 2
  %bv = load i64, ptr %bp
  %x3 = sext i64 %bv to i128
  br label %box
box:
  %xx = phi i128 [ %x, %flt ], [ %x2w, %str ], [ %x3, %bool ]
  %res = call ptr @zap_store_i128(i128 %xx)
  call void @zap_release(ptr %v)
  ret ptr %res
bad:
  call void @zap_type_panic(ptr @.m_tint, ptr %v, ptr %v)
  unreachable
}

define ptr @zap_to_float(ptr %v) {
entry:
  %t = call i64 @zap_tag(ptr %v)
  switch i64 %t, label %bad [
    i64 2, label %flt
    i64 1, label %int
    i64 4, label %str
  ]
flt:
  call void @zap_retain(ptr %v)
  ret ptr %v
int:
  %d1 = call double @zap_to_f(ptr %v, i64 1)
  br label %box
str:
  %p = call ptr @zap_str_data(ptr %v)
  %d2 = call double @strtod(ptr %p, ptr null)
  br label %box
box:
  %dd = phi double [ %d1, %int ], [ %d2, %str ]
  %res = call ptr @zap_new_f64(double %dd)
  call void @zap_release(ptr %v)
  ret ptr %res
bad:
  call void @zap_type_panic(ptr @.m_tflt, ptr %v, ptr %v)
  unreachable
}

define ptr @zap_to_str(ptr %v) {
  %res = call ptr @zap_str_of(ptr %v)
  ret ptr %res
}

; ---------- print family (consuming) ----------

define void @zap_print_nl(ptr %v) {
entry:
  %s = call ptr @zap_str_of(ptr %v)
  %p = call ptr @zap_str_data(ptr %s)
  %n = call i64 @zap_str_len(ptr %s)
  call void @zaprt_write(ptr %p, i64 %n, i64 0)
  call void @zaprt_write(ptr @.m_nl, i64 1, i64 0)
  call void @zap_release(ptr %s)
  ret void
}

define void @zap_print_raw(ptr %v) {
entry:
  %s = call ptr @zap_str_of(ptr %v)
  %p = call ptr @zap_str_data(ptr %s)
  %n = call i64 @zap_str_len(ptr %s)
  call void @zaprt_write(ptr %p, i64 %n, i64 0)
  call void @zap_release(ptr %s)
  ret void
}

define void @zap_print_err(ptr %v) {
entry:
  %s = call ptr @zap_str_of(ptr %v)
  %p = call ptr @zap_str_data(ptr %s)
  %n = call i64 @zap_str_len(ptr %s)
  call void @zaprt_write(ptr %p, i64 %n, i64 1)
  call void @zap_release(ptr %s)
  ret void
}

define void @zap_print_err_nl(ptr %v) {
entry:
  %s = call ptr @zap_str_of(ptr %v)
  %p = call ptr @zap_str_data(ptr %s)
  %n = call i64 @zap_str_len(ptr %s)
  call void @zaprt_write(ptr %p, i64 %n, i64 1)
  call void @zaprt_write(ptr @.m_nl, i64 1, i64 1)
  call void @zap_release(ptr %s)
  ret void
}

define void @zap_exit(ptr %code) {
entry:
  %t = call i64 @zap_tag(ptr %code)
  %i = icmp eq i64 %t, 1
  br i1 %i, label %int, label %bad
int:
  %ap = getelementptr {i64, i64, i64, i64}, ptr %code, i64 0, i32 2
  %x = load i128, ptr %ap, align 16
  %c = trunc i128 %x to i32
  call void @exit(i32 %c)
  unreachable
bad:
  call void @zap_panic(ptr @.m_exit)
  unreachable
}

define i32 @main(i32 %argc, ptr %argv) {
entry:
  call void @zaprt_args_init(i32 %argc, ptr %argv)
  %r = call i64 @zap_main()
  %c = trunc i64 %r to i32
  ret i32 %c
}
"#;

/* ================= codegen: AST to LLVM IR ================= */

use crate::parser::TypeExpr;
use std::collections::HashMap;

struct Gen {
    parts: Vec<String>,               // emitted functions
    consts: Vec<String>,              // module-level string constants
    gdecls: Vec<String>,              // global variable definitions
    ginit: Vec<String>,               // global init lines (emitted at @zap_main start)
    globals: HashMap<String, String>, // qualified name -> global var
    allocas: Vec<String>,             // hoisted to the entry block
    slots: Vec<String>,               // every slot reg, released in the epilogue
    scopes: Vec<HashMap<String, String>>,
    fns: HashMap<String, (String, usize)>,
    loops: Vec<(String, String)>,     // (break label, continue label)
    out: String,
    tmp: u32,
    lbl: u32,
    strc: u32,
    dead: u32,
    module: String,
    _multi: bool,
    term: bool,
    /// §16 renderer settings, baked into zaprt_ui_run calls
    efficient: bool,
    frame_ms: u32,
    /// next callback fn number
    cb_count: u32,
}

impl Gen {
    fn new(fns: HashMap<String, (String, usize)>, multi: bool) -> Self {
        Gen {
            parts: vec![], consts: vec![], gdecls: vec![], ginit: vec![],
            globals: HashMap::new(), allocas: vec![], slots: vec![], scopes: vec![],
            fns, loops: vec![], out: String::new(),
            tmp: 0, lbl: 0, strc: 0, dead: 0,
            module: String::new(), _multi: multi, term: false,
            efficient: true, frame_ms: 0, cb_count: 0,
        }
    }

    fn tmp(&mut self) -> String { self.tmp += 1; format!("%t{}", self.tmp) }
    fn lbl(&mut self, stem: &str) -> String { self.lbl += 1; format!("{stem}{}", self.lbl) }

    fn line(&mut self, s: &str) {
        if self.term {
            // statements after a terminator (e.g. after `break`) land in a
            // fresh dead block so the IR stays valid
            self.out.push_str(&format!("  dead{}:\n", self.dead));
            self.dead += 1;
            self.term = false;
        }
        self.out.push_str("  ");
        self.out.push_str(s);
        self.out.push('\n');
    }

    fn term_line(&mut self, s: &str) {
        self.line(s);
        self.term = true;
    }

    fn label(&mut self, l: &str) {
        self.out.push_str(l);
        self.out.push_str(":\n");
        self.term = false;
    }

    fn alloca(&mut self, ty: &str) -> String {
        let r = self.tmp();
        self.allocas.push(format!("  {r} = alloca {ty}, align 8\n"));
        r
    }

    fn push_scope(&mut self) { self.scopes.push(HashMap::new()); }
    fn pop_scope(&mut self) { self.scopes.pop(); }

    fn slot(&self, name: &str) -> Option<String> {
        for sc in self.scopes.iter().rev() {
            if let Some(r) = sc.get(name) { return Some(r.clone()); }
        }
        None
    }

    fn declare(&mut self, name: &str, valreg: &str) {
        let r = self.alloca("ptr");
        // decl sites can be unreachable (inside a skipped loop/if body) while
        // the epilogue still releases every slot — pre-fill with immortal
        // nothing so an unexecuted decl releases a valid box
        self.allocas
            .push(format!("  store ptr @zap_nothing, ptr {r}\n"));
        self.slots.push(r.clone());
        self.line(&format!("store ptr {valreg}, ptr {r}"));
        self.scopes.last_mut().unwrap().insert(name.to_string(), r);
    }

    fn str_const(&mut self, bytes: &[u8]) -> (String, i64) {
        self.strc += 1;
        let name = format!("@.cs{}", self.strc);
        let mut esc = String::from("c\"");
        for &b in bytes {
            match b {
                b'"' => esc.push_str("\\22"),
                b'\\' => esc.push_str("\\5C"),
                0x20..=0x7E => esc.push(b as char),
                _ => esc.push_str(&format!("\\{:02X}", b)),
            }
        }
        esc.push_str("\\00\"");
        self.consts.push(format!("{name} = private constant [{} x i8] {}", bytes.len() + 1, esc));
        (name, bytes.len() as i64)
    }

    fn str_box(&mut self, bytes: &[u8]) -> String {
        let (g, len) = self.str_const(bytes);
        let r = self.tmp();
        self.line(&format!("{r} = call ptr @zaprt_str_lit(ptr {g}, i64 {len})"));
        r
    }

    /* ---------- expressions: every result is an OWNED box ---------- */

    fn expr(&mut self, e: &Expr) -> Result<String, String> {
        match e {
            Expr::Int(i) => {
                let lo = (*i as u64) as i64;
                let hi = ((*i as u128) >> 64) as u64 as i64;
                let r = self.tmp();
                self.line(&format!("{r} = call ptr @zap_new(i64 1, i64 {lo}, i64 {hi})"));
                Ok(r)
            }
            Expr::Float(f) => {
                let r = self.tmp();
                self.line(&format!("{r} = call ptr @zap_new_f64(double 0x{:016X})", f.to_bits()));
                Ok(r)
            }
            Expr::Bool(b) => Ok(if *b { "@zap_true" } else { "@zap_false" }.to_string()),
            Expr::Null => Ok("@zap_nothing".to_string()),
            Expr::Str(parts) => {
                let mut cur: Option<String> = None;
                for p in parts {
                    match p {
                        StrPart::Lit(s) => {
                            let nb = self.str_box(s.as_bytes());
                            cur = Some(match cur {
                                None => nb,
                                Some(c) => {
                                    let r = self.tmp();
                                    self.line(&format!("{r} = call ptr @zaprt_str_cat(ptr {c}, ptr {nb})"));
                                    r
                                }
                            });
                        }
                        StrPart::Interp(x) => {
                            let v = self.expr(x)?;
                            let sb = self.tmp();
                            self.line(&format!("{sb} = call ptr @zaprt_str_of(ptr {v})"));
                            cur = Some(match cur {
                                None => sb,
                                Some(c) => {
                                    let r = self.tmp();
                                    self.line(&format!("{r} = call ptr @zaprt_str_cat(ptr {c}, ptr {sb})"));
                                    r
                                }
                            });
                        }
                    }
                }
                Ok(match cur { Some(c) => c, None => self.str_box(b"") })
            }
            Expr::Ident(name) => {
                if let Some(r) = self.slot(name) {
                    let v = self.tmp();
                    self.line(&format!("{v} = load ptr, ptr {r}"));
                    self.line(&format!("call void @zap_retain(ptr {v})"));
                    return Ok(v);
                }
                let q = format!("{}.{}", self.module, name);
                if let Some(g) = self.globals.get(&q).cloned() {
                    let v = self.tmp();
                    self.line(&format!("{v} = load ptr, ptr {g}"));
                    self.line(&format!("call void @zap_retain(ptr {v})"));
                    return Ok(v);
                }
                if let Some((sym, _)) = self.fns.get(&q).cloned() {
                    let v = self.tmp();
                    self.line(&format!("{v} = call ptr @zap_new_func(ptr @{sym})"));
                    return Ok(v);
                }
                if self.module != "main" {
                    if let Some((sym, _)) = self.fns.get(&format!("main.{name}")).cloned() {
                        let v = self.tmp();
                        self.line(&format!("{v} = call ptr @zap_new_func(ptr @{sym})"));
                        return Ok(v);
                    }
                }
                Err(format!("LLVM backend: undefined variable '{name}'"))
            }
            Expr::List(items) => {
                let mut acc = self.tmp();
                self.line(&format!("{acc} = call ptr @zap_list_from(i64 0, ptr @zap_nothing)"));
                for it in items {
                    let v = self.expr(it)?;
                    let n = self.tmp();
                    self.line(&format!("{n} = call ptr @zap_list_add(ptr {acc}, ptr {v})"));
                    acc = n;
                }
                Ok(acc)
            }
            Expr::Tuple(items) => {
                let mut acc = self.tmp();
                self.line(&format!("{acc} = call ptr @zap_list_from(i64 0, ptr @zap_nothing)"));
                for it in items {
                    let v = self.expr(it)?;
                    let n = self.tmp();
                    self.line(&format!("{n} = call ptr @zap_list_add(ptr {acc}, ptr {v})"));
                    acc = n;
                }
                let tp = self.tmp();
                self.line(&format!("{tp} = getelementptr {{i64, i64, i64, i64}}, ptr {acc}, i64 0, i32 1"));
                self.line(&format!("store i64 7, ptr {tp}"));
                Ok(acc)
            }
            Expr::Map(entries) => {
                let mut acc = self.tmp();
                self.line(&format!("{acc} = call ptr @zap_map_from(i64 0, ptr @zap_nothing)"));
                for (k, v) in entries {
                    // a bare-identifier key is a literal key, not a lookup —
                    // `{name: "world"}` must not require a binding `name`
                    let kb = match k {
                        Expr::Ident(n) => self.str_box(n.as_bytes()),
                        _ => self.expr(k)?,
                    };
                    let vb = self.expr(v)?;
                    let n = self.tmp();
                    self.line(&format!("{n} = call ptr @zap_map_set(ptr {acc}, ptr {kb}, ptr {vb})"));
                    acc = n;
                }
                Ok(acc)
            }
            Expr::Call { callee, args } => self.call(callee, args),
            Expr::Field { obj, name } => self.field_expr(obj, name),
            Expr::Unary { op, expr } => {
                let v = self.expr(expr)?;
                let f = match op { UnOp::Neg => "zaprt_neg", UnOp::Not => "zaprt_not" };
                let r = self.tmp();
                self.line(&format!("{r} = call ptr @{f}(ptr {v})"));
                self.line(&format!("call void @zap_release(ptr {v})"));
                Ok(r)
            }
            Expr::Binary { op, l, r } => self.binary(*op, l, r),
            Expr::Cast { expr, ty } => {
                let v = self.expr(expr)?;
                let d = self.str_box(type_desc(ty).as_bytes());
                let r = self.tmp();
                self.line(&format!("{r} = call ptr @zaprt_cast(ptr {v}, ptr {d})"));
                self.line(&format!("call void @zap_release(ptr {v})"));
                self.line(&format!("call void @zap_release(ptr {d})"));
                Ok(r)
            }
            Expr::CountOf(inner) => self.expr(inner),
            Expr::BigLit(_) => Err("LLVM backend: bigints are not supported yet in native builds".into()),
            Expr::DeclArg { .. } => Err("LLVM backend: read(...) arguments are not supported yet in native builds".into()),
            Expr::NamedArg { .. } => Err("LLVM backend: named construction arguments are not supported yet in native builds".into()),
            Expr::RecordType { .. } => Err("LLVM backend: record types are not supported yet in native builds".into()),
            Expr::Callback { call, body } => self.compile_callback(call, body),
        }
    }

    fn binary(&mut self, op: BinOp, l: &Expr, r: &Expr) -> Result<String, String> {
        if matches!(op, BinOp::And | BinOp::Or) {
            let is_and = op == BinOp::And;
            let lv = self.expr(l)?;
            let lt = self.tmp();
            self.line(&format!("{lt} = call i1 @zap_truthy(ptr {lv})"));
            self.line(&format!("call void @zap_release(ptr {lv})"));
            let lr = self.lbl(if is_and { "and.rhs" } else { "or.rhs" });
            let ls = self.lbl(if is_and { "and.short" } else { "or.short" });
            let lm = self.lbl("bool.merge");
            // result goes through a slot, not a phi: the rhs may itself
            // contain control flow (nested &&/||), so the merge's real
            // predecessor is not statically known
            let rs = self.alloca("ptr");
            self.allocas
                .push(format!("  store ptr @zap_nothing, ptr {rs}\n"));
            self.slots.push(rs.clone());
            // and: lhs true → evaluate rhs, false → short false
            // or:  lhs true → short true,  false → evaluate rhs
            if is_and {
                self.term_line(&format!("br i1 {lt}, label %{lr}, label %{ls}"));
            } else {
                self.term_line(&format!("br i1 {lt}, label %{ls}, label %{lr}"));
            }
            self.label(&ls);
            let shortv = if is_and { "@zap_false" } else { "@zap_true" };
            self.line(&format!("store ptr {shortv}, ptr {rs}"));
            self.term_line(&format!("br label %{lm}"));
            self.label(&lr);
            let rv = self.expr(r)?;
            let rt = self.tmp();
            self.line(&format!("{rt} = call i1 @zap_truthy(ptr {rv})"));
            self.line(&format!("call void @zap_release(ptr {rv})"));
            let sel = self.tmp();
            self.line(&format!("{sel} = select i1 {rt}, ptr @zap_true, ptr @zap_false"));
            self.line(&format!("store ptr {sel}, ptr {rs}"));
            self.term_line(&format!("br label %{lm}"));
            self.label(&lm);
            let res = self.tmp();
            self.line(&format!("{res} = load ptr, ptr {rs}"));
            self.line(&format!("call void @zap_retain(ptr {res})"));
            return Ok(res);
        }
        let lv = self.expr(l)?;
        let rv = self.expr(r)?;
        let f = match op {
            BinOp::Add => "zaprt_add",
            BinOp::Sub => "zaprt_sub",
            BinOp::Mul => "zaprt_mul",
            BinOp::Div => "zaprt_div",
            BinOp::Mod => "zaprt_mod",
            BinOp::Eq => "zaprt_eq",
            BinOp::Ne => "zaprt_ne",
            BinOp::Lt => "zaprt_lt",
            BinOp::Gt => "zaprt_gt",
            BinOp::Le => "zaprt_le",
            BinOp::Ge => "zaprt_ge",
            BinOp::And | BinOp::Or => unreachable!(),
        };
        let res = self.tmp();
        self.line(&format!("{res} = call ptr @{f}(ptr {lv}, ptr {rv})"));
        self.line(&format!("call void @zap_release(ptr {lv})"));
        self.line(&format!("call void @zap_release(ptr {rv})"));
        Ok(res)
    }

    /// `pair.0` tuple/list index, `items.len` without parens (§14)
    fn field_expr(&mut self, obj: &Expr, name: &str) -> Result<String, String> {
        if name == "len" {
            let ov = self.expr(obj)?;
            let r = self.tmp();
            self.line(&format!("{r} = call ptr @zaprt_len(ptr {ov})"));
            self.line(&format!("call void @zap_release(ptr {ov})"));
            return Ok(r);
        }
        // the parser normalizes `pair.0` to field `__idx_0`
        let idx = name.strip_prefix("__idx_").unwrap_or(name);
        if !idx.is_empty() && idx.chars().all(|c| c.is_ascii_digit()) {
            let ov = self.expr(obj)?;
            let i: u64 = idx.parse().unwrap_or(0);
            let ib = self.tmp();
            self.line(&format!("{ib} = call ptr @zap_new(i64 1, i64 {i}, i64 0)"));
            let r = self.tmp();
            self.line(&format!("{r} = call ptr @zap_list_get(ptr {ov}, ptr {ib})"));
            self.line(&format!("call void @zap_release(ptr {ov})"));
            return Ok(r);
        }
        // map.key / err.msg / ui props — zaprt_field dispatches on tag
        let ov = self.expr(obj)?;
        let nb = self.str_box(name.as_bytes());
        let r = self.tmp();
        self.line(&format!("{r} = call ptr @zaprt_field(ptr {ov}, ptr {nb})"));
        self.line(&format!("call void @zap_release(ptr {ov})"));
        self.line(&format!("call void @zap_release(ptr {nb})"));
        Ok(r)
    }

    fn call(&mut self, callee: &Expr, args: &[Expr]) -> Result<String, String> {
        if let Expr::Field { obj, name } = callee {
            if let Expr::Ident(ns) = &**obj {
                if ns == "print" {
                    return self.print_call(name, args);
                }
                if ns == "ui" {
                    return self.ui_call(name, args);
                }
                // namespaced builtin only for names that exist — `args.at(i)`
                // on a user `args` list is a method call, not a builtin (§9.4)
                if NS_BUILTINS.contains(&ns.as_str())
                    && BUILTIN_FULL.contains(&format!("{ns}.{name}").as_str())
                {
                    let nsb = self.str_box(ns.as_bytes());
                    let nb = self.str_box(name.as_bytes());
                    let mut regs = Vec::new();
                    for a in args { regs.push(self.expr(a)?); }
                    let argv = self.build_argv(&regs);
                    let r = self.tmp();
                    self.line(&format!(
                        "{r} = call ptr @zaprt_call(ptr {nsb}, ptr {nb}, i64 {}, ptr {argv})",
                        regs.len()
                    ));
                    self.line(&format!("call void @zap_release(ptr {nsb})"));
                    self.line(&format!("call void @zap_release(ptr {nb})"));
                    for g in &regs { self.line(&format!("call void @zap_release(ptr {g})")); }
                    return Ok(r);
                }
            }
            return self.method_call(obj, name, args);
        }
        if let Expr::Ident(name) = callee {
            if GCALL_BUILTINS.contains(&name.as_str()) {
                let nb = self.str_box(name.as_bytes());
                let mut regs = Vec::new();
                for a in args { regs.push(self.expr(a)?); }
                let argv = self.build_argv(&regs);
                let r = self.tmp();
                self.line(&format!(
                    "{r} = call ptr @zaprt_gcall(ptr {nb}, i64 {}, ptr {argv})",
                    regs.len()
                ));
                self.line(&format!("call void @zap_release(ptr {nb})"));
                for g in &regs { self.line(&format!("call void @zap_release(ptr {g})")); }
                return Ok(r);
            }
            let mut q = format!("{}.{}", self.module, name);
            if !self.fns.contains_key(&q) && self.module != "main" {
                let q2 = format!("main.{name}");
                if self.fns.contains_key(&q2) { q = q2; }
            }
            if let Some((sym, arity)) = self.fns.get(&q).cloned() {
                if arity != args.len() {
                    return Err(format!(
                        "LLVM backend: {name}() expects {arity} argument(s), got {}",
                        args.len()
                    ));
                }
                let mut regs = Vec::new();
                for a in args { regs.push(self.expr(a)?); }
                let sig: Vec<String> = regs.iter().map(|r| format!("ptr {r}")).collect();
                let r = self.tmp();
                self.line(&format!("{r} = call ptr @{sym}({})", sig.join(", ")));
                return Ok(r);
            }
            return Err(format!("LLVM backend: unknown function '{name}'"));
        }
        Err("LLVM backend: only plain function and method calls are supported yet in native builds".into())
    }

    /// `ui.window(...)` / `ui.run(...)` — the native GUI builtins (§16).
    /// Lower to zaprt_* calls; the runtime archive carries the renderer.
    fn ui_call(&mut self, name: &str, args: &[Expr]) -> Result<String, String> {
        match name {
            "window" => {
                if args.is_empty() || args.len() > 3 {
                    return Err("LLVM backend: ui.window takes (title, width?, height?)".into());
                }
                let title = self.expr(&args[0])?;
                let w = match args.get(1) {
                    Some(e) => self.expr(e)?,
                    None => self.int_box(800),
                };
                let h = match args.get(2) {
                    Some(e) => self.expr(e)?,
                    None => self.int_box(600),
                };
                let r = self.tmp();
                self.line(&format!(
                    "{r} = call ptr @zaprt_ui_window(ptr {title}, ptr {w}, ptr {h})"
                ));
                // args are borrowed by the runtime; codegen owns them
                self.line(&format!("call void @zap_release(ptr {title})"));
                self.line(&format!("call void @zap_release(ptr {w})"));
                self.line(&format!("call void @zap_release(ptr {h})"));
                Ok(r)
            }
            "run" => {
                let el = match args.first() {
                    Some(e) => self.expr(e)?,
                    None => "@zap_nothing".to_string(),
                };
                let r = self.tmp();
                let eff = if self.efficient { 1 } else { 0 };
                self.line(&format!(
                    "{r} = call ptr @zaprt_ui_run(ptr {el}, i64 {eff}, i64 {})",
                    self.frame_ms
                ));
                if !args.is_empty() {
                    self.line(&format!("call void @zap_release(ptr {el})"));
                }
                Ok(r)
            }
            _ => Err(format!("LLVM backend: ui.{name} is not supported yet in native builds")),
        }
    }

    fn int_box(&mut self, v: i64) -> String {
        let r = self.tmp();
        self.line(&format!("{r} = call ptr @zap_new(i64 1, i64 {v}, i64 0)"));
        r
    }

    /* ---------- callbacks (§16.1): f(el) { ... } ---------- */

    /// Lower a trailing callback block. The body compiles to a C-ABI
    /// function `zapcb_N(env, event)` the runtime invokes from the event
    /// loop; captured locals share the parent's storage through a pointer
    /// table, so mutations are visible in both directions.
    fn compile_callback(&mut self, call: &Expr, body: &[Stmt]) -> Result<String, String> {
        let Expr::Call { callee, args } = call else {
            return Err("LLVM backend: callback on non-call".into());
        };
        let (event, _el_arg) = match callee.as_ref() {
            Expr::Ident(n) => (
                match n.as_str() {
                    "onClick" => "click",
                    "onInput" => "input",
                    other => {
                        return Err(format!(
                            "LLVM backend: callback builtin '{other}' is not supported yet in native builds"
                        ))
                    }
                },
                0,
            ),
            _ => {
                return Err(
                    "LLVM backend: callbacks on method calls are not supported yet in native builds"
                        .into(),
                )
            }
        };
        // free identifiers: names the body reads or writes that it does
        // not bind itself — resolved against the parent's cells
        let mut bound = vec!["event".to_string()];
        let mut free: Vec<String> = Vec::new();
        collect_free(body, &mut bound, &mut free);
        let mut caps: Vec<(String, String)> = Vec::new();
        for n in &free {
            let cell = self
                .slot(n)
                .ok_or_else(|| format!("LLVM backend: callback captures undefined variable '{n}'"))?;
            caps.push((n.clone(), cell));
        }
        self.cb_count += 1;
        let cb = format!("zapcb_{}", self.cb_count);
        self.emit_callback(&cb, body, &caps)?;
        let mut regs = Vec::new();
        for a in args {
            regs.push(self.expr(a)?);
        }
        let Some(el) = regs.first().cloned() else {
            return Err("LLVM backend: callback needs an element argument".into());
        };
        for extra in regs.iter().skip(1) {
            self.line(&format!("call void @zap_release(ptr {extra})"));
        }
        // env table: one pointer per capture — the parent's cell addresses
        let env = if caps.is_empty() {
            "null".to_string()
        } else {
            let sz = self.tmp();
            self.line(&format!("{sz} = call ptr @malloc(i64 {})", caps.len() * 8));
            for (i, (_, cell)) in caps.iter().enumerate() {
                let gp = self.tmp();
                self.line(&format!("{gp} = getelementptr ptr, ptr {sz}, i64 {i}"));
                self.line(&format!("store ptr {cell}, ptr {gp}"));
            }
            sz
        };
        let ev = self.str_box(event.as_bytes());
        let r = self.tmp();
        self.line(&format!(
            "{r} = call ptr @zaprt_ui_on(ptr {el}, ptr {ev}, ptr @{cb}, ptr {env})"
        ));
        self.line(&format!("call void @zap_release(ptr {el})"));
        self.line(&format!("call void @zap_release(ptr {ev})"));
        Ok(r)
    }

    /// Emit one callback function body into its own part, with the
    /// parent's emission state saved around it.
    fn emit_callback(&mut self, cb: &str, body: &[Stmt], caps: &[(String, String)]) -> Result<(), String> {
        let saved_out = std::mem::take(&mut self.out);
        let saved_scopes = std::mem::take(&mut self.scopes);
        let saved_allocas = std::mem::take(&mut self.allocas);
        let saved_slots = std::mem::take(&mut self.slots);
        let saved_loops = std::mem::take(&mut self.loops);
        let saved_term = self.term;
        self.term = false;
        self.out
            .push_str(&format!("define internal void @{cb}(ptr %env, ptr %event) {{\nentry:\n"));
        self.push_scope();
        // captured cells: env[i] holds the address of the parent's cell
        for (i, (name, _)) in caps.iter().enumerate() {
            let ea = self.tmp();
            self.out.push_str(&format!("  {ea} = getelementptr ptr, ptr %env, i64 {i}\n"));
            let cell = self.tmp();
            self.out.push_str(&format!("  {cell} = load ptr, ptr {ea}\n"));
            self.scopes.last_mut().unwrap().insert(name.clone(), cell);
        }
        let evslot = self.alloca("ptr");
        self.slots.push(evslot.clone());
        self.line(&format!("store ptr %event, ptr {evslot}"));
        self.scopes.last_mut().unwrap().insert("event".to_string(), evslot);
        self.stmts(body)?;
        if !self.term {
            self.term_line("br label %zap.exit");
        }
        self.label("zap.exit");
        let slots = self.slots.clone();
        for s in &slots {
            let lv = self.tmp();
            self.line(&format!("{lv} = load ptr, ptr {s}"));
            self.line(&format!("call void @zap_release(ptr {lv})"));
        }
        self.line("ret void");
        self.out.push_str("}\n");
        self.pop_scope();
        let chunk = std::mem::take(&mut self.out);
        let allocas = std::mem::take(&mut self.allocas);
        let mut full = String::new();
        if let Some(pos) = chunk.find("entry:\n") {
            let ins = pos + "entry:\n".len();
            full.push_str(&chunk[..ins]);
            for a in &allocas {
                full.push_str(a);
            }
            full.push_str(&chunk[ins..]);
        } else {
            full = chunk;
        }
        self.parts.push(full);
        self.out = saved_out;
        self.scopes = saved_scopes;
        self.allocas = saved_allocas;
        self.slots = saved_slots;
        self.loops = saved_loops;
        self.term = saved_term;
        Ok(())
    }

    fn print_call(&mut self, name: &str, args: &[Expr]) -> Result<String, String> {
        let sep = matches!(name, "nl" | "errNl" | "fmt");
        let joined = self.join_args(args, sep)?;
        match name {
            "nl" | "fmt" => self.line(&format!("call void @zap_print_nl(ptr {joined})")),
            "raw" => self.line(&format!("call void @zap_print_raw(ptr {joined})")),
            "err" => self.line(&format!("call void @zap_print_err(ptr {joined})")),
            "errNl" => self.line(&format!("call void @zap_print_err_nl(ptr {joined})")),
            _ => return Err(format!("LLVM backend: print.{name} is not supported yet in native builds")),
        }
        Ok("@zap_nothing".to_string())
    }

    fn join_args(&mut self, args: &[Expr], sep: bool) -> Result<String, String> {
        if args.is_empty() {
            return Ok(self.str_box(b""));
        }
        let mut acc: Option<String> = None;
        for a in args {
            let v = self.expr(a)?;
            let s = self.tmp();
            self.line(&format!("{s} = call ptr @zaprt_str_of(ptr {v})"));
            match &acc {
                Some(c) => {
                    let c2 = c.clone();
                    if sep {
                        let sp = self.str_box(b" ");
                        let m = self.tmp();
                        self.line(&format!("{m} = call ptr @zap_str_cat(ptr {c2}, ptr {sp})"));
                        let m2 = self.tmp();
                        self.line(&format!("{m2} = call ptr @zap_str_cat(ptr {m}, ptr {s})"));
                        acc = Some(m2);
                    } else {
                        let m = self.tmp();
                        self.line(&format!("{m} = call ptr @zap_str_cat(ptr {c2}, ptr {s})"));
                        acc = Some(m);
                    }
                }
                None => acc = Some(s),
            }
        }
        Ok(acc.unwrap())
    }

    fn method_call(&mut self, obj: &Expr, name: &str, args: &[Expr]) -> Result<String, String> {
        // win.add.text("...") / win.add.button("...") — the GUI adder (§16):
        // a nested field with the literal `add` means the middle segment is
        // the parent element and the final name is the child kind
        if let Expr::Field { obj: parent, name: mid } = obj {
            if mid == "add" {
                if args.len() > 1 {
                    return Err("LLVM backend: add.<kind>() takes at most 1 argument".into());
                }
                let pv = self.expr(parent)?;
                let arg = match args.first() {
                    Some(e) => self.expr(e)?,
                    None => "@zap_nothing".to_string(),
                };
                let kind = self.str_box(name.as_bytes());
                let r = self.tmp();
                self.line(&format!(
                    "{r} = call ptr @zaprt_ui_add(ptr {pv}, ptr {kind}, ptr {arg})"
                ));
                self.line(&format!("call void @zap_release(ptr {pv})"));
                self.line(&format!("call void @zap_release(ptr {kind})"));
                if !args.is_empty() {
                    self.line(&format!("call void @zap_release(ptr {arg})"));
                }
                return Ok(r);
            }
        }
        // `.fnType(T)` — the type argument is syntax, not a value: lower
        // it to a descriptor string without evaluating it as an expr
        if name == "fnType" {
            if args.len() != 1 {
                return Err("LLVM backend: fnType() takes exactly 1 argument".into());
            }
            let d = match expr_type_desc(&args[0]) {
                Some(d) => d,
                None => return Err("LLVM backend: fnType argument must be a type".into()),
            };
            let ov = self.expr(obj)?;
            let db = self.str_box(d.as_bytes());
            let r = self.tmp();
            self.line(&format!("{r} = call ptr @zaprt_fntype(ptr {ov}, ptr {db})"));
            self.line(&format!("call void @zap_release(ptr {ov})"));
            self.line(&format!("call void @zap_release(ptr {db})"));
            return Ok(r);
        }
        let ov = self.expr(obj)?;
        let mut regs = Vec::new();
        for a in args { regs.push(self.expr(a)?); }
        let nb = self.str_box(name.as_bytes());
        let argv = self.build_argv(&regs);
        let r = self.tmp();
        self.line(&format!(
            "{r} = call ptr @zaprt_mcall(ptr {ov}, ptr {nb}, i64 {}, ptr {argv})",
            regs.len()
        ));
        self.line(&format!("call void @zap_release(ptr {ov})"));
        self.line(&format!("call void @zap_release(ptr {nb})"));
        for g in &regs { self.line(&format!("call void @zap_release(ptr {g})")); }
        Ok(r)
    }

    fn coll_dispatch(&mut self, obj: &str, arg: &str, listf: &str, mapf: &str) -> String {
        let t = self.tmp();
        self.line(&format!("{t} = call i64 @zap_tag(ptr {obj})"));
        let c = self.tmp();
        self.line(&format!("{c} = icmp eq i64 {t}, 6"));
        let lm = self.lbl("is.map");
        let ll = self.lbl("is.list");
        let lf = self.lbl("coll.fin");
        self.term_line(&format!("br i1 {c}, label %{lm}, label %{ll}"));
        self.label(&lm);
        let rm = self.tmp();
        self.line(&format!("{rm} = call ptr @{mapf}(ptr {obj}, ptr {arg})"));
        self.term_line(&format!("br label %{lf}"));
        self.label(&ll);
        let rl = self.tmp();
        self.line(&format!("{rl} = call ptr @{listf}(ptr {obj}, ptr {arg})"));
        self.term_line(&format!("br label %{lf}"));
        self.label(&lf);
        let res = self.tmp();
        self.out.push_str(&format!("  {res} = phi ptr [ {rm}, %{lm} ], [ {rl}, %{ll} ]\n"));
        res
    }

    /// Pack evaluated arg regs into a malloc'd ptr array for zaprt_* calls.
    fn build_argv(&mut self, regs: &[String]) -> String {
        if regs.is_empty() {
            return "null".to_string();
        }
        let sz = self.tmp();
        self.line(&format!("{sz} = call ptr @malloc(i64 {})", regs.len() * 8));
        for (i, r) in regs.iter().enumerate() {
            let gp = self.tmp();
            self.line(&format!("{gp} = getelementptr ptr, ptr {sz}, i64 {i}"));
            self.line(&format!("store ptr {r}, ptr {gp}"));
        }
        sz
    }

    /* ---------- statements ---------- */

    fn stmts(&mut self, body: &[Stmt]) -> Result<(), String> {
        for s in body { self.stmt(s)?; }
        Ok(())
    }

    fn stmt(&mut self, s: &Stmt) -> Result<(), String> {
        match s {
            Stmt::Decl { name, init, .. } => {
                let v = self.expr(init)?;
                self.declare(name, &v);
                Ok(())
            }
            Stmt::DeclTuple { names, init, .. } => {
                let v = self.expr(init)?;
                for (i, n) in names.iter().enumerate() {
                    let ix = self.tmp();
                    self.line(&format!("{ix} = call ptr @zap_store_i128(i128 {i})"));
                    let el = self.tmp();
                    self.line(&format!("{el} = call ptr @zap_list_get(ptr {v}, ptr {ix})"));
                    self.line(&format!("call void @zap_release(ptr {ix})"));
                    self.declare(n, &el);
                }
                self.line(&format!("call void @zap_release(ptr {v})"));
                Ok(())
            }
            Stmt::Reassign { target, op, value, .. } => {
                // locals first, then module-level `!name` globals
                let gq = format!("{}.{}", self.module, target);
                let r = match self.slot(target) {
                    Some(sl) => sl,
                    None => self
                        .globals
                        .get(&gq)
                        .cloned()
                        .ok_or_else(|| format!("LLVM backend: undefined variable '{target}'"))?,
                };
                match op {
                    ReassignOp::Set => {
                        let v = value.as_ref()
                            .ok_or_else(|| "LLVM backend: reassignment needs a value".to_string())?;
                        // eval RHS first: it may mutate this same slot (e.g. a call
                        // that assigns the global), so `old` must be loaded after.
                        let nv = self.expr(v)?;
                        let old = self.tmp();
                        self.line(&format!("{old} = load ptr, ptr {r}"));
                        self.line(&format!("call void @zap_release(ptr {old})"));
                        self.line(&format!("store ptr {nv}, ptr {r}"));
                    }
                    ReassignOp::Inc | ReassignOp::Dec => {
                        let unit: Expr = match value { Some(x) => x.clone(), None => Expr::Int(1) };
                        let u = self.expr(&unit)?;
                        let old = self.tmp();
                        self.line(&format!("{old} = load ptr, ptr {r}"));
                        let f = if *op == ReassignOp::Inc { "zap_add" } else { "zap_sub" };
                        let nv = self.tmp();
                        self.line(&format!("{nv} = call ptr @{f}(ptr {old}, ptr {u})"));
                        self.line(&format!("store ptr {nv}, ptr {r}"));
                    }
                }
                Ok(())
            }
            Stmt::ReassignField { obj, field, value, .. } => {
                // `/label.text = ...` — element property write (§16.1)
                let slot = self.slot(obj)
                    .ok_or_else(|| format!("LLVM backend: undefined variable '{obj}'"))?;
                let el = self.tmp();
                self.line(&format!("{el} = load ptr, ptr {slot}"));
                let nb = self.str_box(field.as_bytes());
                let v = self.expr(value)?;
                self.line(&format!("call ptr @zaprt_ui_set(ptr {el}, ptr {nb}, ptr {v})"));
                self.line(&format!("call void @zap_release(ptr {el})"));
                self.line(&format!("call void @zap_release(ptr {nb})"));
                Ok(())
            }
            Stmt::Expr(e) => {
                // `readInto(x)` writes the parsed stdin token into x's slot
                if let Expr::Call { callee, args } = e {
                    if let Expr::Ident(n) = callee.as_ref() {
                        if n == "readInto" && args.len() == 1 {
                            if let Expr::Ident(vn) = &args[0] {
                                let slot = self.slot(vn)
                                    .ok_or_else(|| format!("LLVM backend: readInto({vn}) needs a declared variable"))?;
                                self.line(&format!("call void @zaprt_read_into(ptr {slot})"));
                                return Ok(());
                            }
                        }
                    }
                }
                let v = self.expr(e)?;
                self.line(&format!("call void @zap_release(ptr {v})"));
                Ok(())
            }
            Stmt::If { cond, bind, then_body, else_body, else_bind, line } => {
                let c = self.expr(cond)?;
                let tb = self.tmp();
                self.line(&format!("{tb} = call i1 @zap_truthy(ptr {c})"));
                // `as` bindings (§8.2): keep the condition value alive in a
                // slot released at fn end; each branch binds a retained copy
                let cs = if bind.is_some() || else_bind.is_some() {
                    let s = self.alloca("ptr");
                    self.allocas
                        .push(format!("  store ptr @zap_nothing, ptr {s}\n"));
                    self.slots.push(s.clone());
                    self.line(&format!("store ptr {c}, ptr {s}"));
                    Some(s)
                } else {
                    self.line(&format!("call void @zap_release(ptr {c})"));
                    None
                };
                let lt = self.lbl("if.then");
                let le = self.lbl("if.else");
                let lm = self.lbl("if.end");
                match else_body {
                    Some(_) => self.term_line(&format!("br i1 {tb}, label %{lt}, label %{le}")),
                    None => self.term_line(&format!("br i1 {tb}, label %{lt}, label %{lm}")),
                }
                self.label(&lt);
                self.push_scope();
                if let (Some(b), Some(s)) = (bind, &cs) {
                    let lv = self.tmp();
                    self.line(&format!("{lv} = load ptr, ptr {s}"));
                    self.line(&format!("call void @zap_retain(ptr {lv})"));
                    self.declare(b, &lv);
                }
                self.stmts(then_body)?;
                self.pop_scope();
                if !self.term { self.term_line(&format!("br label %{lm}")); }
                if let Some(eb) = else_body {
                    self.label(&le);
                    self.push_scope();
                    if let (Some(b), Some(s)) = (else_bind, &cs) {
                        let lv = self.tmp();
                        self.line(&format!("{lv} = load ptr, ptr {s}"));
                        self.line(&format!("call void @zap_retain(ptr {lv})"));
                        self.declare(b, &lv);
                    }
                    self.stmts(eb)?;
                    self.pop_scope();
                    if !self.term { self.term_line(&format!("br label %{lm}")); }
                }
                self.label(&lm);
                Ok(())
            }
            Stmt::ForIn { pat, iter, body, line } => self.for_in(pat, iter, body, *line),
            Stmt::ForCond { cond, body, .. } => {
                let lt = self.lbl("for.top");
                let lb = self.lbl("for.body");
                let lc = self.lbl("for.cont");
                let lk = self.lbl("for.end");
                self.term_line(&format!("br label %{lt}"));
                self.label(&lt);
                let c = self.expr(cond)?;
                let tb = self.tmp();
                self.line(&format!("{tb} = call i1 @zap_truthy(ptr {c})"));
                self.line(&format!("call void @zap_release(ptr {c})"));
                self.term_line(&format!("br i1 {tb}, label %{lb}, label %{lk}"));
                self.label(&lb);
                self.push_scope();
                self.loops.push((lk.clone(), lc.clone()));
                self.stmts(body)?;
                self.loops.pop();
                self.pop_scope();
                if !self.term { self.term_line(&format!("br label %{lc}")); }
                self.label(&lc);
                self.term_line(&format!("br label %{lt}"));
                self.label(&lk);
                Ok(())
            }
            Stmt::ForInfinite { body, .. } => {
                let lt = self.lbl("for.top");
                let lk = self.lbl("for.end");
                self.term_line(&format!("br label %{lt}"));
                self.label(&lt);
                self.push_scope();
                self.loops.push((lk.clone(), lt.clone()));
                self.stmts(body)?;
                self.loops.pop();
                self.pop_scope();
                if !self.term { self.term_line(&format!("br label %{lt}")); }
                self.label(&lk);
                Ok(())
            }
            Stmt::ForCStyle { init, cond, post, body, .. } => {
                self.push_scope();
                self.stmts(init)?;
                let lt = self.lbl("for.top");
                let lb = self.lbl("for.body");
                let lc = self.lbl("for.cont");
                let lk = self.lbl("for.end");
                self.term_line(&format!("br label %{lt}"));
                self.label(&lt);
                let c = self.expr(cond)?;
                let tb = self.tmp();
                self.line(&format!("{tb} = call i1 @zap_truthy(ptr {c})"));
                self.line(&format!("call void @zap_release(ptr {c})"));
                self.term_line(&format!("br i1 {tb}, label %{lb}, label %{lk}"));
                self.label(&lb);
                self.loops.push((lk.clone(), lc.clone()));
                self.stmts(body)?;
                self.loops.pop();
                if !self.term { self.term_line(&format!("br label %{lc}")); }
                self.label(&lc);
                self.stmts(post)?;
                self.term_line(&format!("br label %{lt}"));
                self.label(&lk);
                self.pop_scope();
                Ok(())
            }
            Stmt::Match { line, .. } => Err(format!("LLVM backend: match is not supported yet in native builds (line {line})")),
            Stmt::Return(e) => {
                let v = self.expr(e)?;
                self.line(&format!("store ptr {v}, ptr %retval"));
                self.term_line("br label %zap.exit");
                Ok(())
            }
            Stmt::Parallel { line, .. } => Err(format!("LLVM backend: parallel is not supported yet in native builds (line {line})")),
            Stmt::Spawn(_) => Err("LLVM backend: spawn is not supported yet in native builds".into()),
            Stmt::Break => {
                match self.loops.last() {
                    Some((b, _)) => { let b2 = b.clone(); self.term_line(&format!("br label %{b2}")); Ok(()) }
                    None => Err("LLVM backend: break outside a loop".into()),
                }
            }
            Stmt::Continue => {
                match self.loops.last() {
                    Some((_, c)) => { let c2 = c.clone(); self.term_line(&format!("br label %{c2}")); Ok(()) }
                    None => Err("LLVM backend: continue outside a loop".into()),
                }
            }
            Stmt::Use(_) => Ok(()),
        }
    }

    fn for_in(&mut self, pat: &ForPat, iter: &Expr, body: &[Stmt], line: usize) -> Result<(), String> {
        let names: Vec<String> = match pat {
            ForPat::Single(v) => vec![v.clone()],
            ForPat::Tuple(names) => names.clone(),
        };
        let lt = self.lbl("for.top");
        let lb = self.lbl("for.body");
        let lc = self.lbl("for.cont");
        let lk = self.lbl("for.end");
        if let Expr::CountOf(inner) = iter {
            if names.len() != 1 {
                return Err(format!("LLVM backend: tuple patterns need a list/tuple/map to iterate (line {line})"));
            }
            let var = names[0].clone();
            let nb = self.expr(inner)?;
            let n = self.tmp();
            self.line(&format!("{n} = call i64 @zap_count(ptr {nb})"));
            self.line(&format!("call void @zap_release(ptr {nb})"));
            let ix = self.alloca("i64");
            self.line(&format!("store i64 0, ptr {ix}"));
            self.term_line(&format!("br label %{lt}"));
            self.label(&lt);
            let iv = self.tmp();
            self.line(&format!("{iv} = load i64, ptr {ix}"));
            let dn = self.tmp();
            self.line(&format!("{dn} = icmp sge i64 {iv}, {n}"));
            self.term_line(&format!("br i1 {dn}, label %{lk}, label %{lb}"));
            self.label(&lb);
            let iw = self.tmp();
            self.line(&format!("{iw} = sext i64 {iv} to i128"));
            let ib = self.tmp();
            self.line(&format!("{ib} = call ptr @zap_store_i128(i128 {iw})"));
            self.push_scope();
            self.declare(&var, &ib);
            self.loops.push((lk.clone(), lc.clone()));
            let r = self.stmts(body);
            self.loops.pop();
            self.pop_scope();
            r?;
            if !self.term { self.term_line(&format!("br label %{lc}")); }
            self.label(&lc);
            let iv2 = self.tmp();
            self.line(&format!("{iv2} = load i64, ptr {ix}"));
            let iv3 = self.tmp();
            self.line(&format!("{iv3} = add i64 {iv2}, 1"));
            self.line(&format!("store i64 {iv3}, ptr {ix}"));
            self.term_line(&format!("br label %{lt}"));
            self.label(&lk);
            return Ok(());
        }
        let coll = self.expr(iter)?;
        let n = self.tmp();
        self.line(&format!("{n} = call i64 @zaprt_iter_len(ptr {coll})"));
        let ix = self.alloca("i64");
        self.line(&format!("store i64 0, ptr {ix}"));
        self.term_line(&format!("br label %{lt}"));
        self.label(&lt);
        let iv = self.tmp();
        self.line(&format!("{iv} = load i64, ptr {ix}"));
        let dn = self.tmp();
        self.line(&format!("{dn} = icmp sge i64 {iv}, {n}"));
        self.term_line(&format!("br i1 {dn}, label %{lk}, label %{lb}"));
        self.label(&lb);
        let el = self.tmp();
        self.line(&format!("{el} = call ptr @zaprt_iter_get(ptr {coll}, i64 {iv})"));
        self.push_scope();
        if names.len() == 1 {
            self.declare(&names[0], &el);
        } else {
            // tuple pattern: destructure the item by index — a map's (k, v)
            // pair is a 2-tuple, so the same list_get path covers it
            for (idx, nm) in names.iter().enumerate() {
                let ib = self.tmp();
                self.line(&format!("{ib} = call ptr @zap_new(i64 1, i64 {idx}, i64 0)"));
                let ev = self.tmp();
                self.line(&format!("{ev} = call ptr @zap_list_get(ptr {el}, ptr {ib})"));
                self.line(&format!("call void @zap_release(ptr {ib})"));
                self.declare(nm, &ev);
            }
            self.line(&format!("call void @zap_release(ptr {el})"));
        }
        self.loops.push((lk.clone(), lc.clone()));
        let r = self.stmts(body);
        self.loops.pop();
        self.pop_scope();
        r?;
        if !self.term { self.term_line(&format!("br label %{lc}")); }
        self.label(&lc);
        let iv2 = self.tmp();
        self.line(&format!("{iv2} = load i64, ptr {ix}"));
        let iv3 = self.tmp();
        self.line(&format!("{iv3} = add i64 {iv2}, 1"));
        self.line(&format!("store i64 {iv3}, ptr {ix}"));
        self.term_line(&format!("br label %{lt}"));
        self.label(&lk);
        self.line(&format!("call void @zap_release(ptr {coll})"));
        Ok(())
    }

    fn emit_fn(&mut self, module: &str, _name: &str, sym: &str, params: &[crate::parser::Param],
               body: &[Stmt], is_main: bool) -> Result<(), String> {
        self.module = module.to_string();
        self.out.clear();
        self.allocas.clear();
        self.slots.clear();
        self.scopes.clear();
        self.loops.clear();
        self.term = false;
        let ret = if is_main { "i64" } else { "ptr" };
        let psig: Vec<String> = if is_main {
            vec![]
        } else {
            (0..params.len()).map(|i| format!("ptr %p{i}")).collect()
        };
        self.out.push_str(&format!("define {ret} @{sym}({}) {{\n", psig.join(", ")));
        self.out.push_str("entry:\n");
        self.allocas.push("  %retval = alloca ptr, align 8\n".to_string());
        // fallthrough (no explicit return) must yield a valid box, not
        // uninitialized stack garbage
        self.allocas
            .push("  store ptr @zap_nothing, ptr %retval\n".to_string());
        self.push_scope();
        let mut has_args_param = false;
        for (i, p) in params.iter().enumerate() {
            if is_main { break; }
            if p.name == "args" { has_args_param = true; }
            let slot = self.alloca("ptr");
            self.slots.push(slot.clone());
            self.line(&format!("store ptr %p{i}, ptr {slot}"));
            self.scopes.last_mut().unwrap().insert(p.name.clone(), slot);
        }
        if !has_args_param {
            // §9.5: `args` is an ambient record {count, rest} in every fn
            let ar = self.tmp();
            self.line(&format!("{ar} = call ptr @zaprt_args_record(i64 {})", params.len()));
            self.declare("args", &ar);
        }
        if is_main {
            let ginit = self.ginit.clone();
            for l in ginit {
                self.line(&l);
            }
        }
        self.stmts(body)?;
        if !self.term {
            self.term_line("br label %zap.exit");
        }
        self.label("zap.exit");
        let slots = self.slots.clone();
        for s in &slots {
            let lv = self.tmp();
            self.line(&format!("{lv} = load ptr, ptr {s}"));
            self.line(&format!("call void @zap_release(ptr {lv})"));
        }
        if is_main {
            self.line("ret i64 0");
        } else {
            let rv = self.tmp();
            self.line(&format!("{rv} = load ptr, ptr %retval"));
            self.line(&format!("ret ptr {rv}"));
        }
        self.out.push_str("}\n");
        self.pop_scope();
        // splice hoisted allocas right after the entry label
        let allocas = std::mem::take(&mut self.allocas);
        let mut full = String::new();
        if let Some(pos) = self.out.find("entry:\n") {
            let ins = pos + "entry:\n".len();
            full.push_str(&self.out[..ins]);
            for a in &allocas { full.push_str(a); }
            full.push_str(&self.out[ins..]);
        } else {
            full = self.out.clone();
        }
        self.parts.push(full);
        Ok(())
    }
}

/* ---------- builtin name sets + type descriptors ---------- */

/// Bare builtins lowered through zaprt_gcall (§9.4, §14).
const GCALL_BUILTINS: &[&str] = &[
    "read", "readDialogue", "assert", "typeof", "len", "str", "str8", "str16",
    "str32", "int", "float", "Err", "weak", "channel", "exit",
];

/// Namespaced builtins lowered through zaprt_call (§7.7, §9.4-9.5, §14).
const NS_BUILTINS: &[&str] = &[
    "env", "clock", "args", "math", "json", "shell", "file", "nav",
];

/// The exact `ns.name` forms zaprt_call implements — anything else on a
/// namespaced-looking call falls through to method dispatch.
const BUILTIN_FULL: &[&str] = &[
    "args.list", "args.opts", "args.positional",
    "clock.now", "clock.nowIso",
    "env.get", "env.set",
    "file.append", "file.copy", "file.exists", "file.list", "file.mkdir",
    "file.read", "file.remove", "file.removeAll", "file.rename", "file.stat",
    "file.write",
    "json.parse", "json.stringify",
    "math.abs", "math.ceil", "math.floor", "math.max", "math.min", "math.sqrt",
    "nav.go",
    "shell.exec", "shell.run",
];

/// TypeExpr -> canonical descriptor string for fnType/cast matching.
fn type_desc(te: &TypeExpr) -> String {
    match te {
        TypeExpr::Named(n) => n.clone(),
        TypeExpr::Null => "nothing".into(),
        TypeExpr::Ref(n) => n.clone(),
        TypeExpr::App { name, args } => format!(
            "{}({})",
            name,
            args.iter().map(type_desc).collect::<Vec<_>>().join(", ")
        ),
        TypeExpr::Tuple(items) => format!(
            "({})",
            items.iter().map(type_desc).collect::<Vec<_>>().join(", ")
        ),
        TypeExpr::Union(vs) => vs.iter().map(type_desc).collect::<Vec<_>>().join(" | "),
    }
}

/// A type used as a call argument (`fnType(List(str))`) -> descriptor.
fn expr_type_desc(e: &Expr) -> Option<String> {
    match e {
        Expr::Ident(n) => Some(n.clone()),
        Expr::Tuple(items) => Some(format!(
            "({})",
            items.iter().filter_map(expr_type_desc).collect::<Vec<_>>().join(", ")
        )),
        Expr::Call { callee, args } => {
            if let Expr::Ident(n) = callee.as_ref() {
                let inner: Vec<String> = args.iter().filter_map(expr_type_desc).collect();
                Some(format!("{}({})", n, inner.join(", ")))
            } else {
                None
            }
        }
        Expr::Cast { ty, .. } => Some(type_desc(ty)),
        _ => None,
    }
}

/* ---------- free-variable analysis for callback capture ---------- */

/// Free identifiers of a callback body: names read or written that the
/// body does not bind itself. Nested callbacks are walked with their own
/// bound set — a grandparent capture is free at every level, so the
/// cell-address env composes.
fn collect_free(body: &[Stmt], bound: &mut Vec<String>, free: &mut Vec<String>) {
    for s in body {
        collect_free_stmt(s, bound, free);
    }
}

fn collect_free_stmts(body: &[Stmt], bound: &mut Vec<String>, free: &mut Vec<String>) {
    collect_free(body, bound, free);
}

fn collect_free_stmt(s: &Stmt, bound: &mut Vec<String>, free: &mut Vec<String>) {
    match s {
        Stmt::Decl { name, init, .. } => {
            collect_free_expr(init, bound, free);
            bound.push(name.clone());
        }
        Stmt::DeclTuple { names, init, .. } => {
            collect_free_expr(init, bound, free);
            for n in names {
                bound.push(n.clone());
            }
        }
        Stmt::Reassign { target, value, .. } => {
            if !bound.contains(target) && !free.contains(target) {
                free.push(target.clone());
            }
            if let Some(v) = value {
                collect_free_expr(v, bound, free);
            }
        }
        Stmt::ReassignField { obj, value, .. } => {
            if !bound.contains(obj) && !free.contains(obj) {
                free.push(obj.clone());
            }
            collect_free_expr(value, bound, free);
        }
        Stmt::Expr(e) => collect_free_expr(e, bound, free),
        Stmt::If { cond, then_body, else_body, .. } => {
            collect_free_expr(cond, bound, free);
            collect_free(then_body, &mut bound.clone(), free);
            if let Some(eb) = else_body {
                collect_free(eb, &mut bound.clone(), free);
            }
        }
        Stmt::ForIn { pat, iter, body, .. } => {
            collect_free_expr(iter, bound, free);
            let mut b2 = bound.clone();
            match pat {
                ForPat::Single(v) => b2.push(v.clone()),
                ForPat::Tuple(vs) => b2.extend(vs.iter().cloned()),
            }
            collect_free(body, &mut b2, free);
        }
        Stmt::ForCond { cond, body, .. } => {
            collect_free_expr(cond, bound, free);
            collect_free(body, &mut bound.clone(), free);
        }
        Stmt::ForInfinite { body, .. } => collect_free(body, &mut bound.clone(), free),
        Stmt::ForCStyle { init, cond, post, body, .. } => {
            let mut b2 = bound.clone();
            collect_free_stmts(init, &mut b2, free);
            collect_free_expr(cond, &b2, free);
            collect_free(body, &mut b2.clone(), free);
            collect_free_stmts(post, &mut b2, free);
        }
        Stmt::Return(e) => collect_free_expr(e, bound, free),
        _ => {}
    }
}

fn collect_free_expr(e: &Expr, bound: &[String], free: &mut Vec<String>) {
    match e {
        Expr::Ident(n) => {
            if !bound.contains(n) && !free.contains(n) {
                free.push(n.clone());
            }
        }
        Expr::Str(parts) => {
            for p in parts {
                if let StrPart::Interp(x) = p {
                    collect_free_expr(x, bound, free);
                }
            }
        }
        Expr::Tuple(v) | Expr::List(v) => {
            for x in v {
                collect_free_expr(x, bound, free);
            }
        }
        Expr::Map(kv) => {
            for (k, v) in kv {
                collect_free_expr(k, bound, free);
                collect_free_expr(v, bound, free);
            }
        }
        Expr::Call { callee, args } => {
            collect_free_expr(callee, bound, free);
            for a in args {
                collect_free_expr(a, bound, free);
            }
        }
        Expr::Field { obj, .. } => collect_free_expr(obj, bound, free),
        Expr::Unary { expr, .. } => collect_free_expr(expr, bound, free),
        Expr::Binary { l, r, .. } => {
            collect_free_expr(l, bound, free);
            collect_free_expr(r, bound, free);
        }
        Expr::Cast { expr, .. } => collect_free_expr(expr, bound, free),
        Expr::CountOf(inner) => collect_free_expr(inner, bound, free),
        Expr::Callback { call, body } => {
            collect_free_expr(call, bound, free);
            collect_free(body, &mut bound.to_vec(), free);
        }
        _ => {}
    }
}

/// Compile a project to a native executable (SPEC §18.1): reachable Zappr
/// functions lower to LLVM IR, llvm-sys parses + verifies the module and
/// emits a native object through the target machine, and the platform
/// linker links it against the runtime archive. Nothing external at run
/// time but libc.
pub fn compile(p: &Project, release: bool, out: &Path, target: &str) -> Result<(), String> {
    let (triple, dl) = match target {
        "windows" | "windows-x86_64" => (
            "x86_64-w64-windows-gnu",
            "e-m:w-p270:32:32-p271:32:32-p272:64:64-i64:64-i128:128-f80:128-n8:16:32:64-S128",
        ),
        _ => (
            "x86_64-unknown-linux-gnu",
            "e-m:e-p270:32:32-p271:32:32-p272:64:64-i64:64-i128:128-f80:128-n8:16:32:64-S128",
        ),
    };
    // §12: only code reachable from main.main enters the binary
    let graph = crate::callcollector::CallGraph::build(
        p.modules.iter().map(|(m, _, prog)| (m.as_str(), prog)),
    );
    let reachable = graph.reachable_from_main();
    if reachable.is_empty() {
        return Err("no `main` module with a `main` fn found".into());
    }
    let multi = p.modules.len() > 1;

    let mut fns: HashMap<String, (String, usize)> = HashMap::new();
    for (m, _, prog) in &p.modules {
        for item in &prog.items {
            if let Item::Fn { name, params, .. } = item {
                let q = format!("{m}.{name}");
                if reachable.contains(&q) {
                    let sym = if multi { format!("zfn_{m}_{name}") } else { format!("zfn_{name}") };
                    fns.insert(q, (sym, params.len()));
                }
            }
        }
    }

    let mut g = Gen::new(fns, multi);
    g.efficient = p.config.efficient_redraw;
    g.frame_ms = crate::config::frame_ms_of(&p.config.frame_rate);

    // top-level consts (literal inits only) become LLVM globals, initialized
    // at the top of @zap_main
    for (m, _, prog) in &p.modules {
        for item in &prog.items {
            if let Item::TopDecl(decls) = item {
                for d in decls {
                    if let Stmt::Decl { name, init, .. } = d {
                        let gv = format!("@zg_{m}_{name}");
                        g.globals.insert(format!("{m}.{name}"), gv.clone());
                        g.gdecls.push(format!("{gv} = global ptr null"));
                        g.module = m.clone();
                        // eval lines go with the store into @zap_main's prologue
                        let start = g.out.len();
                        let v = g.expr(init)?;
                        let eval_lines = g.out[start..].to_string();
                        g.out.truncate(start);
                        let trimmed = eval_lines.trim_end();
                        if !trimmed.is_empty() { g.ginit.push(trimmed.to_string()); }
                        g.ginit.push(format!("store ptr {v}, ptr {gv}"));
                    }
                }
            }
        }
    }

    for (m, _, prog) in &p.modules {
        for item in &prog.items {
            if let Item::Fn { name, params, body, .. } = item {
                let q = format!("{m}.{name}");
                if !reachable.contains(&q) { continue; }
                let sym = if q == "main.main" {
                    "zap_main".to_string()
                } else if multi {
                    format!("zfn_{m}_{name}")
                } else {
                    format!("zfn_{name}")
                };
                let is_main = q == "main.main";
                g.emit_fn(m, name, &sym, params, body, is_main)?;
            }
        }
    }

    let mut ir = String::new();
    ir.push_str(&format!("target triple = \"{triple}\"\n"));
    ir.push_str(&format!("target datalayout = \"{dl}\"\n\n"));
    ir.push_str(RUNTIME_LL);
    ir.push('\n');
    for c in &g.consts { ir.push_str(c); ir.push('\n'); }
    for d in &g.gdecls { ir.push_str(d); ir.push('\n'); }
    for part in &g.parts { ir.push_str(part); ir.push('\n'); }

    if std::env::var_os("ZAP_DUMP_LL").is_some() {
        let dump = out.with_extension("ll");
        let _ = std::fs::write(&dump, &ir);
        eprintln!("zap: dumped IR to {}", dump.display());
    }

    let stem = out.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let obj = std::env::temp_dir().join(format!("zap-{}-{stem}.o", std::process::id()));
    emit_object(&ir, &obj, triple, release)?;

    crate::codegen::link_artifact(&obj, out, target)?;
    let _ = std::fs::remove_file(&obj);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(out, std::fs::Permissions::from_mode(0o755));
    }
    Ok(())
}

/// Parse textual IR, verify it, and emit a native object file.
fn emit_object(ir: &str, obj: &Path, triple: &str, release: bool) -> Result<(), String> {
    use std::ffi::{CStr, CString};
    use llvm_sys::analysis::{LLVMVerifyModule, LLVMVerifierFailureAction};
    use llvm_sys::core::{
        LLVMContextCreate, LLVMContextDispose, LLVMCreateMemoryBufferWithMemoryRangeCopy,
        LLVMDisposeMemoryBuffer, LLVMDisposeMessage, LLVMDisposeModule,
    };
    use llvm_sys::ir_reader::LLVMParseIRInContext2;
    use llvm_sys::target_machine::{
        LLVMCodeGenFileType, LLVMCodeGenOptLevel, LLVMCodeModel, LLVMCreateTargetMachine,
        LLVMDisposeTargetMachine, LLVMGetTargetFromTriple,
        LLVMRelocMode, LLVMTargetMachineEmitToFile,
    };
    use llvm_sys::target::{
        LLVMInitializeX86AsmPrinter, LLVMInitializeX86Target, LLVMInitializeX86TargetInfo,
        LLVMInitializeX86TargetMC,
    };

    unsafe {
        LLVMInitializeX86TargetInfo();
        LLVMInitializeX86Target();
        LLVMInitializeX86TargetMC();
        LLVMInitializeX86AsmPrinter();

        let ctx = LLVMContextCreate();
        let cir = CString::new(ir).map_err(|_| "LLVM backend: internal error (NUL in IR)".to_string())?;
        let mname = CString::new("zap").unwrap();
        let buf = LLVMCreateMemoryBufferWithMemoryRangeCopy(
            cir.as_ptr() as *const std::os::raw::c_char,
            cir.count_bytes(),
            mname.as_ptr(),
        );
        let mut module = std::ptr::null_mut();
        let mut perr: *mut std::os::raw::c_char = std::ptr::null_mut();
        if LLVMParseIRInContext2(ctx, buf, &mut module, &mut perr) != 0 {
            let msg = if perr.is_null() {
                "generated IR does not parse".to_string()
            } else {
                CStr::from_ptr(perr).to_string_lossy().into_owned()
            };
            if !perr.is_null() { LLVMDisposeMessage(perr); }
            LLVMDisposeMemoryBuffer(buf);
            LLVMContextDispose(ctx);
            return Err(format!("LLVM backend: {msg}"));
        }
        LLVMDisposeMemoryBuffer(buf);
        if LLVMVerifyModule(
            module,
            LLVMVerifierFailureAction::LLVMReturnStatusAction,
            std::ptr::null_mut(),
        ) != 0
        {
            LLVMDisposeModule(module);
            LLVMContextDispose(ctx);
            return Err("LLVM backend: internal error — generated IR fails verification".into());
        }

        let ctriple = CString::new(triple)
            .map_err(|_| "LLVM backend: internal error (NUL in triple)".to_string())?;
        let triple_p = ctriple.as_ptr();
        let mut target = std::ptr::null_mut();
        let mut terr: *mut std::os::raw::c_char = std::ptr::null_mut();
        if LLVMGetTargetFromTriple(triple_p, &mut target, &mut terr) != 0 {
            let msg = if terr.is_null() {
                "unknown target".to_string()
            } else {
                CStr::from_ptr(terr).to_string_lossy().into_owned()
            };
            if !terr.is_null() { LLVMDisposeMessage(terr); }
            LLVMDisposeModule(module);
            LLVMContextDispose(ctx);
            return Err(format!("LLVM backend: {msg}"));
        }
        let cpu = CString::new("generic").unwrap();
        let feats = CString::new("").unwrap();
        let opt = if release {
            LLVMCodeGenOptLevel::LLVMCodeGenLevelAggressive
        } else {
            LLVMCodeGenOptLevel::LLVMCodeGenLevelNone
        };
        let tm = LLVMCreateTargetMachine(
            target, triple_p, cpu.as_ptr(), feats.as_ptr(), opt,
            LLVMRelocMode::LLVMRelocPIC, LLVMCodeModel::LLVMCodeModelDefault,
        );
        if tm.is_null() {
            LLVMDisposeModule(module);
            LLVMContextDispose(ctx);
            return Err(format!("LLVM backend: cannot create target machine for {triple}"));
        }
        let oname = CString::new(
            obj.to_str()
                .ok_or_else(|| "LLVM backend: output path is not valid UTF-8".to_string())?,
        )
        .map_err(|e| format!("LLVM backend: {e}"))?;
        let mut oerr: *mut std::os::raw::c_char = std::ptr::null_mut();
        let rc = LLVMTargetMachineEmitToFile(
            tm, module, oname.as_ptr() as *mut std::os::raw::c_char,
            LLVMCodeGenFileType::LLVMObjectFile, &mut oerr,
        );
        LLVMDisposeTargetMachine(tm);
        LLVMDisposeModule(module);
        LLVMContextDispose(ctx);
        if rc != 0 {
            let msg = if oerr.is_null() {
                "code emission failed".to_string()
            } else {
                CStr::from_ptr(oerr).to_string_lossy().into_owned()
            };
            if !oerr.is_null() { LLVMDisposeMessage(oerr); }
            return Err(format!("LLVM backend: {msg}"));
        }
    }
    Ok(())
}
