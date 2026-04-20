//! WeChat-style WebAssembly module splitter.
//!
//! Splits a single `.wasm` into:
//! - `primary.wasm`  — the eagerly-loaded "hot" module. Cold functions are
//!   replaced by *trampoline stubs* that signal a JS host and re-issue the
//!   call indirectly through a shared Table.
//! - `secondary.wasm` — the lazily-loaded "cold" module. It imports the
//!   shared Memory / Table / Globals from the primary module and contains
//!   the real function bodies. Its element segment overwrites the table
//!   slots of the cold functions, so a subsequent `call_indirect` lands on
//!   the real implementation.
//!
//! See `crate::splitter::split` for the entry point.

pub mod analyze;
pub mod archive;
pub mod archive_builder;
pub mod collect;
pub mod prepare;
pub mod primary;
pub mod secondary;
pub mod splitter;

pub use archive::{Archive, ArchiveEntry, CompactTypeSig};
pub use archive_builder::ArchiveOptions;
pub use prepare::{host_client_js, prepare_bytes, PrepareManifest, PrepareMode};
pub use secondary::ColdToHotPolicy;
pub use splitter::{
    split, split_archive, split_archive_bytes, split_bytes, ArchiveManifest, ArchiveResult,
    ColdSelector, Manifest, ModuleInfo, SplitConfig, SplitEntry, SplitResult,
};

use std::ops::Range;

/// Manifest schema version. Bumped on every incompatible change to the
/// on-disk `split-manifest.json` / `archive-manifest.json` layout. Loaders
/// must reject manifests with a version they don't understand.
///
/// History:
/// - `1` — introduced `split_functions`, namespace fields (deprecated in 2).
/// - `2` — removed namespace fields (`primary_namespace`, `split_namespace`,
///         `wait_function`, `wait_global`); loaders now use built-in
///         defaults. Added `schema_version` + `tool_version`.
pub const SCHEMA_VERSION: u32 = 2;

/// Minimum schema version a loader pre-2 may have written without a field.
/// Exposed so hosts that track compatibility can detect `schema_version`
/// absence as `1`.
pub const MIN_SCHEMA_VERSION: u32 = 1;

/// Version string baked into manifests so field-level drift is traceable
/// (`tool_version` in each manifest).
pub const TOOL_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Default HTTP endpoint the instrumented wasm POSTs its funcidx batches
/// to (= `wasm-split collect`'s `--listen` + `/report`).
pub const DEFAULT_COLLECT_LISTEN: &str = "127.0.0.1:9876";
pub const DEFAULT_COLLECT_ENDPOINT: &str = "http://127.0.0.1:9876/report";

/// Read a wasm and emit the range of local funcidxs it contains, in the
/// canonical `imports first, then locals` order (so
/// `result.start == imported_func_count`, `result.end == total_func_count`).
///
/// `Range<u32>` is both cheap to construct and implements `Iterator<Item = u32>`
/// directly, so callers can `.filter()` / `.map()` / `.collect()` without
/// forcing an intermediate allocation for 100k-function modules.
pub fn local_funcidxs(bytes: &[u8]) -> anyhow::Result<Range<u32>> {
    use wasmparser::{Parser, Payload};
    let mut imported_funcs = 0u32;
    let mut total_funcs = 0u32;
    for payload in Parser::new(0).parse_all(bytes) {
        match payload? {
            Payload::ImportSection(reader) => {
                // wasmparser ≥ 0.245 groups imports (single / compact1 /
                // compact2); `into_imports()` flattens them back to the
                // classic per-import iteration.
                for imp in reader.into_imports() {
                    let imp = imp?;
                    if matches!(
                        imp.ty,
                        wasmparser::TypeRef::Func(_) | wasmparser::TypeRef::FuncExact(_)
                    ) {
                        imported_funcs += 1;
                    }
                }
                total_funcs = imported_funcs;
            }
            Payload::FunctionSection(reader) => {
                total_funcs = imported_funcs + reader.count();
            }
            _ => {}
        }
    }
    Ok(imported_funcs..total_funcs)
}
