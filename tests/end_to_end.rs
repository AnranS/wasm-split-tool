//! End-to-end test: compile demo.wat, split it, instantiate both halves with
//! wasmi, and verify that cold-function calls still produce the right results
//! AND that the wait trampoline fired with the right table-id.

use std::cell::RefCell;
use std::rc::Rc;

use wasm_split::{split_bytes, ColdSelector, ColdToHotPolicy, SplitConfig};
use wasmi::{Caller, Config, Engine, Extern, Linker, Memory, Module, Store, Table, Val};

/// Bookkeeping the test threads through the wasmi `Store`.
struct Host {
    /// Every table-id the wait trampoline reported, in order.
    waits: Rc<RefCell<Vec<i32>>>,
    /// Handle to the imported global so the host can read what the stub wrote.
    wait_global: Option<wasmi::Global>,
}

#[test]
fn split_demo_and_run() {
    let wat = include_str!("../examples/demo.wat");
    let original_wasm = wat::parse_str(wat).expect("wat parses");

    let cfg = SplitConfig {
        cold_functions: vec![
            ColdSelector::Name("cold_a".into()),
            ColdSelector::Name("cold_b".into()),
        ],
        cold_to_hot: ColdToHotPolicy::Reject,
        strip_custom_sections: false,
    };
    let result = split_bytes(&original_wasm, &cfg).expect("split");

    // Sanity: secondary should be smaller than the original (it dropped most code).
    assert!(result.secondary_wasm.len() < original_wasm.len());
    assert_eq!(result.manifest.split_functions.len(), 2);

    // ---- spin up wasmi ----
    let engine = Engine::new(&Config::default());
    let primary_mod = Module::new(&engine, &result.primary_wasm[..]).expect("primary parses");
    let secondary_mod =
        Module::new(&engine, &result.secondary_wasm[..]).expect("secondary parses");

    let waits = Rc::new(RefCell::new(Vec::<i32>::new()));
    let mut store = Store::new(
        &engine,
        Host {
            waits: Rc::clone(&waits),
            wait_global: None,
        },
    );

    // Mutable i32 global the stub writes the missing table-id into.
    let wait_global = wasmi::Global::new(&mut store, Val::I32(0), wasmi::Mutability::Var);
    store.data_mut().wait_global = Some(wait_global);

    let mut linker = <Linker<Host>>::new(&engine);
    linker
        .define(
            "wasm_split",
            "__wasm_split_waitTableId",
            Extern::Global(wait_global),
        )
        .unwrap();
    linker
        .func_wrap("wasm_split", "wait", |caller: Caller<'_, Host>| {
            let host = caller.data();
            let g = host.wait_global.expect("wait global registered");
            let table_id = match g.get(&caller) {
                Val::I32(v) => v,
                other => panic!("wait global wrong type: {other:?}"),
            };
            host.waits.borrow_mut().push(table_id);
        })
        .unwrap();

    let primary_pre = linker
        .instantiate(&mut store, &primary_mod)
        .expect("primary instantiates");
    let primary = primary_pre.start(&mut store).expect("primary starts");

    // Hot functions must still work without ever invoking the trampoline.
    let call_hot = primary
        .get_typed_func::<i32, i32>(&store, "call_hot")
        .unwrap();
    assert_eq!(call_hot.call(&mut store, 41).unwrap(), 42);
    assert!(waits.borrow().is_empty(), "hot path must not trigger wait");

    // Pull out memory + table so we can wire them into the secondary's imports.
    let memory: Memory = primary.get_memory(&store, "memory").unwrap();
    let table: Table = primary.get_table(&store, "table").unwrap();

    // Build a fresh linker for the secondary that exposes primary's exports
    // under the "primary" namespace, plus the same wasm_split machinery.
    let mut linker2 = <Linker<Host>>::new(&engine);
    linker2
        .define("primary", "memory", Extern::Memory(memory))
        .unwrap();
    linker2
        .define("primary", "table", Extern::Table(table))
        .unwrap();
    // Mirror every primary global export under the "primary" namespace.
    let global_exports: Vec<(String, wasmi::Global)> = primary
        .exports(&store)
        .filter_map(|e| {
            let name = e.name().to_string();
            e.into_global().map(|g| (name, g))
        })
        .collect();
    for (name, g) in global_exports {
        linker2
            .define("primary", &name, Extern::Global(g))
            .unwrap();
    }
    // Secondary doesn't import wasm_split.* in this PoC (no cold->cold calls
    // through the trampoline), but registering them keeps the linker happy
    // for forward-compat experiments.
    linker2
        .define(
            "wasm_split",
            "__wasm_split_waitTableId",
            Extern::Global(wait_global),
        )
        .unwrap();
    linker2
        .func_wrap("wasm_split", "wait", |_: Caller<'_, Host>| {})
        .unwrap();

    // Snapshot the table BEFORE instantiating secondary: indices 1 and 2
    // should still hold primary's stubs.
    let stub_at_1 = table.get(&store, 1).unwrap();
    let stub_at_2 = table.get(&store, 2).unwrap();
    assert!(stub_at_1.funcref().is_some());
    assert!(stub_at_2.funcref().is_some());

    // Instantiate secondary; its active elem segments overwrite slots 1 and 2.
    let _secondary = linker2
        .instantiate(&mut store, &secondary_mod)
        .unwrap()
        .start(&mut store)
        .unwrap();

    let real_at_1 = table.get(&store, 1).unwrap();
    let real_at_2 = table.get(&store, 2).unwrap();
    assert!(real_at_1.funcref().is_some());
    assert!(real_at_2.funcref().is_some());
    // The funcrefs should now refer to a different function than before.
    assert_ne!(
        funcref_addr(&store, &stub_at_1),
        funcref_addr(&store, &real_at_1),
        "table slot 1 should have been overwritten by secondary"
    );

    // First cold call: triggers the trampoline, which writes the table-id
    // into the wait global, calls our `wait` host fn (which records it),
    // then call_indirects into the now-real cold_a.
    let call_cold_a = primary
        .get_typed_func::<i32, i32>(&store, "call_cold_a")
        .unwrap();
    assert_eq!(call_cold_a.call(&mut store, 5).unwrap(), 500);

    let call_cold_b = primary
        .get_typed_func::<i32, i32>(&store, "call_cold_b")
        .unwrap();
    assert_eq!(call_cold_b.call(&mut store, 10).unwrap(), 17);

    // The wait trampoline should have fired exactly twice, once per cold
    // function, with the right table indices.
    assert_eq!(*waits.borrow(), vec![1, 2]);

    // Indirect dispatch through `dispatch(table_idx, x)` calls call_indirect
    // straight against the shared table. Once secondary has overwritten the
    // cold slots, *no trampoline runs* — the wait counter stays put.
    let dispatch = primary
        .get_typed_func::<(i32, i32), i32>(&store, "dispatch")
        .unwrap();
    assert_eq!(dispatch.call(&mut store, (0, 7)).unwrap(), 8); // hot at slot 0: x+1
    assert_eq!(dispatch.call(&mut store, (3, 6)).unwrap(), 24); // hot2 at slot 3: x<<2
    assert_eq!(dispatch.call(&mut store, (1, 9)).unwrap(), 900); // cold_a real impl
    assert_eq!(dispatch.call(&mut store, (2, 5)).unwrap(), 12); // cold_b real impl
    assert_eq!(
        *waits.borrow(),
        vec![1, 2],
        "indirect calls after secondary load must not enter the trampoline"
    );
}

/// Best-effort opaque identity for a funcref. We compare two funcrefs by
/// comparing their `Debug` rendering — wasmi's FuncRef wraps a `Func` which
/// includes a stable handle in its Debug output. This is good enough for the
/// before/after table-overwrite check.
fn funcref_addr(store: &Store<Host>, val: &Val) -> Option<String> {
    let _ = store;
    val.funcref().map(|f| format!("{f:?}"))
}

#[test]
fn rejects_cold_to_hot_direct_call() {
    // Same module as demo.wat, but with `cold_a` directly calling `hot`.
    // This should be rejected by the validator with a clear error message.
    let wat = r#"
        (module
          (type $i_i (func (param i32) (result i32)))
          (table 3 3 funcref)
          (elem (i32.const 0) $hot $cold $other)
          (func $hot (param i32) (result i32)
            local.get 0 i32.const 1 i32.add)
          (func $cold (param i32) (result i32)
            local.get 0 call $hot)
          (func $other (param i32) (result i32) local.get 0)
          (func (export "call_cold") (param i32) (result i32) local.get 0 call $cold))
    "#;
    let wasm = wat::parse_str(wat).unwrap();
    let cfg = SplitConfig {
        cold_functions: vec![ColdSelector::Name("cold".into())],
        cold_to_hot: ColdToHotPolicy::Reject,
        strip_custom_sections: false,
    };
    let err = split_bytes(&wasm, &cfg).unwrap_err().to_string();
    assert!(
        err.contains("call hot internal function") && err.contains("cold `cold` -> hot `hot`"),
        "expected helpful error, got: {err}"
    );
}

#[test]
fn splits_by_funcidx_on_stripped_wasm() {
    // Build demo.wat, then strip the name section before handing it to the
    // splitter. The selectors are pure funcidx values — mimicking what a
    // profile-driven pipeline (WeChat's `redirmem.bin`) would emit.
    let wat = include_str!("../examples/demo.wat");
    let original_wasm = wat::parse_str(wat).expect("wat parses");
    let stripped = strip_name_section(&original_wasm);

    // In demo.wat: funcidx 1 = cold_a, funcidx 2 = cold_b (they come right
    // after $hot, which is funcidx 0).
    let cfg = SplitConfig {
        cold_functions: vec![ColdSelector::FuncIndex(1), ColdSelector::FuncIndex(2)],
        cold_to_hot: ColdToHotPolicy::Reject,
        strip_custom_sections: false,
    };
    let result = split_bytes(&stripped, &cfg).expect("split by funcidx works on stripped wasm");

    assert_eq!(result.manifest.split_functions.len(), 2);
    assert_eq!(result.manifest.split_functions[0].func_index, 1);
    assert_eq!(result.manifest.split_functions[0].table_index, 1);
    assert!(result.manifest.split_functions[0].name.is_none());
    assert_eq!(result.manifest.split_functions[0].label, "#1");
    assert_eq!(result.manifest.split_functions[1].func_index, 2);
    assert_eq!(result.manifest.split_functions[1].table_index, 2);

    // And the produced wasm should still execute correctly.
    let engine = Engine::new(&Config::default());
    let primary_mod = Module::new(&engine, &result.primary_wasm[..]).expect("primary parses");
    let secondary_mod =
        Module::new(&engine, &result.secondary_wasm[..]).expect("secondary parses");

    let waits = Rc::new(RefCell::new(Vec::<i32>::new()));
    let mut store = Store::new(
        &engine,
        Host {
            waits: Rc::clone(&waits),
            wait_global: None,
        },
    );
    let wait_global = wasmi::Global::new(&mut store, Val::I32(0), wasmi::Mutability::Var);
    store.data_mut().wait_global = Some(wait_global);

    let mut linker = <Linker<Host>>::new(&engine);
    linker
        .define(
            "wasm_split",
            "__wasm_split_waitTableId",
            Extern::Global(wait_global),
        )
        .unwrap();
    linker
        .func_wrap("wasm_split", "wait", |caller: Caller<'_, Host>| {
            let host = caller.data();
            let g = host.wait_global.unwrap();
            if let Val::I32(v) = g.get(&caller) {
                host.waits.borrow_mut().push(v);
            }
        })
        .unwrap();

    let primary = linker
        .instantiate(&mut store, &primary_mod)
        .unwrap()
        .start(&mut store)
        .unwrap();
    let memory: Memory = primary.get_memory(&store, "memory").unwrap();
    let table: Table = primary.get_table(&store, "table").unwrap();

    let mut linker2 = <Linker<Host>>::new(&engine);
    linker2
        .define("primary", "memory", Extern::Memory(memory))
        .unwrap();
    linker2
        .define("primary", "table", Extern::Table(table))
        .unwrap();
    let global_exports: Vec<(String, wasmi::Global)> = primary
        .exports(&store)
        .filter_map(|e| e.name().to_string().pipe(|n| e.into_global().map(|g| (n, g))))
        .collect();
    for (name, g) in global_exports {
        linker2
            .define("primary", &name, Extern::Global(g))
            .unwrap();
    }

    linker2
        .instantiate(&mut store, &secondary_mod)
        .unwrap()
        .start(&mut store)
        .unwrap();

    let call_cold_a = primary
        .get_typed_func::<i32, i32>(&store, "call_cold_a")
        .unwrap();
    assert_eq!(call_cold_a.call(&mut store, 5).unwrap(), 500);
    assert_eq!(*waits.borrow(), vec![1]);
}

trait Pipe: Sized {
    fn pipe<F: FnOnce(Self) -> R, R>(self, f: F) -> R {
        f(self)
    }
}
impl<T> Pipe for T {}

/// Drop every function name so downstream tooling has to operate purely on
/// funcidx. Walrus normally emits a `name` custom section from these; once
/// they're all `None`, that section disappears.
fn strip_name_section(wasm: &[u8]) -> Vec<u8> {
    let mut module = walrus::Module::from_buffer(wasm).expect("parse");
    let ids: Vec<_> = module.funcs.iter().map(|f| f.id()).collect();
    for id in ids {
        module.funcs.get_mut(id).name = None;
    }
    module.emit_wasm()
}

#[test]
fn rejects_cold_function_not_in_table() {
    // `cold` exists but is never address-taken, so the linker doesn't put
    // it into the table — splitting must fail with an actionable hint.
    let wat = r#"
        (module
          (table 1 1 funcref)
          (elem (i32.const 0) $hot)
          (func $hot (param i32) (result i32) local.get 0)
          (func $cold (param i32) (result i32) local.get 0)
          (func (export "call_cold") (param i32) (result i32) local.get 0 call $cold))
    "#;
    let wasm = wat::parse_str(wat).unwrap();
    let cfg = SplitConfig {
        cold_functions: vec![ColdSelector::Name("cold".into())],
        cold_to_hot: ColdToHotPolicy::Reject,
        strip_custom_sections: false,
    };
    let err = split_bytes(&wasm, &cfg).unwrap_err().to_string();
    assert!(
        err.contains("not present in any element segment"),
        "expected element-segment error, got: {err}"
    );
}
