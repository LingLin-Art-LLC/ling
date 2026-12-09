// HyperTorus proof-of-work on the GPU (ling-wallet DESIGN §6 is normative).
//
// One lane = one nonce with its own 16 MiB scratchpad. The host computes each lane's
// 64-byte seed (SHAKE256) and the final hash; the GPU does the parts that touch the
// scratchpad: the blake3 fill (one invocation per 64-byte output block), the
// sequential dependency pass and the walk (one invocation per lane, run in short
// segments so no single dispatch is long). WGSL has no u64: a word is vec2<u32>(lo, hi).

struct Params { start: u32, end: u32, lanes: u32, pad: u32 }

// Scratchpads live in NB storage buffers of PER lanes each (one binding is capped at 2 GiB);
// the host generates their bindings and the ld/st accessors that pick one by lane (SCRATCH).
// per lane, LS words: key[0..8] x y z w twist A.lo A.hi B.lo B.hi
@group(0) @binding(0) var<storage, read_write> L: array<u32>;
@group(0) @binding(1) var<uniform> p: Params;
//SCRATCH

const W: u32 = 2097152u;      // scratchpad words per lane (2^21)
const MASK: u32 = 2097151u;
const STEPS: u32 = 262144u;   // 2^18
const LS: u32 = 20u;

// the host substitutes the per-lane workgroup size for WG

fn mulhi(a: u32, b: u32) -> u32 {
    let a0 = a & 0xffffu; let a1 = a >> 16u;
    let b0 = b & 0xffffu; let b1 = b >> 16u;
    let m1 = a1 * b0; let m2 = a0 * b1;
    let t = ((a0 * b0) >> 16u) + (m1 & 0xffffu) + (m2 & 0xffffu);
    return a1 * b1 + (m1 >> 16u) + (m2 >> 16u) + (t >> 16u);
}
fn add64(a: vec2<u32>, b: vec2<u32>) -> vec2<u32> {
    let lo = a.x + b.x;
    return vec2<u32>(lo, a.y + b.y + select(0u, 1u, lo < a.x));
}
// 0 < n < 32
fn rotl64(v: vec2<u32>, n: u32) -> vec2<u32> {
    return vec2<u32>((v.x << n) | (v.y >> (32u - n)), (v.y << n) | (v.x >> (32u - n)));
}
fn rotl32(v: u32, n: u32) -> u32 {
    if (n == 0u) { return v; }
    return (v << n) | (v >> (32u - n));
}
// u32 · u64 constant, mod 2^64
fn mulc(x: u32, c: vec2<u32>) -> vec2<u32> {
    return vec2<u32>(x * c.x, mulhi(x, c.x) + x * c.y);
}
// (r · i) >> 64 for i < 2^32
fn jidx(r: vec2<u32>, i: u32) -> u32 {
    let ph = mulhi(r.x, i);
    let ql = r.y * i;
    let qh = mulhi(r.y, i);
    return qh + select(0u, 1u, ql + ph < ql);
}

// ---- blake3 keyed XOF of "LW1/pow/fill": output block t is one root compression ----

fn rotr(v: u32, n: u32) -> u32 { return (v >> n) | (v << (32u - n)); }

var<private> v: array<u32, 16>;
var<private> m: array<u32, 16>;

fn g(a: u32, b: u32, c: u32, d: u32, mx: u32, my: u32) {
    v[a] = v[a] + v[b] + mx; v[d] = rotr(v[d] ^ v[a], 16u);
    v[c] = v[c] + v[d];      v[b] = rotr(v[b] ^ v[c], 12u);
    v[a] = v[a] + v[b] + my; v[d] = rotr(v[d] ^ v[a], 8u);
    v[c] = v[c] + v[d];      v[b] = rotr(v[b] ^ v[c], 7u);
}
fn round_() {
    g(0u, 4u, 8u, 12u, m[0], m[1]);
    g(1u, 5u, 9u, 13u, m[2], m[3]);
    g(2u, 6u, 10u, 14u, m[4], m[5]);
    g(3u, 7u, 11u, 15u, m[6], m[7]);
    g(0u, 5u, 10u, 15u, m[8], m[9]);
    g(1u, 6u, 11u, 12u, m[10], m[11]);
    g(2u, 7u, 8u, 13u, m[12], m[13]);
    g(3u, 4u, 9u, 14u, m[14], m[15]);
}
fn permute() {
    let o = m;
    m[0] = o[2]; m[1] = o[6]; m[2] = o[3]; m[3] = o[10];
    m[4] = o[7]; m[5] = o[0]; m[6] = o[4]; m[7] = o[13];
    m[8] = o[1]; m[9] = o[11]; m[10] = o[12]; m[11] = o[5];
    m[12] = o[9]; m[13] = o[14]; m[14] = o[15]; m[15] = o[8];
}

@compute @workgroup_size(256)
fn fill(@builtin(global_invocation_id) gid: vec3<u32>) {
    let t = gid.x;
    let lane = gid.y;
    if (lane >= p.lanes || t >= W / 8u) { return; }
    let lb = lane * LS;
    var cv: array<u32, 8>;
    for (var k = 0u; k < 8u; k++) { cv[k] = L[lb + k]; }
    m = array<u32, 16>(0x2F31574Cu, 0x2F776F70u, 0x6C6C6966u, 0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u);
    // flags: CHUNK_START | CHUNK_END | ROOT | KEYED_HASH; block_len 12; counter = output block t
    v = array<u32, 16>(cv[0], cv[1], cv[2], cv[3], cv[4], cv[5], cv[6], cv[7],
                       0x6A09E667u, 0xBB67AE85u, 0x3C6EF372u, 0xA54FF53Au, t, 0u, 12u, 27u);
    round_(); permute();
    round_(); permute();
    round_(); permute();
    round_(); permute();
    round_(); permute();
    round_(); permute();
    round_();
    let c = lane / PER;
    let base = (lane % PER) * W + t * 8u;
    for (var k = 0u; k < 4u; k++) {
        st(c, base + k, vec2<u32>(v[2u * k] ^ v[2u * k + 8u], v[2u * k + 1u] ^ v[2u * k + 9u]));
    }
    for (var k = 0u; k < 4u; k++) {
        st(c, base + 4u + k, vec2<u32>(v[2u * k + 8u] ^ cv[2u * k], v[2u * k + 9u] ^ cv[2u * k + 1u]));
    }
}

// ---- sequential dependency pass over [p.start, p.end), 8 words at a time ----
// Loads for the 8 words are issued together; a read index that lands inside the
// group (j ≥ i, rare) takes the value computed a moment ago instead.

fn dep(prev: vec2<u32>, r: vec2<u32>, q: vec2<u32>) -> vec2<u32> {
    return add64(rotl64(prev, 23u) ^ r, q);
}

@compute @workgroup_size(WG)
fn pass_seg(@builtin(global_invocation_id) gid: vec3<u32>) {
    let lane = gid.x;
    if (lane >= p.lanes) { return; }
    let c = lane / PER;
    let b = (lane % PER) * W;
    var prev = ld(c, b + p.start - 1u);
    var i = p.start;
    // reach a multiple of 4 one word at a time (only the very first segment starts at 1)
    while ((i & 7u) != 0u && i < p.end) {
        let r = ld(c, b + i);
        prev = dep(prev, r, ld(c, b + jidx(r, i)));
        st(c, b + i, prev);
        i++;
    }
    for (; i < p.end; i += 8u) {
        let r0 = ld(c, b + i + 0u); let r1 = ld(c, b + i + 1u); let r2 = ld(c, b + i + 2u); let r3 = ld(c, b + i + 3u); let r4 = ld(c, b + i + 4u); let r5 = ld(c, b + i + 5u); let r6 = ld(c, b + i + 6u); let r7 = ld(c, b + i + 7u);
        let j0 = jidx(r0, i + 0u); let j1 = jidx(r1, i + 1u); let j2 = jidx(r2, i + 2u); let j3 = jidx(r3, i + 3u); let j4 = jidx(r4, i + 4u); let j5 = jidx(r5, i + 5u); let j6 = jidx(r6, i + 6u); let j7 = jidx(r7, i + 7u);
        let q0 = ld(c, b + j0); let q1 = ld(c, b + j1); let q2 = ld(c, b + j2); let q3 = ld(c, b + j3); let q4 = ld(c, b + j4); let q5 = ld(c, b + j5); let q6 = ld(c, b + j6); let q7 = ld(c, b + j7);
        let n0 = dep(prev, r0, q0);
        let n1 = dep(n0, r1, select(q1, n0, j1 == i + 0u));
        let n2 = dep(n1, r2, select(select(q2, n0, j2 == i + 0u), n1, j2 == i + 1u));
        let n3 = dep(n2, r3, select(select(select(q3, n0, j3 == i + 0u), n1, j3 == i + 1u), n2, j3 == i + 2u));
        let n4 = dep(n3, r4, select(select(select(select(q4, n0, j4 == i + 0u), n1, j4 == i + 1u), n2, j4 == i + 2u), n3, j4 == i + 3u));
        let n5 = dep(n4, r5, select(select(select(select(select(q5, n0, j5 == i + 0u), n1, j5 == i + 1u), n2, j5 == i + 2u), n3, j5 == i + 3u), n4, j5 == i + 4u));
        let n6 = dep(n5, r6, select(select(select(select(select(select(q6, n0, j6 == i + 0u), n1, j6 == i + 1u), n2, j6 == i + 2u), n3, j6 == i + 3u), n4, j6 == i + 4u), n5, j6 == i + 5u));
        let n7 = dep(n6, r7, select(select(select(select(select(select(select(q7, n0, j7 == i + 0u), n1, j7 == i + 1u), n2, j7 == i + 2u), n3, j7 == i + 3u), n4, j7 == i + 4u), n5, j7 == i + 5u), n6, j7 == i + 6u));
        st(c, b + i + 0u, n0); st(c, b + i + 1u, n1); st(c, b + i + 2u, n2); st(c, b + i + 3u, n3); st(c, b + i + 4u, n4); st(c, b + i + 5u, n5); st(c, b + i + 6u, n6); st(c, b + i + 7u, n7);
        prev = n7;
    }
}

// ---- the walk, steps [p.start, p.end) ----

const TETRA = array<vec2<u32>, 16>(
    vec2<u32>(0x7F4A7C15u, 0x9E3779B9u), vec2<u32>(0x1CE4E5B9u, 0xBF58476Du),
    vec2<u32>(0x133111EBu, 0x94D049BBu), vec2<u32>(0x99A6026Du, 0x29170147u),
    vec2<u32>(0x7F4A7C15u, 0x9E3779B9u), vec2<u32>(0xE31B1A47u, 0x40A7B892u),
    vec2<u32>(0xECCEEE15u, 0x6B2FB644u), vec2<u32>(0x6659FD93u, 0xD6E8FEB8u),
    vec2<u32>(0x80B583EBu, 0x61C88646u), vec2<u32>(0x1CE4E5B9u, 0xBF58476Du),
    vec2<u32>(0xECCEEE15u, 0x6B2FB644u), vec2<u32>(0x6659FD93u, 0xD6E8FEB8u),
    vec2<u32>(0x80B583EBu, 0x61C88646u), vec2<u32>(0xE31B1A47u, 0x40A7B892u),
    vec2<u32>(0x133111EBu, 0x94D049BBu), vec2<u32>(0x6659FD93u, 0xD6E8FEB8u),
);
var<private> tetra: array<vec2<u32>, 16> = TETRA;

@compute @workgroup_size(WG)
fn walk_seg(@builtin(global_invocation_id) gid: vec3<u32>) {
    let lane = gid.x;
    if (lane >= p.lanes) { return; }
    let c = lane / PER;
    let b = (lane % PER) * W;
    let lb = lane * LS;
    var x = L[lb + 8u]; var y = L[lb + 9u]; var z = L[lb + 10u]; var w = L[lb + 11u];
    var twist = L[lb + 12u];
    for (var step = p.start; step < p.end; step++) {
        let k = (w >> 30u) * 4u;
        let proj = add64(add64(mulc(x, tetra[k]), mulc(y, tetra[k + 1u])), add64(mulc(z, tetra[k + 2u]), mulc(w, tetra[k + 3u])));
        let idx = (proj.x ^ ((proj.x >> 29u) | (proj.y << 3u))) & MASK;
        let mm = ld(c, b + idx);
        let x2 = x + (mm.x | 1u);
        let cx = x2 < x;
        let y2 = select(y, ~y, cx) ^ rotl32(mm.y, x2 & 31u);
        let z2 = z + (rotl32(x2, 13u) ^ y2);
        let cz = z2 < z;
        let w2 = (select(w, ~w, cz) * 0x9E3779B1u) ^ z2;
        twist = twist ^ (select(0u, 1u, cx) | select(0u, 2u, cz));
        x = x2; y = y2; z = z2; w = w2;
        st(c, b + idx, rotl64(mm, 17u) ^ vec2<u32>(w2, x2) ^ vec2<u32>(step, 0u));
    }
    L[lb + 8u] = x; L[lb + 9u] = y; L[lb + 10u] = z; L[lb + 11u] = w;
    L[lb + 12u] = twist;
    if (p.end == STEPS) {
        let a = ld(c, b + (x & MASK));
        let e = ld(c, b + (z & MASK));
        L[lb + 13u] = a.x; L[lb + 14u] = a.y; L[lb + 15u] = e.x; L[lb + 16u] = e.y;
    }
}
