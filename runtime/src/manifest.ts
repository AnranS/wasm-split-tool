/**
 * Shape of `split-manifest.json` emitted by `wasm-split split`. Keep this
 * in sync with `wasm_split::splitter::Manifest` on the Rust side.
 *
 * Namespace / wait-function names are *not* in the manifest: they are
 * protocol constants (see `DEFAULT_NAMING` in `archive-micro-modules.ts`)
 * baked into both the Rust builder and the TS loader. Changing any of
 * them is a schema-breaking change — bump {@link SPLIT_MANIFEST_SCHEMA_VERSION}
 * and bump the crate version in lockstep.
 */
export interface SplitManifest {
  /** See {@link SPLIT_MANIFEST_SCHEMA_VERSION}. */
  schema_version: number;
  /** `wasm-split` CLI version that produced this manifest. Diagnostic only. */
  tool_version: string;
  primary: { size_bytes: number; function_count: number };
  secondary: { size_bytes: number; function_count: number };
  split_functions: Array<{
    label: string;
    name?: string;
    func_index: number;
    table_index: number;
  }>;
  /** Initial / maximum size of the shared function table. */
  table_size: number;
}

/**
 * Manifest schema version this runtime understands. Mirror of
 * `wasm_split::SCHEMA_VERSION`. Any loader should refuse a manifest
 * whose `schema_version` it doesn't know how to read.
 */
export const SPLIT_MANIFEST_SCHEMA_VERSION = 2;
