//! C ABI runtime functions for the JIT backend.
//!
//! These functions bridge between NaN-boxed u64 values (used by JIT'd code)
//! and the Interpreter's `Value` type.
//!
//! They are registered as symbols with the JIT backend before compilation,
//! so JIT'd code can call them directly.

use crate::runtime::Interpreter;
use crate::runtime::Value;
use std::rc::Rc;
use std::sync::{Mutex, OnceLock};

// ─── Global Interpreter Access ──────────────────────────────────────────────

static JIT_INTERP: OnceLock<Mutex<usize>> = OnceLock::new();

/// Initialize the JIT runtime with an interpreter.
/// Called before JIT compilation and execution.
pub fn init(interp: Interpreter) {
    let ptr = Box::into_raw(Box::new(interp)) as usize;
    JIT_INTERP.set(Mutex::new(ptr)).ok();
}

/// Run a closure with access to the interpreter.
fn with_interp<F, R>(f: F) -> R
where
    F: FnOnce(&mut Interpreter) -> R,
{
    let guard = JIT_INTERP
        .get()
        .expect("JIT interpreter not initialized")
        .lock()
        .expect("JIT interpreter lock");
    let interp = unsafe { &mut *(*guard as *mut Interpreter) };
    f(interp)
}

// ─── Value Encoding/Decoding ────────────────────────────────────────────────

pub const TAG_UNIT: u64 = 0x7F00_0000_0000_0000;
pub const TAG_FALSE: u64 = 0x7F01_0000_0000_0000;
pub const TAG_TRUE: u64 = 0x7F02_0000_0000_0000;
pub const TAG_PATTERN: u64 = 0x7F00_0000_0000_0000;
pub const PTR_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;

const TAG_KIND_UNIT: u64 = 0x0000_0000_0000_0000;
const TAG_KIND_BOOL_FALSE: u64 = 0x0001_0000_0000_0000;
const TAG_KIND_BOOL_TRUE: u64 = 0x0002_0000_0000_0000;
const TAG_KIND_STRING: u64 = 0x0003_0000_0000_0000;
const TAG_KIND_LIST: u64 = 0x0004_0000_0000_0000;
const TAG_KIND_OK: u64 = 0x0008_0000_0000_0000;
const TAG_KIND_ERR: u64 = 0x0009_0000_0000_0000;
/// any other `Value` (a `form` record, a `choose` variant, a closure) carried whole as a boxed `Value`, so it survives a trip
/// through JIT code into a builtin and back instead of turning into unit
const TAG_KIND_BOXED: u64 = 0x000A_0000_0000_0000;

#[inline]
fn is_number(val: u64) -> bool {
    (val >> 56) != 0x7F
}

#[inline]
fn tag_kind(val: u64) -> u64 {
    val & 0x00FF_0000_0000_0000
}

#[inline]
fn decode_ptr(val: u64) -> *const u8 {
    (val & PTR_MASK) as *const u8
}

/// Borrow an encoded string's text without decoding (decode_value clones it); None for
/// anything that isn't a string.
#[inline]
unsafe fn enc_str<'a>(val: u64) -> Option<&'a str> {
    if is_number(val) || tag_kind(val) != TAG_KIND_STRING {
        return None;
    }
    let ptr = decode_ptr(val);
    if ptr.is_null() {
        Some("")
    } else {
        Some(unsafe { (*(ptr as *const String)).as_str() })
    }
}

#[inline]
fn enc_num(val: u64) -> Option<f64> {
    is_number(val).then(|| f64::from_bits(val))
}

/// The builtins compiled code calls most -- the `st_*` store and string probes; Horizon's
/// style and layout code makes millions of them a page -- answered straight from the encoded
/// arguments: no name-table walk, no `Value` decode (which clones every string argument), no
/// key formatted into a fresh `String`. Anything unusual (a non-string key, an isolate's
/// capability guard, a user function of the same name, the profiler on) goes on to the full
/// dispatch, so the answers stay exactly `call_named`'s.
#[inline]
unsafe fn fast_builtin(interp: &mut Interpreter, name: &str, a: &[u64]) -> Option<u64> {
    let b = name.as_bytes();
    if b.len() < 6 || !(b.starts_with(b"st_") || b.starts_with(b"str_") || name == "substr") {
        return None;
    }
    if interp.caps.is_some() || super::ling_profile_enabled() || interp.functions.contains_key(name) {
        return None;
    }
    let s = |i: usize| a.get(i).and_then(|&v| unsafe { enc_str(v) });
    let n = |i: usize| a.get(i).and_then(|&v| enc_num(v));
    let num = |x: f64| encode_value(&Value::Number(x));
    let boolean = |x: bool| if x { TAG_TRUE } else { TAG_FALSE };
    Some(match name {
        "st_get" | "st_has" => {
            let found = interp.gstore.get(s(0)?);
            if name == "st_has" {
                num(found.is_some() as i32 as f64)
            } else {
                match found {
                    Some(v) => encode_value(v),
                    // the default is the caller's value: hand back a copy of our own
                    None => match a.get(1) {
                        Some(&d) => encode_value(&decode_value(d)),
                        None => num(0.0),
                    },
                }
            }
        },
        "st_lget" => {
            let i = n(1)? as usize;
            match interp.gstore.get(s(0)?) {
                Some(Value::List(l)) => l.get(i).map(encode_value).unwrap_or_else(|| num(0.0)),
                _ => num(0.0),
            }
        },
        "st_llen" => num(match interp.gstore.get(s(0)?) {
            Some(Value::List(l)) => l.len() as f64,
            _ => 0.0,
        }),
        "st_set" => {
            let k = s(0)?;
            let v = a.get(1).map(|&v| decode_value(v)).unwrap_or(Value::Unit);
            match interp.gstore.get_mut(k) {
                Some(slot) => *slot = v,
                None => {
                    interp.gstore.insert(k.to_string(), v);
                },
            }
            TAG_UNIT
        },
        "st_lset" | "st_lpush" => {
            let k = s(0)?;
            let (i, v) = if name == "st_lset" {
                let i = n(1)?.max(0.0) as usize;
                if i >= (1 << 22) {
                    return Some(TAG_UNIT);
                }
                (i, a.get(2).map(|&v| decode_value(v)).unwrap_or(Value::Unit))
            } else {
                (0, a.get(1).map(|&v| decode_value(v)).unwrap_or(Value::Unit))
            };
            if !interp.gstore.contains_key(k) {
                interp.gstore.insert(k.to_string(), Value::List(Rc::new(Vec::new())));
            }
            if let Some(Value::List(l)) = interp.gstore.get_mut(k) {
                let l = Rc::make_mut(l);
                if name == "st_lset" {
                    while l.len() <= i {
                        l.push(Value::Number(0.0));
                    }
                    l[i] = v;
                } else {
                    l.push(v);
                }
            }
            TAG_UNIT
        },
        "st_attr" => encode_owned(Value::Str(ling_cssmatch::attr_of(s(0)?, s(1)?).to_string())),
        "str_find" => {
            let (h, needle) = (s(0)?, s(1)?);
            // a char index (not a byte index), as substr counts
            num(h.find(needle).map(|bi| h[..bi].chars().count() as f64).unwrap_or(-1.0))
        },
        "str_len" => num(s(0)?.chars().count() as f64),
        "str_starts_with" => boolean(s(0)?.starts_with(s(1)?)),
        "str_ends_with" => boolean(s(0)?.ends_with(s(1)?)),
        "str_lower" => {
            let t = s(0)?;
            encode_owned(Value::Str(if t.is_ascii() { t.to_ascii_lowercase() } else { t.to_lowercase() }))
        },
        "str_slice" | "substr" => {
            let t = s(0)?;
            let start = n(1)? as usize;
            let len = if a.len() >= 3 { n(2)? as usize } else { usize::MAX };
            // plain ASCII up to the end of the slice: characters are bytes
            let end = start.saturating_add(len).min(t.len());
            if t.as_bytes()[..end].is_ascii() {
                return Some(encode_owned(Value::Str(t[start.min(end)..end].to_string())));
            }
            // chars [start, start + len) without collecting the whole string into a Vec<char>
            let mut it = t.char_indices().map(|(i, _)| i).chain(core::iter::once(t.len()));
            let from = match it.nth(start) {
                Some(f) => f,
                None => return Some(encode_value(&Value::Str(String::new()))),
            };
            let to = if len == 0 {
                from
            } else {
                // `it` now stands just past `from`; the end is len - 1 boundaries further
                it.nth(len - 1).unwrap_or(t.len())
            };
            encode_owned(Value::Str(t[from..to.max(from)].to_string()))
        },
        _ => return None,
    })
}

/// Convert an encoded u64 value to a `Value`.
pub fn decode_value(val: u64) -> Value {
    if is_number(val) {
        Value::Number(f64::from_bits(val))
    } else {
        match tag_kind(val) {
            TAG_KIND_UNIT => Value::Unit,
            TAG_KIND_BOOL_FALSE => Value::Bool(false),
            TAG_KIND_BOOL_TRUE => Value::Bool(true),
            TAG_KIND_STRING => {
                let ptr = decode_ptr(val);
                if ptr.is_null() {
                    Value::Str(String::new())
                } else {
                    let s = unsafe { &*(ptr as *const String) };
                    Value::Str(s.clone())
                }
            },
            TAG_KIND_LIST => {
                let ptr = decode_ptr(val);
                if ptr.is_null() {
                    Value::List(Rc::new(Vec::new()))
                } else {
                    // The handle owns a boxed `Rc<Vec<Value>>`; sharing the Rc is a
                    // refcount bump, not a Vec copy, so decode is O(1).
                    let rc = unsafe { &*(ptr as *const Rc<Vec<Value>>) };
                    Value::List(Rc::clone(rc))
                }
            },
            TAG_KIND_OK => {
                let ptr = decode_ptr(val);
                if ptr.is_null() {
                    Value::Ok(Box::new(Value::Unit))
                } else {
                    let inner = unsafe { &*(ptr as *const Value) };
                    Value::Ok(Box::new(inner.clone()))
                }
            },
            TAG_KIND_ERR => {
                let ptr = decode_ptr(val);
                if ptr.is_null() {
                    Value::Err(Box::new(Value::Unit))
                } else {
                    let inner = unsafe { &*(ptr as *const Value) };
                    Value::Err(Box::new(inner.clone()))
                }
            },
            TAG_KIND_BOXED => {
                let ptr = decode_ptr(val);
                if ptr.is_null() {
                    Value::Unit
                } else {
                    unsafe { &*(ptr as *const Value) }.clone()
                }
            },
            _ => Value::Unit,
        }
    }
}

/// `encode_value` for a value the caller gives away: text is moved, not copied.
pub fn encode_owned(val: Value) -> u64 {
    match val {
        Value::Str(s) => {
            let ptr = Box::into_raw(Box::new(s)) as u64;
            TAG_PATTERN | TAG_KIND_STRING | (ptr & PTR_MASK)
        },
        v => encode_value(&v),
    }
}

/// Convert a `Value` to an encoded u64.
pub fn encode_value(val: &Value) -> u64 {
    match val {
        Value::Number(n) => n.to_bits(),
        Value::Bool(b) => {
            if *b {
                TAG_TRUE
            } else {
                TAG_FALSE
            }
        },
        Value::Unit => TAG_UNIT,
        Value::Str(s) => {
            let ptr = Box::into_raw(Box::new(s.clone())) as *const u8;
            TAG_PATTERN | TAG_KIND_STRING | (ptr as u64 & PTR_MASK)
        },
        Value::List(list) => {
            // The handle owns a boxed `Rc<Vec<Value>>`; cloning the Rc shares the
            // backing Vec (refcount bump), so encode is O(1) instead of a deep copy.
            let ptr = Box::into_raw(Box::new(Rc::clone(list))) as *const u8;
            TAG_PATTERN | TAG_KIND_LIST | (ptr as u64 & PTR_MASK)
        },
        Value::Ok(inner) => {
            let ptr = Box::into_raw(Box::new((**inner).clone())) as *const u8;
            TAG_PATTERN | TAG_KIND_OK | (ptr as u64 & PTR_MASK)
        },
        Value::Err(inner) => {
            let ptr = Box::into_raw(Box::new((**inner).clone())) as *const u8;
            TAG_PATTERN | TAG_KIND_ERR | (ptr as u64 & PTR_MASK)
        },
        Value::Fn(..) | Value::Struct { .. } | Value::Variant { .. } => {
            let ptr = Box::into_raw(Box::new(val.clone())) as *const u8;
            TAG_PATTERN | TAG_KIND_BOXED | (ptr as u64 & PTR_MASK)
        },
    }
}

// ─── C ABI Functions ────────────────────────────────────────────────────────

/// Generic builtin dispatcher.
/// Receives name (ptr+len), args array (ptr+len), returns encoded Value.
#[no_mangle]
pub unsafe extern "C" fn ling_builtin(
    name_ptr: *const u8,
    name_len: usize,
    args_ptr: *const u64,
    args_len: usize,
) -> u64 {
    let name = std::str::from_utf8(std::slice::from_raw_parts(name_ptr, name_len)).unwrap_or("");
    let args_slice = std::slice::from_raw_parts(args_ptr, args_len);

    with_interp(|interp| {
        // a global read (MIR's `__ling_global("NAME")`, every use of a top-level `bind` in a function): straight from the
        // globals, not through the whole builtin dispatch
        if name == "__ling_global" && args_slice.len() == 1 {
            if let Some(g) = enc_str(args_slice[0]) {
                return interp.global_seed.get(g).map(encode_value).unwrap_or(TAG_UNIT);
            }
        }
        if let Some(v) = fast_builtin(interp, name, args_slice) {
            return v;
        }
        let mut args: Vec<Value> = args_slice.iter().map(|&a| decode_value(a)).collect();
        // match patterns MIR compiles (`ok(v)`, `bad(e)`, `Circle(r)`): (value, "c" constructor / "v" variant, name, arity / index)
        if name == "__ling_pat_test" || name == "__ling_pat_part" {
            use crate::parser::ast::Pattern;
            let get = |i: usize| args.get(i).cloned().unwrap_or(Value::Unit);
            let (val, kind, ctor, n) = (get(0), get(1), get(2), get(3));
            let (Value::Str(kind), Value::Str(ctor)) = (kind, ctor) else { return TAG_UNIT };
            let n = if let Value::Number(x) = n { x.max(0.0) as usize } else { 0 };
            if name == "__ling_pat_test" {
                let pat = if kind == "c" {
                    Pattern::Constructor(ctor, (n > 0).then(|| Box::new(Pattern::Wildcard)))
                } else {
                    Pattern::Variant(ctor, vec![Pattern::Wildcard; n])
                };
                return if interp.match_pattern(&pat, &val).is_some() { TAG_TRUE } else { TAG_FALSE };
            }
            let part = match (kind.as_str(), &val) {
                (_, Value::Ok(v)) | (_, Value::Err(v)) => v.as_ref().clone(),
                ("v", Value::Variant { payload, .. }) => payload.get(n).cloned().unwrap_or(Value::Unit),
                // `ok(v)` also matches a plain value: the value itself
                ("c", v) => v.clone(),
                _ => Value::Unit,
            };
            return encode_value(&part);
        }
        // MIR lowers `recv.method(args)` (and a field read `recv.field`) to a call of "recv.method" with the receiver first;
        // unless a function really has that name, it is a method / field call, dispatched as the tree-walker does
        if let Some((_, method)) = name.rsplit_once('.') {
            if !args.is_empty() && !interp.functions.contains_key(name) {
                let recv = args.remove(0);
                return match interp.call_method(recv, method, args) {
                    Ok(val) => encode_value(&val),
                    Err(_) => TAG_UNIT,
                };
            }
        }
        let env = rustc_hash::FxHashMap::default();
        match interp.call_named(name, args, &env) {
            Ok(val) => encode_owned(val),
            Err(_) => TAG_UNIT,
        }
    })
}

// Core arithmetic (boxed value ops - handles mixed types like string + string, etc.)

#[no_mangle]
pub unsafe extern "C" fn ling_add(a: u64, b: u64) -> u64 {
    // string + string (every built key, every concatenation): one allocation, no decoded copies
    if let (Some(x), Some(y)) = (enc_str(a), enc_str(b)) {
        let mut out = String::with_capacity(x.len() + y.len());
        out.push_str(x);
        out.push_str(y);
        return encode_owned(Value::Str(out));
    }
    with_interp(|interp| {
        let av = decode_value(a);
        let bv = decode_value(b);
        let result = interp.apply_binop(&crate::parser::ast::BinOp::Add, av, bv);
        match result {
            Ok(val) => encode_value(&val),
            Err(_) => TAG_UNIT,
        }
    })
}

#[no_mangle]
pub unsafe extern "C" fn ling_sub(a: u64, b: u64) -> u64 {
    with_interp(|interp| {
        let av = decode_value(a);
        let bv = decode_value(b);
        let result = interp.apply_binop(&crate::parser::ast::BinOp::Sub, av, bv);
        match result {
            Ok(val) => encode_value(&val),
            Err(_) => TAG_UNIT,
        }
    })
}

#[no_mangle]
pub unsafe extern "C" fn ling_mul(a: u64, b: u64) -> u64 {
    with_interp(|interp| {
        let av = decode_value(a);
        let bv = decode_value(b);
        let result = interp.apply_binop(&crate::parser::ast::BinOp::Mul, av, bv);
        match result {
            Ok(val) => encode_value(&val),
            Err(_) => TAG_UNIT,
        }
    })
}

#[no_mangle]
pub unsafe extern "C" fn ling_div(a: u64, b: u64) -> u64 {
    with_interp(|interp| {
        let av = decode_value(a);
        let bv = decode_value(b);
        let result = interp.apply_binop(&crate::parser::ast::BinOp::Div, av, bv);
        match result {
            Ok(val) => encode_value(&val),
            Err(_) => TAG_UNIT,
        }
    })
}

#[no_mangle]
pub unsafe extern "C" fn ling_rem(a: u64, b: u64) -> u64 {
    with_interp(|interp| {
        let av = decode_value(a);
        let bv = decode_value(b);
        let result = interp.apply_binop(&crate::parser::ast::BinOp::Rem, av, bv);
        match result {
            Ok(val) => encode_value(&val),
            Err(_) => TAG_UNIT,
        }
    })
}

#[no_mangle]
pub unsafe extern "C" fn ling_neg(a: u64, _b: u64) -> u64 {
    with_interp(|interp| {
        let av = decode_value(a);
        let result = interp.apply_binop(&crate::parser::ast::BinOp::Sub, Value::Number(0.0), av);
        match result {
            Ok(val) => encode_value(&val),
            Err(_) => TAG_UNIT,
        }
    })
}

#[no_mangle]
pub unsafe extern "C" fn ling_eq(a: u64, b: u64) -> u64 {
    if let (Some(x), Some(y)) = (enc_str(a), enc_str(b)) {
        return if x == y { TAG_TRUE } else { TAG_FALSE };
    }
    let av = decode_value(a);
    let bv = decode_value(b);
    if super::values_equal(&av, &bv) {
        TAG_TRUE
    } else {
        TAG_FALSE
    }
}

#[no_mangle]
pub unsafe extern "C" fn ling_ne(a: u64, b: u64) -> u64 {
    if let (Some(x), Some(y)) = (enc_str(a), enc_str(b)) {
        return if x == y { TAG_FALSE } else { TAG_TRUE };
    }
    let av = decode_value(a);
    let bv = decode_value(b);
    if super::values_equal(&av, &bv) {
        TAG_FALSE
    } else {
        TAG_TRUE
    }
}

#[no_mangle]
pub unsafe extern "C" fn ling_lt(a: u64, b: u64) -> u64 {
    let av = decode_value(a);
    let bv = decode_value(b);
    match (&av, &bv) {
        (Value::Number(a), Value::Number(b)) if a < b => TAG_TRUE,
        _ => TAG_FALSE,
    }
}

#[no_mangle]
pub unsafe extern "C" fn ling_le(a: u64, b: u64) -> u64 {
    let av = decode_value(a);
    let bv = decode_value(b);
    match (&av, &bv) {
        (Value::Number(a), Value::Number(b)) if a <= b => TAG_TRUE,
        _ => TAG_FALSE,
    }
}

#[no_mangle]
pub unsafe extern "C" fn ling_gt(a: u64, b: u64) -> u64 {
    let av = decode_value(a);
    let bv = decode_value(b);
    match (&av, &bv) {
        (Value::Number(a), Value::Number(b)) if a > b => TAG_TRUE,
        _ => TAG_FALSE,
    }
}

#[no_mangle]
pub unsafe extern "C" fn ling_ge(a: u64, b: u64) -> u64 {
    let av = decode_value(a);
    let bv = decode_value(b);
    match (&av, &bv) {
        (Value::Number(a), Value::Number(b)) if a >= b => TAG_TRUE,
        _ => TAG_FALSE,
    }
}

#[no_mangle]
pub unsafe extern "C" fn ling_and(a: u64, b: u64) -> u64 {
    let av = decode_value(a);
    let av_truthy = with_interp(|interp| interp.is_truthy(&av));
    if av_truthy {
        let bv = decode_value(b);
        let bv_truthy = with_interp(|interp| interp.is_truthy(&bv));
        if bv_truthy {
            TAG_TRUE
        } else {
            TAG_FALSE
        }
    } else {
        TAG_FALSE
    }
}

#[no_mangle]
pub unsafe extern "C" fn ling_or(a: u64, b: u64) -> u64 {
    let av = decode_value(a);
    let av_truthy = with_interp(|interp| interp.is_truthy(&av));
    if av_truthy {
        TAG_TRUE
    } else {
        let bv = decode_value(b);
        let bv_truthy = with_interp(|interp| interp.is_truthy(&bv));
        if bv_truthy {
            TAG_TRUE
        } else {
            TAG_FALSE
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn ling_not(a: u64) -> u64 {
    let av = decode_value(a);
    let truthy = with_interp(|interp| interp.is_truthy(&av));
    if truthy {
        TAG_FALSE
    } else {
        TAG_TRUE
    }
}

#[no_mangle]
pub unsafe extern "C" fn ling_print_val(val: u64) -> u64 {
    use std::io::Write;
    let v = decode_value(val);
    // Never panic when stdout is absent (e.g. a windows_subsystem="windows"
    // GUI build has no console): writing through `write!` ignores the error,
    // whereas the `print!`/`println!` macros unwrap it and abort the thread.
    let mut out = std::io::stdout();
    let _ = write!(out, "{}", v);
    let _ = out.flush();
    TAG_UNIT
}

#[no_mangle]
pub unsafe extern "C" fn ling_print_newline() -> u64 {
    use std::io::Write;
    let mut out = std::io::stdout();
    let _ = writeln!(out);
    let _ = out.flush();
    TAG_UNIT
}

#[no_mangle]
pub unsafe extern "C" fn ling_time_now() -> u64 {
    with_interp(|interp| {
        let elapsed = crate::runtime::now_secs() - interp.start_time_secs;
        encode_value(&Value::Number(elapsed))
    })
}

#[no_mangle]
pub unsafe extern "C" fn ling_print(cstr: *const u8) {
    use std::io::Write;
    if !cstr.is_null() {
        let s = unsafe { std::ffi::CStr::from_ptr(cstr as *const std::ffi::c_char) };
        if let Ok(s) = s.to_str() {
            let _ = write!(std::io::stdout(), "{}", s);
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn ling_alloc(size: u64) -> u64 {
    let layout = std::alloc::Layout::from_size_align(size as usize, 8).unwrap();
    let ptr = std::alloc::alloc(layout);
    ptr as u64
}

/// Release an encoded heap handle: drop the box behind it, dispatched on the
/// kind tag — the boxes are different concrete types per kind (see
/// `encode_value`), so a tag-blind `Box::from_raw(.. as *mut Value)` would be
/// UB for strings and lists. Numbers, unit, bools and null pointers are no-ops,
/// so the codegen can emit releases unconditionally. Takes the full encoded
/// u64 (not a stripped pointer).
#[no_mangle]
pub unsafe extern "C" fn ling_free(val: u64) -> u64 {
    if is_number(val) {
        return TAG_UNIT;
    }
    let ptr = decode_ptr(val);
    if ptr.is_null() {
        return TAG_UNIT;
    }
    match tag_kind(val) {
        TAG_KIND_STRING => drop(unsafe { Box::from_raw(ptr as *mut String) }),
        TAG_KIND_LIST => drop(unsafe { Box::from_raw(ptr as *mut Rc<Vec<Value>>) }),
        TAG_KIND_OK | TAG_KIND_ERR | TAG_KIND_BOXED => {
            drop(unsafe { Box::from_raw(ptr as *mut Value) })
        },
        _ => {},
    }
    TAG_UNIT
}

/// Clone the box behind an encoded heap handle into a fresh, independently
/// owned box; identity for numbers/singletons/null. The codegen emits this at
/// the only places an alias of a box would otherwise be created (a plain
/// local-to-local copy, the list argument of the in-place list shims when it
/// isn't the self-accumulator, and arguments handed to another JIT function),
/// so every boxed local owns its handle exclusively and `ling_free` on
/// reassignment or return can never free a box another local still holds.
/// Lists clone only the `Rc` (O(1)); `Rc::make_mut` inside `ling_list_push` /
/// `ling_list_set` then copy-on-writes when shared, which also keeps JIT list
/// semantics value-like, matching the interpreter.
#[no_mangle]
pub unsafe extern "C" fn ling_retain(val: u64) -> u64 {
    if is_number(val) {
        return val;
    }
    let ptr = decode_ptr(val);
    if ptr.is_null() {
        return val;
    }
    let kind = tag_kind(val);
    let new_ptr = match kind {
        TAG_KIND_STRING => {
            Box::into_raw(Box::new(unsafe { &*(ptr as *const String) }.clone())) as u64
        },
        TAG_KIND_LIST => {
            Box::into_raw(Box::new(Rc::clone(unsafe { &*(ptr as *const Rc<Vec<Value>>) }))) as u64
        },
        TAG_KIND_OK | TAG_KIND_ERR | TAG_KIND_BOXED => {
            Box::into_raw(Box::new(unsafe { &*(ptr as *const Value) }.clone())) as u64
        },
        _ => return val,
    };
    TAG_PATTERN | kind | (new_ptr & PTR_MASK)
}

#[no_mangle]
pub unsafe extern "C" fn ling_panic(msg: u64) {
    let v = decode_value(msg);
    panic!("JIT panic: {}", v);
}

// String operations

#[no_mangle]
pub unsafe extern "C" fn ling_str_new(ptr: *const u8, len: usize) -> u64 {
    let s = std::str::from_utf8(std::slice::from_raw_parts(ptr, len)).unwrap_or("");
    encode_owned(Value::Str(s.to_string()))
}

#[no_mangle]
pub unsafe extern "C" fn ling_str_len(val: u64) -> u64 {
    if let Some(s) = enc_str(val) {
        return (if s.is_ascii() { s.len() } else { s.chars().count() } as f64).to_bits();
    }
    if !is_number(val) && tag_kind(val) == TAG_KIND_LIST {
        return ling_list_len(val);
    }
    let v = decode_value(val);
    match &v {
        Value::Str(s) => (s.chars().count() as f64).to_bits(),
        Value::List(list) => (list.len() as f64).to_bits(),
        _ => 0.0f64.to_bits(),
    }
}

#[no_mangle]
pub unsafe extern "C" fn ling_str_concat(a: u64, b: u64) -> u64 {
    let av = decode_value(a);
    let bv = decode_value(b);
    match (&av, &bv) {
        (Value::Str(sa), Value::Str(sb)) => {
            let result = Value::Str(format!("{}{}", sa, sb));
            encode_value(&result)
        },
        (_, _) => {
            let result = Value::Str(format!("{}{}", av, bv));
            encode_value(&result)
        },
    }
}

#[no_mangle]
pub unsafe extern "C" fn ling_str_eq(a: u64, b: u64) -> u64 {
    let av = decode_value(a);
    let bv = decode_value(b);
    match (&av, &bv) {
        (Value::Str(sa), Value::Str(sb)) => {
            if sa == sb {
                TAG_TRUE
            } else {
                TAG_FALSE
            }
        },
        _ => TAG_FALSE,
    }
}

// List operations

#[no_mangle]
pub unsafe extern "C" fn ling_list_new() -> u64 {
    let ptr = Box::into_raw(Box::new(Rc::new(Vec::<Value>::new()))) as u64;
    TAG_PATTERN | TAG_KIND_LIST | (ptr & PTR_MASK)
}

#[no_mangle]
pub unsafe extern "C" fn ling_list_push(list: u64, val: u64) -> u64 {
    // Reuse the input handle's box in place: take ownership of the boxed
    // `Rc<Vec>`, `make_mut` (no copy when the Rc is unique — the linear
    // `acc = list_push(acc, x)` accumulator pattern), push, and re-box the same
    // allocation. O(1) amortised instead of the former O(n) decode+encode copy.
    let item_v = decode_value(val);
    if !is_number(list) && tag_kind(list) == TAG_KIND_LIST {
        let ptr = decode_ptr(list) as *mut Rc<Vec<Value>>;
        if !ptr.is_null() {
            let mut boxed = unsafe { Box::from_raw(ptr) };
            Rc::make_mut(&mut boxed).push(item_v);
            let p = Box::into_raw(boxed) as u64;
            return TAG_PATTERN | TAG_KIND_LIST | (p & PTR_MASK);
        }
    }
    // `list` was not a list handle: start a fresh one holding the pushed item.
    let ptr = Box::into_raw(Box::new(Rc::new(vec![item_v]))) as u64;
    TAG_PATTERN | TAG_KIND_LIST | (ptr & PTR_MASK)
}

#[no_mangle]
pub unsafe extern "C" fn ling_list_get(list: u64, idx: u64) -> u64 {
    // Borrow the list in place and clone only the requested element. The old code
    // `decode_value(list)` deep-cloned the WHOLE Vec just to read one item — O(n)
    // per get, called thousands of times per frame (the big per-frame cost).
    let idx_v = decode_value(idx);
    if !is_number(list) && tag_kind(list) == TAG_KIND_LIST {
        let ptr = decode_ptr(list);
        if !ptr.is_null() {
            let items = unsafe { &**(ptr as *const Rc<Vec<Value>>) };
            if let Value::Number(n) = idx_v {
                let i = n as usize;
                if i < items.len() {
                    return encode_value(&items[i]);
                }
            }
        }
    }
    // Out-of-range / non-list: empty-string sentinel, matching the interpreter's
    // `list_get` builtin so JIT and tree-walker agree.
    encode_value(&Value::Str(String::new()))
}

#[no_mangle]
pub unsafe extern "C" fn ling_list_set(list: u64, idx: u64, val: u64) -> u64 {
    // Same in-place-when-unique trick as ling_list_push: take ownership of the
    // boxed `Rc<Vec>`, `make_mut` (no copy for the common `bind v = list_set(v,
    // i, x)` accumulator pattern where the Rc is uniquely held), write the
    // element, and re-box the same allocation. Previously every list_set from
    // JIT'd code fell through the generic `__ling_builtin` string-dispatch
    // bridge (stack-slot arg marshaling + name lookup) even though list_get/
    // list_push already had this direct O(1) path — the asymmetry mattered on
    // any loop mutating a list element every iteration (see spring_rope).
    let idx_v = decode_value(idx);
    let val_v = decode_value(val);
    if !is_number(list) && tag_kind(list) == TAG_KIND_LIST {
        let ptr = decode_ptr(list) as *mut Rc<Vec<Value>>;
        if !ptr.is_null() {
            let mut boxed = unsafe { Box::from_raw(ptr) };
            if let Value::Number(n) = idx_v {
                let i = n as usize;
                let vec = Rc::make_mut(&mut boxed);
                if i < vec.len() {
                    vec[i] = val_v;
                }
            }
            let p = Box::into_raw(boxed) as u64;
            return TAG_PATTERN | TAG_KIND_LIST | (p & PTR_MASK);
        }
    }
    // Not a list handle: match the interpreter's list_set fallback (empty list).
    ling_list_new()
}

#[no_mangle]
pub unsafe extern "C" fn ling_list_len(list: u64) -> u64 {
    // Borrow the boxed Rc in place; no Vec copy.
    if !is_number(list) && tag_kind(list) == TAG_KIND_LIST {
        let ptr = decode_ptr(list);
        if !ptr.is_null() {
            let items = unsafe { &**(ptr as *const Rc<Vec<Value>>) };
            return (items.len() as f64).to_bits();
        }
    }
    0.0f64.to_bits()
}

// Struct operations

#[no_mangle]
pub unsafe extern "C" fn ling_struct_new(
    name_ptr: *const u8,
    name_len: usize,
    args_ptr: *const u64,
    args_len: usize,
) -> u64 {
    let name = std::str::from_utf8(unsafe { std::slice::from_raw_parts(name_ptr, name_len) })
        .unwrap_or("")
        .to_string();
    let args_slice = unsafe { std::slice::from_raw_parts(args_ptr, args_len) };
    let args: Vec<Value> = args_slice.iter().map(|&a| decode_value(a)).collect();

    with_interp(|interp| {
        if let Some(field_names) = interp.structs.get(&name) {
            let fields: Vec<(String, Value)> = field_names
                .iter()
                .zip(args)
                .map(|(n, v)| (n.clone(), v))
                .collect();
            let val = Value::Struct { name, fields };
            encode_value(&val)
        } else {
            TAG_UNIT
        }
    })
}

#[no_mangle]
pub unsafe extern "C" fn ling_struct_get(val: u64, field_ptr: *const u8, field_len: usize) -> u64 {
    let field_name =
        std::str::from_utf8(unsafe { std::slice::from_raw_parts(field_ptr, field_len) })
            .unwrap_or("");
    let v = decode_value(val);
    match &v {
        Value::Struct { fields, .. } => {
            for (name, fval) in fields {
                if name == field_name {
                    return encode_value(fval);
                }
            }
            TAG_UNIT
        },
        _ => TAG_UNIT,
    }
}

// Unboxed f64 math helpers (for inlined JIT numeric operations)

#[no_mangle]
pub unsafe extern "C" fn ling_f64_add(a: f64, b: f64) -> f64 {
    a + b
}
#[no_mangle]
pub unsafe extern "C" fn ling_f64_sub(a: f64, b: f64) -> f64 {
    a - b
}
#[no_mangle]
pub unsafe extern "C" fn ling_f64_mul(a: f64, b: f64) -> f64 {
    a * b
}
#[no_mangle]
pub unsafe extern "C" fn ling_f64_div(a: f64, b: f64) -> f64 {
    a / b
}
#[no_mangle]
pub unsafe extern "C" fn ling_f64_rem(a: f64, b: f64) -> f64 {
    a % b
}
#[no_mangle]
pub unsafe extern "C" fn ling_f64_neg(a: f64) -> f64 {
    -a
}
#[no_mangle]
pub unsafe extern "C" fn ling_f64_eq(a: f64, b: f64) -> u64 {
    if a == b {
        TAG_TRUE
    } else {
        TAG_FALSE
    }
}
#[no_mangle]
pub unsafe extern "C" fn ling_f64_lt(a: f64, b: f64) -> u64 {
    if a < b {
        TAG_TRUE
    } else {
        TAG_FALSE
    }
}
#[no_mangle]
pub unsafe extern "C" fn ling_f64_gt(a: f64, b: f64) -> u64 {
    if a > b {
        TAG_TRUE
    } else {
        TAG_FALSE
    }
}
#[no_mangle]
pub unsafe extern "C" fn ling_f64_le(a: f64, b: f64) -> u64 {
    if a <= b {
        TAG_TRUE
    } else {
        TAG_FALSE
    }
}
#[no_mangle]
pub unsafe extern "C" fn ling_f64_ge(a: f64, b: f64) -> u64 {
    if a >= b {
        TAG_TRUE
    } else {
        TAG_FALSE
    }
}
#[no_mangle]
pub unsafe extern "C" fn ling_sin(a: f64) -> f64 {
    a.sin()
}
#[no_mangle]
pub unsafe extern "C" fn ling_cos(a: f64) -> f64 {
    a.cos()
}
#[no_mangle]
pub unsafe extern "C" fn ling_sqrt(a: f64) -> f64 {
    a.sqrt()
}
#[no_mangle]
pub unsafe extern "C" fn ling_abs(a: f64) -> f64 {
    a.abs()
}
#[no_mangle]
pub unsafe extern "C" fn ling_floor(a: f64) -> f64 {
    a.floor()
}
#[no_mangle]
pub unsafe extern "C" fn ling_ceil(a: f64) -> f64 {
    a.ceil()
}
#[no_mangle]
pub unsafe extern "C" fn ling_round(a: f64) -> f64 {
    a.round()
}

#[no_mangle]
pub unsafe extern "C" fn ling_bool_to_u64(b: u64) -> u64 {
    if b != 0 {
        TAG_TRUE
    } else {
        TAG_FALSE
    }
}
