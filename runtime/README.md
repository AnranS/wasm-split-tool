# `@wasm-split/runtime`

**English** · [简体中文](./README.zh-CN.md)

Browser runtime for the [`wasm-split`](..) toolchain — the Rust CLI
that produces the primary / secondary `.wasm` pair this package
consumes lives in the parent directory of this package inside the
same repo.

`wasm-split` slices a single `.wasm` into a hot **primary** module that boots
immediately, and a cold **secondary** module that's fetched lazily and shares
memory / table / globals with primary. This package is the JS glue that wires
the two together: it serves the trampoline imports primary expects, fetches
secondary, and instantiates it against primary's instance.

## Install

```bash
npm install @wasm-split/runtime
```

ESM-first, ships CJS too. Browser-only (uses `WebAssembly.instantiateStreaming`,
`fetch`, etc.). Node 18+ also works for testing.

## Quick start

```ts
import { WasmSplitLoader } from '@wasm-split/runtime';

const loader = new WasmSplitLoader({
  primary:   '/dist/primary.wasm',
  secondary: '/dist/secondary.wasm',
  manifest:  '/dist/split-manifest.json',
  strategy: 'eager', // see "Loading strategies" below
  imports: {
    env: {
      // ...your existing env imports for the original wasm
    },
  },
});

const { exports, secondaryReady } = await loader.instantiate();

// Hot path is callable immediately.
exports.bootstrap();

// Gate cold UI on `secondaryReady` — calling cold paths before this throws
// `SecondaryNotReadyError`. (Browsers can't block sync wasm calls on async
// fetch, so this can't be auto-recovered.)
await secondaryReady;
exports.openPlayerInventory();
```

## Loading strategies

`strategy` controls **when** secondary is fetched + instantiated. All three
strategies share the same `secondaryReady` / `loadSecondary()` surface, so
you can switch between them without changing call sites.

| strategy | when secondary loads | cold call before ready |
| --- | --- | --- |
| `eager` (default) | in parallel with primary instantiation | throws `SecondaryNotReadyError` |
| `lazy` | only when you explicitly call `loadSecondary()` | throws `SecondaryNotReadyError` |
| `on-demand` | the first cold stub auto-kicks `loadSecondary()` in the background | throws `SecondaryNotReadyError` for the offending call; subsequent calls succeed after `await secondaryReady` |

### Using your own preload pipeline

The `secondary` option accepts more than a URL — anything "bytes-shaped" or
`WebAssembly.Module`-shaped works, including `Promise`s and thunks. That
way the host-side prefetch (route-based, idle-callback, `<link rel=prefetch>`,
service worker, etc.) can hand the loader whatever shape it already has
without re-fetching:

```ts
// 1. Host-driven preload — just hand the in-flight fetch to the loader.
const inflight = fetch('/dist/secondary.wasm');
new WasmSplitLoader({ /* ... */, secondary: inflight, strategy: 'eager' });

// 2. Pre-compiled at boot — skip compile on the critical path.
const secondaryModule = await WebAssembly.compileStreaming(
  fetch('/dist/secondary.wasm'),
);
new WasmSplitLoader({ /* ... */, secondary: secondaryModule });

// 3. Fully deferred — thunk is only invoked on the first cold hit.
new WasmSplitLoader({
  /* ... */,
  secondary: () => fetch('/dist/secondary.wasm'),
  strategy: 'on-demand',
});
```

## API

### `new WasmSplitLoader(options)`

| option | type | description |
|---|---|---|
| `primary`   | `WasmSource` (`string \| URL \| Response \| Promise<Response> \| ArrayBuffer \| Uint8Array`) | Primary wasm source. Always fetched eagerly. |
| `secondary` | `DeferredWasmSource` — any `WasmSource`, `WebAssembly.Module`, `Promise` of either, or a zero-arg thunk returning any of the above | Secondary wasm. Thunks are only invoked when the load actually happens, which pairs with `strategy: 'on-demand'`. |
| `manifest`  | `SplitManifest \| WasmSource` | Either the parsed `split-manifest.json` object or a URL/Response/bytes pointing at one. |
| `strategy`  | `'eager' \| 'lazy' \| 'on-demand'` | When to start fetching secondary. Default `'eager'`. See "Loading strategies" above. |
| `imports`   | `WebAssembly.Imports` | User imports passed through to primary. |
| `fetch`     | `typeof fetch` | Override fetch — used by the test harness. |
| `onColdHit` | `(tableId, ready) => void` | Telemetry hook fired on every stub entry. Useful for spotting cold paths that weren't supposed to ship cold, and for triggering an optional `loadSecondary()` yourself. |

### `loader.instantiate()` → `Promise<WasmSplitInstance>`

```ts
interface WasmSplitInstance {
  instance: WebAssembly.Instance;
  exports: WebAssembly.Exports;
  secondaryReady: Promise<void>;
  isSecondaryReady(): boolean;
  loadSecondary(): Promise<void>;
}
```

`loadSecondary()` is idempotent and returns the in-flight promise on
subsequent calls.

### Errors

- **`SecondaryNotReadyError`** — a cold function ran before secondary was
  loaded. Always `await secondaryReady` first.
- **`IncompatiblePrimaryError`** — the primary module is missing the
  expected `memory` / `table` exports. Almost always means the primary was
  built with a different `wasm-split` version than this runtime.

## Profile-time helper

When you instrument a wasm with `wasm-split prepare` (the profile-collection
mode), the instrumented module imports `wasm_split_prepare.report` and
optionally `wasm_split_prepare.bitmap`. This package ships a tiny helper:

```ts
import { createPrepareClient } from '@wasm-split/runtime/prepare';

const client = createPrepareClient({
  endpoint: 'http://127.0.0.1:9876/report', // wasm-split collect
  bitmapPages: 1, // from prepare-manifest.json
});

const { instance } = await WebAssembly.instantiate(wasmBytes, {
  env: { /* ... */ },
  wasm_split_prepare: client.imports,
});

// ...play through the hot path...
await client.flush();
```

## End-to-end workflow

```
            ┌──────────────────┐
            │ wasm-split       │
1. profile  │   prepare        │  emits instrumented.wasm + prepare-client.js
            └────────┬─────────┘
                     │
                     v
            ┌──────────────────┐
            │ runtime in       │  uses createPrepareClient -> POST /report
            │ browser session  │
            └────────┬─────────┘
                     │
                     v
            ┌──────────────────┐
            │ wasm-split       │  accumulates fids -> hot-funcidx.txt
2. collect  │   collect        │
            └────────┬─────────┘
                     │
                     v
            ┌──────────────────┐
            │ wasm-split       │  cold = local - hot
3. split    │   split          │  emits primary.wasm + secondary.wasm
            └────────┬─────────┘
                     │
                     v
            ┌──────────────────┐
            │ WasmSplitLoader  │
4. ship     │   in production  │
            └──────────────────┘
```

## Compatibility

- All evergreen browsers (Chrome / Edge / Firefox / Safari) with
  `WebAssembly.instantiateStreaming`.
- Node 18+ (for SSR / test). The runtime falls back to
  `WebAssembly.instantiate(arrayBuffer)` when streaming fails on Node-style
  responses.

## License

MIT.
