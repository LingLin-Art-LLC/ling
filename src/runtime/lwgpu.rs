//! HyperTorus mining on a GPU through wgpu (Vulkan / DX12 / Metal), ling-wallet DESIGN §6.
//!
//! A batch hashes `lanes` consecutive nonces at once, each in its own 16 MiB scratchpad. The
//! CPU derives every lane's seed and the final SHAKE256 hash; the GPU runs the blake3 fill, the
//! dependency pass and the walk (`hypertorus.wgsl`). The result is bit-identical to
//! `ling_crypto::hypertorus::HyperTorus::hash`; [`GpuMiner::open`] checks that on the device
//! before any mining is trusted to it.
//!
//! Builtins (lwcrypto.rs): `lw_gpu_list`, `lw_gpu_open`, `lw_gpu_search`, `lw_gpu_close`.

use ling_crypto::hypertorus::{finish, meets_difficulty, seed, HyperTorus, STEPS};

const WORDS: u64 = 1 << 21; // scratchpad words per lane
const LANE_BYTES: u64 = WORDS * 8; // 16 MiB
const LS: u64 = 20; // u32 slots per lane in the lane buffer (see the shader)
/// Dependency-pass and walk steps per dispatch: short enough that no dispatch runs for long.
const PASS_SEG: u32 = 1 << 16;
const WALK_SEG: u32 = 1 << 15;
const PARAM_STRIDE: u64 = 256; // min_uniform_buffer_offset_alignment upper bound

pub struct GpuInfo {
    pub name: String,
    pub backend: String,
    /// Device-local memory in bytes, or 0 when the backend doesn't say (then size by hand).
    pub vram: u64,
}

/// Device-local memory of an adapter. Vulkan reports its heaps; the other backends don't
/// through wgpu, so they return 0 and the caller falls back to a modest default.
fn vram_of(a: &wgpu::Adapter) -> u64 {
    #[cfg(not(target_vendor = "apple"))]
    {
        if a.get_info().backend == wgpu::Backend::Vulkan {
            // SAFETY: only reads properties through the live adapter's instance
            return unsafe {
                a.as_hal::<wgpu::hal::api::Vulkan, _, _>(|ha| {
                    ha.map_or(0, |ha| {
                        let props = ha.shared_instance().raw_instance().get_physical_device_memory_properties(ha.raw_physical_device());
                        props.memory_heaps[..props.memory_heap_count as usize]
                            .iter()
                            .filter(|h| h.flags.as_raw() & 1 != 0) // DEVICE_LOCAL
                            .map(|h| h.size)
                            .max()
                            .unwrap_or(0)
                    })
                })
            };
        }
    }
    let _ = a;
    0
}

/// The GPUs worth mining on, from the best backend that reports any: Vulkan or Metal, else DX12
/// (DX12 can list one card several times; Vulkan lists each once). Never a software rasteriser.
fn adapters() -> Vec<wgpu::Adapter> {
    let inst = wgpu::Instance::new(wgpu::InstanceDescriptor { backends: wgpu::Backends::PRIMARY, ..Default::default() });
    let real = |i: &wgpu::AdapterInfo| matches!(i.device_type, wgpu::DeviceType::DiscreteGpu | wgpu::DeviceType::IntegratedGpu);
    let all: Vec<wgpu::Adapter> = inst.enumerate_adapters(wgpu::Backends::PRIMARY).into_iter().filter(|a| real(&a.get_info())).collect();
    let best = [wgpu::Backend::Vulkan, wgpu::Backend::Metal, wgpu::Backend::Dx12]
        .into_iter()
        .find(|b| all.iter().any(|a| a.get_info().backend == *b));
    all.into_iter().filter(|a| Some(a.get_info().backend) == best).collect()
}

/// The GPUs [`GpuMiner::open`] can use, in its index order.
pub fn list() -> Vec<GpuInfo> {
    adapters()
        .iter()
        .map(|a| {
            let i = a.get_info();
            GpuInfo { name: i.name, backend: format!("{:?}", i.backend), vram: vram_of(a) }
        })
        .collect()
}

pub struct GpuMiner {
    device: wgpu::Device,
    queue: wgpu::Queue,
    fill: wgpu::ComputePipeline,
    pass: wgpu::ComputePipeline,
    walk: wgpu::ComputePipeline,
    bind: wgpu::BindGroup,
    lane_buf: wgpu::Buffer,
    read_buf: wgpu::Buffer,
    _keep: Vec<wgpu::Buffer>,
    lanes: u32,
    wg: u32,
    pub name: String,
}

/// Segment table: (start, end) for fill (one entry), then the pass, then the walk.
fn segments() -> Vec<(u32, u32)> {
    let mut v = vec![(0, 0)];
    let mut i = 0u32;
    while (i as u64) < WORDS {
        v.push((i.max(1), i + PASS_SEG));
        i += PASS_SEG;
    }
    let mut i = 0u32;
    while (i as usize) < STEPS {
        v.push((i, i + WALK_SEG));
        i += WALK_SEG;
    }
    v
}

/// The shader for `nb` scratch buffers of `per` lanes each, workgroup size `wg`.
fn shader(nb: u32, per: u32, wg: u32) -> String {
    let mut decl = format!("const PER: u32 = {per}u;\n");
    for k in 0..nb {
        decl += &format!("@group(0) @binding({}) var<storage, read_write> s{k}: array<vec2<u32>>;\n", k + 2);
    }
    let mut ld = String::from("fn ld(c: u32, i: u32) -> vec2<u32> {\n    switch c {\n");
    let mut st = String::from("fn st(c: u32, i: u32, v: vec2<u32>) {\n    switch c {\n");
    for k in 0..nb {
        let case = if k + 1 == nb { "default".to_string() } else { format!("case {k}u") };
        ld += &format!("        {case}: {{ return s{k}[i]; }}\n");
        st += &format!("        {case}: {{ s{k}[i] = v; }}\n");
    }
    ld += "    }\n}\n";
    st += "    }\n}\n";
    include_str!("hypertorus.wgsl")
        .replace("//SCRATCH", &(decl + &ld + &st))
        .replace("@workgroup_size(WG)", &format!("@workgroup_size({wg})"))
}

impl GpuMiner {
    /// Open GPU `index` (from [`list`]) with room for `lanes` nonces per batch (16 MiB of GPU
    /// memory each) and `wg` lanes per workgroup (1 spreads few lanes over the most cores).
    pub fn open(index: usize, lanes: u32, wg: u32) -> Result<GpuMiner, String> {
        let adapter = adapters().into_iter().nth(index).ok_or("no such GPU")?;
        let info = adapter.get_info();
        let al = adapter.limits();
        let per = (al.max_storage_buffer_binding_size as u64).min(al.max_buffer_size) / LANE_BYTES;
        if per == 0 {
            return Err("GPU storage buffers are too small for a 16 MiB scratchpad".into());
        }
        let per = per.min(u32::MAX as u64 / WORDS) as u32; // word index within a buffer stays < 2^32
        // one binding holds the lane table; every other one up to `per` lanes of scratchpad
        let max_lanes = al.max_storage_buffers_per_shader_stage.saturating_sub(1).saturating_mul(per);
        if max_lanes == 0 {
            return Err("this GPU can't bind enough storage buffers to mine".into());
        }
        let lanes = lanes.clamp(1, max_lanes);
        let nb = lanes.div_ceil(per);
        let limits = wgpu::Limits {
            max_storage_buffer_binding_size: al.max_storage_buffer_binding_size,
            max_buffer_size: al.max_buffer_size,
            max_storage_buffers_per_shader_stage: nb + 1,
            max_bindings_per_bind_group: al.max_bindings_per_bind_group,
            ..wgpu::Limits::downlevel_defaults()
        };
        let (device, queue) = pollster::block_on(adapter.request_device(
            &wgpu::DeviceDescriptor {
                label: Some("hypertorus"),
                required_features: wgpu::Features::empty(),
                required_limits: limits,
                memory_hints: wgpu::MemoryHints::Performance,
            },
            None,
        ))
        .map_err(|e| format!("GPU device: {e}"))?;
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("hypertorus.wgsl"),
            source: wgpu::ShaderSource::Wgsl(shader(nb, per, wg).into()),
        });
        let mut entries = vec![
            storage_entry(0),
            wgpu::BindGroupLayoutEntry {
                binding: 1,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: true,
                    min_binding_size: wgpu::BufferSize::new(16),
                },
                count: None,
            },
        ];
        for k in 0..nb {
            entries.push(storage_entry(k + 2));
        }
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor { label: None, entries: &entries });
        let pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor { label: None, bind_group_layouts: &[&layout], push_constant_ranges: &[] });
        let mk = |entry: &str| {
            device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some(entry),
                layout: Some(&pl),
                module: &module,
                entry_point: entry,
                compilation_options: Default::default(),
                cache: None,
            })
        };
        let (fill, pass, walk) = (mk("fill"), mk("pass_seg"), mk("walk_seg"));

        device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
        let buf = |label: &str, size: u64, usage: wgpu::BufferUsages| {
            device.create_buffer(&wgpu::BufferDescriptor { label: Some(label), size, usage, mapped_at_creation: false })
        };
        let lane_bytes = lanes as u64 * LS * 4;
        let lane_buf = buf("lanes", lane_bytes, wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::COPY_SRC);
        let read_buf = buf("readback", lane_bytes, wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST);
        let segs = segments();
        let params = buf("params", segs.len() as u64 * PARAM_STRIDE, wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST);
        let mut pbytes = vec![0u8; segs.len() * PARAM_STRIDE as usize];
        for (k, (a, b)) in segs.iter().enumerate() {
            let o = k * PARAM_STRIDE as usize;
            pbytes[o..o + 4].copy_from_slice(&a.to_le_bytes());
            pbytes[o + 4..o + 8].copy_from_slice(&b.to_le_bytes());
            pbytes[o + 8..o + 12].copy_from_slice(&lanes.to_le_bytes());
        }
        queue.write_buffer(&params, 0, &pbytes);
        let mut scratch = Vec::new();
        let mut left = lanes;
        for _ in 0..nb {
            let n = left.min(per);
            left -= n;
            scratch.push(buf("scratch", n as u64 * LANE_BYTES, wgpu::BufferUsages::STORAGE));
        }
        let mut bents = vec![
            wgpu::BindGroupEntry { binding: 0, resource: lane_buf.as_entire_binding() },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding { buffer: &params, offset: 0, size: wgpu::BufferSize::new(16) }),
            },
        ];
        for (k, sb) in scratch.iter().enumerate() {
            bents.push(wgpu::BindGroupEntry { binding: k as u32 + 2, resource: sb.as_entire_binding() });
        }
        let bind = device.create_bind_group(&wgpu::BindGroupDescriptor { label: None, layout: &layout, entries: &bents });
        if let Some(e) = pollster::block_on(device.pop_error_scope()) {
            return Err(format!("not enough GPU memory for {lanes} lanes ({} MiB): {e}", lanes as u64 * 16));
        }
        scratch.push(params);
        let miner = GpuMiner { device, queue, fill, pass, walk, bind, lane_buf, read_buf, _keep: scratch, lanes, wg, name: info.name };
        miner.self_test()?;
        Ok(miner)
    }

    /// One batch checked against the CPU reference (first, middle and last lane): a driver or
    /// shader-compiler bug must never mine invalid work, so a mismatch refuses the device.
    fn self_test(&self) -> Result<(), String> {
        let prefix = b"LW1/pow/gpu-self-test";
        let got = self.hash_batch(prefix, 0)?;
        let mut ht = HyperTorus::new();
        for k in [0, got.len() / 2, got.len() - 1] {
            let mut input = prefix.to_vec();
            input.extend_from_slice(&(k as u64).to_le_bytes());
            if ht.hash(&input) != got[k] {
                return Err(format!("{} computed a wrong HyperTorus hash in its self-test; not mining on it", self.name));
            }
        }
        Ok(())
    }

    pub fn lanes(&self) -> u32 {
        self.lanes
    }

    /// Hash nonces `start .. start + lanes()` of `prefix ‖ u64_le(nonce)`; returns every lane's pow hash.
    pub fn hash_batch(&self, prefix: &[u8], start: u64) -> Result<Vec<[u8; 32]>, String> {
        let n = self.lanes as usize;
        let mut inputs = Vec::with_capacity(n);
        let mut words = vec![0u32; n * LS as usize];
        for k in 0..n {
            let mut input = prefix.to_vec();
            input.extend_from_slice(&start.wrapping_add(k as u64).to_le_bytes());
            let seed = seed(&input);
            for (q, ch) in seed[0..48].chunks_exact(4).enumerate() {
                words[k * LS as usize + q] = u32::from_le_bytes(ch.try_into().unwrap());
            }
            inputs.push(input);
        }
        self.queue.write_buffer(&self.lane_buf, 0, as_bytes(&words));
        let segs = segments();
        let npass = (WORDS / PASS_SEG as u64) as usize;
        let mut enc = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
        {
            let mut cp = enc.begin_compute_pass(&wgpu::ComputePassDescriptor { label: None, timestamp_writes: None });
            for seg in 0..segs.len() {
                let phase = if seg == 0 { 1 } else if seg <= npass { 2 } else { 3 };
                cp.set_pipeline(match phase { 1 => &self.fill, 2 => &self.pass, _ => &self.walk });
                cp.set_bind_group(0, &self.bind, &[(seg as u64 * PARAM_STRIDE) as u32]);
                if phase == 1 {
                    cp.dispatch_workgroups((WORDS / 8 / 256) as u32, self.lanes, 1);
                } else {
                    cp.dispatch_workgroups(self.lanes.div_ceil(self.wg), 1, 1);
                }
            }
        }
        enc.copy_buffer_to_buffer(&self.lane_buf, 0, &self.read_buf, 0, n as u64 * LS * 4);
        self.queue.submit([enc.finish()]);
        self.read_buf.slice(..).map_async(wgpu::MapMode::Read, |_| {});
        self.device.poll(wgpu::Maintain::Wait);
        let mut out = Vec::with_capacity(n);
        {
            let data = self.read_buf.slice(..).get_mapped_range();
            let w = |k: usize, q: usize| {
                let o = (k * LS as usize + q) * 4;
                u32::from_le_bytes(data[o..o + 4].try_into().unwrap())
            };
            for k in 0..n {
                let p = [w(k, 8), w(k, 9), w(k, 10), w(k, 11)];
                let a = (w(k, 14) as u64) << 32 | w(k, 13) as u64;
                let b = (w(k, 16) as u64) << 32 | w(k, 15) as u64;
                out.push(finish(&inputs[k], p, w(k, 12), a, b));
            }
        }
        self.read_buf.unmap();
        Ok(out)
    }

    /// One batch: the first lane whose hash meets `difficulty`, and how many were hashed.
    pub fn search(&self, prefix: &[u8], start: u64, difficulty: u128) -> Result<(Option<(u64, [u8; 32])>, u64), String> {
        let hashes = self.hash_batch(prefix, start)?;
        let n = hashes.len() as u64;
        for (k, h) in hashes.into_iter().enumerate() {
            if meets_difficulty(&h, difficulty) {
                return Ok((Some((start.wrapping_add(k as u64), h)), n));
            }
        }
        Ok((None, n))
    }
}

fn storage_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::Buffer { ty: wgpu::BufferBindingType::Storage { read_only: false }, has_dynamic_offset: false, min_binding_size: None },
        count: None,
    }
}

fn as_bytes(w: &[u32]) -> &[u8] {
    // u32 has no padding and any byte pattern is valid
    unsafe { std::slice::from_raw_parts(w.as_ptr() as *const u8, w.len() * 4) }
}
