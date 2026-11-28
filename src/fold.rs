//! Call flattening, row 1 (SPEC §20): pure computation with known args
//! folds to its result during compilation — "folds to its result during
//! compilation". Runs once per module at parse time; the folded AST is
//! what the parse cache stores. Only pure ops over literals fold; a call
//! the folder cannot prove stays a runtime call (§20 row 3). Errors
//! (division by zero, bad conversions) leave the call unfolded so the
//! runtime reports them exactly as an unfolded build would.

use crate::parser::{BinOp, Expr, StrPart, UnOp};

/// Fold pure known-arg calls and literal arithmetic throughout a module.
pub fn fold_program(prog: &mut crate::parser::Program) {
    for item in &mut prog.items {
        match item {
            crate::parser::Item::Fn { body, .. } => fold_stmts(body),
            crate::parser::Item::TopDecl(stmts) => fold_stmts(stmts),
            crate::parser::Item::Use(_) => {}
        }
    }
}

fn fold_stmts(stmts: &mut [crate::parser::Stmt]) {
    for s in stmts {
        fold_stmt(s);
    }
}

fn fold_stmt(s: &mut crate::parser::Stmt) {
    use crate::parser::Stmt;
    match s {
        Stmt::Decl { init, .. } => fold_expr(init),
        Stmt::DeclTuple { init, .. } => fold_expr(init),
        Stmt::Reassign { value, .. } => {
            if let Some(v) = value {
                fold_expr(v);
            }
        }
        Stmt::ReassignField { value, .. } => fold_expr(value),
        Stmt::Expr(e) => fold_expr(e),
        Stmt::If {
            cond,
            then_body,
            else_body,
            ..
        } => {
            fold_expr(cond);
            fold_stmts(then_body);
            if let Some(eb) = else_body {
                fold_stmts(eb);
            }
        }
        Stmt::ForIn { iter, body, .. } => {
            fold_expr(iter);
            fold_stmts(body);
        }
        Stmt::ForCond { cond, body, .. } => {
            fold_expr(cond);
            fold_stmts(body);
        }
        Stmt::ForInfinite { body, .. } => fold_stmts(body),
        Stmt::ForCStyle {
            init, cond, post, body, ..
        } => {
            fold_stmts(init);
            fold_expr(cond);
            fold_stmts(post);
            fold_stmts(body);
        }
        Stmt::Match { expr, arms, .. } => {
            fold_expr(expr);
            for a in arms {
                fold_stmts(&mut a.body);
            }
        }
        Stmt::Return(e) => fold_expr(e),
        Stmt::Parallel { body, .. } => fold_stmts(body),
        Stmt::Spawn(e) => fold_expr(e),
        Stmt::Break | Stmt::Continue | Stmt::Use(_) => {}
    }
}

fn is_const(e: &Expr) -> bool {
    match e {
        Expr::Int(_) | Expr::BigLit(_) | Expr::Float(_) | Expr::Bool(_) | Expr::Null => true,
        Expr::Str(parts) => parts
            .iter()
            .all(|p| matches!(p, StrPart::Lit(_))),
        _ => false,
    }
}

fn const_str(e: &Expr) -> Option<String> {
    if let Expr::Str(parts) = e {
        let mut s = String::new();
        for p in parts {
            if let StrPart::Lit(l) = p {
                s.push_str(l);
            }
        }
        Some(s)
    } else {
        None
    }
}

fn fold_expr(e: &mut Expr) {
    // post-order: fold children first
    match e {
        Expr::Str(parts) => {
            for p in parts {
                if let StrPart::Interp(ie) = p {
                    fold_expr(ie);
                }
            }
        }
        Expr::Tuple(es) | Expr::List(es) => {
            for x in es {
                fold_expr(x);
            }
        }
        Expr::Map(kvs) => {
            for (k, v) in kvs {
                fold_expr(k);
                fold_expr(v);
            }
        }
        Expr::Call { callee, args } => {
            fold_expr(callee);
            for a in args.iter_mut() {
                fold_expr(a);
            }
            // §20 row 1: pure computation, known args → its result.
            // Both call shapes: bare `len("...")` and namespaced
            // `math.sqrt(16)` (a Field callee on a namespace ident).
            let pure_name = match callee.as_ref() {
                Expr::Ident(n) => Some(n.clone()),
                Expr::Field { obj, name } => match obj.as_ref() {
                    Expr::Ident(ns) => Some(format!("{ns}.{name}")),
                    _ => None,
                },
                _ => None,
            };
            if let Some(full) = pure_name {
                if args.iter().all(|a| is_const(a)) {
                    if let Some(folded) = fold_pure_call(&full, args) {
                        *e = folded;
                        return;
                    }
                }
            }
        }
        Expr::Field { obj, .. } => fold_expr(obj),
        Expr::Unary { op, expr } => {
            fold_expr(expr);
            match (op, expr.as_ref()) {
                (UnOp::Neg, Expr::Int(i)) => {
                    let r = -*i;
                    *e = Expr::Int(r);
                }
                (UnOp::Neg, Expr::Float(f)) => *e = Expr::Float(-*f),
                (UnOp::Not, Expr::Bool(b)) => *e = Expr::Bool(!*b),
                _ => {}
            }
        }
        Expr::Binary { op, l, r } => {
            fold_expr(l);
            fold_expr(r);
            if is_const(l) && is_const(r) {
                if let Some(folded) = fold_binop(*op, l, r) {
                    *e = folded;
                }
            }
        }
        Expr::Cast { expr, ty } => {
            fold_expr(expr);
            if is_const(expr) {
                if let crate::parser::TypeExpr::Named(n) = ty {
                    let folded = match (n.as_str(), expr.as_ref()) {
                        ("int", Expr::Float(f)) => Some(Expr::Int(*f as i128)),
                        ("float", Expr::Int(i)) => Some(Expr::Float(*i as f64)),
                        ("float", Expr::BigLit(s)) => Some(Expr::Float(crate::value::int_from_dec(s).as_f64())),
                        ("str", x) => Some(Expr::Str(vec![StrPart::Lit(lit_display(x))])),
                        ("f32", Expr::Float(f)) => Some(Expr::Float((*f as f32) as f64)),
                        _ => None,
                    };
                    if let Some(f) = folded {
                        *e = f;
                    }
                }
            }
        }
        Expr::CountOf(x) => fold_expr(x),
        Expr::Callback { call, body } => {
            fold_expr(call);
            fold_stmts(body);
        }
        _ => {}
    }
}

fn lit_display(e: &Expr) -> String {
    match e {
        Expr::Int(i) => i.to_string(),
        Expr::BigLit(s) => s.clone(),
        Expr::Float(f) => {
            if f.fract() == 0.0 {
                format!("{f:.1}")
            } else {
                format!("{f}")
            }
        }
        Expr::Bool(b) => b.to_string(),
        _ => String::new(),
    }
}

/// Literal arithmetic with exact int semantics (checked — overflow leaves
/// the expr for the growable runtime path, §7.1).
fn fold_binop(op: BinOp, l: &Expr, r: &Expr) -> Option<Expr> {
    match (l, r) {
        // str + str concatenates at compile time (§7.2)
        (Expr::Str(_), Expr::Str(_)) if op == BinOp::Add => {
            let a = const_str(l)?;
            let b = const_str(r)?;
            Some(Expr::Str(vec![StrPart::Lit(format!("{a}{b}"))]))
        }
        (Expr::Int(a), Expr::Int(b)) => match op {
            BinOp::Add => Some(Expr::Int(a.checked_add(*b)?)),
            BinOp::Sub => Some(Expr::Int(a.checked_sub(*b)?)),
            BinOp::Mul => Some(Expr::Int(a.checked_mul(*b)?)),
            BinOp::Div if *b != 0 => Some(Expr::Int(a / b)),
            BinOp::Mod if *b != 0 => Some(Expr::Int(a % b)),
            BinOp::Eq => Some(Expr::Bool(a == b)),
            BinOp::Ne => Some(Expr::Bool(a != b)),
            BinOp::Lt => Some(Expr::Bool(a < b)),
            BinOp::Gt => Some(Expr::Bool(a > b)),
            BinOp::Le => Some(Expr::Bool(a <= b)),
            BinOp::Ge => Some(Expr::Bool(a >= b)),
            _ => None,
        },
        (Expr::Float(a), Expr::Float(b)) => match op {
            BinOp::Add => Some(Expr::Float(a + b)),
            BinOp::Sub => Some(Expr::Float(a - b)),
            BinOp::Mul => Some(Expr::Float(a * b)),
            BinOp::Div => Some(Expr::Float(a / b)),
            BinOp::Mod => Some(Expr::Float(a % b)),
            BinOp::Eq => Some(Expr::Bool(a == b)),
            BinOp::Ne => Some(Expr::Bool(a != b)),
            BinOp::Lt => Some(Expr::Bool(a < b)),
            BinOp::Gt => Some(Expr::Bool(a > b)),
            BinOp::Le => Some(Expr::Bool(a <= b)),
            BinOp::Ge => Some(Expr::Bool(a >= b)),
            _ => None,
        },
        (Expr::Bool(a), Expr::Bool(b)) => match op {
            BinOp::Eq => Some(Expr::Bool(a == b)),
            BinOp::Ne => Some(Expr::Bool(a != b)),
            _ => None,
        },
        _ => None,
    }
}

/// Pure builtins over literal args fold to their result (§20 row 1).
/// Anything with side effects (print, shell, io) never folds.
fn fold_pure_call(name: &str, args: &[Expr]) -> Option<Expr> {
    let first = args.first()?;
    match name {
        "math.abs" => match first {
            Expr::Int(i) => Some(Expr::Int(i.abs())),
            Expr::Float(f) => Some(Expr::Float(f.abs())),
            _ => None,
        },
        "math.min" | "math.max" => {
            let mut nums: Vec<f64> = args
                .iter()
                .filter_map(|a| match a {
                    Expr::Int(i) => Some(*i as f64),
                    Expr::Float(f) => Some(*f),
                    _ => None,
                })
                .collect();
            if nums.is_empty() {
                return None;
            }
            if nums.iter().any(|f| f.is_nan()) {
                return None;
            }
            nums.sort_by(|a, b| a.partial_cmp(b).unwrap());
            if name == "math.min" {
                Some(Expr::Float(nums[0]))
            } else {
                Some(Expr::Float(nums[nums.len() - 1]))
            }
        }
        "math.sqrt" => match first {
            Expr::Int(i) => Some(Expr::Float((*i as f64).sqrt())),
            Expr::Float(f) => Some(Expr::Float(f.sqrt())),
            _ => None,
        },
        "math.floor" | "math.ceil" => match first {
            Expr::Int(_) => Some(first.clone()),
            Expr::Float(f) => {
                if name == "math.floor" {
                    Some(Expr::Int(f.floor() as i128))
                } else {
                    Some(Expr::Int(f.ceil() as i128))
                }
            }
            _ => None,
        },
        "len" => Some(match first {
            Expr::Str(parts) => {
                let s: String = parts
                    .iter()
                    .filter_map(|p| match p {
                        StrPart::Lit(l) => Some(l.as_str()),
                        _ => None,
                    })
                    .collect();
                Expr::Int(s.chars().count() as i128)
            }
            _ => return None,
        }),
        _ => None,
    }
}
