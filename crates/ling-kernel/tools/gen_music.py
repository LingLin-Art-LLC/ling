"""Generate the kernel's no_std copies of ling-daw's music modules (theory, compose, harmonize, articulate, growlskin).
Re-run after the desktop files change: python crates/ling-kernel/tools/gen_music.py
The kernel copies are checked against the desktop by two host crates (not in the repo): one builds these files no_std next to
the desktop sources and compares ~8000 results, one runs theory_api.rs / artic_api.rs over the kernel structs against
ling-daw`s real Daw::call (every return value and the project after every call)."""
import re, pathlib

DESK = pathlib.Path(r"C:/Users/User/Programs/ling/crates/ling-daw/src")
KERN = pathlib.Path(r"C:/Users/User/Programs/ling/crates/ling-kernel/src/lingdaw")

PRELUDE = """#![allow(dead_code, unused_imports, unused_mut, unused_variables, unused_parens, unused_assignments, unreachable_patterns, clippy::all)]

use alloc::borrow::ToOwned;
use alloc::boxed::Box;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use super::fm::Fm;
"""

def strip_tests(src: str) -> str:
    i = src.find("#[cfg(test)]")
    if i < 0:
        return src
    rest = src[i:]
    assert re.match(r"#\[cfg\(test\)\]\s*mod tests \{", rest), "test module not at the end"
    return src[:i].rstrip() + "\n"

def port(name: str, extra=None, append=""):
    src = (DESK / f"{name}.rs").read_text(encoding="utf-8")
    src = strip_tests(src)
    # the header doc comment stays first, the prelude goes after it
    lines = src.split("\n")
    k = 0
    while k < len(lines) and lines[k].startswith("//!"):
        k += 1
    head = "\n".join(lines[:k])
    body = "\n".join(lines[k:])
    note = f"//!\n//! Generated from ling-daw src/{name}.rs (no_std + alloc + libm) by tools/gen_music.py; edit the desktop file and regenerate (host parity tests: see that script).\n"
    for a, b in [
        ("crate::theory", "super::theory"),
        ("crate::compose", "super::compose"),
        ("crate::articulate", "super::articulate"),
        ("std::f64::consts", "core::f64::consts"),
        ("std::f32::consts", "core::f32::consts"),
        ("std::cmp::", "core::cmp::"),
        ("std::mem::", "core::mem::"),
        ("std::collections::HashSet", "alloc::collections::BTreeSet"),
        ("std::collections::HashMap", "alloc::collections::BTreeMap"),
        ("std::collections::BTreeSet", "alloc::collections::BTreeSet"),
        ("std::collections::BTreeMap", "alloc::collections::BTreeMap"),
        ("std::iter::", "core::iter::"),
        ("std::fmt::", "core::fmt::"),
    ]:
        body = body.replace(a, b)
    if extra:
        body = extra(body)
    assert "std::" not in body, f"{name}: std:: left: " + body[body.find('std::') - 80: body.find('std::') + 80]
    out = head + "\n" + note + PRELUDE + body.rstrip() + "\n" + append
    (KERN / f"{name}.rs").write_text(out, encoding="utf-8", newline="\n")
    print(name, len(out.splitlines()), "lines")

def api_text():
    s = (DESK / "api.rs").read_text(encoding="utf-8")
    i = s.find("/// Points of a repeating automation shape")
    j = s.find("\n}\n", i) + 3
    return s[i:j].replace("pub(crate) fn", "pub fn").replace("std::f64::consts", "core::f64::consts")

def redesign_text():
    s = (DESK / "redesign.rs").read_text(encoding="utf-8")
    i = s.find("/// Does moving this parameter change the pitch")
    j = s.find("\n}\n", i) + 3
    return s[i:j]

def artic_extra(body):
    body = body.replace("crate::redesign::pitch_altering", "pitch_altering")
    body = body.replace("crate::api::auto_shape_points", "auto_shape_points")
    return body

port("theory")
port("compose")
port("harmonize")
port("articulate", artic_extra,
     "\n// ── from ling-daw redesign.rs and api.rs ──\n\n" + redesign_text() + "\n" + api_text())
port("growlskin")
