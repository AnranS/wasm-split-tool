//! Binary layout for the wasmcode2-style function archive.
//!
//! The archive replaces `secondary.wasm` on platforms (notably iOS
//! WKWebView) where instantiating the full secondary at once would spike
//! JIT memory past the watchdog limit. Each cold function is stored as
//! *raw* wasm bytes (a Code section body), optionally Brotli-compressed
//! per-function. At runtime the host assembles a micro wasm module
//! around each body on first call and lets its active elem segment
//! overwrite the corresponding shared-table slot.
//!
//! # File layout (little-endian throughout)
//!
//! ```text
//! off  size  field
//! ---  ----  ------------------------------------------------------------
//!   0     4  magic              b"WSAR"
//!   4     4  version            = 1
//!   8     4  flags              bit 0 = per-function brotli
//!  12     4  table_size         final shared table size (primary also grows to this)
//!  16     4  entry_count        number of archived functions
//!  20     4  type_section_len   raw Type section payload length (no id/size prefix)
//!  24     4  import_section_len raw Import section payload length
//!  28     4  import_func_count  number of *function* imports (for elem baseFuncIdx)
//!  32     4  compact_types_len  length of the compact type-signatures blob
//!  36     4  batch_size         entries per batch (0 = no batching)
//!  40     8  reserved           zero
//!  48  var   raw Type section bytes
//!     var   raw Import section bytes
//!     var   compact type signatures  (see below)
//!  ...   20*N  index table, each entry:
//!              u32 table_index
//!              u32 type_index        (into the verbatim Type section)
//!              u32 body_offset       (into the Body blob)
//!              u32 body_uncompressed_size
//!              u32 body_stored_size  (== uncompressed_size when flags.brotli == 0)
//!  ...   var   Body blob: concatenated (raw or per-function brotli) bodies
//! ```
//!
//! # Compact type signatures
//!
//! One entry per distinct type index actually referenced by any archived
//! function (in ascending type-index order). Each entry:
//!
//! ```text
//!   u32 type_index          (as used by archive entries' `type_index`)
//!   u8  param_count
//!   u8[param_count] params  (wasm valtype bytes: 0x7F=i32, 0x7E=i64, 0x7D=f32, 0x7C=f64)
//!   u8  result_count
//!   u8[result_count] results
//! ```
//!
//! The runtime needs this to build trampoline modules (it groups entries
//! by `type_index`, so for each group it must know the actual signature
//! shape). The verbatim Type section on its own is not enough: you would
//! have to implement a wasm-type-section parser in TypeScript just to
//! extract a `(params, results)` pair per type.

use anyhow::{bail, Context, Result};

pub const ARCHIVE_MAGIC: &[u8; 4] = b"WSAR";
pub const ARCHIVE_VERSION: u32 = 1;

/// Header flag bits.
pub mod flags {
    /// Each body in the Body blob is independently Brotli-compressed.
    pub const BROTLI_PER_FUNCTION: u32 = 1 << 0;
}

/// Fixed-size header preceding the variable-length sections.
pub const HEADER_SIZE: usize = 48;
/// Fixed-size index table entry.
pub const INDEX_ENTRY_SIZE: usize = 20;

/// One archive entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveEntry {
    pub table_index: u32,
    pub type_index: u32,
    pub body_offset: u32,
    pub body_uncompressed_size: u32,
    pub body_stored_size: u32,
}

/// Compact type signature for a single function type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactTypeSig {
    pub type_index: u32,
    pub params: Vec<u8>,
    pub results: Vec<u8>,
}

/// Everything needed to build — or everything produced by reading — an
/// archive file. Byte-oriented; no walrus / wasmparser types leak here.
#[derive(Debug, Clone)]
pub struct Archive {
    pub version: u32,
    pub flags: u32,
    pub table_size: u32,
    pub batch_size: u32,
    /// Raw Type section *payload* (no section-id / size prefix). Verbatim
    /// from the archive-ready secondary module, so all `type N` references
    /// inside function bodies stay valid inside a micro module that
    /// re-uses this as its own Type section.
    pub type_section: Vec<u8>,
    /// Raw Import section payload. Same verbatim story.
    pub import_section: Vec<u8>,
    /// Number of function imports inside `import_section`. The runtime
    /// needs this because a micro-module declares exactly one local
    /// function whose local funcidx is `import_func_count` (imports come
    /// first in the funcidx space).
    pub import_func_count: u32,
    pub compact_types: Vec<CompactTypeSig>,
    pub entries: Vec<ArchiveEntry>,
    pub body_blob: Vec<u8>,
}

impl Archive {
    /// Serialize to the on-disk layout documented at the top of this module.
    pub fn to_bytes(&self) -> Vec<u8> {
        let compact_types_blob = encode_compact_types(&self.compact_types);

        let mut out = Vec::with_capacity(
            HEADER_SIZE
                + self.type_section.len()
                + self.import_section.len()
                + compact_types_blob.len()
                + self.entries.len() * INDEX_ENTRY_SIZE
                + self.body_blob.len(),
        );

        out.extend_from_slice(ARCHIVE_MAGIC);
        write_u32(&mut out, self.version);
        write_u32(&mut out, self.flags);
        write_u32(&mut out, self.table_size);
        write_u32(&mut out, self.entries.len() as u32);
        write_u32(&mut out, self.type_section.len() as u32);
        write_u32(&mut out, self.import_section.len() as u32);
        write_u32(&mut out, self.import_func_count);
        write_u32(&mut out, compact_types_blob.len() as u32);
        write_u32(&mut out, self.batch_size);
        // 8 reserved bytes
        out.extend_from_slice(&[0u8; 8]);
        debug_assert_eq!(out.len(), HEADER_SIZE);

        out.extend_from_slice(&self.type_section);
        out.extend_from_slice(&self.import_section);
        out.extend_from_slice(&compact_types_blob);

        for e in &self.entries {
            write_u32(&mut out, e.table_index);
            write_u32(&mut out, e.type_index);
            write_u32(&mut out, e.body_offset);
            write_u32(&mut out, e.body_uncompressed_size);
            write_u32(&mut out, e.body_stored_size);
        }

        out.extend_from_slice(&self.body_blob);
        out
    }

    /// Parse the on-disk layout back into an `Archive`. Used by the
    /// Rust-side tests and by any host that wants to validate a built
    /// archive without going through JS.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < HEADER_SIZE {
            bail!("archive too short: {} bytes, need at least {}", bytes.len(), HEADER_SIZE);
        }
        if &bytes[0..4] != ARCHIVE_MAGIC {
            bail!(
                "bad archive magic: {:02x?} (expected {:02x?})",
                &bytes[0..4],
                ARCHIVE_MAGIC
            );
        }
        let version = read_u32(bytes, 4)?;
        if version != ARCHIVE_VERSION {
            bail!("unsupported archive version {version}, this build speaks {ARCHIVE_VERSION}");
        }
        let flags = read_u32(bytes, 8)?;
        let table_size = read_u32(bytes, 12)?;
        let entry_count = read_u32(bytes, 16)? as usize;
        let type_section_len = read_u32(bytes, 20)? as usize;
        let import_section_len = read_u32(bytes, 24)? as usize;
        let import_func_count = read_u32(bytes, 28)?;
        let compact_types_len = read_u32(bytes, 32)? as usize;
        let batch_size = read_u32(bytes, 36)?;

        let mut off = HEADER_SIZE;
        let type_section = slice_at(bytes, off, type_section_len, "type_section")?.to_vec();
        off += type_section_len;
        let import_section = slice_at(bytes, off, import_section_len, "import_section")?.to_vec();
        off += import_section_len;

        let compact_types_bytes = slice_at(bytes, off, compact_types_len, "compact_types")?;
        let compact_types = decode_compact_types(compact_types_bytes)?;
        off += compact_types_len;

        let mut entries = Vec::with_capacity(entry_count);
        for i in 0..entry_count {
            let base = off + i * INDEX_ENTRY_SIZE;
            let _ = slice_at(bytes, base, INDEX_ENTRY_SIZE, "index_table")?;
            entries.push(ArchiveEntry {
                table_index: read_u32(bytes, base)?,
                type_index: read_u32(bytes, base + 4)?,
                body_offset: read_u32(bytes, base + 8)?,
                body_uncompressed_size: read_u32(bytes, base + 12)?,
                body_stored_size: read_u32(bytes, base + 16)?,
            });
        }
        off += entry_count * INDEX_ENTRY_SIZE;

        let body_blob = bytes.get(off..).unwrap_or(&[]).to_vec();

        Ok(Archive {
            version,
            flags,
            table_size,
            batch_size,
            type_section,
            import_section,
            import_func_count,
            compact_types,
            entries,
            body_blob,
        })
    }

    /// Returns the raw body bytes for an entry, decompressing on the fly
    /// when the archive uses per-function Brotli. Small helper for tests
    /// and any tooling that wants to materialise one function at a time.
    pub fn read_body(&self, entry: &ArchiveEntry) -> Result<Vec<u8>> {
        let start = entry.body_offset as usize;
        let end = start
            .checked_add(entry.body_stored_size as usize)
            .context("body offset/size overflow")?;
        let slice = self
            .body_blob
            .get(start..end)
            .with_context(|| format!("body range {start}..{end} out of bounds"))?;
        if self.flags & flags::BROTLI_PER_FUNCTION != 0 {
            let mut out = Vec::with_capacity(entry.body_uncompressed_size as usize);
            brotli::BrotliDecompress(&mut std::io::Cursor::new(slice), &mut out)
                .context("brotli decompress function body")?;
            if out.len() != entry.body_uncompressed_size as usize {
                bail!(
                    "decompressed body size {} != declared {}",
                    out.len(),
                    entry.body_uncompressed_size
                );
            }
            Ok(out)
        } else {
            Ok(slice.to_vec())
        }
    }
}

fn encode_compact_types(types: &[CompactTypeSig]) -> Vec<u8> {
    let mut out = Vec::new();
    for t in types {
        write_u32(&mut out, t.type_index);
        out.push(t.params.len() as u8);
        out.extend_from_slice(&t.params);
        out.push(t.results.len() as u8);
        out.extend_from_slice(&t.results);
    }
    out
}

fn decode_compact_types(mut bytes: &[u8]) -> Result<Vec<CompactTypeSig>> {
    let mut out = Vec::new();
    while !bytes.is_empty() {
        if bytes.len() < 4 {
            bail!("compact types: trailing bytes {:?} ({}B)", bytes, bytes.len());
        }
        let type_index = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        bytes = &bytes[4..];
        let pc = *bytes.first().context("compact types: missing param_count")? as usize;
        bytes = &bytes[1..];
        if bytes.len() < pc {
            bail!("compact types: truncated param list");
        }
        let params = bytes[..pc].to_vec();
        bytes = &bytes[pc..];
        let rc = *bytes.first().context("compact types: missing result_count")? as usize;
        bytes = &bytes[1..];
        if bytes.len() < rc {
            bail!("compact types: truncated result list");
        }
        let results = bytes[..rc].to_vec();
        bytes = &bytes[rc..];
        out.push(CompactTypeSig {
            type_index,
            params,
            results,
        });
    }
    Ok(out)
}

fn write_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn read_u32(bytes: &[u8], off: usize) -> Result<u32> {
    let s = slice_at(bytes, off, 4, "u32")?;
    Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn slice_at<'a>(bytes: &'a [u8], off: usize, len: usize, what: &str) -> Result<&'a [u8]> {
    bytes
        .get(off..off + len)
        .with_context(|| format!("{what} out of bounds: off={off} len={len} total={}", bytes.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_archive(flags: u32, bodies: &[(u32, u32, &[u8], &[u8])]) -> Archive {
        let mut entries = Vec::new();
        let mut body_blob = Vec::new();
        for (tidx, ty, uncompressed, stored) in bodies {
            entries.push(ArchiveEntry {
                table_index: *tidx,
                type_index: *ty,
                body_offset: body_blob.len() as u32,
                body_uncompressed_size: uncompressed.len() as u32,
                body_stored_size: stored.len() as u32,
            });
            body_blob.extend_from_slice(stored);
        }
        Archive {
            version: ARCHIVE_VERSION,
            flags,
            table_size: 64,
            batch_size: 0,
            type_section: vec![0xAA, 0xBB],
            import_section: vec![0xCC, 0xDD, 0xEE],
            import_func_count: 3,
            compact_types: vec![
                CompactTypeSig {
                    type_index: 5,
                    params: vec![0x7F, 0x7F],
                    results: vec![0x7F],
                },
                CompactTypeSig {
                    type_index: 9,
                    params: vec![],
                    results: vec![],
                },
            ],
            entries,
            body_blob,
        }
    }

    #[test]
    fn roundtrip_uncompressed() {
        let b1 = b"\x00\x0b".to_vec(); // fake body 1
        let b2 = b"\x01\x20\x00\x0b".to_vec();
        let arch = mk_archive(0, &[(10, 5, &b1, &b1), (11, 9, &b2, &b2)]);
        let bytes = arch.to_bytes();
        let back = Archive::from_bytes(&bytes).unwrap();
        assert_eq!(back.entries, arch.entries);
        assert_eq!(back.compact_types, arch.compact_types);
        assert_eq!(back.type_section, arch.type_section);
        assert_eq!(back.import_section, arch.import_section);
        assert_eq!(back.import_func_count, 3);
        assert_eq!(back.table_size, 64);
        assert_eq!(back.flags, 0);
        assert_eq!(back.read_body(&back.entries[0]).unwrap(), b1);
        assert_eq!(back.read_body(&back.entries[1]).unwrap(), b2);
    }

    #[test]
    fn roundtrip_compressed() {
        // Fabricate a "compressed" body by round-tripping through brotli.
        let raw = b"function body bytes that definitely compress".to_vec();
        let mut compressed = Vec::new();
        brotli::BrotliCompress(
            &mut std::io::Cursor::new(&raw),
            &mut compressed,
            &brotli::enc::BrotliEncoderParams::default(),
        )
        .unwrap();
        let arch = mk_archive(flags::BROTLI_PER_FUNCTION, &[(42, 5, &raw, &compressed)]);
        let bytes = arch.to_bytes();
        let back = Archive::from_bytes(&bytes).unwrap();
        assert_eq!(back.flags, flags::BROTLI_PER_FUNCTION);
        assert_eq!(back.read_body(&back.entries[0]).unwrap(), raw);
    }

    #[test]
    fn bad_magic_rejected() {
        let mut bytes = mk_archive(0, &[]).to_bytes();
        bytes[0] = b'X';
        assert!(Archive::from_bytes(&bytes).is_err());
    }

    #[test]
    fn version_bump_rejected() {
        let mut bytes = mk_archive(0, &[]).to_bytes();
        bytes[4] = 99;
        assert!(Archive::from_bytes(&bytes).is_err());
    }
}
