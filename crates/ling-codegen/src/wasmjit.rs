//! MIR → WebAssembly JIT for the browser runtime.
//!
//! The browser has no Cranelift JIT, so programs ran on the tree-walking
//! interpreter there. This backend emits one wasm module from the same MIR, with
//! the same number typing (`numtype::analyze_native`) and the same runtime shims
//! (`src/runtime/jit_abi.rs`) as the Cranelift JIT. The host instantiates it next to
//! the engine: it shares the engine's memory and imports the shims as plain wasm
//! functions, so calls between the two never go through JavaScript.
//!
//! Differences from the Cranelift translation:
//! * control flow is rebuilt as structured wasm (Ramsey, "Beyond Relooper"); a
//!   function with an irreducible graph is left to the interpreter;
//! * a local whose every appearance is inside one basic block lives in a pooled
//!   slot and is released right after its last use (wasm allows 50 000 locals, and a
//!   game's frame closure has more temporaries than that).

use crate::cranelift::numtype::{self, int_literal_value, MathFn, NumberTypes};
use crate::cranelift::runtime::{TAG_FALSE, TAG_TRUE, TAG_UNIT};
use crate::cranelift::translate::{canonical_math_name, consume_sites, consumes_list_arg0, max_local_index};
use ling_ast::ast::{BinOp, UnOp};
use ling_mir::ir::*;
use std::collections::{HashMap, HashSet};

/// Runtime shims, imported in this order as `r.<index>`.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
enum Rt {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    Neg,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Free,
    Retain,
    StrLen,
    ListNew,
    ListPush,
    ListGet,
    ListSet,
    TimeNow,
    Sin,
    Cos,
    Round,
    Builtin,
}

/// The shim names (jit_abi.rs) in import order.
pub const SHIMS: &[&str] = &[
    "add", "sub", "mul", "div", "rem", "neg", "eq", "ne", "lt", "le", "gt", "ge", "free", "retain", "str_len", "list_new",
    "list_push", "list_get", "list_set", "time_now", "sin", "cos", "round", "builtin",
];

/// Module functions before the program's own: `release(handle)` and `retained(handle) -> handle`.
const HELPERS: usize = 2;
const RELEASE: u32 = SHIMS.len() as u32;
const RETAINED: u32 = RELEASE + 1;

const I32: u8 = 0x7F;
const I64: u8 = 0x7E;
const F64: u8 = 0x7C;

fn shim_sig(i: usize) -> (&'static [u8], u8) {
    match SHIMS[i] {
        "free" | "retain" | "str_len" => (&[I64], I64),
        "list_new" | "time_now" => (&[], I64),
        "list_set" => (&[I64, I64, I64], I64),
        "sin" | "cos" | "round" => (&[F64], F64),
        "builtin" => (&[I32, I32, I32, I32], I64),
        _ => (&[I64, I64], I64),
    }
}

/// What the generated code needs from the host while compiling.
pub struct Host<'a> {
    /// A permanent handle for a string literal.
    pub literal: &'a mut dyn FnMut(&str) -> u64,
    /// A permanent address of a builtin's name bytes.
    pub name_ptr: &'a mut dyn FnMut(&str) -> u32,
    /// A permanent 8-aligned buffer of `args_cap` `u64`s for builtin arguments. The
    /// builtin shim decodes them before anything else runs, so one buffer serves all.
    pub args_buf: u32,
    pub args_cap: usize,
    /// A permanent zeroed 8-aligned buffer of that many `u64`s.
    pub frame: &'a mut dyn FnMut(usize) -> u32,
}

pub struct Module {
    pub bytes: Vec<u8>,
    pub functions: usize,
    /// Functions left to the interpreter, and why.
    pub skipped: Vec<String>,
    pub max_locals: usize,
    /// bytes of the largest function body (engines refuse one over 7.6 MB)
    pub max_body: usize,
}

fn uleb(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let b = (v & 0x7F) as u8;
        v >>= 7;
        if v == 0 {
            out.push(b);
            return;
        }
        out.push(b | 0x80);
    }
}

fn sleb(out: &mut Vec<u8>, mut v: i64) {
    loop {
        let b = (v & 0x7F) as u8;
        v >>= 7;
        if (v == 0 && b & 0x40 == 0) || (v == -1 && b & 0x40 != 0) {
            out.push(b);
            return;
        }
        out.push(b | 0x80);
    }
}

fn section(out: &mut Vec<u8>, id: u8, body: &[u8]) {
    out.push(id);
    uleb(out, body.len() as u64);
    out.extend_from_slice(body);
}

fn name(out: &mut Vec<u8>, s: &str) {
    uleb(out, s.len() as u64);
    out.extend_from_slice(s.as_bytes());
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Repr {
    Boxed,
    Int,
    Float,
}

struct FnSig {
    index: u32,
    params: Vec<Repr>,
    ret: Repr,
}

fn repr(nt: &NumberTypes, f: &str, l: usize) -> Repr {
    if nt.local_is_int(f, l) {
        Repr::Int
    } else if nt.local_is_float(f, l) {
        Repr::Float
    } else {
        Repr::Boxed
    }
}

fn vt(r: Repr) -> u8 {
    if r == Repr::Float {
        F64
    } else {
        I64
    }
}

/// Compile `functions` (rewritten in place by the number analysis) into one module
/// exporting the entry as `run`.
pub fn compile(functions: &mut [MirFunction], host: &mut Host) -> Result<Module, String> {
    let nt = numtype::analyze_native(functions);
    let functions: &[MirFunction] = functions;
    let mut skipped = Vec::new();
    let mut cfgs: Vec<Option<Cfg>> = Vec::with_capacity(functions.len());
    for f in functions {
        match Cfg::build(f) {
            Ok(c) => cfgs.push(Some(c)),
            Err(e) => {
                skipped.push(format!("{}: {e}", f.name));
                cfgs.push(None);
            },
        }
    }
    let mut sigs: HashMap<&str, FnSig> = HashMap::new();
    let mut order: Vec<usize> = Vec::new();
    for (i, f) in functions.iter().enumerate() {
        if cfgs[i].is_none() {
            continue;
        }
        let index = (SHIMS.len() + HELPERS + order.len()) as u32;
        let params = (1..=f.arg_count).map(|l| repr(&nt, &f.name, l)).collect();
        sigs.insert(&f.name, FnSig { index, params, ret: repr(&nt, &f.name, 0) });
        order.push(i);
    }
    let entry_index = ["__main__", "main", "start", "เริ่ม"]
        .iter()
        .find_map(|n| sigs.get(n))
        .filter(|s| s.params.is_empty())
        .ok_or("no compiled entry point")?
        .index;

    let entry_name = functions.iter().map(|f| f.name.as_str()).find(|n| sigs.get(n).is_some_and(|s| s.index == entry_index)).unwrap_or("");
    let once = run_once(functions, entry_name);

    let mut types: Vec<(Vec<u8>, Option<u8>)> = Vec::new();
    let mut type_ix: HashMap<(Vec<u8>, Option<u8>), u32> = HashMap::new();
    let mut type_of = |p: Vec<u8>, r: Option<u8>| -> u32 {
        *type_ix.entry((p.clone(), r)).or_insert_with(|| {
            types.push((p, r));
            types.len() as u32 - 1
        })
    };

    let mut imports = Vec::new();
    uleb(&mut imports, SHIMS.len() as u64 + 1);
    name(&mut imports, "e");
    name(&mut imports, "mem");
    imports.extend_from_slice(&[0x02, if cfg!(target_feature = "atomics") { 0x03 } else { 0x00 }]);
    uleb(&mut imports, 0);
    if cfg!(target_feature = "atomics") {
        uleb(&mut imports, 65536);
    }
    for i in 0..SHIMS.len() {
        let (p, r) = shim_sig(i);
        let t = type_of(p.to_vec(), Some(r));
        name(&mut imports, "r");
        name(&mut imports, &i.to_string());
        imports.push(0x00);
        uleb(&mut imports, t as u64);
    }

    let mut funcs = Vec::new();
    uleb(&mut funcs, (HELPERS + order.len()) as u64 + 1);
    let mut code = Vec::new();
    uleb(&mut code, (HELPERS + order.len()) as u64 + 1);
    for (ret, shim) in [(None, Rt::Free), (Some(I64), Rt::Retain)] {
        uleb(&mut funcs, type_of(vec![I64], ret) as u64);
        // a heap handle has tag kind 3 to 10: one unsigned range check
        let mut b = vec![0, 0x20, 0, 0x42];
        sleb(&mut b, 0x7F03_0000_0000_0000);
        b.extend_from_slice(&[0x7D, 0x42]);
        sleb(&mut b, 0x0008_0000_0000_0000);
        b.extend_from_slice(&[0x54, 0x04, ret.unwrap_or(0x40), 0x20, 0, 0x10, shim as u8]);
        b.extend_from_slice(if ret.is_some() { &[0x05, 0x20, 0, 0x0B, 0x0B] } else { &[0x1A, 0x0B, 0x0B] });
        uleb(&mut code, b.len() as u64);
        code.extend_from_slice(&b);
    }
    let (mut max_locals, mut max_body) = (0, 0);
    for &i in &order {
        let f = &functions[i];
        let s = &sigs[f.name.as_str()];
        uleb(&mut funcs, type_of(s.params.iter().map(|r| vt(*r)).collect(), Some(vt(s.ret))) as u64);
        let mut g = Gen::new(f, &nt, &sigs, cfgs[i].as_ref().unwrap(), host, once.contains(&f.name.as_str()));
        g.function()?;
        max_locals = max_locals.max(g.types.len());
        if g.types.len() > 50_000 {
            return Err(format!("{} needs {} locals", f.name, g.types.len()));
        }
        let mut body = Vec::with_capacity(g.out.len() + 64);
        let mut runs: Vec<(u64, u8)> = Vec::new();
        for &t in &g.types[f.arg_count..] {
            match runs.last_mut() {
                Some((n, u)) if *u == t => *n += 1,
                _ => runs.push((1, t)),
            }
        }
        uleb(&mut body, runs.len() as u64);
        for (n, t) in runs {
            uleb(&mut body, n);
            body.push(t);
        }
        body.extend_from_slice(&g.out);
        max_body = max_body.max(body.len());
        uleb(&mut code, body.len() as u64);
        code.extend_from_slice(&body);
    }
    // run(): call the entry, drop its value
    uleb(&mut funcs, type_of(vec![], None) as u64);
    let mut run = vec![0u8, 0x10];
    uleb(&mut run, entry_index as u64);
    run.extend_from_slice(&[0x1A, 0x0B]);
    uleb(&mut code, run.len() as u64);
    code.extend_from_slice(&run);

    let mut ty = Vec::new();
    uleb(&mut ty, types.len() as u64);
    for (p, r) in &types {
        ty.push(0x60);
        uleb(&mut ty, p.len() as u64);
        ty.extend_from_slice(p);
        uleb(&mut ty, r.is_some() as u64);
        ty.extend(r);
    }
    let mut exports = vec![1u8];
    name(&mut exports, "run");
    exports.push(0);
    uleb(&mut exports, (SHIMS.len() + HELPERS + order.len()) as u64);

    // function names, for the browser's profiler and traces
    let mut fnames = Vec::new();
    uleb(&mut fnames, order.len() as u64);
    for (k, &i) in order.iter().enumerate() {
        uleb(&mut fnames, (SHIMS.len() + HELPERS + k) as u64);
        name(&mut fnames, &format!("ling:{}", functions[i].name));
    }
    let mut names = Vec::new();
    name(&mut names, "name");
    section(&mut names, 1, &fnames);

    let mut bytes = vec![0, 0x61, 0x73, 0x6D, 1, 0, 0, 0];
    section(&mut bytes, 1, &ty);
    section(&mut bytes, 2, &imports);
    section(&mut bytes, 3, &funcs);
    section(&mut bytes, 7, &exports);
    section(&mut bytes, 10, &code);
    section(&mut bytes, 0, &names);
    Ok(Module { bytes, functions: order.len(), skipped, max_locals, max_body })
}

/// The entry, and functions whose only mention in the program is one call from such a
/// function: never on the stack twice.
fn run_once<'a>(functions: &'a [MirFunction], entry: &'a str) -> HashSet<&'a str> {
    let mut sites: HashMap<&str, Vec<&str>> = HashMap::new();
    for f in functions {
        for st in f.basic_blocks.iter().flat_map(|b| &b.statements) {
            let StatementKind::Assign(_, rv) = &st.kind else { continue };
            let mut see = |o: &'a Operand| {
                if let Operand::Constant(Constant::Function(n)) = o {
                    sites.entry(n.as_str()).or_default().push(&f.name);
                }
            };
            match rv {
                Rvalue::Use(o) | Rvalue::UnaryOp(_, o) => see(o),
                Rvalue::BinaryOp(_, a, b) | Rvalue::GetIndex(a, b) => [a, b].into_iter().for_each(see),
                Rvalue::Call { func, args } => std::iter::once(func).chain(args).for_each(see),
                Rvalue::Aggregate(_, os) => os.iter().for_each(see),
                _ => {},
            }
        }
    }
    let mut once = HashSet::from([entry]);
    if sites.contains_key(entry) {
        return HashSet::new();
    }
    loop {
        let more: Vec<&str> = functions
            .iter()
            .map(|f| f.name.as_str())
            .filter(|n| !once.contains(n) && sites.get(n).is_some_and(|s| s.len() == 1 && once.contains(s[0])))
            .collect();
        if more.is_empty() {
            return once;
        }
        once.extend(more);
    }
}

// ─── control flow ───────────────────────────────────────────────────────────

struct Cfg {
    /// reverse postorder number, `usize::MAX` when unreachable
    rpo: Vec<usize>,
    /// reached by two or more forward edges
    merge: Vec<bool>,
    /// target of a back edge
    header: Vec<bool>,
    /// dominator-tree children that are merge points, by rising rpo
    merges_of: Vec<Vec<usize>>,
}

/// (then, else) of a terminator, as the Cranelift translation reads it.
fn targets(t: &Terminator) -> (Option<usize>, Option<usize>) {
    match &t.kind {
        TerminatorKind::Goto { target } => (Some(target.0), None),
        TerminatorKind::SwitchInt { targets, otherwise, .. } => {
            let hit = |v: i64| targets.iter().find(|(c, _)| *c == v).map(|(_, b)| b.0);
            match hit(1) {
                Some(t) => (Some(t), Some(hit(0).unwrap_or(otherwise.0))),
                None => (Some(otherwise.0), None),
            }
        },
        _ => (None, None),
    }
}

fn succs(b: &BasicBlock) -> Vec<usize> {
    let (a, c) = b.terminator.as_ref().map_or((None, None), targets);
    a.into_iter().chain(c).collect()
}

impl Cfg {
    fn build(f: &MirFunction) -> Result<Cfg, String> {
        let n = f.basic_blocks.len();
        let mut post = Vec::with_capacity(n);
        let mut seen = vec![false; n];
        let mut stack: Vec<(usize, Vec<usize>)> = vec![(0, succs(&f.basic_blocks[0]))];
        seen[0] = true;
        while let Some((b, rest)) = stack.last_mut() {
            match rest.pop() {
                Some(s) if !seen[s] => {
                    seen[s] = true;
                    stack.push((s, succs(&f.basic_blocks[s])));
                },
                Some(_) => {},
                None => {
                    post.push(*b);
                    stack.pop();
                },
            }
        }
        post.reverse();
        let mut rpo = vec![usize::MAX; n];
        for (i, &b) in post.iter().enumerate() {
            rpo[b] = i;
        }
        let mut preds: Vec<Vec<usize>> = vec![vec![]; n];
        for &b in &post {
            for s in succs(&f.basic_blocks[b]) {
                preds[s].push(b);
            }
        }
        // Cooper, Harvey & Kennedy
        let mut idom = vec![usize::MAX; n];
        idom[0] = 0;
        let mut changed = true;
        while changed {
            changed = false;
            for &b in &post[1..] {
                let mut d = usize::MAX;
                for &p in &preds[b] {
                    if idom[p] == usize::MAX {
                        continue;
                    }
                    if d == usize::MAX {
                        d = p;
                        continue;
                    }
                    let (mut x, mut y) = (p, d);
                    while x != y {
                        while rpo[x] > rpo[y] {
                            x = idom[x];
                        }
                        while rpo[y] > rpo[x] {
                            y = idom[y];
                        }
                    }
                    d = x;
                }
                if idom[b] != d {
                    idom[b] = d;
                    changed = true;
                }
            }
        }
        let (mut merge, mut header) = (vec![false; n], vec![false; n]);
        let mut merges_of = vec![vec![]; n];
        for &b in &post {
            let mut forward = 0;
            for &p in &preds[b] {
                if rpo[p] < rpo[b] {
                    forward += 1;
                    continue;
                }
                header[b] = true;
                let mut x = p;
                while rpo[x] > rpo[b] {
                    x = idom[x];
                }
                if x != b {
                    return Err("irreducible control flow".into());
                }
            }
            if forward >= 2 {
                merge[b] = true;
                merges_of[idom[b]].push(b);
            }
        }
        Ok(Cfg { rpo, merge, header, merges_of })
    }
}

enum Act {
    Tree(usize),
    Branch(usize, usize),
    Else,
    End,
}

#[derive(PartialEq)]
enum Label {
    Block(usize),
    Loop(usize),
    If,
}

// ─── one function ───────────────────────────────────────────────────────────

#[derive(Clone, Copy)]
struct Slot {
    ix: u32,
    /// temporaries: holds a value (that is still its own to release)
    live: bool,
}

/// A function that runs once (`run_once`) can keep its variables in a fixed buffer. A game's main
/// loop has tens of thousands; browsers track every wasm local at every branch, which
/// took 2 GB to compile. Only the `KEEP` most mentioned stay wasm locals.
const KEEP: usize = 600;
const SPILLED: u32 = 1 << 24;

const NO_SLOT: Slot = Slot { ix: u32::MAX, live: false };

struct Gen<'a, 'h, 'c> {
    f: &'a MirFunction,
    nt: &'a NumberTypes,
    sigs: &'a HashMap<&'a str, FnSig>,
    cfg: &'a Cfg,
    host: &'c mut Host<'h>,
    out: Vec<u8>,
    /// wasm type of every wasm local, parameters first
    types: Vec<u8>,
    reprs: Vec<Repr>,
    bools: Vec<bool>,
    nums: Vec<bool>,
    slots: Vec<Slot>,
    /// block-local temporary?
    temp: Vec<bool>,
    /// where a temporary last appears (statement index; the terminator is one past the end)
    last: Vec<usize>,
    /// how often the current statement reads each local
    reads_here: HashMap<usize, u32>,
    pos: usize,
    pool_i: Vec<u32>,
    pool_f: Vec<u32>,
    /// function-wide locals to start as unit
    init: Vec<u32>,
    /// function-wide locals that may own a box: released at every return
    sweep: Vec<u32>,
    consumable: HashSet<usize>,
    s0: u32,
    s1: u32,
    /// spilled slot `SPILLED + k`: its type, at `frame + 8k`
    spilled: Vec<u8>,
    frame: u32,
    store_i: u32,
    store_f: u32,
    labels: Vec<Label>,
}

fn op_local(o: &Operand) -> Option<usize> {
    match o {
        Operand::Copy(l) | Operand::Move(l) => Some(l.0),
        _ => None,
    }
}

/// The locals a statement reads (only `Assign` is translated, as in the Cranelift backend).
fn reads(kind: &StatementKind, mut hit: impl FnMut(usize)) {
    let StatementKind::Assign(_, rv) = kind else { return };
    let mut op = |o: &Operand| {
        if let Some(l) = op_local(o) {
            hit(l)
        }
    };
    match rv {
        Rvalue::Use(o) | Rvalue::UnaryOp(_, o) => op(o),
        Rvalue::BinaryOp(_, a, b) | Rvalue::GetIndex(a, b) => {
            op(a);
            op(b);
        },
        Rvalue::Call { args: os, .. } | Rvalue::Aggregate(_, os) => os.iter().for_each(op),
        _ => {},
    }
}

impl<'a, 'h, 'c> Gen<'a, 'h, 'c> {
    fn new(
        f: &'a MirFunction,
        nt: &'a NumberTypes,
        sigs: &'a HashMap<&'a str, FnSig>,
        cfg: &'a Cfg,
        host: &'c mut Host<'h>,
        entry: bool,
    ) -> Self {
        let n = (max_local_index(f) + 1).max(f.next_local());
        let reprs: Vec<Repr> = (0..n).map(|l| repr(nt, &f.name, l)).collect();
        let bools: Vec<bool> = (0..n).map(|l| nt.operand_is_bool(&f.name, &Operand::Copy(Local(l)))).collect();
        let nums: Vec<bool> = (0..n).map(|l| nt.local_is_num(&f.name, l)).collect();
        // block-local: every appearance in one reachable block, the first one a write
        const NONE: usize = usize::MAX;
        let mut home = vec![NONE; n];
        let mut temp = vec![true; n];
        let mut last = vec![0usize; n];
        let mut uses = vec![0u32; n];
        temp[..=f.arg_count].fill(false);
        for (b, bb) in f.basic_blocks.iter().enumerate() {
            if cfg.rpo[b] == NONE {
                continue;
            }
            let mut see = |l: usize, at: usize, write: bool| {
                if home[l] == NONE {
                    home[l] = b;
                    temp[l] &= write;
                } else if home[l] != b {
                    temp[l] = false;
                }
                last[l] = at;
                uses[l] += 1;
            };
            for (i, st) in bb.statements.iter().enumerate() {
                reads(&st.kind, |l| see(l, i, false));
                if let StatementKind::Assign(d, _) = &st.kind {
                    see(d.0, i, true);
                }
            }
            if let Some(Terminator { kind: TerminatorKind::SwitchInt { discr, .. }, .. }) = &bb.terminator {
                if let Some(l) = op_local(discr) {
                    see(l, bb.statements.len(), false);
                }
            }
        }
        let mut g = Gen {
            f,
            nt,
            sigs,
            cfg,
            host,
            out: Vec::new(),
            types: (1..=f.arg_count).map(|l| vt(reprs[l])).collect(),
            slots: vec![NO_SLOT; n],
            init: vec![],
            sweep: vec![],
            consumable: consume_sites(f),
            temp,
            last,
            reads_here: HashMap::new(),
            pos: 0,
            pool_i: vec![],
            pool_f: vec![],
            s0: 0,
            s1: 0,
            spilled: vec![],
            frame: 0,
            store_i: 0,
            store_f: 0,
            labels: vec![],
            reprs,
            bools,
            nums,
        };
        g.s0 = g.new_local(I64);
        g.s1 = g.new_local(I64);
        let wide = |g: &Self, l: usize| !g.temp[l] && (l == 0 || home[l] != NONE);
        let mut ranked: Vec<usize> = if entry && f.arg_count == 0 { (0..n).filter(|&l| wide(&g, l)).collect() } else { vec![] };
        ranked.sort_by_key(|&l| std::cmp::Reverse(uses[l]));
        let mut cold = vec![false; n];
        for &l in ranked.iter().skip(KEEP) {
            cold[l] = true;
        }
        if ranked.len() > KEEP {
            g.store_i = g.new_local(I64);
            g.store_f = g.new_local(F64);
            g.frame = (g.host.frame)(ranked.len() - KEEP);
        }
        for l in 0..n {
            let param = (1..=f.arg_count).contains(&l);
            if param {
                g.slots[l].ix = l as u32 - 1;
            } else if cold[l] {
                g.spilled.push(vt(g.reprs[l]));
                g.slots[l].ix = SPILLED + g.spilled.len() as u32 - 1;
            } else if wide(&g, l) {
                g.slots[l].ix = g.new_local(vt(g.reprs[l]));
            } else {
                continue;
            }
            let ix = g.slots[l].ix;
            if !param && g.reprs[l] == Repr::Boxed {
                g.init.push(ix);
            }
            if l != 0 && g.boxed(l) {
                g.sweep.push(ix);
            }
        }
        g
    }

    fn new_local(&mut self, t: u8) -> u32 {
        self.types.push(t);
        self.types.len() as u32 - 1
    }

    /// May this local hold a heap box?
    fn boxed(&self, l: usize) -> bool {
        self.reprs[l] == Repr::Boxed && !self.bools[l]
    }

    fn b(&mut self, b: u8) {
        self.out.push(b);
    }
    fn bs(&mut self, b: &[u8]) {
        self.out.extend_from_slice(b);
    }
    fn bx(&mut self, b: u8, x: u32) {
        self.out.push(b);
        uleb(&mut self.out, x as u64);
    }
    fn get(&mut self, x: u32) {
        if x < SPILLED {
            return self.bx(0x20, x);
        }
        let k = x - SPILLED;
        self.i32c(0);
        self.bs(&[if self.spilled[k as usize] == F64 { 0x2B } else { 0x29 }, 3]);
        uleb(&mut self.out, (self.frame + 8 * k) as u64);
    }
    fn set(&mut self, x: u32) {
        if x < SPILLED {
            return self.bx(0x21, x);
        }
        let k = x - SPILLED;
        let (tmp, op) = if self.spilled[k as usize] == F64 { (self.store_f, 0x39) } else { (self.store_i, 0x37) };
        self.bx(0x21, tmp);
        self.i32c(0);
        self.bx(0x20, tmp);
        self.bs(&[op, 3]);
        uleb(&mut self.out, (self.frame + 8 * k) as u64);
    }
    fn i64c(&mut self, v: i64) {
        self.b(0x42);
        sleb(&mut self.out, v);
    }
    fn i32c(&mut self, v: i32) {
        self.b(0x41);
        sleb(&mut self.out, v as i64);
    }
    fn f64c(&mut self, v: f64) {
        self.b(0x44);
        self.bs(&v.to_bits().to_le_bytes());
    }
    fn call(&mut self, r: Rt) {
        self.bx(0x10, r as u32);
    }

    fn function(&mut self) -> Result<(), String> {
        for ix in std::mem::take(&mut self.init) {
            self.i64c(TAG_UNIT as i64);
            self.set(ix);
        }
        let cfg = self.cfg;
        let mut acts = vec![Act::Tree(0)];
        while let Some(a) = acts.pop() {
            match a {
                Act::Tree(x) => {
                    if cfg.header[x] {
                        self.bs(&[0x03, 0x40]);
                        self.labels.push(Label::Loop(x));
                        acts.push(Act::End);
                    }
                    // one block per merge point x dominates; the last in rpo is outermost
                    for &m in cfg.merges_of[x].iter().rev() {
                        self.bs(&[0x02, 0x40]);
                        self.labels.push(Label::Block(m));
                        acts.push(Act::Tree(m));
                        acts.push(Act::End);
                    }
                    self.block(x, &mut acts);
                },
                Act::Branch(from, to) => {
                    let back = cfg.rpo[to] <= cfg.rpo[from];
                    if back || cfg.merge[to] {
                        let want = if back { Label::Loop(to) } else { Label::Block(to) };
                        let at = self.labels.iter().rposition(|l| *l == want).ok_or("lost branch target")?;
                        self.bx(0x0C, (self.labels.len() - 1 - at) as u32);
                    } else {
                        acts.push(Act::Tree(to));
                    }
                },
                Act::Else => self.b(0x05),
                Act::End => {
                    self.labels.pop();
                    self.b(0x0B);
                },
            }
        }
        self.bs(&[0x00, 0x0B]);
        Ok(())
    }

    fn block(&mut self, x: usize, acts: &mut Vec<Act>) {
        let f = self.f;
        let bb = &f.basic_blocks[x];
        let n = bb.statements.len();
        // a comparison computed only for this block's branch becomes the branch test
        let mut fused: Option<(usize, &Rvalue)> = None;
        if let (Some(t), Some(st)) = (&bb.terminator, bb.statements.last()) {
            if let (TerminatorKind::SwitchInt { discr, .. }, StatementKind::Assign(l, rv)) = (&t.kind, &st.kind) {
                let mut self_read = false;
                reads(&st.kind, |r| self_read |= r == l.0);
                if op_local(discr) == Some(l.0) && self.temp[l.0] && !self_read && is_test(rv) && targets(t).1.is_some() {
                    fused = Some((l.0, rv));
                }
            }
        }
        for (i, st) in bb.statements.iter().enumerate() {
            let StatementKind::Assign(d, rv) = &st.kind else { continue };
            self.start(i, &st.kind);
            if fused.is_some() && i + 1 == n {
                break;
            }
            self.assign(d.0, rv);
            self.finish_reads(Some(d.0));
            if self.temp[d.0] && self.last[d.0] == i {
                self.retire(d.0);
            }
        }
        let Some(term) = &bb.terminator else { return self.b(0x00) };
        match &term.kind {
            TerminatorKind::Goto { target } => acts.push(Act::Branch(x, target.0)),
            TerminatorKind::SwitchInt { discr, .. } => {
                let (t, e) = targets(term);
                let d = op_local(discr).filter(|l| self.temp[*l]);
                if e.is_some() {
                    if let Some((_, rv)) = fused {
                        self.test(rv);
                        self.finish_reads(None);
                    } else {
                        self.truthy(discr);
                    }
                }
                if let Some(l) = d {
                    self.retire(l);
                }
                let t = t.unwrap();
                match e {
                    None => acts.push(Act::Branch(x, t)),
                    Some(e) => {
                        self.bs(&[0x04, 0x40]);
                        self.labels.push(Label::If);
                        acts.push(Act::End);
                        acts.push(Act::Branch(x, e));
                        acts.push(Act::Else);
                        acts.push(Act::Branch(x, t));
                    },
                }
            },
            TerminatorKind::Return => {
                for k in 0..self.sweep.len() {
                    self.release(self.sweep[k]);
                }
                self.get(self.slots[0].ix);
                self.b(0x0F);
            },
            TerminatorKind::Unreachable => self.b(0x00),
        }
    }

    fn start(&mut self, i: usize, kind: &StatementKind) {
        self.pos = i;
        self.reads_here.clear();
        let rh = &mut self.reads_here;
        reads(kind, |l| *rh.entry(l).or_insert(0) += 1);
    }

    /// Temporaries the current statement read for the last time give their slot back.
    fn finish_reads(&mut self, dest: Option<usize>) {
        let i = self.pos;
        let mut done: Vec<usize> =
            self.reads_here.keys().copied().filter(|&l| self.temp[l] && self.last[l] == i && Some(l) != dest).collect();
        done.sort_unstable();
        for l in done {
            self.retire(l);
        }
    }

    /// Release a temporary's box (unless it was moved out) and pool its slot.
    fn retire(&mut self, l: usize) {
        let s = self.slots[l];
        if s.ix == u32::MAX {
            return;
        }
        if s.live && self.boxed(l) {
            self.release(s.ix);
        }
        self.slots[l] = NO_SLOT;
        if self.reprs[l] == Repr::Float {
            self.pool_f.push(s.ix)
        } else {
            self.pool_i.push(s.ix)
        }
    }

    fn release(&mut self, ix: u32) {
        self.get(ix);
        self.bx(0x10, RELEASE);
    }

    /// Push an owned copy of the handle in `ix`.
    fn retained(&mut self, ix: u32) {
        self.get(ix);
        self.bx(0x10, RETAINED);
    }

    fn assign(&mut self, d: usize, rv: &Rvalue) {
        // `x = list_push(x, ..)`: the shim reuses x's box for the result
        let recycled = matches!(rv, Rvalue::Call { func: Operand::Constant(Constant::Function(n)), args }
            if !self.sigs.contains_key(n.as_str()) && consumes_list_arg0(n, args.len()) && op_local(&args[0]) == Some(d) && self.boxed(d));
        let from = self.rvalue(rv, d, recycled);
        self.coerce(from, self.reprs[d]);
        if self.slots[d].ix == u32::MAX {
            let t = vt(self.reprs[d]);
            let pooled = if t == F64 { self.pool_f.pop() } else { self.pool_i.pop() };
            let ix = pooled.unwrap_or_else(|| self.new_local(t));
            self.slots[d] = Slot { ix, live: false };
        }
        let Slot { ix, live } = self.slots[d];
        if self.boxed(d) && !recycled && (live || !self.temp[d]) {
            self.release(ix);
        }
        self.set(ix);
        self.slots[d].live = true;
    }

    fn coerce(&mut self, from: Repr, to: Repr) {
        match (from, to) {
            (Repr::Int, Repr::Boxed) => self.bs(&[0xB9, 0xBD]),
            (Repr::Int, Repr::Float) => self.b(0xB9),
            (Repr::Boxed, Repr::Int) => self.bs(&[0xBF, 0xFC, 0x06]),
            (Repr::Boxed, Repr::Float) => self.b(0xBF),
            (Repr::Float, Repr::Boxed) => self.b(0xBD),
            (Repr::Float, Repr::Int) => self.bs(&[0xFC, 0x06]),
            _ => {},
        }
    }

    fn is_int(&self, o: &Operand) -> bool {
        match op_local(o) {
            Some(l) => self.reprs[l] == Repr::Int,
            None => int_literal_value(o).is_some(),
        }
    }
    fn is_num(&self, o: &Operand) -> bool {
        match op_local(o) {
            Some(l) => self.nums[l],
            None => matches!(o, Operand::Constant(Constant::I64(_) | Constant::F64(_))),
        }
    }
    fn is_bool(&self, o: &Operand) -> bool {
        match op_local(o) {
            Some(l) => self.bools[l],
            None => matches!(o, Operand::Constant(Constant::Bool(_))),
        }
    }

    /// Push an operand without taking ownership.
    fn push(&mut self, o: &Operand, to: Repr) {
        let c = match o {
            Operand::Copy(l) | Operand::Move(l) => {
                let ix = self.slots[l.0].ix;
                if ix == u32::MAX {
                    // never written
                    self.i64c(TAG_UNIT as i64);
                    return self.coerce(Repr::Boxed, to);
                }
                self.get(ix);
                return self.coerce(self.reprs[l.0], to);
            },
            Operand::Constant(c) => c,
        };
        let num = match c {
            Constant::I64(v) => Some(*v as f64),
            Constant::F64(b) => Some(f64::from_bits(*b)),
            _ => None,
        };
        match (num, to) {
            (Some(v), Repr::Float) => self.f64c(v),
            (Some(v), Repr::Int) => self.i64c(v as i64),
            (Some(v), Repr::Boxed) => self.i64c(v.to_bits() as i64),
            (None, _) => {
                let bits = match c {
                    Constant::Bool(true) => TAG_TRUE,
                    Constant::Bool(false) => TAG_FALSE,
                    Constant::Str(s) => (self.host.literal)(s),
                    _ => TAG_UNIT,
                };
                self.i64c(bits as i64);
                self.coerce(Repr::Boxed, to);
            },
        }
    }

    /// Push a boxed operand the receiver will own: moved out of a local that dies here,
    /// else a retained copy. `movable`: `consume_sites` proved a function-wide one dies.
    fn push_owned(&mut self, o: &Operand, dest: Option<usize>, movable: bool) {
        match o {
            Operand::Copy(l) | Operand::Move(l) if self.boxed(l.0) && self.slots[l.0].ix != u32::MAX => {
                let (l, ix) = (l.0, self.slots[l.0].ix);
                let once = self.reads_here.get(&l) == Some(&1) && dest != Some(l);
                if once && self.temp[l] && self.last[l] == self.pos {
                    self.get(ix);
                    self.slots[l].live = false;
                } else if once && movable && !self.temp[l] && l != 0 {
                    self.get(ix);
                    self.i64c(TAG_UNIT as i64);
                    self.set(ix);
                } else {
                    self.retained(ix);
                }
            },
            Operand::Constant(Constant::Str(_)) => {
                self.push(o, Repr::Boxed);
                self.call(Rt::Retain);
            },
            _ => self.push(o, Repr::Boxed),
        }
    }

    fn rvalue(&mut self, rv: &Rvalue, dest: usize, recycled: bool) -> Repr {
        let movable = self.consumable.contains(&(rv as *const Rvalue as usize));
        match rv {
            Rvalue::Use(o) => {
                if self.is_int(o) {
                    self.push(o, Repr::Int);
                    Repr::Int
                } else if self.is_num(o) {
                    self.push(o, Repr::Float);
                    Repr::Float
                } else {
                    self.push_owned(o, Some(dest), movable);
                    Repr::Boxed
                }
            },
            // `(x - x % c) / c`, Ling's integer division
            Rvalue::BinaryOp(BinOp::Div, a, b) if self.nt.is_exact_div(rv) && self.is_int(a) => {
                self.push(a, Repr::Int);
                let c = int_literal_value(b).expect("exact division has a literal divisor");
                if (c as u64).is_power_of_two() {
                    self.i64c(c.trailing_zeros() as i64);
                    self.b(0x87);
                } else {
                    self.i64c(c);
                    self.b(0x7F);
                }
                Repr::Int
            },
            Rvalue::BinaryOp(op, a, b) => self.binop(op, a, b),
            Rvalue::UnaryOp(UnOp::Neg, o) if self.is_int(o) => {
                self.i64c(0);
                self.push(o, Repr::Int);
                self.b(0x7D);
                Repr::Int
            },
            Rvalue::UnaryOp(UnOp::Neg, o) if self.is_num(o) => {
                self.push(o, Repr::Float);
                self.b(0x9A);
                Repr::Float
            },
            Rvalue::UnaryOp(UnOp::Neg, o) => {
                self.push(o, Repr::Boxed);
                self.set(self.s0);
                self.num_test(self.s0);
                self.bs(&[0x04, I64]);
                self.get(self.s0);
                self.bs(&[0xBF, 0x9A, 0xBD, 0x05]);
                self.get(self.s0);
                self.get(self.s0);
                self.call(Rt::Neg);
                self.b(0x0B);
                Repr::Boxed
            },
            Rvalue::UnaryOp(UnOp::Not, _) => {
                self.test(rv);
                self.boolean();
                Repr::Boxed
            },
            Rvalue::UnaryOp(_, o) => {
                self.push_owned(o, Some(dest), false);
                Repr::Boxed
            },
            Rvalue::Call { func, args } => {
                let n = match func {
                    Operand::Constant(Constant::Function(n)) => n.as_str(),
                    _ => "",
                };
                self.call_rvalue(n, args, dest, recycled, movable)
            },
            Rvalue::Aggregate(_, ops) => {
                self.call(Rt::ListNew);
                for o in ops {
                    self.push(o, Repr::Boxed);
                    self.call(Rt::ListPush);
                }
                Repr::Boxed
            },
            Rvalue::GetIndex(a, b) => {
                self.push(a, Repr::Boxed);
                self.push(b, Repr::Boxed);
                self.call(Rt::ListGet);
                Repr::Boxed
            },
            _ => {
                self.i64c(0);
                Repr::Boxed
            },
        }
    }

    /// i32 condition → TAG_TRUE / TAG_FALSE (one step of the kind field apart)
    fn boolean(&mut self) {
        self.b(0xAD);
        self.i64c(48);
        self.b(0x86);
        self.i64c(TAG_FALSE as i64);
        self.b(0x7C);
    }

    /// Is the i64 in local `ix` a number?
    fn num_test(&mut self, ix: u32) {
        self.get(ix);
        self.i64c(56);
        self.b(0x88);
        self.i64c(0x7F);
        self.b(0x52);
    }

    /// Load two boxed operands into the scratch locals.
    fn scratch(&mut self, a: &Operand, b: &Operand) {
        self.push(a, Repr::Boxed);
        self.set(self.s0);
        self.push(b, Repr::Boxed);
        self.set(self.s1);
    }

    /// `scratch`, then test that both are numbers (at least one isn't proven to be).
    fn both_num(&mut self, a: &Operand, b: &Operand) {
        self.scratch(a, b);
        if !self.is_num(a) {
            self.num_test(self.s0);
        }
        if !self.is_num(b) {
            self.num_test(self.s1);
            if !self.is_num(a) {
                self.b(0x71);
            }
        }
    }

    fn scratch_f64(&mut self) {
        self.get(self.s0);
        self.b(0xBF);
        self.get(self.s1);
        self.b(0xBF);
    }

    /// `a % b` of the scratch locals: a - trunc(a / b) * b
    fn scratch_rem(&mut self) {
        self.get(self.s0);
        self.b(0xBF);
        self.scratch_f64();
        self.bs(&[0xA3, 0x9D]);
        self.get(self.s1);
        self.bs(&[0xBF, 0xA2, 0xA1]);
    }

    fn binop(&mut self, op: &BinOp, a: &Operand, b: &Operand) -> Repr {
        use BinOp::*;
        if is_bool_op(op) {
            self.test_bin(op, a, b);
            self.boolean();
            return Repr::Boxed;
        }
        if self.is_int(a) && self.is_int(b) {
            let code = match op {
                Add => Some(0x7C),
                Sub => Some(0x7D),
                Mul => Some(0x7E),
                _ => None,
            };
            if let Some(c) = code {
                self.push(a, Repr::Int);
                self.push(b, Repr::Int);
                self.b(c);
                return Repr::Int;
            }
            if let (Rem, Some(c)) = (op, int_literal_value(b).filter(|c| *c != 0 && *c != -1)) {
                self.push(a, Repr::Int);
                let nonneg = c > 1 && self.nt.nonneg_max(&self.f.name, a).is_some();
                if nonneg && (c as u64).is_power_of_two() {
                    self.i64c(c - 1);
                    self.b(0x83);
                } else {
                    self.i64c(c);
                    self.b(if nonneg { 0x82 } else { 0x81 });
                }
                return Repr::Int;
            }
        }
        let (code, rt) = match op {
            Sub => (0xA1, Rt::Sub),
            Mul => (0xA2, Rt::Mul),
            Div => (0xA3, Rt::Div),
            Rem => (0, Rt::Rem),
            _ => (0xA0, Rt::Add),
        };
        if self.is_num(a) && self.is_num(b) {
            if code == 0 {
                self.scratch(a, b);
                self.scratch_rem();
            } else {
                self.push(a, Repr::Float);
                self.push(b, Repr::Float);
                self.b(code);
            }
            return Repr::Float;
        }
        self.both_num(a, b);
        self.bs(&[0x04, I64]);
        if code == 0 {
            self.scratch_rem();
        } else {
            self.scratch_f64();
            self.b(code);
        }
        self.bs(&[0xBD, 0x05]);
        self.get(self.s0);
        self.get(self.s1);
        self.call(rt);
        self.b(0x0B);
        Repr::Boxed
    }

    /// Push `rv` (an `is_test` rvalue) as an i32 condition.
    fn test(&mut self, rv: &Rvalue) {
        match rv {
            Rvalue::BinaryOp(op, a, b) => self.test_bin(op, a, b),
            Rvalue::UnaryOp(_, o) => {
                self.truthy(o);
                self.b(0x45);
            },
            _ => unreachable!(),
        }
    }

    fn test_bin(&mut self, op: &BinOp, a: &Operand, b: &Operand) {
        use BinOp::*;
        if matches!(op, And | Or) {
            self.truthy(a);
            self.truthy(b);
            return self.b(if *op == And { 0x71 } else { 0x72 });
        }
        let (ic, fc, rt) = match op {
            Eq => (0x51, 0x61, Rt::Eq),
            Ne => (0x52, 0x62, Rt::Ne),
            Lt => (0x53, 0x63, Rt::Lt),
            Gt => (0x55, 0x64, Rt::Gt),
            Le => (0x57, 0x65, Rt::Le),
            _ => (0x59, 0x66, Rt::Ge),
        };
        if self.is_int(a) && self.is_int(b) {
            self.push(a, Repr::Int);
            self.push(b, Repr::Int);
            return self.b(ic);
        }
        if self.is_num(a) && self.is_num(b) {
            self.push(a, Repr::Float);
            self.push(b, Repr::Float);
            return self.b(fc);
        }
        self.both_num(a, b);
        self.bs(&[0x04, I32]);
        self.scratch_f64();
        self.bs(&[fc, 0x05]);
        self.get(self.s0);
        self.get(self.s1);
        self.call(rt);
        self.i64c(TAG_TRUE as i64);
        self.bs(&[0x51, 0x0B]);
    }

    /// Push an operand's truthiness as an i32.
    fn truthy(&mut self, o: &Operand) {
        if self.is_int(o) {
            self.push(o, Repr::Int);
            self.i64c(0);
            self.b(0x52);
        } else if self.is_num(o) {
            self.push(o, Repr::Float);
            self.f64c(0.0);
            self.b(0x62);
        } else if self.is_bool(o) {
            self.push(o, Repr::Boxed);
            self.i64c(TAG_TRUE as i64);
            self.b(0x51);
        } else {
            self.push(o, Repr::Boxed);
            self.set(self.s0);
            self.num_test(self.s0);
            self.bs(&[0x04, I32]);
            self.get(self.s0);
            self.b(0xBF);
            self.f64c(0.0);
            self.bs(&[0x62, 0x05]);
            self.get(self.s0);
            self.i64c(TAG_FALSE as i64);
            self.b(0x52);
            self.get(self.s0);
            self.i64c(TAG_UNIT as i64);
            self.bs(&[0x52, 0x71, 0x0B]);
        }
    }

    fn math(&mut self, m: MathFn) {
        match m {
            MathFn::Sqrt => self.b(0x9F),
            MathFn::Abs => self.b(0x99),
            MathFn::Floor => self.b(0x9C),
            MathFn::Ceil => self.b(0x9B),
            MathFn::Trunc => self.b(0x9D),
            MathFn::Sin => self.call(Rt::Sin),
            MathFn::Cos => self.call(Rt::Cos),
            MathFn::Round => self.call(Rt::Round),
        }
    }

    fn call_rvalue(&mut self, n: &str, args: &[Operand], dest: usize, recycled: bool, movable: bool) -> Repr {
        let sigs = self.sigs;
        if let Some(sig) = sigs.get(n) {
            for (j, r) in sig.params.iter().enumerate() {
                match args.get(j) {
                    Some(a) if *r == Repr::Boxed => self.push_owned(a, None, false),
                    Some(a) => self.push(a, *r),
                    None => {
                        self.i64c(TAG_UNIT as i64);
                        self.coerce(Repr::Boxed, *r);
                    },
                }
            }
            self.bx(0x10, sig.index);
            return sig.ret;
        }
        if let Some(m) = MathFn::of(n, args.len()) {
            if self.is_num(&args[0]) {
                self.push(&args[0], Repr::Float);
                self.math(m);
                return Repr::Float;
            }
            self.push(&args[0], Repr::Boxed);
            self.set(self.s0);
            self.num_test(self.s0);
            self.bs(&[0x04, I64]);
            self.get(self.s0);
            self.b(0xBF);
            self.math(m);
            self.bs(&[0xBD, 0x05]);
            if matches!(m, MathFn::Floor | MathFn::Trunc) {
                self.generic(canonical_math_name(n).unwrap_or(n), args);
            } else {
                self.get(self.s0);
                self.call(Rt::Retain);
            }
            self.b(0x0B);
            return Repr::Boxed;
        }
        match n {
            "time_now" | "เวลาปัจจุบัน" | "当前时间" | "経過時間" | "현재시간" => self.call(Rt::TimeNow),
            "len" | "str_len" | "list_len" | "ความยาว" | "长度" | "長さ" | "길이" if !args.is_empty() => {
                self.push(&args[0], Repr::Boxed);
                self.call(Rt::StrLen);
            },
            "list_new" | "รายการใหม่" | "新建列表" | "新規リスト" | "새목록" => self.call(Rt::ListNew),
            "list_get" | "รับรายการ" | "取元素" | "要素取得" | "요소가져오기" if args.len() >= 2 => {
                self.push(&args[0], Repr::Boxed);
                self.push(&args[1], Repr::Boxed);
                self.call(Rt::ListGet);
            },
            _ if consumes_list_arg0(n, args.len()) => {
                // the shim consumes its list argument's box
                if recycled {
                    self.push(&args[0], Repr::Boxed);
                } else {
                    self.push_owned(&args[0], Some(dest), movable);
                }
                self.push(&args[1], Repr::Boxed);
                if is_list_set(n) {
                    self.push(&args[2], Repr::Boxed);
                    self.call(Rt::ListSet);
                } else {
                    self.call(Rt::ListPush);
                }
            },
            _ => self.generic(n, args),
        }
        Repr::Boxed
    }

    /// Dispatch through the interpreter's builtin table.
    fn generic(&mut self, n: &str, args: &[Operand]) {
        let args = &args[..args.len().min(self.host.args_cap)];
        let buf = self.host.args_buf as i32;
        for (i, a) in args.iter().enumerate() {
            self.i32c(buf);
            self.push(a, Repr::Boxed);
            self.bs(&[0x37, 0x03]);
            uleb(&mut self.out, i as u64 * 8);
        }
        let p = (self.host.name_ptr)(n);
        self.i32c(p as i32);
        self.i32c(n.len() as i32);
        self.i32c(buf);
        self.i32c(args.len() as i32);
        self.call(Rt::Builtin);
    }
}

fn is_list_set(n: &str) -> bool {
    matches!(
        n,
        "list_set"
            | "ตั้งรายการ"
            | "设元素"
            | "要素設定"
            | "요소설정"
            | "تنظیم_عنصر_فهرست"
            | "عيّن_عنصر_القائمة"
            | "קבע_איבר_רשימה"
            | "فہرست_سیٹ"
    )
}

fn is_bool_op(op: &BinOp) -> bool {
    use BinOp::*;
    matches!(op, Eq | Ne | Lt | Le | Gt | Ge | And | Or)
}

/// Rvalues `Gen::test` can evaluate straight to a branch condition.
fn is_test(rv: &Rvalue) -> bool {
    match rv {
        Rvalue::BinaryOp(op, _, _) => is_bool_op(op),
        Rvalue::UnaryOp(UnOp::Not, _) => true,
        _ => false,
    }
}
