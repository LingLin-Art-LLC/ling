// src/wasm_jit.rs — runs a Ling program in the browser as generated WebAssembly
// (ling_codegen::wasmjit) instead of on the tree-walking interpreter.

use crate::core::OptimizationLevel;
use crate::runtime::{jit_abi as abi, Interpreter, Value};
use ling_codegen::wasmjit::{self, Host};
use std::collections::HashMap;
use wasm_bindgen::{JsCast, JsValue};

const ARGS_CAP: usize = 64;

/// The engine's own table slot of each runtime shim, in `wasmjit::SHIMS` order.
fn shim_slots() -> Vec<u32> {
    macro_rules! slots {
        ($($f:ident),*) => { vec![$(abi::$f as *const () as usize as u32),*] };
    }
    slots![
        ling_add, ling_sub, ling_mul, ling_div, ling_rem, ling_neg, ling_eq, ling_ne, ling_lt, ling_le, ling_gt, ling_ge,
        ling_free, ling_retain, ling_str_len, ling_list_new, ling_list_push, ling_list_get, ling_list_set, ling_time_now,
        ling_sin, ling_cos, ling_round, ling_builtin
    ]
}

fn js(e: JsValue) -> String {
    e.dyn_ref::<js_sys::Error>().map(|e| String::from(e.message())).unwrap_or_else(|| format!("{e:?}"))
}

/// `prepare` + call. `Err((false, _))`: nothing ran yet, so the caller may fall back to
/// the interpreter; `Err((true, _))`: the program stopped mid-run.
pub fn run(source: &str) -> Result<(), (bool, String)> {
    let entry = prepare(source).map_err(|e| (false, e))?;
    entry.call0(&JsValue::NULL).map(|_| ()).map_err(|e| (true, js(e)))
}

/// Compile `source` (its `use`d modules registered with `register_wasm_module`) to the wasm
/// function that runs it. A host that calls it through `WebAssembly.promising` can let the
/// program wait in `__ling_idle`: no JavaScript sits between the two.
pub fn prepare(source: &str) -> Result<js_sys::Function, String> {
    let early = |e: String| e;
    let t0 = js_sys::Date::now();
    let flat = crate::mir::flatten_source(source, std::path::Path::new("")).map_err(|e| early(e.to_string()))?;
    let mut mir = crate::mir::lower_and_optimize(&flat, OptimizationLevel::None);

    let mut literals: HashMap<String, u64> = HashMap::new();
    let mut names: HashMap<String, u32> = HashMap::new();
    let args: &'static mut [u64; ARGS_CAP] = Box::leak(Box::new([0; ARGS_CAP]));
    let module = wasmjit::compile(
        &mut mir.functions,
        &mut Host {
            literal: &mut |s| {
                *literals.entry(s.to_string()).or_insert_with(|| abi::encode_owned(Value::Str(s.to_string())))
            },
            name_ptr: &mut |s| {
                *names.entry(s.to_string()).or_insert_with(|| Box::leak(s.to_string().into_boxed_str()).as_ptr() as u32)
            },
            args_buf: args.as_mut_ptr() as u32,
            args_cap: ARGS_CAP,
            frame: &mut |n| Box::leak(vec![0u64; n].into_boxed_slice()).as_ptr() as u32,
        },
    )
    .map_err(early)?;
    drop(mir);
    let t1 = js_sys::Date::now();

    let set = |o: &js_sys::Object, k: &str, v: &JsValue| js_sys::Reflect::set(o, &JsValue::from_str(k), v).map(|_| ());
    let (shims, env, imports) = (js_sys::Object::new(), js_sys::Object::new(), js_sys::Object::new());
    let table: js_sys::WebAssembly::Table = wasm_bindgen::function_table().unchecked_into();
    let build = || -> Result<js_sys::Function, JsValue> {
        for (i, slot) in shim_slots().into_iter().enumerate() {
            set(&shims, &i.to_string(), &table.get(slot)?.into())?;
        }
        set(&env, "mem", &wasm_bindgen::memory())?;
        set(&imports, "r", &shims)?;
        set(&imports, "e", &env)?;
        let bytes = js_sys::Uint8Array::from(&module.bytes[..]);
        let compiled = js_sys::WebAssembly::Module::new(&bytes)?;
        let instance = js_sys::WebAssembly::Instance::new(&compiled, &imports)?;
        js_sys::Reflect::get(&instance.exports(), &JsValue::from_str("run"))?.dyn_into()
    };
    let entry = build().map_err(|e| early(js(e)))?;
    web_sys::console::log_1(&JsValue::from_str(&format!(
        "[ling jit] {} functions, {} KB wasm (largest {} KB, {} locals), compiled in {:.0} + {:.0} ms{}",
        module.functions,
        module.bytes.len() / 1024,
        module.max_body / 1024,
        module.max_locals,
        t1 - t0,
        js_sys::Date::now() - t1,
        if module.skipped.is_empty() { String::new() } else { format!("; interpreted: {}", module.skipped.join(", ")) },
    )));
    drop(module);

    // the interpreter behind the builtins, primed with the same program
    let mut interp = Interpreter::new();
    interp.register_program(&flat).map_err(early)?;
    drop(flat);
    abi::init(interp);
    Ok(entry)
}
