/**
 * Thrown when a cold function's stub fires before the secondary module has
 * finished loading. In a browser this is the only failure mode that can't
 * be auto-recovered: WebAssembly calls are synchronous and we can't block
 * the main thread on an async fetch. Strategies:
 *
 * - `eager` — gate UI behind `await loader.secondaryReady` so cold paths
 *   are only reachable after the module is live.
 * - `lazy` — explicitly `await loader.loadSecondary()` at a safe moment
 *   (e.g. on route entry, idle callback).
 * - `on-demand` — this error still fires on the first hit, but that same
 *   hit kicks off the background load. Retry after `secondaryReady`.
 */
export class SecondaryNotReadyError extends Error {
  readonly tableId: number;
  constructor(tableId: number) {
    super(
      `wasm-split: cold function called via stub (table_id=${tableId}) ` +
        `but the secondary module hasn't loaded yet. ` +
        `Await loader.secondaryReady before invoking cold paths.`,
    );
    this.name = 'SecondaryNotReadyError';
    this.tableId = tableId;
  }
}

/**
 * Thrown when the primary module didn't expose the shared memory / table /
 * the expected globals — almost always a sign that the primary was built
 * with a different `wasm-split` version than the one this runtime expects.
 */
export class IncompatiblePrimaryError extends Error {
  constructor(detail: string) {
    super(`wasm-split: primary module is missing required exports — ${detail}`);
    this.name = 'IncompatiblePrimaryError';
  }
}
