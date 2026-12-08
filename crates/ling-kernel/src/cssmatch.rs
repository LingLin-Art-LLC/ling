//! `css_sel_*`: Horizon's CSS selector matching in the kernel runtime (the same
//! `ling-cssmatch` the host's `ling run` uses). The page's DOM is the program's
//! `st_*` lists (`n_tag`, `n_par`, `n_attr`, `n_first`, `n_next`); selectors are
//! compiled once to handles (`css_sel_compile`) and a whole rule bucket is matched
//! against a node in one call (`css_sel_bucket`) -- in Ling that walk was dozens of
//! builtin calls per rule and the bulk of a big page's layout time.
//! Dispatched from `lingrt::st_builtin` (it reads the store).

use crate::lingrt::{is_num, list_from, num, str_of, to_f64, to_string, UNIT};
use alloc::vec::Vec;
use ling_cssmatch::{Dom, Registry, SVal};

static mut REG: Registry = Registry::new();

#[allow(static_mut_refs)]
fn reg() -> &'static mut Registry {
    unsafe { &mut *(&raw mut REG) }
}

fn sval(v: u64) -> SVal<'static> {
    if is_num(v) {
        SVal::Num(f64::from_bits(v))
    } else if crate::lingrt::is_str(v) {
        SVal::Str(str_of(v))
    } else if crate::lingrt::is_list(v) {
        SVal::List(crate::lingrt::list_items(v).iter().map(|&x| sval(x)).collect())
    } else {
        SVal::Other
    }
}

struct StoreDom {
    tag: &'static [u64],
    par: &'static [u64],
    attr: &'static [u64],
    first: &'static [u64],
    next: &'static [u64],
}

/// st_lget: out of range / not a number reads as 0.
fn n_at(l: &[u64], i: i64) -> i64 {
    match l.get(i as usize) {
        Some(&v) if i >= 0 && is_num(v) => f64::from_bits(v) as i64,
        _ => 0,
    }
}

fn s_at(l: &[u64], i: i64) -> &'static str {
    match l.get(i as usize) {
        Some(&v) if i >= 0 => str_of(v),
        _ => "",
    }
}

impl Dom for StoreDom {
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

fn dom() -> StoreDom {
    let l = crate::lingrt::st_list_items;
    StoreDom { tag: l(b"n_tag"), par: l(b"n_par"), attr: l(b"n_attr"), first: l(b"n_first"), next: l(b"n_next") }
}

/// A stored list named by a Ling value (a string, borrowed; anything else formatted).
fn list_named(v: Option<&u64>) -> &'static [u64] {
    match v {
        Some(&k) if crate::lingrt::is_str(k) => crate::lingrt::st_list_items(str_of(k).as_bytes()),
        Some(&k) => crate::lingrt::st_list_items(to_string(k).as_bytes()),
        None => &[],
    }
}

pub(crate) fn dispatch(name: &[u8], args: &[u64]) -> Option<u64> {
    let n = |i: usize| args.get(i).map(|&v| to_f64(v)).unwrap_or(0.0);
    Some(match name {
        b"css_sel_bucket" => {
            let rules = list_named(args.first());
            let handles = list_named(args.get(1));
            let i = n(2) as i64;
            let d = dom();
            let reg = reg();
            let mut out = Vec::new();
            for &rv in rules {
                if !is_num(rv) {
                    continue;
                }
                let r = f64::from_bits(rv);
                let h = match handles.get(r as usize) {
                    Some(&h) if is_num(h) => f64::from_bits(h),
                    _ => 0.0,
                };
                let m = if h >= 1.0 { reg.matches(h, i, &d) } else { -1.0 };
                if m > 0.5 {
                    out.push(num(r));
                } else if m < 0.0 {
                    out.push(num(-r - 1.0));
                }
            }
            list_from(out)
        },
        b"css_sel_match" => num(reg().matches(n(0), n(1) as i64, &dom())),
        b"css_sel_compile" => {
            let v = args.first().map(|&v| sval(v)).unwrap_or(SVal::Other);
            num(reg().compile(&v))
        },
        b"css_sel_reset" => {
            reg().reset();
            num(1.0)
        },
        b"css_sel_invalidate" => {
            reg().invalidate();
            UNIT
        },
        _ => return None,
    })
}
