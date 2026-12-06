# Ling Benchmark Suite

A cross-language benchmark comparing **Ling** against **Python, Rust, C, C++,
and Go** on the same workloads, plus a generated infographic.

![infographic](ling_benchmark.svg)

## What it measures

Six CPU workloads, written *identically* in every language (same algorithm,
same inputs, same checksum) so the only variable is the language/runtime:

| Bench | Tests | Notes |
|-------|-------|-------|
| `fib` | recursion, function-call overhead | `fib(30)` |
| `loop_sum` | tight integer arithmetic loop | 10M iterations |
| `leibniz` | floating-point division | 5M terms (π) |
| `primes` | branchy integer code | count primes < 50,000 (trial division) |
| `mandelbrot` | **graphics-style** complex float math | 200×200, 100 iters |
| `fm_synth` | **audio-style** synthesis | 1M FM/`sin` samples |

> The graphics/audio rows are *CPU-compute microbenchmarks* in the base
> language — a fair cross-language signal for "how fast is the language at
> graphics/audio math." Ling's **real** graphics/audio/GPU pipelines
> (`ling-graphics`, `ling-audio`, `ling-gpu`) are native Rust crates and run at
> ~C speed regardless of the interpreter; they are not what these rows measure.

## Run it

On Windows, `run.bat` runs all three suites with the newest `ling.exe` and
regenerates every SVG (`run.bat 3` for a quick pass). Or one at a time:

```sh
# from this directory (needs: ling built, python, rustc, gcc, g++, go)
python run_benchmarks.py            # 3 runs each (best wins)
python run_benchmarks.py 5          # more runs = less noise
```

It auto-discovers toolchains (Ling is taken from `../target/release/ling`),
compiles the native programs into `bin/`, runs each program N times keeping the
**minimum** time per benchmark, **verifies all languages agree on the checksum**,
writes `results.json`, and renders `ling_benchmark.svg`.

Regenerate just the infographic from existing results:

```sh
python make_infographic.py results.json ling_benchmark.svg
```

## Panda3D feature suite

A second suite compares **Ling's builtin surface** against **Python + Panda3D**
(the C++ game engine via its Python bindings) across engine-feature categories:

![panda infographic](panda_benchmark.svg)

| Bench | Category | Panda3D feature | Ling equivalent |
|-------|----------|-----------------|-----------------|
| `vec_math` | MATH | `LVecBase3d` dot/cross/length | scalar math |
| `noise_field` | COMPUTING | `StackedPerlinNoise2` (4 octaves) | `fbm` builtin |
| `vertex_pipeline` | GRAPHICS | `LMatrix4d` compose + xform + project | scalar transform |
| `fm_synth` | AUDIO | *(no DSP API — pure Python)* | `sin`/`exp` |
| `hash_chain` | CRYPTO | `HashVal` (MD5, C++) | `sha256_hex` |
| `boids` | AI | steering with `LVecBase3d` | lists + scalar math |
| `spring_rope` | PHYSICS | spring rope with `LVecBase3d` | lists + scalar math |

```sh
python run_panda_benchmarks.py       # needs: pip install panda3d
```

Writes `panda_results.json` + `panda_benchmark.svg`. Checksums are verified
identical for `vec_math`, `vertex_pipeline`, `fm_synth`, `boids`, and
`spring_rope`; `noise_field`/`hash_chain` intentionally compare each engine's
*native* algorithm (different Perlin tables; MD5 vs SHA-256), so only timing is
compared. Two fairness details worth knowing: Panda3D's MSVC build fuses
multiply-adds (FMA) inside `dot`/`length_squared`, so the boids flock uses a
smooth separation falloff (no distance cutoff) to keep 1-ulp differences from
flipping branches; and both sides multiply by an explicit reciprocal instead of
using Panda3D's `/=`, which C++ implements as reciprocal-multiply.

## Methodology / fairness notes

- **Internal timing.** Each program times only the compute region with a
  monotonic clock (Ling uses `time_now()`), so process startup, parsing, and
  compilation are excluded.
- **Native build flags.** C/C++ `-O2 -ffp-contract=off` (the `off` keeps FMA
  from changing float results so checksums match), Rust `-O`, Go `go build`,
  CPython stock.
- **Same arithmetic everywhere.** Ling numbers are `f64`; the other languages
  use `i64` for integer benches and `f64` for float benches, with sizes chosen
  so integer results stay exact (< 2⁵³).
- **Best of N.** Reduces scheduler noise; report is reproducible within ~10%.

## Honest takeaways

- These numbers are for `ling run --jit` (the default backend, Cranelift —
  see `crates/ling-codegen/`), not the tree-walking interpreter (`ling run
  --interp`, kept as the semantic reference/fallback in `src/runtime/`), which
  is far slower and not what this suite measures.
- On the JIT (run of 2026-12-07, ling 2030.1.54), the six core workloads come
  out level with Rust and ~1.2x ahead of C/C++ by geometric mean,
  and ~70x ahead of CPython. The C/C++ average leans on `fm_synth`; see the
  `sin()` note below. Without that row Ling is ~1.1x behind C/C++.
- **Ahead of both C++ and Rust:** `loop_sum`, `crypto_feistel`,
  `crypto_lcg_stream`. The JIT proves the range of every integer, so `% constant`
  needs fewer instructions than in a compiler that must allow for any `i64`.
  `primes` beats C++ and ties Rust; `leibniz` ties both.
- **Behind:** `fib` (calls: 1.5x Rust, 2.5x C++), `mandelbrot` (~1.15x),
  `crypto_modexp` (1.6x Rust, though ahead of C++).
- **The audio rows say little about C++.** They are mostly `sin()`, and mingw's
  is about 5x slower than the Windows one Rust and Ling call. Compare those rows
  with Rust, which is level or ahead.
- Integers only use machine integers when proven to stay exact, so results match
  the interpreter (`tests/fixtures/native_numbers.ling`). Earlier JITs wrapped at
  64 bits: `30!` in a loop printed a negative number.
