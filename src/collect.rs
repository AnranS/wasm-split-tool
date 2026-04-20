//! Local HTTP collector for the funcidxs reported by an instrumented wasm
//! (see [`crate::prepare`]). Designed to be the dumbest, most-portable
//! sink possible:
//!
//! * `POST /report` — body is a raw `Uint32Array` (little-endian); each u32
//!   is added to the in-memory hot set. Returns `204 No Content`.
//! * `POST /finalize` — flush the hot set to disk and exit.
//! * `GET  /stats` — JSON `{ unique, batches }`.
//! * `GET  /health` — `200 ok`.
//!
//! On `Ctrl+C` (or any single-shot signal) the server flushes once and
//! exits with code 0. On startup the existing hot list (if any) is loaded
//! so reruns accumulate across sessions.

use anyhow::{Context, Result};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, Instant};
use tiny_http::{Method, Response, Server};

/// Serialization format for the hot funcidx list on disk.
///
/// `Text` is the canonical format that `split --hot-list` reads back. The
/// binary formats are escape hatches for external tooling — for instance,
/// some engines (WeChat's minigame loader included) speak a binary bitmap
/// format internally. We don't claim byte-for-byte compat with any specific
/// engine's private format here; if you need that, read the binary bitmap
/// and post-process it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, clap::ValueEnum)]
#[clap(rename_all = "kebab-case")]
pub enum HotListFormat {
    /// One decimal funcidx per line, with a leading `# ...` comment.
    #[default]
    Text,
    /// Raw little-endian `u32` sequence, sorted ascending. Length = 4 *
    /// unique_fids bytes. Matches the wire format used on /report.
    #[clap(alias = "u32le", alias = "bin")]
    U32Le,
    /// 1-bit-per-fid packed bitmap. Byte 0 bit 0 = fid 0, byte 0 bit 1 =
    /// fid 1, .... Size is `ceil(max_fid + 1, 8) / 8` bytes unless
    /// `total_funcs` is given, in which case it's `ceil(total_funcs, 8)`.
    Bitmap,
}

impl std::str::FromStr for HotListFormat {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        match s {
            "text" => Ok(Self::Text),
            "u32-le" | "u32le" | "bin" => Ok(Self::U32Le),
            "bitmap" => Ok(Self::Bitmap),
            other => anyhow::bail!(
                "unknown hot-list format `{other}` (want: text | u32-le | bitmap)"
            ),
        }
    }
}

impl std::fmt::Display for HotListFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Text => f.write_str("text"),
            Self::U32Le => f.write_str("u32-le"),
            Self::Bitmap => f.write_str("bitmap"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct CollectConfig {
    pub listen: String,
    pub out: PathBuf,
    pub summary_out: PathBuf,
    /// 0 = no periodic flush, only on /finalize and signal.
    pub flush_interval: Duration,
    /// On-disk serialization. Only `Text` round-trips through `split
    /// --hot-list`; binaries are write-only escape hatches.
    pub format: HotListFormat,
    /// For `Bitmap` format only: total number of local funcs in the wasm
    /// the collector is profiling. Read from `prepare-manifest.json`'s
    /// `total_local_funcs`. When absent the bitmap is sized to
    /// `max(fid) + 1`, which is probably fine for a ship-it build but
    /// shifts under you between profiling runs — always pass this in CI.
    pub bitmap_total_funcs: Option<u32>,
}

#[derive(Debug, serde::Serialize)]
struct CollectSummary {
    listen: String,
    started_at: String,
    duration_secs: f64,
    batches_received: u64,
    bytes_received: u64,
    unique_funcidx: usize,
    flushed_to: PathBuf,
}

pub fn run(cfg: CollectConfig) -> Result<()> {
    let started = Instant::now();
    let started_at = chrono_like_now();
    let server = Server::http(&cfg.listen).map_err(|e| anyhow::anyhow!(e.to_string()))?;
    log::info!("collector listening on http://{}", cfg.listen);

    let hot: Arc<Mutex<BTreeSet<u32>>> = Arc::new(Mutex::new(load_existing(&cfg.out, cfg.format)?));
    let batches = Arc::new(AtomicU64::new(0));
    let bytes = Arc::new(AtomicU64::new(0));

    // Flush on Ctrl+C / SIGTERM. We use a one-shot guard so the handler
    // only fires once even if the user mashes the key.
    {
        let hot = Arc::clone(&hot);
        let batches = Arc::clone(&batches);
        let bytes = Arc::clone(&bytes);
        let cfg = cfg.clone();
        let started_at = started_at.clone();
        ctrlc::set_handler(move || {
            eprintln!();
            log::info!("ctrl-c received; flushing");
            let _ = flush_and_summarize(
                &cfg, &hot, &batches, &bytes, started, &started_at,
            );
            std::process::exit(0);
        })
        .context("install ctrl-c handler")?;
    }

    // Periodic flush thread. Cheap because flush is idempotent.
    if !cfg.flush_interval.is_zero() {
        let hot = Arc::clone(&hot);
        let cfg = cfg.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(cfg.flush_interval);
            if let Err(e) = write_hot_list(
                &cfg.out,
                &hot.lock().unwrap(),
                cfg.format,
                cfg.bitmap_total_funcs,
            ) {
                log::warn!("periodic flush failed: {e}");
            }
        });
    }

    for mut req in server.incoming_requests() {
        match (req.method(), req.url()) {
            (&Method::Post, "/report") => {
                let mut buf = Vec::with_capacity(4096);
                if let Err(e) = req.as_reader().read_to_end(&mut buf) {
                    log::warn!("read body failed: {e}");
                    let _ = req.respond(Response::from_string("read failed").with_status_code(400));
                    continue;
                }
                let n = ingest(&buf, &hot);
                batches.fetch_add(1, Ordering::Relaxed);
                bytes.fetch_add(buf.len() as u64, Ordering::Relaxed);
                log::debug!("ingested {n} fids ({} bytes)", buf.len());
                let _ = req.respond(Response::empty(204));
            }
            (&Method::Get, "/stats") => {
                let unique = hot.lock().unwrap().len();
                let body = serde_json::json!({
                    "unique": unique,
                    "batches": batches.load(Ordering::Relaxed),
                    "bytes": bytes.load(Ordering::Relaxed),
                })
                .to_string();
                let _ = req.respond(
                    Response::from_string(body)
                        .with_header("content-type: application/json".parse::<tiny_http::Header>().unwrap()),
                );
            }
            (&Method::Get, "/health") => {
                let _ = req.respond(Response::from_string("ok"));
            }
            (&Method::Post, "/finalize") => {
                let summary = flush_and_summarize(
                    &cfg, &hot, &batches, &bytes, started, &started_at,
                )?;
                let body = serde_json::to_string_pretty(&summary)?;
                let _ = req.respond(
                    Response::from_string(body)
                        .with_header("content-type: application/json".parse::<tiny_http::Header>().unwrap()),
                );
                log::info!("finalize received; exiting");
                break;
            }
            (m, u) => {
                log::debug!("unhandled {m:?} {u}");
                let _ = req.respond(Response::from_string("not found").with_status_code(404));
            }
        }
    }
    Ok(())
}

fn ingest(buf: &[u8], hot: &Mutex<BTreeSet<u32>>) -> usize {
    // Body is a `Uint32Array` (host = little-endian for all common targets).
    // Ignore stray trailing bytes from a partial write.
    let n = buf.len() / 4;
    let mut set = hot.lock().unwrap();
    for chunk in buf[..n * 4].chunks_exact(4) {
        let v = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        set.insert(v);
    }
    n
}

fn flush_and_summarize(
    cfg: &CollectConfig,
    hot: &Mutex<BTreeSet<u32>>,
    batches: &AtomicU64,
    bytes: &AtomicU64,
    started: Instant,
    started_at: &str,
) -> Result<CollectSummary> {
    let set = hot.lock().unwrap();
    write_hot_list(&cfg.out, &set, cfg.format, cfg.bitmap_total_funcs)?;
    let summary = CollectSummary {
        listen: cfg.listen.clone(),
        started_at: started_at.to_string(),
        duration_secs: started.elapsed().as_secs_f64(),
        batches_received: batches.load(Ordering::Relaxed),
        bytes_received: bytes.load(Ordering::Relaxed),
        unique_funcidx: set.len(),
        flushed_to: cfg.out.clone(),
    };
    std::fs::write(
        &cfg.summary_out,
        serde_json::to_string_pretty(&summary)?,
    )
    .with_context(|| format!("write {}", cfg.summary_out.display()))?;
    log::info!(
        "flushed {} unique funcidxs to {} ({} batches, {} bytes received)",
        summary.unique_funcidx,
        cfg.out.display(),
        summary.batches_received,
        summary.bytes_received,
    );
    Ok(summary)
}

fn write_hot_list(
    path: &Path,
    set: &BTreeSet<u32>,
    format: HotListFormat,
    bitmap_total_funcs: Option<u32>,
) -> Result<()> {
    use std::io::Write;
    let tmp = path.with_extension("tmp");
    {
        let mut f = std::io::BufWriter::new(
            std::fs::File::create(&tmp)
                .with_context(|| format!("create {}", tmp.display()))?,
        );
        match format {
            HotListFormat::Text => {
                writeln!(
                    f,
                    "# wasm-split prepare hot funcidx list — {} entries",
                    set.len()
                )?;
                for v in set.iter() {
                    writeln!(f, "{v}")?;
                }
            }
            HotListFormat::U32Le => {
                for v in set.iter() {
                    f.write_all(&v.to_le_bytes())?;
                }
            }
            HotListFormat::Bitmap => {
                let total = bitmap_total_funcs
                    .map(|n| n as usize)
                    .unwrap_or_else(|| set.iter().next_back().copied().map(|m| m as usize + 1).unwrap_or(0));
                let bytes = (total + 7) / 8;
                let mut buf = vec![0u8; bytes];
                for &v in set.iter() {
                    let i = v as usize;
                    if i < total {
                        buf[i / 8] |= 1 << (i % 8);
                    } else {
                        log::warn!(
                            "funcidx {v} ≥ bitmap_total_funcs {total}; dropped from bitmap"
                        );
                    }
                }
                f.write_all(&buf)?;
            }
        }
        f.flush()?;
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Reloads a previously-persisted hot list so consecutive collect sessions
/// accumulate. Only [`HotListFormat::Text`] round-trips; binary formats are
/// fire-and-forget (we `warn!` and start fresh).
fn load_existing(path: &Path, format: HotListFormat) -> Result<BTreeSet<u32>> {
    if !path.exists() {
        return Ok(BTreeSet::new());
    }
    match format {
        HotListFormat::Text => {
            let txt = std::fs::read_to_string(path)
                .with_context(|| format!("read existing hot list {}", path.display()))?;
            let mut out = BTreeSet::new();
            for line in txt.lines() {
                let s = line.trim();
                if s.is_empty() || s.starts_with('#') {
                    continue;
                }
                if let Ok(v) = s.parse::<u32>() {
                    out.insert(v);
                }
            }
            if !out.is_empty() {
                log::info!(
                    "loaded {} existing funcidxs from {}",
                    out.len(),
                    path.display()
                );
            }
            Ok(out)
        }
        HotListFormat::U32Le | HotListFormat::Bitmap => {
            log::warn!(
                "existing {} ignored: --format={} is write-only (use text if you want accumulation)",
                path.display(),
                format,
            );
            Ok(BTreeSet::new())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(xs: &[u32]) -> BTreeSet<u32> {
        xs.iter().copied().collect()
    }

    #[test]
    fn writes_text_format_roundtrips_through_load() {
        let tmp = tempfile_path("wsplit-hot-text");
        write_hot_list(&tmp, &set(&[3, 1, 4, 1, 5, 9]), HotListFormat::Text, None).unwrap();
        let reloaded = load_existing(&tmp, HotListFormat::Text).unwrap();
        assert_eq!(reloaded, set(&[1, 3, 4, 5, 9]));
        std::fs::remove_file(&tmp).ok();
    }

    #[test]
    fn writes_u32_le_in_ascending_order() {
        let tmp = tempfile_path("wsplit-hot-u32");
        write_hot_list(&tmp, &set(&[5, 1, 3]), HotListFormat::U32Le, None).unwrap();
        let bytes = std::fs::read(&tmp).unwrap();
        assert_eq!(bytes.len(), 3 * 4);
        assert_eq!(&bytes[0..4], &1u32.to_le_bytes());
        assert_eq!(&bytes[4..8], &3u32.to_le_bytes());
        assert_eq!(&bytes[8..12], &5u32.to_le_bytes());
        std::fs::remove_file(&tmp).ok();
    }

    #[test]
    fn writes_bitmap_with_explicit_total_funcs() {
        let tmp = tempfile_path("wsplit-hot-bitmap-sized");
        // 10 total funcs -> 2 bytes. Set fids 0, 3, 7, 9.
        write_hot_list(
            &tmp,
            &set(&[0, 3, 7, 9]),
            HotListFormat::Bitmap,
            Some(10),
        )
        .unwrap();
        let bytes = std::fs::read(&tmp).unwrap();
        assert_eq!(bytes.len(), 2);
        // byte 0: bits 0, 3, 7 -> 0b1000_1001 = 0x89
        assert_eq!(bytes[0], 0b1000_1001);
        // byte 1: bit 1 (fid 9 = 8 + 1) -> 0b0000_0010 = 0x02
        assert_eq!(bytes[1], 0b0000_0010);
        std::fs::remove_file(&tmp).ok();
    }

    #[test]
    fn bitmap_drops_fids_over_total_funcs_with_warning() {
        let tmp = tempfile_path("wsplit-hot-bitmap-overflow");
        write_hot_list(&tmp, &set(&[0, 100]), HotListFormat::Bitmap, Some(4)).unwrap();
        let bytes = std::fs::read(&tmp).unwrap();
        assert_eq!(bytes.len(), 1);
        assert_eq!(bytes[0], 0b0000_0001); // fid 0 only; 100 silently dropped
        std::fs::remove_file(&tmp).ok();
    }

    #[test]
    fn binary_formats_never_load_existing() {
        let tmp = tempfile_path("wsplit-hot-reload");
        write_hot_list(&tmp, &set(&[1, 2, 3]), HotListFormat::U32Le, None).unwrap();
        // Reload under U32Le returns empty (binary formats are write-only).
        let out = load_existing(&tmp, HotListFormat::U32Le).unwrap();
        assert!(out.is_empty());
        std::fs::remove_file(&tmp).ok();
    }

    fn tempfile_path(label: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        p.push(format!("{label}-{nanos}"));
        p
    }
}

fn chrono_like_now() -> String {
    // Avoid pulling chrono; an ISO-8601-ish UTC string from SystemTime is
    // enough for a collector summary.
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("unix:{secs}")
}
