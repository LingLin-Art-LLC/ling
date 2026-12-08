#!/usr/bin/env python3
"""What `cargo run --release --example say -- <model.bin> --check <dir>` compares with: the official qwen_tts package, float32, CPU, greedy.

    python reference.py <VoiceDesign snapshot dir> <out dir>        (needs about 9 GB of free RAM)
"""
import os, sys, time
os.environ["CUDA_VISIBLE_DEVICES"] = ""; os.environ["HF_HUB_OFFLINE"] = "1"
import torch
from qwen_tts import Qwen3TTSModel
torch.set_num_threads(8)
snap, out = sys.argv[1:3]
VOICE = "A warm, friendly young adult female voice with a clear, natural tone, speaking calmly at a relaxed conversational pace."
TEXT = "Hello, and welcome. Your files are ready, and the weather today is sunny."
m = Qwen3TTSModel.from_pretrained(snap, device_map="cpu", dtype=torch.float32, attn_implementation="sdpa")
cap = {}
def first_input(mod, args, kw):
    if "pre" not in cap: cap["pre"] = kw["inputs_embeds"][0].clone()
m.model.talker.model.register_forward_pre_hook(first_input, with_kwargs=True)
hid = []  # the talker's output at every step: what each frame is picked from
m.model.talker.model.register_forward_hook(lambda mod, args, out: hid.append(out.last_hidden_state[0, -1].clone()))
gen = m.model.generate
def generate(**k):
    r = gen(**k); cap["codes"] = r[0][0]; return r
m.model.generate = generate
t = time.time()
w, sr = m.generate_voice_design(text=TEXT, instruct=VOICE, language="english", do_sample=False, subtalker_dosample=False, max_new_tokens=100)
print(f"{len(w[0]) / sr:.2f} s of speech in {time.time() - t:.1f} s")
with torch.no_grad():
    wav = m.model.speech_tokenizer.model.decoder(cap["codes"].T[None])[0, 0]
os.makedirs(out, exist_ok=True)
cap["pre"].numpy().astype("<f4").tofile(out + "/pre.f32")
wav.numpy().astype("<f4").tofile(out + "/wav.f32")
cap["codes"].numpy().astype("<u4").tofile(out + "/codes.u32")
torch.stack(hid).numpy().astype("<f4").tofile(out + "/hidden.f32")
open(out + "/voice.txt", "w").write(VOICE); open(out + "/text.txt", "w").write(TEXT)
print("prompt", tuple(cap["pre"].shape), "codes", tuple(cap["codes"].shape), cap["codes"][0].tolist())
