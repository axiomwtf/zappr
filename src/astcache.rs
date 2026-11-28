//! Precompiled module parse cache (SPEC §3 principle 9, §18): a touched
//! file recompiles alone; caches live in the system temp dir, never in
//! the project. Entries are keyed by SHA-256 of the source and hold a
//! self-describing binary encoding of the parsed AST. A cache miss,
//! version mismatch or decode failure falls back to a plain parse — a
//! broken cache never breaks a build.

use crate::parser::{
    BinOp, Expr, ForPat, Item, MatchArm, Param, Program, ReassignOp, Stmt, StrPart, TypeExpr,
    UnOp,
};
use std::io::Write;
use std::path::PathBuf;

const CACHE_VERSION: u8 = 3;

// The AST cache rides the real filesystem. On WASI (web host) there is
// no temp dir to consult — `std::env::temp_dir` panics — and an in-memory
// shim filesystem has nothing to cache across runs, so no cache.
#[cfg(not(target_os = "wasi"))]
fn cache_dir() -> Option<PathBuf> {
    Some(std::env::temp_dir().join("zap-cache").join("ast"))
}

#[cfg(target_os = "wasi")]
fn cache_dir() -> Option<PathBuf> {
    None
}

/// Parse `src` through the content-keyed cache.
pub fn parse_cached(src: &str) -> Result<Program, crate::parser::ParseError> {
    let key = crate::deps::sha256_hex(src.as_bytes());
    let path = cache_dir().map(|d| d.join(format!("{}.zapast", key)));
    if let Some(path) = &path {
        if let Ok(bytes) = std::fs::read(path) {
            if let Some(prog) = decode(&bytes) {
                return Ok(prog);
            }
            // stale or corrupt entry — drop it and reparse below
            let _ = std::fs::remove_file(path);
        }
    }
    let mut prog = crate::parser::parse(src)?;
    // §20 row 1: pure known-arg calls fold to their results during
    // compilation — the folded AST is what the cache stores
    crate::fold::fold_program(&mut prog);
    if let Some(path) = &path {
        let bytes = encode(&prog);
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(mut f) = std::fs::File::create(path) {
            let _ = f.write_all(&bytes);
        }
    }
    Ok(prog)
}

// ---------- encoding ----------

struct Enc {
    out: Vec<u8>,
}

impl Enc {
    fn u8(&mut self, v: u8) {
        self.out.push(v);
    }
    fn bool(&mut self, v: bool) {
        self.out.push(v as u8);
    }
    fn len(&mut self, v: usize) {
        self.out.extend_from_slice(&(v as u64).to_le_bytes());
    }
    fn str(&mut self, v: &str) {
        self.len(v.len());
        self.out.extend_from_slice(v.as_bytes());
    }
    fn i128(&mut self, v: i128) {
        self.out.extend_from_slice(&v.to_le_bytes());
    }
    fn f64(&mut self, v: f64) {
        self.out.extend_from_slice(&v.to_bits().to_le_bytes());
    }
}

fn encode(prog: &Program) -> Vec<u8> {
    let mut e = Enc { out: Vec::new() };
    e.u8(CACHE_VERSION);
    e.len(prog.items.len());
    for item in &prog.items {
        encode_item(&mut e, item);
    }
    e.out
}

/// The entry file name is the SHA-256 of the source that produced it, so
/// a decoded program is pinned to its bytes by construction.

fn encode_item(e: &mut Enc, item: &Item) {
    match item {
        Item::Fn {
            name,
            params,
            body,
            line,
        } => {
            e.u8(0);
            e.str(name);
            e.len(params.len());
            for p in params {
                e.str(&p.name);
                enc_opt(e, p.ty.as_ref(), encode_ty);
            }
            enc_stmts(e, body);
            e.len(*line);
        }
        Item::Use(parts) => {
            e.u8(1);
            enc_strs(e, parts);
        }
        Item::TopDecl(stmts) => {
            e.u8(2);
            enc_stmts(e, stmts);
        }
    }
}

fn enc_strs(e: &mut Enc, xs: &[String]) {
    e.len(xs.len());
    for x in xs {
        e.str(x);
    }
}

fn enc_stmts(e: &mut Enc, stmts: &[Stmt]) {
    e.len(stmts.len());
    for s in stmts {
        encode_stmt(e, s);
    }
}

fn enc_opt<T>(e: &mut Enc, v: Option<&T>, f: fn(&mut Enc, &T)) {
    match v {
        Some(x) => {
            e.u8(1);
            f(e, x);
        }
        None => e.u8(0),
    }
}

fn encode_stmt(e: &mut Enc, s: &Stmt) {
    match s {
        Stmt::Decl { name, ty, init, line } => {
            e.u8(0);
            e.str(name);
            enc_opt(e, ty.as_ref(), encode_ty);
            encode_expr(e, init);
            e.len(*line);
        }
        Stmt::DeclTuple { names, init, line } => {
            e.u8(1);
            enc_strs(e, names);
            encode_expr(e, init);
            e.len(*line);
        }
        Stmt::Reassign { target, op, value, line } => {
            e.u8(2);
            e.str(target);
            e.u8(match op {
                ReassignOp::Set => 0,
                ReassignOp::Inc => 1,
                ReassignOp::Dec => 2,
            });
            enc_opt(e, value.as_ref(), encode_expr);
            e.len(*line);
        }
        Stmt::ReassignField { obj, field, value, line } => {
            e.u8(3);
            e.str(obj);
            e.str(field);
            encode_expr(e, value);
            e.len(*line);
        }
        Stmt::Expr(x) => {
            e.u8(4);
            encode_expr(e, x);
        }
        Stmt::If { cond, bind, then_body, else_body, else_bind, line } => {
            e.u8(5);
            encode_expr(e, cond);
            enc_opt(e, bind.as_ref(), |e, s| e.str(s));
            enc_stmts(e, then_body);
            enc_opt(e, else_body.as_ref(), |e, bs| enc_stmts(e, bs));
            enc_opt(e, else_bind.as_ref(), |e, s| e.str(s));
            e.len(*line);
        }
        Stmt::ForIn { pat, iter, body, line } => {
            e.u8(6);
            match pat {
                ForPat::Single(n) => {
                    e.u8(0);
                    e.str(n);
                }
                ForPat::Tuple(ns) => {
                    e.u8(1);
                    enc_strs(e, ns);
                }
            }
            encode_expr(e, iter);
            enc_stmts(e, body);
            e.len(*line);
        }
        Stmt::ForCond { cond, body, line } => {
            e.u8(7);
            encode_expr(e, cond);
            enc_stmts(e, body);
            e.len(*line);
        }
        Stmt::ForInfinite { body, line } => {
            e.u8(8);
            enc_stmts(e, body);
            e.len(*line);
        }
        Stmt::ForCStyle { init, cond, post, body, line } => {
            e.u8(9);
            enc_stmts(e, init);
            encode_expr(e, cond);
            enc_stmts(e, post);
            enc_stmts(e, body);
            e.len(*line);
        }
        Stmt::Match { expr, arms, line } => {
            e.u8(10);
            encode_expr(e, expr);
            e.len(arms.len());
            for a in arms {
                enc_opt(e, a.ty.as_ref(), encode_ty);
                enc_opt(e, a.bind.as_ref(), |e, s| e.str(s));
                enc_stmts(e, &a.body);
            }
            e.len(*line);
        }
        Stmt::Return(x) => {
            e.u8(11);
            encode_expr(e, x);
        }
        Stmt::Parallel { body, line } => {
            e.u8(12);
            enc_stmts(e, body);
            e.len(*line);
        }
        Stmt::Spawn(x) => {
            e.u8(13);
            encode_expr(e, x);
        }
        Stmt::Break => e.u8(14),
        Stmt::Continue => e.u8(15),
        Stmt::Use(parts) => {
            e.u8(16);
            enc_strs(e, parts);
        }
    }
}

fn encode_expr(e: &mut Enc, x: &Expr) {
    match x {
        Expr::Int(v) => {
            e.u8(0);
            e.i128(*v);
        }
        Expr::BigLit(s) => {
            e.u8(19);
            e.str(s);
        }
        Expr::Float(v) => {
            e.u8(1);
            e.f64(*v);
        }
        Expr::Str(parts) => {
            e.u8(2);
            e.len(parts.len());
            for p in parts {
                match p {
                    StrPart::Lit(s) => {
                        e.u8(0);
                        e.str(s);
                    }
                    StrPart::Interp(x) => {
                        e.u8(1);
                        encode_expr(e, x);
                    }
                }
            }
        }
        Expr::Bool(v) => {
            e.u8(3);
            e.bool(*v);
        }
        Expr::Null => e.u8(4),
        Expr::Ident(s) => {
            e.u8(5);
            e.str(s);
        }
        Expr::Tuple(xs) => {
            e.u8(6);
            enc_exprs(e, xs);
        }
        Expr::List(xs) => {
            e.u8(7);
            enc_exprs(e, xs);
        }
        Expr::Map(kvs) => {
            e.u8(8);
            e.len(kvs.len());
            for (k, v) in kvs {
                encode_expr(e, k);
                encode_expr(e, v);
            }
        }
        Expr::Call { callee, args } => {
            e.u8(9);
            encode_expr(e, callee);
            enc_exprs(e, args);
        }
        Expr::Field { obj, name } => {
            e.u8(10);
            encode_expr(e, obj);
            e.str(name);
        }
        Expr::Unary { op, expr } => {
            e.u8(11);
            e.u8(match op {
                UnOp::Neg => 0,
                UnOp::Not => 1,
            });
            encode_expr(e, expr);
        }
        Expr::Binary { op, l, r } => {
            e.u8(12);
            e.u8(*op as u8);
            encode_expr(e, l);
            encode_expr(e, r);
        }
        Expr::Cast { expr, ty } => {
            e.u8(13);
            encode_expr(e, expr);
            encode_ty(e, ty);
        }
        Expr::CountOf(x) => {
            e.u8(14);
            encode_expr(e, x);
        }
        Expr::DeclArg { ty, var } => {
            e.u8(15);
            e.str(ty);
            e.str(var);
        }
        Expr::NamedArg { name, value } => {
            e.u8(16);
            e.str(name);
            encode_expr(e, value);
        }
        Expr::RecordType { fields } => {
            e.u8(17);
            e.len(fields.len());
            for (n, t) in fields {
                e.str(n);
                encode_ty(e, t);
            }
        }
        Expr::Callback { call, body } => {
            e.u8(18);
            encode_expr(e, call);
            enc_stmts(e, body);
        }
    }
}

fn enc_exprs(e: &mut Enc, xs: &[Expr]) {
    e.len(xs.len());
    for x in xs {
        encode_expr(e, x);
    }
}

fn encode_ty(e: &mut Enc, t: &TypeExpr) {
    match t {
        TypeExpr::Named(s) => {
            e.u8(0);
            e.str(s);
        }
        TypeExpr::App { name, args } => {
            e.u8(1);
            e.str(name);
            e.len(args.len());
            for a in args {
                encode_ty(e, a);
            }
        }
        TypeExpr::Tuple(ts) => {
            e.u8(2);
            e.len(ts.len());
            for t in ts {
                encode_ty(e, t);
            }
        }
        TypeExpr::Union(ts) => {
            e.u8(3);
            e.len(ts.len());
            for t in ts {
                encode_ty(e, t);
            }
        }
        TypeExpr::Ref(s) => {
            e.u8(4);
            e.str(s);
        }
        TypeExpr::Null => e.u8(5),
    }
}

// ---------- decoding ----------

struct Dec<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> Dec<'a> {
    fn u8(&mut self) -> Result<u8, ()> {
        let v = *self.b.get(self.i).ok_or(())?;
        self.i += 1;
        Ok(v)
    }
    fn bool(&mut self) -> Result<bool, ()> {
        Ok(self.u8()? != 0)
    }
    fn take(&mut self, n: usize) -> Result<&'a [u8], ()> {
        if self.i + n > self.b.len() {
            return Err(());
        }
        let s = &self.b[self.i..self.i + n];
        self.i += n;
        Ok(s)
    }
    fn len(&mut self) -> Result<usize, ()> {
        let b = self.take(8)?;
        let v = u64::from_le_bytes(b.try_into().map_err(|_| ())?);
        usize::try_from(v).map_err(|_| ())
    }
    fn str(&mut self) -> Result<String, ()> {
        let n = self.len()?;
        let b = self.take(n)?;
        String::from_utf8(b.to_vec()).map_err(|_| ())
    }
    fn i128(&mut self) -> Result<i128, ()> {
        let b = self.take(16)?;
        Ok(i128::from_le_bytes(b.try_into().map_err(|_| ())?))
    }
    fn f64(&mut self) -> Result<f64, ()> {
        let b = self.take(8)?;
        Ok(f64::from_bits(u64::from_le_bytes(b.try_into().map_err(|_| ())?)))
    }
}

fn decode(bytes: &[u8]) -> Option<Program> {
    let mut d = Dec { b: bytes, i: 0 };
    (|| -> Result<Program, ()> {
        if d.u8()? != CACHE_VERSION {
            return Err(());
        }
        let n = d.len()?;
        let mut items = Vec::with_capacity(n.min(1 << 20));
        for _ in 0..n {
            items.push(dec_item(&mut d)?);
        }
        Ok(Program { items })
    })()
    .ok()
}

fn dec_strs(d: &mut Dec) -> Result<Vec<String>, ()> {
    let n = d.len()?;
    let mut v = Vec::with_capacity(n.min(1 << 20));
    for _ in 0..n {
        v.push(d.str()?);
    }
    Ok(v)
}

fn dec_stmts(d: &mut Dec) -> Result<Vec<Stmt>, ()> {
    let n = d.len()?;
    let mut v = Vec::with_capacity(n.min(1 << 20));
    for _ in 0..n {
        v.push(dec_stmt(d)?);
    }
    Ok(v)
}

fn dec_item(d: &mut Dec) -> Result<Item, ()> {
    match d.u8()? {
        0 => {
            let name = d.str()?;
            let np = d.len()?;
            let mut params = Vec::with_capacity(np.min(1 << 16));
            for _ in 0..np {
                let pname = d.str()?;
                let ty = dec_opt(d, dec_ty)?;
                params.push(Param { name: pname, ty });
            }
            let body = dec_stmts(d)?;
            let line = d.len()?;
            Ok(Item::Fn { name, params, body, line })
        }
        1 => Ok(Item::Use(dec_strs(d)?)),
        2 => Ok(Item::TopDecl(dec_stmts(d)?)),
        _ => Err(()),
    }
}

fn dec_opt<T>(d: &mut Dec, f: fn(&mut Dec) -> Result<T, ()>) -> Result<Option<T>, ()> {
    match d.u8()? {
        0 => Ok(None),
        1 => Ok(Some(f(d)?)),
        _ => Err(()),
    }
}

fn dec_stmt(d: &mut Dec) -> Result<Stmt, ()> {
    match d.u8()? {
        0 => {
            let name = d.str()?;
            let ty = dec_opt(d, dec_ty)?;
            let init = dec_expr(d)?;
            let line = d.len()?;
            Ok(Stmt::Decl { name, ty, init, line })
        }
        1 => {
            let names = dec_strs(d)?;
            let init = dec_expr(d)?;
            let line = d.len()?;
            Ok(Stmt::DeclTuple { names, init, line })
        }
        2 => {
            let target = d.str()?;
            let op = match d.u8()? {
                0 => ReassignOp::Set,
                1 => ReassignOp::Inc,
                2 => ReassignOp::Dec,
                _ => return Err(()),
            };
            let value = dec_opt(d, dec_expr)?;
            let line = d.len()?;
            Ok(Stmt::Reassign { target, op, value, line })
        }
        3 => {
            let obj = d.str()?;
            let field = d.str()?;
            let value = dec_expr(d)?;
            let line = d.len()?;
            Ok(Stmt::ReassignField { obj, field, value, line })
        }
        4 => Ok(Stmt::Expr(dec_expr(d)?)),
        5 => {
            let cond = dec_expr(d)?;
            let bind = dec_opt(d, |d| d.str())?;
            let then_body = dec_stmts(d)?;
            let else_body = dec_opt(d, dec_stmts)?;
            let else_bind = dec_opt(d, |d| d.str())?;
            let line = d.len()?;
            Ok(Stmt::If { cond, bind, then_body, else_body, else_bind, line })
        }
        6 => {
            let pat = match d.u8()? {
                0 => ForPat::Single(d.str()?),
                1 => ForPat::Tuple(dec_strs(d)?),
                _ => return Err(()),
            };
            let iter = dec_expr(d)?;
            let body = dec_stmts(d)?;
            let line = d.len()?;
            Ok(Stmt::ForIn { pat, iter, body, line })
        }
        7 => {
            let cond = dec_expr(d)?;
            let body = dec_stmts(d)?;
            let line = d.len()?;
            Ok(Stmt::ForCond { cond, body, line })
        }
        8 => {
            let body = dec_stmts(d)?;
            let line = d.len()?;
            Ok(Stmt::ForInfinite { body, line })
        }
        9 => {
            let init = dec_stmts(d)?;
            let cond = dec_expr(d)?;
            let post = dec_stmts(d)?;
            let body = dec_stmts(d)?;
            let line = d.len()?;
            Ok(Stmt::ForCStyle { init, cond, post, body, line })
        }
        10 => {
            let expr = dec_expr(d)?;
            let na = d.len()?;
            let mut arms = Vec::with_capacity(na.min(1 << 16));
            for _ in 0..na {
                let ty = dec_opt(d, dec_ty)?;
                let bind = dec_opt(d, |d| d.str())?;
                let body = dec_stmts(d)?;
                arms.push(MatchArm { ty, bind, body });
            }
            let line = d.len()?;
            Ok(Stmt::Match { expr, arms, line })
        }
        11 => Ok(Stmt::Return(dec_expr(d)?)),
        12 => {
            let body = dec_stmts(d)?;
            let line = d.len()?;
            Ok(Stmt::Parallel { body, line })
        }
        13 => Ok(Stmt::Spawn(dec_expr(d)?)),
        14 => Ok(Stmt::Break),
        15 => Ok(Stmt::Continue),
        16 => Ok(Stmt::Use(dec_strs(d)?)),
        _ => Err(()),
    }
}

fn dec_exprs(d: &mut Dec) -> Result<Vec<Expr>, ()> {
    let n = d.len()?;
    let mut v = Vec::with_capacity(n.min(1 << 20));
    for _ in 0..n {
        v.push(dec_expr(d)?);
    }
    Ok(v)
}

fn dec_expr(d: &mut Dec) -> Result<Expr, ()> {
    Ok(match d.u8()? {
        0 => Expr::Int(d.i128()?),
        19 => Expr::BigLit(d.str()?),
        1 => Expr::Float(d.f64()?),
        2 => {
            let n = d.len()?;
            let mut parts = Vec::with_capacity(n.min(1 << 20));
            for _ in 0..n {
                parts.push(match d.u8()? {
                    0 => StrPart::Lit(d.str()?),
                    1 => StrPart::Interp(dec_expr(d)?),
                    _ => return Err(()),
                });
            }
            Expr::Str(parts)
        }
        3 => Expr::Bool(d.bool()?),
        4 => Expr::Null,
        5 => Expr::Ident(d.str()?),
        6 => Expr::Tuple(dec_exprs(d)?),
        7 => Expr::List(dec_exprs(d)?),
        8 => {
            let n = d.len()?;
            let mut kvs = Vec::with_capacity(n.min(1 << 20));
            for _ in 0..n {
                kvs.push((dec_expr(d)?, dec_expr(d)?));
            }
            Expr::Map(kvs)
        }
        9 => {
            let callee = Box::new(dec_expr(d)?);
            let args = dec_exprs(d)?;
            Expr::Call { callee, args }
        }
        10 => {
            let obj = Box::new(dec_expr(d)?);
            let name = d.str()?;
            Expr::Field { obj, name }
        }
        11 => {
            let op = match d.u8()? {
                0 => UnOp::Neg,
                1 => UnOp::Not,
                _ => return Err(()),
            };
            let expr = Box::new(dec_expr(d)?);
            Expr::Unary { op, expr }
        }
        12 => {
            let op = match d.u8()? {
                0 => BinOp::Add,
                1 => BinOp::Sub,
                2 => BinOp::Mul,
                3 => BinOp::Div,
                4 => BinOp::Mod,
                5 => BinOp::Eq,
                6 => BinOp::Ne,
                7 => BinOp::Lt,
                8 => BinOp::Gt,
                9 => BinOp::Le,
                10 => BinOp::Ge,
                11 => BinOp::And,
                12 => BinOp::Or,
                _ => return Err(()),
            };
            let l = Box::new(dec_expr(d)?);
            let r = Box::new(dec_expr(d)?);
            Expr::Binary { op, l, r }
        }
        13 => {
            let expr = Box::new(dec_expr(d)?);
            let ty = dec_ty(d)?;
            Expr::Cast { expr, ty }
        }
        14 => Expr::CountOf(Box::new(dec_expr(d)?)),
        15 => {
            let ty = d.str()?;
            let var = d.str()?;
            Expr::DeclArg { ty, var }
        }
        16 => {
            let name = d.str()?;
            let value = Box::new(dec_expr(d)?);
            Expr::NamedArg { name, value }
        }
        17 => {
            let n = d.len()?;
            let mut fields = Vec::with_capacity(n.min(1 << 16));
            for _ in 0..n {
                fields.push((d.str()?, dec_ty(d)?));
            }
            Expr::RecordType { fields }
        }
        18 => {
            let call = Box::new(dec_expr(d)?);
            let body = dec_stmts(d)?;
            Expr::Callback { call, body }
        }
        _ => return Err(()),
    })
}

fn dec_ty(d: &mut Dec) -> Result<TypeExpr, ()> {
    Ok(match d.u8()? {
        0 => TypeExpr::Named(d.str()?),
        1 => {
            let name = d.str()?;
            let n = d.len()?;
            let mut args = Vec::with_capacity(n.min(1 << 16));
            for _ in 0..n {
                args.push(dec_ty(d)?);
            }
            TypeExpr::App { name, args }
        }
        2 => {
            let n = d.len()?;
            let mut ts = Vec::with_capacity(n.min(1 << 16));
            for _ in 0..n {
                ts.push(dec_ty(d)?);
            }
            TypeExpr::Tuple(ts)
        }
        3 => {
            let n = d.len()?;
            let mut ts = Vec::with_capacity(n.min(1 << 16));
            for _ in 0..n {
                ts.push(dec_ty(d)?);
            }
            TypeExpr::Union(ts)
        }
        4 => TypeExpr::Ref(d.str()?),
        5 => TypeExpr::Null,
        _ => return Err(()),
    })
}
