/**
 * Pure-bytes parser for the `WSAR` binary archive format. Mirrors the
 * Rust `archive.rs` layout verbatim — if you bump either side's version
 * number, you must bump the other's too.
 *
 * This module only *parses*; decompressing function bodies and
 * assembling micro-modules live in `archive-loader.ts` /
 * `archive-micro-modules.ts` respectively. We keep them split because
 * the format can be unit-tested without spinning up any wasm
 * infrastructure at all.
 */

/** Bytes `WSAR` as a u32 tag (little-endian). Matches the Rust side. */
export const ARCHIVE_MAGIC_BYTES: readonly [number, number, number, number] = [
  0x57, 0x53, 0x41, 0x52,
];
export const ARCHIVE_VERSION = 1;
export const HEADER_SIZE = 48;
export const INDEX_ENTRY_SIZE = 20;

/** Header flag bits. */
export const ArchiveFlags = {
  /** Bodies in the Body blob are each independently Brotli-compressed. */
  BROTLI_PER_FUNCTION: 1 << 0,
} as const;

/**
 * One archive entry — a single cold function body. The body lives in
 * `Archive.bodyBlob[bodyOffset..bodyOffset+bodyStoredSize]`, raw or
 * Brotli-compressed depending on the archive's flags.
 */
export interface ArchiveEntry {
  tableIndex: number;
  typeIndex: number;
  bodyOffset: number;
  bodyUncompressedSize: number;
  bodyStoredSize: number;
}

/**
 * Compact type signature: one per *distinct* type index referenced by
 * any archive entry, in ascending type-index order. `params` /
 * `results` are raw wasm valtype bytes (0x7F = i32, 0x7E = i64, etc.).
 */
export interface CompactTypeSig {
  typeIndex: number;
  params: Uint8Array;
  results: Uint8Array;
}

export interface Archive {
  version: number;
  flags: number;
  tableSize: number;
  batchSize: number;
  /** Raw Type section payload (no id/size prefix) from the archive-ready secondary. */
  typeSection: Uint8Array;
  /** Raw Import section payload. */
  importSection: Uint8Array;
  /** Number of *function* imports inside `importSection`. Everything else (memory, table, globals) doesn't consume funcidxs. */
  importFuncCount: number;
  compactTypes: CompactTypeSig[];
  entries: ArchiveEntry[];
  bodyBlob: Uint8Array;
}

/**
 * Parse an archive buffer. Throws on malformed input; never partially
 * initialises — callers always see a complete, validated `Archive`.
 *
 * Fast path: runs in ~O(header + entries) time; does not touch body
 * bytes. Body decompression is deferred until `injectByTableIndex` needs
 * a given function.
 */
export function parseArchive(bytes: Uint8Array): Archive {
  if (bytes.length < HEADER_SIZE) {
    throw new Error(
      `wasm-split archive: too short: got ${bytes.length} bytes, need at least ${HEADER_SIZE}`,
    );
  }
  for (let i = 0; i < 4; i++) {
    if (bytes[i] !== ARCHIVE_MAGIC_BYTES[i]) {
      throw new Error(
        `wasm-split archive: bad magic ${hexBytes(bytes.subarray(0, 4))} (expected WSAR)`,
      );
    }
  }
  const dv = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  const version = dv.getUint32(4, true);
  if (version !== ARCHIVE_VERSION) {
    throw new Error(
      `wasm-split archive: version ${version} unsupported (this runtime speaks ${ARCHIVE_VERSION})`,
    );
  }
  const flags = dv.getUint32(8, true);
  const tableSize = dv.getUint32(12, true);
  const entryCount = dv.getUint32(16, true);
  const typeSectionLen = dv.getUint32(20, true);
  const importSectionLen = dv.getUint32(24, true);
  const importFuncCount = dv.getUint32(28, true);
  const compactTypesLen = dv.getUint32(32, true);
  const batchSize = dv.getUint32(36, true);

  let off = HEADER_SIZE;
  const typeSection = slice(bytes, off, typeSectionLen, 'typeSection');
  off += typeSectionLen;
  const importSection = slice(bytes, off, importSectionLen, 'importSection');
  off += importSectionLen;

  const compactTypes = decodeCompactTypes(
    slice(bytes, off, compactTypesLen, 'compactTypes'),
  );
  off += compactTypesLen;

  const entries: ArchiveEntry[] = new Array(entryCount);
  for (let i = 0; i < entryCount; i++) {
    const base = off + i * INDEX_ENTRY_SIZE;
    if (base + INDEX_ENTRY_SIZE > bytes.length) {
      throw new Error(
        `wasm-split archive: index table overflows at entry ${i} (buffer ${bytes.length}B)`,
      );
    }
    entries[i] = {
      tableIndex: dv.getUint32(base, true),
      typeIndex: dv.getUint32(base + 4, true),
      bodyOffset: dv.getUint32(base + 8, true),
      bodyUncompressedSize: dv.getUint32(base + 12, true),
      bodyStoredSize: dv.getUint32(base + 16, true),
    };
  }
  off += entryCount * INDEX_ENTRY_SIZE;

  const bodyBlob = bytes.subarray(off);

  return {
    version,
    flags,
    tableSize,
    batchSize,
    typeSection,
    importSection,
    importFuncCount,
    compactTypes,
    entries,
    bodyBlob,
  };
}

function decodeCompactTypes(bytes: Uint8Array): CompactTypeSig[] {
  const out: CompactTypeSig[] = [];
  const dv = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  let off = 0;
  while (off < bytes.length) {
    if (off + 4 > bytes.length) {
      throw new Error(
        `wasm-split archive: compact types: truncated type_index at offset ${off}`,
      );
    }
    const typeIndex = dv.getUint32(off, true);
    off += 4;
    const pc = readByte(bytes, off, 'param_count');
    off += 1;
    if (off + pc > bytes.length) {
      throw new Error(`wasm-split archive: compact types: truncated param list`);
    }
    const params = bytes.subarray(off, off + pc);
    off += pc;
    const rc = readByte(bytes, off, 'result_count');
    off += 1;
    if (off + rc > bytes.length) {
      throw new Error(`wasm-split archive: compact types: truncated result list`);
    }
    const results = bytes.subarray(off, off + rc);
    off += rc;
    out.push({ typeIndex, params, results });
  }
  return out;
}

function slice(bytes: Uint8Array, off: number, len: number, what: string): Uint8Array {
  if (off + len > bytes.length) {
    throw new Error(
      `wasm-split archive: ${what} out of bounds (off=${off}, len=${len}, total=${bytes.length})`,
    );
  }
  return bytes.subarray(off, off + len);
}

function readByte(bytes: Uint8Array, off: number, what: string): number {
  if (off >= bytes.length) {
    throw new Error(`wasm-split archive: ${what} out of bounds (off=${off})`);
  }
  return bytes[off] as number;
}

function hexBytes(bytes: Uint8Array): string {
  return Array.from(bytes, (b) => b.toString(16).padStart(2, '0')).join(' ');
}
