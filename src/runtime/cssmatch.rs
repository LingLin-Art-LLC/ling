//! `css_sel_*`: Horizon's CSS selector matching, natively (crates/ling-cssmatch). The page's
//! DOM stays in the `st_*` store (`n_tag`, `n_par`, `n_attr`, `n_first`, `n_next`); a selector
//! is compiled once to a handle and matched against a node index here, instead of the
//! dozens of builtin calls a match costs in Ling.
//!
//!   css_sel_compile(steps)   -> handle (> 0), or 0 when Ling must match it (:has, :defined)
//!   css_sel_match(h, i)      -> 1 / 0, or -1 for an unknown handle
//!   css_sel_bucket(b, hk, i) -> the rules of stored bucket list b matching node i (see below)
//!   css_sel_reset()          forget every compiled selector (new sheets); answers 1
//!   css_sel_invalidate()     the tree or its attributes changed (node facts forgotten)
use super::{EvalResult, Interpreter, Value};
use ling_cssmatch::{Dom, Registry, SVal};
use std::cell::RefCell;

thread_local! {
    static REG: RefCell<Registry> = const { RefCell::new(Registry::new()) };
}

fn sval(v: &Value) -> SVal<'_> {
    match v {
        Value::Str(s) => SVal::Str(s.as_str()),
        Value::Number(n) => SVal::Num(*n),
        Value::List(l) => SVal::List(l.iter().map(sval).collect()),
        _ => SVal::Other,
    }
}

struct StoreDom<'a> {
    tag: &'a [Value],
    par: &'a [Value],
    attr: &'a [Value],
    first: &'a [Value],
    next: &'a [Value],
}

/// st_lget: out of range / not a number reads as 0.
fn n_at(l: &[Value], i: i64) -> i64 {
    match l.get(i as usize) {
        Some(Value::Number(n)) if i >= 0 => *n as i64,
        _ => 0,
    }
}

fn s_at(l: &[Value], i: i64) -> &str {
    match l.get(i as usize) {
        Some(Value::Str(s)) if i >= 0 => s.as_str(),
        _ => "",
    }
}

impl Dom for StoreDom<'_> {
    fn tag(&self, i: i64) -> &str {
        s_at(self.tag, i)
    }
    fn par(&self, i: i64) -> i64 {
        n_at(self.par, i)
    }
    fn attrs(&self, i: i64) -> &str {
        s_at(self.attr, i)
    }
    fn first(&self, i: i64) -> i64 {
        n_at(self.first, i)
    }
    fn next(&self, i: i64) -> i64 {
        n_at(self.next, i)
    }
}

impl Interpreter {
    fn st_list(&self, key: &str) -> &[Value] {
        match self.gstore.get(key) {
            Some(Value::List(l)) => l.as_slice(),
            _ => &[],
        }
    }

    /// `None` when `name` is not a `css_sel_*` builtin.
    pub(super) fn css_builtin(&mut self, name: &str, args: &[Value]) -> Option<EvalResult> {
        let num = |i: usize| match args.get(i) {
            Some(Value::Number(n)) => *n,
            _ => 0.0,
        };
        Some(Ok(match name {
            "css_sel_match" => {
                let dom = StoreDom {
                    tag: self.st_list("n_tag"),
                    par: self.st_list("n_par"),
                    attr: self.st_list("n_attr"),
                    first: self.st_list("n_first"),
                    next: self.st_list("n_next"),
                };
                let (h, i) = (num(0), num(1) as i64);
                Value::Number(REG.with(|r| r.borrow_mut().matches(h, i, &dom)))
            },
            // css_sel_bucket(bucket_key, handles_key, i): the rules (numbers in the stored list
            // `bucket_key`) whose compiled selector (`handles_key`[rule]) matches node i, in
            // order; a rule without a handle comes back as -(rule + 1) for Ling to match
            "css_sel_bucket" => {
                let bucket = args.first().map(|v| v.to_string()).unwrap_or_default();
                let hkey = args.get(1).map(|v| v.to_string()).unwrap_or_default();
                let i = num(2) as i64;
                let dom = StoreDom {
                    tag: self.st_list("n_tag"),
                    par: self.st_list("n_par"),
                    attr: self.st_list("n_attr"),
                    first: self.st_list("n_first"),
                    next: self.st_list("n_next"),
                };
                let rules = self.st_list(&bucket);
                let handles = self.st_list(&hkey);
                let mut out = Vec::new();
                REG.with(|reg| {
                    let mut reg = reg.borrow_mut();
                    for rv in rules {
                        let Value::Number(r) = rv else { continue };
                        let h = match handles.get(*r as usize) {
                            Some(Value::Number(h)) => *h,
                            _ => 0.0,
                        };
                        let m = if h >= 1.0 { reg.matches(h, i, &dom) } else { -1.0 };
                        if m > 0.5 {
                            out.push(Value::Number(*r));
                        } else if m < 0.0 {
                            out.push(Value::Number(-*r - 1.0));
                        }
                    }
                });
                Value::List(std::rc::Rc::new(out))
            },
            "css_sel_compile" => {
                let v = args.first().map(sval).unwrap_or(SVal::Other);
                Value::Number(REG.with(|r| r.borrow_mut().compile(&v)))
            },
            // 1: native matching is here (a runtime without it answers 0 / unit)
            "css_sel_reset" => {
                REG.with(|r| r.borrow_mut().reset());
                Value::Number(1.0)
            },
            "css_sel_invalidate" => {
                REG.with(|r| r.borrow_mut().invalidate());
                Value::Unit
            },
            _ => return None,
        }))
    }
}
