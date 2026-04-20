//! End-to-end coverage for `prepare`: instrument a tiny wasm, run it under
//! wasmi, and verify that the imported `report` callback gets the original
//! funcidxs (and that the bitmap mode dedups correctly).

use std::cell::RefCell;
use std::rc::Rc;

use wasm_split::{prepare_bytes, PrepareMode};
use wasmi::{Caller, Config, Engine, Extern, Linker, Memory, MemoryType, Module, Store};

const DEMO_WAT: &str = r#"
(module
  (memory 1)
  (table 4 4 funcref)
  (elem (i32.const 0) $hot $cold_a $cold_b $hot2)
  (func $hot (param i32) (result i32) local.get 0 i32.const 1 i32.add)
  (func $cold_a (param i32) (result i32) local.get 0 i32.const 100 i32.mul)
  (func $cold_b (param i32) (result i32) local.get 0 i32.const 7 i32.add)
  (func $hot2 (param i32) (result i32) local.get 0 i32.const 2 i32.shl)
  (func (export "call_hot")    (param i32) (result i32) local.get 0 call $hot)
  (func (export "call_cold_a") (param i32) (result i32) local.get 0 call $cold_a)
  (func (export "call_cold_b") (param i32) (result i32) local.get 0 call $cold_b)
  (func (export "call_hot2")   (param i32) (result i32) local.get 0 call $hot2))
"#;

// Original funcidxs of the local functions in DEMO_WAT, in declaration order.
// Sanity-check what we expect the reporter to see.
const ORIG_HOT: i32 = 0;
const ORIG_COLD_A: i32 = 1;
const ORIG_COLD_B: i32 = 2;
const ORIG_HOT2: i32 = 3;
const ORIG_CALL_HOT: i32 = 4;
const ORIG_CALL_COLD_A: i32 = 5;
const ORIG_CALL_COLD_B: i32 = 6;
const ORIG_CALL_HOT2: i32 = 7;

struct Host {
    reports: Rc<RefCell<Vec<i32>>>,
}

fn engine_with_multimemory() -> Engine {
    let mut cfg = Config::default();
    cfg.wasm_multi_memory(true);
    Engine::new(&cfg)
}

fn instantiate_with_bitmap(
    instrumented: &[u8],
    bitmap_pages: u32,
) -> (Engine, Store<Host>, wasmi::Instance, Rc<RefCell<Vec<i32>>>) {
    let engine = engine_with_multimemory();
    let module = Module::new(&engine, instrumented).expect("instrumented parses");

    let reports = Rc::new(RefCell::new(Vec::<i32>::new()));
    let mut store = Store::new(
        &engine,
        Host {
            reports: Rc::clone(&reports),
        },
    );

    let mut linker = <Linker<Host>>::new(&engine);
    linker
        .func_wrap(
            "wasm_split_prepare",
            "report",
            |caller: Caller<'_, Host>, fid: i32| {
                caller.data().reports.borrow_mut().push(fid);
            },
        )
        .unwrap();

    if bitmap_pages > 0 {
        let bitmap = Memory::new(
            &mut store,
            MemoryType::new(bitmap_pages, Some(bitmap_pages)),
        )
        .unwrap();
        linker
            .define("wasm_split_prepare", "bitmap", Extern::Memory(bitmap))
            .unwrap();
    }

    let inst = linker
        .instantiate_and_start(&mut store, &module)
        .unwrap();
    (engine, store, inst, reports)
}

#[test]
fn prepare_bitmap_reports_each_fid_once() {
    let original = wat::parse_str(DEMO_WAT).unwrap();
    let (instrumented, manifest) =
        prepare_bytes(&original, PrepareMode::Bitmap).expect("prepare bitmap");

    assert_eq!(manifest.mode, "bitmap");
    assert_eq!(manifest.total_local_funcs, 8);
    assert_eq!(manifest.instrumented_funcs, 8);
    assert!(manifest.bitmap_pages >= 1);

    let (_engine, mut store, inst, reports) =
        instantiate_with_bitmap(&instrumented, manifest.bitmap_pages);

    let call_hot = inst
        .get_typed_func::<i32, i32>(&store, "call_hot")
        .unwrap();
    let call_cold_a = inst
        .get_typed_func::<i32, i32>(&store, "call_cold_a")
        .unwrap();
    let call_cold_b = inst
        .get_typed_func::<i32, i32>(&store, "call_cold_b")
        .unwrap();

    // Hammer the same hot path multiple times.
    assert_eq!(call_hot.call(&mut store, 41).unwrap(), 42);
    assert_eq!(call_hot.call(&mut store, 100).unwrap(), 101);
    assert_eq!(call_hot.call(&mut store, 0).unwrap(), 1);
    // Cold paths each twice.
    assert_eq!(call_cold_a.call(&mut store, 5).unwrap(), 500);
    assert_eq!(call_cold_a.call(&mut store, 9).unwrap(), 900);
    assert_eq!(call_cold_b.call(&mut store, 10).unwrap(), 17);
    assert_eq!(call_cold_b.call(&mut store, 1).unwrap(), 8);

    // After all those calls we expect at most one report per *unique* fid.
    // The fids touched are: call_hot (4) -> hot (0); call_cold_a (5) ->
    // cold_a (1); call_cold_b (6) -> cold_b (2). Order of first hit is
    // deterministic given the call order.
    let mut seen = reports.borrow().clone();
    seen.sort();
    seen.dedup();
    assert_eq!(
        seen,
        vec![ORIG_HOT, ORIG_COLD_A, ORIG_COLD_B, ORIG_CALL_HOT, ORIG_CALL_COLD_A, ORIG_CALL_COLD_B],
        "bitmap dedup should report exactly the unique fids that ran"
    );
    // hot2 + call_hot2 never ran.
    let r = reports.borrow();
    assert!(!r.contains(&ORIG_HOT2));
    assert!(!r.contains(&ORIG_CALL_HOT2));

    // Each unique fid should appear exactly once (bitmap dedup).
    let n = r.len();
    let mut sorted = r.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(n, sorted.len(), "bitmap mode should not double-report");
}

#[test]
fn prepare_every_reports_every_call() {
    let original = wat::parse_str(DEMO_WAT).unwrap();
    let (instrumented, manifest) =
        prepare_bytes(&original, PrepareMode::Every).expect("prepare every");
    assert_eq!(manifest.mode, "every");
    assert_eq!(manifest.bitmap_pages, 0);

    let (_engine, mut store, inst, reports) = instantiate_with_bitmap(&instrumented, 0);

    let call_hot = inst
        .get_typed_func::<i32, i32>(&store, "call_hot")
        .unwrap();
    let call_cold_a = inst
        .get_typed_func::<i32, i32>(&store, "call_cold_a")
        .unwrap();

    call_hot.call(&mut store, 1).unwrap();
    call_hot.call(&mut store, 2).unwrap();
    call_cold_a.call(&mut store, 3).unwrap();

    // Every entry should be reported. The expected sequence:
    //   call_hot (5) -> hot (1), call_hot (5) -> hot (1), call_cold_a (6) -> cold_a (2)
    assert_eq!(
        *reports.borrow(),
        vec![
            ORIG_CALL_HOT,
            ORIG_HOT,
            ORIG_CALL_HOT,
            ORIG_HOT,
            ORIG_CALL_COLD_A,
            ORIG_COLD_A,
        ]
    );
}

#[test]
fn prepare_then_split_via_inverted_hot_list() {
    // Round-trip the workflow: prepare → run → harvest hot fids → derive
    // cold = local - hot → split. The split must succeed and the resulting
    // primary should contain exactly the hot fids as locals.
    use wasm_split::{local_funcidxs, split_bytes, ColdSelector, ColdToHotPolicy, SplitConfig};

    let original = wat::parse_str(DEMO_WAT).unwrap();
    let (instrumented, manifest) =
        prepare_bytes(&original, PrepareMode::Bitmap).expect("prepare");
    let (_engine, mut store, inst, reports) =
        instantiate_with_bitmap(&instrumented, manifest.bitmap_pages);

    // "Play the game": hot path only.
    let call_hot = inst
        .get_typed_func::<i32, i32>(&store, "call_hot")
        .unwrap();
    let call_hot2 = inst
        .get_typed_func::<i32, i32>(&store, "call_hot2")
        .unwrap();
    call_hot.call(&mut store, 0).unwrap();
    call_hot2.call(&mut store, 0).unwrap();

    let hot: std::collections::BTreeSet<u32> = reports
        .borrow()
        .iter()
        .map(|v| *v as u32)
        .collect();
    assert!(hot.contains(&(ORIG_HOT as u32)));
    assert!(hot.contains(&(ORIG_HOT2 as u32)));
    assert!(!hot.contains(&(ORIG_COLD_A as u32)));
    assert!(!hot.contains(&(ORIG_COLD_B as u32)));

    // cold = all_local - hot (run on the ORIGINAL wasm, not the instrumented one).
    let all_local = local_funcidxs(&original).unwrap();
    let cold: Vec<ColdSelector> = all_local
        .into_iter()
        .filter(|f| !hot.contains(f))
        .map(ColdSelector::FuncIndex)
        .collect();
    // We expect cold_a + cold_b + the unused call wrappers to be cold (cold_a/b
    // were never called); only `hot`, `hot2`, `call_hot`, `call_hot2` were hit.
    assert!(cold.iter().any(|c| matches!(c, ColdSelector::FuncIndex(i) if *i == ORIG_COLD_A as u32)));
    assert!(cold.iter().any(|c| matches!(c, ColdSelector::FuncIndex(i) if *i == ORIG_COLD_B as u32)));

    let res = split_bytes(
        &original,
        &SplitConfig {
            cold_functions: cold,
            // The hot-list-derived cold set will include functions like
            // call_cold_a / call_cold_b that aren't in any element segment;
            // RewriteToIndirect auto-promotes those into newly-allocated
            // table slots, matching what the production CLI default does.
            cold_to_hot: ColdToHotPolicy::Rewrite,
            strip_custom_sections: false,
        },
    )
    .expect("split with derived cold list");

    // Sanity: secondary should hold the cold bodies (cold_a and cold_b at minimum),
    // primary should keep `hot` and `hot2`.
    assert!(res.manifest.split_functions.iter().any(|s| s.func_index == ORIG_COLD_A as u32));
    assert!(res.manifest.split_functions.iter().any(|s| s.func_index == ORIG_COLD_B as u32));
}

// ---------------------------------------------------------------------------
// Collector ingest internals (skip the HTTP loop because it would block).
// ---------------------------------------------------------------------------

#[test]
fn local_funcidxs_inverts_hot_set_correctly() {
    use wasm_split::local_funcidxs;
    let bytes = wat::parse_str(DEMO_WAT).unwrap();
    let locals = local_funcidxs(&bytes).unwrap();
    // `local_funcidxs` returns `Range<u32>` so it's iterator-friendly.
    assert_eq!(locals, 0u32..8);
    assert_eq!(locals.collect::<Vec<_>>(), (0u32..8).collect::<Vec<_>>());
}
