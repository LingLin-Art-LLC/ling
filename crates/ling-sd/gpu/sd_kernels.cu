// ling-sd's GPU kernels: every layer kind of an SD 1.5 pass (ops.rs) for a CUDA-capable NVIDIA GPU, compiled once on a
// development machine and embedded as src/sd_kernels.sm86.cubin:
//
//   nvcc -cubin -arch=sm_86 -O3 -Xptxas -v -o ../src/sd_kernels.sm86.cubin sd_kernels.cu
//
// (ptxas must report 0 bytes stack frame / spills for every kernel.) Own code, no NVIDIA library (no cuBLAS / cuDNN).
//
// Every kernel parameter is 8 bytes (a pointer or a long long): the launchers in src/gpu.rs pass a list of u64s.
// Layouts are exactly the CPU engine's:
//  * activations: tokens x channels, f32, channels innermost, contiguous;
//  * linear weights: ceil(N/16) panels of K x 16 f16 ("[npan][k][16]");
//  * 3x3 convolution weights: "[9][npan][cin][16]" f16 (tap-major), the GEMM's K index is tap * cin + ci.
// Nothing here uses local memory, constant bank 2 or global __device__ variables (the LingOS loader binds only bank 0).

#include <cuda_fp16.h>

typedef long long i64;

#define BM 128
#define BN 64
#define BK 16

struct ConvArgs {
    const float* x;   // input rows [r0, ...) of the source image: [row][ws][cin]
    const float* sc;  // per-channel affine (or null)
    const float* sh;
    int cin, hs, ws, up, stride, lo, silu, y0, wo, r0;
};

// (tap, channel) of GEMM K index k for a convolution, stepped forward by `d`
__device__ __forceinline__ void step_tc(int& t, int& ci, int d, int cin) {
    ci += d;
    while (ci >= cin) {
        ci -= cin;
        t++;
    }
}

// C[M][N] (row stride ldc) (+)= A[M][K] * W + bias, A either a plain row-major matrix (linear) or the implicit im2col of a
// 3x3 convolution (conv: with the folded group norm affine + SiLU of the previous layer and the 2x nearest upsample).
// Element indices stay below 2^31 for every SD 1.5 layer (the largest activation is 512 x 512 x 256 floats, the largest
// weight 9 x 2560 x 1280 halves), so the index math is 32-bit. 256 threads, a 128 x 64 tile each, 8 x 4 per thread.
template <bool CONV>
__device__ __forceinline__ void gemm_tile(const float* __restrict__ A, int lda, const ConvArgs& cv, const __half* __restrict__ W, int npan,
                                          const float* __restrict__ bias, float* __restrict__ C, int ldc, int M, int N, int K, int acc, int kchunk) {
    __shared__ __align__(16) float As[BK][BM];
    __shared__ __align__(16) float Bs[BK][BN];
    const int tid = threadIdx.x;
    const int m0 = blockIdx.x * BM;
    const int n0 = blockIdx.y * BN;
    const int tx = tid % 16; // 4 output columns each
    const int ty = tid / 16; // 8 output rows each
    float accv[8][4];
#pragma unroll
    for (int i = 0; i < 8; i++)
#pragma unroll
        for (int j = 0; j < 4; j++) accv[i][j] = 0.f;

    // A loads: this thread's k column (tid % 16) of rows tid / 16 + 16 * i
    const int ak = tid % 16;
    const int ar = tid / 16;
    // conv: the top-left input pixel (upsampled coordinates) of each loaded row's 3x3 window; rows past M read nothing
    int iy[8], ix[8];
    if (CONV) {
#pragma unroll
        for (int i = 0; i < 8; i++) {
            const int m = m0 + ar + 16 * i;
            iy[i] = m < M ? (cv.y0 + m / cv.wo) * cv.stride - cv.lo : -(1 << 28);
            ix[i] = (m % cv.wo) * cv.stride - cv.lo;
        }
    }
    // B loads: k row tid / 16, 4 columns (tid % 16) * 4
    const int bk = tid / 16;
    const int bn = (tid % 16) * 4;
    const int he = cv.hs << cv.up, we = cv.ws << cv.up;
    // conv: (tap, channel) of this thread's A column and B row, advanced by BK each tile
    // split K: this block sums K range [kb0, kb1) into its own slab of C (the caller reduces the slabs)
    const int kb0 = blockIdx.z * kchunk, kb1 = min(K, kb0 + kchunk);
    if (gridDim.z > 1) C += (long long)blockIdx.z * M * ldc;
    int at = 0, aci = kb0 + ak, bt = 0, bci = kb0 + bk;
    if (CONV) {
        at = (kb0 + ak) / cv.cin;
        aci = kb0 + ak - at * cv.cin;
        bt = (kb0 + bk) / cv.cin;
        bci = kb0 + bk - bt * cv.cin;
    }
    const int bp = (n0 + bn) / 16, bj = (n0 + bn) % 16;
    const bool bvalid = n0 + bn < npan * 16;

    for (int k0 = kb0; k0 < kb1; k0 += BK) {
        // ---- A tile -> As[k][m]
        const int kk = k0 + ak;
        if (!CONV) {
#pragma unroll
            for (int i = 0; i < 8; i++) {
                const int m = m0 + ar + 16 * i;
                As[ak][ar + 16 * i] = (m < M && kk < kb1) ? A[(long long)m * lda + kk] : 0.f;
            }
        } else {
            const int ky = at / 3, kx = at - ky * 3;
            float s = 1.f, h = 0.f;
            const bool kin = kk < kb1;
            if (kin && cv.sc) {
                s = cv.sc[aci];
                h = cv.sh[aci];
            }
#pragma unroll
            for (int i = 0; i < 8; i++) {
                float v = 0.f;
                const int yi = iy[i] + ky;
                const int xi = ix[i] + kx;
                if (kin && yi >= 0 && yi < he && xi >= 0 && xi < we) {
                    const int ys = (yi >> cv.up) - cv.r0, xs = xi >> cv.up;
                    v = cv.x[(ys * cv.ws + xs) * cv.cin + aci];
                    if (cv.sc) v = v * s + h;
                    if (cv.silu) v = v / (1.f + expf(-v));
                }
                As[ak][ar + 16 * i] = v;
            }
            step_tc(at, aci, BK, cv.cin);
        }
        // ---- B tile -> Bs[k][n] (f16 panels widened)
        {
            const int kb = k0 + bk;
            float b0 = 0.f, b1 = 0.f, b2 = 0.f, b3 = 0.f;
            if (kb < kb1 && bvalid) {
                const int idx = CONV ? ((bt * npan + bp) * cv.cin + bci) * 16 + bj : (bp * K + kb) * 16 + bj;
                const __half2* w2 = reinterpret_cast<const __half2*>(W + idx);
                const float2 f0 = __half22float2(w2[0]);
                const float2 f1 = __half22float2(w2[1]);
                b0 = f0.x;
                b1 = f0.y;
                b2 = f1.x;
                b3 = f1.y;
            }
            if (CONV) step_tc(bt, bci, BK, cv.cin);
            *reinterpret_cast<float4*>(&Bs[bk][bn]) = make_float4(b0, b1, b2, b3);
        }
        __syncthreads();
#pragma unroll
        for (int k = 0; k < BK; k++) {
            const float4 a0 = *reinterpret_cast<const float4*>(&As[k][ty * 8]);
            const float4 a1 = *reinterpret_cast<const float4*>(&As[k][ty * 8 + 4]);
            const float4 b = *reinterpret_cast<const float4*>(&Bs[k][tx * 4]);
            const float a[8] = {a0.x, a0.y, a0.z, a0.w, a1.x, a1.y, a1.z, a1.w};
            const float bb[4] = {b.x, b.y, b.z, b.w};
#pragma unroll
            for (int i = 0; i < 8; i++)
#pragma unroll
                for (int j = 0; j < 4; j++) accv[i][j] = fmaf(a[i], bb[j], accv[i][j]);
        }
        __syncthreads();
    }
#pragma unroll
    for (int i = 0; i < 8; i++) {
        const int m = m0 + ty * 8 + i;
        if (m >= M) continue;
#pragma unroll
        for (int j = 0; j < 4; j++) {
            const int n = n0 + tx * 4 + j;
            if (n >= N) continue;
            float v = accv[i][j];
            if (bias) v += bias[n];
            float* c = C + (long long)m * ldc + n;
            if (acc) v += *c;
            *c = v;
        }
    }
}

// y = x W^T + b (+ y when acc): A [M][K] row stride lda, W panels, C [M][N] row stride ldc. grid (ceil(M/128), ceil(N/64)), 256 threads.
extern "C" __global__ void __launch_bounds__(256) sd_linear(const float* A, const __half* W, const float* bias, float* C, i64 M, i64 N, i64 K,
                                                            i64 lda, i64 ldc, i64 acc, i64 kchunk) {
    ConvArgs cv = {nullptr, nullptr, nullptr, 1, 0, 0, 0, 1, 0, 0, 0, 1, 0};
    gemm_tile<false>(A, (int)lda, cv, W, (int)((N + 15) / 16), bias, C, (int)ldc, (int)M, (int)N, (int)K, (int)acc, (int)kchunk);
}

// 3x3 convolution of output rows [y0, y0 + M / wo) (width wo) of a source image hs x ws (2x upsampled when up), whose rows
// from r0 on are at x. Out: [M][N] contiguous. grid (ceil(M/128), ceil(N/64)), 256 threads.
extern "C" __global__ void __launch_bounds__(256) sd_conv3(const float* x, const __half* W, const float* bias, float* C, const float* sc,
                                                           const float* sh, i64 M, i64 N, i64 cin, i64 hs, i64 ws, i64 up, i64 stride,
                                                           i64 lo, i64 silu, i64 y0, i64 wo, i64 r0, i64 acc, i64 kchunk) {
    ConvArgs cv = {x, sc, sh, (int)cin, (int)hs, (int)ws, (int)up, (int)stride, (int)lo, (int)silu, (int)y0, (int)wo, (int)r0};
    gemm_tile<true>(nullptr, 0, cv, W, (int)((N + 15) / 16), bias, C, (int)N, (int)M, (int)N, (int)(9 * cin), (int)acc, (int)kchunk);
}

// softmax(q k^T / sqrt(d)) v per head, flash style (online softmax, nothing T x S kept). q: [T][C] (a band of queries whose
// first is absolute query q0, for the causal mask), k / v: [S][C], o: [T][C]. d = C / heads <= 160.
// grid (ceil(T / 32), heads), 256 threads: 8 threads per query row.
#define AQ 32
#define AS 32
#define MAXD 160
extern "C" __global__ void __launch_bounds__(256) sd_attn(const float* q, const float* k, const float* v, float* o, i64 T, i64 S, i64 C,
                                                          i64 heads, i64 causal, i64 q0) {
    __shared__ float Qs[AQ][MAXD + 1];
    __shared__ float KV[AS][MAXD + 1];
    __shared__ float Ps[AQ][AS + 1];
    const int tid = threadIdx.x;
    const int r = tid / 8, c = tid % 8;
    const int h = blockIdx.y;
    const int d = (int)(C / heads);
    const int cc = (int)C;
    const int t0 = blockIdx.x * AQ;
    const int tn = (int)T, sn = (int)S;
    const float scale = rsqrtf((float)d);
    for (int i = tid; i < AQ * d; i += 256) {
        const int rr = i / d, e = i % d;
        Qs[rr][e] = (t0 + rr < tn) ? q[(long long)(t0 + rr) * cc + h * d + e] : 0.f;
    }
    float accv[MAXD / 8];
#pragma unroll
    for (int i = 0; i < MAXD / 8; i++) accv[i] = 0.f;
    float mrow = -1e30f, lrow = 0.f;
    const long long qa = q0 + t0 + r; // this row's absolute query index
    for (int s0 = 0; s0 < sn; s0 += AS) {
        __syncthreads();
        for (int i = tid; i < AS * d; i += 256) {
            const int j = i / d, e = i % d;
            KV[j][e] = (s0 + j < sn) ? k[(long long)(s0 + j) * cc + h * d + e] : 0.f;
        }
        __syncthreads();
        float sv[AS / 8];
        bool live[AS / 8];
        float tmax = -1e30f;
#pragma unroll
        for (int i = 0; i < AS / 8; i++) {
            const int j = c + 8 * i;
            const int s = s0 + j;
            live[i] = s < sn && !(causal && s > qa);
            float acc = 0.f;
            for (int e = 0; e < d; e++) acc = fmaf(Qs[r][e], KV[j][e], acc);
            sv[i] = acc * scale;
            if (live[i]) tmax = fmaxf(tmax, sv[i]);
        }
        tmax = fmaxf(tmax, __shfl_xor_sync(0xffffffff, tmax, 1, 8));
        tmax = fmaxf(tmax, __shfl_xor_sync(0xffffffff, tmax, 2, 8));
        tmax = fmaxf(tmax, __shfl_xor_sync(0xffffffff, tmax, 4, 8));
        const float mnew = fmaxf(mrow, tmax);
        const float corr = expf(mrow - mnew);
        float psum = 0.f;
#pragma unroll
        for (int i = 0; i < AS / 8; i++) {
            const float p = live[i] ? expf(sv[i] - mnew) : 0.f;
            Ps[r][c + 8 * i] = p;
            psum += p;
        }
        psum += __shfl_xor_sync(0xffffffff, psum, 1, 8);
        psum += __shfl_xor_sync(0xffffffff, psum, 2, 8);
        psum += __shfl_xor_sync(0xffffffff, psum, 4, 8);
        lrow = lrow * corr + psum;
        mrow = mnew;
#pragma unroll
        for (int i = 0; i < MAXD / 8; i++) accv[i] *= corr;
        __syncthreads();
        for (int i = tid; i < AS * d; i += 256) {
            const int j = i / d, e = i % d;
            KV[j][e] = (s0 + j < sn) ? v[(long long)(s0 + j) * cc + h * d + e] : 0.f;
        }
        __syncthreads();
#pragma unroll
        for (int i = 0; i < MAXD / 8; i++) {
            const int e = c + 8 * i;
            if (e < d) {
                float a = accv[i];
#pragma unroll 8
                for (int j = 0; j < AS; j++) a = fmaf(Ps[r][j], KV[j][e], a);
                accv[i] = a;
            }
        }
    }
    if (t0 + r < tn) {
        const float inv = lrow > 0.f ? 1.f / lrow : 0.f;
#pragma unroll
        for (int i = 0; i < MAXD / 8; i++) {
            const int e = c + 8 * i;
            if (e < d) o[(long long)(t0 + r) * cc + h * d + e] = accv[i] * inv;
        }
    }
}

// ---- the rest of a UNet / VAE / CLIP pass, so activations never leave the GPU -------------------------------------------

// group norm statistics: block j sums tokens [j * per, (j + 1) * per); part[j][g] = (sum, sum of squares) as doubles.
// groups <= 64.
extern "C" __global__ void __launch_bounds__(256) sd_gn_stats(const float* x, double* part, i64 toks, i64 c, i64 groups, i64 per) {
    __shared__ double acc[128];
    const int tid = threadIdx.x;
    if (tid < 128) acc[tid] = 0.0;
    __syncthreads();
    const int cc = (int)c, cpg = (int)(c / groups);
    const long long t0 = (long long)blockIdx.x * per;
    const long long t1 = min((long long)toks, t0 + per);
    for (int ch = tid; ch < cc; ch += 256) {
        float s = 0.f, q = 0.f;
        for (long long t = t0; t < t1; t++) {
            const float v = x[t * cc + ch];
            s += v;
            q = fmaf(v, v, q);
        }
        const int g = ch / cpg;
        atomicAdd(&acc[g * 2], (double)s);
        atomicAdd(&acc[g * 2 + 1], (double)q);
    }
    __syncthreads();
    if (tid < groups * 2) part[(long long)blockIdx.x * groups * 2 + tid] = acc[tid];
}

// out = silu?(x * sc[ch] + sh[ch]); n = tokens * c
extern "C" __global__ void sd_affine(const float* x, const float* sc, const float* sh, float* out, i64 n, i64 c, i64 silu) {
    for (long long i = (long long)blockIdx.x * blockDim.x + threadIdx.x; i < n; i += (long long)gridDim.x * blockDim.x) {
        const int ch = (int)(i % c);
        float v = x[i] * sc[ch] + sh[ch];
        if (silu) v = v / (1.f + expf(-v));
        out[i] = v;
    }
}

// layer norm over each token's c channels: one warp per token (two passes: mean, then the squared deviations).
// eps_bits: the f32 epsilon's bit pattern. grid ceil(toks / 8), 256 threads.
extern "C" __global__ void __launch_bounds__(256) sd_layernorm(const float* x, const float* g, const float* b, float* out, i64 toks, i64 c, i64 eps_bits) {
    const long long t = (long long)blockIdx.x * 8 + threadIdx.x / 32;
    const int lane = threadIdx.x % 32;
    if (t >= toks) return;
    const int cc = (int)c;
    const float eps = __int_as_float((int)eps_bits);
    const float* r = x + t * cc;
    float s = 0.f;
#pragma unroll 1
    for (int i = lane; i < cc; i += 32) s += r[i];
    for (int o = 16; o > 0; o >>= 1) s += __shfl_xor_sync(0xffffffff, s, o);
    const float inv_c = __frcp_rn((float)cc);
    const float mean = s * inv_c;
    float q = 0.f;
#pragma unroll 1
    for (int i = lane; i < cc; i += 32) {
        const float d = r[i] - mean;
        q = fmaf(d, d, q);
    }
    for (int o = 16; o > 0; o >>= 1) q += __shfl_xor_sync(0xffffffff, q, o);
    const float rs = rsqrtf(q * inv_c + eps);
    float* w = out + t * cc;
#pragma unroll 1
    for (int i = lane; i < cc; i += 32) w[i] = (r[i] - mean) * rs * g[i] + b[i];
}

// GEGLU: out[t][i] = x[t][i] * gelu(x[t][n + i]) (erf form, or tanh when asked)
extern "C" __global__ void sd_geglu(const float* x, float* out, i64 toks, i64 n, i64 tanh_form) {
    const long long total = toks * n;
    for (long long i = (long long)blockIdx.x * blockDim.x + threadIdx.x; i < total; i += (long long)gridDim.x * blockDim.x) {
        const long long t = i / n, j = i % n;
        const float a = x[t * 2 * n + j];
        const float g = x[t * 2 * n + n + j];
        const float ge = tanh_form ? 0.5f * g * (1.f + tanhf(0.7978846f * (g + 0.044715f * g * g * g))) : 0.5f * g * (1.f + erff(g * 0.70710678f));
        out[i] = a * ge;
    }
}

// in place: kind 0 = SiLU, 1 = CLIP's quick GELU (x * sigmoid(1.702 x))
extern "C" __global__ void sd_act(float* x, i64 n, i64 kind) {
    const float k = kind ? 1.702f : 1.f;
    for (long long i = (long long)blockIdx.x * blockDim.x + threadIdx.x; i < n; i += (long long)gridDim.x * blockDim.x) {
        const float v = x[i];
        x[i] = v / (1.f + expf(-k * v));
    }
}

// channel concatenation [a | b]
extern "C" __global__ void sd_concat(const float* a, const float* b, float* out, i64 toks, i64 ca, i64 cb) {
    const long long c = ca + cb, total = toks * c;
    for (long long i = (long long)blockIdx.x * blockDim.x + threadIdx.x; i < total; i += (long long)gridDim.x * blockDim.x) {
        const long long t = i / c, j = i % c;
        out[i] = j < ca ? a[t * ca + j] : b[t * cb + (j - ca)];
    }
}

// n floats
extern "C" __global__ void sd_copy(const float* src, float* dst, i64 n) {
    for (long long i = (long long)blockIdx.x * blockDim.x + threadIdx.x; i < n; i += (long long)gridDim.x * blockDim.x) dst[i] = src[i];
}

// split-K: out[m][n] (row stride ldc) = (acc ? out : 0) + bias[n] + sum over the slabs ws[z][m][n] (fixed order)
extern "C" __global__ void sd_splitk(const float* ws, float* out, const float* bias, i64 M, i64 N, i64 ldc, i64 splits, i64 acc) {
    const long long total = M * N;
    for (long long i = (long long)blockIdx.x * blockDim.x + threadIdx.x; i < total; i += (long long)gridDim.x * blockDim.x) {
        const long long m = i / N, n = i % N;
        float v = 0.f;
        for (int z = 0; z < splits; z++) v += ws[z * total + i];
        if (bias) v += bias[n];
        float* c = out + m * ldc + n;
        if (acc) v += *c;
        *c = v;
    }
}
