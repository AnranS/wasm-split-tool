//! Top-level orchestration of the split.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;

use crate::analyze::{collect_hot_promotions, resolve_cold_set, ColdInfo, MissingTablePolicy};

/// JS-visible namespace primary uses to expose its shared instance state.
pub const PRIMARY_NS: &str = "primary";
/// JS-visible namespace for the wait trampoline machinery.
pub const SPLIT_NS: &str = "wasm_split";
/// Name of the imported wait function (provided by the JS loader).
pub const WAIT_FN_NAME: &str = "wait";
/// Name of the i32 mutable global the stub writes the table-id into.
pub const WAIT_GLOBAL_NAME: &str = "__wasm_split_waitTableId";

/// Identifies a function to move to the secondary module.
///
/// `FuncIndex` is the primary, canonical form: it matches what a profile
/// pipeline (e.g. WeChat's `redirmem.bin` + `logCall` feedback loop) would
/// produce. `Name` is a convenience for hand-authored split lists against
/// wasm files that still carry a name section — it's resolved by scanning
/// the name section once up front.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ColdSelector {
    FuncIndex(u32),
    Name(String),
}

impl std::fmt::Display for ColdSelector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ColdSelector::FuncIndex(i) => write!(f, "funcidx {i}"),
            ColdSelector::Name(n) => write!(f, "`{n}`"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct SplitConfig {
    /// Functions to relocate from primary to secondary, in caller-supplied order.
    pub cold_functions: Vec<ColdSelector>,
    /// How to handle direct calls from cold functions into hot internals.
    pub cold_to_hot: crate::secondary::ColdToHotPolicy,
    /// Strip custom sections ("name", "producers", etc.) from both output
    /// modules. Matches what WeChat's splitter does and typically saves
    /// multiple MB on Unity / emscripten builds.
    pub strip_custom_sections: bool,
}

impl Default for SplitConfig {
    fn default() -> Self {
        Self {
            cold_functions: Vec::new(),
            cold_to_hot: crate::secondary::ColdToHotPolicy::RewriteToIndirect,
            strip_custom_sections: true,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ModuleInfo {
    pub size_bytes: usize,
    pub function_count: usize,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SplitEntry {
    /// Human-readable label: the function's name if present, else `#<funcidx>`.
    pub label: String,
    /// The name section entry, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Original wasm function index.
    pub func_index: u32,
    /// The shared-table index where the trampoline + real impl live.
    pub table_index: u32,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Manifest {
    pub primary: ModuleInfo,
    pub secondary: ModuleInfo,
    pub split_functions: Vec<SplitEntry>,
    /// Initial / maximum size of the shared function table.
    pub table_size: u32,
    pub primary_namespace: String,
    pub split_namespace: String,
    pub wait_function: String,
    pub wait_global: String,
}

#[derive(Debug)]
pub struct SplitResult {
    pub primary_wasm: Vec<u8>,
    pub secondary_wasm: Vec<u8>,
    pub manifest: Manifest,
}

/// Split `input_path` into a primary and a secondary wasm.
pub fn split(input_path: &Path, config: &SplitConfig) -> Result<SplitResult> {
    let bytes = std::fs::read(input_path)
        .with_context(|| format!("read {}", input_path.display()))?;
    split_bytes(&bytes, config)
}

/// In-memory version of [`split`].
pub fn split_bytes(bytes: &[u8], config: &SplitConfig) -> Result<SplitResult> {
    use std::sync::mpsc;
    use std::time::Instant;

    let missing_policy = match config.cold_to_hot {
        crate::secondary::ColdToHotPolicy::Reject => MissingTablePolicy::Reject,
        crate::secondary::ColdToHotPolicy::RewriteToIndirect => MissingTablePolicy::Promote,
    };

    let t0 = Instant::now();
    let strip = config.strip_custom_sections;
    let policy = config.cold_to_hot;
    let selectors = &config.cold_functions;

    // Channel from the primary/analysis thread to the secondary thread.
    let (plan_tx, plan_rx) = mpsc::sync_channel::<Result<SplitPlan>>(1);

    let (primary_res, secondary_res) = std::thread::scope(|scope| {
        // ---- Thread A: parse, analyse, build primary ---------------------
        let a = scope.spawn(move || -> Result<PrimaryOut> {
            let tp = Instant::now();
            let mut module = walrus::Module::from_buffer(bytes)?;
            let t_parse = tp.elapsed();

            let ta = Instant::now();
            let cold = resolve_cold_set(&module, selectors, missing_policy)?;
            let hot_promos = if matches!(missing_policy, MissingTablePolicy::Promote) {
                collect_hot_promotions(&module, &cold)?
            } else {
                crate::analyze::HotPromotions {
                    funcidx_to_tidx: Default::default(),
                    ordered_funcidx: Vec::new(),
                    table_initial_new: cold.table_initial_new,
                }
            };
            let original_local_funcs = count_local_functions(&module);
            let t_analyze = ta.elapsed();

            // Hand off the analysis result to the secondary thread ASAP so
            // it can start building as soon as its parse finishes.
            plan_tx
                .send(Ok(SplitPlan {
                    cold: cold.clone(),
                    hot_promos: hot_promos.clone(),
                }))
                .expect("secondary thread dropped the receiver");

            if strip {
                strip_custom_sections(&mut module);
            }
            let tb = Instant::now();
            let wasm = crate::primary::build(module, &cold, &hot_promos)?;
            Ok(PrimaryOut {
                wasm,
                cold,
                hot_promos,
                original_local_funcs,
                t_parse,
                t_analyze,
                t_build: tb.elapsed(),
            })
        });

        // ---- Thread B: parse in parallel, then wait on analysis result --
        let b = scope.spawn(move || -> Result<SecondaryOut> {
            let tp = Instant::now();
            let mut module = walrus::Module::from_buffer(bytes)?;
            let t_parse = tp.elapsed();

            let tw = Instant::now();
            let plan = match plan_rx.recv() {
                // Channel closed without a plan = primary thread errored out
                // early. Surface a sentinel; the caller will see the real
                // primary error via `primary_res?`.
                Err(_) => bail!("split plan unavailable (primary thread failed)"),
                Ok(Err(e)) => return Err(e),
                Ok(Ok(plan)) => plan,
            };
            let t_wait = tw.elapsed();

            if strip {
                strip_custom_sections(&mut module);
            }
            let tb = Instant::now();
            let wasm = crate::secondary::build(module, &plan.cold, &plan.hot_promos, policy)?;
            Ok(SecondaryOut {
                wasm,
                t_parse,
                t_wait,
                t_build: tb.elapsed(),
            })
        });

        (a.join().unwrap(), b.join().unwrap())
    });

    // If the primary thread failed before sending the plan, the secondary
    // thread's `recv` will have observed a channel-closed error via `?`.
    // Report the root-cause (primary) error first.
    let primary = primary_res?;
    let secondary = secondary_res?;

    log::info!(
        "cold funcs: {} ({} needed table-promotion); hot-promotions: {}; new table size: {}",
        primary.cold.ordered.len(),
        primary.cold.promoted_cold.len(),
        primary.hot_promos.ordered_funcidx.len(),
        primary.hot_promos.table_initial_new,
    );
    log::info!(
        "timing: primary: parse={:?} analyze={:?} build={:?} | secondary: parse={:?} wait={:?} build={:?} | total={:?}",
        primary.t_parse,
        primary.t_analyze,
        primary.t_build,
        secondary.t_parse,
        secondary.t_wait,
        secondary.t_build,
        t0.elapsed(),
    );

    let manifest = build_manifest(
        primary.original_local_funcs,
        &primary.cold,
        &primary.hot_promos,
        &primary.wasm,
        &secondary.wasm,
    );

    Ok(SplitResult {
        primary_wasm: primary.wasm,
        secondary_wasm: secondary.wasm,
        manifest,
    })
}

struct SplitPlan {
    cold: ColdInfo,
    hot_promos: crate::analyze::HotPromotions,
}

struct PrimaryOut {
    wasm: Vec<u8>,
    cold: ColdInfo,
    hot_promos: crate::analyze::HotPromotions,
    original_local_funcs: usize,
    t_parse: std::time::Duration,
    t_analyze: std::time::Duration,
    t_build: std::time::Duration,
}

struct SecondaryOut {
    wasm: Vec<u8>,
    t_parse: std::time::Duration,
    t_wait: std::time::Duration,
    t_build: std::time::Duration,
}

fn build_manifest(
    original_local_funcs: usize,
    cold: &ColdInfo,
    hot_promos: &crate::analyze::HotPromotions,
    primary_wasm: &[u8],
    secondary_wasm: &[u8],
) -> Manifest {
    let split_functions = cold
        .ordered
        .iter()
        .map(|label| SplitEntry {
            label: label.clone(),
            name: cold.func_name[label].clone(),
            func_index: cold.func_index[label],
            table_index: cold.table_index[label],
        })
        .collect();

    Manifest {
        primary: ModuleInfo {
            size_bytes: primary_wasm.len(),
            function_count: original_local_funcs - cold.ordered.len(),
        },
        secondary: ModuleInfo {
            size_bytes: secondary_wasm.len(),
            function_count: cold.ordered.len(),
        },
        split_functions,
        table_size: hot_promos.table_initial_new as u32,
        primary_namespace: PRIMARY_NS.to_string(),
        split_namespace: SPLIT_NS.to_string(),
        wait_function: WAIT_FN_NAME.to_string(),
        wait_global: WAIT_GLOBAL_NAME.to_string(),
    }
}

fn count_local_functions(module: &walrus::Module) -> usize {
    module
        .funcs
        .iter()
        .filter(|f| matches!(f.kind, walrus::FunctionKind::Local(_)))
        .count()
}

/// Remove all custom sections (name, producers, ...) and clear walrus's
/// per-entity names. This prevents walrus from re-synthesising a name
/// section at emit time.
fn strip_custom_sections(module: &mut walrus::Module) {
    let custom_ids: Vec<_> = module.customs.iter().map(|(id, _)| id).collect();
    for id in custom_ids {
        module.customs.delete(id);
    }
    module.name = None;
    let fids: Vec<_> = module.funcs.iter().map(|f| f.id()).collect();
    for fid in fids {
        module.funcs.get_mut(fid).name = None;
    }
    let lids: Vec<_> = module.locals.iter().map(|l| l.id()).collect();
    for id in lids {
        module.locals.get_mut(id).name = None;
    }
    let tids: Vec<_> = module.tables.iter().map(|t| t.id()).collect();
    for id in tids {
        module.tables.get_mut(id).name = None;
    }
    let mids: Vec<_> = module.memories.iter().map(|m| m.id()).collect();
    for id in mids {
        module.memories.get_mut(id).name = None;
    }
    let gids: Vec<_> = module.globals.iter().map(|g| g.id()).collect();
    for id in gids {
        module.globals.get_mut(id).name = None;
    }
}
