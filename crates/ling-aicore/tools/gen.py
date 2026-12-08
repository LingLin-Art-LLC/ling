#!/usr/bin/env python3
"""Regenerate ling-aicore/src/*.rs from ling-daw's song / mix AI sources.

LingStationX's AI engines (New AI Song, the Song agent, Mix AI) live in ling-daw (a std crate). The LingOS kernel DAW
(ling-kernel/src/lingdaw/aisong.rs, mixai.rs) runs the very same code through this no_std copy, so a plan, a mix plan or an
agent route comes out the same on both. The files are copied verbatim except for

  * a prelude import (Vec/Box/String/format!/vec! + the libm-backed float methods of ling-fxcore) after the `//!` docs,
  * `std::collections::HashMap/HashSet` -> `BTreeMap/BTreeSet`, `std::sync::{Mutex, OnceLock}` -> `crate::sync` (a
    single-core spin lock: the kernel calls these from one task at a time), `std::fs::read*` -> `crate::host` hooks,
    other `std::` -> `core::` / `alloc::`,
  * the `#[cfg(test)]` modules dropped (they use std / ling-daw),
  * PARTIAL modules: only the named top-level items of a big module (ai_import, midi_import, transcribe ...), so the copy
    does not pull in the whole engine.

`crate::model` and `crate::dsp` are hand-written shims (src/model.rs, src/dsp.rs) over the kernel's project model.

Run after changing one of these in ling-daw:  python crates/ling-aicore/tools/gen.py
"""
import os
import re

HERE = os.path.dirname(os.path.abspath(__file__))
CRATE = os.path.dirname(HERE)
SRC = os.path.join(CRATE, "..", "ling-daw", "src")
DST = os.path.join(CRATE, "src")

FULL = [
    "agent", "articulate", "compose", "decorate", "emotion", "ensemble", "expression", "feel", "fxctx", "guide", "keydet",
    "loudness", "lyricfit", "lyrics", "mixai", "redesign", "songanalysis", "songgen", "sounddesign", "space", "theory",
    "harmonize", "vocal", "cmudict",
]

# module -> (top-level items to keep, the `use` lines the kept items need)
PARTIAL = {
    "ai_import": (["NOTE", "note_name", "polyphony", "GENRES", "guess_genre", "genre_candidates", "ROLES", "candidates", "guess_role",
                   "resolve_role", "role_choice", "pick", "acoustic_genre"],
                  ["use crate::midi_import::{gm_name, ImportedMidi, ImportedTrack};"]),
    "midi_import": (["ImportedTrack", "ImportedMidi", "GM_NAMES", "gm_name"], ["use crate::model::Note;"]),
    "transcribe": (["ChordSeg", "Acapella", "voiced"],
                   ["use crate::compose::Kind;", "use crate::songanalysis::{self, PartIn, Shape};", "use crate::songgen::Section;",
                    "use crate::theory::{self, Key, N};"]),
    "api": (["auto_shape_points"], []),
    "soundcat": (["KITS", "kit_for", "PLUGINS", "digest", "role_notes"], []),
    "cycle": (["parse_notes_spec"], ["use crate::theory::N;"]),
    "flp_import": (["PARAM_SYN", "param_words", "map_param"], []),
    "medley/acapella": (["Vox", "SecIn", "plan_vox", "vol_lane"], ["use crate::emotion::Feel;"]),
    # the arranger's tools (everything but the builtins' glue, which the kernel's aisong.rs ports over its project)
    "api/arrange_api": (["EPS", "Tag", "read_tags", "write_tags", "song_end", "words_of", "tag_family", "family_matches", "ordinal",
                         "bars_range", "find_section", "unloop", "split_clip", "split_all", "all_lanes", "shift_after", "remap",
                         "remove_range", "Snap", "snapshot", "lane_slice", "cut_tail", "place", "insert_copy", "repeat_section",
                         "resize_section", "swap_sections", "move_section", "set_tempo", "Part", "part_of", "is_melodic", "track_by_words",
                         "lane_base", "lane_write", "filter_param", "auto_words", "part_in_section", "is_kick", "is_snare", "is_hat",
                         "drum_feel", "clip_index_at", "add_note_abs", "insert_build", "breakdown", "estimate_key", "shift_degree",
                         "layer_notes", "num_in", "word_count", "MAJOR", "MINOR"],
                        ["use crate::articulate::{role_of, Role};", "use crate::model::*;", "use crate::redesign;"]),
}

# (module, old, new): fix-ups the copy needs on LingOS
PATCHES = [
    # Hanzi readings come from the host (the kernel's pinyin table); no `pinyin` crate in no_std
    ("lyrics", "    use pinyin::ToPinyin;\n", ""),
    ("lyrics", "if let Some(p) = c.to_pinyin() {\n                syl.push(pinyin_syllable(p.with_tone_num_end()));",
     "if let Some(p) = crate::host::to_pinyin(c) {\n                syl.push(pinyin_syllable(p));"),
    # the tempo of a reference recording: the host's onset / autocorrelation tracker (ling-music analysis::bpm)
    ("songgen", "ling_music::analysis::bpm(&mono, sr)", "crate::host::bpm(&mono, sr)"),
]

# text appended to a module (stand-ins for the parts of ling-daw that measure the installed patches)
APPEND = {
    "soundcat": """
/// ling-daw `soundcat::safe_list`: the patches measured in tune / not clashing. LingOS has no measured catalog: the
/// role table is used as it is.
pub fn safe_list(_role: &str, list: &[(&'static str, &'static str)]) -> Vec<(&'static str, &'static str)> {
    list.to_vec()
}

/// ling-daw `soundcat::pair_ok` (see `safe_list`): every pair is taken.
pub fn pair_ok(_role: &str, _plugin: &str, _name: &str) -> bool {
    true
}
""",
}

PRELUDE = "#[allow(unused_imports)]\nuse crate::prelude::*;\n"

ITEM_RE = re.compile(r"^(?:pub(?:\([^)]*\))?\s+)?(?:const fn|fn|const|static|struct|enum|type|trait|impl(?:<[^>]*>)?|mod|use)\s+([A-Za-z_][A-Za-z0-9_]*)")


def split_items(lines):
    """Top-level items: (name or None, lines incl. leading docs / attributes)."""
    items = []
    pending = []
    cur = None
    for l in lines:
        top = l and not l[0].isspace() and not l.startswith("}") and not l.startswith(")") and not l.startswith("]")
        if top and (l.startswith("///") or l.startswith("#[") or l.startswith("//")):
            if cur is not None and cur[2]:
                items.append(cur)
                cur = None
            pending.append(l)
            continue
        m = ITEM_RE.match(l) if top else None
        if m:
            if cur is not None:
                items.append(cur)
            name = m.group(1)
            if l.startswith("impl") or " impl" in l[:12]:
                # impl X / impl Trait for X
                m2 = re.match(r"^impl(?:<[^>]*>)?\s+(?:[A-Za-z0-9_:<>]+\s+for\s+)?([A-Za-z_][A-Za-z0-9_]*)", l)
                name = m2.group(1) if m2 else name
            cur = [name, pending + [l], False]
            pending = []
            # one-line item?
            s = l.rstrip()
            if s.endswith(";") or (s.endswith("}") and s.count("{") == s.count("}")):
                cur[2] = True
            continue
        if cur is None:
            pending.append(l)
            continue
        cur[1].extend(pending)
        pending = []
        cur[1].append(l)
        if l.startswith("}") or l.startswith("];") or l.startswith(");"):
            cur[2] = True
    if cur is not None:
        items.append(cur)
    return items


def common(text):
    """the source without its `#[cfg(test)]` items (test modules, test-only helpers), wherever they are"""
    text = text.replace("\r\n", "\n")
    lines = text.split("\n")
    out = []
    i = 0
    while i < len(lines):
        if lines[i].startswith("#[cfg(test)]"):
            depth, opened = 0, False
            i += 1
            while i < len(lines):
                l = lines[i]
                depth += l.count("{") - l.count("}")
                opened = opened or "{" in l
                i += 1
                if (opened and depth <= 0) or (not opened and l.rstrip().endswith(";")):
                    break
            continue
        out.append(lines[i])
        i += 1
    return out


def convert(lines):
    j = 0
    while j < len(lines) and (lines[j].startswith("//!") or lines[j].startswith("#![")):
        j += 1
    lines = lines[:j] + [PRELUDE.rstrip("\n")] + lines[j:]
    out = "\n".join(lines).rstrip() + "\n"
    out = re.sub(r"\bHashMap\b", "BTreeMap", out)
    out = re.sub(r"\bHashSet\b", "BTreeSet", out)
    out = re.sub(r"(?<![\w:])std::collections::", "alloc::collections::", out)
    out = re.sub(r"(?<![\w:])std::sync::(Arc)\b", r"alloc::sync::\1", out)
    out = re.sub(r"(?<![\w:])std::sync::\{([^}]*)\}", lambda m: "crate::sync::{" + m.group(1) + "}", out)
    out = re.sub(r"(?<![\w:])std::sync::", "crate::sync::", out)
    out = re.sub(r"(?<![\w:])std::fs::read_to_string\(", "crate::host::read_to_string(", out)
    out = re.sub(r"(?<![\w:])std::fs::read\(", "crate::host::read(", out)
    out = re.sub(r"(?<![\w:])std::env::var\(", "crate::host::env_var(", out)
    out = re.sub(r"(?<![\w:])std::", "core::", out)
    out = re.sub(r"\beprintln!\(", "crate::host_log!(", out)
    out = re.sub(r"\bprintln!\(", "crate::host_log!(", out)
    return "// GENERATED by crates/ling-aicore/tools/gen.py from ling-daw/src -- edit there, then regenerate.\n" + out


def main():
    for m in FULL:
        with open(os.path.join(SRC, m + ".rs"), encoding="utf-8") as fh:
            lines = common(fh.read())
        write(m, convert(lines))
    for m, (keep, uses) in PARTIAL.items():
        with open(os.path.join(SRC, m + ".rs"), encoding="utf-8") as fh:
            lines = common(fh.read())
        head = []
        k = 0
        while k < len(lines) and (lines[k].startswith("//!") or lines[k].startswith("#![")):
            head.append(lines[k])
            k += 1
        if m == "api":
            head = ["//! ling-daw api.rs: the automation shapes the articulator draws."]
        if m == "api/arrange_api":
            head = ["//! ling-daw api/arrange_api.rs: the arranger's tools (sections by words, repeat / move / swap / resize, builds,",
                    "//! breakdowns, section tempo, drum feel, parts in and out, lanes from words, layered harmonies)."]
        if m == "flp_import":
            head = ["//! ling-daw flp_import.rs: a parameter name matched to an instrument's knobs."]
        items = split_items(lines[k:])
        kept = []
        for name, ls, _ in items:
            if name in keep:
                kept.extend(ls)
                kept.append("")
        lines = head + ["//! (only the items the AI engines use: tools/gen.py PARTIAL)"] + uses + [""] + kept
        text = convert(lines)
        if m == "api/arrange_api":
            # the kernel calls the tools directly (on the desktop they are private to the builtins' module)
            text = re.sub(r"(?m)^(fn|struct|const) ", lambda mm: "pub " + mm.group(1) + " ", text)
        write(m.replace("/", "_"), text + APPEND.get(m, ""))
    for m, old, new in PATCHES:
        p = os.path.join(DST, m + ".rs")
        with open(p, encoding="utf-8") as fh:
            t = fh.read()
        if old not in t:
            raise SystemExit("patch for %s does not apply: %r" % (m, old[:60]))
        with open(p, "w", encoding="utf-8", newline="\n") as fh:
            fh.write(t.replace(old, new))


def write(m, text):
    dst = os.path.join(DST, m + ".rs")
    with open(dst, "w", encoding="utf-8", newline="\n") as fh:
        fh.write(text)
    print("wrote", os.path.relpath(dst, CRATE))


if __name__ == "__main__":
    main()
