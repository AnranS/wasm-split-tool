import type { SplitManifest } from './manifest.js';
import { IncompatiblePrimaryError, SecondaryNotReadyError } from './errors.js';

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

export interface WasmSplitLoaderOptions {
  /** Primary wasm: the eagerly-loaded module that boots immediately. */
  primary: WasmSource;
  /**
   * Secondary wasm: holds the cold function bodies. Accepts raw bytes, a
   * URL/Response, a pre-compiled `WebAssembly.Module`, a `Promise` of any of
   * those, or a thunk that returns one (see {@link DeferredWasmSource}).
   */
  secondary: DeferredWasmSource;
  /** Manifest produced by `wasm-split split`. Either an object or a URL/Response. */
  manifest: SplitManifest | WasmSource;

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
}

export class WasmSplitLoader {
  private readonly opts: Required<
    Pick<WasmSplitLoaderOptions, 'primary' | 'secondary' | 'manifest'>
  > &
    Omit<WasmSplitLoaderOptions, 'primary' | 'secondary' | 'manifest'>;

  constructor(opts: WasmSplitLoaderOptions) {
    this.opts = { ...opts };
  }

  async instantiate(): Promise<WasmSplitInstance> {
    const fetchFn = this.opts.fetch ?? globalThis.fetch.bind(globalThis);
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

    const loadSecondary = (): Promise<void> => {
      if (secondaryPromise) return secondaryPromise;
      secondaryPromise = (async () => {
        const secondaryImports = buildSecondaryImports(primary, manifest, waitGlobal);
        try {
          const resolved = await resolveDeferredSource(this.opts.secondary);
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
