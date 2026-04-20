/**
 * Shape of `split-manifest.json` emitted by `wasm-split split`. Keep this
 * in sync with `wasm_split::splitter::Manifest` on the Rust side.
 */
export interface SplitManifest {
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
  /** JS-visible namespace primary uses to expose its shared instance state. */
  primary_namespace: string;
  /** JS-visible namespace for the wait trampoline machinery. */
  split_namespace: string;
  /** Name of the imported wait function (provided by the JS loader). */
  wait_function: string;
  /** Name of the i32 mutable global the stub writes the table-id into. */
  wait_global: string;
}
