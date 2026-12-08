#!/usr/bin/env python3
"""Whisper checkpoint -> whisper.bin for ling-speech (weights fp16, already packed in the engine's 16-column panels).

  python convert_whisper.py --model base --tokenizer <dir> --out C:/Users/User/Programs/LingOS/dist-voice/whisper.bin

--model      tiny | base | small (from ~/.cache/whisper/<name>.pt), or a path to an OpenAI .pt, or a folder / file with the Hugging
             Face `model.safetensors` (openai/whisper-base). Multilingual models with the 51865-token vocabulary.
--tokenizer  a folder with tokenizer.json + config.json of any multilingual Whisper of the same vocabulary (default: the one found
             in the Hugging Face cache, e.g. Systran/faster-whisper-small or openai/whisper-base).
Needs numpy + torch (CPU) for a .pt, numpy + safetensors for a .safetensors. Everything is read without running code from the files.
"""
import argparse, glob, json, os, struct, sys
import numpy as np

LANGS = ("en zh de es ru ko fr ja pt tr pl ca nl ar sv it id hi fi vi he uk el ms cs ro da hu ta no th ur hr bg lt la mi ml cy sk te fa lv "
         "bn sr az sl kn et mk br eu is hy ne mn bs kk sq sw gl mr pa si km sn yo so af oc ka be tg sd gu am yi lo uz fo ht ps tk nn mt sa "
         "lb my bo tl mg as tt haw ln ha ba jw su").split()


def hf_to_openai(sd):
    ren = [("model.encoder.layers.", "encoder.blocks."), ("model.decoder.layers.", "decoder.blocks."), ("model.", ""),
           ("encoder_attn_layer_norm", "cross_attn_ln"), ("self_attn_layer_norm", "attn_ln"), ("final_layer_norm", "mlp_ln"),
           ("encoder_attn", "cross_attn"), ("self_attn", "attn"), ("q_proj", "query"), ("k_proj", "key"), ("v_proj", "value"), ("out_proj", "out"),
           (".fc1", ".mlp.0"), (".fc2", ".mlp.2"), ("encoder.layer_norm", "encoder.ln_post"), ("decoder.layer_norm", "decoder.ln"),
           ("encoder.embed_positions.weight", "encoder.positional_embedding"), ("decoder.embed_positions.weight", "decoder.positional_embedding"),
           ("decoder.embed_tokens", "decoder.token_embedding")]
    out = {}
    for k, v in sd.items():
        for a, b in ren:
            k = k.replace(a, b)
        out[k] = v
    return out


def load(model):
    p = model
    if not os.path.exists(p):
        p = os.path.expanduser(f"~/.cache/whisper/{model}.pt")
    if os.path.isdir(p):
        p = os.path.join(p, "model.safetensors")
    if p.endswith(".safetensors"):
        from safetensors.numpy import load_file
        return hf_to_openai(load_file(p))
    import torch
    ck = torch.load(p, map_location="cpu", weights_only=True)
    return {k: v.float().numpy() for k, v in ck["model_state_dict"].items()}


def find_tokenizer():
    for pat in ("models--openai--whisper-*", "models--Systran--faster-whisper-*"):
        for d in sorted(glob.glob(os.path.expanduser("~/.cache/huggingface/hub/" + pat + "/snapshots/*"))):
            if "v3" not in d and os.path.exists(d + "/tokenizer.json") and os.path.exists(d + "/config.json"):
                return d
    sys.exit("no Whisper tokenizer.json found: pass --tokenizer <dir>")


def byte_decoder():
    bs = list(range(33, 127)) + list(range(161, 173)) + list(range(174, 256))
    cs, n = bs[:], 0
    for b in range(256):
        if b not in bs:
            bs.append(b); cs.append(256 + n); n += 1
    return {chr(c): b for b, c in zip(bs, cs)}


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--model", default="base")
    ap.add_argument("--tokenizer")
    ap.add_argument("--out", required=True)
    a = ap.parse_args()
    sd = load(a.model)
    td = a.tokenizer or find_tokenizer()
    tok = json.load(open(td + "/tokenizer.json", encoding="utf8"))
    cfg = json.load(open(td + "/config.json", encoding="utf8"))
    emb = sd["decoder.token_embedding.weight"]
    n_vocab, n_state = emb.shape
    if n_vocab != 51865:
        sys.exit(f"vocabulary of {n_vocab}: only the 51865-token multilingual models are supported")
    special = {t["content"]: t["id"] for t in tok["added_tokens"]}
    eot, sot = special["<|endoftext|>"], special["<|startoftranscript|>"]
    nospeech = special.get("<|nospeech|>", special.get("<|nocaptions|>"))
    assert (eot, sot, special["<|transcribe|>"], nospeech, special["<|notimestamps|>"]) == (50257, 50258, 50359, 50362, 50363)
    assert all(special[f"<|{l}|>"] == sot + 1 + i for i, l in enumerate(LANGS)) and len(LANGS) == 99
    bd = byte_decoder()
    vocab = [b""] * eot
    for t, i in tok["model"]["vocab"].items():
        if i < eot:
            vocab[i] = bytes(bd[c] for c in t)
    suppress = [i for i in (cfg.get("suppress_ids") or cfg.get("suppress_tokens") or []) if 0 <= i < eot]
    assert len(suppress) > 50, "the tokenizer folder's config.json has no suppress list"

    blobs = []
    vec = lambda x: blobs.append(np.ascontiguousarray(x, dtype="<f4").tobytes())

    def mat(w):  # (out, in) -> panels of 16 outputs, each in x 16
        o, i = w.shape
        w = np.pad(w, ((0, -o % 16), (0, 0)))
        h = w.reshape(-1, 16, i).transpose(0, 2, 1).astype("<f2")
        assert np.isfinite(h).all()
        blobs.append(h.tobytes())

    def conv(n):  # (out, ch, 3) -> (out, 3 * ch): the three taps side by side
        w = sd[n + ".weight"]
        mat(w.transpose(0, 2, 1).reshape(w.shape[0], -1)); vec(sd[n + ".bias"])

    def lin(n, bias=True):
        mat(sd[n + ".weight"])
        if bias:
            vec(sd[n + ".bias"])

    def ln(n):
        vec(sd[n + ".weight"]); vec(sd[n + ".bias"])

    def attn(p):
        lin(p + ".query"); lin(p + ".key", False); lin(p + ".value"); lin(p + ".out")

    n_enc = 1 + max(int(k.split(".")[2]) for k in sd if k.startswith("encoder.blocks."))
    n_dec = 1 + max(int(k.split(".")[2]) for k in sd if k.startswith("decoder.blocks."))
    n_mels = sd["encoder.conv1.weight"].shape[1]
    conv("encoder.conv1"); conv("encoder.conv2"); vec(sd["encoder.positional_embedding"])
    for side, n in (("encoder", n_enc), ("decoder", n_dec)):
        if side == "decoder":
            ln("encoder.ln_post"); vec(sd["decoder.positional_embedding"])
        for i in range(n):
            p = f"{side}.blocks.{i}."
            ln(p + "attn_ln"); attn(p + "attn")
            if side == "decoder":
                ln(p + "cross_attn_ln"); attn(p + "cross_attn")
            ln(p + "mlp_ln"); lin(p + "mlp.0"); lin(p + "mlp.2")
    ln("decoder.ln"); mat(emb)

    tab = b"".join(l.encode().ljust(4, b"\0") for l in LANGS)
    tab += struct.pack(f"<I{len(suppress)}I", len(suppress), *suppress)
    tab += b"".join(bytes([len(v)]) + v for v in vocab)
    al = lambda x: (x + 63) & ~63
    head = 64 + 16 * len(blobs)
    data = al(head + len(tab))
    table, off = b"", data
    for b in blobs:
        table += struct.pack("<QQ", off, len(b)); off = al(off + len(b))
    hdr = b"LINGSTT1" + struct.pack("<14I", data, n_mels, n_state, n_state // 64, n_enc, n_dec, n_vocab, 1500, 448, eot, sot, len(LANGS), len(blobs), len(tab))
    os.makedirs(os.path.dirname(os.path.abspath(a.out)), exist_ok=True)
    with open(a.out, "wb") as f:
        f.write((hdr + table + tab).ljust(data, b"\0"))
        for b in blobs:
            f.write(b.ljust(al(len(b)), b"\0"))
    print(f"{a.out}: {os.path.getsize(a.out) / 1e6:.1f} MB, {n_enc}+{n_dec} layers, width {n_state}")


main()
