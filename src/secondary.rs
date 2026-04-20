//! Build the *secondary* wasm: the lazily-loaded module that defines the real
//! cold-function bodies. It imports memory / table / globals from the primary
//! and re-binds the table slots through a single active element segment.

use anyhow::{bail, Result};
use std::collections::{BTreeSet, HashMap};
use walrus::{
    ir::{self, Instr, InstrLocId, InstrSeqId, Value, Visitor},
    ConstExpr, ElementId, ElementItems, ElementKind, FunctionId, FunctionKind, GlobalId,
    GlobalKind, ImportKind, Module, TableId, TypeId, ValType,
};

use crate::analyze::{lookup_table_id, resolve_in_module, ColdInfo, HotPromotions};
use crate::splitter::{PRIMARY_NS, SPLIT_NS, WAIT_GLOBAL_NAME};

/// Options controlling how the secondary builder handles direct calls from
/// cold functions into hot internals.
#[derive(Debug, Clone, Copy)]
pub enum ColdToHotPolicy {
    /// Refuse to build if any cold function directly calls a hot internal.
    /// (Useful as a correctness check on small / carefully-authored inputs.)
    Reject,
    /// Rewrite every such `call $hot` into
    /// `i32.const <tableidx_of_$hot>; call_indirect (type_of $hot)` so the
    /// call resolves through the shared table at runtime. This matches what
    /// WeChat's splitter does on real Unity builds.
    RewriteToIndirect,
}

pub fn build(
    mut module: Module,
    cold: &ColdInfo,
    hot_promos: &HotPromotions,
    policy: ColdToHotPolicy,
) -> Result<Vec<u8>> {
    let cold_resolved = resolve_in_module(&module, cold)?;
    let cold_set: BTreeSet<FunctionId> = cold_resolved.iter().map(|(_, fid)| *fid).collect();
    let table_id = lookup_table_id(&module)?;

    // 0. Capture funcidx -> table_index for all functions in the original's
    //    element segments *before* we drop them. This is what we'll use to
    //    rewrite cold -> hot direct calls.
    let mut fid_to_tidx = capture_table_indices(&module, table_id);

    // Union in the hot promotions so the rewriter can reach hot functions
    // that were NOT in the original table (primary will have extended the
    // shared table to cover them).
    let ordered_funcs: Vec<&walrus::Function> = module.funcs.iter().collect();
    for (&fidx, &tidx) in &hot_promos.funcidx_to_tidx {
        if let Some(func) = ordered_funcs.get(fidx as usize) {
            fid_to_tidx.insert(func.id(), tidx);
        }
    }
    drop(ordered_funcs);

    // 1. Decide what to do about cold -> hot direct calls.
    match policy {
        ColdToHotPolicy::Reject => {
            validate_no_cold_to_hot_calls(&module, &cold_resolved, &cold_set)?;
        }
        ColdToHotPolicy::RewriteToIndirect => {
            let rewritten = rewrite_cold_to_hot_calls(
                &mut module,
                &cold_resolved,
                &cold_set,
                &fid_to_tidx,
                table_id,
            )?;
            log::info!(
                "rewrote {} direct cold->hot call sites to call_indirect",
                rewritten
            );
        }
    }

    // 2. Convert memory / table / globals into imports from primary.
    convert_memory_to_import(&mut module);
    convert_table_to_import(&mut module, table_id, hot_promos.table_initial_new);
    convert_globals_to_imports(&mut module);

    // 3. Throw away initialisation that primary already did.
    drop_data_segments(&mut module);
    drop_all_element_segments(&mut module);

    // 4. Drop all hot local functions entirely. After the cold->hot rewrite
    //    there are no direct references to them from cold code, and primary
    //    now owns the table entries, so secondary has no reason to carry
    //    their bodies. Deleting (instead of stubbing with `unreachable`)
    //    skips the per-function FunctionBuilder work and trims the output.
    delete_hot_local_functions(&mut module, &cold_set);

    // 5. Active elem segment per cold function: write the cold function bodies
    //    into the shared table at their (possibly extended) indices.
    add_cold_element_segments(&mut module, table_id, &cold_resolved, cold);

    // 6. Don't run the original start function again — primary already did.
    module.start = None;

    // 7. Strip exports we don't want to leak.
    drop_all_exports(&mut module);

    Ok(module.emit_wasm())
}

/// Archive-mode build: emit a self-consistent wasm that the archive
/// writer can dice up into per-function bodies.
///
/// Differences from [`build`]:
/// - *Every* direct call from a cold function (whether to another cold
///   function or to a hot internal) is rewritten to
///   `i32.const tidx; global.set $waitTableId; i32.const tidx; call_indirect`.
///   This is the contract the trampoline in each micro-module relies on:
///   it reads `$waitTableId` via `global.get` to know which slot to
///   re-dispatch to after the JS host has injected the real body.
/// - A mutable `i32` global `$waitTableId` is imported from `SPLIT_NS`,
///   so every cold body (and therefore every micro-module that re-uses
///   this module's Import section verbatim) can `global.set` it.
/// - Active element segments covering the cold slots are preserved on
///   purpose: the archive writer parses them to map each table slot back
///   to a local funcidx → body bytes → type index, without having to
///   rely on walrus's internal emit order.
///
/// The returned wasm is still a *valid* module — it can be disassembled
/// and even instantiated — but its intended consumer is `archive::build`,
/// which extracts the Type / Import / Function / Elem / Code sections
/// and throws the wasm wrapper away.
pub fn build_for_archive(
    mut module: Module,
    cold: &ColdInfo,
    hot_promos: &HotPromotions,
) -> Result<Vec<u8>> {
    let cold_resolved = resolve_in_module(&module, cold)?;
    let cold_set: BTreeSet<FunctionId> = cold_resolved.iter().map(|(_, fid)| *fid).collect();
    let table_id = lookup_table_id(&module)?;

    // Capture the pre-rewrite funcidx→tidx mapping, then union the hot
    // promotions: after this step, *every* local function (cold or hot)
    // has a known table slot. That's the invariant the archive rewrite
    // depends on — it refuses to build otherwise.
    let mut fid_to_tidx = capture_table_indices(&module, table_id);
    let ordered_funcs: Vec<&walrus::Function> = module.funcs.iter().collect();
    for (&fidx, &tidx) in &hot_promos.funcidx_to_tidx {
        if let Some(func) = ordered_funcs.get(fidx as usize) {
            fid_to_tidx.insert(func.id(), tidx);
        }
    }
    drop(ordered_funcs);
    // Cold functions get their slots from ColdInfo (which is the source of
    // truth when a cold function wasn't in the original table but was
    // promoted). Merge them in so the rewriter can reach them.
    for (label, fid) in &cold_resolved {
        fid_to_tidx.insert(*fid, cold.table_index[label]);
    }

    // Bring in the waitTableId global *before* rewriting so `global.set`
    // can reference it.
    let wait_global = import_wait_global(&mut module);

    let rewritten = rewrite_all_cold_direct_calls(
        &mut module,
        &cold_resolved,
        &cold_set,
        &fid_to_tidx,
        table_id,
        wait_global,
    )?;
    log::info!(
        "archive secondary: rewrote {rewritten} direct cold call sites to \
         waitTableId+call_indirect"
    );

    // Turn memory / table / globals into imports from primary.
    convert_memory_to_import(&mut module);
    convert_table_to_import(&mut module, table_id, hot_promos.table_initial_new);
    convert_globals_to_imports(&mut module);

    drop_data_segments(&mut module);

    // Erase the element segments that came from the original module,
    // then install exactly the cold-slot segments we want to hand to the
    // archive writer. The archive writer consumes these to derive
    // (table_slot → local_funcidx); the wasm itself is thrown away.
    drop_all_element_segments(&mut module);
    delete_hot_local_functions(&mut module, &cold_set);
    add_cold_element_segments(&mut module, table_id, &cold_resolved, cold);

    module.start = None;
    drop_all_exports(&mut module);

    Ok(module.emit_wasm())
}

fn import_wait_global(module: &mut Module) -> GlobalId {
    // `convert_globals_to_imports` only touches *local* globals, so the
    // waitTableId import we add here survives intact.
    let (gid, _import_id) =
        module.add_import_global(SPLIT_NS, WAIT_GLOBAL_NAME, ValType::I32, true, false);
    gid
}

/// Rewrite every direct `call $f` inside every cold body into
/// `i32.const <tidx_of_$f>; global.set $waitTableId; i32.const <tidx_of_$f>; call_indirect`.
/// Skipped targets:
/// - imports (they stay as normal `call`),
/// - functions we genuinely can't reach through the table (bail — a cold
///   function shouldn't direct-call anything that has no table slot).
fn rewrite_all_cold_direct_calls(
    module: &mut Module,
    cold_resolved: &[(String, FunctionId)],
    cold_set: &BTreeSet<FunctionId>,
    fid_to_tidx: &HashMap<FunctionId, u32>,
    table_id: TableId,
    wait_global: GlobalId,
) -> Result<usize> {
    let mut unreachable: Vec<(String, FunctionId)> = Vec::new();
    let mut total = 0usize;

    for (label, fid) in cold_resolved {
        let seq_ids: Vec<InstrSeqId> = {
            let FunctionKind::Local(local) = &module.funcs.get(*fid).kind else {
                continue;
            };
            collect_seq_ids(local)
        };

        for seq_id in seq_ids {
            let plan: Vec<(usize, u32, TypeId, InstrLocId)> = {
                let FunctionKind::Local(local) = &module.funcs.get(*fid).kind else {
                    continue;
                };
                let seq = local.block(seq_id);
                let mut plan = Vec::new();
                for (idx, (instr, loc)) in seq.instrs.iter().enumerate() {
                    let Instr::Call(call) = instr else { continue };
                    let callee = module.funcs.get(call.func);
                    if matches!(callee.kind, FunctionKind::Import(_)) {
                        continue;
                    }
                    // Either cold or hot local. In archive mode we rewrite
                    // *both*: every dispatch goes through the trampoline.
                    let ty = callee.ty();
                    match fid_to_tidx.get(&call.func) {
                        Some(&tidx) => plan.push((idx, tidx, ty, *loc)),
                        None => {
                            // Avoid double-counting when a cold function
                            // calls itself or another cold that failed to
                            // register a slot (shouldn't happen).
                            if !cold_set.contains(&call.func) {
                                unreachable.push((label.clone(), call.func));
                            }
                        }
                    }
                }
                plan
            };

            if plan.is_empty() {
                continue;
            }

            let FunctionKind::Local(local) = &mut module.funcs.get_mut(*fid).kind else {
                continue;
            };
            let seq = local.block_mut(seq_id);
            for (idx, tidx, ty, loc) in plan.into_iter().rev() {
                let replacement = [
                    (
                        Instr::Const(ir::Const {
                            value: Value::I32(tidx as i32),
                        }),
                        loc,
                    ),
                    (
                        Instr::GlobalSet(ir::GlobalSet {
                            global: wait_global,
                        }),
                        loc,
                    ),
                    (
                        Instr::Const(ir::Const {
                            value: Value::I32(tidx as i32),
                        }),
                        loc,
                    ),
                    (
                        Instr::CallIndirect(ir::CallIndirect { ty, table: table_id }),
                        loc,
                    ),
                ];
                seq.instrs.splice(idx..=idx, replacement);
                total += 1;
            }
        }
    }

    if !unreachable.is_empty() {
        let sample: Vec<String> = unreachable
            .iter()
            .take(10)
            .map(|(caller, callee)| format!("  - cold `{caller}` -> `#{}`", callee.index()))
            .collect();
        bail!(
            "{} cold call sites target functions without a table slot; \
             archive mode needs every callee reachable via the shared table. \
             First offenders:\n{}",
            unreachable.len(),
            sample.join("\n")
        );
    }

    Ok(total)
}

// ---------------------------------------------------------------------------
// cold -> hot direct call rewrite
// ---------------------------------------------------------------------------

fn capture_table_indices(
    module: &Module,
    table_id: TableId,
) -> HashMap<FunctionId, u32> {
    let mut out = HashMap::new();
    for elem in module.elements.iter() {
        let base = match &elem.kind {
            ElementKind::Active {
                table: t,
                offset: ConstExpr::Value(Value::I32(v)),
            } if *t == table_id => *v as u32,
            _ => continue,
        };
        if let ElementItems::Functions(funcs) = &elem.items {
            for (i, fid) in funcs.iter().enumerate() {
                // First occurrence wins (shouldn't happen in practice).
                out.entry(*fid).or_insert(base + i as u32);
            }
        }
    }
    out
}

fn rewrite_cold_to_hot_calls(
    module: &mut Module,
    cold_resolved: &[(String, FunctionId)],
    cold_set: &BTreeSet<FunctionId>,
    fid_to_tidx: &HashMap<FunctionId, u32>,
    table_id: TableId,
) -> Result<usize> {
    // Build a fast lookup: is a FunctionId a hot local function?
    let mut hot_local: HashMap<FunctionId, (u32, TypeId)> = HashMap::new();
    for func in module.funcs.iter() {
        if !matches!(func.kind, FunctionKind::Local(_)) {
            continue;
        }
        if cold_set.contains(&func.id()) {
            continue;
        }
        if let Some(&tidx) = fid_to_tidx.get(&func.id()) {
            hot_local.insert(func.id(), (tidx, func.ty()));
        }
        // If a hot function isn't in the table, we can't rewrite calls to it.
        // Such callers will be reported at the end.
    }

    let mut unreachable: Vec<(String, FunctionId)> = Vec::new();
    let mut total_rewrites = 0usize;

    for (label, fid) in cold_resolved {
        // Two-step: (1) collect rewrites by scanning each InstrSeq, (2) apply them.
        // We do this per function so the borrow of `module.funcs` stays contained.
        let seq_ids: Vec<InstrSeqId> = {
            let FunctionKind::Local(local) = &module.funcs.get(*fid).kind else {
                continue;
            };
            collect_seq_ids(local)
        };

        for seq_id in seq_ids {
            // Plan rewrites first (immutable borrow), then apply (mutable).
            let plan: Vec<(usize, u32, TypeId, InstrLocId)> = {
                let FunctionKind::Local(local) = &module.funcs.get(*fid).kind else {
                    continue;
                };
                let seq = local.block(seq_id);
                let mut plan = Vec::new();
                for (idx, (instr, loc)) in seq.instrs.iter().enumerate() {
                    if let Instr::Call(call) = instr {
                        if cold_set.contains(&call.func) {
                            continue;
                        }
                        let callee = module.funcs.get(call.func);
                        if matches!(callee.kind, FunctionKind::Import(_)) {
                            continue;
                        }
                        // Local hot function.
                        match hot_local.get(&call.func) {
                            Some(&(tidx, ty)) => {
                                plan.push((idx, tidx, ty, *loc));
                            }
                            None => {
                                unreachable.push((
                                    label.clone(),
                                    call.func,
                                ));
                            }
                        }
                    }
                }
                plan
            };

            if plan.is_empty() {
                continue;
            }

            // Apply in reverse so earlier indices stay valid.
            let FunctionKind::Local(local) = &mut module.funcs.get_mut(*fid).kind else {
                continue;
            };
            let seq = local.block_mut(seq_id);
            for (idx, tidx, ty, loc) in plan.into_iter().rev() {
                let replacement = [
                    (
                        Instr::Const(ir::Const {
                            value: Value::I32(tidx as i32),
                        }),
                        loc,
                    ),
                    (
                        Instr::CallIndirect(ir::CallIndirect {
                            ty,
                            table: table_id,
                        }),
                        loc,
                    ),
                ];
                seq.instrs.splice(idx..=idx, replacement);
                total_rewrites += 1;
            }
        }
    }

    if !unreachable.is_empty() {
        let sample: Vec<String> = unreachable
            .iter()
            .take(10)
            .map(|(caller, callee)| {
                format!(
                    "  - cold `{caller}` -> hot `#{}`",
                    callee.index()
                )
            })
            .collect();
        bail!(
            "{} cold call sites target hot functions that are not in the table, \
             so they cannot be dispatched through call_indirect. \
             First offenders:\n{}",
            unreachable.len(),
            sample.join("\n"),
        );
    }

    Ok(total_rewrites)
}

fn collect_seq_ids(local: &walrus::LocalFunction) -> Vec<InstrSeqId> {
    let mut out = Vec::new();
    let mut stack = vec![local.entry_block()];
    while let Some(id) = stack.pop() {
        out.push(id);
        let seq = local.block(id);
        for (instr, _) in &seq.instrs {
            match instr {
                Instr::Block(b) => stack.push(b.seq),
                Instr::Loop(l) => stack.push(l.seq),
                Instr::IfElse(ie) => {
                    stack.push(ie.consequent);
                    stack.push(ie.alternative);
                }
                _ => {}
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// validation
// ---------------------------------------------------------------------------

fn validate_no_cold_to_hot_calls(
    module: &Module,
    cold_resolved: &[(String, FunctionId)],
    cold_set: &BTreeSet<FunctionId>,
) -> Result<()> {
    let mut bad: Vec<(String, String)> = Vec::new();

    for (caller_name, fid) in cold_resolved {
        if let FunctionKind::Local(local) = &module.funcs.get(*fid).kind {
            let mut checker = CallChecker {
                cold: cold_set,
                module,
                bad_targets: Vec::new(),
            };
            ir::dfs_in_order(&mut checker, local, local.entry_block());
            for target in checker.bad_targets {
                bad.push((caller_name.clone(), function_label(module, target)));
            }
        }
    }

    if !bad.is_empty() {
        let mut msg = String::from(
            "cold function(s) call hot internal function(s) directly; \
             this is not supported by the PoC splitter.\n",
        );
        for (caller, callee) in &bad {
            msg.push_str(&format!("  - cold `{caller}` -> hot `{callee}`\n"));
        }
        msg.push_str(
            "hint: either include the callees in the cold set, or refactor \
             the call sites to go through `call_indirect` so they reach the \
             implementation in primary via the shared table.",
        );
        bail!("{msg}");
    }
    Ok(())
}

struct CallChecker<'a> {
    cold: &'a BTreeSet<FunctionId>,
    module: &'a Module,
    bad_targets: Vec<FunctionId>,
}

impl<'a> Visitor<'a> for CallChecker<'a> {
    fn visit_call(&mut self, instr: &ir::Call) {
        let target = instr.func;
        if self.cold.contains(&target) {
            return;
        }
        if matches!(self.module.funcs.get(target).kind, FunctionKind::Import(_)) {
            return;
        }
        self.bad_targets.push(target);
    }
}

fn function_label(module: &Module, fid: FunctionId) -> String {
    module
        .funcs
        .get(fid)
        .name
        .clone()
        .unwrap_or_else(|| format!("#{}", fid.index()))
}

// ---------------------------------------------------------------------------
// memory / table / globals → imports
// ---------------------------------------------------------------------------

fn convert_memory_to_import(module: &mut Module) {
    let Some(mem_id) = module.memories.iter().next().map(|m| m.id()) else {
        return;
    };
    if module.memories.get(mem_id).import.is_some() {
        return;
    }
    let import_id = module
        .imports
        .add(PRIMARY_NS, "memory", ImportKind::Memory(mem_id));
    let mem = module.memories.get_mut(mem_id);
    mem.import = Some(import_id);
    mem.data_segments.clear();
}

fn convert_table_to_import(module: &mut Module, table_id: TableId, new_initial: u64) {
    // Declared initial must cover every slot the secondary writes — so grow
    // it to `new_initial` (which already accounts for promotions).
    {
        let table = module.tables.get_mut(table_id);
        if table.initial < new_initial {
            table.initial = new_initial;
        }
        if let Some(max) = table.maximum {
            if max < new_initial {
                table.maximum = Some(new_initial);
            }
        }
    }
    if module.tables.get(table_id).import.is_some() {
        return;
    }
    let import_id = module
        .imports
        .add(PRIMARY_NS, "table", ImportKind::Table(table_id));
    let table = module.tables.get_mut(table_id);
    table.import = Some(import_id);
    table.elem_segments.clear();
}

fn convert_globals_to_imports(module: &mut Module) {
    let global_ids: Vec<_> = module
        .globals
        .iter()
        .filter(|g| matches!(g.kind, GlobalKind::Local(_)))
        .map(|g| g.id())
        .collect();
    for (i, gid) in global_ids.into_iter().enumerate() {
        let name = format!("__global_{i}");
        let import_id = module
            .imports
            .add(PRIMARY_NS, &name, ImportKind::Global(gid));
        module.globals.get_mut(gid).kind = GlobalKind::Import(import_id);
    }
}

// ---------------------------------------------------------------------------
// drop initialisation
// ---------------------------------------------------------------------------

fn drop_data_segments(module: &mut Module) {
    let ids: Vec<_> = module.data.iter().map(|d| d.id()).collect();
    for id in ids {
        module.data.delete(id);
    }
}

fn drop_all_element_segments(module: &mut Module) {
    let ids: Vec<ElementId> = module.elements.iter().map(|e| e.id()).collect();
    for id in ids {
        module.elements.delete(id);
    }
    let table_ids: Vec<_> = module.tables.iter().map(|t| t.id()).collect();
    for tid in table_ids {
        module.tables.get_mut(tid).elem_segments.clear();
    }
}

// ---------------------------------------------------------------------------
// stubs / new elements / exports
// ---------------------------------------------------------------------------

fn delete_hot_local_functions(module: &mut Module, cold_set: &BTreeSet<FunctionId>) {
    let hot: Vec<FunctionId> = module
        .funcs
        .iter()
        .filter(|f| matches!(f.kind, FunctionKind::Local(_)) && !cold_set.contains(&f.id()))
        .map(|f| f.id())
        .collect();
    for fid in hot {
        module.funcs.delete(fid);
    }
}

fn add_cold_element_segments(
    module: &mut Module,
    table_id: TableId,
    cold_resolved: &[(String, FunctionId)],
    cold: &ColdInfo,
) {
    // Sort by target table index, then coalesce consecutive slots into one
    // active element segment. This matches what WeChat does and drastically
    // reduces the on-wire size: each segment header is ~6 bytes, so one big
    // segment replaces thousands of tiny ones.
    let mut slots: Vec<(u32, FunctionId)> = cold_resolved
        .iter()
        .map(|(label, fid)| (cold.table_index[label], *fid))
        .collect();
    slots.sort_by_key(|(s, _)| *s);

    let mut i = 0;
    while i < slots.len() {
        let base = slots[i].0;
        let mut run: Vec<FunctionId> = vec![slots[i].1];
        let mut j = i + 1;
        while j < slots.len() && slots[j].0 == base + (j - i) as u32 {
            run.push(slots[j].1);
            j += 1;
        }
        let kind = ElementKind::Active {
            table: table_id,
            offset: ConstExpr::Value(Value::I32(base as i32)),
        };
        let items = ElementItems::Functions(run);
        let elem_id = module.elements.add(kind, items);
        module
            .tables
            .get_mut(table_id)
            .elem_segments
            .insert(elem_id);
        i = j;
    }
}

fn drop_all_exports(module: &mut Module) {
    let ids: Vec<_> = module.exports.iter().map(|e| e.id()).collect();
    for id in ids {
        module.exports.delete(id);
    }
}
