use super::numtype::{self, NumberTypes};
use super::runtime;
use super::translate::{build_function_body, max_local_index, TransCtx};
use crate::MirProgram;
use anyhow::Result;
use cranelift::codegen::ir::{FuncRef, GlobalValue, Signature};
use cranelift::prelude::*;
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::{DataDescription, FuncId, Linkage, Module, ModuleReloc};
use ling_mir::ir::*;
use std::collections::HashMap;

// ─── JIT Backend ────────────────────────────────────────────────────────────

pub struct JitBackend {
    module: JITModule,
    builder_ctx: FunctionBuilderContext,
    func_ids: HashMap<String, FuncId>,
    func_arities: HashMap<String, usize>,
    /// Functions whose parameters and return are all NaN-boxed, so host code
    /// can call them through `run_function`.
    boxed_abi: HashMap<String, bool>,
    runtime_sigs: HashMap<String, (FuncId, Signature)>,
    string_data_ids: HashMap<String, cranelift_module::DataId>,
    builtin_data_ids: HashMap<String, cranelift_module::DataId>,
    /// The host's "permanent handle for this text" (None: literals are made
    /// anew at every use).
    pub literal: Option<fn(&str) -> u64>,
    literals: HashMap<String, u64>,
    functions: Vec<MirFunction>,
    compiled_names: Vec<String>,
}

// ─── Runtime function declarations ──────────────────────────────────────────

fn declare_runtime_functions(module: &mut JITModule) -> HashMap<String, (FuncId, Signature)> {
    use cranelift::codegen::ir::AbiParam;

    let mut sigs = HashMap::new();
    let runtime_names: &[(&str, &[types::Type], types::Type)] = &[
        ("__ling_f64_add", &[types::F64, types::F64], types::F64),
        ("__ling_f64_sub", &[types::F64, types::F64], types::F64),
        ("__ling_f64_mul", &[types::F64, types::F64], types::F64),
        ("__ling_f64_div", &[types::F64, types::F64], types::F64),
        ("__ling_f64_rem", &[types::F64, types::F64], types::F64),
        ("__ling_f64_neg", &[types::F64], types::F64),
        ("__ling_f64_eq", &[types::F64, types::F64], types::I64),
        ("__ling_f64_lt", &[types::F64, types::F64], types::I64),
        ("__ling_f64_gt", &[types::F64, types::F64], types::I64),
        ("__ling_f64_le", &[types::F64, types::F64], types::I64),
        ("__ling_f64_ge", &[types::F64, types::F64], types::I64),
        ("__ling_sin", &[types::F64], types::F64),
        ("__ling_cos", &[types::F64], types::F64),
        ("__ling_sqrt", &[types::F64], types::F64),
        ("__ling_abs", &[types::F64], types::F64),
        ("__ling_floor", &[types::F64], types::F64),
        // LING_PROFILE_FN hooks (see fnprof.rs); bound in new_tuned, called only when instrumenting
        ("__ling_fn_enter", &[types::I64], types::I64),
        ("__ling_fn_exit", &[types::I64], types::I64),
        ("__ling_ceil", &[types::F64], types::F64),
        ("__ling_round", &[types::F64], types::F64),
        ("__ling_add", &[types::I64, types::I64], types::I64),
        ("__ling_sub", &[types::I64, types::I64], types::I64),
        ("__ling_mul", &[types::I64, types::I64], types::I64),
        ("__ling_div", &[types::I64, types::I64], types::I64),
        ("__ling_rem", &[types::I64, types::I64], types::I64),
        ("__ling_neg", &[types::I64, types::I64], types::I64),
        ("__ling_eq", &[types::I64, types::I64], types::I64),
        ("__ling_ne", &[types::I64, types::I64], types::I64),
        ("__ling_lt", &[types::I64, types::I64], types::I64),
        ("__ling_le", &[types::I64, types::I64], types::I64),
        ("__ling_gt", &[types::I64, types::I64], types::I64),
        ("__ling_ge", &[types::I64, types::I64], types::I64),
        ("__ling_and", &[types::I64, types::I64], types::I64),
        ("__ling_or", &[types::I64, types::I64], types::I64),
        ("__ling_not", &[types::I64], types::I64),
        ("__ling_bool_to_u64", &[types::I64], types::I64),
        ("__ling_alloc", &[types::I64], types::I64),
        ("__ling_free", &[types::I64], types::I64),
        ("__ling_retain", &[types::I64], types::I64),
        ("__ling_panic", &[types::I64], types::I64),
        ("__ling_str_new", &[types::I64, types::I64], types::I64),
        ("__ling_str_len", &[types::I64], types::I64),
        ("__ling_str_concat", &[types::I64, types::I64], types::I64),
        ("__ling_str_eq", &[types::I64, types::I64], types::I64),
        ("__ling_list_new", &[], types::I64),
        ("__ling_list_push", &[types::I64, types::I64], types::I64),
        ("__ling_list_get", &[types::I64, types::I64], types::I64),
        ("__ling_list_set", &[types::I64, types::I64, types::I64], types::I64),
        ("__ling_list_len", &[types::I64], types::I64),
        (
            "__ling_struct_new",
            &[types::I64, types::I64, types::I64, types::I64],
            types::I64,
        ),
        (
            "__ling_struct_get",
            &[types::I64, types::I64, types::I64],
            types::I64,
        ),
        ("__ling_print", &[types::I64], types::I64),
        ("__ling_print_val", &[types::I64], types::I64),
        ("__ling_print_newline", &[], types::I64),
        ("__ling_time_now", &[], types::I64),
        (
            "__ling_builtin",
            &[types::I64, types::I64, types::I64, types::I64],
            types::I64,
        ),
    ];
    for &(name, params, ret) in runtime_names {
        let mut sig = module.make_signature();
        for &pt in params {
            sig.params.push(AbiParam::new(pt));
        }
        sig.returns.push(AbiParam::new(ret));
        let id = module
            .declare_function(name, Linkage::Import, &sig)
            .unwrap();
        sigs.insert(name.to_string(), (id, sig));
    }
    sigs
}

// ─── String constant collection ──────────────────────────────────────────

fn collect_strings(
    functions: &[MirFunction],
    module: &mut JITModule,
) -> (
    HashMap<String, cranelift_module::DataId>,
    HashMap<String, cranelift_module::DataId>,
) {
    let mut string_ids: HashMap<String, cranelift_module::DataId> = HashMap::new();
    let mut builtin_ids: HashMap<String, cranelift_module::DataId> = HashMap::new();
    for func in functions {
        for bb in &func.basic_blocks {
            for stmt in &bb.statements {
                if let StatementKind::Assign(_, rval) = &stmt.kind {
                    visit_rvalue_strings(rval, module, &mut string_ids);
                    visit_rvalue_builtin_names(rval, module, &mut builtin_ids);
                }
            }
            if let Some(term) = &bb.terminator {
                visit_term_strings(term, module, &mut string_ids);
            }
        }
    }
    (string_ids, builtin_ids)
}

fn visit_operand_strings(
    op: &Operand,
    module: &mut JITModule,
    string_ids: &mut HashMap<String, cranelift_module::DataId>,
) {
    if let Operand::Constant(Constant::Str(s)) = op {
        if !string_ids.contains_key(s) {
            let name = format!("__str_{}", string_ids.len());
            let data_id = module
                .declare_data(&name, Linkage::Local, true, false)
                .unwrap();
            let mut desc = DataDescription::new();
            desc.define(s.as_bytes().to_vec().into_boxed_slice());
            desc.set_align(1);
            module.define_data(data_id, &desc).unwrap();
            string_ids.insert(s.clone(), data_id);
        }
    }
}

fn visit_rvalue_builtin_names(
    rval: &Rvalue,
    module: &mut JITModule,
    builtin_ids: &mut HashMap<String, cranelift_module::DataId>,
) {
    if let Rvalue::Call { func: Operand::Constant(Constant::Function(n)), .. } = rval {
        if !builtin_ids.contains_key(n) {
            let name = format!("__builtin_{}", builtin_ids.len());
            let data_id = module
                .declare_data(&name, Linkage::Local, true, false)
                .unwrap();
            let mut desc = DataDescription::new();
            let mut bytes = n.as_bytes().to_vec();
            bytes.push(0);
            desc.define(bytes.into_boxed_slice());
            desc.set_align(1);
            module.define_data(data_id, &desc).unwrap();
            builtin_ids.insert(n.clone(), data_id);
        }
    }
}

fn visit_rvalue_strings(
    rval: &Rvalue,
    module: &mut JITModule,
    string_ids: &mut HashMap<String, cranelift_module::DataId>,
) {
    match rval {
        Rvalue::Use(op) | Rvalue::UnaryOp(_, op) => visit_operand_strings(op, module, string_ids),
        Rvalue::BinaryOp(_, lhs, rhs) => {
            visit_operand_strings(lhs, module, string_ids);
            visit_operand_strings(rhs, module, string_ids);
        },
        Rvalue::Call { args, .. } => {
            for arg in args {
                visit_operand_strings(arg, module, string_ids);
            }
        },
        Rvalue::Aggregate(_, ops) => {
            for op in ops {
                visit_operand_strings(op, module, string_ids);
            }
        },
        Rvalue::InlineAsm(template) => {
            if !string_ids.contains_key(template) {
                let name = format!("__asm_{}", string_ids.len());
                let data_id = module
                    .declare_data(&name, Linkage::Local, true, false)
                    .unwrap();
                let mut desc = DataDescription::new();
                desc.define(template.as_bytes().to_vec().into_boxed_slice());
                desc.set_align(1);
                module.define_data(data_id, &desc).unwrap();
                string_ids.insert(template.clone(), data_id);
            }
        },
        _ => {},
    }
}

fn visit_term_strings(
    term: &Terminator,
    module: &mut JITModule,
    string_ids: &mut HashMap<String, cranelift_module::DataId>,
) {
    if let TerminatorKind::SwitchInt { discr, .. } = &term.kind {
        visit_operand_strings(discr, module, string_ids);
    }
}

impl JitBackend {
    /// Create a new JIT backend. Symbols can be registered via `register_symbols_fn`.
    pub fn new<F>(register_symbols_fn: F) -> Self
    where
        F: FnOnce(&mut JITBuilder),
    {
        Self::new_tuned(false, register_symbols_fn)
    }

    /// `fast` trades code quality for compile time: no Cranelift optimisation and
    /// the linear-time single-pass register allocator. The default allocator is
    /// superlinear in block count, so one multi-thousand-block frame closure can
    /// take minutes (and GBs) to compile; single-pass makes it near-instant.
    /// `LING_JIT_FAST=0/1` overrides the caller's choice.
    pub fn new_tuned<F>(fast: bool, register_symbols_fn: F) -> Self
    where
        F: FnOnce(&mut JITBuilder),
    {
        let fast = match std::env::var("LING_JIT_FAST").as_deref() {
            Ok("0") => false,
            Ok(v) if !v.is_empty() => true,
            _ => fast,
        };
        let mut flag_builder = settings::builder();
        flag_builder.set("use_colocated_libcalls", "false").unwrap();
        flag_builder.set("is_pic", "false").unwrap();
        if fast {
            flag_builder.set("opt_level", "none").unwrap();
            flag_builder.set("regalloc_algorithm", "single_pass").unwrap();
        } else {
            flag_builder.set("opt_level", "speed").unwrap();
            flag_builder.set("enable_alias_analysis", "true").unwrap();
        }
        // LING_JIT_VERIFY=1: check the generated IR (slower compiles). Without it
        // a type mix-up in the translator is silently miscompiled.
        let verify = std::env::var("LING_JIT_VERIFY").map_or(false, |v| v != "0");
        flag_builder.set("enable_verifier", if verify { "true" } else { "false" }).unwrap();
        // Stack probes: a function whose frame is larger than a page (a UI's frame function with hundreds of locals) must touch
        // its stack a page at a time, or it jumps past the guard page Windows grows the stack with and faults on memory that was
        // never committed (a release-build segfault on the first call into such a function).
        flag_builder.set("enable_probestack", "true").unwrap();
        flag_builder.set("probestack_strategy", "inline").unwrap();

        let isa_builder = cranelift_native::builder()
            .unwrap_or_else(|msg| panic!("host architecture not supported: {msg}"));
        let isa = isa_builder
            .finish(settings::Flags::new(flag_builder))
            .unwrap_or_else(|msg| panic!("host architecture not supported: {msg}"));

        let mut builder = JITBuilder::with_isa(isa, cranelift_module::default_libcall_names());
        // One contiguous reservation for code + data: the default allocator maps
        // them separately, and with a GPU stack loaded they can land >2 GB apart,
        // overflowing the 32-bit PC-relative relocations (TryFromIntError panic).
        if let Ok(arena) = cranelift_jit::ArenaMemoryProvider::new_with_size(1 << 30) {
            builder.memory_provider(Box::new(arena));
        }
        register_symbols_fn(&mut builder);
        builder.symbol("__ling_fn_enter", super::fnprof::ling_fn_enter as *const u8);
        builder.symbol("__ling_fn_exit", super::fnprof::ling_fn_exit as *const u8);
        let module = JITModule::new(builder);

        Self {
            module,
            builder_ctx: FunctionBuilderContext::new(),
            func_ids: HashMap::new(),
            func_arities: HashMap::new(),
            boxed_abi: HashMap::new(),
            runtime_sigs: HashMap::new(),
            string_data_ids: HashMap::new(),
            builtin_data_ids: HashMap::new(),
            literal: None,
            literals: HashMap::new(),
            functions: Vec::new(),
            compiled_names: Vec::new(),
        }
    }

    /// Compile all functions in the MIR program into JIT memory.
    pub fn compile(&mut self, program: &MirProgram) -> Result<()> {
        // Rewritten in place by the analysis, which then refers to these
        // functions by address: they must stay put until all are translated.
        let trace = std::env::var("LING_JIT_TRACE").map_or(false, |v| v != "0");
        let t = std::time::Instant::now();
        let mut functions = program.mir.functions.clone();
        let num_types = numtype::analyze_native(&mut functions);
        if trace {
            eprintln!("jit: {} functions, number types in {} ms", functions.len(), t.elapsed().as_millis());
        }
        self.runtime_sigs = declare_runtime_functions(&mut self.module);

        let (string_ids, builtin_ids) = collect_strings(&functions, &mut self.module);
        if let Some(make) = self.literal {
            self.literals = string_ids.keys().map(|s| (s.clone(), make(s))).collect();
        }
        self.string_data_ids = string_ids;
        self.builtin_data_ids = builtin_ids;

        // Functions whose single body exceeds this many MIR statements are left
        // for the interpreter: cranelift's register allocator is superlinear in
        // body size, and a handful of huge generated model draws (5k-7k source
        // lines → 10k-30k stmts) both blow up compile time and inflate the JIT
        // module past cranelift-jit's 32-bit relocation reach (a hard panic).
        // Calls to a skipped function fall through to `__ling_builtin` → the
        // primed fallback interpreter, which has every function registered.
        // Hand-written code stays well under this; only machine-generated giants
        // cross it. Override with LING_JIT_MAXSTMTS. The entry always compiles.
        let max_stmts: usize = std::env::var("LING_JIT_MAXSTMTS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(6000);
        // The entry (`__main__`) and `main` must always compile — `run_main`
        // dispatches to them — so they are never treated as oversized.
        let oversized = |func: &MirFunction| -> bool {
            func.name != "__main__"
                && func.name != "main"
                && func
                    .basic_blocks
                    .iter()
                    .map(|b| b.statements.len())
                    .sum::<usize>()
                    > max_stmts
        };

        for func in &functions {
            if oversized(func) {
                continue;
            }
            let sig = self.signature(func, &num_types);
            self.boxed_abi.insert(func.name.clone(), sig.params.iter().chain(&sig.returns).all(|p| p.value_type == types::I64)
                && (0..=func.arg_count).all(|l| !num_types.local_is_int(&func.name, l)));
            let id = self
                .module
                .declare_function(&func.name, Linkage::Export, &sig)
                .unwrap();
            self.func_ids.insert(func.name.clone(), id);
            self.func_arities.insert(func.name.clone(), func.arg_count);
        }

        // Lowering needs the module, so it runs here one function at a time;
        // Cranelift's own work needs only the ISA and is spread over the cores,
        // a batch at a time to bound memory. Definitions go in in order, so the
        // layout is the same on every run.
        let t = std::time::Instant::now();
        let todo: Vec<&MirFunction> = functions.iter().filter(|f| !oversized(f)).collect();
        for batch in todo.chunks(2048) {
            let lowered = batch.iter().map(|f| self.translate_function(f, &num_types)).collect();
            if trace {
                eprintln!("jit: batch lowered at {} ms", t.elapsed().as_millis());
            }
            self.define_all(lowered, batch, trace);
        }
        if trace {
            eprintln!("jit: code generated in {} ms", t.elapsed().as_millis());
        }

        self.module.finalize_definitions().unwrap();

        self.functions = functions;
        for func in &program.mir.functions {
            self.compiled_names.push(func.name.clone());
        }

        Ok(())
    }

    /// Proven floats travel in float registers; integers and boxed values are
    /// both `i64`.
    fn signature(&self, func: &MirFunction, nt: &NumberTypes) -> Signature {
        let ty = |l| if nt.local_is_float(&func.name, l) { types::F64 } else { types::I64 };
        let mut sig = self.module.make_signature();
        sig.params.extend((1..=func.arg_count).map(|l| AbiParam::new(ty(l))));
        sig.returns.push(AbiParam::new(ty(0)));
        sig
    }

    /// Compile lowered functions on several threads and add them to the module.
    fn define_all(&mut self, lowered: Vec<(FuncId, cranelift::codegen::Context)>, names: &[&MirFunction], trace: bool) {
        use cranelift::codegen::control::ControlPlane;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Mutex;
        type Code = (u64, Vec<u8>, Vec<ModuleReloc>);

        let isa = self.module.isa();
        let jobs: Vec<Mutex<Option<(FuncId, cranelift::codegen::Context)>>> =
            lowered.into_iter().map(|j| Mutex::new(Some(j))).collect();
        let done: Vec<Mutex<Option<(FuncId, Code)>>> = jobs.iter().map(|_| Mutex::new(None)).collect();
        let next = AtomicUsize::new(0);
        let work = || loop {
            let i = next.fetch_add(1, Ordering::Relaxed);
            let Some(job) = jobs.get(i) else { break };
            let (fid, mut ctx) = job.lock().unwrap().take().unwrap();
            let t = std::time::Instant::now();
            if let Err(e) = ctx.compile(isa, &mut ControlPlane::default()) {
                panic!("JIT codegen failed in {}: {:?}", e.func.name, e.inner);
            }
            if trace && t.elapsed().as_millis() >= 50 {
                eprintln!("jit:   {}: cranelift {} ms", names[i].name, t.elapsed().as_millis());
            }
            let code = ctx.compiled_code().unwrap();
            let relocs =
                code.buffer.relocs().iter().map(|r| ModuleReloc::from_mach_reloc(r, &ctx.func, fid)).collect();
            let out = (code.buffer.alignment as u64, code.code_buffer().to_vec(), relocs);
            *done[i].lock().unwrap() = Some((fid, out));
        };
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get()).min(16).min(jobs.len());
        std::thread::scope(|s| {
            for _ in 1..threads {
                // a huge function recurses deeply; no thread is fine, this one works too
                let _ = std::thread::Builder::new().stack_size(64 << 20).spawn_scoped(s, &work);
            }
            work();
        });
        for d in done {
            let (fid, (align, bytes, relocs)) = d.into_inner().unwrap().unwrap();
            self.module.define_function_bytes(fid, align, &bytes, &relocs).unwrap();
        }
    }

    fn translate_function(&mut self, func: &MirFunction, nt: &NumberTypes) -> (FuncId, cranelift::codegen::Context) {
        // LING_MIR_DUMP=<name|*>: print the optimized MIR the JIT receives for one
        // function (or all), for debugging mis-lowered shapes.
        if std::env::var("LING_MIR_DUMP").map_or(false, |v| v == func.name || v == "*") {
            eprintln!("=== MIR {} ===\n{:#?}", func.name, func);
        }
        let &fid = self.func_ids.get(&func.name).unwrap();
        let mut ctx = self.module.make_context();
        ctx.func.signature = self.signature(func, nt);

        let mut builder = FunctionBuilder::new(&mut ctx.func, &mut self.builder_ctx);
        let blocks: Vec<Block> = func
            .basic_blocks
            .iter()
            .map(|_| builder.create_block())
            .collect();
        let max_local = max_local_index(func);
        let mut vars: HashMap<Local, Variable> = HashMap::new();
        for i in 0..=max_local {
            let ty = if nt.local_is_float(&func.name, i) { types::F64 } else { types::I64 };
            vars.insert(Local(i), builder.declare_var(ty));
        }

        // Only the symbols this function uses: all of the program's, in every
        // function, made start-up quadratic (see aot.rs FuncRefs).
        let refs = super::aot::collect_func_refs(func);
        let mut string_gvs: HashMap<String, GlobalValue> = HashMap::new();
        for s in &refs.strings {
            let Some(&data_id) = self.string_data_ids.get(s) else { continue };
            let gv = self.module.declare_data_in_func(data_id, builder.func);
            string_gvs.insert(s.clone(), gv);
        }
        let mut builtin_gvs: HashMap<String, GlobalValue> = HashMap::new();
        for s in &refs.names {
            let Some(&data_id) = self.builtin_data_ids.get(s) else { continue };
            let gv = self.module.declare_data_in_func(data_id, builder.func);
            builtin_gvs.insert(s.clone(), gv);
        }

        let mut runtime_refs: HashMap<String, FuncRef> = HashMap::new();
        for (name, (id, _sig)) in &self.runtime_sigs {
            let fr = self.module.declare_func_in_func(*id, builder.func);
            runtime_refs.insert(name.clone(), fr);
        }
        let mut func_refs: HashMap<String, FuncRef> = HashMap::new();
        for name in &refs.names {
            let Some(&id) = self.func_ids.get(name) else { continue };
            let fr = self.module.declare_func_in_func(id, builder.func);
            func_refs.insert(name.clone(), fr);
        }

        // Ownership-based frees (see TransCtx::frees). LING_JIT_FREE=0 restores
        // the old leak-everything behaviour as a kill switch. The sweep is every
        // local that could hold a heap box: whatever numtype didn't prove to be
        // an integer or a strict bool (those are immediates, never boxed).
        let frees = std::env::var("LING_JIT_FREE").map_or(true, |v| v != "0");
        let written: std::collections::HashSet<usize> = func
            .basic_blocks
            .iter()
            .flat_map(|bb| &bb.statements)
            .filter_map(|s| match &s.kind {
                StatementKind::Assign(l, _) => Some(l.0),
                _ => None,
            })
            .collect();
        let boxed_sweep: Vec<usize> = if frees {
            (1..=max_local)
                // an unwritten slot (inlining leaves plenty) holds nothing to free
                .filter(|i| *i <= func.arg_count || written.contains(i))
                .filter(|&i| !nt.local_is_int(&func.name, i) && !nt.local_is_float(&func.name, i))
                .filter(|&i| !nt.operand_is_bool(&func.name, &Operand::Copy(Local(i))))
                .collect()
        } else {
            Vec::new()
        };
        let consumable = super::translate::consume_sites(func);
        let tctx = TransCtx {
            vars: &vars,
            string_gvs: &string_gvs,
            builtin_gvs: &builtin_gvs,
            runtime_refs: &runtime_refs,
            func_refs: &func_refs,
            func_arities: &self.func_arities,
            literals: self.literal.is_some().then_some(&self.literals),
            nt,
            fname: &func.name,
            frees,
            boxed_sweep: &boxed_sweep,
            consumable: &consumable,
        };
        let trace = std::env::var("LING_JIT_TRACE").map_or(false, |v| v != "0");
        let t0 = std::time::Instant::now();
        super::fnprof::set_current(if super::fnprof::enabled() { Some(super::fnprof::id_for(&func.name)) } else { None });
        build_function_body(&mut builder, func, &blocks, &tctx);
        super::fnprof::set_current(None);
        builder.finalize();
        let t_build = t0.elapsed();
        // LING_JIT_TRACE=1: name each function before cranelift compiles it (release builds abort on a
        // cranelift panic, so the last name printed is the one it failed on).
        if trace {
            eprintln!("jit: {} ({} blocks)", func.name, func.basic_blocks.len());
        }
        if trace && t_build.as_millis() >= 50 {
            eprintln!("jit:   {} lowered in {} ms", func.name, t_build.as_millis());
        }
        (fid, ctx)
    }

    pub fn get_function(&mut self, name: &str) -> Option<*const u8> {
        let func_id = self.func_ids.get(name)?;
        Some(self.module.get_finalized_function(*func_id))
    }

    pub fn run_main(&mut self) -> Result<u64> {
        let main_name = self
            .compiled_names
            .iter()
            .find(|n| {
                n.as_str() == "__main__"
                    || n.as_str() == "main"
                    || n.as_str() == "start"
                    || n.as_str() == "เริ่ม"
            })
            .cloned()
            .unwrap_or_else(|| self.compiled_names.first().cloned().unwrap_or_default());
        if main_name.is_empty() {
            return Ok(runtime::TAG_UNIT);
        }
        match self.get_function(&main_name) {
            Some(ptr) => {
                let func: unsafe extern "C" fn() -> u64 = unsafe { std::mem::transmute(ptr) };
                let out = unsafe { func() };
                super::fnprof::finish();
                Ok(out)
            },
            None => Ok(runtime::TAG_UNIT),
        }
    }

    pub fn run_function(&mut self, name: &str, args: &[u64]) -> Result<u64> {
        if self.boxed_abi.get(name) == Some(&false) {
            anyhow::bail!("`{name}` was compiled with unboxed numbers and can't be called from the host");
        }
        let fn_ptr = match self.get_function(name) {
            Some(p) => p,
            None => return Ok(runtime::TAG_UNIT),
        };
        unsafe {
            match args.len() {
                0 => {
                    let f: unsafe extern "C" fn() -> u64 = std::mem::transmute(fn_ptr);
                    Ok(f())
                },
                1 => {
                    let f: unsafe extern "C" fn(u64) -> u64 = std::mem::transmute(fn_ptr);
                    Ok(f(args[0]))
                },
                2 => {
                    let f: unsafe extern "C" fn(u64, u64) -> u64 = std::mem::transmute(fn_ptr);
                    Ok(f(args[0], args[1]))
                },
                3 => {
                    let f: unsafe extern "C" fn(u64, u64, u64) -> u64 = std::mem::transmute(fn_ptr);
                    Ok(f(args[0], args[1], args[2]))
                },
                n => {
                    let f: unsafe extern "C" fn(*const u64, usize) -> u64 =
                        std::mem::transmute(fn_ptr);
                    Ok(f(args.as_ptr(), n))
                },
            }
        }
    }
}
