//! Interval analysis for the JIT: which numbers may live in a raw `i64`.
//!
//! Ling numbers are `f64`, so an integer register is only a faithful stand-in
//! while the value stays where `f64` is exact (±2^53). `numtype`'s older rule
//! ("integers combined with `+ - *` are integers") ignores magnitude, so
//! `30!` silently wrapped at 64 bits. Here every candidate gets an interval,
//! whole-program, and anything that can leave ±2^53 stays an `f64`.
//!
//! One relaxation: a sum growing by at most [`MAX_STEP`] per update (a loop
//! counter, a checksum) is allowed an open end (`POS`/`NEG`). Wrapping it would
//! take more than 2^42 updates, and nothing but bounded `+`/`-`, copies and
//! `% literal` is accepted on such a value.
//!
//! Loop guards bound counters: in `while i < N { .. i = i + 1 }` the increment
//! is only reached with `i < N`, so `i` stays in `0..=N`. The proven ranges also
//! let codegen pick cheaper remainders than a range-blind compiler can.

use super::numtype::int_literal_value;
use ling_ast::ast::{BinOp, UnOp};
use ling_mir::ir::*;
use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};
use std::collections::VecDeque;

const LIM: i64 = 1 << 53;
const POS: i64 = 1 << 62;
const NEG: i64 = -POS;
const MAX_STEP: i64 = 1 << 20;
/// Joins before widening starts, and before it gives up on thresholds.
const WIDEN_AFTER: u32 = 3;
const WIDEN_HARD: u32 = 60;
/// Blocks a guard search may visit (keeps giant functions cheap to compile).
const GUARD_BFS_CAP: usize = 64;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum R {
    /// No value reaches here (yet).
    Bot,
    Iv(i64, i64),
    /// Not representable as a raw integer.
    Top,
}

fn finite(v: i64) -> bool {
    (-LIM..=LIM).contains(&v)
}

/// Build a finite interval, or Top when it leaves the exact range.
fn fin(lo: i128, hi: i128) -> R {
    if lo >= -(LIM as i128) && hi <= LIM as i128 {
        R::Iv(lo as i64, hi as i64)
    } else {
        R::Top
    }
}

fn join(a: R, b: R) -> R {
    match (a, b) {
        (R::Bot, x) | (x, R::Bot) => x,
        (R::Top, _) | (_, R::Top) => R::Top,
        (R::Iv(a, b), R::Iv(c, d)) => R::Iv(a.min(c), b.max(d)),
    }
}

fn neg(a: R) -> R {
    match a {
        R::Iv(lo, hi) => R::Iv(-hi, -lo),
        x => x,
    }
}

fn add(a: R, b: R) -> R {
    let (R::Iv(al, ah), R::Iv(bl, bh)) = (a, b) else {
        return if a == R::Bot || b == R::Bot { R::Bot } else { R::Top };
    };
    let a_fin = finite(al) && finite(ah);
    let b_fin = finite(bl) && finite(bh);
    if a_fin && b_fin {
        return fin(al as i128 + bl as i128, ah as i128 + bh as i128);
    }
    // open-ended + small bounded step
    let small = |l: i64, h: i64| l >= -MAX_STEP && h <= MAX_STEP;
    let ((ol, oh), (sl, sh)) = if b_fin && small(bl, bh) {
        ((al, ah), (bl, bh))
    } else if a_fin && small(al, ah) {
        ((bl, bh), (al, ah))
    } else {
        return R::Top;
    };
    let side = |o: i64, s: i64, open: i64| {
        let v = o + s;
        if finite(o) && finite(v) {
            v
        } else {
            open
        }
    };
    R::Iv(side(ol, sl, NEG), side(oh, sh, POS))
}

fn mul(a: R, b: R) -> R {
    match (a, b) {
        (R::Bot, _) | (_, R::Bot) => R::Bot,
        (R::Iv(al, ah), R::Iv(bl, bh))
            if finite(al) && finite(ah) && finite(bl) && finite(bh) =>
        {
            let p = [
                al as i128 * bl as i128,
                al as i128 * bh as i128,
                ah as i128 * bl as i128,
                ah as i128 * bh as i128,
            ];
            fin(*p.iter().min().unwrap(), *p.iter().max().unwrap())
        },
        _ => R::Top,
    }
}

fn rem(a: R, c: i64) -> R {
    match a {
        R::Iv(lo, hi) => {
            let m = c.abs() - 1;
            R::Iv(
                if lo >= 0 { 0 } else { (-m).max(lo) },
                if hi <= 0 { 0 } else { m.min(hi) },
            )
        },
        x => x,
    }
}

#[derive(Clone, Copy, Debug)]
enum Opnd {
    L(usize),
    C(i64),
    Bad,
}

/// `x <cmp> bound` is known to hold where the operand is read.
#[derive(Clone, Copy)]
struct Guard {
    cmp: BinOp,
    bound: Opnd,
}

enum Expr {
    Use(Opnd),
    Bin(BinOp, Opnd, Opnd, Vec<Guard>, Vec<Guard>),
    Neg(Opnd),
    /// `x - x % c`: `x` rounded toward zero to a multiple of `c`.
    MultipleOf(Opnd),
    /// Division of a proven multiple of `c` by `c`.
    ExactDiv(Opnd, i64),
    Top,
}

#[derive(Default)]
pub struct Ranges {
    ints: HashMap<String, HashMap<usize, (i64, i64)>>,
    /// Addresses of the `Div` rvalues proven exact (valid while the analysed
    /// functions are neither moved nor edited).
    exact_div: HashSet<usize>,
}

impl Ranges {
    /// Proven bounds of an integer local; `None` when it isn't one. An open
    /// end shows as ±2^62.
    pub fn local(&self, func: &str, l: usize) -> Option<(i64, i64)> {
        self.ints.get(func)?.get(&l).copied()
    }

    pub fn is_exact_div(&self, rv: &Rvalue) -> bool {
        self.exact_div.contains(&(rv as *const Rvalue as usize))
    }
}

/// `(multiplier, shift)` with `x / c == (x * m) >> s` for every `0 <= x <= hi`,
/// and `x * m` fitting in 64 bits.
pub fn small_magic(hi: i64, c: i64) -> Option<(u64, u32)> {
    if hi < 0 || c < 2 {
        return None;
    }
    let (hi, c) = (hi as u128, c as u128);
    (1..64u32).find_map(|s| {
        let p = 1u128 << s;
        let m = p.div_ceil(c);
        (hi * m < 1u128 << 64 && hi * (m * c - p) < p).then_some((m as u64, s))
    })
}

/// `(multiplier, shift)` with `x / c == umulhi(x, m) >> s` for `0 <= x <= hi`.
pub fn high_magic(hi: i64, c: i64) -> Option<(u64, u32)> {
    if hi < 0 || c < 2 {
        return None;
    }
    let (hi, c) = (hi as u128, c as u128);
    (0..32u32).find_map(|s| {
        let p = 1u128 << (64 + s);
        let m = p.div_ceil(c);
        (m < 1u128 << 64 && hi * (m * c - p) < p).then_some((m as u64, s))
    })
}

/// One fact a branch establishes: taking `edge` out of `block` means the
/// compare at statement `at` proved `x <cmp> bound`.
struct Test {
    block: usize,
    at: usize,
    edge: usize,
    cmp: BinOp,
    bound: Operand,
}

struct FnInfo<'a> {
    func: &'a MirFunction,
    preds: Vec<Vec<usize>>,
    /// local -> (block, stmt) of each write
    writes: HashMap<usize, Vec<(usize, usize)>>,
    tests: HashMap<usize, Vec<Test>>,
}

fn negate(op: BinOp) -> BinOp {
    match op {
        BinOp::Lt => BinOp::Ge,
        BinOp::Le => BinOp::Gt,
        BinOp::Gt => BinOp::Le,
        _ => BinOp::Lt,
    }
}

fn swap(op: BinOp) -> BinOp {
    match op {
        BinOp::Lt => BinOp::Gt,
        BinOp::Le => BinOp::Ge,
        BinOp::Gt => BinOp::Lt,
        _ => BinOp::Le,
    }
}

fn op_local(op: &Operand) -> Option<usize> {
    match op {
        Operand::Copy(l) | Operand::Move(l) => Some(l.0),
        _ => None,
    }
}

fn successors(bb: &BasicBlock) -> Vec<usize> {
    match bb.terminator.as_ref().map(|t| &t.kind) {
        Some(TerminatorKind::Goto { target }) => vec![target.0],
        Some(TerminatorKind::SwitchInt { targets, otherwise, .. }) => {
            targets.iter().map(|(_, b)| b.0).chain([otherwise.0]).collect()
        },
        _ => vec![],
    }
}

pub(crate) fn predecessors(func: &MirFunction) -> Vec<Vec<usize>> {
    let mut preds = vec![Vec::new(); func.basic_blocks.len()];
    for (b, bb) in func.basic_blocks.iter().enumerate() {
        for s in successors(bb) {
            if !preds[s].contains(&b) {
                preds[s].push(b);
            }
        }
    }
    preds
}

impl<'a> FnInfo<'a> {
    fn new(func: &'a MirFunction) -> Self {
        let mut writes: HashMap<usize, Vec<(usize, usize)>> = HashMap::default();
        for (b, bb) in func.basic_blocks.iter().enumerate() {
            for (i, st) in bb.statements.iter().enumerate() {
                if let StatementKind::Assign(l, _) = &st.kind {
                    writes.entry(l.0).or_default().push((b, i));
                }
            }
        }
        let mut info = Self { func, preds: predecessors(func), writes, tests: HashMap::default() };
        for (b, bb) in func.basic_blocks.iter().enumerate() {
            let Some(TerminatorKind::SwitchInt { discr, targets, otherwise }) =
                bb.terminator.as_ref().map(|t| &t.kind)
            else {
                continue;
            };
            // `1 -> then, otherwise -> else`, the shape the lowering emits
            let [(1, then)] = targets.as_slice() else { continue };
            if then == otherwise {
                continue;
            }
            if let Some(d) = op_local(discr) {
                info.collect_tests(b, bb.statements.len(), d, then.0, Some(otherwise.0), 0);
            }
        }
        info
    }

    /// Record what `d` (as defined in block `b` before statement `end`) being
    /// true / false says about the locals it compares.
    fn collect_tests(
        &mut self,
        b: usize,
        end: usize,
        d: usize,
        then: usize,
        els: Option<usize>,
        depth: u32,
    ) {
        let func = self.func;
        let Some(at) = func.basic_blocks[b].statements[..end]
            .iter()
            .rposition(|s| matches!(&s.kind, StatementKind::Assign(l, _) if l.0 == d))
        else {
            return;
        };
        let StatementKind::Assign(_, rv) = &func.basic_blocks[b].statements[at].kind else {
            return;
        };
        match rv {
            Rvalue::Use(op) if depth < 8 => {
                if let Some(n) = op_local(op) {
                    self.collect_tests(b, at, n, then, els, depth + 1);
                }
            },
            // both sides hold on the true edge; nothing is known on the false one
            Rvalue::BinaryOp(BinOp::And, l, r) if depth < 8 => {
                for n in [l, r].into_iter().filter_map(op_local) {
                    self.collect_tests(b, at, n, then, None, depth + 1);
                }
            },
            Rvalue::BinaryOp(op @ (BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge), l, r) => {
                for (x, bound, cmp) in [(l, r, *op), (r, l, swap(*op))] {
                    let Some(x) = op_local(x) else { continue };
                    let t = self.tests.entry(x).or_default();
                    t.push(Test { block: b, at, edge: then, cmp, bound: bound.clone() });
                    if let Some(edge) = els {
                        let cmp = negate(cmp);
                        t.push(Test { block: b, at, edge, cmp, bound: bound.clone() });
                    }
                }
            },
            _ => {},
        }
    }

    /// Does every path to statement `(b, i)` last leave `t.block` through
    /// `t.edge`, with no write to `x` since the compare?
    fn holds_at(&self, x: usize, t: &Test, b: usize, i: usize) -> bool {
        if b == t.block {
            return false;
        }
        let writes = self.writes.get(&x).map(Vec::as_slice).unwrap_or(&[]);
        if writes
            .iter()
            .any(|&(wb, wi)| (wb == t.block && wi >= t.at) || (wb == b && wi < i))
        {
            return false;
        }
        let mut seen = HashSet::default();
        let mut queue = VecDeque::from([b]);
        while let Some(n) = queue.pop_front() {
            if n == 0 {
                return false; // reachable from entry without the test
            }
            for &p in &self.preds[n] {
                if p == t.block {
                    if n != t.edge {
                        return false;
                    }
                } else if seen.insert(p) {
                    if seen.len() > GUARD_BFS_CAP || writes.iter().any(|&(wb, _)| wb == p) {
                        return false;
                    }
                    queue.push_back(p);
                }
            }
        }
        true
    }
}

/// Run the analysis. `is_num(func, local)` is the number analysis: only proven
/// numbers are candidates.
pub fn analyze(functions: &[MirFunction], is_num: &dyn Fn(&str, usize) -> bool) -> Ranges {
    let mut out = Ranges::default();
    // dense ids: base[f] + local
    let mut base = Vec::with_capacity(functions.len());
    let mut total = 0usize;
    let mut index: HashMap<&str, usize> = HashMap::default();
    for (f, func) in functions.iter().enumerate() {
        base.push(total);
        total += func.next_local();
        index.insert(func.name.as_str(), f);
    }
    let mut eqs: Vec<(usize, Expr)> = Vec::new();
    let mut thresholds: Vec<Vec<i64>> = Vec::with_capacity(functions.len());
    let mut owner = vec![0usize; total];

    for (f, func) in functions.iter().enumerate() {
        let info = FnInfo::new(func);
        owner[base[f]..base[f] + func.next_local()].fill(f);
        let nums: Vec<bool> = (0..func.next_local()).map(|l| is_num(&func.name, l)).collect();
        let opnd = |op: &Operand| match op {
            Operand::Copy(l) | Operand::Move(l) if nums[l.0] => Opnd::L(base[f] + l.0),
            op => int_literal_value(op).map_or(Opnd::Bad, Opnd::C),
        };
        let guards = |op: &Operand, b: usize, i: usize| -> Vec<Guard> {
            let Some(x) = op_local(op) else { return Vec::new() };
            let Some(tests) = info.tests.get(&x) else { return Vec::new() };
            tests
                .iter()
                .map(|t| (t, opnd(&t.bound)))
                .filter(|(t, bound)| !matches!(bound, Opnd::Bad) && info.holds_at(x, t, b, i))
                .map(|(t, bound)| Guard { cmp: t.cmp, bound })
                .collect()
        };
        let mut th: Vec<i64> = info
            .tests
            .values()
            .flatten()
            .filter_map(|t| int_literal_value(&t.bound))
            .filter(|c| c.abs() < LIM)
            .flat_map(|c| [c - 1, c, c + 1])
            .collect();
        // `% c` settles at `c - 1`
        th.extend(func.basic_blocks.iter().flat_map(|bb| &bb.statements).filter_map(|s| {
            match &s.kind {
                StatementKind::Assign(_, Rvalue::BinaryOp(BinOp::Rem, _, c)) => {
                    int_literal_value(c).filter(|c| (2..LIM).contains(c)).map(|c| c - 1)
                },
                _ => None,
            }
        }));
        th.sort_unstable();
        th.dedup();
        thresholds.push(th);

        for (b, bb) in func.basic_blocks.iter().enumerate() {
            // locals currently holding `x % c` / a multiple of `c` in this block
            let mut rems: HashMap<usize, (usize, i64)> = HashMap::default();
            let mut mults: HashMap<usize, i64> = HashMap::default();
            for (i, st) in bb.statements.iter().enumerate() {
                let StatementKind::Assign(dest, rv) = &st.kind else { continue };
                let (mut new_rem, mut new_mult) = (None, None);
                let rem_of = |r: &Operand| op_local(r).and_then(|l| rems.get(&l)).copied();
                let expr = match rv {
                    Rvalue::Use(op) => {
                        new_rem = rem_of(op);
                        new_mult = op_local(op).and_then(|l| mults.get(&l)).copied();
                        Expr::Use(opnd(op))
                    },
                    Rvalue::UnaryOp(UnOp::Neg, op) => Expr::Neg(opnd(op)),
                    Rvalue::BinaryOp(BinOp::Div, a, c) => {
                        let m = op_local(a).and_then(|l| mults.get(&l)).copied();
                        match int_literal_value(c) {
                            Some(c) if m == Some(c) => {
                                out.exact_div.insert(rv as *const Rvalue as usize);
                                Expr::ExactDiv(opnd(a), c)
                            },
                            _ => Expr::Top,
                        }
                    },
                    Rvalue::BinaryOp(BinOp::Sub, x, r)
                        if rem_of(r).is_some_and(|(y, _)| op_local(x) == Some(y)) =>
                    {
                        new_mult = rem_of(r).map(|(_, c)| c);
                        Expr::MultipleOf(opnd(x))
                    },
                    Rvalue::BinaryOp(
                        op @ (BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Rem),
                        l,
                        r,
                    ) => {
                        if let (BinOp::Rem, Some(x), Some(c)) =
                            (op, op_local(l), int_literal_value(r))
                        {
                            new_rem = (c > 1).then_some((x, c));
                        }
                        if nums[dest.0] {
                            Expr::Bin(*op, opnd(l), opnd(r), guards(l, b, i), guards(r, b, i))
                        } else {
                            Expr::Top
                        }
                    },
                    Rvalue::Call { func: Operand::Constant(Constant::Function(name)), args } => {
                        match index.get(name.as_str()) {
                            Some(&g) => {
                                let callee = &functions[g];
                                for (j, a) in args.iter().take(callee.arg_count).enumerate() {
                                    if is_num(&callee.name, j + 1) {
                                        eqs.push((base[g] + j + 1, Expr::Use(opnd(a))));
                                    }
                                }
                                Expr::Use(if is_num(&callee.name, 0) {
                                    Opnd::L(base[g])
                                } else {
                                    Opnd::Bad
                                })
                            },
                            None => Expr::Top,
                        }
                    },
                    _ => Expr::Top,
                };
                // `dest` is overwritten: forget what it held or related to
                rems.remove(&dest.0);
                mults.remove(&dest.0);
                rems.retain(|_, (x, _)| *x != dest.0);
                if let Some((x, c)) = new_rem.filter(|(x, _)| *x != dest.0) {
                    rems.insert(dest.0, (x, c));
                }
                if let Some(c) = new_mult {
                    mults.insert(dest.0, c);
                }
                if nums[dest.0] {
                    eqs.push((base[f] + dest.0, expr));
                }
            }
        }
    }

    let get = |s: &[R], o: &Opnd| match o {
        Opnd::L(id) => s[*id],
        Opnd::C(v) => fin(*v as i128, *v as i128),
        Opnd::Bad => R::Top,
    };
    let refine = |s: &[R], o: &Opnd, gs: &[Guard]| {
        let mut r = get(s, o);
        for g in gs {
            let bound = get(s, &g.bound);
            if bound == R::Bot {
                return R::Bot; // the compare itself is never reached
            }
            let (R::Iv(lo, hi), R::Iv(bl, bh)) = (r, bound) else { continue };
            let (lo, hi) = match g.cmp {
                BinOp::Lt if finite(bh) => (lo, hi.min(bh - 1)),
                BinOp::Le if finite(bh) => (lo, hi.min(bh)),
                BinOp::Gt if finite(bl) => (lo.max(bl + 1), hi),
                BinOp::Ge if finite(bl) => (lo.max(bl), hi),
                _ => (lo, hi),
            };
            if lo > hi {
                return R::Bot;
            }
            r = R::Iv(lo, hi);
        }
        r
    };
    let eval = |s: &[R], e: &Expr| match e {
        Expr::Use(o) => get(s, o),
        Expr::Neg(o) => neg(get(s, o)),
        Expr::Top => R::Top,
        Expr::MultipleOf(x) => match get(s, x) {
            R::Iv(lo, hi) => R::Iv(lo.min(0), hi.max(0)),
            r => r,
        },
        Expr::ExactDiv(x, c) => match get(s, x) {
            R::Iv(lo, hi) => {
                let d = |v: i64| if finite(v) { v / c } else { v };
                R::Iv(d(lo), d(hi))
            },
            r => r,
        },
        Expr::Bin(op, l, r, gl, gr) => {
            let (a, b) = (refine(s, l, gl), refine(s, r, gr));
            match op {
                BinOp::Add => add(a, b),
                BinOp::Sub => add(a, neg(b)),
                BinOp::Mul => mul(a, b),
                _ => match r {
                    Opnd::C(c) if *c != 0 && *c != -1 => rem(a, *c),
                    _ => R::Top,
                },
            }
        },
    };

    // dependents: which equations re-run when a local changes
    let mut deps: Vec<Vec<u32>> = vec![Vec::new(); total];
    for (n, (_, e)) in eqs.iter().enumerate() {
        let mut dep = |o: &Opnd| {
            if let Opnd::L(id) = o {
                deps[*id].push(n as u32);
            }
        };
        match e {
            Expr::Use(o) | Expr::Neg(o) | Expr::MultipleOf(o) | Expr::ExactDiv(o, _) => dep(o),
            Expr::Bin(_, l, r, gl, gr) => {
                dep(l);
                dep(r);
                gl.iter().chain(gr).for_each(|g| dep(&g.bound));
            },
            Expr::Top => {},
        }
    }

    // Every live cycle passes through a local with several writers, so only
    // those need widening; widening the temporaries in between would overshoot
    // bounds the cycle itself respects.
    let mut writers = vec![0u32; total];
    for (dest, _) in &eqs {
        writers[*dest] += 1;
    }
    // ascending phase, with widening
    let mut state = vec![R::Bot; total];
    let mut grown = vec![0u32; total];
    let mut queued = vec![true; eqs.len()];
    let mut work: VecDeque<u32> = (0..eqs.len() as u32).collect();
    while let Some(n) = work.pop_front() {
        queued[n as usize] = false;
        let (dest, e) = &eqs[n as usize];
        let old = state[*dest];
        let mut new = join(old, eval(&state, e));
        if new == old {
            continue;
        }
        grown[*dest] += 1;
        if writers[*dest] > 1 && grown[*dest] > WIDEN_AFTER {
            if let (R::Iv(ol, oh), R::Iv(nl, nh)) = (old, new) {
                let hard = grown[*dest] > WIDEN_HARD;
                let th: &[i64] = if hard { &[] } else { &thresholds[owner[*dest]] };
                let up = || th.iter().copied().find(|&t| t >= nh).unwrap_or(POS);
                let down = || th.iter().rev().copied().find(|&t| t <= nl).unwrap_or(NEG);
                new = R::Iv(if nl < ol { down() } else { nl }, if nh > oh { up() } else { nh });
            }
        }
        state[*dest] = new;
        for &d in &deps[*dest] {
            if !std::mem::replace(&mut queued[d as usize], true) {
                work.push_back(d);
            }
        }
    }
    // Descending phase: recomputing from a post-fixpoint stays sound, and
    // recovers bounds widening overshot (loop limits that aren't literals).
    for _ in 0..3 {
        let mut next = vec![R::Bot; total];
        for (dest, e) in &eqs {
            next[*dest] = join(next[*dest], eval(&state, e));
        }
        state = next;
    }

    for (f, func) in functions.iter().enumerate() {
        let ints = (0..func.next_local())
            .filter_map(|l| match state[base[f] + l] {
                R::Iv(lo, hi) => Some((l, (lo, hi))),
                _ => None,
            })
            .collect();
        out.ints.insert(func.name.clone(), ints);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_magic_is_exact_at_the_edges() {
        for (hi, c) in [(10_000_000i64, 7i64), (65520 * 65520, 65521), (199_999, 97), (1 << 31, 3)]
        {
            let (m, s) = small_magic(hi, c).expect("should fit");
            let near_multiples = (0..=2000).flat_map(|k| {
                let q = (hi / c) * k / 2000 * c;
                [q - 1, q, q + 1]
            });
            let xs = (0..2000).chain(hi - 2000..=hi).chain(near_multiples);
            for x in xs.filter(|x| (0..=hi).contains(x)) {
                let p = (x as u64).checked_mul(m).expect("no overflow in range");
                assert_eq!((p >> s) as i64, x / c, "{x} / {c}");
            }
        }
        assert!(small_magic(LIM, 1_000_003).is_none());
    }

    #[test]
    fn high_magic_is_exact_at_the_edges() {
        for (hi, c) in [(11_000_000_000i64, 104_729i64), (1 << 47, 2_147_483_647), (LIM, 3), (LIM, 1_000_003)] {
            let (m, s) = high_magic(hi, c).expect("should fit");
            let near_multiples = (0..=2000).flat_map(|k| {
                let q = (hi / c) / 2000 * k * c;
                [q - 1, q, q + 1]
            });
            let xs = (0..2000).chain(hi - 2000..=hi).chain(near_multiples);
            for x in xs.filter(|x| (0..=hi).contains(x)) {
                let q = ((x as u128 * m as u128) >> 64) as u64 >> s;
                assert_eq!(q as i64, x / c, "{x} / {c}");
            }
        }
    }

    #[test]
    fn open_ended_values_only_take_small_steps() {
        let acc = R::Iv(0, POS);
        assert_eq!(add(acc, R::Iv(0, 6)), R::Iv(0, POS));
        assert_eq!(add(acc, acc), R::Top);
        assert_eq!(add(acc, R::Iv(0, MAX_STEP + 1)), R::Top);
        assert_eq!(mul(acc, R::Iv(2, 2)), R::Top);
        assert_eq!(rem(acc, 7), R::Iv(0, 6));
        assert_eq!(add(R::Iv(LIM, LIM), R::Iv(1, 1)), R::Top);
    }
}
