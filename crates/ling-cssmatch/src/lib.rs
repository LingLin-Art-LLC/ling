//! CSS selector matching for Horizon's style engine (horizon-browser/ling/css.ling).
//!
//! Horizon parses a stylesheet in Ling into selector *steps* -- `[compound, combinator,
//! compound, ...]`, rightmost first, a compound being
//! `[tag, id, [classes], [[attr, op, value]], [[pseudo, a, b, [selectors]]], key]` -- and keeps
//! the page's DOM in `st_*` lists (`n_tag`, `n_par`, `n_attr`, `n_first`, `n_next`). Matching
//! those steps in Ling cost ~120 us a selector (dozens of builtin calls each); this crate does
//! the same walk natively. Each selector is compiled once ([`Registry::compile`], a handle the
//! page keeps per rule) and matched against a node through a [`Dom`] view of the runtime's
//! store. The semantics follow css.ling's `c_match_steps` exactly; the pseudo-classes that read
//! other Ling state (`:has()`, `:defined`) don't compile, and Horizon keeps matching those rules
//! in Ling.
//!
//! `no_std + alloc`: the host runtime (`ling run`) and the LingOS kernel both use it.

#![no_std]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;

/// A Ling value as the compiler sees it (each runtime converts its own values to this).
pub enum SVal<'a> {
    Str(&'a str),
    Num(f64),
    List(Vec<SVal<'a>>),
    Other,
}

impl<'a> SVal<'a> {
    fn get(&self, i: usize) -> Option<&SVal<'a>> {
        match self {
            SVal::List(l) => l.get(i),
            _ => None,
        }
    }
    fn str_at(&self, i: usize) -> &'a str {
        match self.get(i) {
            Some(SVal::Str(s)) => s,
            _ => "",
        }
    }
    fn num_at(&self, i: usize) -> f64 {
        match self.get(i) {
            Some(SVal::Num(n)) => *n,
            _ => 0.0,
        }
    }
    fn items(&self) -> &[SVal<'a>] {
        match self {
            SVal::List(l) => l,
            _ => &[],
        }
    }
}

/// The page's DOM as Horizon keeps it: node `i`'s tag ("#text" for text, "#root" for the
/// document), parent (-1 for none), raw attribute string, first child and next sibling (-1).
pub trait Dom {
    fn tag(&self, i: i64) -> &str;
    fn par(&self, i: i64) -> i64;
    fn attrs(&self, i: i64) -> &str;
    fn first(&self, i: i64) -> i64;
    fn next(&self, i: i64) -> i64;
}

#[derive(Clone, Copy, PartialEq)]
enum Op {
    Has,
    Eq,
    Word,
    Dash,
    Prefix,
    Suffix,
    Contains,
    Never,
}

struct AttrSel {
    name: String,
    op: Op,
    want: String,
}

enum Pseudo {
    FirstChild,
    LastChild,
    OnlyChild,
    FirstOfType,
    LastOfType,
    OnlyOfType,
    NthChild(f64, f64),
    NthLastChild(f64, f64),
    NthOfType(f64, f64),
    NthLastOfType(f64, f64),
    Root,
    Empty,
    Link,
    Checked,
    Disabled,
    Enabled,
    Required,
    Optional,
    ReadOnly,
    ReadWrite,
    /// `:not(...)` (negate) or any other name with argument selectors (`:is`, `:where`, ...);
    /// a name with none matches nothing (`found` stays false), as in css.ling.
    List { negate: bool, sels: Vec<Steps> },
}

struct Comp {
    tag: String,
    id: String,
    cls: Vec<String>,
    attrs: Vec<AttrSel>,
    pseudos: Vec<Pseudo>,
}

#[derive(Clone, Copy, PartialEq)]
enum Comb {
    Child,
    Desc,
    Adjacent,
    Sibling,
}

/// One selector: `comps[0]` is the rightmost compound; `combs[k]` joins `comps[k]` to
/// `comps[k + 1]`.
struct Steps {
    comps: Vec<Comp>,
    combs: Vec<Comb>,
}

fn compile_steps(v: &SVal) -> Option<Steps> {
    let items = v.items();
    let mut comps = Vec::new();
    let mut combs = Vec::new();
    let mut k = 0;
    while k < items.len() {
        comps.push(compile_comp(&items[k])?);
        if k + 1 < items.len() {
            let c = match &items[k + 1] {
                SVal::Str(s) => *s,
                _ => "",
            };
            combs.push(match c {
                ">" => Comb::Child,
                " " => Comb::Desc,
                "+" => Comb::Adjacent,
                _ => Comb::Sibling,
            });
            // a trailing combinator with no compound after it: css.ling reads list_get past
            // the end (a non-list), which never matches -- leave that to Ling
            if k + 2 >= items.len() {
                return None;
            }
        }
        k += 2;
    }
    Some(Steps { comps, combs })
}

fn compile_comp(v: &SVal) -> Option<Comp> {
    if !matches!(v, SVal::List(_)) {
        return None;
    }
    let mut cls = Vec::new();
    if let Some(c) = v.get(2) {
        for x in c.items() {
            match x {
                SVal::Str(s) => cls.push(String::from(*s)),
                _ => return None,
            }
        }
    }
    let mut attrs = Vec::new();
    if let Some(a) = v.get(3) {
        for x in a.items() {
            let op = match x.str_at(1) {
                "" => Op::Has,
                "=" => Op::Eq,
                "~=" => Op::Word,
                "|=" => Op::Dash,
                "^=" => Op::Prefix,
                "$=" => Op::Suffix,
                "*=" => Op::Contains,
                _ => Op::Never,
            };
            attrs.push(AttrSel { name: String::from(x.str_at(0)), op, want: String::from(x.str_at(2)) });
        }
    }
    let mut pseudos = Vec::new();
    if let Some(ps) = v.get(4) {
        for p in ps.items() {
            let (a, b) = (p.num_at(1), p.num_at(2));
            pseudos.push(match p.str_at(0) {
                "first-child" => Pseudo::FirstChild,
                "last-child" => Pseudo::LastChild,
                "only-child" => Pseudo::OnlyChild,
                "first-of-type" => Pseudo::FirstOfType,
                "last-of-type" => Pseudo::LastOfType,
                "only-of-type" => Pseudo::OnlyOfType,
                "nth-child" => Pseudo::NthChild(a, b),
                "nth-last-child" => Pseudo::NthLastChild(a, b),
                "nth-of-type" => Pseudo::NthOfType(a, b),
                "nth-last-of-type" => Pseudo::NthLastOfType(a, b),
                "root" | "scope" => Pseudo::Root,
                "empty" => Pseudo::Empty,
                "link" | "any-link" => Pseudo::Link,
                "checked" => Pseudo::Checked,
                "disabled" => Pseudo::Disabled,
                "enabled" => Pseudo::Enabled,
                "required" => Pseudo::Required,
                "optional" => Pseudo::Optional,
                "read-only" => Pseudo::ReadOnly,
                "read-write" => Pseudo::ReadWrite,
                // these read Ling state (the page's scripts, a nested walk with a budget)
                "has" | "defined" => return None,
                name => {
                    let mut sels = Vec::new();
                    if let Some(l) = p.get(3) {
                        for s in l.items() {
                            sels.push(compile_steps(s)?);
                        }
                    }
                    Pseudo::List { negate: name == "not", sels }
                },
            });
        }
    }
    Some(Comp { tag: String::from(v.str_at(0)), id: String::from(v.str_at(1)), cls, attrs, pseudos })
}

// ── attributes (html.ling's h_attr_of / h_has_flag, css.ling's c_has_attr) ──

/// ASCII-lowercased copy (keeps byte offsets: css.ling finds names in the lowered string and
/// reads values from the original at the same place).
fn lower_ascii(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        o.push(c.to_ascii_lowercase());
    }
    o
}

/// str_lower: full Unicode lowering, with an allocation-free path for the common ASCII case.
fn lower(s: &str) -> String {
    if s.is_ascii() {
        lower_ascii(s)
    } else {
        s.to_lowercase()
    }
}

/// Does `low` (already lowered) contain `a` + `b` at a word start (index 0 or after a space)?
fn attr_value<'a>(attrs: &'a str, name: &str) -> &'a str {
    if attrs.is_empty() {
        return "";
    }
    let low = lower_ascii(attrs);
    let lb = low.as_bytes();
    let nb = name.as_bytes();
    let klen = nb.len() + 1;
    let mut from = 0usize;
    while from + klen <= lb.len() {
        // find name + "=" from `from`
        let Some(rel) = find_key(&lb[from..], nb) else { return "" };
        let p = from + rel;
        if p == 0 || lb[p - 1] == b' ' {
            let start = p + klen;
            let rest = attrs.get(start..).unwrap_or("");
            if let Some(r) = rest.strip_prefix('"') {
                return match r.find('"') {
                    Some(e) => &r[..e],
                    None => r,
                };
            }
            if let Some(r) = rest.strip_prefix('\'') {
                return match r.find('\'') {
                    Some(e) => &r[..e],
                    None => r,
                };
            }
            return match rest.find(' ') {
                Some(e) => &rest[..e],
                None => rest,
            };
        }
        from = p + 1;
    }
    ""
}

/// Position of `name` immediately followed by '=' in `hay`.
fn find_key(hay: &[u8], name: &[u8]) -> Option<usize> {
    let n = name.len();
    if hay.len() < n + 1 {
        return None;
    }
    (0..=hay.len() - n - 1).find(|&i| &hay[i..i + n] == name && hay[i + n] == b'=')
}

/// `" " + low + " "` contains `" " + name + c` for one of `ends`.
fn has_word(low: &str, name: &str, ends: &[u8], newline_is_space: bool) -> bool {
    let b = low.as_bytes();
    let nb = name.as_bytes();
    let n = nb.len();
    // the padded string is " " + low + " ": index j in it is low[j - 1]
    let len = b.len() + 2;
    let at = |j: usize| -> u8 {
        if j == 0 || j == len - 1 {
            b' '
        } else {
            let c = b[j - 1];
            if newline_is_space && c == b'\n' {
                b' '
            } else {
                c
            }
        }
    };
    if len < n + 2 {
        return false;
    }
    for s in 0..=(len - n - 2) {
        if at(s) != b' ' {
            continue;
        }
        if (0..n).all(|q| at(s + 1 + q) == nb[q]) && ends.contains(&at(s + 1 + n)) {
            return true;
        }
    }
    false
}

/// css.ling's c_has_attr: " name=", " name " or " name/" in the lowered attributes (newlines as spaces).
fn has_attr(attrs: &str, name: &str) -> bool {
    has_word(&lower(attrs), name, b"= /", true)
}

/// html.ling's h_has_flag: " name " or " name=".
fn has_flag(attrs: &str, name: &str) -> bool {
    has_word(&lower(attrs), name, b" =", false)
}

/// Node facts css.ling keeps per node (c_node_info): the lowered id and class words.
#[derive(Default)]
struct NodeInfo {
    ready: bool,
    id: String,
    cls: Vec<String>,
}

fn node_info(attrs: &str) -> NodeInfo {
    let mut ni = NodeInfo { ready: true, ..Default::default() };
    if attrs.is_empty() {
        return ni;
    }
    ni.id = lower(attr_value(attrs, "id"));
    let c = lower(attr_value(attrs, "class"));
    for w in c.split(|ch| ch == ' ' || ch == '\t' || ch == '\n' || ch == '\r') {
        if !w.is_empty() {
            ni.cls.push(String::from(w));
        }
    }
    ni
}

/// Compiled selectors by handle (1-based; 0 = "not compiled, match in Ling"), and the
/// per-node id / class facts, kept until the page's styles are invalidated.
#[derive(Default)]
pub struct Registry {
    sels: Vec<Steps>,
    nodes: Vec<NodeInfo>,
}

impl Registry {
    pub const fn new() -> Self {
        Registry { sels: Vec::new(), nodes: Vec::new() }
    }

    /// Forget every compiled selector (a new set of sheets) and the node facts.
    pub fn reset(&mut self) {
        self.sels.clear();
        self.nodes.clear();
    }

    /// The DOM or its attributes changed: forget the node facts (selectors stay).
    pub fn invalidate(&mut self) {
        self.nodes.clear();
    }

    /// Compile one selector's steps; 0 when it uses something only Ling can match.
    pub fn compile(&mut self, steps: &SVal) -> f64 {
        if steps.items().is_empty() {
            return 0.0;
        }
        match compile_steps(steps) {
            Some(s) => {
                self.sels.push(s);
                self.sels.len() as f64
            },
            None => 0.0,
        }
    }

    /// 1 / 0 for a match, -1 for a handle this registry doesn't hold.
    pub fn matches(&mut self, h: f64, i: i64, dom: &dyn Dom) -> f64 {
        let idx = h as usize;
        if h < 1.0 || idx > self.sels.len() {
            return -1.0;
        }
        let sels = core::mem::take(&mut self.sels);
        let r = {
            let mut m = Matcher { dom, nodes: &mut self.nodes };
            m.steps(&sels[idx - 1], 0, i)
        };
        self.sels = sels;
        if r {
            1.0
        } else {
            0.0
        }
    }
}

/// A bound on every walk (a malformed tree with a cycle must not hang the page).
const WALK_MAX: u32 = 1 << 20;

struct Matcher<'a> {
    dom: &'a dyn Dom,
    nodes: &'a mut Vec<NodeInfo>,
}

impl Matcher<'_> {
    fn info(&mut self, i: i64) -> &NodeInfo {
        let u = i as usize;
        if u >= self.nodes.len() {
            self.nodes.resize_with(u + 1, NodeInfo::default);
        }
        if !self.nodes[u].ready {
            self.nodes[u] = node_info(self.dom.attrs(i));
        }
        &self.nodes[u]
    }

    fn steps(&mut self, s: &Steps, sx: usize, i: i64) -> bool {
        if i < 0 || !self.comp(&s.comps[sx], i) {
            return false;
        }
        if sx + 1 >= s.comps.len() {
            return true;
        }
        match s.combs[sx] {
            Comb::Child => {
                let p = self.dom.par(i);
                p > 0 && self.steps(s, sx + 1, p)
            },
            Comb::Desc => {
                let mut q = self.dom.par(i);
                let mut guard = 0u32;
                while q > 0 && guard < WALK_MAX {
                    guard += 1;
                    if self.steps(s, sx + 1, q) {
                        return true;
                    }
                    q = self.dom.par(q);
                }
                false
            },
            Comb::Adjacent => {
                let p = self.prev_el(i);
                p >= 0 && self.steps(s, sx + 1, p)
            },
            Comb::Sibling => {
                let mut p = self.prev_el(i);
                let mut guard = 0u32;
                while p >= 0 && guard < WALK_MAX {
                    guard += 1;
                    if self.steps(s, sx + 1, p) {
                        return true;
                    }
                    p = self.prev_el(p);
                }
                false
            },
        }
    }

    fn comp(&mut self, c: &Comp, i: i64) -> bool {
        let dom = self.dom;
        let tag = dom.tag(i);
        if !c.tag.is_empty() && c.tag != tag {
            return false;
        }
        if tag == "#text" || tag == "#root" {
            return false;
        }
        if !c.id.is_empty() || !c.cls.is_empty() {
            let ni = self.info(i);
            if !c.id.is_empty() && c.id != ni.id {
                return false;
            }
            for want in &c.cls {
                if !ni.cls.iter().any(|w| w == want) {
                    return false;
                }
            }
        }
        for a in &c.attrs {
            if !self.attr(a, i) {
                return false;
            }
        }
        for p in &c.pseudos {
            if !self.pseudo(p, i) {
                return false;
            }
        }
        true
    }

    fn attr(&self, a: &AttrSel, i: i64) -> bool {
        let attrs = self.dom.attrs(i);
        if attrs.is_empty() || !has_attr(attrs, &a.name) {
            return false;
        }
        if a.op == Op::Has {
            return true;
        }
        let v = lower(attr_value(attrs, &a.name));
        let w = a.want.as_str();
        match a.op {
            Op::Eq => v == w,
            // " " + v + " " contains " " + w + " " (an empty w: v empty or with a doubled / edge space)
            Op::Word => v.split(' ').any(|x| x == w),
            Op::Dash => v == w || (v.starts_with(w) && v[w.len()..].starts_with('-')),
            Op::Prefix => !w.is_empty() && v.starts_with(w),
            Op::Suffix => !w.is_empty() && v.ends_with(w),
            Op::Contains => !w.is_empty() && v.contains(w),
            _ => false,
        }
    }

    /// The element sibling before `i` (-1 for none).
    fn prev_el(&self, i: i64) -> i64 {
        let p = self.dom.par(i);
        if p < 0 {
            return -1;
        }
        let mut c = self.dom.first(p);
        let mut prev = -1;
        let mut guard = 0u32;
        while c >= 0 && c != i && guard < WALK_MAX {
            guard += 1;
            if self.dom.tag(c) != "#text" {
                prev = c;
            }
            c = self.dom.next(c);
        }
        prev
    }

    /// css.ling's c_el_pos: 1-based position among the element siblings (of the same tag
    /// when `of_type`), counted from the end when `from_end`.
    fn el_pos(&self, i: i64, of_type: bool, from_end: bool) -> f64 {
        let p = self.dom.par(i);
        if p < 0 {
            return 1.0;
        }
        let me = self.dom.tag(i);
        let (mut before, mut after, mut seen) = (0u32, 0u32, false);
        let mut c = self.dom.first(p);
        let mut guard = 0u32;
        while c >= 0 && guard < WALK_MAX {
            guard += 1;
            let t = self.dom.tag(c);
            if t != "#text" && (!of_type || t == me) {
                if c == i {
                    seen = true;
                } else if seen {
                    after += 1;
                } else {
                    before += 1;
                }
            }
            c = self.dom.next(c);
        }
        if !seen {
            // not among its parent's children (a detached node): css.ling reads an unset
            // number there
            return 0.0;
        }
        if from_end {
            (after + 1) as f64
        } else {
            (before + 1) as f64
        }
    }

    fn pseudo(&mut self, p: &Pseudo, i: i64) -> bool {
        let dom = self.dom;
        let nth = |pos: f64, a: f64, b: f64| -> bool {
            if a == 0.0 {
                return pos == b;
            }
            let m = (pos - b) / a;
            m >= 0.0 && m == floor(m)
        };
        match p {
            Pseudo::FirstChild => self.el_pos(i, false, false) == 1.0,
            Pseudo::LastChild => self.el_pos(i, false, true) == 1.0,
            Pseudo::OnlyChild => self.el_pos(i, false, false) == 1.0 && self.el_pos(i, false, true) == 1.0,
            Pseudo::FirstOfType => self.el_pos(i, true, false) == 1.0,
            Pseudo::LastOfType => self.el_pos(i, true, true) == 1.0,
            Pseudo::OnlyOfType => self.el_pos(i, true, false) == 1.0 && self.el_pos(i, true, true) == 1.0,
            Pseudo::NthChild(a, b) => nth(self.el_pos(i, false, false), *a, *b),
            Pseudo::NthLastChild(a, b) => nth(self.el_pos(i, false, true), *a, *b),
            Pseudo::NthOfType(a, b) => nth(self.el_pos(i, true, false), *a, *b),
            Pseudo::NthLastOfType(a, b) => nth(self.el_pos(i, true, true), *a, *b),
            Pseudo::Root => dom.tag(i) == "html",
            Pseudo::Empty => dom.first(i) < 0,
            Pseudo::Link => {
                let t = dom.tag(i);
                (t == "a" || t == "area") && has_attr(dom.attrs(i), "href")
            },
            Pseudo::Checked => has_flag(dom.attrs(i), "checked") || has_flag(dom.attrs(i), "selected"),
            Pseudo::Disabled => has_flag(dom.attrs(i), "disabled"),
            Pseudo::Enabled => {
                let t = dom.tag(i);
                (t == "input" || t == "button" || t == "select" || t == "textarea") && !has_flag(dom.attrs(i), "disabled")
            },
            Pseudo::Required => has_flag(dom.attrs(i), "required"),
            Pseudo::Optional => !has_flag(dom.attrs(i), "required"),
            Pseudo::ReadOnly => has_flag(dom.attrs(i), "readonly"),
            Pseudo::ReadWrite => !has_flag(dom.attrs(i), "readonly"),
            Pseudo::List { negate, sels } => {
                let found = sels.iter().any(|s| self.steps(s, 0, i));
                if *negate {
                    !found
                } else {
                    found
                }
            },
        }
    }
}

fn floor(x: f64) -> f64 {
    // no_std: libm-free floor for the finite values nth() sees
    let t = x as i64 as f64;
    if t > x {
        t - 1.0
    } else {
        t
    }
}

/// The value of attribute `name` (lower case) in an element's attribute text
/// (`class="a b" id=x`), "" without one: html.ling's `h_attr_of`.
pub fn attr_of<'a>(attrs: &'a str, name: &str) -> &'a str {
    let (a, n) = (attrs.as_bytes(), name.as_bytes());
    let mut i = 0;
    while i + n.len() < a.len() {
        let here = (i == 0 || a[i - 1] == b' ')
            && a[i + n.len()] == b'='
            && a[i..i + n.len()].iter().zip(n).all(|(x, y)| x.to_ascii_lowercase() == *y);
        if here {
            let rest = &attrs[i + n.len() + 1..];
            let (rest, end) = match rest.as_bytes().first() {
                Some(b'"') => (&rest[1..], '"'),
                Some(b'\'') => (&rest[1..], '\''),
                _ => (rest, ' '),
            };
            return rest.split(end).next().unwrap_or("");
        }
        i += 1;
    }
    ""
}

#[cfg(test)]
mod tests {
    #[test]
    fn attributes() {
        let a = "Class=\"a b\" data-id='7' id=x href=\"\" t\u{e9}=1 alt=\"\u{e9}t\u{e9}\"";
        let get = |n| super::attr_of(a, n);
        assert_eq!((get("class"), get("id"), get("data-id"), get("href")), ("a b", "x", "7", ""));
        assert_eq!((get("alt"), get("b"), get("ref")), ("\u{e9}t\u{e9}", "", ""));
        assert_eq!(super::attr_of("", "id"), "");
    }

    extern crate std;
    use super::*;
    use alloc::vec;

    struct T {
        tag: Vec<&'static str>,
        par: Vec<i64>,
        attr: Vec<&'static str>,
    }
    impl Dom for T {
        fn tag(&self, i: i64) -> &str {
            self.tag.get(i as usize).copied().unwrap_or("")
        }
        fn par(&self, i: i64) -> i64 {
            self.par.get(i as usize).copied().unwrap_or(-1)
        }
        fn attrs(&self, i: i64) -> &str {
            self.attr.get(i as usize).copied().unwrap_or("")
        }
        fn first(&self, i: i64) -> i64 {
            (0..self.par.len() as i64).find(|&c| self.par[c as usize] == i).unwrap_or(-1)
        }
        fn next(&self, i: i64) -> i64 {
            let p = self.par(i);
            ((i + 1)..self.par.len() as i64).find(|&c| self.par[c as usize] == p).unwrap_or(-1)
        }
    }

    fn comp<'a>(tag: &'a str, id: &'a str, cls: &[&'a str]) -> SVal<'a> {
        SVal::List(vec![
            SVal::Str(tag),
            SVal::Str(id),
            SVal::List(cls.iter().map(|c| SVal::Str(c)).collect()),
            SVal::List(vec![]),
            SVal::List(vec![]),
            SVal::Str(""),
        ])
    }

    fn dom() -> T {
        // 0 #root, 1 html, 2 body, 3 div#main.a.B, 4 p, 5 #text, 6 p.x, 7 a[href]
        T {
            tag: vec!["#root", "html", "body", "div", "p", "#text", "p", "a"],
            par: vec![-1, 0, 1, 2, 3, 3, 3, 6],
            attr: vec!["", "", "", "id=\"Main\" class=\"a B\"", "", "", "class=x", "href=\"/q\" data-k='v w'"],
        }
    }

    #[test]
    fn descendant_child_classes() {
        let d = dom();
        let mut r = Registry::new();
        // div.a p  (rightmost first)
        let s = SVal::List(vec![comp("p", "", &[]), SVal::Str(" "), comp("div", "", &["a"])]);
        let h = r.compile(&s);
        assert_eq!(r.matches(h, 4, &d), 1.0);
        assert_eq!(r.matches(h, 6, &d), 1.0);
        assert_eq!(r.matches(h, 3, &d), 0.0);
        // #main > p.x ; class B is lowered on the node, so ".b" matches and ".B" doesn't
        let s = SVal::List(vec![comp("p", "", &["x"]), SVal::Str(">"), comp("", "main", &["b"])]);
        let h = r.compile(&s);
        assert_eq!(r.matches(h, 6, &d), 1.0);
        assert_eq!(r.matches(h, 4, &d), 0.0);
        let s = SVal::List(vec![comp("", "", &["B"])]);
        let h = r.compile(&s);
        assert_eq!(r.matches(h, 3, &d), 0.0);
        // p + p (text between doesn't count), p ~ p
        let s = SVal::List(vec![comp("p", "", &[]), SVal::Str("+"), comp("p", "", &[])]);
        let h = r.compile(&s);
        assert_eq!(r.matches(h, 6, &d), 1.0);
        assert_eq!(r.matches(h, 4, &d), 0.0);
    }

    #[test]
    fn attrs_and_pseudos() {
        let d = dom();
        let mut r = Registry::new();
        let attr = |n: &'static str, op: &'static str, v: &'static str| SVal::List(vec![SVal::Str(n), SVal::Str(op), SVal::Str(v)]);
        let mk = |attrs: Vec<SVal<'static>>, ps: Vec<SVal<'static>>| {
            SVal::List(vec![SVal::List(vec![SVal::Str("a"), SVal::Str(""), SVal::List(vec![]), SVal::List(attrs), SVal::List(ps), SVal::Str("")])])
        };
        let h = r.compile(&mk(vec![attr("href", "^=", "/")], vec![]));
        assert_eq!(r.matches(h, 7, &d), 1.0);
        let h = r.compile(&mk(vec![attr("data-k", "~=", "w")], vec![]));
        assert_eq!(r.matches(h, 7, &d), 1.0);
        let h = r.compile(&mk(vec![attr("title", "", "")], vec![]));
        assert_eq!(r.matches(h, 7, &d), 0.0);
        let ps = |n: &'static str| SVal::List(vec![SVal::Str(n), SVal::Num(0.0), SVal::Num(0.0), SVal::List(vec![])]);
        let h = r.compile(&mk(vec![], vec![ps("link")]));
        assert_eq!(r.matches(h, 7, &d), 1.0);
        let h = r.compile(&mk(vec![], vec![ps("first-child")]));
        assert_eq!(r.matches(h, 7, &d), 1.0);
        // :hover-like names with no arguments match nothing; :not() of nothing matches
        let h = r.compile(&mk(vec![], vec![ps("focus-within")]));
        assert_eq!(r.matches(h, 7, &d), 0.0);
        let h = r.compile(&mk(vec![], vec![ps("not")]));
        assert_eq!(r.matches(h, 7, &d), 1.0);
        // :has() stays in Ling
        assert_eq!(r.compile(&mk(vec![], vec![ps("has")])), 0.0);
        // nth-child(2n+1) on the second p (position 2 among elements)
        let nth = SVal::List(vec![SVal::Str("nth-child"), SVal::Num(2.0), SVal::Num(1.0), SVal::List(vec![])]);
        let s = SVal::List(vec![SVal::List(vec![SVal::Str("p"), SVal::Str(""), SVal::List(vec![]), SVal::List(vec![]), SVal::List(vec![nth]), SVal::Str("")])]);
        let h = r.compile(&s);
        assert_eq!(r.matches(h, 4, &d), 1.0);
        assert_eq!(r.matches(h, 6, &d), 0.0);
    }
}
