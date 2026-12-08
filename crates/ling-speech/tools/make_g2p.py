#!/usr/bin/env python3
"""Builds src/quick/g2p.bin, the letter-to-sound rules of the quick voice, from the CMU Pronouncing Dictionary.

  python make_g2p.py --cmudict <cmudict file> --rank <merges.txt of a GPT-2 style tokenizer> --out ../src/quick/g2p.bin

Every letter gets a small decision tree over its neighbours ("is the second letter to the right an e?"); the tree's leaves are the
sounds. Common words the trees get wrong go into an exception list, and EXTRA below holds words of computer user interfaces. The rank
file only tells which words are common (its merges are in order of frequency). Needs numpy.

CMUdict: Copyright (C) 1993-2008 Carnegie Mellon University, BSD 2-clause (see ../NOTICE).
"""
import argparse, heapq, random, struct
from collections import Counter, defaultdict
import numpy as np

PH = "AA AE AH AO AW AY EH ER EY IH IY OW OY UH UW B CH D DH F G HH JH K L M N NG P R S SH T TH V W Y Z ZH".split()
SETS = [set(c) for c in "abcdefghijklmnopqrstuvwxyz"] + [set("_"), set("aeiouy"), set("eiy"), set("lrmnw"), set("bdgptkcq"), set("sxzcj"), set("aou")]
OFFS = [-4, -3, -2, -1, 1, 2, 3, 4]
NQ = len(SETS) * len(OFFS)  # 264 questions: offset index * 33 + set index
MANY = {  # letters that may stand for two sounds
    "x": 2, "u": 2, "q": 2, "j": 2, "e": 2, "i": 2, "o": 2, "a": 2, "y": 2, "c": 2, "t": 2, "z": 2, "l": 2, "m": 2, "r": 2, "g": 2, "h": 2, "n": 2, "w": 2, "s": 2}

EXTRA = """
app AE1 P | apps AE1 P S | wifi W AY1 F AY2 | bluetooth B L UW1 T UW2 TH | login L AO1 G IH2 N | logout L AO1 G AW2 T | username Y UW1 Z ER0 N EY2 M | checkbox CH EH1 K B AA2 K S
touchpad T AH1 CH P AE2 D | touchscreen T AH1 CH S K R IY2 N | screenshot S K R IY1 N SH AA2 T | screenshots S K R IY1 N SH AA2 T S | filename F AY1 L N EY2 M | dropdown D R AA1 P D AW2 N | popup P AA1 P AH2 P
toolbar T UW1 L B AA2 R | taskbar T AE1 S K B AA2 R | scrollbar S K R OW1 L B AA2 R | sidebar S AY1 D B AA2 R | backspace B AE1 K S P EY2 S | capslock K AE1 P S L AA2 K | ethernet IY1 TH ER0 N EH2 T
wallpaper W AO1 L P EY2 P ER0 | webpage W EH1 B P EY2 JH | website W EH1 B S AY2 T | hotkey HH AA1 T K IY2 | gamepad G EY1 M P AE2 D | unmute AH0 N M Y UW1 T | unread AH0 N R EH1 D | undo AH0 N D UW1 | redo R IY0 D UW1
uninstall AH0 N IH0 N S T AO1 L | reboot R IY0 B UW1 T | unlock AH0 N L AA1 K | unlocked AH0 N L AA1 K T | unchecked AH0 N CH EH1 K T | checked CH EH1 K T | unselected AH0 N S AH0 L EH1 K T AH0 D | emoji IH0 M OW1 JH IY0
ling L IH1 NG | lingos L IH1 NG OW1 EH1 S | lingstation L IH1 NG S T EY2 SH AH0 N | lingfu L IH1 NG F UW2 | miao M IY0 AW1 | linux L IH1 N AH0 K S | github G IH1 T HH AH2 B | google G UW1 G AH0 L | youtube Y UW1 T UW2 B
discord D IH1 S K AO2 R D | firefox F AY1 R F AA2 K S | unicode Y UW1 N AH0 K OW2 D | config K AA1 N F IH0 G | admin AE1 D M IH0 N | online AO1 N L AY1 N | offline AO1 F L AY1 N | download D AW1 N L OW2 D | downloads D AW1 N L OW2 D Z
upload AH1 P L OW2 D | uploads AH1 P L OW2 D Z | desktop D EH1 S K T AA2 P | keyboard K IY1 B AO2 R D | clipboard K L IH1 P B AO2 R D | kernel K ER1 N AH0 L | daemon D IY1 M AH0 N | cursor K ER1 S ER0 | pixel P IH1 K S AH0 L
pixels P IH1 K S AH0 L Z | captcha K AE1 P CH AH0 | podcast P AA1 D K AE2 S T | playlist P L EY1 L IH2 S T | livestream L AY1 V S T R IY2 M | thumbnail TH AH1 M N EY2 L | submenu S AH1 B M EH2 N Y UW0 | menu M EH1 N Y UW0
megabytes M EH1 G AH0 B AY2 T S | gigabytes G IH1 G AH0 B AY2 T S | kilobytes K IH1 L AH0 B AY2 T S | terabytes T EH1 R AH0 B AY2 T S | megabyte M EH1 G AH0 B AY2 T | gigabyte G IH1 G AH0 B AY2 T | kilobyte K IH1 L AH0 B AY2 T
terabyte T EH1 R AH0 B AY2 T | hertz HH ER1 T S | megahertz M EH1 G AH0 HH ER2 T S | gigahertz G IH1 G AH0 HH ER2 T S | kilohertz K IH1 L AH0 HH ER2 T S | ampersand AE1 M P ER0 S AE2 N D | asterisk AE1 S T ER0 IH2 S K
backslash B AE1 K S L AE2 SH | underscore AH1 N D ER0 S K AO2 R | tilde T IH1 L D AH0 | caret K EH1 R AH0 T | backtick B AE1 K T IH2 K | semicolon S EH1 M IY0 K OW2 L AH0 N | apostrophe AH0 P AA1 S T R AH0 F IY0
wallet W AA1 L AH0 T | messenger M EH1 S AH0 N JH ER0 | horizon HH ER0 AY1 Z AH0 N | synth S IH1 N TH | tooltip T UW1 L T IH2 P | fullscreen F UH1 L S K R IY1 N | hyperlink HH AY1 P ER0 L IH2 NG K | autosave AO1 T OW0 S EY2 V
close K L OW1 Z | use Y UW1 Z | read R IY1 D | live L AY1 V | record R AH0 K AO1 R D | minute M IH1 N AH0 T | content K AA1 N T EH2 N T | object AA1 B JH EH0 K T | project P R AA1 JH EH0 K T | contents K AA1 N T EH2 N T S
separate S EH1 P ER0 AH0 T | export EH1 K S P AO2 R T | import IH1 M P AO2 R T | present P R EH1 Z AH0 N T | desert D EH1 Z ER0 T | permit P ER0 M IH1 T | update AH1 P D EY2 T | rename R IY0 N EY1 M | resize R IY0 S AY1 Z | eject IH0 JH EH1 K T
textbox T EH1 K S T B AA2 K S | listbox L IH1 S T B AA2 K S | combo K AA1 M B OW0 | slider S L AY1 D ER0 | expanded IH0 K S P AE1 N D AH0 D | collapsed K AH0 L AE1 P S T | timezone T AY1 M Z OW2 N | o'clock AH0 K L AA1 K
"""


def parse():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--cmudict", required=True)
    ap.add_argument("--rank", required=True)
    ap.add_argument("--out", required=True)
    ap.add_argument("--nodes", type=int, default=24000)
    ap.add_argument("--exceptions", type=int, default=9000)
    return ap.parse_args()


def load(a):
    d = {}
    for l in open(a.cmudict, encoding="latin1"):
        p = l.split()
        if len(p) < 3 or not p[1].isdigit():
            continue
        w = p[0].lower()
        if w.replace("'", "").isalpha() and w.isascii() and w not in d:
            d[w] = p[2:]
    rank = {}
    for l in open(a.rank, encoding="utf8"):
        p = l.split()
        if len(p) == 2 and p[0].startswith("Ġ") and (w := "".join(p)[1:].lower()) not in rank:
            rank[w] = len(rank)
    return d, rank


def align(d):
    """EM over 0-2 sounds per letter -> {word: [chunk per letter]}"""
    cost = {}
    for it in range(6):
        cnt, out = defaultdict(Counter), {}
        for w, ph in d.items():
            n, m = len(w), len(ph)
            INF = 1e9
            best = [[INF] * (m + 1) for _ in range(n + 1)]
            back = [[0] * (m + 1) for _ in range(n + 1)]
            best[0][0] = 0
            for i, c in enumerate(w):
                for j in range(max(0, m - 2 * (n - i)), min(m, 2 * i) + 1):
                    b = best[i][j]
                    if b >= INF:
                        continue
                    for k in range(0, min(MANY.get(c, 1), m - j) + 1):
                        ch = " ".join(ph[j:j + k])
                        if it == 0:  # seed: vowels go to vowels, consonants to consonants
                            v = c in "aeiouyw"
                            x = 1.5 if k == 0 else sum((0 if (p[0] in "AEIOU") == v else 4) for p in ph[j:j + k]) + (3 if k == 2 else 0)
                            if k and c == ph[j][0].lower():
                                x -= 1
                        else:
                            x = cost.get((c, ch), 14)
                        if b + x < best[i + 1][j + k]:
                            best[i + 1][j + k] = b + x
                            back[i + 1][j + k] = k
            if best[n][m] >= INF:
                continue
            j, r = m, []
            for i in range(n, 0, -1):
                k = back[i][j]
                r.append(" ".join(ph[j - k:j]))
                j -= k
            out[w] = r[::-1]
            for c, ch in zip(w, out[w]):
                cnt[c][ch] += 1
        cost = {(c, ch): -np.log2(v / sum(x.values())) for c, x in cnt.items() for ch, v in x.items()}
    return out


QTAB = np.zeros((128, len(SETS)), bool)
for i, s in enumerate(SETS):
    for c in s:
        QTAB[ord(c), i] = True


def ent(c):
    n = c.sum(-1, keepdims=True)
    with np.errstate(divide="ignore", invalid="ignore"):
        t = np.where(c > 0, c * np.log2(c / n), 0)
    return -t.sum(-1)


def trees(al, weight, budget):
    by = defaultdict(list)
    for w, r in al.items():
        p = "____" + w + "____"
        for i, ch in enumerate(r):
            by[w[i]].append(([ord(p[i + 4 + o]) for o in OFFS], ch, weight(w)))
    heap, roots, uid = [], {}, 0

    def node(X, y, wt, C):
        nonlocal uid
        cnt = np.bincount(y, wt, C)
        nd = {"label": int(cnt.argmax())}
        if len(y) >= 4 and (cnt > 0).sum() > 1:
            Y = np.zeros((len(y), C), np.float32)
            Y[np.arange(len(y)), y] = wt
            yes = X.T.astype(np.float32) @ Y
            gain = ent(cnt[None])[0] - ent(yes) - ent(cnt[None] - yes)
            k = X.sum(0)
            gain[(k < 2) | (k > len(y) - 2)] = 0
            q = int(gain.argmax())
            if gain[q] > 3:
                uid += 1
                heapq.heappush(heap, (-float(gain[q]), uid, nd, q, X, y, wt, C))
        return nd

    names = {}
    for c, s in by.items():
        ls = sorted({x[1] for x in s})
        names[c] = ls
        ix = {l: i for i, l in enumerate(ls)}
        raw = np.array([x[0] for x in s])
        X = np.concatenate([QTAB[raw[:, o]] for o in range(8)], 1)
        roots[c] = node(X, np.array([ix[x[1]] for x in s]), np.array([x[2] for x in s], np.float32), len(ls))
    n = len(roots)
    while heap and n < budget:
        _, _, nd, q, X, y, wt, C = heapq.heappop(heap)
        m = X[:, q]
        nd["q"], nd["yes"], nd["no"] = q, node(X[m], y[m], wt[m], C), node(X[~m], y[~m], wt[~m], C)
        n += 2
    return roots, names


def predict(T, w):
    roots, names = T
    p, out = "____" + w + "____", []
    for i, c in enumerate(w):
        nd = roots[c]
        while "q" in nd:
            q = nd["q"]
            nd = nd["yes"] if p[i + 4 + OFFS[q // 33]] in SETS[q % 33] else nd["no"]
        out += names[c][nd["label"]].split()
    return fix(out)


def fix(ph):
    """exactly one primary stress (the engine does the same)"""
    v = [i for i, p in enumerate(ph) if p[-1].isdigit()]
    if v:
        one = [i for i in v if ph[i][-1] == "1"] or [i for i in v if ph[i][-1] == "2"] or [next((i for i in v if ph[i][:2] != "AH"), v[0])]
        ph = [p if i not in v else p[:-1] + ("1" if i == one[0] else "2" if p[-1] == "1" else p[-1]) for i, p in enumerate(ph)]
    return ph


def same(a, b):  # stress 1/2 differences and AH0 / IH0 do not matter to the ear
    f = lambda ph: ["AX" if p in ("AH0", "IH0") else p.rstrip("012") for p in ph]
    return f(a) == f(b)


def main():
    a = parse()
    d, rank = load(a)
    common = lambda w: 4.0 if rank.get(w, 1 << 30) < 40000 else 1.0
    # names swamp the dictionary: keep the rare words, but count them once
    al = align(d)
    ws = sorted(al)
    random.Random(1).shuffle(ws)
    hold = [w for w in ws if rank.get(w, 1 << 30) < 40000][:2000]
    T = trees({w: al[w] for w in ws if w not in set(hold)}, common, a.nodes)
    print(f"{len(al)} words aligned; held-out common words right: {100 * np.mean([same(predict(T, w), d[w]) for w in hold]):.1f}%")
    T = trees(al, common, a.nodes)
    extra = {}
    for e in EXTRA.replace("\n", "|").split("|"):
        if e.split():
            extra[e.split()[0]] = e.split()[1:]
    exc = dict(extra)
    for w in sorted((w for w in d if w in rank and len(w) > 1), key=lambda w: rank[w]):
        if len(exc) >= a.exceptions:
            break
        if w not in exc and not same(predict(T, w), d[w]):
            exc[w] = d[w]
    top = [w for w in sorted((w for w in d if w in rank), key=lambda w: rank[w])[:20000]]
    print(f"{len(exc)} exceptions; top 20000 words right: {100 * np.mean([w in exc or same(predict(T, w), d[w]) for w in top]):.1f}%")

    code = lambda p: PH.index(p.rstrip("012")) | (int(p[-1]) << 6 if p[-1].isdigit() else 0)
    roots, names = T
    labels = sorted({l for c in roots for l in names[c]})
    nodes, first = [], []

    def emit(c, nd):
        i = len(nodes)
        nodes.append(0)
        if "q" in nd:
            emit(c, nd["yes"])
            nodes[i] = nd["q"] | (len(nodes) - i) << 9
            emit(c, nd["no"])
        else:
            nodes[i] = 511 | labels.index(names[c][nd["label"]]) << 9

    for c in "abcdefghijklmnopqrstuvwxyz'":
        first.append(len(nodes))
        emit(c, roots[c])
    lab = b"".join(bytes([len(l.split())]) + bytes(code(p) for p in l.split()) for l in labels)
    buckets, blob = [], b""
    for i in range(676):
        buckets.append(len(blob))
        pre = chr(97 + i // 26) + chr(97 + i % 26)
        for w in sorted(w for w in exc if w[:2] == pre):
            blob += bytes([len(w) - 2]) + w[2:].encode() + bytes([len(exc[w])]) + bytes(code(p) for p in exc[w])
    buckets.append(len(blob))
    out = struct.pack("<HHI", len(labels), len(lab), len(nodes)) + struct.pack("<27I", *first) + struct.pack("<677I", *buckets) + lab + struct.pack(f"<{len(nodes)}I", *nodes) + blob
    open(a.out, "wb").write(out)
    print(f"{a.out}: {len(out) / 1024:.0f} KB ({len(nodes)} nodes, {len(blob) / 1024:.0f} KB of exceptions)")


main()
