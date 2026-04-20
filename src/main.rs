use anyhow::{anyhow, bail, Context, Result};
use clap::{Parser, Subcommand};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use wasm_split::{
    collect::{run as run_collect, CollectConfig, HotListFormat},
    host_client_js, local_funcidxs, prepare_bytes, split, split_archive, ArchiveOptions,
    ColdSelector, ColdToHotPolicy, PrepareMode, SplitConfig, DEFAULT_COLLECT_ENDPOINT,
    DEFAULT_COLLECT_LISTEN,
};

// ---------------------------------------------------------------------------
// defaults in one place, so `--output-dir` can compose them without
// hardcoding strings in three args each.
// ---------------------------------------------------------------------------
const DEFAULT_SPLIT_PRIMARY_OUT: &str = "primary.wasm";
const DEFAULT_SPLIT_SECONDARY_OUT: &str = "secondary.wasm";
const DEFAULT_SPLIT_MANIFEST_OUT: &str = "split-manifest.json";
/// Archive mode's default primary name differs from split mode's so the two
/// subcommands can run with `--output-dir` pointing at the same directory
/// without clobbering each other.
const DEFAULT_ARCHIVE_PRIMARY_OUT: &str = "primary.archive.wasm";
const DEFAULT_ARCHIVE_OUT: &str = "func_archive.bin";
const DEFAULT_ARCHIVE_MANIFEST_OUT: &str = "archive-manifest.json";
const DEFAULT_PREPARE_OUT: &str = "instrumented.wasm";
const DEFAULT_PREPARE_MANIFEST_OUT: &str = "prepare-manifest.json";
const DEFAULT_PREPARE_CLIENT_JS_OUT: &str = "prepare-client.js";
const DEFAULT_COLLECT_OUT: &str = "hot-funcidx.txt";
const DEFAULT_COLLECT_SUMMARY_OUT: &str = "collect-summary.json";

#[derive(Parser)]
#[command(
    name = "wasm-split",
    version,
    about = "WeChat-style wasm splitter + profile-driven cold-set discovery."
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Split a wasm into primary + secondary, given a cold list (or its
    /// inverse via --hot-list).
    Split(SplitArgs),
    /// Split into primary + a wasmcode2-style function archive. The
    /// archive replaces `secondary.wasm` for memory-constrained hosts
    /// (notably iOS WKWebView): the runtime instantiates a micro
    /// wasm module per function on first call, so the JIT never
    /// compiles the whole cold set at once.
    Archive(ArchiveArgs),
    /// Instrument a wasm so every local function reports its funcidx to a
    /// host JS callback, for use with `wasm-split collect`.
    Prepare(PrepareArgs),
    /// Run a local HTTP collector that ingests funcidx batches from the
    /// instrumented wasm and writes a hot-list file.
    Collect(CollectArgs),
}

// ---------------------------------------------------------------------------
// split
// ---------------------------------------------------------------------------

#[derive(Parser)]
struct SplitArgs {
    /// Input wasm module.
    #[arg(short, long)]
    input: PathBuf,

    /// File listing cold functions (one funcidx or name per line). Mutually
    /// exclusive with --hot-list. (`--split-list` kept as alias for
    /// backwards compatibility with existing scripts.)
    #[arg(
        short = 'l',
        long = "cold-list",
        visible_alias = "split-list",
        conflicts_with = "hot_list"
    )]
    cold_list: Option<PathBuf>,

    /// File listing hot functions (one funcidx per line — typically the
    /// output of `wasm-split collect`). The cold set is derived as
    /// `all_local_funcs - hot_funcs`.
    #[arg(long, conflicts_with = "cold_list")]
    hot_list: Option<PathBuf>,

    /// Write every default-named output (primary, secondary, manifest)
    /// into this directory instead of the current working directory.
    /// Explicit `--primary-out` / `--secondary-out` / `--manifest-out`
    /// still win when set.
    #[arg(short = 'O', long)]
    output_dir: Option<PathBuf>,

    #[arg(long)]
    primary_out: Option<PathBuf>,
    #[arg(long)]
    secondary_out: Option<PathBuf>,
    #[arg(long)]
    manifest_out: Option<PathBuf>,

    /// Refuse to split when cold functions directly call hot internals.
    /// Default behaviour rewrites those into call_indirect via the shared
    /// table (matches WeChat's splitter on real Unity builds).
    #[arg(long)]
    strict_cold_to_hot: bool,

    /// Keep custom sections (name, producers, ...) in both outputs.
    #[arg(long)]
    keep_custom_sections: bool,

    /// Print a JSON summary on stdout instead of the human-readable one.
    /// The JSON shape is stable and script-friendly:
    /// `{"primary": {...}, "secondary": {...}, "manifest": {...}, "paths": {...}}`.
    #[arg(long)]
    json: bool,
}

fn run_split(args: SplitArgs) -> Result<()> {
    let primary_out = resolve_out(&args.output_dir, args.primary_out.as_ref(), DEFAULT_SPLIT_PRIMARY_OUT);
    let secondary_out = resolve_out(&args.output_dir, args.secondary_out.as_ref(), DEFAULT_SPLIT_SECONDARY_OUT);
    let manifest_out = resolve_out(&args.output_dir, args.manifest_out.as_ref(), DEFAULT_SPLIT_MANIFEST_OUT);

    let bytes =
        std::fs::read(&args.input).with_context(|| format!("read {}", args.input.display()))?;

    let cold_functions: Vec<ColdSelector> = match (&args.cold_list, &args.hot_list) {
        (Some(p), None) => parse_cold_list(p)?,
        (None, Some(p)) => derive_cold_from_hot(p, &bytes)?,
        (None, None) => bail!("either --cold-list (alias --split-list) or --hot-list is required"),
        (Some(_), Some(_)) => unreachable!("clap conflicts_with should prevent this"),
    };

    let cold_to_hot = if args.strict_cold_to_hot {
        ColdToHotPolicy::Strict
    } else {
        ColdToHotPolicy::Rewrite
    };
    let result = split(
        &args.input,
        &SplitConfig {
            cold_functions,
            cold_to_hot,
            strip_custom_sections: !args.keep_custom_sections,
        },
    )?;

    ensure_parent_dirs(&[&primary_out, &secondary_out, &manifest_out])?;
    std::fs::write(&primary_out, &result.primary_wasm)?;
    std::fs::write(&secondary_out, &result.secondary_wasm)?;
    std::fs::write(&manifest_out, serde_json::to_string_pretty(&result.manifest)?)?;

    if args.json {
        let out = serde_json::json!({
            "mode": "split",
            "primary":   result.manifest.primary,
            "secondary": result.manifest.secondary,
            "table_size": result.manifest.table_size,
            "schema_version": result.manifest.schema_version,
            "tool_version":   result.manifest.tool_version,
            "paths": {
                "primary":   primary_out,
                "secondary": secondary_out,
                "manifest":  manifest_out,
            },
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
    } else {
        println!(
            "primary   -> {} ({} bytes, {} funcs)",
            primary_out.display(),
            result.manifest.primary.size_bytes,
            result.manifest.primary.function_count,
        );
        println!(
            "secondary -> {} ({} bytes, {} funcs)",
            secondary_out.display(),
            result.manifest.secondary.size_bytes,
            result.manifest.secondary.function_count,
        );
        println!(
            "manifest  -> {} (table size {})",
            manifest_out.display(),
            result.manifest.table_size,
        );
    }
    Ok(())
}

fn parse_cold_list(path: &std::path::Path) -> Result<Vec<ColdSelector>> {
    std::fs::read_to_string(path)
        .with_context(|| format!("read {}", path.display()))?
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.starts_with('#'))
        .map(parse_split_list_entry)
        .collect()
}

fn parse_split_list_entry(raw: &str) -> Result<ColdSelector> {
    let s = raw.trim();
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        let idx = u32::from_str_radix(hex, 16)
            .map_err(|e| anyhow!("`{s}` looks like a hex funcidx but failed to parse: {e}"))?;
        return Ok(ColdSelector::FuncIndex(idx));
    }
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()) {
        let idx: u32 = s
            .parse()
            .map_err(|e| anyhow!("`{s}` looks like a decimal funcidx but failed to parse: {e}"))?;
        return Ok(ColdSelector::FuncIndex(idx));
    }
    Ok(ColdSelector::Name(s.to_string()))
}

// ---------------------------------------------------------------------------
// archive
// ---------------------------------------------------------------------------

#[derive(Parser)]
struct ArchiveArgs {
    /// Input wasm module.
    #[arg(short, long)]
    input: PathBuf,

    /// File listing cold functions (one funcidx or name per line). Mutually
    /// exclusive with --hot-list. (`--split-list` kept as alias.)
    #[arg(
        short = 'l',
        long = "cold-list",
        visible_alias = "split-list",
        conflicts_with = "hot_list"
    )]
    cold_list: Option<PathBuf>,

    /// File listing hot functions (funcidx per line). Cold = all - hot.
    #[arg(long, conflicts_with = "cold_list")]
    hot_list: Option<PathBuf>,

    /// Write every default-named output into this directory. Explicit
    /// `--*-out` flags still win.
    #[arg(short = 'O', long)]
    output_dir: Option<PathBuf>,

    #[arg(long)]
    primary_out: Option<PathBuf>,
    #[arg(long)]
    archive_out: Option<PathBuf>,
    #[arg(long)]
    manifest_out: Option<PathBuf>,

    /// Disable per-function Brotli compression. Makes the archive ~2×
    /// larger but skips decompression on the host.
    #[arg(long)]
    no_compress: bool,

    /// Brotli compression quality 0..=11. Higher = smaller, slower.
    #[arg(long, default_value_t = 6)]
    brotli_quality: u32,

    /// Entries per batch: one `WebAssembly.Instance` owns this many
    /// cold bodies. Lower values cut the amount of cold code compiled
    /// per first-call but inflate per-instance JIT metadata overhead.
    /// Must be >= 1.
    #[arg(long, default_value_t = 32)]
    batch_size: u32,

    /// Refuse to build when cold functions directly call hot internals.
    /// Default rewrites those into `call_indirect` via the shared table.
    /// The archive builder always rewrites the *cold* side too; this
    /// only controls whether to fail fast on an unexpected cold→hot
    /// direct call.
    #[arg(long)]
    strict_cold_to_hot: bool,

    /// Keep custom sections (name, producers, ...) in the primary.
    #[arg(long)]
    keep_custom_sections: bool,

    /// Print a JSON summary on stdout instead of the human-readable one.
    #[arg(long)]
    json: bool,
}

fn run_archive(args: ArchiveArgs) -> Result<()> {
    if args.brotli_quality > 11 {
        bail!("--brotli-quality must be in 0..=11 (got {})", args.brotli_quality);
    }
    if args.batch_size == 0 {
        // Historical quirk: an earlier iteration treated 0 as "no batching",
        // but every runtime path — sync inject, incremental fill, eviction —
        // assumes at least one entry per batch. Fail loudly rather than
        // silently producing an archive that can't be loaded.
        bail!("--batch-size must be >= 1 (got 0)");
    }

    let primary_out = resolve_out(&args.output_dir, args.primary_out.as_ref(), DEFAULT_ARCHIVE_PRIMARY_OUT);
    let archive_out = resolve_out(&args.output_dir, args.archive_out.as_ref(), DEFAULT_ARCHIVE_OUT);
    let manifest_out = resolve_out(&args.output_dir, args.manifest_out.as_ref(), DEFAULT_ARCHIVE_MANIFEST_OUT);

    let bytes =
        std::fs::read(&args.input).with_context(|| format!("read {}", args.input.display()))?;

    let cold_functions: Vec<ColdSelector> = match (&args.cold_list, &args.hot_list) {
        (Some(p), None) => parse_cold_list(p)?,
        (None, Some(p)) => derive_cold_from_hot(p, &bytes)?,
        (None, None) => bail!("either --cold-list (alias --split-list) or --hot-list is required"),
        (Some(_), Some(_)) => unreachable!("clap conflicts_with should prevent this"),
    };

    let cold_to_hot = if args.strict_cold_to_hot {
        ColdToHotPolicy::Strict
    } else {
        ColdToHotPolicy::Rewrite
    };

    let result = split_archive(
        &args.input,
        &SplitConfig {
            cold_functions,
            cold_to_hot,
            strip_custom_sections: !args.keep_custom_sections,
        },
        ArchiveOptions {
            per_function_brotli: !args.no_compress,
            brotli_quality: args.brotli_quality,
            batch_size: args.batch_size,
        },
    )?;

    ensure_parent_dirs(&[&primary_out, &archive_out, &manifest_out])?;
    std::fs::write(&primary_out, &result.primary_wasm)?;
    std::fs::write(&archive_out, &result.archive_bytes)?;
    std::fs::write(&manifest_out, serde_json::to_string_pretty(&result.manifest)?)?;

    if args.json {
        let out = serde_json::json!({
            "mode": "archive",
            "primary": result.manifest.primary,
            "archive": result.manifest.archive,
            "table_size": result.manifest.table_size,
            "batch_size": result.manifest.batch_size,
            "per_function_brotli": result.manifest.per_function_brotli,
            "schema_version": result.manifest.schema_version,
            "tool_version":   result.manifest.tool_version,
            "paths": {
                "primary":  primary_out,
                "archive":  archive_out,
                "manifest": manifest_out,
            },
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
    } else {
        println!(
            "primary  -> {} ({} bytes, {} funcs)",
            primary_out.display(),
            result.manifest.primary.size_bytes,
            result.manifest.primary.function_count,
        );
        println!(
            "archive  -> {} ({} bytes, {} funcs; raw bodies {}B, stored {}B)",
            archive_out.display(),
            result.manifest.archive.size_bytes,
            result.manifest.archive.function_count,
            result.manifest.archive.raw_body_bytes,
            result.manifest.archive.stored_body_bytes,
        );
        println!(
            "manifest -> {} (table size {}, batch_size={}, brotli={})",
            manifest_out.display(),
            result.manifest.table_size,
            result.manifest.batch_size,
            result.manifest.per_function_brotli,
        );
    }
    Ok(())
}

fn derive_cold_from_hot(
    hot_path: &std::path::Path,
    wasm_bytes: &[u8],
) -> Result<Vec<ColdSelector>> {
    let hot_text = std::fs::read_to_string(hot_path)
        .with_context(|| format!("read {}", hot_path.display()))?;
    let hot: BTreeSet<u32> = hot_text
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.starts_with('#'))
        .map(|s| {
            s.parse::<u32>()
                .map_err(|e| anyhow!("hot-list entry `{s}` not a funcidx: {e}"))
        })
        .collect::<Result<_>>()?;

    let all_local = local_funcidxs(wasm_bytes)?;
    // `Range<u32>: Iterator` directly — no intermediate `Vec`.
    let cold: Vec<ColdSelector> = all_local
        .filter(|fid| !hot.contains(fid))
        .map(ColdSelector::FuncIndex)
        .collect();

    log::info!(
        "derived cold from --hot-list: {} hot, {} cold",
        hot.len(),
        cold.len()
    );
    Ok(cold)
}

// ---------------------------------------------------------------------------
// prepare
// ---------------------------------------------------------------------------

#[derive(Parser)]
struct PrepareArgs {
    /// Input wasm module.
    #[arg(short, long)]
    input: PathBuf,

    /// Output instrumented wasm.
    #[arg(long, default_value = DEFAULT_PREPARE_OUT)]
    output: PathBuf,

    /// `bitmap` (default; in-wasm dedup, JS sees each fid at most once)
    /// or `every` (JS sees every entry; dedup is its problem).
    #[arg(long, value_enum, default_value_t = PrepareMode::Bitmap)]
    mode: PrepareMode,

    /// Where to write the prepare manifest.
    #[arg(long, default_value = DEFAULT_PREPARE_MANIFEST_OUT)]
    manifest_out: PathBuf,

    /// Also drop a JS host-client snippet next to the wasm.
    #[arg(long, default_value = DEFAULT_PREPARE_CLIENT_JS_OUT)]
    client_js_out: PathBuf,

    /// Default endpoint baked into the JS snippet. The collector listens
    /// on [`DEFAULT_COLLECT_LISTEN`] by default, so leave this as-is
    /// unless you're running a custom collector.
    #[arg(long, default_value = DEFAULT_COLLECT_ENDPOINT)]
    default_endpoint: String,

    /// Print a JSON summary on stdout instead of the human-readable one.
    #[arg(long)]
    json: bool,
}

fn run_prepare(args: PrepareArgs) -> Result<()> {
    let bytes =
        std::fs::read(&args.input).with_context(|| format!("read {}", args.input.display()))?;
    let (wasm, manifest) = prepare_bytes(&bytes, args.mode)?;
    ensure_parent_dirs(&[&args.output, &args.manifest_out, &args.client_js_out])?;
    std::fs::write(&args.output, &wasm)
        .with_context(|| format!("write {}", args.output.display()))?;
    std::fs::write(
        &args.manifest_out,
        serde_json::to_string_pretty(&manifest)?,
    )?;
    let snippet = host_client_js(&args.default_endpoint);
    std::fs::write(&args.client_js_out, snippet)?;

    if args.json {
        let out = serde_json::json!({
            "mode": "prepare",
            "manifest": manifest,
            "default_endpoint": args.default_endpoint,
            "paths": {
                "output":    args.output,
                "manifest":  args.manifest_out,
                "client_js": args.client_js_out,
            },
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
    } else {
        println!(
            "instrumented -> {} ({} bytes, {} funcs touched)",
            args.output.display(),
            wasm.len(),
            manifest.instrumented_funcs,
        );
        println!(
            "manifest     -> {} (mode={}, bitmap_pages={}, bitmap_bytes={})",
            args.manifest_out.display(),
            manifest.mode,
            manifest.bitmap_pages,
            manifest.bitmap_bytes,
        );
        println!("client.js    -> {}", args.client_js_out.display());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// collect
// ---------------------------------------------------------------------------

#[derive(Parser)]
struct CollectArgs {
    /// Listen address. The instrumented wasm should POST to
    /// http://<listen>/report with a Uint32Array body.
    #[arg(long, default_value = DEFAULT_COLLECT_LISTEN)]
    listen: String,

    /// Where to write the accumulated hot funcidx list (one fid per line).
    #[arg(long, default_value = DEFAULT_COLLECT_OUT)]
    out: PathBuf,

    /// Where to write the per-session summary on exit.
    #[arg(long, default_value = DEFAULT_COLLECT_SUMMARY_OUT)]
    summary_out: PathBuf,

    /// Periodic flush interval in ms. 0 = only flush on /finalize / Ctrl-C.
    #[arg(long, default_value_t = 5000)]
    flush_interval_ms: u64,

    /// On-disk format. `text` (default) is what `split --hot-list` reads
    /// back. `u32-le` dumps raw `Uint32Array` bytes (same format as the
    /// /report wire), `bitmap` packs one bit per fid. Binary formats are
    /// one-way — a subsequent `collect` run with the same `--out` will
    /// start empty.
    #[arg(long, value_enum, default_value_t = HotListFormat::Text)]
    format: HotListFormat,

    /// Total number of local funcs in the wasm being profiled. Required
    /// for stable `--format bitmap` sizing (otherwise the bitmap shrinks
    /// to fit `max(seen_fid) + 1` and compares poorly between runs). Get
    /// this from `prepare-manifest.json`'s `total_local_funcs`.
    #[arg(long)]
    bitmap_total_funcs: Option<u32>,
}

fn run_collect_cmd(args: CollectArgs) -> Result<()> {
    if matches!(args.format, HotListFormat::Bitmap) && args.bitmap_total_funcs.is_none() {
        log::warn!(
            "--format bitmap without --bitmap-total-funcs; sizing to max(seen_fid)+1 (unstable)"
        );
    }
    run_collect(CollectConfig {
        listen: args.listen,
        out: args.out,
        summary_out: args.summary_out,
        flush_interval: Duration::from_millis(args.flush_interval_ms),
        format: args.format,
        bitmap_total_funcs: args.bitmap_total_funcs,
    })
}

// ---------------------------------------------------------------------------
// shared helpers
// ---------------------------------------------------------------------------

/// If the user passed an explicit output path, honour it. Otherwise join
/// the default filename onto `--output-dir` (if any), or fall back to
/// the filename relative to CWD.
fn resolve_out(
    output_dir: &Option<PathBuf>,
    explicit: Option<&PathBuf>,
    default_name: &str,
) -> PathBuf {
    if let Some(p) = explicit {
        return p.clone();
    }
    match output_dir {
        Some(dir) => dir.join(default_name),
        None => PathBuf::from(default_name),
    }
}

fn ensure_parent_dirs(paths: &[&Path]) -> Result<()> {
    for p in paths {
        if let Some(parent) = p.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("create parent directory {}", parent.display()))?;
            }
        }
    }
    Ok(())
}

fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::Split(a) => run_split(a),
        Cmd::Archive(a) => run_archive(a),
        Cmd::Prepare(a) => run_prepare(a),
        Cmd::Collect(a) => run_collect_cmd(a),
    }
}
