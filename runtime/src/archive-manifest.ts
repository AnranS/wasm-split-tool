/**
 * Shape of `archive-manifest.json` emitted by `wasm-split archive`. Keep
 * this in lockstep with `wasm_split::splitter::ArchiveManifest`.
 *
 * The archive-mode manifest has the same "where did each cold function
 * go" section as the traditional split manifest, minus everything that
 * concerns the monolithic `secondary.wasm` (no `wait_function` field —
 * trampolines call `wait` from inside each micro-module, not from
 * primary).
 */
export interface ArchiveManifest {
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
  primary_namespace: string;
  split_namespace: string;
  wait_global: string;
  per_function_brotli: boolean;
  batch_size: number;
}
