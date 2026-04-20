/**
 * JS host glue for wasm modules instrumented by `wasm-split prepare`.
 *
 * The instrumented module imports two things from the
 * `wasm_split_prepare` namespace:
 *
 * - `report(fid: i32) -> ()` — called the first time each function runs
 *   (bitmap mode) or every time (every mode).
 * - `bitmap` — `WebAssembly.Memory`, holding a 1-bit-per-fid hit bitmap.
 *   Only required in bitmap mode; for every-mode you can drop it.
 *
 * `createPrepareClient` buffers the fids reported by the wasm and POSTs
 * them to a `wasm-split collect` server in batches as a binary
 * `Uint32Array`. Designed to be ~zero-config for a typical browser flow.
 */

export interface PrepareClientOptions {
  /** URL of the `wasm-split collect` server's `/report` endpoint. */
  endpoint?: string;
  /** Flush when this many fids are buffered. Default 4096 (= 16 KiB body). */
  flushBatchSize?: number;
  /** Periodic flush interval in ms. 0 disables periodic flushing. Default 1000. */
  flushIntervalMs?: number;
  /**
   * Pages of bitmap memory to allocate (1 page = 64 KiB, 1 bit per fid).
   * Read this from `prepare-manifest.json`'s `bitmap_pages`. Pass `0` to
   * use `every` mode (no bitmap import needed).
   */
  bitmapPages?: number;
  /** Override fetch (testing). */
  fetch?: typeof fetch;
  /** Called when a flush HTTP request fails. Default: console.warn. */
  onFlushError?: (err: unknown, dropped: number) => void;
}

export interface PrepareClient {
  /** Object you pass as `wasm_split_prepare` to `WebAssembly.instantiate`. */
  imports: {
    report: (fid: number) => void;
    /** Only present when `bitmapPages > 0`; otherwise `undefined`. */
    bitmap?: WebAssembly.Memory;
  };
  /** Force-flush whatever is buffered. Resolves once the POST settles. */
  flush(): Promise<void>;
  /** Stop periodic flushing and drop any pending data on the floor. */
  stop(): void;
  /** Number of unique fids the client has *seen* this session. */
  uniqueCount(): number;
}

export function createPrepareClient(opts: PrepareClientOptions = {}): PrepareClient {
  const endpoint = opts.endpoint ?? 'http://127.0.0.1:9876/report';
  const flushBatchSize = opts.flushBatchSize ?? 4096;
  const flushIntervalMs = opts.flushIntervalMs ?? 1000;
  const bitmapPages = opts.bitmapPages ?? 0;
  const fetchFn = opts.fetch ?? globalThis.fetch.bind(globalThis);
  const onFlushError =
    opts.onFlushError ??
    ((err: unknown, dropped: number) => {
      // eslint-disable-next-line no-console
      console.warn(
        `[wasm-split prepare] report POST failed; dropped ${dropped} fids`,
        err,
      );
    });

  let buffer: number[] = [];
  // Track unique fids seen so callers can show progress without polling
  // the collector. Cheap because bitmap mode dedups in-wasm anyway.
  const seen = new Set<number>();
  let stopped = false;
  let timer: ReturnType<typeof setTimeout> | null = null;
  // Serialize flushes so `Set-Cookie` / connection-reuse races don't
  // reorder batches on the wire.
  let flushChain: Promise<void> = Promise.resolve();

  function schedule(): void {
    if (stopped || timer || flushIntervalMs <= 0) return;
    timer = setTimeout(() => {
      timer = null;
      void flush();
    }, flushIntervalMs);
  }

  function flush(): Promise<void> {
    if (buffer.length === 0) return flushChain;
    const batch = new Uint32Array(buffer);
    buffer = [];
    flushChain = flushChain.then(async () => {
      try {
        await fetchFn(endpoint, {
          method: 'POST',
          headers: { 'content-type': 'application/octet-stream' },
          body: batch,
        });
      } catch (e) {
        onFlushError(e, batch.length);
      }
    });
    return flushChain;
  }

  const bitmap =
    bitmapPages > 0
      ? new WebAssembly.Memory({ initial: bitmapPages, maximum: bitmapPages })
      : undefined;

  const imports = {
    report(fid: number): void {
      // Coerce to u32 to normalize any sign-extended i32 from wasm.
      const v = fid >>> 0;
      seen.add(v);
      buffer.push(v);
      if (buffer.length >= flushBatchSize) {
        void flush();
      } else {
        schedule();
      }
    },
    ...(bitmap ? { bitmap } : {}),
  };

  return {
    imports,
    flush,
    stop(): void {
      stopped = true;
      if (timer) {
        clearTimeout(timer);
        timer = null;
      }
      buffer.length = 0;
    },
    uniqueCount(): number {
      return seen.size;
    },
  };
}
