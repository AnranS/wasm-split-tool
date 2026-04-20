export { WasmSplitLoader } from './loader.js';
export type {
  WasmSplitLoaderOptions,
  WasmSplitInstance,
  WasmSource,
  DeferredWasmSource,
} from './loader.js';
export type { SplitManifest } from './manifest.js';
export { SecondaryNotReadyError, IncompatiblePrimaryError } from './errors.js';

// ---------------------------------------------------------------------------
// Archive mode: wasmcode2-style per-function on-demand compilation.
// ---------------------------------------------------------------------------

export {
  WasmArchiveLoader,
} from './archive-loader.js';
export type {
  WasmArchiveLoaderOptions,
  ArchiveHostBindings,
  ArchiveWaitHandler,
  BrotliDecompressor,
  FillTrampolinesReport,
} from './archive-loader.js';
export {
  parseArchive,
  ArchiveFlags,
  ARCHIVE_VERSION,
  ARCHIVE_MAGIC_BYTES,
} from './archive-format.js';
export type {
  Archive,
  ArchiveEntry,
  CompactTypeSig,
} from './archive-format.js';
export {
  buildBodyModule,
  buildTrampolineModule,
  DEFAULT_NAMING,
} from './archive-micro-modules.js';
export type {
  MicroModuleNaming,
  DecodedBody,
} from './archive-micro-modules.js';
export type { ArchiveManifest } from './archive-manifest.js';
