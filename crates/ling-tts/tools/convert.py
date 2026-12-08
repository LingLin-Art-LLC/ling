#!/usr/bin/env python3
"""Qwen3-TTS-12Hz-1.7B-VoiceDesign (Hugging Face snapshot) -> the one file ling-tts reads.

    python convert.py <snapshot dir> <out.bin> [--talker q4|q8] [--predictor q4|q8] [--embed q4|q8] [--voice voice.json]

The file is a GGUF container (so ling-llm's reader and tokenizer work on it), but the tensors are ling-tts's own:
  * talker / predictor matrices: Q8_0 or Q4_0 rows (ggml block layouts; the Q4_0 scale is searched for the least squared error)
  * text embedding with the text projection already applied; codec embeddings also in the predictor's input space
  * the 12 Hz codec decoder: f16 panels [panel][tap][in][16], codebooks summed out through their output projections
--voice: {"instruct": str, "ref_text": str, "ref_codes": [[16 ints] per frame]} -- the last two optional (they pin the voice).
Needs torch, safetensors, numpy. CPU only.
"""
import argparse, glob, json, os, struct
os.environ["CUDA_VISIBLE_DEVICES"] = ""
import numpy as np
import torch
from safetensors import safe_open

ap = argparse.ArgumentParser()
ap.add_argument("snapshot"); ap.add_argument("out")
ap.add_argument("--talker", default="q8"); ap.add_argument("--predictor", default="q8"); ap.add_argument("--embed", default="q8")
ap.add_argument("--voice"); ap.add_argument("--threads", type=int, default=8)
a = ap.parse_args()
torch.set_num_threads(a.threads); torch.set_grad_enabled(False)
F32, F16, Q4, Q8 = 0, 1, 2, 8
KIND = {"q4": Q4, "q8": Q8}

def q8(w):
    b = w.reshape(-1, 32)
    d = b.abs().amax(1) / 127
    q = torch.round(b / d.clamp(min=1e-30)[:, None]).clamp(-127, 127).to(torch.int8).numpy()
    out = np.empty((b.shape[0], 34), np.uint8)
    out[:, :2] = d.numpy().astype("<f2").view(np.uint8).reshape(-1, 2)
    out[:, 2:] = q.view(np.uint8)
    return out

def q4(w):
    parts = []
    for b in w.reshape(-1, 32).split(1 << 18):
        m = b.gather(1, b.abs().argmax(1, keepdim=True))
        m = torch.where(m == 0, torch.full_like(m, 1e-30), m)
        err = torch.full((b.shape[0],), float("inf")); bd = torch.zeros(b.shape[0])
        for c in [-8 + 0.25 * i for i in range(10)] + [5.5, 6, 6.5, 7, 7.5]:
            d = m / c
            q = torch.round(b / d).clamp(-8, 7)
            # the best scale for these integers, then its error
            d = (b * q).sum(1) / (q * q).sum(1).clamp(min=1e-9)
            e = ((b - q * d[:, None]) ** 2).sum(1)
            t = e < err
            err = torch.where(t, e, err); bd = torch.where(t, d, bd)
        d16 = bd.numpy().astype("<f2")
        d = torch.from_numpy(d16.astype(np.float32))
        safe = torch.where(d == 0, torch.ones_like(d), d)
        q = (torch.round(b / safe[:, None]).clamp(-8, 7) + 8).to(torch.uint8).numpy()
        out = np.empty((b.shape[0], 18), np.uint8)
        out[:, :2] = d16.view(np.uint8).reshape(-1, 2)
        out[:, 2:] = q[:, :16] | (q[:, 16:] << 4)
        parts.append(out)
    return np.concatenate(parts)

tensors = []  # (name, dims innermost first, type, offset)
data = open(a.out + ".data", "wb")

def put(name, shape, ty, arr):
    pad = -data.tell() % 64
    data.write(b"\0" * pad)
    tensors.append((name, list(reversed(shape)), ty, data.tell()))
    data.write(arr.tobytes())

def vec(name, w):
    put(name, [w.numel()], F32, w.float().contiguous().numpy().astype("<f4"))

def mat(name, w, kind):
    w = w.float().contiguous()
    put(name, list(w.shape), KIND[kind], (q8 if kind == "q8" else q4)(w))

def conv(name, w):
    """w: [out, taps, in] (tap 0 = the oldest input) -> f16 [panel][tap][in][16]"""
    o, k, i = w.shape
    p = (o + 15) // 16
    z = torch.zeros(p * 16, k, i); z[:o] = w.float()
    z = z.reshape(p, 16, k, i).permute(0, 2, 3, 1).contiguous().numpy()
    assert np.abs(z).max() < 60000
    put(name, [p, k, i, 16], F16, z.astype("<f2"))

# ── talker and code predictor ──
s = safe_open(glob.glob(a.snapshot + "/model.safetensors")[0], "pt")
g = lambda n: s.get_tensor(n).float()
def layers(src, dst, n, kind):
    for l in range(n):
        p, q = f"{src}.layers.{l}.", f"{dst}.{l}."
        for x, y in [("input_layernorm", "n1"), ("post_attention_layernorm", "n2"), ("self_attn.q_norm", "qn"), ("self_attn.k_norm", "kn")]:
            vec(q + y, g(p + x + ".weight"))
        for x, y in [("self_attn.q_proj", "q"), ("self_attn.k_proj", "k"), ("self_attn.v_proj", "v"), ("self_attn.o_proj", "o"),
                     ("mlp.gate_proj", "g"), ("mlp.up_proj", "u"), ("mlp.down_proj", "d")]:
            mat(q + y, g(p + x + ".weight"), kind)
        print(dst, l, flush=True)
    vec(dst + ".norm", g(src + ".norm.weight"))
layers("talker.model", "t", 28, a.talker)
mat("t.head", g("talker.codec_head.weight"), "q8")
layers("talker.code_predictor.model", "p", 5, a.predictor)
pw, pb = g("talker.code_predictor.small_to_mtp_projection.weight"), g("talker.code_predictor.small_to_mtp_projection.bias")
mat("p.in", pw, "q8"); vec("p.in.b", pb)
for i in range(16):
    e = g("talker.model.codec_embedding.weight") if i == 0 else g(f"talker.code_predictor.model.codec_embedding.{i-1}.weight")
    mat(f"emb.{i}", e, "q8")
    if i < 15:
        mat(f"pemb.{i}", e[:2048] @ pw.T + pb, "q8")
        mat(f"p.head.{i}", g(f"talker.code_predictor.lm_head.{i}.weight"), "q8")
te = s.get_tensor("talker.model.text_embedding.weight")
f = [g(f"talker.text_projection.linear_fc{i}.{x}") for i in (1, 2) for x in ("weight", "bias")]
put_rows = [(q8 if a.embed == "q8" else q4)(torch.nn.functional.silu(c.float() @ f[0].T + f[1]) @ f[2].T + f[3]) for c in te.split(8192)]
put("text", list(te.shape), KIND[a.embed], np.concatenate(put_rows)); del te, put_rows

# ── codec decoder ──
s = safe_open(a.snapshot + "/speech_tokenizer/model.safetensors", "pt")
D = "decoder."
def lin(dst, w, b=None):
    conv(dst, w[:, None, :])
    if b is not None: vec(dst + ".b", b)
def cconv(dst, src):  # causal conv [out, in, k]
    conv(dst, g(src + ".conv.weight").permute(0, 2, 1)); vec(dst + ".b", g(src + ".conv.bias"))
def tconv(dst, src, stride):  # transposed conv [in, out, k], k = stride or 2 stride: one small causal conv per output phase
    w = g(src + ".conv.weight"); k = w.shape[2] // stride
    for j in range(stride):
        # out[s i + j] = x[i] W[j] + x[i-1] W[j+s]
        conv(f"{dst}.{j}", torch.stack([w[:, :, j + stride * (k - 1 - m)].T for m in range(k)], 1))
    vec(dst + ".b", g(src + ".conv.bias"))
def snake(dst, src):
    vec(dst + ".a", torch.exp(g(src + ".alpha"))); vec(dst + ".r", 1 / (torch.exp(g(src + ".beta")) + 1e-9))
cb = []
for q in range(16):
    r, l = ("rvq_first", 0) if q == 0 else ("rvq_rest", q - 1)
    c = D + f"quantizer.{r}.vq.layers.{l}._codebook."
    e = g(c + "embedding_sum") / g(c + "cluster_usage").clamp(min=1e-5)[:, None]
    cb.append(e @ g(D + f"quantizer.{r}.output_proj.weight")[:, :, 0].T)
put("c.codebooks", [16 * 2048, 512], F32, torch.stack(cb).contiguous().numpy().astype("<f4"))
cconv("c.pre", D + "pre_conv")
T = D + "pre_transformer."
lin("c.in", g(T + "input_proj.weight"), g(T + "input_proj.bias"))
for l in range(8):
    p, q = f"{T}layers.{l}.", f"c.{l}."
    vec(q + "n1", g(p + "input_layernorm.weight")); vec(q + "n2", g(p + "post_attention_layernorm.weight"))
    vec(q + "s1", g(p + "self_attn_layer_scale.scale")); vec(q + "s2", g(p + "mlp_layer_scale.scale"))
    lin(q + "qkv", torch.cat([g(p + f"self_attn.{x}_proj.weight") for x in "qkv"]))
    lin(q + "o", g(p + "self_attn.o_proj.weight"))
    lin(q + "gu", torch.cat([g(p + f"mlp.{x}_proj.weight") for x in ("gate", "up")]))
    lin(q + "d", g(p + "mlp.down_proj.weight"))
vec("c.norm", g(T + "norm.weight"))
lin("c.out", g(T + "output_proj.weight"), g(T + "output_proj.bias"))
for u in range(2):
    p, q = D + f"upsample.{u}.", f"c.up{u}."
    tconv(q + "t", p + "0", 2)
    vec(q + "dw", g(p + "1.dwconv.conv.weight")[:, 0, :].T)  # [tap][channel]
    vec(q + "dw.b", g(p + "1.dwconv.conv.bias"))
    vec(q + "ln", g(p + "1.norm.weight")); vec(q + "ln.b", g(p + "1.norm.bias"))
    lin(q + "pw1", g(p + "1.pwconv1.weight"), g(p + "1.pwconv1.bias"))
    lin(q + "pw2", g(p + "1.pwconv2.weight"), g(p + "1.pwconv2.bias"))
    vec(q + "gamma", g(p + "1.gamma"))
cconv("c.d0", D + "decoder.0")
for b, st in enumerate([8, 5, 4, 3]):
    p, q = D + f"decoder.{b+1}.block.", f"c.b{b}."
    snake(q + "s", p + "0"); tconv(q + "t", p + "1", st)
    for r in range(3):
        snake(f"{q}{r}.s1", f"{p}{r+2}.act1"); cconv(f"{q}{r}.c1", f"{p}{r+2}.conv1")
        snake(f"{q}{r}.s2", f"{p}{r+2}.act2"); cconv(f"{q}{r}.c2", f"{p}{r+2}.conv2")
snake("c.end.s", D + "decoder.5"); cconv("c.end", D + "decoder.6")
data.close()

# ── metadata and header ──
def st(x): x = x.encode() if isinstance(x, str) else x; return struct.pack("<Q", len(x)) + x
def arr(ty, xs, f): return struct.pack("<IIQ", 9, ty, len(xs)) + b"".join(f(x) for x in xs)
vocab = json.load(open(a.snapshot + "/vocab.json", encoding="utf-8"))
tc = json.load(open(a.snapshot + "/tokenizer_config.json", encoding="utf-8"))["added_tokens_decoder"]
toks = {i: (t, 1) for t, i in vocab.items()}
toks.update({int(i): (t["content"], 3) for i, t in tc.items()})
n = max(toks) + 1
merges = [l.rstrip("\n") for l in open(a.snapshot + "/merges.txt", encoding="utf-8", newline="\n")]
merges = [l for l in merges if l and not l.startswith("#version")]
kv = [("general.architecture", struct.pack("<I", 8) + st("ling-tts")), ("general.alignment", struct.pack("<II", 4, 64)),
      ("general.name", struct.pack("<I", 8) + st("Qwen3-TTS-12Hz-1.7B-VoiceDesign")),
      ("tokenizer.ggml.tokens", arr(8, [toks.get(i, ("", 1))[0] for i in range(n)], st)),
      ("tokenizer.ggml.token_type", arr(5, [toks.get(i, ("", 1))[1] for i in range(n)], lambda x: struct.pack("<i", x))),
      ("tokenizer.ggml.merges", arr(8, merges, st))]
v = json.load(open(a.voice, encoding="utf-8")) if a.voice else {}
if v.get("instruct"): kv.append(("voice.instruct", struct.pack("<I", 8) + st(v["instruct"])))
if v.get("ref_codes"):
    kv.append(("voice.ref_text", struct.pack("<I", 8) + st(v["ref_text"])))
    kv.append(("voice.ref_codes", arr(4, [c for fr in v["ref_codes"] for c in fr], lambda x: struct.pack("<I", x))))
h = b"GGUF" + struct.pack("<IQQ", 3, len(tensors), len(kv)) + b"".join(st(k) + x for k, x in kv)
for name, dims, ty, off in tensors:
    h += st(name) + struct.pack("<I", len(dims)) + struct.pack(f"<{len(dims)}Q", *dims) + struct.pack("<IQ", ty, off)
with open(a.out, "wb") as o, open(a.out + ".data", "rb") as d:
    o.write(h + b"\0" * (-len(h) % 64))
    while c := d.read(1 << 24): o.write(c)
os.remove(a.out + ".data")
print(a.out, os.path.getsize(a.out), "bytes,", len(tensors), "tensors")
