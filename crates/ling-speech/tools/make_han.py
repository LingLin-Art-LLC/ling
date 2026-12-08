#!/usr/bin/env python3
"""Readings of Chinese characters for the quick voice: src/quick/zh.bin and src/quick/ja.bin.

  python make_han.py <ja_dict.z of the kernel's input method> <out folder>

zh: pypinyin's tables (MIT): every common character, and the words whose reading is not that of their characters one by one.
ja: the input method's Mozc dictionary (BSD, IPAdic licence) turned round: spelling -> its most common reading.
File: u32 count, count * u32 offset, then entries: key length (characters), key (u16 each), reading length, reading.
A zh reading is two bytes a syllable: syllable number, tone (the syllables are listed after the entries); a ja one hiragana - 0x3040.
"""
import os, re, struct, sys, zlib
import jieba
from pypinyin import pinyin, Style
from pypinyin.constants import PINYIN_DICT, PHRASES_DICT

src, out = sys.argv[1:3]
han = lambda c: 0x3400 <= ord(c) <= 0x9FFF


def write(name, d, tail=b""):
    keys = sorted(d, key=lambda k: [ord(c) for c in k])
    blob, offs = b"", []
    parts = []
    at = 0
    for k in keys:
        e = bytes([len(k)]) + b"".join(struct.pack("<H", ord(c)) for c in k) + bytes([len(d[k])]) + d[k]
        offs.append(at); parts.append(e); at += len(e)
    b = struct.pack("<II", len(keys), at) + b"".join(struct.pack("<I", o) for o in offs) + b"".join(parts) + tail
    open(os.path.join(out, name), "wb").write(b)
    print(name, len(keys), "entries", len(b), "bytes")


# ── Chinese ──
def one(c):
    return pinyin(c, style=Style.TONE3, neutral_tone_with_five=True, v_to_u=False)[0][0]


def common(c):
    for enc in ("gb2312", "big5"):
        try:
            c.encode(enc); return True
        except UnicodeEncodeError:
            pass
    return False


ok = re.compile(r"^[a-z]+[1-5]$")
single = {}
for cp in PINYIN_DICT:
    if cp < 0x10000 and han(chr(cp)) and common(chr(cp)):
        p = one(chr(cp))
        if ok.match(p):
            single[chr(cp)] = [p]
single.update({"的": ["de5"], "了": ["le5"], "着": ["zhe5"], "地": ["di4"], "得": ["de5"], "吗": ["ma5"], "呢": ["ne5"], "吧": ["ba5"], "们": ["men5"], "们": ["men5"], "嗎": ["ma5"], "們": ["men5"], "著": ["zhe5"]})
jieba.setLogLevel(60); jieba.initialize()
freq = jieba.dt.FREQ
words = {}
for w in PHRASES_DICT:
    if 2 <= len(w) <= 4 and all(c in single for c in w) and freq.get(w, 0) >= 3:
        r = [x[0] for x in pinyin(w, style=Style.TONE3, neutral_tone_with_five=True, v_to_u=False)]
        if len(r) == len(w) and all(ok.match(x) for x in r) and r != [single[c][0] for c in w]:
            words[w] = r
# traditional spellings of the same words are not in jieba's list: the ones every screen has
for w, r in {"什麼": "shen2 me5", "怎麼": "zen3 me5", "這麼": "zhe4 me5", "銀行": "yin2 hang2", "音樂": "yin1 yue4", "快樂": "kuai4 le4", "重新": "chong2 xin1", "長度": "chang2 du4", "睡覺": "shui4 jiao4", "還有": "hai2 you3", "還是": "hai2 shi4", "覺得": "jue2 de5"}.items():
    words[w] = r.split()
syl = sorted({x[:-1] for r in list(single.values()) + list(words.values()) for x in r})
# more than 256 syllables: the high bit of the number goes with the tone
enc = lambda r: b"".join(bytes([syl.index(x[:-1]) & 255, int(x[-1]) | syl.index(x[:-1]) >> 8 << 4]) for x in r)
write("zh.bin", {k: enc(r) for k, r in {**single, **words}.items()}, "\n".join(syl).encode() + b"\n")

# ── Japanese ──
best = {}
for l in zlib.decompress(open(src, "rb").read()).decode().split("\n"):
    f = l.split("\t")
    if len(f) < 3 or not all(0x3041 <= ord(c) <= 0x3096 or c == "ー" for c in f[0]):
        continue
    for rank, s in enumerate(f[2:]):
        # (the score is that of the first spelling: later ones are rarer)
        cost = int(f[1]) + rank * 350
        if 1 <= len(s) <= 6 and any(han(c) or c == "々" for c in s) and all(han(c) or c in "々ー" or 0x3041 <= ord(c) <= 0x30FA for c in s):
            if s not in best or cost < best[s][0]:
                best[s] = (cost, f[0])
fix = {"今日": "きょう", "明日": "あした", "日本": "にほん", "一人": "ひとり", "二人": "ふたり", "私": "わたし", "何": "なに", "人": "ひと", "家": "いえ", "開く": "ひらく", "開いて": "ひらいて", "日本語": "にほんご", "今": "いま", "中": "なか", "前": "まえ", "後": "あと", "上": "うえ", "下": "した",
       "年": "ねん", "月": "がつ", "日": "にち", "時": "じ", "分": "ふん", "秒": "びょう", "円": "えん", "時間": "じかん", "大人": "おとな", "行": "ぎょう", "行く": "いく", "行って": "いって", "入力": "にゅうりょく", "音": "おと", "声": "こえ", "水": "みず", "犬": "いぬ", "猫": "ねこ", "天気": "てんき", "良い": "よい"}
d = {k: r for k, (c, r) in best.items() if len(k) <= 2 or c <= 5300}
# a longer spelling that is its parts read one after the other needs no entry
for k in sorted(d, key=len, reverse=True):
    if len(k) >= 3 and k not in fix and any(k[:i] in d and (k[i:] in d and d[k[:i]] + d[k[i:]] == d[k]) for i in range(len(k) - 1, 0, -1)):
        del d[k]
d.update(fix)
for k in "々":
    d.pop(k, None)
write("ja.bin", {k: bytes(0xBB if c == "ー" else ord(c) - 0x3040 for c in r) for k, r in d.items()})
