/**
 * `@wasm-split/runtime/internals` — the low-level wasm-encoding + archive
 * parsing primitives the main loader is built on. These are useful when
 * you want to construct your own trampoline / body modules, inspect an
 * archive, or build a custom loader without using {@link WasmSplitLoader}.
 *
 * Nothing here is part of the stable "I just want to load my split wasm"
 * public surface — treat this module as a library-author API, not an
 * app-developer API. Breaking changes here will happen without a major
 * version bump.
 */

export {
  parseArchive,
  ArchiveFlags,
  ARCHIVE_VERSION,
  ARCHIVE_MAGIC_BYTES,
} from './archive-format.js';
export type { Archive, ArchiveEntry, CompactTypeSig } from './archive-format.js';

export {
  buildBodyModule,
  buildTrampolineModule,
  DEFAULT_NAMING,
} from './archive-micro-modules.js';
export type { MicroModuleNaming, DecodedBody } from './archive-micro-modules.js';

export {
  SPLIT_MANIFEST_SCHEMA_VERSION,
} from './manifest.js';
export {
  ARCHIVE_MANIFEST_SCHEMA_VERSION,
} from './archive-manifest.js';
