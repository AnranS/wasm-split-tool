//! Build the *primary* wasm: the original module with cold functions replaced
//! by trampoline stubs that route through `wasm_split.wait` + `call_indirect`.

use anyhow::Result;
use walrus::{
    ir::Value, ConstExpr, ElementItems, ElementKind, ExportItem, FunctionBuilder, FunctionId,
    FunctionKind, GlobalId, Module, TableId, ValType,
};

use crate::analyze::{lookup_table_id, resolve_in_module, ColdInfo, HotPromotions};
use crate::splitter::{SPLIT_NS, WAIT_FN_NAME, WAIT_GLOBAL_NAME};

pub fn build(
    mut module: Module,
    cold: &ColdInfo,
    hot_promos: &HotPromotions,
) -> Result<Vec<u8>> {
    let cold_resolved = resolve_in_module(&module, cold)?;
    let table_id = lookup_table_id(&module)?;

    // 1. Make sure the JS host can import what it needs.
    export_shared_state(&mut module, table_id);

    // 2. Bring in the trampoline imports the stubs will call.
    let wait_fn = import_wait_function(&mut module);
    let wait_global = import_wait_global(&mut module);

    // 3. Replace every cold function body with a stub.
    for (name, fid) in &cold_resolved {
        let table_index = cold.table_index[name];
        replace_with_stub(&mut module, *fid, table_id, table_index, wait_fn, wait_global);
    }

    // 4. Extend the table (if needed) and populate the new slots.
    //    - Promoted cold funcs: new slot -> corresponding cold stub.
    //    - Promoted hot funcs: new slot -> hot function itself.
    let final_table_size = hot_promos.table_initial_new;
    if final_table_size > cold.table_initial_original {
        grow_table(&mut module, table_id, final_table_size);
        emit_promotion_elem_segments(
            &mut module,
            table_id,
            cold,
            &cold_resolved,
            hot_promos,
        );
    }

    Ok(module.emit_wasm())
}

/// Archive-mode primary: same shape as [`build`] but each stub skips
/// the `wasm_split.wait` call. In archive mode the wait trampoline is
/// installed *per table slot* (inside each micro-module) instead of
/// being driven from primary, so primary only needs to set
/// `$waitTableId` and issue the indirect call — the trampoline sitting
/// in the shared table will pick up the rest.
pub fn build_archive(
    mut module: Module,
    cold: &ColdInfo,
    hot_promos: &HotPromotions,
) -> Result<Vec<u8>> {
    let cold_resolved = resolve_in_module(&module, cold)?;
    let table_id = lookup_table_id(&module)?;

    export_shared_state(&mut module, table_id);

    // No `wait` function import in archive mode — trampolines call
    // `wait(-1)` themselves from inside their own micro-modules.
    let wait_global = import_wait_global(&mut module);

    for (name, fid) in &cold_resolved {
        let table_index = cold.table_index[name];
        replace_with_archive_stub(&mut module, *fid, table_id, table_index, wait_global);
    }

    let final_table_size = hot_promos.table_initial_new;
    if final_table_size > cold.table_initial_original {
        grow_table(&mut module, table_id, final_table_size);
        emit_promotion_elem_segments(
            &mut module,
            table_id,
            cold,
            &cold_resolved,
            hot_promos,
        );
    }

    Ok(module.emit_wasm())
}

fn replace_with_archive_stub(
    module: &mut Module,
    fid: FunctionId,
    table_id: TableId,
    table_index: u32,
    wait_global: GlobalId,
) {
    let type_id = module.funcs.get(fid).ty();
    let (params, results): (Vec<ValType>, Vec<ValType>) = {
        let ty = module.types.get(type_id);
        (ty.params().to_vec(), ty.results().to_vec())
    };
    let table_index = table_index as i32;

    let mut builder = FunctionBuilder::new(&mut module.types, &params, &results);
    let arg_locals: Vec<_> = params.iter().map(|t| module.locals.add(*t)).collect();

    let mut body = builder.func_body();
    // args..; i32.const tidx; global.set $waitTableId; i32.const tidx; call_indirect
    for &local in &arg_locals {
        body.local_get(local);
    }
    body.i32_const(table_index).global_set(wait_global);
    body.i32_const(table_index)
        .call_indirect(type_id, table_id);

    let new_local = builder.local_func(arg_locals);
    module.funcs.get_mut(fid).kind = FunctionKind::Local(new_local);
}

fn grow_table(module: &mut Module, table_id: TableId, new_initial: u64) {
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

fn emit_promotion_elem_segments(
    module: &mut Module,
    table_id: TableId,
    cold: &ColdInfo,
    cold_resolved: &[(String, FunctionId)],
    hot_promos: &HotPromotions,
) {
    let label_to_fid: std::collections::HashMap<&str, FunctionId> = cold_resolved
        .iter()
        .map(|(l, f)| (l.as_str(), *f))
        .collect();

    // Promoted cold slots: sorted by slot for a contiguous segment (if possible).
    let mut cold_slots: Vec<(u32, FunctionId)> = cold
        .promoted_cold
        .iter()
        .map(|label| (cold.table_index[label], label_to_fid[label.as_str()]))
        .collect();
    cold_slots.sort_by_key(|(slot, _)| *slot);

    if let Some(elem) = contiguous_segment(&cold_slots) {
        add_elem_segment(module, table_id, elem.0, elem.1);
    } else {
        for (slot, fid) in cold_slots {
            add_elem_segment(module, table_id, slot, vec![fid]);
        }
    }

    // Promoted hot slots: funcidx -> FunctionId.
    let ordered_funcs: Vec<&walrus::Function> = module.funcs.iter().collect();
    let mut hot_slots: Vec<(u32, FunctionId)> = hot_promos
        .ordered_funcidx
        .iter()
        .map(|&fidx| {
            let slot = hot_promos.funcidx_to_tidx[&fidx];
            (slot, ordered_funcs[fidx as usize].id())
        })
        .collect();
    hot_slots.sort_by_key(|(slot, _)| *slot);

    if let Some(elem) = contiguous_segment(&hot_slots) {
        add_elem_segment(module, table_id, elem.0, elem.1);
    } else {
        for (slot, fid) in hot_slots {
            add_elem_segment(module, table_id, slot, vec![fid]);
        }
    }
}

fn contiguous_segment(
    slots: &[(u32, FunctionId)],
) -> Option<(u32, Vec<FunctionId>)> {
    if slots.is_empty() {
        return None;
    }
    let base = slots[0].0;
    for (i, (slot, _)) in slots.iter().enumerate() {
        if *slot != base + i as u32 {
            return None;
        }
    }
    Some((base, slots.iter().map(|(_, f)| *f).collect()))
}

fn add_elem_segment(
    module: &mut Module,
    table_id: TableId,
    offset: u32,
    fids: Vec<FunctionId>,
) {
    if fids.is_empty() {
        return;
    }
    let kind = ElementKind::Active {
        table: table_id,
        offset: ConstExpr::Value(Value::I32(offset as i32)),
    };
    let items = ElementItems::Functions(fids);
    let elem_id = module.elements.add(kind, items);
    module
        .tables
        .get_mut(table_id)
        .elem_segments
        .insert(elem_id);
}

/// Export the items secondary needs to import: memory, table and every global.
/// We always emit deterministic names (`memory`, `table`, `__global_<n>`) so
/// the secondary builder doesn't have to know what the original module already
/// exported.
fn export_shared_state(module: &mut Module, table_id: TableId) {
    if let Some(mem) = module.memories.iter().next() {
        let id = mem.id();
        if !has_memory_export(module, id) {
            module.exports.add("memory", id);
        }
    }
    if !has_table_export(module, table_id) {
        module.exports.add("table", table_id);
    }
    let global_ids: Vec<GlobalId> = module.globals.iter().map(|g| g.id()).collect();
    for (i, gid) in global_ids.into_iter().enumerate() {
        if !has_global_export(module, gid) {
            let name = format!("__global_{i}");
            module.exports.add(&name, gid);
        }
    }
}

fn has_memory_export(module: &Module, id: walrus::MemoryId) -> bool {
    module
        .exports
        .iter()
        .any(|e| matches!(e.item, ExportItem::Memory(m) if m == id))
}

fn has_table_export(module: &Module, id: walrus::TableId) -> bool {
    module
        .exports
        .iter()
        .any(|e| matches!(e.item, ExportItem::Table(t) if t == id))
}

fn has_global_export(module: &Module, id: GlobalId) -> bool {
    module
        .exports
        .iter()
        .any(|e| matches!(e.item, ExportItem::Global(g) if g == id))
}

fn import_wait_function(module: &mut Module) -> FunctionId {
    let ty = module.types.add(&[], &[]);
    let (fid, _import_id) = module.add_import_func(SPLIT_NS, WAIT_FN_NAME, ty);
    fid
}

fn import_wait_global(module: &mut Module) -> GlobalId {
    let (gid, _import_id) =
        module.add_import_global(SPLIT_NS, WAIT_GLOBAL_NAME, ValType::I32, true, false);
    gid
}

fn replace_with_stub(
    module: &mut Module,
    fid: FunctionId,
    table_id: TableId,
    table_index: u32,
    wait_fn: FunctionId,
    wait_global: GlobalId,
) {
    let type_id = module.funcs.get(fid).ty();
    let (params, results): (Vec<ValType>, Vec<ValType>) = {
        let ty = module.types.get(type_id);
        (ty.params().to_vec(), ty.results().to_vec())
    };
    let table_index = table_index as i32;

    let mut builder = FunctionBuilder::new(&mut module.types, &params, &results);
    let arg_locals: Vec<_> = params.iter().map(|t| module.locals.add(*t)).collect();

    let mut body = builder.func_body();
    // 1) waitTableId = TABLE_INDEX
    body.i32_const(table_index).global_set(wait_global);
    // 2) wasm_split.wait()  — JS loads / blocks until the slot is real.
    body.call(wait_fn);
    // 3) push original args, then table index, then call_indirect.
    for &local in &arg_locals {
        body.local_get(local);
    }
    body.i32_const(table_index)
        .call_indirect(type_id, table_id);

    let new_local = builder.local_func(arg_locals);

    // Replace the body in place; FunctionId stays stable so all direct call
    // sites in the rest of primary keep working (they now hit the stub).
    module.funcs.get_mut(fid).kind = FunctionKind::Local(new_local);
}
