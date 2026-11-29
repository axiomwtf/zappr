//! Runtime values: the one kind of thing in Zappr is values (SPEC §7.4).
//! Types are values too.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::sync::{Arc, Condvar, Mutex};

/// Type representations — values in their own right.
#[derive(Debug, Clone, PartialEq)]
pub enum TypeRepr {
    Int,
    Float,
    /// `str` — the abstract string type; any UTF encoding satisfies it
    Str,
    /// `str8` — explicitly UTF-8-backed str
    Str8,
    /// `str16` — explicitly UTF-16-backed str
    Str16,
    /// `str32` — explicitly UTF-32-backed str
    Str32,
    Bool,
    Bytes,
    List(Box<TypeRepr>),
    Map(Box<TypeRepr>, Box<TypeRepr>),
    Tuple(Vec<TypeRepr>),
    /// named record type `(name: str, age: int)` — a named tuple
    Record {
        name: String,
        fields: Vec<(String, TypeRepr)>,
    },
    /// union — tuple of type values (§7.6)
    Union(Vec<TypeRepr>),
    /// function type (opaque for v1)
    Func,
    /// `(T, null)` optional pad
    Optional(Box<TypeRepr>),
    Ref(Box<TypeRepr>),
    Null,
    Any,
    Err,
    Poison,
    Channel(Box<TypeRepr>),
}

impl TypeRepr {
    pub fn name(&self) -> String {
        match self {
            TypeRepr::Int => "int".into(),
            TypeRepr::Float => "float".into(),
            TypeRepr::Str => "str".into(),
            TypeRepr::Str8 => "str8".into(),
            TypeRepr::Str16 => "str16".into(),
            TypeRepr::Str32 => "str32".into(),
            TypeRepr::Bool => "bool".into(),
            TypeRepr::Bytes => "bytes".into(),
            TypeRepr::List(t) => format!("List({})", t.name()),
            TypeRepr::Map(k, v) => format!("Map({}, {})", k.name(), v.name()),
            TypeRepr::Tuple(ts) => format!(
                "({})",
                ts.iter().map(|t| t.name()).collect::<Vec<_>>().join(", ")
            ),
            TypeRepr::Record { name, .. } => name.clone(),
            TypeRepr::Union(vs) => vs
                .iter()
                .map(|t| t.name())
                .collect::<Vec<_>>()
                .join(" | "),
            TypeRepr::Func => "fn".into(),
            TypeRepr::Optional(t) => format!("({}, null)", t.name()),
            TypeRepr::Ref(t) => format!("&{}", t.name()),
            TypeRepr::Null => "null".into(),
            TypeRepr::Any => "any".into(),
            TypeRepr::Err => "Err".into(),
            TypeRepr::Poison => "poison".into(),
            TypeRepr::Channel(t) => format!("channel({})", t.name()),
        }
    }
}

#[derive(Debug, Clone)]
pub enum Value {
    Int(i128),
    /// `int` grown past 128 bits (§7.1): arbitrary precision, promoted
    /// transparently when small-path arithmetic overflows
    BigInt(Arc<BigInt>),
    Float(f64),
    Str(Arc<Mutex<String>>),
    /// `&str` (§7.2): a zero-copy borrowed slice of an owned string —
    /// char-based start/len into the shared backing storage. Reads
    /// (display, len, compare) pass through; mutation is an error.
    StrSlice {
        s: Arc<Mutex<String>>,
        start: usize,
        len: usize,
    },
    /// `str16` — UTF-16 code units
    Str16(Arc<Mutex<Vec<u16>>>),
    /// `str32` — UTF-32 code points
    Str32(Arc<Mutex<Vec<u32>>>),
    Bool(bool),
    /// unnamed tuple — also serves as list element storage via List
    Tuple(Arc<Mutex<Vec<Value>>>),
    /// named record: ordered fields, `.name` and `.0` both work
    Record {
        ty: String,
        fields: Arc<Mutex<Vec<(String, Value)>>>,
    },
    List(Arc<Mutex<Vec<Value>>>),
    Map(Arc<Mutex<Vec<(Value, Value)>>>),
    Func(Arc<FuncVal>),
    /// a type used as a value: `!T = User`, `List(int)`
    Type(TypeRepr),
    Err(Arc<ErrVal>),
    /// poison values (§8.1, §9.3): wrongReturnType, missingArg, exclusiveAccess
    Poison {
        kind: PoisonKind,
        origin: String,
        expected: String,
        actual: String,
    },
    Channel(Arc<ChannelShared>),
    /// A weak handle to shared storage (§15): holds a downgrade of the
    /// referent's Arc, never keeps it alive. Scalars have no shared
    /// storage and are held strongly. Reading yields the (T, null) pad —
    /// an expired reference reads as the null side, never a dangling
    /// pointer.
    Weak(std::sync::Arc<WeakVal>),
    /// UI element — native renderer / DOM bridge share this value (§16)
    Ui(Arc<Mutex<crate::uiruntime::UiElement>>),
    Nothing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoisonKind {
    WrongReturnType,
    MissingArg,
    ExclusiveAccess,
}

impl PoisonKind {
    pub fn name(&self) -> &'static str {
        match self {
            PoisonKind::WrongReturnType => "wrongReturnType",
            PoisonKind::MissingArg => "missingArg",
            PoisonKind::ExclusiveAccess => "exclusiveAccess",
        }
    }
}

#[derive(Debug)]
pub struct ErrVal {
    pub msg: String,
    pub origin: String,
}

/// The storage a weak handle points at (§15). Shared, mutable values are
/// downgraded Arcs into the referent's own cell; scalars are held strongly
/// (no shared storage to expire).
#[derive(Clone, Debug)]
pub enum WeakVal {
    Strong(Value),
    Str(std::sync::Weak<Mutex<String>>),
    Tuple(std::sync::Weak<Mutex<Vec<Value>>>),
    Record(String, std::sync::Weak<Mutex<Vec<(String, Value)>>>),
    List(std::sync::Weak<Mutex<Vec<Value>>>),
    Map(std::sync::Weak<Mutex<Vec<(Value, Value)>>>),
    Func(std::sync::Weak<FuncVal>),
}

/// Build a weak handle to a value (§15): downgrade the referent's storage
/// Arc so the handle never keeps it alive.
pub fn weak_of(v: &Value) -> WeakVal {
    match v {
        Value::Str(s) => WeakVal::Str(Arc::downgrade(s)),
        Value::Tuple(t) => WeakVal::Tuple(Arc::downgrade(t)),
        Value::Record { ty, fields } => WeakVal::Record(ty.clone(), Arc::downgrade(fields)),
        Value::List(l) => WeakVal::List(Arc::downgrade(l)),
        Value::Map(m) => WeakVal::Map(Arc::downgrade(m)),
        Value::Func(f) => WeakVal::Func(Arc::downgrade(f)),
        other => WeakVal::Strong(other.clone()),
    }
}

impl WeakVal {
    /// Reading a weak yields the (T, null) pad (§15): a live referent
    /// upgrades to its value; an expired one reads as null.
    pub fn upgrade(&self) -> Option<Value> {
        match self {
            WeakVal::Strong(v) => Some(v.clone()),
            WeakVal::Str(w) => w.upgrade().map(Value::Str),
            WeakVal::Tuple(w) => w.upgrade().map(Value::Tuple),
            WeakVal::Record(ty, w) => {
                w.upgrade().map(|f| Value::Record {
                    ty: ty.clone(),
                    fields: f,
                })
            }
            WeakVal::List(w) => w.upgrade().map(Value::List),
            WeakVal::Map(w) => w.upgrade().map(Value::Map),
            WeakVal::Func(w) => w.upgrade().map(Value::Func),
        }
    }
}

/// Lexical environment: stack of scopes (innermost last).
pub type Env = Vec<Arc<Mutex<HashMap<String, Value>>>>;

#[derive(Debug)]
pub struct FuncVal {
    pub name: String,
    /// parameter names; body evaluated by the interpreter
    pub params: Vec<String>,
    /// function body AST index into program — stored as raw pointer-free id
    pub body_id: usize,
    /// captured environment for closures (scopes cloned at capture time)
    pub env: Env,
}

#[derive(Debug, Default)]
pub struct ChannelState {
    pub queue: VecDeque<Value>,
    pub closed: bool,
    /// optional capacity bound (0 = unbounded)
    pub cap: usize,
}

/// A channel's shared half: state plus the condvar both sides wait on (§14).
#[derive(Debug)]
pub struct ChannelShared {
    st: Mutex<ChannelState>,
    cv: Condvar,
}

impl ChannelShared {
    pub fn new(cap: usize) -> Self {
        ChannelShared {
            st: Mutex::new(ChannelState {
                queue: VecDeque::new(),
                closed: false,
                cap,
            }),
            cv: Condvar::new(),
        }
    }

    /// Blocking send (§14). Blocks while a bounded channel is full;
    /// errors if the channel is closed.
    pub fn send(&self, v: Value) -> Result<(), String> {
        let mut g = self.st.lock().unwrap();
        while g.cap > 0 && g.queue.len() >= g.cap && !g.closed {
            g = self.cv.wait(g).unwrap();
        }
        if g.closed {
            return Err("send on closed channel".into());
        }
        g.queue.push_back(v);
        drop(g);
        self.cv.notify_all();
        Ok(())
    }

    /// Blocking receive. Returns `None` only when the channel is closed
    /// and drained — the "drain until closed" rule (§14).
    pub fn recv(&self) -> Option<Value> {
        let mut g = self.st.lock().unwrap();
        loop {
            if let Some(v) = g.queue.pop_front() {
                drop(g);
                self.cv.notify_all();
                return Some(v);
            }
            if g.closed {
                return None;
            }
            g = self.cv.wait(g).unwrap();
        }
    }

    /// Close the channel: wakes every waiter; queued values stay receivable.
    pub fn close(&self) {
        let mut g = self.st.lock().unwrap();
        g.closed = true;
        drop(g);
        self.cv.notify_all();
    }
}

impl Value {
    /// `str` auto-picks the smallest UTF encoding by byte size:
    /// UTF-8 vs UTF-16*2 vs UTF-32*4, ties go to UTF-8.
    pub fn str(s: impl Into<String>) -> Value {
        let s = s.into();
        let u8len = s.len();
        let u16len = s.encode_utf16().count() * 2;
        let u32len = s.chars().count() * 4;
        if u16len < u8len && u16len <= u32len {
            Value::Str16(Arc::new(Mutex::new(s.encode_utf16().collect())))
        } else if u32len < u8len {
            Value::Str32(Arc::new(Mutex::new(
                s.chars().map(|c| c as u32).collect(),
            )))
        } else {
            Value::Str(Arc::new(Mutex::new(s)))
        }
    }

    /// `str8(...)` — force UTF-8 storage regardless of content.
    pub fn str8(s: impl Into<String>) -> Value {
        Value::Str(Arc::new(Mutex::new(s.into())))
    }

    /// `str16(...)` — encode to UTF-16 code units.
    pub fn str16(s: impl Into<String>) -> Value {
        Value::Str16(Arc::new(Mutex::new(
            s.into().encode_utf16().collect(),
        )))
    }

    /// `str32(...)` — encode to UTF-32 code points.
    pub fn str32(s: impl Into<String>) -> Value {
        Value::Str32(Arc::new(Mutex::new(
            s.into().chars().map(|c| c as u32).collect(),
        )))
    }

    /// Decode UTF-16 code units to a UTF-8 String (surrogate pairs joined,
    /// lone surrogates become U+FFFD).
    pub fn decode_utf16(units: &[u16]) -> String {
        let mut out = String::new();
        let mut i = 0;
        while i < units.len() {
            let u = units[i];
            if (0xD800..0xDC00).contains(&u)
                && i + 1 < units.len()
                && (0xDC00..0xE000).contains(&units[i + 1])
            {
                let cp = 0x10000 + (((u as u32 - 0xD800) << 10) | (units[i + 1] as u32 - 0xDC00));
                out.push(char::from_u32(cp).unwrap_or('\u{FFFD}'));
                i += 2;
            } else {
                out.push(char::from_u32(u as u32).unwrap_or('\u{FFFD}'));
                i += 1;
            }
        }
        out
    }

    /// Decode UTF-32 code points to a UTF-8 String (invalid scalars become
    /// U+FFFD).
    pub fn decode_utf32(units: &[u32]) -> String {
        units
            .iter()
            .map(|&u| char::from_u32(u).unwrap_or('\u{FFFD}'))
            .collect()
    }

    /// Read a borrowed `&str` slice's content (§7.2). A slice whose
    /// backing storage shrank below its window clamps to what remains —
    /// reads never panic. None on non-slice values.
    pub fn str_view(&self) -> Option<String> {
        if let Value::StrSlice { s, start, len } = self {
            let g = s.lock().unwrap();
            let chars: Vec<char> = g.chars().collect();
            let st = (*start).min(chars.len());
            let en = (*start + *len).min(chars.len());
            Some(chars[st..en].iter().collect())
        } else {
            None
        }
    }

    /// Read-through content as String — owned strings copy, `&str`
    /// slices read their window (§7.2).
    pub fn as_str_view(&self) -> String {
        self.str_view().unwrap_or_else(|| self.display())
    }

    /// An owned str (any UTF encoding) or a borrowed &str slice (§7.2).
    pub fn is_str_like(&self) -> bool {
        matches!(
            self,
            Value::Str(_) | Value::StrSlice { .. } | Value::Str16(_) | Value::Str32(_)
        )
    }

    pub fn truthy(&self) -> bool {
        match self {
            Value::Bool(b) => *b,
            Value::Int(i) => *i != 0,
            Value::BigInt(b) => !b.is_zero(),
            Value::Float(f) => *f != 0.0,
            Value::Str(s) => !s.lock().unwrap().is_empty(),
            Value::Str16(s) => !s.lock().unwrap().is_empty(),
            Value::Str32(s) => !s.lock().unwrap().is_empty(),
            Value::StrSlice { .. } => self.str_view().map(|t| !t.is_empty()).unwrap_or(false),
            Value::List(l) => !l.lock().unwrap().is_empty(),
            Value::Map(m) => !m.lock().unwrap().is_empty(),
            Value::Tuple(t) => !t.lock().unwrap().is_empty(),
            Value::Record { fields, .. } => !fields.lock().unwrap().is_empty(),
            Value::Nothing => false,
            Value::Type(_) => true,
            Value::Func(_) => true,
            Value::Channel(_) => true,
            Value::Ui(_) => true,
            Value::Err(_) => false,
            Value::Poison { .. } => false,
            Value::Weak(_) => true,
        }
    }

    pub fn type_repr(&self) -> TypeRepr {
        match self {
            Value::Int(_) | Value::BigInt(_) => TypeRepr::Int,
            Value::Float(_) => TypeRepr::Float,
            Value::Str(_) | Value::Str16(_) | Value::Str32(_) => TypeRepr::Str,
            Value::StrSlice { .. } => TypeRepr::Ref(Box::new(TypeRepr::Str)),
            Value::Bool(_) => TypeRepr::Bool,
            Value::Tuple(t) => TypeRepr::Tuple(
                // homogeneous unknown — element types aren't tracked; Any per slot
                vec![TypeRepr::Any; t.lock().unwrap().len()],
            ),
            Value::Record { ty, fields } => TypeRepr::Record {
                name: ty.clone(),
                fields: fields
                    .lock().unwrap()
                    .iter()
                    .map(|(n, v)| (n.clone(), v.type_repr()))
                    .collect(),
            },
            Value::List(_) => TypeRepr::List(Box::new(TypeRepr::Any)),
            Value::Map(_) => TypeRepr::Map(Box::new(TypeRepr::Any), Box::new(TypeRepr::Any)),
            Value::Func(_) => TypeRepr::Func,
            Value::Type(t) => t.clone(),
            Value::Err(_) => TypeRepr::Err,
            Value::Poison { .. } => TypeRepr::Poison,
            Value::Channel(_) => TypeRepr::Channel(Box::new(TypeRepr::Any)),
            Value::Ui(_) => TypeRepr::Any,
            Value::Weak(w) => match w.upgrade() {
                Some(v) => v.type_repr(),
                None => TypeRepr::Null,
            },
            Value::Nothing => TypeRepr::Any,
        }
    }

    /// autoNull (§7.5): padding is automatic — the null side of the pad
    /// satisfies any expected type, so a plain `(T)` annotation accepts a
    /// null; `(T)` and `(T, null)` are interchangeable; access
    /// auto-unwraps separately.
    pub fn satisfies_autonull(&self, expected: &TypeRepr) -> bool {
        if matches!(self, Value::Nothing) {
            return true;
        }
        if let (Value::Tuple(t), TypeRepr::Tuple(ts)) = (self, expected) {
            let t = t.lock().unwrap();
            if t.len() != ts.len() {
                // one side carries the implied null pad slot
                let pad_expected = ts.len() == t.len() + 1
                    && matches!(ts.last(), Some(TypeRepr::Null));
                let pad_value =
                    t.len() == ts.len() + 1 && matches!(t.last(), Some(Value::Nothing));
                if pad_expected || pad_value {
                    let n = t.len().min(ts.len());
                    return t[..n]
                        .iter()
                        .zip(ts[..n].iter())
                        .all(|(v, ty)| v.satisfies(ty) || matches!(ty, TypeRepr::Any));
                }
                return false;
            }
        }
        self.satisfies(expected)
    }

    /// Does this value satisfy the expected type? Used by `.fnType` and `as` casts.
    pub fn satisfies(&self, expected: &TypeRepr) -> bool {        match expected {
            TypeRepr::Any => true,
            TypeRepr::Null => matches!(self, Value::Nothing),
            TypeRepr::Int => matches!(self, Value::Int(_) | Value::BigInt(_)),
            TypeRepr::Float => matches!(self, Value::Float(_) | Value::Int(_)),
            TypeRepr::Str => matches!(
                self,
                Value::Str(_) | Value::StrSlice { .. } | Value::Str16(_) | Value::Str32(_)
            ),
            TypeRepr::Str8 => matches!(self, Value::Str(_) | Value::StrSlice { .. }),
            TypeRepr::Str16 => matches!(self, Value::Str16(_)),
            TypeRepr::Str32 => matches!(self, Value::Str32(_)),
            TypeRepr::Bool => matches!(self, Value::Bool(_)),
            TypeRepr::Bytes => false,
            TypeRepr::Func => matches!(self, Value::Func(_)),
            TypeRepr::Err => matches!(self, Value::Err(_)),
            TypeRepr::Poison => matches!(self, Value::Poison { .. }),
            TypeRepr::List(inner) => match self {
                Value::List(l) => l
                    .lock().unwrap()
                    .iter()
                    .all(|v| v.satisfies(inner) || matches!(inner.as_ref(), TypeRepr::Any)),
                _ => false,
            },
            TypeRepr::Map(k, v) => match self {
                Value::Map(m) => m.lock().unwrap().iter().all(|(mk, mv)| {
                    mk.satisfies(k) && mv.satisfies(v)
                }),
                _ => false,
            },
            TypeRepr::Tuple(ts) => match self {
                Value::Tuple(t) => {
                    let t = t.lock().unwrap();
                    t.len() == ts.len()
                        && t.iter()
                            .zip(ts.iter())
                            .all(|(v, ty)| v.satisfies(ty) || matches!(ty, TypeRepr::Any))
                }
                Value::Record { fields, .. } => {
                    let f = fields.lock().unwrap();
                    f.len() == ts.len()
                        && f.iter()
                            .zip(ts.iter())
                            .all(|((_, v), ty)| v.satisfies(ty) || matches!(ty, TypeRepr::Any))
                }
                _ => false,
            },
            TypeRepr::Record { name, fields } => match self {
                Value::Record { ty, fields: f } => {
                    ty == name
                        && f.lock().unwrap().len() == fields.len()
                        && f.lock().unwrap()
                            .iter()
                            .zip(fields.iter())
                            .all(|((_, v), (_, fty))| {
                                v.satisfies(fty) || matches!(fty, TypeRepr::Any)
                            })
                }
                // anonymous record with same shape also satisfies (structural)
                _ => false,
            },
            TypeRepr::Union(vs) => vs.iter().any(|t| self.satisfies(t)),
            TypeRepr::Optional(inner) => {
                matches!(self, Value::Nothing) || self.satisfies(inner)
            }
            // &str is its own type (§7.2): only a borrowed slice satisfies
            // it — an owned str must be borrowed explicitly
            TypeRepr::Ref(inner) => {
                matches!(self, Value::StrSlice { .. }) && inner.name() == "str"
            }
            TypeRepr::Channel(_) => matches!(self, Value::Channel(_)),
        }
    }

    pub fn display(&self) -> String {
        match self {
            Value::Int(i) => i.to_string(),
            Value::BigInt(b) => b.to_string_dec(),
            Value::Float(f) => {
                if f.fract() == 0.0 {
                    format!("{f:.1}")
                } else {
                    format!("{f}")
                }
            }
            Value::Str(s) => s.lock().unwrap().clone(),
            Value::Str16(s) => Self::decode_utf16(&s.lock().unwrap()),
            Value::Str32(s) => Self::decode_utf32(&s.lock().unwrap()),
            Value::StrSlice { .. } => self.as_str_view(),
            Value::Bool(b) => b.to_string(),
            Value::Tuple(t) => {
                let inner = t
                    .lock().unwrap()
                    .iter()
                    .map(|v| v.display())
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("({inner})")
            }
            Value::Record { ty, fields } => {
                let inner = fields
                    .lock().unwrap()
                    .iter()
                    .map(|(n, v)| format!("{n}: {}", v.display()))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("{ty}({inner})")
            }
            Value::List(l) => {
                let inner = l
                    .lock().unwrap()
                    .iter()
                    .map(|v| v.display())
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("[{inner}]")
            }
            Value::Map(m) => {
                let inner = m
                    .lock().unwrap()
                    .iter()
                    .map(|(k, v)| format!("{}: {}", k.display(), v.display()))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("{{{inner}}}")
            }
            Value::Func(f) => format!("<fn {}>", f.name),
            Value::Type(t) => t.name(),
            Value::Err(e) => {
                if e.origin.is_empty() || e.origin == "Err" {
                    format!("Err({})", e.msg)
                } else {
                    format!("Err({} — origin: {})", e.msg, e.origin)
                }
            }
            Value::Poison {
                kind,
                origin,
                expected,
                actual,
            } => format!(
                "{kind}(expected {expected}, got {actual}, at {origin})",
                kind = kind.name(),
            ),
            Value::Channel(_) => "<channel>".into(),
            Value::Ui(el) => format!("<ui.{}>", el.lock().unwrap().kind),
            Value::Weak(w) => match w.upgrade() {
                Some(v) => v.display(),
                None => "null".into(),
            },
            Value::Nothing => "null".into(),
        }
    }

    /// Poison check: accessing a poison as data fails loudly (§8.1, §9.3).
    pub fn ensure_not_poison(&self, use_site: &str) -> Result<(), String> {
        if let Value::Poison {
            kind,
            origin,
            expected,
            actual,
        } = self
        {
            return Err(format!(
                "{kind}: poisoned value used at {use_site} — expected {expected}, got {actual}, origin {origin}",
                kind = kind.name(),
            ));
        }
        Ok(())
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.display())
    }
}

/// Loose equality for `==`/`!=`.
pub fn values_equal(a: &Value, b: &Value) -> bool {
    // a weak reads as the (T, null) pad (§15): compare upgraded, an
    // expired weak equals only null
    match (a, b) {
        (Value::Weak(x), other) => match x.upgrade() {
            Some(v) => values_equal(&v, other),
            None => matches!(other, Value::Nothing),
        },
        (_, Value::Weak(y)) => match y.upgrade() {
            Some(v) => values_equal(a, &v),
            None => matches!(a, Value::Nothing),
        },
        (Value::Int(x), Value::Int(y)) => x == y,
        (Value::BigInt(x), Value::BigInt(y)) => x.cmp(y) == std::cmp::Ordering::Equal,
        (Value::Int(x), Value::BigInt(y)) | (Value::BigInt(y), Value::Int(x)) => {
            y.to_i128() == Some(*x)
        }
        (Value::Int(x), Value::Float(y)) | (Value::Float(y), Value::Int(x)) => {
            (*x as f64) == *y
        }
        (Value::BigInt(x), Value::Float(y)) | (Value::Float(y), Value::BigInt(x)) => {
            x.as_f64() == *y
        }
        (Value::Float(x), Value::Float(y)) => x == y,
        (Value::Str(x), Value::Str(y)) => *x.lock().unwrap() == *y.lock().unwrap(),
        (Value::Str16(x), Value::Str16(y)) => *x.lock().unwrap() == *y.lock().unwrap(),
        (Value::Str32(x), Value::Str32(y)) => *x.lock().unwrap() == *y.lock().unwrap(),
        (a, b) if a.is_str_like() && b.is_str_like() => a.as_str_view() == b.as_str_view(),
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Nothing, Value::Nothing) => true,
        (Value::Type(x), Value::Type(y)) => x == y,
        (Value::Tuple(x), Value::Tuple(y)) => {
            let (x, y) = (x.lock().unwrap(), y.lock().unwrap());
            x.len() == y.len() && x.iter().zip(y.iter()).all(|(a, b)| values_equal(a, b))
        }
        (Value::List(x), Value::List(y)) => {
            let (x, y) = (x.lock().unwrap(), y.lock().unwrap());
            x.len() == y.len() && x.iter().zip(y.iter()).all(|(a, b)| values_equal(a, b))
        }
        (Value::Record { ty: tx, fields: x }, Value::Record { ty: ty2, fields: y }) => {
            tx == ty2
                && {
                    let (x, y) = (x.lock().unwrap(), y.lock().unwrap());
                    x.len() == y.len()
                        && x.iter().zip(y.iter()).all(|((nx, a), (ny, b))| {
                            nx == ny && values_equal(a, b)
                        })
                }
        }
        (Value::Err(x), Value::Err(y)) => x.msg == y.msg,
        _ => false,
    }
}

/// Numeric coercion for arithmetic: int+float → float.
pub fn as_num(v: &Value) -> Option<Num> {
    match v {
        Value::Int(i) => Some(Num::Int(*i)),
        Value::BigInt(b) => Some(Num::Big(b.clone())),
        Value::Float(f) => Some(Num::Float(*f)),
        _ => None,
    }
}

#[derive(Debug, Clone)]
pub enum Num {
    Int(i128),
    Big(Arc<BigInt>),
    Float(f64),
}

impl Num {
    /// Num back into a runtime value — the growable-int side of `as_num`.
    pub fn to_value(self) -> Value {
        match self {
            Num::Int(i) => Value::Int(i),
            Num::Big(b) => Value::BigInt(b),
            Num::Float(f) => Value::Float(f),
        }
    }

    pub fn as_f64(&self) -> f64 {
        match self {
            Num::Int(i) => *i as f64,
            Num::Big(b) => b.as_f64(),
            Num::Float(f) => *f,
        }
    }

    pub fn is_int(&self) -> bool {
        matches!(self, Num::Int(_) | Num::Big(_))
    }

    /// §7.1 growable int arithmetic: small path until i128 overflows,
    /// then a heap bigint. Never overflows, never wraps.
    pub fn add(self, other: Num) -> Num {
        match (self, other) {
            (Num::Int(a), Num::Int(b)) => match a.checked_add(b) {
                Some(v) => Num::Int(v),
                None => Num::Big(Arc::new(BigInt::from(a).add(&BigInt::from(b)))),
            },
            (Num::Big(a), Num::Big(b)) => Num::Big(Arc::new(a.add(&b))),
            (Num::Big(a), Num::Int(b)) | (Num::Int(b), Num::Big(a)) => {
                Num::Big(Arc::new(a.add(&BigInt::from(b))))
            }
            (a, b) => Num::Float(a.as_f64() + b.as_f64()),
        }
    }

    pub fn sub(self, other: Num) -> Num {
        match (self, other) {
            (Num::Int(a), Num::Int(b)) => match a.checked_sub(b) {
                Some(v) => Num::Int(v),
                None => Num::Big(Arc::new(BigInt::from(a).sub(&BigInt::from(b)))),
            },
            (Num::Big(a), Num::Big(b)) => Num::Big(Arc::new(a.sub(&b))),
            (Num::Big(a), Num::Int(b)) => Num::Big(Arc::new(a.sub(&BigInt::from(b)))),
            (Num::Int(b), Num::Big(a)) => Num::Big(Arc::new(BigInt::from(b).sub(&a))),
            (a, b) => Num::Float(a.as_f64() - b.as_f64()),
        }
    }

    pub fn mul(self, other: Num) -> Num {
        match (self, other) {
            (Num::Int(a), Num::Int(b)) => match a.checked_mul(b) {
                Some(v) => Num::Int(v),
                None => Num::Big(Arc::new(BigInt::from(a).mul(&BigInt::from(b)))),
            },
            (Num::Big(a), Num::Big(b)) => Num::Big(Arc::new(a.mul(&b))),
            (Num::Big(a), Num::Int(b)) | (Num::Int(b), Num::Big(a)) => {
                Num::Big(Arc::new(a.mul(&BigInt::from(b))))
            }
            (a, b) => Num::Float(a.as_f64() * b.as_f64()),
        }
    }

    /// None = division by zero (the caller reports it).
    pub fn div(self, other: Num) -> Option<Num> {
        match (self, other) {
            (Num::Int(a), Num::Int(b)) => {
                if b == 0 {
                    return None;
                }
                match a.checked_div(b) {
                    Some(v) => Some(Num::Int(v)),
                    None => Some(Num::Big(Arc::new(BigInt::from(a).div(&BigInt::from(b))?))),
                }
            }
            (Num::Big(a), Num::Big(b)) => Some(Num::Big(Arc::new(a.div(&b)?))),
            (Num::Big(a), Num::Int(b)) => Some(Num::Big(Arc::new(a.div(&BigInt::from(b))?))),
            (Num::Int(a), Num::Big(b)) => Some(Num::Big(Arc::new(BigInt::from(a).div(&b)?))),
            (a, b) => {
                let x = b.as_f64();
                if x == 0.0 {
                    return None;
                }
                Some(Num::Float(a.as_f64() / x))
            }
        }
    }

    /// None = modulo by zero.
    pub fn rem(self, other: Num) -> Option<Num> {
        match (self, other) {
            (Num::Int(a), Num::Int(b)) => {
                if b == 0 {
                    return None;
                }
                Some(Num::Int(a % b))
            }
            (Num::Big(a), Num::Big(b)) => Some(Num::Big(Arc::new(a.rem(&b)?))),
            (Num::Big(a), Num::Int(b)) => Some(Num::Big(Arc::new(a.rem(&BigInt::from(b))?))),
            (Num::Int(a), Num::Big(b)) => Some(Num::Big(Arc::new(BigInt::from(a).rem(&b)?))),
            (a, b) => {
                let x = b.as_f64();
                if x == 0.0 {
                    return None;
                }
                Some(Num::Float(a.as_f64() % x))
            }
        }
    }

    /// Three-way compare across int/big/float.
    pub fn cmp_num(&self, other: &Num) -> Option<std::cmp::Ordering> {
        match (self, other) {
            (Num::Int(a), Num::Int(b)) => Some(a.cmp(b)),
            (Num::Big(a), Num::Big(b)) => Some(a.cmp(b)),
            (Num::Big(a), Num::Int(b)) => Some(a.cmp(&BigInt::from(*b))),
            (Num::Int(a), Num::Big(b)) => Some(BigInt::from(*a).cmp(&b)),
            _ => self
                .as_f64()
                .partial_cmp(&other.as_f64())
                .filter(|_| !(matches!(self, Num::Float(f) if f.is_nan()) || matches!(other, Num::Float(f) if f.is_nan()))),
        }
    }
}

// ---------- arbitrary-precision integer (§7.1 growable int) ----------

/// Sign-magnitude bigint, u32 limbs little-endian, no trailing zero limbs.
#[derive(Debug, Clone)]
pub struct BigInt {
    neg: bool,
    mag: Vec<u32>,
}

impl BigInt {
    pub fn from_i128(v: i128) -> BigInt {
        if v == 0 {
            return BigInt { neg: false, mag: vec![] };
        }
        let neg = v < 0;
        let u = v.unsigned_abs();
        let mut mag = vec![
            u as u32,
            (u >> 32) as u32,
            (u >> 64) as u32,
            (u >> 96) as u32,
        ];
        while mag.last() == Some(&0) {
            mag.pop();
        }
        BigInt { neg, mag }
    }

    /// Decimal parse, full precision — a literal too big for i128 still
    /// lands exactly (§7.1).
    pub fn from_dec(s: &str) -> Option<BigInt> {
        let (neg, digits) = match s.strip_prefix('-') {
            Some(r) => (true, r),
            None => (false, s.strip_prefix('+').unwrap_or(s)),
        };
        if digits.is_empty() || !digits.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        let mut mag: Vec<u32> = vec![];
        for chunk in digits.as_bytes().chunks(9) {
            // multiply by 10^k and add the chunk — base 1e9 limbs
            let mut m: u64 = 0;
            for &c in chunk {
                m = m * 10 + (c - b'0') as u64;
            }
            let scale = 10u64.pow(chunk.len() as u32);
            // mag = mag * scale + m
            let mut carry: u64 = m;
            for limb in mag.iter_mut() {
                let prod = (*limb as u64) * scale + carry;
                *limb = prod as u32;
                carry = prod >> 32;
            }
            while carry > 0 {
                mag.push(carry as u32);
                carry >>= 32;
            }
        }
        while mag.last() == Some(&0) {
            mag.pop();
        }
        if mag.is_empty() {
            return Some(BigInt { neg: false, mag });
        }
        Some(BigInt { neg: neg && !mag.is_empty(), mag })
    }

    pub fn is_zero(&self) -> bool {
        self.mag.is_empty()
    }

    pub fn abs(&self) -> BigInt {
        BigInt {
            neg: false,
            mag: self.mag.clone(),
        }
    }

    pub fn to_i128(&self) -> Option<i128> {
        if self.mag.len() > 4 {
            return None;
        }
        let mut u: u128 = 0;
        for (i, limb) in self.mag.iter().enumerate() {
            u |= (*limb as u128) << (32 * i);
        }
        if self.neg {
            if u > (i128::MAX as u128) + 1 {
                return None;
            }
            Some((u as i128).wrapping_neg())
        } else {
            if u > i128::MAX as u128 {
                return None;
            }
            Some(u as i128)
        }
    }

    /// Approximate f64 — top 53 bits of the magnitude.
    pub fn as_f64(&self) -> f64 {
        if self.mag.is_empty() {
            return 0.0;
        }
        let top = *self.mag.last().unwrap() as f64;
        let shift = (self.mag.len() - 1) as i32 * 32;
        let mut v = top * 2f64.powi(shift);
        if self.mag.len() >= 2 {
            v += (self.mag[self.mag.len() - 2] as f64) * 2f64.powi(shift - 32);
        }
        if self.neg {
            -v
        } else {
            v
        }
    }

    pub fn to_string_dec(&self) -> String {
        if self.mag.is_empty() {
            return "0".into();
        }
        // repeated division by 1e9, base-1e9 decimal limbs
        let mut limbs = self.mag.clone();
        let mut parts: Vec<u64> = Vec::new();
        while !limbs.is_empty() {
            let mut rem: u64 = 0;
            for limb in limbs.iter_mut().rev() {
                let cur = (rem << 32) | (*limb as u64);
                *limb = (cur / 1_000_000_000) as u32;
                rem = cur % 1_000_000_000;
            }
            while limbs.last() == Some(&0) {
                limbs.pop();
            }
            parts.push(rem);
        }
        let mut s = String::new();
        if self.neg {
            s.push('-');
        }
        s.push_str(&parts.pop().unwrap().to_string());
        while let Some(p) = parts.pop() {
            s.push_str(&format!("{p:09}"));
        }
        s
    }

    fn cmp_mag(a: &[u32], b: &[u32]) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        if a.len() != b.len() {
            return a.len().cmp(&b.len());
        }
        for i in (0..a.len()).rev() {
            if a[i] != b[i] {
                return a[i].cmp(&b[i]);
            }
        }
        Ordering::Equal
    }

    fn add_mag(a: &[u32], b: &[u32]) -> Vec<u32> {
        let (long, short) = if a.len() >= b.len() { (a, b) } else { (b, a) };
        let mut out = Vec::with_capacity(long.len() + 1);
        let mut carry: u64 = 0;
        for i in 0..long.len() {
            let s = long[i] as u64 + short.get(i).copied().unwrap_or(0) as u64 + carry;
            out.push(s as u32);
            carry = s >> 32;
        }
        if carry > 0 {
            out.push(carry as u32);
        }
        out
    }

    /// a - b, requires |a| >= |b|
    fn sub_mag(a: &[u32], b: &[u32]) -> Vec<u32> {
        let mut out = Vec::with_capacity(a.len());
        let mut borrow: i64 = 0;
        for i in 0..a.len() {
            let mut cur = a[i] as i64 - b.get(i).copied().unwrap_or(0) as i64 - borrow;
            if cur < 0 {
                cur += 1 << 32;
                borrow = 1;
            } else {
                borrow = 0;
            }
            out.push(cur as u32);
        }
        while out.last() == Some(&0) {
            out.pop();
        }
        out
    }

    fn norm(neg: bool, mut mag: Vec<u32>) -> BigInt {
        while mag.last() == Some(&0) {
            mag.pop();
        }
        BigInt {
            neg: neg && !mag.is_empty(),
            mag,
        }
    }

    pub fn add(&self, other: &BigInt) -> BigInt {
        if self.neg == other.neg {
            BigInt::norm(self.neg, BigInt::add_mag(&self.mag, &other.mag))
        } else {
            match BigInt::cmp_mag(&self.mag, &other.mag) {
                std::cmp::Ordering::Equal => BigInt { neg: false, mag: vec![] },
                std::cmp::Ordering::Greater => BigInt::norm(self.neg, BigInt::sub_mag(&self.mag, &other.mag)),
                std::cmp::Ordering::Less => BigInt::norm(other.neg, BigInt::sub_mag(&other.mag, &self.mag)),
            }
        }
    }

    pub fn sub(&self, other: &BigInt) -> BigInt {
        self.add(&other.negated())
    }

    pub fn negated(&self) -> BigInt {
        BigInt {
            neg: !self.neg,
            mag: self.mag.clone(),
        }
    }

    pub fn mul(&self, other: &BigInt) -> BigInt {
        if self.is_zero() || other.is_zero() {
            return BigInt { neg: false, mag: vec![] };
        }
        let mut out = vec![0u32; self.mag.len() + other.mag.len()];
        for (i, &a) in self.mag.iter().enumerate() {
            let mut carry: u64 = 0;
            for (j, &b) in other.mag.iter().enumerate() {
                let cur = out[i + j] as u64 + a as u64 * b as u64 + carry;
                out[i + j] = cur as u32;
                carry = cur >> 32;
            }
            let mut k = i + other.mag.len();
            while carry > 0 {
                let cur = out[k] as u64 + carry;
                out[k] = cur as u32;
                carry = cur >> 32;
                k += 1;
            }
        }
        BigInt::norm(self.neg != other.neg, out)
    }

    /// truncating division (matches i128 `/`); None = divide by zero
    pub fn div(&self, other: &BigInt) -> Option<BigInt> {
        let (q, _) = self.divmod(other)?;
        Some(q)
    }

    /// remainder with the dividend's sign (matches i128 `%`); None = /0
    pub fn rem(&self, other: &BigInt) -> Option<BigInt> {
        let (_, r) = self.divmod(other)?;
        Some(r)
    }

    fn divmod(&self, other: &BigInt) -> Option<(BigInt, BigInt)> {
        if other.is_zero() {
            return None;
        }
        if BigInt::cmp_mag(&self.mag, &other.mag) == std::cmp::Ordering::Less {
            return Some((
                BigInt { neg: false, mag: vec![] },
                self.clone(),
            ));
        }
        // binary long division
        let mut q = vec![0u32; self.mag.len()];
        let mut rem: Vec<u32> = vec![];
        let total_bits = self.mag.len() * 32;
        for bit in (0..total_bits).rev() {
            // rem = rem << 1 | self_bit
            BigInt::shl1(&mut rem);
            if (self.mag[bit / 32] >> (bit % 32)) & 1 == 1 {
                if rem.is_empty() {
                    rem.push(1);
                } else {
                    rem[0] |= 1;
                }
            }
            if BigInt::cmp_mag(&rem, &other.mag) != std::cmp::Ordering::Less {
                rem = BigInt::sub_mag(&rem, &other.mag);
                q[bit / 32] |= 1 << (bit % 32);
            }
        }
        Some((
            BigInt::norm(self.neg != other.neg, q),
            BigInt::norm(self.neg, rem),
        ))
    }

    fn shl1(v: &mut Vec<u32>) {
        let mut carry = 0u32;
        for limb in v.iter_mut() {
            let nc = *limb >> 31;
            *limb = (*limb << 1) | carry;
            carry = nc;
        }
        if carry > 0 {
            v.push(carry);
        }
    }

    pub fn cmp(&self, other: &BigInt) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        match (self.neg, other.neg) {
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
            (false, false) => BigInt::cmp_mag(&self.mag, &other.mag),
            (true, true) => BigInt::cmp_mag(&other.mag, &self.mag),
        }
    }

    /// Two's-complement truncate to a fixed width — `as u8` on 300 is 44,
    /// `as i8` on 200 is -56 (§7.1: a cast truncates because you said so).
    pub fn trunc_to_width(&self, bits: u32, signed: bool) -> i128 {
        let full = (bits / 32) as usize;
        let lo = (bits % 32) as usize;
        let mut mag: Vec<u32> = self.mag.iter().take(full).cloned().collect();
        if lo > 0 {
            let mask = (1u32 << lo) - 1;
            if let Some(&l) = self.mag.get(full) {
                mag.push(l & mask);
            }
        }
        let mut u: u128 = 0;
        for (i, limb) in mag.iter().enumerate() {
            u |= (*limb as u128) << (32 * i);
        }
        if signed {
            let half = 1u128 << (bits - 1);
            if u >= half {
                (u as i128) - (1i128 << bits)
            } else {
                u as i128
            }
        } else {
            u as i128
        }
    }
}

impl From<i128> for BigInt {
    fn from(v: i128) -> BigInt {
        BigInt::from_i128(v)
    }
}

/// Parse a decimal int literal at full precision: i128 fast path, bigint
/// promotion for absurd bounds (§7.1 — slow, never wrong).
pub fn int_from_dec(s: &str) -> Num {
    match s.parse::<i128>() {
        Ok(v) => Num::Int(v),
        Err(_) => match BigInt::from_dec(s) {
            Some(b) => Num::Big(Arc::new(b)),
            None => Num::Int(0),
        },
    }
}

// §14: values cross task boundaries — the heap must be Send + Sync.
const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Value>();
    assert_send_sync::<Env>();
    assert_send_sync::<FuncVal>();
};

/// Deep structural copy (§19.2): fresh Arcs for Str, Tuple, Record, List
/// and Map; shared-by-design values (Func, Channel, Ui, Weak, Type, Err,
/// Poison) clone their handle. Scalars copy. Used to hand zap code a
/// private `val:` tree outside a custom zap CLI.
pub fn deep_copy(v: &Value) -> Value {
    match v {
        Value::Str(s) => Value::Str(Arc::new(Mutex::new(s.lock().unwrap().clone()))),
        Value::Str16(s) => Value::Str16(Arc::new(Mutex::new(s.lock().unwrap().clone()))),
        Value::Str32(s) => Value::Str32(Arc::new(Mutex::new(s.lock().unwrap().clone()))),
        // a &str slice is a borrow — its handle shares the backing string
        Value::StrSlice { .. } => v.clone(),
        Value::Tuple(t) => Value::Tuple(Arc::new(Mutex::new(
            t.lock().unwrap().iter().map(deep_copy).collect(),
        ))),
        Value::Record { ty, fields } => Value::Record {
            ty: ty.clone(),
            fields: Arc::new(Mutex::new(
                fields
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|(k, val)| (k.clone(), deep_copy(val)))
                    .collect(),
            )),
        },
        Value::List(l) => Value::List(Arc::new(Mutex::new(
            l.lock().unwrap().iter().map(deep_copy).collect(),
        ))),
        Value::Map(m) => Value::Map(Arc::new(Mutex::new(
            m.lock()
                .unwrap()
                .iter()
                .map(|(k, val)| (deep_copy(k), deep_copy(val)))
                .collect(),
        ))),
        other => other.clone(),
    }
}
