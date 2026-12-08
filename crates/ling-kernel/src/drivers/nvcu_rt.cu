// The LingOS GPU compute runtime's own kernels (drivers/nvcu.rs): the copy that moves data between GPU-visible system memory
// (staging) and VRAM -- BAR1 is not usable for CPU writes, so the GPU itself carries every byte into VRAM -- plus the
// `gpu selftest` workloads. Own code (no NVIDIA library); every parameter is 8 bytes.
//
//   nvcc -cubin -arch=sm_86 -O3 -Xptxas -v -o nvcu_rt.sm86.cubin nvcu_rt.cu
//
// Each kernel must report 0 bytes stack / spills and use constant bank 0 only (the loader binds nothing else).

typedef long long i64;
typedef unsigned long long u64;

// n bytes from src to dst (16-byte words when everything is 16-byte aligned, else 4-byte words when 4-aligned, else bytes).
// grid-stride; any grid.
extern "C" __global__ void rt_copy(u64 dst, u64 src, i64 n) {
    const long long tid = (long long)blockIdx.x * blockDim.x + threadIdx.x;
    const long long step = (long long)gridDim.x * blockDim.x;
    if (((dst | src | (u64)n) & 15) == 0) {
        const uint4* s = (const uint4*)src;
        uint4* d = (uint4*)dst;
        for (long long i = tid; i < n / 16; i += step) d[i] = s[i];
    } else if (((dst | src | (u64)n) & 3) == 0) {
        const unsigned* s = (const unsigned*)src;
        unsigned* d = (unsigned*)dst;
        for (long long i = tid; i < n / 4; i += step) d[i] = s[i];
    } else {
        const unsigned char* s = (const unsigned char*)src;
        unsigned char* d = (unsigned char*)dst;
        for (long long i = tid; i < n; i += step) d[i] = s[i];
    }
}

// n 32-bit words of dst = value
extern "C" __global__ void rt_fill(u64 dst, i64 value, i64 n) {
    unsigned* d = (unsigned*)dst;
    for (long long i = (long long)blockIdx.x * blockDim.x + threadIdx.x; i < n; i += (long long)gridDim.x * blockDim.x) d[i] = (unsigned)value;
}

// c = a + b (n floats)
extern "C" __global__ void rt_vadd(const float* a, const float* b, float* c, i64 n) {
    for (long long i = (long long)blockIdx.x * blockDim.x + threadIdx.x; i < n; i += (long long)gridDim.x * blockDim.x) c[i] = a[i] + b[i];
}

// C[M][N] = A[M][K] B[K][N], row-major f32, 16 x 16 tiles through shared memory; grid (ceil(N/16), ceil(M/16)), 256 threads.
extern "C" __global__ void __launch_bounds__(256) rt_sgemm(const float* A, const float* B, float* C, i64 M, i64 N, i64 K) {
    __shared__ float As[16][17];
    __shared__ float Bs[16][17];
    const int tx = threadIdx.x % 16, ty = threadIdx.x / 16;
    const long long row = (long long)blockIdx.y * 16 + ty, col = (long long)blockIdx.x * 16 + tx;
    float acc = 0.f;
    for (long long k0 = 0; k0 < K; k0 += 16) {
        As[ty][tx] = (row < M && k0 + tx < K) ? A[row * K + k0 + tx] : 0.f;
        Bs[ty][tx] = (k0 + ty < K && col < N) ? B[(k0 + ty) * N + col] : 0.f;
        __syncthreads();
#pragma unroll
        for (int k = 0; k < 16; k++) acc = fmaf(As[ty][k], Bs[k][tx], acc);
        __syncthreads();
    }
    if (row < M && col < N) C[row * N + col] = acc;
}
