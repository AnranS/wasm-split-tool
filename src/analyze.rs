//! Analysis pass: figure out *which* functions to split out and *where* they
//! live in the function table. The output is a *label*-keyed plan that the
//! primary/secondary builders re-resolve against their own walrus modules.
//!
//! NOTE: walrus IDs (`FunctionId`, `TableId`, ...) are valid only inside the
//! module instance that minted them. Because we re-parse the input wasm three
//! times (analyze / primary / secondary), this module deliberately avoids
//! leaking IDs across builder boundaries — everything is keyed by a stable
//! string label (the function name when available, else `#<funcidx>`).

use anyhow::{anyhow, bail, Result};
use std::collections::{BTreeSet, HashMap};
use walrus::{
    ir::{self, Instr},
    ConstExpr, ElementItems, ElementKind, FunctionKind, Module,
};

use crate::splitter::ColdSelector;

#[derive(Debug, Clone)]
pub struct ColdInfo {
    /// Stable labels for each cold function in caller-supplied order.
    pub ordered: Vec<String>,
    /// Quick membership test by label.
    pub set: BTreeSet<String>,
    /// Where each cold function lives in the (single) function table.
    /// When `promote_missing` was enabled, labels that were absent from the
    /// original elem segments get newly-minted indices in the extended table
    /// region (>= `table_initial_original`).
    pub table_index: HashMap<String, u32>,
    /// Original function index (position in the wasm funcidx space).
    pub func_index: HashMap<String, u32>,
    /// Real name (from the name section), if any.
    pub func_name: HashMap<String, Option<String>>,
    /// Pre-split initial size of the shared table.
    pub table_initial_original: u64,
    /// Post-split initial size: grows if cold promotions were needed.
    pub table_initial_new: u64,
    /// Labels whose table entry lives in the extended region (i.e. wasn't
    /// in the original elem segments). Primary needs to emit an elem seg for
    /// them (pointing at their stub); secondary needs to overwrite those
    /// slots with the real cold bodies.
    pub promoted_cold: Vec<String>,
}

/// How analysis should react to cold functions that lack a table entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MissingTablePolicy {
    /// Refuse to split; tell the user to take the function's address so the
    /// linker emits an elem entry. (The old behaviour.)
    Reject,
    /// Promote missing cold functions to newly-minted slots in the extended
    /// table region. Matches what WeChat's splitter does on real builds.
    Promote,
}

/// Resolve the user-supplied cold selectors against a freshly-parsed module.
pub fn resolve_cold_set(
    module: &Module,
    selectors: &[ColdSelector],
    missing_policy: MissingTablePolicy,
) -> Result<ColdInfo> {
    if selectors.is_empty() {
        bail!("cold function list is empty — nothing to split");
    }

    // Build a funcidx-ordered view of local functions so that both funcidx-
    // and name-based lookup share the same resolution path. Imports come
    // first in the wasm funcidx space; we index into them only to reject
    // them with a clear error.
    let ordered_funcs: Vec<&walrus::Function> = module.funcs.iter().collect();

    let mut name_to_idx: HashMap<&str, u32> = HashMap::new();
    for (idx, func) in ordered_funcs.iter().enumerate() {
        if matches!(func.kind, FunctionKind::Local(_)) {
            if let Some(name) = func.name.as_deref() {
                name_to_idx.insert(name, idx as u32);
            }
        }
    }

    // Selector → funcidx (and the FunctionId we'll use for table lookup).
    let mut resolved: Vec<(String, walrus::FunctionId, u32, Option<String>)> = Vec::new();
    let mut seen_labels: BTreeSet<String> = BTreeSet::new();
    for sel in selectors {
        let (fid, funcidx) = match sel {
            ColdSelector::FuncIndex(i) => {
                let func = ordered_funcs.get(*i as usize).ok_or_else(|| {
                    anyhow!(
                        "funcidx {} is out of range (module has {} functions including imports)",
                        i,
                        ordered_funcs.len()
                    )
                })?;
                if !matches!(func.kind, FunctionKind::Local(_)) {
                    bail!("funcidx {i} is an imported function; imports cannot be split out");
                }
                (func.id(), *i)
            }
            ColdSelector::Name(name) => {
                let idx = *name_to_idx.get(name.as_str()).ok_or_else(|| {
                    anyhow!(
                        "function `{name}` not found. \
                         Either the name section is stripped (use a funcidx instead) or \
                         it's not a local function."
                    )
                })?;
                (ordered_funcs[idx as usize].id(), idx)
            }
        };

        let real_name = ordered_funcs[funcidx as usize].name.clone();
        let label = real_name
            .clone()
            .unwrap_or_else(|| format!("#{funcidx}"));

        if !seen_labels.insert(label.clone()) {
            continue; // user listed the same function twice — silently dedupe
        }
        resolved.push((label, fid, funcidx, real_name));
    }

    // Pick the (single) function table.
    let mut tables = module.tables.iter();
    let table = tables
        .next()
        .ok_or_else(|| anyhow!("input module has no table — there is nothing to split through"))?;
    if tables.next().is_some() {
        bail!("input module has more than one table; multi-table modules are not supported");
    }
    let table_id = table.id();
    let table_initial = table.initial;

    // Build a FunctionId → label map to find each cold function in elem segments.
    let id_to_label: HashMap<walrus::FunctionId, String> = resolved
        .iter()
        .map(|(label, fid, _, _)| (*fid, label.clone()))
        .collect();

    let mut table_index: HashMap<String, u32> = HashMap::new();
    for elem in module.elements.iter() {
        let base = match &elem.kind {
            ElementKind::Active {
                table: t,
                offset: ConstExpr::Value(walrus::ir::Value::I32(v)),
            } if *t == table_id => *v as u32,
            ElementKind::Active { table: t, .. } if *t == table_id => {
                bail!("element segment with non-i32-const offset is not supported");
            }
            _ => continue,
        };
        match &elem.items {
            ElementItems::Functions(funcs) => {
                for (i, fid) in funcs.iter().enumerate() {
                    if let Some(label) = id_to_label.get(fid) {
                        table_index
                            .entry(label.clone())
                            .or_insert(base + i as u32);
                    }
                }
            }
            ElementItems::Expressions(_, _) => {
                // ref.func expressions in elem segments — not produced by
                // emscripten / rustc / unity, skip in the PoC.
            }
        }
    }

    // Handle cold functions that aren't reachable through the original table.
    let mut promoted_cold: Vec<String> = Vec::new();
    let mut next_promoted_slot = table_initial as u32;
    match missing_policy {
        MissingTablePolicy::Reject => {
            let mut missing: Vec<String> = Vec::new();
            for (label, _, funcidx, _) in &resolved {
                if !table_index.contains_key(label) {
                    missing.push(format!("{label} (funcidx {funcidx})"));
                }
            }
            if !missing.is_empty() {
                bail!(
                    "the following cold functions are not present in any element segment, \
                     so they cannot be replaced via the shared table: {missing:?}\n\
                     hint: take the function's address (e.g. assign it to a function \
                     pointer) so the linker emits a table entry for it, or switch to \
                     the promote-missing policy."
                );
            }
        }
        MissingTablePolicy::Promote => {
            for (label, _, _, _) in &resolved {
                if !table_index.contains_key(label) {
                    let slot = next_promoted_slot;
                    table_index.insert(label.clone(), slot);
                    promoted_cold.push(label.clone());
                    next_promoted_slot += 1;
                }
            }
        }
    }
    let table_initial_new = next_promoted_slot as u64;

    let ordered: Vec<String> = resolved.iter().map(|(l, _, _, _)| l.clone()).collect();
    let set: BTreeSet<String> = ordered.iter().cloned().collect();
    let func_index: HashMap<String, u32> = resolved
        .iter()
        .map(|(label, _, idx, _)| (label.clone(), *idx))
        .collect();
    let func_name: HashMap<String, Option<String>> = resolved
        .iter()
        .map(|(label, _, _, name)| (label.clone(), name.clone()))
        .collect();

    Ok(ColdInfo {
        ordered,
        set,
        table_index,
        func_index,
        func_name,
        table_initial_original: table_initial,
        table_initial_new,
        promoted_cold,
    })
}

/// Re-resolve cold function labels against a (different) walrus module
/// instance using their funcidx. Returns `(label, FunctionId)` pairs in the
/// same order as `ColdInfo::ordered`.
pub fn resolve_in_module(
    module: &Module,
    cold: &ColdInfo,
) -> Result<Vec<(String, walrus::FunctionId)>> {
    let ordered_funcs: Vec<&walrus::Function> = module.funcs.iter().collect();
    cold.ordered
        .iter()
        .map(|label| {
            let idx = cold.func_index[label] as usize;
            let func = ordered_funcs.get(idx).ok_or_else(|| {
                anyhow!("internal error: funcidx {idx} missing when re-resolving {label}")
            })?;
            Ok((label.clone(), func.id()))
        })
        .collect()
}

/// Look up the (single) function table id in `module`.
pub fn lookup_table_id(module: &Module) -> Result<walrus::TableId> {
    module
        .tables
        .iter()
        .next()
        .map(|t| t.id())
        .ok_or_else(|| anyhow!("input module has no table"))
}

/// For every hot function that a cold function calls directly but which has
/// no entry in the original table, mint a new extended-table slot. The slot
/// numbers start right after the cold-promotion range.
///
/// Returns `(funcidx_of_hot -> extended_tidx)` plus the new table size.
#[derive(Debug, Clone)]
pub struct HotPromotions {
    /// Original funcidx (stable across module parses) -> extended table slot.
    pub funcidx_to_tidx: HashMap<u32, u32>,
    /// Preserved insertion order so primary can emit a single elem segment.
    pub ordered_funcidx: Vec<u32>,
    /// New initial size of the table after all promotions (cold + hot).
    pub table_initial_new: u64,
}

pub fn collect_hot_promotions(
    module: &Module,
    cold: &ColdInfo,
) -> Result<HotPromotions> {
    let table_id = lookup_table_id(&module)?;

    // Build funcidx -> table_index from the original's elem segments.
    let mut fidx_to_tidx: HashMap<u32, u32> = HashMap::new();
    for elem in module.elements.iter() {
        let base = match &elem.kind {
            ElementKind::Active {
                table: t,
                offset: ConstExpr::Value(ir::Value::I32(v)),
            } if *t == table_id => *v as u32,
            _ => continue,
        };
        if let ElementItems::Functions(funcs) = &elem.items {
            // Map FunctionId -> funcidx via the ordered function list.
            let ordered: HashMap<walrus::FunctionId, u32> = module
                .funcs
                .iter()
                .enumerate()
                .map(|(i, f)| (f.id(), i as u32))
                .collect();
            for (i, fid) in funcs.iter().enumerate() {
                if let Some(&funcidx) = ordered.get(fid) {
                    fidx_to_tidx.entry(funcidx).or_insert(base + i as u32);
                }
            }
        }
    }

    // cold_funcidx set (for fast "is this cold?" test while walking calls).
    let cold_funcidx: BTreeSet<u32> = cold.func_index.values().copied().collect();

    // Ordered funcs for funcidx lookup.
    let ordered_funcs: Vec<&walrus::Function> = module.funcs.iter().collect();
    let fid_to_fidx: HashMap<walrus::FunctionId, u32> = ordered_funcs
        .iter()
        .enumerate()
        .map(|(i, f)| (f.id(), i as u32))
        .collect();

    // Walk each cold function's body, collect hot callees not in table.
    let mut ordered_hot: Vec<u32> = Vec::new();
    let mut hot_set: BTreeSet<u32> = BTreeSet::new();

    for label in &cold.ordered {
        let funcidx = cold.func_index[label];
        let func = ordered_funcs[funcidx as usize];
        let FunctionKind::Local(local) = &func.kind else { continue };

        // DFS over InstrSeqs to find direct calls.
        let mut stack = vec![local.entry_block()];
        while let Some(seq_id) = stack.pop() {
            let seq = local.block(seq_id);
            for (instr, _) in &seq.instrs {
                match instr {
                    Instr::Block(b) => stack.push(b.seq),
                    Instr::Loop(l) => stack.push(l.seq),
                    Instr::IfElse(ie) => {
                        stack.push(ie.consequent);
                        stack.push(ie.alternative);
                    }
                    Instr::Call(c) => {
                        let target_fidx = match fid_to_fidx.get(&c.func) {
                            Some(&v) => v,
                            None => continue,
                        };
                        if cold_funcidx.contains(&target_fidx) {
                            continue;
                        }
                        let target_func = ordered_funcs[target_fidx as usize];
                        if matches!(target_func.kind, FunctionKind::Import(_)) {
                            continue;
                        }
                        // Hot local. Already in table?
                        if fidx_to_tidx.contains_key(&target_fidx) {
                            continue;
                        }
                        if hot_set.insert(target_fidx) {
                            ordered_hot.push(target_fidx);
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    // Allocate extended slots after the cold-promotion range.
    let mut funcidx_to_tidx: HashMap<u32, u32> = HashMap::new();
    let mut next_tidx = cold.table_initial_new as u32;
    for &fidx in &ordered_hot {
        funcidx_to_tidx.insert(fidx, next_tidx);
        next_tidx += 1;
    }

    Ok(HotPromotions {
        funcidx_to_tidx,
        ordered_funcidx: ordered_hot,
        table_initial_new: next_tidx as u64,
    })
}
