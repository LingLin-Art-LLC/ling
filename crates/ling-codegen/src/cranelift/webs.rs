//! Split a numeric local into its independent live ranges ("webs").
//!
//! MIR keeps one `Local` per source name, so `bind r` holding an integer in one
//! loop and a fraction in a later, unrelated one forces both onto the slower
//! representation. Values that never meet get their own local here, and the
//! type analysis then sees each on its own.
//!
//! Only proven numbers are split: a boxed local frees its old value when it is
//! reassigned, and splitting one would delay that free to function exit.

use super::ranges::predecessors;
use ling_mir::ir::*;
use std::collections::HashMap;

/// Skip splitting above this size; the work is per local, per block.
const MAX_BLOCKS: usize = 1500;

fn each_operand(rv: &mut Rvalue, f: &mut dyn FnMut(&mut Operand)) {
    match rv {
        Rvalue::Use(a)
        | Rvalue::UnaryOp(_, a)
        | Rvalue::GetAttr(a, _)
        | Rvalue::VectorSplat(a, _) => f(a),
        Rvalue::BinaryOp(_, a, b) | Rvalue::GetIndex(a, b) | Rvalue::VectorLoad(a, b, _) => {
            f(a);
            f(b);
        },
        Rvalue::Call { func, args } => {
            f(func);
            args.iter_mut().for_each(f);
        },
        Rvalue::Aggregate(_, ops) => ops.iter_mut().for_each(f),
        Rvalue::VectorFMA(a, b, c) => {
            f(a);
            f(b);
            f(c);
        },
        Rvalue::Ref(_) | Rvalue::MutRef(_) | Rvalue::InlineAsm(_) => {},
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Event {
    Use,
    Def,
}

/// Visit every mention of a local in execution order: a statement's uses, then
/// its def, then the terminator's use. Both the analysis and the renaming walk
/// go through here, so they agree on the order.
fn visit(func: &mut MirFunction, f: &mut dyn FnMut(usize, &mut Local, Event)) {
    for (b, bb) in func.basic_blocks.iter_mut().enumerate() {
        let on_op = |o: &mut Operand, f: &mut dyn FnMut(usize, &mut Local, Event)| {
            if let Operand::Copy(l) | Operand::Move(l) = o {
                f(b, l, Event::Use);
            }
        };
        for st in &mut bb.statements {
            match &mut st.kind {
                StatementKind::Assign(dest, rv) => {
                    if let Rvalue::Ref(l) | Rvalue::MutRef(l) = rv {
                        f(b, l, Event::Use);
                    }
                    each_operand(rv, &mut |o| on_op(o, f));
                    f(b, dest, Event::Def);
                },
                StatementKind::SetAttr(x, _, y) => {
                    on_op(x, f);
                    on_op(y, f);
                },
                StatementKind::SetIndex(x, y, z) | StatementKind::VectorStore(x, y, z) => {
                    on_op(x, f);
                    on_op(y, f);
                    on_op(z, f);
                },
                StatementKind::StorageLive(_)
                | StatementKind::StorageDead(_)
                | StatementKind::Drop(_) => {},
            }
        }
        match bb.terminator.as_mut().map(|t| &mut t.kind) {
            Some(TerminatorKind::SwitchInt { discr, .. }) => on_op(discr, f),
            // returning reads the return slot
            Some(TerminatorKind::Return) => f(b, &mut Local(0), Event::Use),
            _ => {},
        }
    }
}

/// Give every mentioned local a declaration, so `push_local` can't hand out an
/// index that is already in use.
pub(crate) fn declare_all(func: &mut MirFunction) {
    let mut max = 0;
    visit(func, &mut |_, l, _| max = max.max(l.0));
    while func.next_local() <= max {
        func.push_local(LocalDecl {
            ty: MirType::Any,
            name: None,
            span: ling_ast::Span::DUMMY,
            is_mut: true,
            is_owning: true,
        });
    }
}

type Mentions = Vec<(usize, Vec<Event>)>;

/// Per local: its uses and defs in order, grouped by block.
fn mentions(func: &mut MirFunction) -> HashMap<usize, Mentions> {
    let mut ev: HashMap<usize, Mentions> = HashMap::default();
    visit(func, &mut |b, l, e| {
        let v = ev.entry(l.0).or_default();
        match v.last_mut() {
            Some((lb, es)) if *lb == b => es.push(e),
            _ => v.push((b, vec![e])),
        }
    });
    ev
}

/// Blocks on whose entry the local's current value may still be read.
fn live_in(blocks: &Mentions, preds: &[Vec<usize>]) -> Vec<bool> {
    let mut live = vec![false; preds.len()];
    let mut defines = vec![false; preds.len()];
    let mut work = Vec::new();
    for (b, es) in blocks {
        defines[*b] = es.contains(&Event::Def);
        if es[0] == Event::Use {
            live[*b] = true;
            work.push(*b);
        }
    }
    while let Some(b) = work.pop() {
        for &p in &preds[b] {
            if !live[p] && !defines[p] {
                live[p] = true;
                work.push(p);
            }
        }
    }
    live
}

/// Non-parameter locals some path may read before writing. They must keep the
/// boxed representation, whose initial value is unit.
pub(crate) fn maybe_uninit(func: &mut MirFunction) -> Vec<usize> {
    let preds = predecessors(func);
    let argc = func.arg_count;
    mentions(func)
        .into_iter()
        .filter(|(l, blocks)| (*l == 0 || *l > argc) && live_in(blocks, &preds)[0])
        .map(|(l, _)| l)
        .collect()
}

/// Replace reads of a local whose only write is a numeric literal. Unlike the
/// optimizer's constant propagation this crosses blocks, so a modulus passed to
/// an inlined function is a literal inside its loop.
pub(crate) fn propagate_constants(func: &mut MirFunction) {
    // each round can turn a copy of a constant into a constant
    for _ in 0..4 {
        let uninit = maybe_uninit(func);
        let mut value: HashMap<usize, Option<Constant>> = HashMap::default();
        for st in func.basic_blocks.iter().flat_map(|b| &b.statements) {
            if let StatementKind::Assign(l, rv) = &st.kind {
                let c = match rv {
                    Rvalue::Use(Operand::Constant(c @ (Constant::F64(_) | Constant::I64(_)))) => {
                        Some(c.clone())
                    },
                    _ => None,
                };
                let first = !value.contains_key(&l.0);
                value.insert(l.0, c.filter(|_| first));
            }
        }
        value.retain(|l, c| c.is_some() && *l > func.arg_count && !uninit.contains(l));
        let mut changed = false;
        for st in func.basic_blocks.iter_mut().flat_map(|b| &mut b.statements) {
            if let StatementKind::Assign(_, rv) = &mut st.kind {
                each_operand(rv, &mut |o| {
                    if let Operand::Copy(l) | Operand::Move(l) = o {
                        if let Some(Some(c)) = value.get(&l.0) {
                            *o = Operand::Constant(c.clone());
                            changed = true;
                        }
                    }
                });
            }
        }
        if !changed {
            break;
        }
    }
}

fn find(uf: &mut [usize], mut x: usize) -> usize {
    while uf[x] != x {
        uf[x] = uf[uf[x]];
        x = uf[x];
    }
    x
}

pub(crate) fn split(func: &mut MirFunction, is_num: &dyn Fn(usize) -> bool) {
    let nb = func.basic_blocks.len();
    if nb > MAX_BLOCKS {
        return;
    }
    let preds = predecessors(func);
    let mut all: Vec<_> = mentions(func).into_iter().collect();
    all.sort_by_key(|(l, _)| *l);
    // local -> the web each of its mentions belongs to, in visit order
    let mut rename: HashMap<usize, Vec<usize>> = HashMap::default();
    for (l, blocks) in all {
        let defs = blocks.iter().flat_map(|(_, es)| es).filter(|e| **e == Event::Def).count();
        if l <= func.arg_count || defs < 2 || !is_num(l) {
            continue;
        }
        let live = live_in(&blocks, &preds);
        if live[0] {
            continue;
        }
        // nodes: 0..nb = the value live into a block, nb.. = the defs
        let mut uf: Vec<usize> = (0..nb + defs).collect();
        let mut exit: Vec<usize> = (0..nb).collect();
        let mut node_of = Vec::new();
        let mut next = nb;
        for (b, es) in &blocks {
            let mut cur = *b;
            for e in es {
                if *e == Event::Def {
                    cur = next;
                    next += 1;
                }
                node_of.push(cur);
            }
            exit[*b] = cur;
        }
        for b in (0..nb).filter(|b| live[*b]) {
            for &p in &preds[b] {
                let (x, y) = (find(&mut uf, b), find(&mut uf, exit[p]));
                uf[x] = y;
            }
        }
        // the first web keeps the original local, the others get fresh ones
        let mut ids: HashMap<usize, usize> = HashMap::default();
        let mut webs = Vec::with_capacity(node_of.len());
        for n in node_of {
            let root = find(&mut uf, n);
            if !ids.contains_key(&root) {
                let id = match func.local_decl(Local(l)).cloned() {
                    Some(decl) if !ids.is_empty() => func.push_local(decl).0,
                    _ => l,
                };
                ids.insert(root, id);
            }
            webs.push(ids[&root]);
        }
        if ids.len() > 1 {
            rename.insert(l, webs);
        }
    }
    if rename.is_empty() {
        return;
    }
    let mut at: HashMap<usize, usize> = HashMap::default();
    visit(func, &mut |_, l, _| {
        if let Some(webs) = rename.get(&l.0) {
            let n = at.entry(l.0).or_insert(0);
            *n += 1;
            l.0 = webs[*n - 1];
        }
    });
}
