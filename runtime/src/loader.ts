import { type SplitManifest, SPLIT_MANIFEST_SCHEMA_VERSION } from './manifest.js';
import {
  type ArchiveManifest,
  ARCHIVE_MANIFEST_SCHEMA_VERSION,
} from './archive-manifest.js';
import { IncompatiblePrimaryError, SecondaryNotReadyError } from './errors.js';
import {
  WasmArchiveLoader,
  type ArchiveHostBindings,
  type BrotliDecompressor,
  type FillTrampolinesReport,
  type WasmArchiveLoaderOptions,
} from './archive-loader.js';
import { type MicroModuleNaming, DEFAULT_NAMING } from './archive-micro-modules.js';

/** Anything that can be turned into a streaming response or raw bytes. */
export type WasmSource = string | URL | Response | Promise<Response> | ArrayBuffer | Uint8Array;

/**
 * Input for the secondary module. On top of the eager {@link WasmSource}
 * values, the loader also accepts:
 *
 * - a pre-compiled `WebAssembly.Module` (e.g. from
 *   `WebAssembly.compileStreaming` run at app boot / idle time),
 * - an in-flight `Promise` that resolves to bytes / a `Response` / a `Module`,
 * - a zero-arg thunk that returns any of the above — only invoked the first
 *   time `loadSecondary()` runs, which pairs naturally with
 *   `strategy: 'on-demand'`.
 *
 * This lets the host's own preloading pipeline (route-based prefetch, idle
 * callbacks, CDN hints, service workers) feed the loader whatever shape it
 * already has — no double-fetching.
 */
export type DeferredWasmSource =
  | WasmSource
  | WebAssembly.Module
  | Promise<WasmSource | WebAssembly.Module>
  | (() =>
      | WasmSource
      | WebAssembly.Module
      | Promise<WasmSource | WebAssembly.Module>);

/**
 * Archive-mode configuration for {@link WasmSplitLoader}. When set (and
 * {@link WasmSplitLoaderOptions.secondary} / `.manifest` are omitted), the
 * loader switches to the wasmcode2-style per-function on-demand
 * compilation path:
 *
 * 1. Instantiate primary using just the `waitTableId` i32 mutable global
 *    (archive-mode primary does NOT import `wait`).
 * 2. Parse the binary archive, fill the shared table with
 *    hand-built trampoline modules (one `WebAssembly.Instance` per
 *    unique cold type signature).
 * 3. On first cold call, the primary stub sets `waitTableId = slot`
 *    and `call_indirect`-s into the trampoline. The trampoline's
 *    `call $wait` fires JS, which looks up `waitTableId.value` and
 *    injects the real body synchronously via
 *    {@link WasmArchiveLoader.injectByTableIndexSync}.
 *
 * Unlike traditional split mode, cold-first calls *do not throw*: the
 * injection is synchronous, so the very same wasm call that triggered
 * `wait` re-dispatches through the newly installed body on return.
 */
export interface ArchiveModeOptions {
  /** The `func_archive.bin` bytes / URL / Response. */
  source: WasmSource;
  /**
   * Parsed archive manifest. The loader only accepts a plain object —
   * fetching / decoding the JSON is the host's job. This keeps the
   * constructor fail-fast (we can validate the manifest before anything
   * async happens) and side-steps the "URL + Response + object"
   * ambiguity the old API used to have.
   */
  manifest: ArchiveManifest;
  /**
   * Optional batch-size override. Defaults to the value baked into the
   * archive header at build time (see `wasm-split archive --batch-size`).
   */
  batchSize?: number;
  /**
   * Name overrides for trampoline / body micro-module imports. Default
   * matches the Rust-side constants in {@link DEFAULT_NAMING}.
   */
  naming?: MicroModuleNaming;
  /**
   * Brotli decompressor. Only needed when the archive was built with
   * `per_function_brotli = true` (the Rust-side default). The trampoline
   * -> JS path is synchronous, so on-device bodies *must* come from a
   * synchronous decoder — pass one here (e.g. a wasm-compiled brotli
   * polyfill) if you can't rely on `DecompressionStream` (which is
   * async and only works from `injectByTableIndex`, not the sync inject
   * path the trampoline uses).
   */
  decompressBrotli?: BrotliDecompressor;
  /**
   * Whether to pre-fill every cold slot with a trampoline at boot.
   *
   * - `'eager'` (default) — synchronously inside `instantiate()`,
   *   preserving the same invariant as split mode: every cold slot is
   *   call-ready before `instantiate()` resolves.
   * - `'incremental'` — post-instantiate, yielding to the event loop
   *   between each unique-type group. Useful on low-end iOS WebViews
   *   where compiling ~100 trampolines in one shot can blow a frame
   *   budget. Cold calls that hit a not-yet-filled slot before the
   *   fill finishes throw {@link SecondaryNotReadyError}.
   * - `'manual'` — don't auto-fill; the caller must drive the
   *   `archive.fillTableWithTrampolines()` or
   *   `archive.injectByTableIndex()` API themselves.
   */
  trampolineFill?: 'eager' | 'incremental' | 'manual';
  /**
   * Optional body-module imports. Needed when the archive's embedded
   * Import section references host symbols (e.g. `env.*` for
   * emscripten / Unity). Defaults to the minimum
   * (`{ primary: { table }, wasm_split: { waitTableId, wait (no-op) } }`).
   */
  bodyImports?: WebAssembly.Imports;
}

/**
 * Typed event handed to the {@link WasmSplitLoaderOptions.onColdHit} hook.
 * A discriminated union so telemetry code can stay honest about which
 * mode it's in without resorting to feature-detection on side-effects.
 */
export type ColdHitEvent =
  | {
      mode: 'split';
      /** Shared-table slot the cold stub was firing for. */
      tableId: number;
      /** True iff the secondary module was already live. */
      secondaryReady: boolean;
    }
  | {
      mode: 'archive';
      /** Shared-table slot the trampoline was firing for. */
      tableId: number;
      /**
       * True iff the initial trampoline fill has completed. False only
       * happens when `trampolineFill: 'incremental'` and the user wired
       * a manual fast-path into a slot we haven't touched yet — a
       * somewhat contrived case, but the flag is cheap.
       */
      trampolinesReady: boolean;
    };

export interface WasmSplitLoaderOptions<
  TExports extends WebAssembly.Exports = WebAssembly.Exports,
> {
  /** Primary wasm: the eagerly-loaded module that boots immediately. */
  primary: WasmSource;
  /**
   * Secondary wasm: holds the cold function bodies. Accepts raw bytes, a
   * URL/Response, a pre-compiled `WebAssembly.Module`, a `Promise` of any of
   * those, or a thunk that returns one (see {@link DeferredWasmSource}).
   *
   * Leave unset when using {@link archive}.
   */
  secondary?: DeferredWasmSource;
  /**
   * Manifest produced by `wasm-split split`. Either an object or a URL /
   * Response / bytes. Plain-object is preferred; URL / Response forms
   * exist only so a host can feed us a `fetch()` result directly.
   *
   * Leave unset when using {@link archive}.
   */
  manifest?: SplitManifest | WasmSource;
  /**
   * Archive-mode configuration. Mutually exclusive with
   * {@link secondary} + {@link manifest}.
   */
  archive?: ArchiveModeOptions;

  /**
   * When to fetch + instantiate the secondary module (split mode only).
   *
   * - `eager` (default) — start as soon as primary finishes, in parallel with
   *   user code. Cold paths become callable the moment `secondaryReady`
   *   resolves. Best for flows where you can gate UI on a ready signal.
   *
   * - `lazy` — do nothing until the caller explicitly invokes
   *   `loadSecondary()`. Cold-path calls before that will throw
   *   `SecondaryNotReadyError`. Best when the host already has its own
   *   preload pipeline and wants total control.
   *
   * - `on-demand` — don't fetch upfront; the *first* cold-path stub to fire
   *   auto-kicks `loadSecondary()` in the background. The offending call
   *   still throws `SecondaryNotReadyError` (wasm is synchronous — JS can't
   *   block it on an async fetch), but subsequent calls after
   *   `secondaryReady` resolves will succeed. Pair with a `secondary` thunk
   *   if you want the fetch to be fully deferred.
   */
  strategy?: 'eager' | 'lazy' | 'on-demand';

  /** Imports passed through to primary (e.g. `{ env: { ... } }`). */
  imports?: WebAssembly.Imports;

  /**
   * Override fetch (used by the Node-side test harness; in the browser the
   * default is `globalThis.fetch`). The signature matches the global fetch.
   */
  fetch?: typeof fetch;

  /**
   * Hook called every time a cold-path stub fires. Useful for telemetry —
   * e.g. record which slot triggered the wait so you can warn about
   * unexpected cold paths in production. The event is a discriminated
   * union over `mode`; in archive mode you additionally know whether the
   * trampoline fill has finished.
   */
  onColdHit?: (event: ColdHitEvent) => void;

  /**
   * Phantom type parameter: lets callers say
   * `new WasmSplitLoader<MyExports>({...})` once, and the
   * `instance.exports` on the result inherits the type. No runtime
   * effect — the loader doesn't inspect exports shape.
   */
  _exportsHint?: TExports;
}

/** Fields common to both {@link SplitModeInstance} and {@link ArchiveModeInstance}. */
interface BaseInstance<TExports extends WebAssembly.Exports> {
  /** Primary's `WebAssembly.Instance`. */
  instance: WebAssembly.Instance;
  /** Convenience handle for `instance.exports`, typed as `TExports`. */
  exports: TExports;
  /**
   * Resolves once every cold slot is call-ready — secondary instantiation
   * in split mode, or the initial trampoline fill in archive mode.
   */
  secondaryReady: Promise<void>;
  /** True when `secondaryReady` has resolved. Cheap to poll. */
  isSecondaryReady(): boolean;
  /**
   * Idempotent. In split mode: triggers (or returns the in-flight)
   * secondary load. In archive mode: resolves when the initial
   * trampoline fill has finished (no-op if `trampolineFill: 'eager'`).
   */
  loadSecondary(): Promise<void>;
}

export interface SplitModeInstance<
  TExports extends WebAssembly.Exports = WebAssembly.Exports,
> extends BaseInstance<TExports> {
  mode: 'split';
}

export interface ArchiveModeInstance<
  TExports extends WebAssembly.Exports = WebAssembly.Exports,
> extends BaseInstance<TExports> {
  mode: 'archive';
  /**
   * The underlying {@link WasmArchiveLoader}. Drives
   * `injectByTableIndex()` / `evictByTableIndex()` and fine-grained
   * fill control from prefetch / memory-pressure handlers.
   */
  archive: WasmArchiveLoader;
  /**
   * Report from the initial trampoline fill. `undefined` when
   * `trampolineFill: 'manual'`.
   */
  archiveFillReport: FillTrampolinesReport | undefined;
}

/**
 * Return type of {@link WasmSplitLoader.instantiate}. A discriminated
 * union — narrow on `mode` to safely access archive-only fields:
 *
 * ```ts
 * const inst = await loader.instantiate();
 * if (inst.mode === 'archive') {
 *   inst.archive.evictByTableIndex(42);
 * }
 * ```
 */
export type WasmSplitInstance<
  TExports extends WebAssembly.Exports = WebAssembly.Exports,
> = SplitModeInstance<TExports> | ArchiveModeInstance<TExports>;

export class WasmSplitLoader<
  TExports extends WebAssembly.Exports = WebAssembly.Exports,
> {
  private readonly opts: WasmSplitLoaderOptions<TExports>;

  constructor(opts: WasmSplitLoaderOptions<TExports>) {
    validateOptions(opts);
    this.opts = { ...opts };
  }

  async instantiate(): Promise<WasmSplitInstance<TExports>> {
    const fetchFn = this.opts.fetch ?? globalThis.fetch.bind(globalThis);

    if (this.opts.archive) {
      return instantiateArchive<TExports>(
        this.opts as WasmSplitLoaderOptions<TExports> & { archive: ArchiveModeOptions },
        fetchFn,
      );
    }

    // Split mode. Guaranteed by the constructor to have both of these.
    const manifest = await resolveManifest(this.opts.manifest!, fetchFn);
    assertSchemaVersion(
      manifest.schema_version,
      SPLIT_MANIFEST_SCHEMA_VERSION,
      'split-manifest.json',
    );

    const waitGlobal = new WebAssembly.Global({ value: 'i32', mutable: true }, 0);

    const strategy = this.opts.strategy ?? 'eager';
    let secondaryLoaded = false;
    let secondaryPromise: Promise<void> | null = null;
    let resolveReady!: () => void;
    let rejectReady!: (e: Error) => void;
    const secondaryReady = new Promise<void>((res, rej) => {
      resolveReady = res;
      rejectReady = rej;
    });

    const onColdHit = this.opts.onColdHit;
    const trampolineImports: WebAssembly.Imports = mergeImports(this.opts.imports, {
      [DEFAULT_NAMING.splitNamespace]: {
        [DEFAULT_NAMING.waitGlobal]: waitGlobal,
        [DEFAULT_NAMING.waitFunction]: () => {
          const tid = waitGlobal.value as number;
          onColdHit?.({ mode: 'split', tableId: tid, secondaryReady: secondaryLoaded });
          if (secondaryLoaded) {
            // Secondary already overwrote the table slot — the stub will
            // now dispatch through `call_indirect` to the real impl.
            return;
          }
          if (strategy === 'on-demand') {
            // Kick the load in the background; the current call still
            // has to fail (wasm is synchronous), but any caller awaiting
            // `secondaryReady` will unblock once this resolves.
            void loadSecondary().catch(() => {
              /* error surfaced via secondaryReady */
            });
          }
          throw new SecondaryNotReadyError(tid);
        },
      },
    });

    const primaryInst = await instantiateWasm(this.opts.primary, trampolineImports, fetchFn);
    const primary = primaryInst.instance;

    const secondarySource = this.opts.secondary!;
    const loadSecondary = (): Promise<void> => {
      if (secondaryPromise) return secondaryPromise;
      secondaryPromise = (async () => {
        const secondaryImports = buildSecondaryImports(primary, waitGlobal);
        try {
          const resolved = await resolveDeferredSource(secondarySource);
          await instantiateWasm(resolved, secondaryImports, fetchFn);
          secondaryLoaded = true;
          resolveReady();
        } catch (e) {
          const err = e instanceof Error ? e : new Error(String(e));
          rejectReady(err);
          throw err;
        }
      })();
      return secondaryPromise;
    };

    if (strategy === 'eager') {
      // Don't await — let it race with the user code that follows.
      // Errors are still surfaced via `secondaryReady`.
      void loadSecondary().catch(() => {
        /* swallowed — already piped into secondaryReady */
      });
    }

    const inst: SplitModeInstance<TExports> = {
      mode: 'split',
      instance: primary,
      exports: primary.exports as TExports,
      secondaryReady,
      isSecondaryReady: () => secondaryLoaded,
      loadSecondary,
    };
    return inst;
  }
}

// ---------------------------------------------------------------------------
// constructor-time validation (fail fast, before anything async runs)
// ---------------------------------------------------------------------------

function validateOptions(opts: WasmSplitLoaderOptions<WebAssembly.Exports>): void {
  if (!opts || typeof opts !== 'object') {
    throw new Error('wasm-split: constructor requires an options object');
  }
  if (!opts.primary) {
    throw new Error('wasm-split: options.primary is required');
  }
  const hasArchive = !!opts.archive;
  const hasSplit = !!opts.secondary || !!opts.manifest;
  if (!hasArchive && !hasSplit) {
    throw new Error(
      'wasm-split: pass either `archive` (archive mode) or both `secondary` + `manifest` (split mode)',
    );
  }
  if (hasArchive && hasSplit) {
    throw new Error(
      'wasm-split: archive mode is mutually exclusive with secondary/manifest — pick one',
    );
  }
  if (!hasArchive) {
    if (!opts.secondary) {
      throw new Error('wasm-split: split mode requires `secondary`');
    }
    if (!opts.manifest) {
      throw new Error('wasm-split: split mode requires `manifest`');
    }
  }
  if (hasArchive) {
    const a = opts.archive!;
    if (!a.source) {
      throw new Error('wasm-split: archive.source is required');
    }
    if (!a.manifest || typeof a.manifest !== 'object') {
      throw new Error(
        'wasm-split: archive.manifest must be a parsed ArchiveManifest object ' +
          '(fetch + JSON.parse it yourself before constructing the loader)',
      );
    }
    if ('schema_version' in a.manifest) {
      assertSchemaVersion(
        (a.manifest as ArchiveManifest).schema_version,
        ARCHIVE_MANIFEST_SCHEMA_VERSION,
        'archive-manifest.json',
      );
    }
    if (a.trampolineFill !== undefined) {
      const valid = new Set(['eager', 'incremental', 'manual']);
      if (!valid.has(a.trampolineFill)) {
        throw new Error(
          `wasm-split: archive.trampolineFill must be one of ${[...valid].join(' | ')}, got ${a.trampolineFill}`,
        );
      }
    }
    if (a.batchSize !== undefined && (!Number.isFinite(a.batchSize) || a.batchSize < 1)) {
      throw new Error('wasm-split: archive.batchSize must be a positive integer');
    }
  }
  if (opts.strategy !== undefined) {
    const valid = new Set(['eager', 'lazy', 'on-demand']);
    if (!valid.has(opts.strategy)) {
      throw new Error(
        `wasm-split: strategy must be one of ${[...valid].join(' | ')}, got ${opts.strategy}`,
      );
    }
  }
}

function assertSchemaVersion(
  found: number | undefined,
  expected: number,
  label: string,
): void {
  if (found === undefined) {
    // Legacy v1 manifest: treat as a soft warning the first time.
    // Every wasm-split release since the v2 cutover has emitted
    // `schema_version`, so missing means the manifest predates this
    // runtime. Surface it loudly — v1 loaders used namespace fields
    // from the manifest, v2 loaders don't.
    throw new IncompatiblePrimaryError(
      `wasm-split: ${label} has no schema_version field. ` +
        `This runtime expects v${expected}; regenerate the manifest with ` +
        `a matching wasm-split version.`,
    );
  }
  if (found !== expected) {
    throw new IncompatiblePrimaryError(
      `wasm-split: ${label} schema_version=${found}, runtime expects ${expected}. ` +
        `Upgrade either the wasm-split CLI or @wasm-split/runtime so they agree.`,
    );
  }
}

// ---------------------------------------------------------------------------
// archive-mode orchestration
// ---------------------------------------------------------------------------

async function instantiateArchive<TExports extends WebAssembly.Exports>(
  opts: WasmSplitLoaderOptions<TExports> & { archive: ArchiveModeOptions },
  fetchFn: typeof fetch,
): Promise<ArchiveModeInstance<TExports>> {
  const cfg = opts.archive;
  const manifest = cfg.manifest;
  assertSchemaVersion(
    manifest.schema_version,
    ARCHIVE_MANIFEST_SCHEMA_VERSION,
    'archive-manifest.json',
  );

  const archiveBytes = await resolveBytes(cfg.source, fetchFn);

  const waitGlobal = new WebAssembly.Global({ value: 'i32', mutable: true }, -1);

  // Archive-mode primary imports only the waitTableId global, never a
  // wait function. Namespace / global name come from the hardcoded
  // protocol (manifest no longer carries them in v2).
  const primaryImports = mergeImports(opts.imports, {
    [DEFAULT_NAMING.splitNamespace]: {
      [DEFAULT_NAMING.waitGlobal]: waitGlobal,
    },
  });

  const primaryInst = await instantiateWasm(opts.primary, primaryImports, fetchFn);
  const primary = primaryInst.instance;

  const memory = primary.exports['memory'];
  const table = primary.exports['table'];
  if (!(table instanceof WebAssembly.Table)) {
    throw new IncompatiblePrimaryError(
      'archive mode: expected `table` export of type WebAssembly.Table',
    );
  }

  const bindings: ArchiveHostBindings = { waitTableId: waitGlobal, table };

  // Body-module imports: either host-supplied (for emscripten / Unity
  // style archives) or the minimal default that just plumbs primary's
  // memory + every primary global through.
  const bodyImports =
    cfg.bodyImports ?? buildDefaultArchiveBodyImports(primary, waitGlobal);

  const loaderOpts: WasmArchiveLoaderOptions = {
    archive: archiveBytes,
    bindings,
    bodyImports,
    naming: cfg.naming ?? DEFAULT_NAMING,
  };
  if (cfg.decompressBrotli) loaderOpts.decompressBrotli = cfg.decompressBrotli;
  if (cfg.batchSize !== undefined) loaderOpts.batchSize = cfg.batchSize;
  const archiveLoader = new WasmArchiveLoader(loaderOpts);

  archiveLoader.parse();
  void memory; // retained for symmetry with split mode; bodies import via bodyImports

  const trampolineFill = cfg.trampolineFill ?? 'eager';
  let fillReport: FillTrampolinesReport | undefined;
  let trampolinesReady = false;
  let resolveReady!: () => void;
  let rejectReady!: (e: Error) => void;
  const secondaryReady = new Promise<void>((res, rej) => {
    resolveReady = res;
    rejectReady = rej;
  });

  const onColdHit = opts.onColdHit;
  const originalHandleWait = archiveLoader.handleWait.bind(archiveLoader);
  archiveLoader.handleWait = () => {
    const tid = waitGlobal.value as number;
    onColdHit?.({ mode: 'archive', tableId: tid, trampolinesReady });
    originalHandleWait();
  };

  if (trampolineFill === 'eager') {
    fillReport = await archiveLoader.fillTableWithTrampolines({ incremental: false });
    trampolinesReady = true;
    resolveReady();
  } else if (trampolineFill === 'incremental') {
    void (async () => {
      try {
        fillReport = await archiveLoader.fillTableWithTrampolines({ incremental: true });
        trampolinesReady = true;
        resolveReady();
      } catch (e) {
        rejectReady(e instanceof Error ? e : new Error(String(e)));
      }
    })();
  } else {
    // 'manual' — caller drives the fill themselves. `secondaryReady`
    // resolves immediately because there's no ready gate the host is
    // allowed to await against.
    trampolinesReady = true;
    resolveReady();
  }

  const result: ArchiveModeInstance<TExports> = {
    mode: 'archive',
    instance: primary,
    exports: primary.exports as TExports,
    secondaryReady,
    isSecondaryReady: () => trampolinesReady,
    loadSecondary: async () => {
      await secondaryReady;
    },
    archive: archiveLoader,
    archiveFillReport: fillReport,
  };
  // `archiveFillReport` is populated asynchronously for
  // `trampolineFill: 'incremental'`; expose the live value.
  Object.defineProperty(result, 'archiveFillReport', {
    get: () => fillReport,
    enumerable: true,
  });
  return result;
}

function buildDefaultArchiveBodyImports(
  primary: WebAssembly.Instance,
  waitGlobal: WebAssembly.Global,
): WebAssembly.Imports {
  const exports = primary.exports;
  const memory = exports['memory'];
  const table = exports['table'];

  const primaryNs: Record<string, WebAssembly.ImportValue> = {};
  if (memory instanceof WebAssembly.Memory) primaryNs['memory'] = memory;
  if (table instanceof WebAssembly.Table) primaryNs['table'] = table;
  for (const [name, value] of Object.entries(exports)) {
    if (value instanceof WebAssembly.Global) primaryNs[name] = value;
  }

  return {
    [DEFAULT_NAMING.primaryNamespace]: primaryNs,
    [DEFAULT_NAMING.splitNamespace]: {
      [DEFAULT_NAMING.waitGlobal]: waitGlobal,
      // Body modules generally don't need `wait` — they were built with
      // all cold-call sites rewritten to `global.set $waitTableId;
      // call_indirect`. A no-op keeps the linker happy on future
      // splitter versions that keep the import for symmetry.
      [DEFAULT_NAMING.waitFunction]: () => {},
    },
  };
}

async function resolveBytes(source: WasmSource, fetchFn: typeof fetch): Promise<Uint8Array> {
  if (source instanceof Uint8Array) return source;
  if (source instanceof ArrayBuffer) return new Uint8Array(source);
  const response: Response =
    source instanceof Response
      ? source
      : source instanceof Promise
        ? await source
        : await fetchFn(typeof source === 'string' ? source : source.toString());
  if (!response.ok) {
    throw new Error(
      `wasm-split: failed to load bytes (HTTP ${response.status} ${response.statusText})`,
    );
  }
  return new Uint8Array(await response.arrayBuffer());
}

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

function buildSecondaryImports(
  primary: WebAssembly.Instance,
  waitGlobal: WebAssembly.Global,
): WebAssembly.Imports {
  const exports = primary.exports;

  const memory = exports['memory'];
  const table = exports['table'];
  if (!(memory instanceof WebAssembly.Memory)) {
    throw new IncompatiblePrimaryError(
      'expected `memory` export of type WebAssembly.Memory',
    );
  }
  if (!(table instanceof WebAssembly.Table)) {
    throw new IncompatiblePrimaryError(
      'expected `table` export of type WebAssembly.Table',
    );
  }

  const primaryNs: Record<string, WebAssembly.ImportValue> = { memory, table };
  for (const [name, value] of Object.entries(exports)) {
    if (value instanceof WebAssembly.Global) primaryNs[name] = value;
  }

  return {
    [DEFAULT_NAMING.primaryNamespace]: primaryNs,
    [DEFAULT_NAMING.splitNamespace]: {
      [DEFAULT_NAMING.waitGlobal]: waitGlobal,
      // Once secondary has loaded, the primary's stub will only fire for
      // table slots that secondary's elem segments overwrote — and that
      // overwrite happened during instantiation. So `wait` from secondary's
      // POV is truly a no-op. We still register a stub in case a future
      // splitter version expects to import it for symmetry.
      [DEFAULT_NAMING.waitFunction]: () => {},
    },
  };
}

function mergeImports(
  base: WebAssembly.Imports | undefined,
  extra: WebAssembly.Imports,
): WebAssembly.Imports {
  const out: WebAssembly.Imports = { ...(base ?? {}) };
  for (const [ns, values] of Object.entries(extra)) {
    out[ns] = { ...(out[ns] ?? {}), ...values };
  }
  return out;
}

async function resolveManifest(
  source: SplitManifest | WasmSource,
  fetchFn: typeof fetch,
): Promise<SplitManifest> {
  // Already a parsed manifest object.
  if (
    typeof source === 'object' &&
    source !== null &&
    !(source instanceof Promise) &&
    !(source instanceof Response) &&
    !(source instanceof ArrayBuffer) &&
    !(source instanceof Uint8Array) &&
    !(source instanceof URL) &&
    'split_functions' in source
  ) {
    return source as SplitManifest;
  }
  if (source instanceof ArrayBuffer || source instanceof Uint8Array) {
    const bytes = source instanceof ArrayBuffer ? new Uint8Array(source) : source;
    return JSON.parse(new TextDecoder().decode(bytes)) as SplitManifest;
  }
  let response: Response;
  if (source instanceof Response) {
    response = source;
  } else if (source instanceof Promise) {
    response = await source;
  } else {
    response = await fetchFn(typeof source === 'string' ? source : source.toString());
  }
  if (!response.ok) {
    throw new Error(
      `wasm-split: failed to load manifest (HTTP ${response.status} ${response.statusText})`,
    );
  }
  return (await response.json()) as SplitManifest;
}

/**
 * Normalize a {@link DeferredWasmSource} to a concrete value that
 * {@link instantiateWasm} can consume. Thunks are invoked exactly here, so
 * `strategy: 'on-demand'` + a `() => fetch(...)` thunk really does delay
 * the network hit until first use.
 */
async function resolveDeferredSource(
  source: DeferredWasmSource,
): Promise<WasmSource | WebAssembly.Module> {
  const raw = typeof source === 'function' ? (source as () => unknown)() : source;
  return (await raw) as WasmSource | WebAssembly.Module;
}

async function instantiateWasm(
  source: WasmSource | WebAssembly.Module,
  imports: WebAssembly.Imports,
  fetchFn: typeof fetch,
): Promise<{ instance: WebAssembly.Instance }> {
  // Pre-compiled module: reuse the compile work, go straight to instantiate.
  if (source instanceof WebAssembly.Module) {
    const instance = await WebAssembly.instantiate(source, imports);
    return { instance };
  }
  if (source instanceof ArrayBuffer) {
    return WebAssembly.instantiate(source, imports);
  }
  if (source instanceof Uint8Array) {
    const buf = source.buffer.slice(
      source.byteOffset,
      source.byteOffset + source.byteLength,
    ) as ArrayBuffer;
    return WebAssembly.instantiate(buf, imports);
  }
  // Streaming where supported. Falls back to instantiate(arrayBuffer) when
  // the response's content-type isn't `application/wasm` — tests + dev
  // servers without proper MIME setup will hit this path.
  const responsePromise: Promise<Response> =
    source instanceof Response
      ? Promise.resolve(source)
      : source instanceof Promise
        ? source
        : fetchFn(typeof source === 'string' ? source : source.toString());

  if (typeof WebAssembly.instantiateStreaming === 'function') {
    try {
      return await WebAssembly.instantiateStreaming(responsePromise, imports);
    } catch (e) {
      // Fall through to the buffered path on `TypeError: Incorrect response MIME type`.
      if (!(e instanceof TypeError)) throw e;
    }
  }
  const response = await responsePromise;
  if (!response.ok) {
    throw new Error(
      `wasm-split: failed to fetch wasm (HTTP ${response.status} ${response.statusText})`,
    );
  }
  const bytes = await response.arrayBuffer();
  return WebAssembly.instantiate(bytes, imports);
}
