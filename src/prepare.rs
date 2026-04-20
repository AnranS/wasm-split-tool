//! Instrument a wasm so every local function reports its `funcidx` to a
//! host-provided JS callback the first time it executes. The output of
//! `prepare` feeds directly into `wasm-split collect`, which accumulates
//! the hot set; that hot set then drives `wasm-split split --hot-list`.
//!
//! Two modes are supported:
//!
//! * [`PrepareMode::Bitmap`] (default, recommended for real games): a small
//!   helper function and an *imported* `bitmap` memory dedup hits inside the
//!   wasm itself, so the JS reporter is invoked at most **once per fid**.
//!   Per-call cost in steady state ≈ 2 memory loads + 1 branch — small
//!   enough that real Unity / emscripten games can still hit playable
//!   framerates while being profiled.
//! * [`PrepareMode::Every`]: minimal instrumentation (`i32.const fid; call
//!   $report`) with no helper. The reporter sees every entry; dedup is up
//!   to JS. Useful for tiny wasms where you don't want a second memory
//!   import, or for verifying instrumentation correctness.

use anyhow::Result;
use walrus::{
    ir::{
        BinaryOp, Call, Const, ExtendedLoad, Instr, InstrLocId, LoadKind, MemArg, StoreKind,
        UnaryOp, Value,
    },
    FunctionBuilder, FunctionId, FunctionKind, MemoryId, Module, ValType,
};

/// JS-visible namespace primary uses for the prepare-time host hooks.
pub const PREPARE_NS: &str = "wasm_split_prepare";
/// Imported function the wasm calls with `(fid: i32) -> ()`.
pub const REPORT_FN_NAME: &str = "report";
/// Imported memory holding the per-fid hit bitmap (1 bit per fid).
pub const BITMAP_MEM_NAME: &str = "bitmap";

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
#[clap(rename_all = "kebab-case")]
pub enum PrepareMode {
    /// In-wasm bitmap dedup; JS sees each fid at most once.
    Bitmap,
    /// JS sees every entry; dedup is its problem.
    Every,
}

impl std::str::FromStr for PrepareMode {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        match s {
            "bitmap" => Ok(Self::Bitmap),
            "every" => Ok(Self::Every),
            other => anyhow::bail!("unknown prepare mode `{other}` (expected bitmap|every)"),
        }
    }
}

#[derive(Debug, serde::Serialize)]
pub struct PrepareManifest {
    pub mode: &'static str,
    pub total_local_funcs: usize,
    pub instrumented_funcs: usize,
    /// Number of imported funcs in the *output*. The first local funcidx
    /// equals this value; everything `>=` it is something we instrumented.
    pub output_imported_funcs: u32,
    /// Bytes the bitmap memory needs (= ceil(total_local_funcs / 8)).
    /// Zero for `every` mode.
    pub bitmap_bytes: u32,
    /// Pages of imported `wasm_split_prepare.bitmap` memory required to
    /// hold `bitmap_bytes`. Zero for `every` mode. 1 page = 64 KiB.
    pub bitmap_pages: u32,
}

pub fn prepare_bytes(bytes: &[u8], mode: PrepareMode) -> Result<(Vec<u8>, PrepareManifest)> {
    let mut module = Module::from_buffer(bytes)?;

    // Snapshot the set of local functions we want to instrument BEFORE we
    // add any new imports / helper functions. Stable funcidxs come from the
    // order in which walrus iterates `module.funcs` (imports first, then
    // locals); we capture (funcidx, FunctionId) for every local right now.
    let local_targets: Vec<(u32, FunctionId)> = module
        .funcs
        .iter()
        .enumerate()
        .filter_map(|(i, f)| {
            matches!(f.kind, FunctionKind::Local(_)).then_some((i as u32, f.id()))
        })
        .collect();
    let total_local_funcs = local_targets.len();

    // Add the report import. (Always present, both modes.)
    let report_ty = module.types.add(&[ValType::I32], &[]);
    let (report_fid, _) =
        module.add_import_func(PREPARE_NS, REPORT_FN_NAME, report_ty);

    // Bitmap mode: import a dedicated memory for the hit set, then build
    // the helper and target it from each prologue. Every mode targets the
    // raw report import.
    let (entry_fid, bitmap_pages, bitmap_bytes) = match mode {
        PrepareMode::Every => (report_fid, 0u32, 0u32),
        PrepareMode::Bitmap => {
            let bytes = ((total_local_funcs as u32) + 7) / 8;
            // 1 page = 64 KiB. Always at least one page so `i32.load8`
            // never traps even for empty bitmaps.
            let pages = bytes.div_ceil(65536).max(1);
            let (bitmap_mem, _) = module.add_import_memory(
                PREPARE_NS,
                BITMAP_MEM_NAME,
                false, // shared
                false, // memory64
                pages as u64,
                Some(pages as u64),
                None,
            );
            let helper = build_check_and_report_helper(&mut module, report_fid, bitmap_mem);
            (helper, pages, bytes)
        }
    };

    // Output imported func count = number of imports of kind Function in the
    // imports list. We can't just use `module.imports.iter().count()` (those
    // include memory/global imports too), so filter by the import kind.
    let output_imported_funcs = module
        .imports
        .iter()
        .filter(|imp| matches!(imp.kind, walrus::ImportKind::Function(_)))
        .count() as u32;

    // Prepend `i32.const fid; call $entry_fid` to every previously-local
    // function. Direct `instrs.splice` on the entry block keeps the rest
    // of the IR (including any block params / locals) intact.
    let mut instrumented = 0;
    for (fid_value, fid) in &local_targets {
        let func = module.funcs.get_mut(*fid);
        let local = match &mut func.kind {
            FunctionKind::Local(l) => l,
            _ => continue,
        };
        let entry = local.entry_block();
        let block = local.block_mut(entry);
        let prologue: [(Instr, InstrLocId); 2] = [
            (
                Instr::Const(Const {
                    value: Value::I32(*fid_value as i32),
                }),
                InstrLocId::default(),
            ),
            (
                Instr::Call(Call { func: entry_fid }),
                InstrLocId::default(),
            ),
        ];
        block.instrs.splice(0..0, prologue);
        instrumented += 1;
    }

    let wasm = module.emit_wasm();
    let manifest = PrepareManifest {
        mode: match mode {
            PrepareMode::Bitmap => "bitmap",
            PrepareMode::Every => "every",
        },
        total_local_funcs,
        instrumented_funcs: instrumented,
        output_imported_funcs,
        bitmap_bytes,
        bitmap_pages,
    };
    Ok((wasm, manifest))
}

fn build_check_and_report_helper(
    module: &mut Module,
    report: FunctionId,
    bitmap: MemoryId,
) -> FunctionId {
    // (param $fid i32) (local $byte_off i32) (local $bit_mask i32)
    //   byte_off = fid >> 3
    //   bit_mask = 1 << (fid & 7)
    //   if (load8_u(byte_off) & bit_mask) == 0 then
    //     store8(byte_off, load8_u(byte_off) | bit_mask)
    //     report(fid)
    //   end
    let fid_local = module.locals.add(ValType::I32);
    let byte_off = module.locals.add(ValType::I32);
    let bit_mask = module.locals.add(ValType::I32);

    let mut fb = FunctionBuilder::new(&mut module.types, &[ValType::I32], &[]);
    let memarg = MemArg { align: 0, offset: 0 };

    {
        let mut body = fb.func_body();
        body.local_get(fid_local)
            .i32_const(3)
            .binop(BinaryOp::I32ShrU)
            .local_set(byte_off);

        body.i32_const(1)
            .local_get(fid_local)
            .i32_const(7)
            .binop(BinaryOp::I32And)
            .binop(BinaryOp::I32Shl)
            .local_set(bit_mask);

        body.local_get(byte_off)
            .load(
                bitmap,
                LoadKind::I32_8 {
                    kind: ExtendedLoad::ZeroExtend,
                },
                memarg,
            )
            .local_get(bit_mask)
            .binop(BinaryOp::I32And)
            .unop(UnaryOp::I32Eqz);

        body.if_else(
            None,
            |then| {
                then.local_get(byte_off)
                    .local_get(byte_off)
                    .load(
                        bitmap,
                        LoadKind::I32_8 {
                            kind: ExtendedLoad::ZeroExtend,
                        },
                        memarg,
                    )
                    .local_get(bit_mask)
                    .binop(BinaryOp::I32Or)
                    .store(bitmap, StoreKind::I32_8 { atomic: false }, memarg);
                then.local_get(fid_local).call(report);
            },
            |_else| {},
        );
    }

    fb.finish(vec![fid_local], &mut module.funcs)
}

/// A copy-pasteable JS snippet that wires the `wasm_split_prepare.report`
/// hook to the local collector started by `wasm-split collect`. Returned
/// as a string so the CLI can print it / write it next to the wasm.
pub fn host_client_js(default_endpoint: &str) -> String {
    format!(
        r#"// Auto-generated by `wasm-split prepare`.
// Wire these imports into your WebAssembly.instantiate(...) call:
//
//   const helper = createPrepareClient({{ endpoint: "{ep}" }});
//   const importObject = {{
//     env: {{ ... your existing env ... }},
//     wasm_split_prepare: helper.imports,
//   }};
//   await WebAssembly.instantiate(wasmBytes, importObject);
//   // ...play through the hot path...
//   await helper.flush(); // POST whatever's still buffered

export function createPrepareClient({{ endpoint = "{ep}", flushBatchSize = 4096, flushIntervalMs = 1000, bitmapPages = 0 }} = {{}}) {{
  const buffer = [];
  let timer = null;
  let flushing = Promise.resolve();
  function schedule() {{
    if (timer || flushIntervalMs <= 0) return;
    timer = setTimeout(() => {{ timer = null; flush(); }}, flushIntervalMs);
  }}
  function flush() {{
    if (buffer.length === 0) return flushing;
    const batch = new Uint32Array(buffer.splice(0));
    flushing = flushing.then(() => fetch(endpoint, {{
      method: "POST",
      headers: {{ "content-type": "application/octet-stream" }},
      body: batch,
    }})).catch((e) => {{ console.warn("[wasm-split prepare] report failed", e); }});
    return flushing;
  }}
  // bitmap memory: 1 page = 64 KiB; pre-create or accept caller-supplied.
  const bitmap = bitmapPages > 0
    ? new WebAssembly.Memory({{ initial: bitmapPages, maximum: bitmapPages }})
    : null;
  return {{
    imports: {{
      report(fid) {{
        buffer.push(fid >>> 0);
        if (buffer.length >= flushBatchSize) flush();
        else schedule();
      }},
      bitmap,
    }},
    flush,
    bitmap,
  }};
}}
"#,
        ep = default_endpoint,
    )
}
