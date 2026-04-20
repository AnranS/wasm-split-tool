import type { SplitManifest } from './manifest.js';
import type { ArchiveManifest } from './archive-manifest.js';
import { IncompatiblePrimaryError, SecondaryNotReadyError } from './errors.js';
import {
  WasmArchiveLoader,
  type ArchiveHostBindings,
  type BrotliDecompressor,
  type FillTrampolinesReport,
  type WasmArchiveLoaderOptions,
} from './archive-loader.js';
import type { MicroModuleNaming } from './archive-micro-modules.js';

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
  /** Archive manifest. Either an object or a URL/Response to JSON. */
  manifest: ArchiveManifest | WasmSource;
  /**
   * Optional batch-size override. Defaults to the value baked into the
   * archive header at build time (see `wasm-split archive --batch-size`).
   */
  batchSize?: number;
  /**
   * Name overrides for trampoline / body micro-module imports. Default
   * matches the Rust-side constants in
   * {@link DEFAULT_NAMING}.
   */
  naming?: MicroModuleNaming;
  /**
   * Brotli decompressor. Only needed when the archive was built with
   * `per_function_brotli = true` (the Rust-side default). The trampoline
   * -> JS path is synchronous, so on-device bodies *must* come from a
   * synchronous decoder — pass one here (e.g. a wasm-compiled brotli
   * polyfill) if you can't rely on `DecompressionStream` (which is
   * async).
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
   * - `'none'` — don't auto-fill; the caller must drive the
   *   `archive.fillTableWithTrampolines()` or
   *   `archive.injectByTableIndex()` API themselves.
   */
  fillStrategy?: 'eager' | 'incremental' | 'none';
  /**
   * Optional body-module imports. Needed when the archive's embedded
   * Import section references host symbols (e.g. `env.*` for
   * emscripten / Unity). Defaults to the minimum
   * (`{ [primary_namespace]: { table }, [split_namespace]: { ... } }`).
   *
   * If set, should be a fully-prepared import object with the same shape
   * a `secondary.wasm` instantiation used.
   */
  bodyImports?: WebAssembly.Imports;
}

export interface WasmSplitLoaderOptions {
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
   * Manifest produced by `wasm-split split`. Either an object or a URL/Response.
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
   * When to fetch + instantiate the secondary module.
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
   * unexpected cold paths in production.
   */
  onColdHit?: (tableId: number, secondaryReady: boolean) => void;
}

export interface WasmSplitInstance {
  /** Primary's `WebAssembly.Instance`. */
  instance: WebAssembly.Instance;
  /** Convenience handle for `instance.exports`. */
  exports: WebAssembly.Exports;
  /** Resolves once secondary has been instantiated and table slots overwritten. */
  secondaryReady: Promise<void>;
  /** True when `secondaryReady` has resolved. Cheap to poll from a render loop. */
  isSecondaryReady(): boolean;
  /**
   * Idempotent. Triggers (or returns the in-flight) secondary load. Safe to
   * call from user code, from the `onColdHit` hook, or both — all callers
   * get the same `Promise<void>`.
   */
  loadSecondary(): Promise<void>;
  /**
   * Archive mode only: the underlying {@link WasmArchiveLoader}. Lets
   * callers `injectByTableIndex()` or `evictByTableIndex()` arbitrary
   * cold slots (e.g. from an idle-callback prefetch, or a memory-pressure
   * handler). `undefined` in split mode.
   */
  archive?: WasmArchiveLoader;
  /**
   * Archive mode only: the report produced by the initial trampoline
   * fill. `undefined` in split mode.
   */
  archiveFillReport?: FillTrampolinesReport;
}

export class WasmSplitLoader {
  private readonly opts: WasmSplitLoaderOptions;

  constructor(opts: WasmSplitLoaderOptions) {
    this.opts = { ...opts };
  }

  async instantiate(): Promise<WasmSplitInstance> {
    const fetchFn = this.opts.fetch ?? globalThis.fetch.bind(globalThis);

    if (this.opts.archive) {
      if (this.opts.secondary || this.opts.manifest) {
        throw new Error(
          'wasm-split: archive mode is mutually exclusive with secondary/manifest',
        );
      }
      return instantiateArchive(this.opts as WasmSplitLoaderOptions & { archive: ArchiveModeOptions }, fetchFn);
    }
    if (!this.opts.secondary || !this.opts.manifest) {
      throw new Error(
        'wasm-split: split mode requires both `secondary` and `manifest` (or use `archive`)',
      );
    }

    const manifest = await resolveManifest(this.opts.manifest, fetchFn);

    const waitGlobal = new WebAssembly.Global(
      { value: 'i32', mutable: true },
      0,
    );

    const strategy = this.opts.strategy ?? 'eager';
    let secondaryLoaded = false;
    let secondaryPromise: Promise<void> | null = null;
    let resolveReady!: () => void;
    let rejectReady!: (e: Error) => void;
    const secondaryReady = new Promise<void>((res, rej) => {
      resolveReady = res;
      rejectReady = rej;
    });

    const trampolineImports: WebAssembly.Imports = mergeImports(this.opts.imports, {
      [manifest.split_namespace]: {
        [manifest.wait_global]: waitGlobal,
        [manifest.wait_function]: () => {
          const tid = waitGlobal.value as number;
          this.opts.onColdHit?.(tid, secondaryLoaded);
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

    const secondarySource = this.opts.secondary;
    const loadSecondary = (): Promise<void> => {
      if (secondaryPromise) return secondaryPromise;
      secondaryPromise = (async () => {
        const secondaryImports = buildSecondaryImports(primary, manifest, waitGlobal);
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

    return {
      instance: primary,
      exports: primary.exports,
      secondaryReady,
      isSecondaryReady: () => secondaryLoaded,
      loadSecondary,
    };
  }
}

// ---------------------------------------------------------------------------
// archive-mode orchestration
// ---------------------------------------------------------------------------

async function instantiateArchive(
  opts: WasmSplitLoaderOptions & { archive: ArchiveModeOptions },
  fetchFn: typeof fetch,
): Promise<WasmSplitInstance> {
  const cfg = opts.archive;
  const manifestPromise = resolveArchiveManifest(cfg.manifest, fetchFn);
  const archiveBytesPromise = resolveBytes(cfg.source, fetchFn);

  const [manifest, archiveBytes] = await Promise.all([
    manifestPromise,
    archiveBytesPromise,
  ]);

  const waitGlobal = new WebAssembly.Global(
    { value: 'i32', mutable: true },
    -1,
  );

  // Archive-mode primary imports only the waitTableId global, never a
  // wait function. If the user built the primary with a custom
  // namespace / name, honour the manifest.
  const primaryImports = mergeImports(opts.imports, {
    [manifest.split_namespace]: {
      [manifest.wait_global]: waitGlobal,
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
  const loaderOpts: WasmArchiveLoaderOptions = {
    archive: archiveBytes,
    bindings,
    naming: cfg.naming ?? {
      splitNamespace: manifest.split_namespace,
      primaryNamespace: manifest.primary_namespace,
      waitFunction: 'wait',
      waitGlobal: manifest.wait_global,
      tableName: 'table',
    },
  };
  if (cfg.decompressBrotli) loaderOpts.decompressBrotli = cfg.decompressBrotli;
  if (cfg.batchSize !== undefined) loaderOpts.batchSize = cfg.batchSize;
  const archiveLoader = new WasmArchiveLoader(loaderOpts);

  // Wire up default body imports that carry primary's memory + globals.
  // Hosts with env.* imports should override via `archive.bodyImports`.
  if (cfg.bodyImports) {
    archiveLoader.setBodyImports(cfg.bodyImports);
  } else {
    archiveLoader.setBodyImports(buildDefaultArchiveBodyImports(primary, manifest, waitGlobal));
  }

  archiveLoader.parse();
  void memory; // retained for symmetry with split mode; bodies import via bodyImports

  const fillStrategy = cfg.fillStrategy ?? 'eager';
  let fillReport: FillTrampolinesReport | undefined;
  let secondaryLoaded = false;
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
    onColdHit?.(tid, secondaryLoaded);
    originalHandleWait();
  };

  if (fillStrategy === 'eager') {
    fillReport = await archiveLoader.fillTableWithTrampolines({ incremental: false });
    secondaryLoaded = true;
    resolveReady();
  } else if (fillStrategy === 'incremental') {
    void (async () => {
      try {
        fillReport = await archiveLoader.fillTableWithTrampolines({ incremental: true });
        secondaryLoaded = true;
        resolveReady();
      } catch (e) {
        rejectReady(e instanceof Error ? e : new Error(String(e)));
      }
    })();
  } else {
    // 'none' — caller drives the fill themselves. Resolve immediately;
    // there is no ready gate in this mode.
    secondaryLoaded = true;
    resolveReady();
  }

  const result: WasmSplitInstance = {
    instance: primary,
    exports: primary.exports,
    secondaryReady,
    isSecondaryReady: () => secondaryLoaded,
    loadSecondary: async () => {
      await secondaryReady;
    },
    archive: archiveLoader,
  };
  Object.defineProperty(result, 'archiveFillReport', {
    get: () => fillReport,
    enumerable: true,
  });
  return result;
}

function buildDefaultArchiveBodyImports(
  primary: WebAssembly.Instance,
  manifest: ArchiveManifest,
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
    [manifest.primary_namespace]: primaryNs,
    [manifest.split_namespace]: {
      [manifest.wait_global]: waitGlobal,
      // Body modules generally don't need `wait` — they were built with
      // all cold-call sites rewritten to `global.set $waitTableId;
      // call_indirect`. If a future builder version keeps a `wait`
      // import in the archive's verbatim Import section for any reason,
      // this no-op keeps the linker happy.
      wait: () => {},
    },
  };
}

async function resolveArchiveManifest(
  source: ArchiveManifest | WasmSource,
  fetchFn: typeof fetch,
): Promise<ArchiveManifest> {
  if (
    typeof source === 'object' &&
    source !== null &&
    !(source instanceof Promise) &&
    !(source instanceof Response) &&
    !(source instanceof ArrayBuffer) &&
    !(source instanceof Uint8Array) &&
    !(source instanceof URL) &&
    'archive' in source
  ) {
    return source as ArchiveManifest;
  }
  if (source instanceof ArrayBuffer || source instanceof Uint8Array) {
    const bytes = source instanceof ArrayBuffer ? new Uint8Array(source) : source;
    return JSON.parse(new TextDecoder().decode(bytes)) as ArchiveManifest;
  }
  const response: Response =
    source instanceof Response
      ? source
      : source instanceof Promise
        ? await source
        : await fetchFn(typeof source === 'string' ? source : source.toString());
  if (!response.ok) {
    throw new Error(
      `wasm-split: failed to load archive manifest (HTTP ${response.status} ${response.statusText})`,
    );
  }
  return (await response.json()) as ArchiveManifest;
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
  manifest: SplitManifest,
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
  // Mirror every primary global export under the `primary` namespace.
  for (const [name, value] of Object.entries(exports)) {
    if (value instanceof WebAssembly.Global) {
      primaryNs[name] = value;
    }
  }

  return {
    [manifest.primary_namespace]: primaryNs,
    [manifest.split_namespace]: {
      [manifest.wait_global]: waitGlobal,
      // Once secondary has loaded, the primary's stub will only fire for
      // table slots that secondary's elem segments overwrote — and that
      // overwrite happened during instantiation. So `wait` from secondary's
      // POV is truly a no-op. We still register a stub in case a future
      // splitter version expects to import it for symmetry.
      [manifest.wait_function]: () => {},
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
  // ArrayBuffer / Uint8Array → assume JSON bytes.
  if (source instanceof ArrayBuffer || source instanceof Uint8Array) {
    const bytes = source instanceof ArrayBuffer ? new Uint8Array(source) : source;
    return JSON.parse(new TextDecoder().decode(bytes)) as SplitManifest;
  }
  // String / URL → fetch.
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
  // Direct bytes — go through `instantiate`.
  if (source instanceof ArrayBuffer) {
    return WebAssembly.instantiate(source, imports);
  }
  if (source instanceof Uint8Array) {
    // Slice into a fresh ArrayBuffer because `instantiate` requires one.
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
  const buf = await response.arrayBuffer();
  return WebAssembly.instantiate(buf, imports);
}
