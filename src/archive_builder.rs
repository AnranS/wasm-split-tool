//! Build the wasmcode2-style archive from an "archive-ready" secondary
//! wasm.
//!
//! The workflow:
//! 1. `secondary::build_for_archive` produces a small, self-consistent
//!    wasm whose cold bodies all dispatch through
//!    `global.set waitTableId; call_indirect`. We never actually
//!    instantiate it — it's just a convenient staging format that
//!    `walrus` can emit with all the hard transforms already applied.
//! 2. We parse those bytes with `wasmparser` to get raw Type / Import
//!    section payloads, a per-local-func type-index vector, the elem
//!    segments (which tell us which table slot each cold body owns),
//!    and per-function raw Code section body byte ranges.
//! 3. For each cold table slot we copy the raw body into the archive,
//!    optionally applying per-function Brotli compression, and record
//!    an `ArchiveEntry`.
//! 4. The runtime rehydrates this by wrapping each body in a micro
//!    wasm module that re-uses the verbatim Type + Import sections,
//!    so the body's `type N` / `call N` / `global.get N` indices stay
//!    valid without any rewriting.

use anyhow::{bail, Context, Result};
use std::collections::BTreeMap;
use std::io::Cursor;
use wasmparser::{
    ElementItems, ElementKind, Operator, Parser, Payload, SectionLimited, TypeRef, ValType,
};

use crate::analyze::{ColdInfo, HotPromotions};
use crate::archive::{flags, Archive, ArchiveEntry, CompactTypeSig, ARCHIVE_VERSION};

/// Archive-build tuning knobs. Defaults match what wasmcode2 runs in
/// production on iOS: per-function Brotli, 32-function batches.
#[derive(Debug, Clone, Copy)]
pub struct ArchiveOptions {
    /// Compress each body independently with Brotli. Cuts the on-disk
    /// archive by ~2× on real Unity builds. The runtime decompresses
    /// lazily, on first use of a given function (or batch of functions).
    pub per_function_brotli: bool,
    /// Brotli compression quality (0..=11). 11 is slow at build time
    /// but gives the smallest output; 6 is a sensible default.
    pub brotli_quality: u32,
    /// How many entries the runtime should inject per
    /// `WebAssembly.Instance`. 0 disables batching (one Instance per
    /// function). Higher values amortise per-Instance metadata (and
    /// therefore iOS JIT overhead) at the cost of compiling more
    /// cold code upfront on the first call into a batch.
    pub batch_size: u32,
}

impl Default for ArchiveOptions {
    fn default() -> Self {
        Self {
            per_function_brotli: true,
            brotli_quality: 6,
            batch_size: 32,
        }
    }
}

/// Build the archive bytes from a freshly-emitted archive-ready secondary wasm.
///
/// `archive_ready_secondary` must be the output of
/// [`crate::secondary::build_for_archive`] — the caller passes it in so
/// the orchestration thread can produce it in parallel with the primary.
pub fn build_archive(
    archive_ready_secondary: &[u8],
    cold: &ColdInfo,
    hot_promos: &HotPromotions,
    opts: ArchiveOptions,
) -> Result<Archive> {
    let parsed = parse_archive_ready_wasm(archive_ready_secondary)?;

    // Map each table slot owned by a cold body → its local function
    // index. The archive-ready secondary keeps exactly the cold-slot
    // segments (see `add_cold_element_segments`), so this is a total
    // function on `cold`'s slots.
    let mut slot_to_local: BTreeMap<u32, u32> = BTreeMap::new();
    for (table_offset, funcidxs) in &parsed.elem_segments {
        for (i, funcidx) in funcidxs.iter().enumerate() {
            let tidx = table_offset + i as u32;
            // Funcidxs in the elem section are in the module's global
            // funcidx space (imports come first). Subtract to get the
            // local (Code section) index.
            let local_idx = funcidx
                .checked_sub(parsed.import_func_count)
                .with_context(|| {
                    format!(
                        "elem segment references imported func #{funcidx}; \
                         archive mode only supports local cold functions"
                    )
                })?;
            slot_to_local.insert(tidx, local_idx);
        }
    }

    if slot_to_local.len() != cold.ordered.len() {
        bail!(
            "archive: expected {} cold slots, got {} from elem segments",
            cold.ordered.len(),
            slot_to_local.len()
        );
    }

    // Assemble entries in table-index order. Batching then falls out of
    // this ordering naturally: consecutive archive indices → one batch.
    let mut entries = Vec::with_capacity(slot_to_local.len());
    let mut body_blob = Vec::new();
    let mut referenced_types: BTreeMap<u32, ()> = BTreeMap::new();

    for (&tidx, &local_idx) in &slot_to_local {
        let type_idx = *parsed
            .function_types
            .get(local_idx as usize)
            .with_context(|| {
                format!(
                    "local funcidx {local_idx} missing from Function section \
                     (section has {} entries)",
                    parsed.function_types.len()
                )
            })?;
        let body = parsed
            .code_bodies
            .get(local_idx as usize)
            .with_context(|| {
                format!(
                    "local funcidx {local_idx} missing from Code section \
                     (section has {} bodies)",
                    parsed.code_bodies.len()
                )
            })?;
        let raw_body = &archive_ready_secondary[body.clone()];

        let (stored, stored_size) = if opts.per_function_brotli {
            let mut out = Vec::with_capacity(raw_body.len() / 2);
            let mut params = brotli::enc::BrotliEncoderParams::default();
            params.quality = opts.brotli_quality as i32;
            brotli::BrotliCompress(&mut Cursor::new(raw_body), &mut out, &params)
                .context("brotli compress function body")?;
            let size = out.len();
            (out, size)
        } else {
            (raw_body.to_vec(), raw_body.len())
        };

        let offset = body_blob.len() as u32;
        body_blob.extend_from_slice(&stored);

        entries.push(ArchiveEntry {
            table_index: tidx,
            type_index: type_idx,
            body_offset: offset,
            body_uncompressed_size: raw_body.len() as u32,
            body_stored_size: stored_size as u32,
        });
        referenced_types.insert(type_idx, ());
    }

    // Compact type signatures for the trampoline/micro-module builder.
    let mut compact_types = Vec::with_capacity(referenced_types.len());
    for &type_idx in referenced_types.keys() {
        let sig = parsed
            .types
            .get(type_idx as usize)
            .with_context(|| format!("type_index {type_idx} out of range"))?;
        compact_types.push(CompactTypeSig {
            type_index: type_idx,
            params: sig.params.iter().map(|t| valtype_byte(*t)).collect(),
            results: sig.results.iter().map(|t| valtype_byte(*t)).collect(),
        });
    }

    let archive_flags = if opts.per_function_brotli {
        flags::BROTLI_PER_FUNCTION
    } else {
        0
    };

    Ok(Archive {
        version: ARCHIVE_VERSION,
        flags: archive_flags,
        table_size: hot_promos.table_initial_new as u32,
        batch_size: opts.batch_size,
        type_section: archive_ready_secondary[parsed.type_section_range.clone()].to_vec(),
        import_section: archive_ready_secondary[parsed.import_section_range.clone()].to_vec(),
        import_func_count: parsed.import_func_count,
        compact_types,
        entries,
        body_blob,
    })
}

#[derive(Debug)]
struct ParsedWasm {
    /// Payload byte range of the Type section (no id / size prefix).
    type_section_range: std::ops::Range<usize>,
    /// Payload byte range of the Import section.
    import_section_range: std::ops::Range<usize>,
    /// Number of *function* imports (non-function imports inflate the
    /// import section but don't consume funcidxs).
    import_func_count: u32,
    /// Decoded type signatures, indexed by type_idx.
    types: Vec<FuncSig>,
    /// For each local function (in Code section order), its type_idx.
    function_types: Vec<u32>,
    /// For each local function, the byte range of its Code-section body
    /// (the leb'd locals + expr + end, *not* the per-body size prefix).
    code_bodies: Vec<std::ops::Range<usize>>,
    /// Active element segments as `(table_offset, [funcidx...])`.
    elem_segments: Vec<(u32, Vec<u32>)>,
}

#[derive(Debug, Clone)]
struct FuncSig {
    params: Vec<ValType>,
    results: Vec<ValType>,
}

fn parse_archive_ready_wasm(bytes: &[u8]) -> Result<ParsedWasm> {
    let mut out = ParsedWasm {
        type_section_range: 0..0,
        import_section_range: 0..0,
        import_func_count: 0,
        types: Vec::new(),
        function_types: Vec::new(),
        code_bodies: Vec::new(),
        elem_segments: Vec::new(),
    };

    for payload in Parser::new(0).parse_all(bytes) {
        match payload.context("wasmparser payload")? {
            Payload::TypeSection(reader) => {
                out.type_section_range = reader.range();
                out.types = decode_types(&reader)?;
            }
            Payload::ImportSection(reader) => {
                out.import_section_range = reader.range();
                // `into_imports()` flattens wasmparser's grouped import
                // representation back to per-entry iteration, which is
                // what we need here to count only function imports.
                for imp in reader.clone().into_imports() {
                    let imp = imp?;
                    if matches!(imp.ty, TypeRef::Func(_) | TypeRef::FuncExact(_)) {
                        out.import_func_count += 1;
                    }
                }
            }
            Payload::FunctionSection(reader) => {
                out.function_types.reserve(reader.count() as usize);
                for ty_idx in reader {
                    out.function_types.push(ty_idx?);
                }
            }
            Payload::ElementSection(reader) => {
                decode_elems(&reader, &mut out.elem_segments)?;
            }
            Payload::CodeSectionEntry(body) => {
                // `range()` covers (size_prefix + payload); we want just
                // the payload (locals + expr) because that's what a wasm
                // Code section entry for a *different* module would look
                // like — a new size prefix will be emitted around it.
                out.code_bodies.push(body.range());
            }
            _ => {}
        }
    }

    Ok(out)
}

fn decode_types<'a>(reader: &SectionLimited<'a, wasmparser::RecGroup>) -> Result<Vec<FuncSig>> {
    let mut out = Vec::new();
    for rec in reader.clone() {
        let rec = rec?;
        for sub in rec.types() {
            let ct = &sub.composite_type;
            let ft = match &ct.inner {
                wasmparser::CompositeInnerType::Func(f) => f,
                other => bail!("unsupported composite type in archive input: {:?}", other),
            };
            out.push(FuncSig {
                params: ft.params().to_vec(),
                results: ft.results().to_vec(),
            });
        }
    }
    Ok(out)
}

fn decode_elems<'a>(
    reader: &SectionLimited<'a, wasmparser::Element<'a>>,
    out: &mut Vec<(u32, Vec<u32>)>,
) -> Result<()> {
    for elem in reader.clone() {
        let elem = elem?;
        let ElementKind::Active {
            table_index,
            offset_expr,
        } = elem.kind
        else {
            continue;
        };
        if table_index.unwrap_or(0) != 0 {
            bail!("archive: non-default table index {table_index:?} is unsupported");
        }
        let offset = const_i32(&offset_expr).context("elem segment offset must be i32.const")?;

        let mut funcidxs = Vec::new();
        match elem.items {
            ElementItems::Functions(rdr) => {
                for f in rdr {
                    funcidxs.push(f?);
                }
            }
            ElementItems::Expressions(_, _) => {
                bail!("archive: element segment with expressions is unsupported");
            }
        }
        out.push((offset as u32, funcidxs));
    }
    Ok(())
}

fn const_i32(expr: &wasmparser::ConstExpr<'_>) -> Result<i32> {
    let mut rdr = expr.get_operators_reader();
    let first = rdr.read().context("empty const expr")?;
    match first {
        Operator::I32Const { value } => Ok(value),
        other => bail!("non-i32.const in const expr: {:?}", other),
    }
}

fn valtype_byte(t: ValType) -> u8 {
    // Matches wasm's binary encoding exactly so the runtime can compare
    // these bytes against wasm-spec tables without a translation layer.
    match t {
        ValType::I32 => 0x7F,
        ValType::I64 => 0x7E,
        ValType::F32 => 0x7D,
        ValType::F64 => 0x7C,
        ValType::V128 => 0x7B,
        ValType::Ref(r) => {
            if r.is_nullable() && r.heap_type() == wasmparser::HeapType::FUNC {
                0x70 // funcref
            } else if r.is_nullable() && r.heap_type() == wasmparser::HeapType::EXTERN {
                0x6F // externref
            } else {
                // Ref types beyond func/extern aren't something emscripten
                // or Unity emit today; bail instead of guessing a byte the
                // runtime won't recognise.
                panic!("unsupported ref type in archive: {:?}", r);
            }
        }
    }
}
