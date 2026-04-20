/**
 * Shape of `archive-manifest.json` emitted by `wasm-split archive`. Keep
 * this in lockstep with `wasm_split::splitter::ArchiveManifest`.
 *
 * Like {@link SplitManifest}, namespace / wait-function names are protocol
 * constants rather than manifest fields.
 */
export interface ArchiveManifest {
  /** See {@link ARCHIVE_MANIFEST_SCHEMA_VERSION}. */
  schema_version: number;
  /** `wasm-split` CLI version that produced this manifest. */
  tool_version: string;
  primary: { size_bytes: number; function_count: number };
  archive: {
    size_bytes: number;
    function_count: number;
    raw_body_bytes: number;
    stored_body_bytes: number;
  };
  split_functions: Array<{
    label: string;
    name?: string;
    func_index: number;
    table_index: number;
  }>;
  table_size: number;
  per_function_brotli: boolean;
  /**
   * Entries per batch. Baked into the archive at build time. Guaranteed
   * to be `>= 1` for v2 archives; pre-v2 archives treated `0` as "no
   * batching" which is no longer supported.
   */
  batch_size: number;
}

/** Mirror of `wasm_split::SCHEMA_VERSION` for archive manifests. */
export const ARCHIVE_MANIFEST_SCHEMA_VERSION = 2;
