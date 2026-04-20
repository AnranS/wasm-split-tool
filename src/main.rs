use anyhow::{anyhow, bail, Context, Result};
use clap::{Parser, Subcommand};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::Duration;

use wasm_split::{
    collect::{run as run_collect, CollectConfig, HotListFormat},
    host_client_js, local_funcidxs, prepare_bytes, split, split_archive, ArchiveOptions,
    ColdSelector, ColdToHotPolicy, PrepareMode, SplitConfig,
};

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
    /// exclusive with --hot-list.
    #[arg(short = 'l', long, conflicts_with = "hot_list")]
    split_list: Option<PathBuf>,

    /// File listing hot functions (one funcidx per line — typically the
    /// output of `wasm-split collect`). The cold set is derived as
    /// `all_local_funcs - hot_funcs`.
    #[arg(long, conflicts_with = "split_list")]
    hot_list: Option<PathBuf>,

    #[arg(long, default_value = "primary.wasm")]
    primary_out: PathBuf,
    #[arg(long, default_value = "secondary.wasm")]
    secondary_out: PathBuf,
    #[arg(long, default_value = "split-manifest.json")]
    manifest_out: PathBuf,

    /// Refuse to split when cold functions directly call hot internals.
    /// Default behaviour rewrites those into call_indirect via the shared
    /// table (matches WeChat's splitter on real Unity builds).
    #[arg(long)]
    strict_cold_to_hot: bool,

    /// Keep custom sections (name, producers, ...) in both outputs.
    #[arg(long)]
    keep_custom_sections: bool,
}

fn run_split(args: SplitArgs) -> Result<()> {
    let bytes =
        std::fs::read(&args.input).with_context(|| format!("read {}", args.input.display()))?;

    let cold_functions: Vec<ColdSelector> = match (&args.split_list, &args.hot_list) {
        (Some(p), None) => parse_cold_list(p)?,
        (None, Some(p)) => derive_cold_from_hot(p, &bytes)?,
        (None, None) => bail!("either --split-list or --hot-list is required"),
        (Some(_), Some(_)) => unreachable!("clap conflicts_with should prevent this"),
    };

    let cold_to_hot = if args.strict_cold_to_hot {
        ColdToHotPolicy::Reject
    } else {
        ColdToHotPolicy::RewriteToIndirect
    };
    let result = split(
        &args.input,
        &SplitConfig {
            cold_functions,
            cold_to_hot,
            strip_custom_sections: !args.keep_custom_sections,
        },
    )?;

    std::fs::write(&args.primary_out, &result.primary_wasm)?;
    std::fs::write(&args.secondary_out, &result.secondary_wasm)?;
    std::fs::write(
        &args.manifest_out,
        serde_json::to_string_pretty(&result.manifest)?,
    )?;

    println!(
        "primary  -> {} ({} bytes, {} funcs)",
        args.primary_out.display(),
        result.manifest.primary.size_bytes,
        result.manifest.primary.function_count,
    );
    println!(
        "secondary -> {} ({} bytes, {} funcs)",
        args.secondary_out.display(),
        result.manifest.secondary.size_bytes,
        result.manifest.secondary.function_count,
    );
    println!(
        "manifest  -> {} (table size {})",
        args.manifest_out.display(),
        result.manifest.table_size,
    );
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
    /// exclusive with --hot-list.
    #[arg(short = 'l', long, conflicts_with = "hot_list")]
    split_list: Option<PathBuf>,

    /// File listing hot functions (funcidx per line). Cold = all - hot.
    #[arg(long, conflicts_with = "split_list")]
    hot_list: Option<PathBuf>,

    #[arg(long, default_value = "primary.wasm")]
    primary_out: PathBuf,
    #[arg(long, default_value = "func_archive.bin")]
    archive_out: PathBuf,
    #[arg(long, default_value = "archive-manifest.json")]
    manifest_out: PathBuf,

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
    /// 0 disables batching.
    #[arg(long, default_value_t = 32)]
    batch_size: u32,

    /// Keep custom sections (name, producers, ...) in the primary.
    #[arg(long)]
    keep_custom_sections: bool,
}

fn run_archive(args: ArchiveArgs) -> Result<()> {
    if args.brotli_quality > 11 {
        bail!("--brotli-quality must be in 0..=11 (got {})", args.brotli_quality);
    }
    let bytes =
        std::fs::read(&args.input).with_context(|| format!("read {}", args.input.display()))?;

    let cold_functions: Vec<ColdSelector> = match (&args.split_list, &args.hot_list) {
        (Some(p), None) => parse_cold_list(p)?,
        (None, Some(p)) => derive_cold_from_hot(p, &bytes)?,
        (None, None) => bail!("either --split-list or --hot-list is required"),
        (Some(_), Some(_)) => unreachable!("clap conflicts_with should prevent this"),
    };

    let result = split_archive(
        &args.input,
        &SplitConfig {
            cold_functions,
            // Archive mode does its own rewrite; the policy field is unused
            // but we pick the indirect variant to stay consistent with how
            // the manifest labels things.
            cold_to_hot: ColdToHotPolicy::RewriteToIndirect,
            strip_custom_sections: !args.keep_custom_sections,
        },
        ArchiveOptions {
            per_function_brotli: !args.no_compress,
            brotli_quality: args.brotli_quality,
            batch_size: args.batch_size,
        },
    )?;

    std::fs::write(&args.primary_out, &result.primary_wasm)?;
    std::fs::write(&args.archive_out, &result.archive_bytes)?;
    std::fs::write(
        &args.manifest_out,
        serde_json::to_string_pretty(&result.manifest)?,
    )?;

    println!(
        "primary  -> {} ({} bytes, {} funcs)",
        args.primary_out.display(),
        result.manifest.primary.size_bytes,
        result.manifest.primary.function_count,
    );
    println!(
        "archive  -> {} ({} bytes, {} funcs; raw bodies {}B, stored {}B)",
        args.archive_out.display(),
        result.manifest.archive.size_bytes,
        result.manifest.archive.function_count,
        result.manifest.archive.raw_body_bytes,
        result.manifest.archive.stored_body_bytes,
    );
    println!(
        "manifest -> {} (table size {}, batch_size={}, brotli={})",
        args.manifest_out.display(),
        result.manifest.table_size,
        result.manifest.batch_size,
        result.manifest.per_function_brotli,
    );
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
    let cold: Vec<ColdSelector> = all_local
        .into_iter()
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
    #[arg(short, long, default_value = "instrumented.wasm")]
    output: PathBuf,

    /// `bitmap` (default; in-wasm dedup, JS sees each fid at most once)
    /// or `every` (JS sees every entry; dedup is its problem).
    #[arg(long, default_value = "bitmap")]
    mode: String,

    /// Where to write the prepare manifest.
    #[arg(long, default_value = "prepare-manifest.json")]
    manifest_out: PathBuf,

    /// Also drop a JS host-client snippet next to the wasm.
    #[arg(long, default_value = "prepare-client.js")]
    client_js_out: PathBuf,

    /// Default endpoint baked into the JS snippet.
    #[arg(long, default_value = "http://127.0.0.1:9876/report")]
    default_endpoint: String,
}

fn run_prepare(args: PrepareArgs) -> Result<()> {
    let mode: PrepareMode = args.mode.parse()?;
    let bytes =
        std::fs::read(&args.input).with_context(|| format!("read {}", args.input.display()))?;
    let (wasm, manifest) = prepare_bytes(&bytes, mode)?;
    std::fs::write(&args.output, &wasm)
        .with_context(|| format!("write {}", args.output.display()))?;
    std::fs::write(
        &args.manifest_out,
        serde_json::to_string_pretty(&manifest)?,
    )?;
    let snippet = host_client_js(&args.default_endpoint);
    std::fs::write(&args.client_js_out, snippet)?;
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
    Ok(())
}

// ---------------------------------------------------------------------------
// collect
// ---------------------------------------------------------------------------

#[derive(Parser)]
struct CollectArgs {
    /// Listen address. The instrumented wasm should POST to
    /// http://<listen>/report with a Uint32Array body.
    #[arg(long, default_value = "127.0.0.1:9876")]
    listen: String,

    /// Where to write the accumulated hot funcidx list (one fid per line).
    #[arg(short, long, default_value = "hot-funcidx.txt")]
    out: PathBuf,

    /// Where to write the per-session summary on exit.
    #[arg(long, default_value = "collect-summary.json")]
    summary_out: PathBuf,

    /// Periodic flush interval in ms. 0 = only flush on /finalize / Ctrl-C.
    #[arg(long, default_value_t = 5000)]
    flush_interval_ms: u64,

    /// On-disk format. `text` (default) is what `split --hot-list` reads
    /// back. `u32-le` dumps raw `Uint32Array` bytes (same format as the
    /// /report wire), `bitmap` packs one bit per fid. Binary formats are
    /// one-way — a subsequent `collect` run with the same `--out` will
    /// start empty.
    #[arg(long, default_value = "text")]
    format: String,

    /// Total number of local funcs in the wasm being profiled. Required
    /// for stable `--format bitmap` sizing (otherwise the bitmap shrinks
    /// to fit `max(seen_fid) + 1` and compares poorly between runs). Get
    /// this from `prepare-manifest.json`'s `total_local_funcs`.
    #[arg(long)]
    bitmap_total_funcs: Option<u32>,
}

fn run_collect_cmd(args: CollectArgs) -> Result<()> {
    let format: HotListFormat = args.format.parse()?;
    if matches!(format, HotListFormat::Bitmap) && args.bitmap_total_funcs.is_none() {
        log::warn!(
            "--format bitmap without --bitmap-total-funcs; sizing to max(seen_fid)+1 (unstable)"
        );
    }
    run_collect(CollectConfig {
        listen: args.listen,
        out: args.out,
        summary_out: args.summary_out,
        flush_interval: Duration::from_millis(args.flush_interval_ms),
        format,
        bitmap_total_funcs: args.bitmap_total_funcs,
    })
}

// ---------------------------------------------------------------------------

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
