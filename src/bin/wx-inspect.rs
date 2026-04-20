//! Inspect WeChat-split WASM artifacts.
//!
//! Given the original pre-split wasm and the WeChat secondary wasm, recover
//! which original function indices were moved to the secondary (cold) module.
//!
//! Strategy:
//! 1. In the original module, every cold function has a table slot (its indirect
//!    function pointer). We build `table_index -> original_funcidx` from the
//!    original's active element segments.
//! 2. The secondary module rewrites a subset of those slots with its own
//!    `call_indirect`-compatible funcrefs. We collect those overwritten slots.
//! 3. Intersect: each overwritten slot in the secondary corresponds to an
//!    original funcidx that became cold.
//!
//! Usage:
//!   wx-inspect <original.wasm> <wx-secondary.wasm> [--out cold-funcidx.txt]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use clap::Parser;
use wasmparser::{
    ElementItems, ElementKind, Operator, Parser as WpParser, Payload,
};

#[derive(Parser, Debug)]
#[command(name = "wx-inspect")]
struct Cli {
    /// Original pre-split wasm (decompressed from .wasm.br)
    original: PathBuf,
    /// WeChat-generated secondary wasm (decompressed)
    secondary: PathBuf,
    /// Optional: WeChat-generated primary wasm (decompressed). When given, its
    /// element segments are compared against the original's to detect
    /// newly-added table entries (hot functions that WeChat promoted into the
    /// shared table so cold code can reach them via call_indirect).
    #[arg(long)]
    primary: Option<PathBuf>,
    /// Optional: write the recovered cold funcidx list (one per line)
    #[arg(long)]
    out: Option<PathBuf>,
    /// Optional: write the original module summary as JSON
    #[arg(long)]
    summary: Option<PathBuf>,
}

#[derive(Debug, Default)]
struct ModuleStats {
    imported_func_count: u32,
    local_func_count: u32,
    total_func_count: u32,
    table_count: u32,
    table_initial_size: Option<u64>,
    active_elem_segments: usize,
    elem_slots: BTreeMap<u32, u32>, // table_index -> funcidx
    export_memory: bool,
    export_table: bool,
    import_memory: bool,
    import_table: bool,
}

fn parse_const_i32_offset<'a>(expr: wasmparser::ConstExpr<'a>) -> Result<u32> {
    let mut reader = expr.get_operators_reader();
    let first = reader
        .read()
        .context("offset expression has no operators")?;
    let value = match first {
        Operator::I32Const { value } => value as u32,
        other => bail!("offset expression is not i32.const: {:?}", other),
    };
    // consume remaining (should be End)
    loop {
        match reader.read() {
            Ok(Operator::End) => break,
            Ok(op) => bail!("unexpected op in offset expression: {:?}", op),
            Err(_) => break,
        }
    }
    Ok(value)
}

fn analyze(wasm_bytes: &[u8]) -> Result<ModuleStats> {
    let mut stats = ModuleStats::default();

    for payload in WpParser::new(0).parse_all(wasm_bytes) {
        match payload? {
            Payload::ImportSection(reader) => {
                for import in reader.into_imports() {
                    let import = import?;
                    use wasmparser::TypeRef::*;
                    match import.ty {
                        Func(_) | FuncExact(_) => stats.imported_func_count += 1,
                        Memory(_) => stats.import_memory = true,
                        Table(_) => stats.import_table = true,
                        _ => {}
                    }
                }
            }
            Payload::FunctionSection(reader) => {
                stats.local_func_count = reader.count();
            }
            Payload::TableSection(reader) => {
                for table in reader {
                    let table = table?;
                    stats.table_count += 1;
                    if stats.table_initial_size.is_none() {
                        stats.table_initial_size = Some(table.ty.initial);
                    }
                }
            }
            Payload::ExportSection(reader) => {
                for export in reader {
                    let export = export?;
                    use wasmparser::ExternalKind::*;
                    match export.kind {
                        Memory => stats.export_memory = true,
                        Table => stats.export_table = true,
                        _ => {}
                    }
                }
            }
            Payload::ElementSection(reader) => {
                for element in reader {
                    let element = element?;
                    let offset = match element.kind {
                        ElementKind::Active {
                            table_index,
                            offset_expr,
                        } => {
                            let _ = table_index; // assume table 0
                            parse_const_i32_offset(offset_expr)?
                        }
                        _ => continue, // skip passive / declared
                    };
                    stats.active_elem_segments += 1;
                    let mut idx = 0u32;
                    match element.items {
                        ElementItems::Functions(funcs) => {
                            for fidx in funcs {
                                let fidx = fidx?;
                                stats.elem_slots.insert(offset + idx, fidx);
                                idx += 1;
                            }
                        }
                        ElementItems::Expressions(_, exprs) => {
                            for expr in exprs {
                                let expr = expr?;
                                let mut r = expr.get_operators_reader();
                                let first = r.read()?;
                                let fidx = match first {
                                    Operator::RefFunc { function_index } => function_index,
                                    Operator::RefNull { .. } => {
                                        // null ref: record as sentinel u32::MAX
                                        u32::MAX
                                    }
                                    other => bail!(
                                        "unsupported element init expr: {:?}",
                                        other
                                    ),
                                };
                                stats.elem_slots.insert(offset + idx, fidx);
                                idx += 1;
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    stats.total_func_count = stats.imported_func_count + stats.local_func_count;
    Ok(stats)
}

fn print_stats(label: &str, s: &ModuleStats) {
    eprintln!("=== {} ===", label);
    eprintln!("  import_memory     : {}", s.import_memory);
    eprintln!("  import_table      : {}", s.import_table);
    eprintln!("  export_memory     : {}", s.export_memory);
    eprintln!("  export_table      : {}", s.export_table);
    eprintln!("  imported_funcs    : {}", s.imported_func_count);
    eprintln!("  local_funcs       : {}", s.local_func_count);
    eprintln!("  total_funcs       : {}", s.total_func_count);
    eprintln!(
        "  table_initial_size: {:?}",
        s.table_initial_size
    );
    eprintln!(
        "  active elem segs  : {}",
        s.active_elem_segments
    );
    eprintln!("  elem slots filled : {}", s.elem_slots.len());
}

fn main() -> Result<()> {
    env_logger::init();
    let cli = Cli::parse();

    eprintln!("reading {}", cli.original.display());
    let orig = fs::read(&cli.original)?;
    eprintln!("reading {}", cli.secondary.display());
    let sec = fs::read(&cli.secondary)?;

    eprintln!("analyzing original...");
    let orig_stats = analyze(&orig)?;
    eprintln!("analyzing secondary...");
    let sec_stats = analyze(&sec)?;

    print_stats("original", &orig_stats);
    print_stats("wx-secondary", &sec_stats);

    // Recover cold funcidxs: slots in the secondary's elem segments,
    // looked up in the original's table assignment.
    let mut cold: Vec<u32> = Vec::new();
    let mut missing: Vec<u32> = Vec::new();
    for (&slot, _sec_fidx) in sec_stats.elem_slots.iter() {
        match orig_stats.elem_slots.get(&slot) {
            Some(&orig_fidx) if orig_fidx != u32::MAX => cold.push(orig_fidx),
            _ => missing.push(slot),
        }
    }
    cold.sort_unstable();
    cold.dedup();

    eprintln!();
    eprintln!("secondary overwrites {} table slots", sec_stats.elem_slots.len());
    eprintln!("recovered cold funcidxs: {}", cold.len());
    if !missing.is_empty() {
        let min = missing.iter().min().copied().unwrap();
        let max = missing.iter().max().copied().unwrap();
        let orig_table = orig_stats.table_initial_size.unwrap_or(0) as u32;
        let beyond_original = missing.iter().filter(|&&s| s >= orig_table).count();
        eprintln!(
            "  (warning) {} slots in secondary are not present in original elem map \
             (min={}, max={}, beyond_original_table={}, orig_table_initial={})",
            missing.len(),
            min,
            max,
            beyond_original,
            orig_table
        );
    }
    if let Some(first) = cold.first() {
        eprintln!("  min funcidx: {}", first);
    }
    if let Some(last) = cold.last() {
        eprintln!("  max funcidx: {}", last);
    }

    // Optional: inspect the primary too, so we can see if WeChat grew the
    // shared table with extra entries (hot functions that were promoted
    // into the table so cold code can reach them via call_indirect).
    if let Some(primary_path) = &cli.primary {
        eprintln!("reading {}", primary_path.display());
        let prim = fs::read(primary_path)?;
        eprintln!("analyzing primary...");
        let prim_stats = analyze(&prim)?;
        print_stats("wx-primary", &prim_stats);
        let orig_slot_count = orig_stats.elem_slots.len();
        let prim_slot_count = prim_stats.elem_slots.len();
        eprintln!();
        eprintln!(
            "primary has {} elem slots (original had {}, diff = {:+})",
            prim_slot_count,
            orig_slot_count,
            prim_slot_count as i64 - orig_slot_count as i64
        );
        // Slots present in primary but not in original = new table entries.
        // Partition them into:
        //   (a) slots that secondary ALSO writes to  -> cold wrappers/promotions
        //   (b) slots primary writes but secondary does NOT touch -> hot-function
        //       promotions (so cold code can reach them via call_indirect).
        let mut new_and_secondary_writes = 0usize;
        let mut new_hot_only = 0usize;
        let mut hot_only_samples: Vec<u32> = Vec::new();
        for &slot in prim_stats.elem_slots.keys() {
            if orig_stats.elem_slots.contains_key(&slot) {
                continue;
            }
            if sec_stats.elem_slots.contains_key(&slot) {
                new_and_secondary_writes += 1;
            } else {
                new_hot_only += 1;
                if hot_only_samples.len() < 10 {
                    hot_only_samples.push(slot);
                }
            }
        }
        eprintln!(
            "  new slots total       : {}",
            new_and_secondary_writes + new_hot_only
        );
        eprintln!(
            "    also overwritten by secondary : {} (cold promotions)",
            new_and_secondary_writes
        );
        eprintln!(
            "    NOT touched by secondary      : {} (hot promotions for cold->hot call_indirect)",
            new_hot_only
        );
        if !hot_only_samples.is_empty() {
            eprintln!(
                "    sample hot-promotion slots: {:?}",
                hot_only_samples
            );
        }
    }

    if let Some(out) = &cli.out {
        let body: String = cold
            .iter()
            .map(|f| format!("{}\n", f))
            .collect::<String>();
        fs::write(out, body)?;
        eprintln!("wrote {}", out.display());
    }

    if let Some(sum) = &cli.summary {
        let json = serde_json::json!({
            "original": {
                "imported_funcs": orig_stats.imported_func_count,
                "local_funcs": orig_stats.local_func_count,
                "total_funcs": orig_stats.total_func_count,
                "table_initial": orig_stats.table_initial_size,
                "active_elem_segs": orig_stats.active_elem_segments,
                "elem_slots": orig_stats.elem_slots.len(),
            },
            "wx_secondary": {
                "imported_funcs": sec_stats.imported_func_count,
                "local_funcs": sec_stats.local_func_count,
                "total_funcs": sec_stats.total_func_count,
                "import_memory": sec_stats.import_memory,
                "import_table": sec_stats.import_table,
                "active_elem_segs": sec_stats.active_elem_segments,
                "elem_slots": sec_stats.elem_slots.len(),
            },
            "cold_funcidx_count": cold.len(),
        });
        fs::write(sum, serde_json::to_string_pretty(&json)?)?;
        eprintln!("wrote {}", sum.display());
    }

    Ok(())
}
