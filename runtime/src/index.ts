export { WasmSplitLoader } from './loader.js';
export type {
  WasmSplitLoaderOptions,
  WasmSplitInstance,
  SplitModeInstance,
  ArchiveModeInstance,
  ArchiveModeOptions,
  ColdHitEvent,
  WasmSource,
  DeferredWasmSource,
} from './loader.js';
export type { SplitManifest } from './manifest.js';
export type { ArchiveManifest } from './archive-manifest.js';
export { SecondaryNotReadyError, IncompatiblePrimaryError } from './errors.js';

// ---------------------------------------------------------------------------
// Archive mode: wasmcode2-style per-function on-demand compilation.
// ---------------------------------------------------------------------------

export { WasmArchiveLoader } from './archive-loader.js';
export type {
  WasmArchiveLoaderOptions,
  ArchiveHostBindings,
  ArchiveWaitHandler,
  BrotliDecompressor,
  FillTrampolinesReport,
} from './archive-loader.js';

// Low-level wasm-encoding / archive-parsing primitives live under
// `@wasm-split/runtime/internals`. See `./internals.ts`.
