# wasm-split

> Split a big `.wasm` into an eager **primary** module and a lazily-loaded
> **secondary** module that share memory, table, and globals. Ship less
> wasm at boot, stream the rest in the background.

**English** · [简体中文](./README.zh-CN.md)

[![license: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](./LICENSE)
[![rust 1.85+](https://img.shields.io/badge/rust-1.85%2B%20%7C%20edition%202024-orange.svg)](./Cargo.toml)
[![tests](https://img.shields.io/badge/tests-16%20rust%20%2B%2027%20ts-brightgreen)](#testing)

This is a Rust re-implementation of the WebAssembly code-splitting trick
that ships inside [WeChat's mini-game](https://developers.weixin.qq.com/miniprogram/dev/framework/subpackages/)
engine and powers real Unity WebGL builds downloaded by hundreds of
millions of devices. The technique is generally useful though — anywhere
you have a large wasm module and a clear hot/cold boundary.

**Highlights**

- Byte-for-byte aligned with WeChat's shipped primary/secondary on the
  reference Unity build (51 MB input, ±0.2 % brotli size, same module
  graph).
- **Two split modes**: classic `split` (primary + secondary wasm pair)
  and `archive` (primary + cold-function archive). Archive mode
  reproduces WeChat's iOS high-performance (wasmcode2) pipeline — cold
  functions are compiled **one at a time** into micro-modules on first
  call, so the JIT never holds the whole cold set at once. Fixes the
  iOS WKWebView memory spike that routinely trips the Watchdog on
  eager `WebAssembly.instantiate` of large secondary modules.
- End-to-end profile-driven pipeline: `prepare` instruments the module,
  `collect` runs a local HTTP sink, `split --hot-list` / `archive
  --hot-list` inverts the hot set into a cold set and splits. No manual
  list curation needed.
- A TypeScript runtime ([`@wasm-split/runtime`](./runtime)) that wires
  the loader, trampoline, and profile client together for the browser;
  also builds micro-modules at runtime for archive mode and supports
  per-batch eviction.
- ~2.6 s wall-clock split on the 51 MB Unity wasm (pipelined parser +
  builder).

---

## Contents

- [How it works](#how-it-works)
- [Split mode vs. archive mode](#split-mode-vs-archive-mode)
- [The full workflow](#the-full-workflow)
- [Install](#install)
- [Quick start (manual split list)](#quick-start-manual-split-list)
- [Archive mode (iOS WebView)](#archive-mode-ios-webview)
- [Profile-driven split](#profile-driven-split)
- [Browser runtime](#browser-runtime)
- [CLI reference](#cli-reference)
- [Manifest schema](#manifest-schema)
- [The runtime contract](#the-runtime-contract)
- [What's modeled vs. what's left out](#whats-modeled-vs-whats-left-out)
- [Limitations / invariants](#limitations--invariants)
- [Performance](#performance)
- [Repository layout](#repository-layout)
- [Testing](#testing)
- [Migrating from 0.0.x](#migrating-from-00x)
- [License](#license)

---

## How it works

Two wasm modules can share state by all importing the same `Memory`, the
same `Table`, and the same mutable `Global`s. WebAssembly has supported
this since 1.0:

- The **table** is keyed by index and holds `funcref`s. Secondary ships
  an active `elem` segment that — at instantiation time — overwrites the
  cold slots primary had pre-filled with trampoline stubs. From that
  point on, a plain `call_indirect i` hits secondary's real function.
- The **memory** is shared, so the original heap (data segments, shadow
  stack, Unity allocator state, …) is preserved. Secondary declares no
  data segments of its own.
- Mutable **globals** like `__stack_pointer` must be shared, not copied,
  otherwise the two modules would compute on different stacks.

For the rare case where primary needs to call a cold function *before*
secondary is loaded, the splitter replaces the cold function's body with
a trampoline stub:

```wat
(func $cold_fn_stub (param $a i32) (param $b i32) (result i32)
  i32.const TABLE_INDEX
  global.set $__wasm_split_waitTableId    ;; tell JS which slot we want
  call $wasm_split.wait                   ;; JS: load secondary, block
  local.get $a                            ;; push args back on
  local.get $b
  i32.const TABLE_INDEX
  call_indirect (type $orig_type))        ;; second attempt — hits real fn
```

The JS host's `wasm_split.wait` is responsible for fetching and
instantiating secondary. WeChat uses `wx.createSignal()` to **block the
JS event loop** while the subpackage downloads, so the trampoline
returns synchronously. Browsers don't expose sync blocking, so the
included [`@wasm-split/runtime`](./runtime) loader starts the secondary
download in parallel with primary's instantiation and surfaces
`secondaryReady: Promise<void>` for the caller to `await` before
entering a cold-only UI.

## Split mode vs. archive mode

| aspect | `split` (classic) | `archive` (wasmcode2) |
| --- | --- | --- |
| **Build outputs** | `primary.wasm` + `secondary.wasm` + `split-manifest.json` | `primary.wasm` + `func_archive.bin` + `archive-manifest.json` |
| **Cold form** | A whole wasm module | A binary archive (magic `WSAR`): Type/Import section + per-function body bytes, optionally Brotli-compressed per entry |
| **First cold call** | Has to wait for secondary to download and finish `WebAssembly.instantiate` | JS synchronously slices the owning function body (+ batch-mates) out of the archive, assembles a micro-module, `new WebAssembly.Instance` → an active `elem` segment overwrites the trampoline in the shared table, wasm call returns |
| **JIT granularity** | Entire secondary compiled once | One function (or one `batch_size` batch) at a time; the cold set is **never** compiled as a whole |
| **Runtime memory peak** | Full secondary JIT output is resident | Only the live-batch `WebAssembly.Instance`s are resident; untouched cold functions cost "compressed bytes + an index entry"; `evictByTableIndex()` lets you drop a whole batch at will |
| **Cold-first-call latency** | Big download + big compile (ms to tens of ms) | Per-batch micro-module compile (µs to ms) |
| **Target host** | Generic web / Android / desktop with headroom | iOS WKWebView / JavaScriptCore; Watchdog-sensitive hosts |
| **CLI** | `wasm-split split …` | `wasm-split archive …` |
| **Runtime API** | `new WasmSplitLoader({ secondary, manifest })` | `new WasmSplitLoader({ archive: { source, manifest } })` |

Primary's trampoline stub differs between the two modes. In `split`
mode it `call`s `$wasm_split.wait` (JS pulls in secondary, trampoline's
later `call_indirect` hits the real cold function). In `archive` mode
it only does `global.set $waitTableId; call_indirect` — the first
`call_indirect` lands on a runtime-built per-type **trampoline
micro-module**, which then does `call $wait` to ask JS to inject the
actual body. The whole "trigger → compile → execute" cycle fits
inside a single synchronous wasm call.

## The full workflow

```
┌──────────────┐    instrument       ┌───────────────────────┐
│ original.wasm├────────────────────►│ instrumented.wasm     │
└──────┬───────┘   `prepare`         │ + prepare-client.js   │
       │                             └──────────┬────────────┘
       │                                        │ run in browser /
       │                                        │ WeChat / Node
       │                                        ▼
       │                             ┌───────────────────────┐
       │                             │ POST /report batches  │
       │                             │ (Uint32Array of fids) │
       │                             └──────────┬────────────┘
       │                                        │
       │                             ┌──────────▼────────────┐
       │                             │ wasm-split collect    │
       │                             │ (local HTTP sink)     │
       │                             └──────────┬────────────┘
       │                                        │ on Ctrl-C / /finalize
       │                                        ▼
       │                             ┌───────────────────────┐
       │                             │ hot-funcidx.txt       │
       │                             └──────────┬────────────┘
       │                                        │
       │   split --hot-list                     ▼
       │   (cold = local − hot)      ┌───────────────────────┐
       └────────────────────────────►│ primary.wasm          │
                                     │ secondary.wasm        │
                                     │ split-manifest.json   │
                                     └──────────┬────────────┘
                                                │
                                     ┌──────────▼────────────┐
                                     │ @wasm-split/runtime   │
                                     │ (loads both in prod)  │
                                     └───────────────────────┘
```

Skip `prepare` / `collect` if you already know which functions are cold
(e.g. compiler-emitted lists, symbol prefixes) — just hand `split` a
plain cold list.

## Install

From source — no release binaries yet:

```bash
git clone <this-repo>
cd wasm-split
cargo build --release --bin wasm-split
# binary at ./target/release/wasm-split

# optional: TypeScript runtime for the browser
cd runtime && npm install && npm run build
```

Minimum toolchain:

- Rust 1.85+ (edition 2024; matches the `rust-version` field in `Cargo.toml`)
- Node 18+ (only if you're using the runtime package)

## Quick start (manual split list)

When you already know what's cold:

```bash
# convert the demo .wat to .wasm (preserves function names for readability)
wat2wasm --debug-names examples/demo.wat -o /tmp/demo.wasm

./target/release/wasm-split split \
  --input       /tmp/demo.wasm \
  --cold-list   examples/demo.split.txt \
  --output-dir  /tmp/demo-split
# → /tmp/demo-split/{primary.wasm, secondary.wasm, split-manifest.json}
```

Pass `--json` to emit a machine-readable summary on stdout (useful for
CI wiring). `--cold-list` is the canonical name; `--split-list` is
retained as an alias. Individual `--primary-out` / `--secondary-out` /
`--manifest-out` flags still override `--output-dir` piecewise.

The split list is a plain text file, one entry per line (`#`-prefixed
lines are comments). Each entry is one of:

- **a decimal function index** (`42`) — the canonical form; survives
  name-section stripping and is what a profile pipeline emits.
- **a `0x`-prefixed hex function index** (`0x2a`).
- **a function name** from the name section (`cold_a`) — convenience
  for hand-authored lists during development.

Forms can be mixed in the same file. The selected function must be
**local** (not imported) and must already have an entry in the indirect
function table. If the linker didn't keep it in the table, the tool
exits with an actionable hint.

> For runnable, end-to-end walkthroughs see [`examples/`](./examples/):
> four shell scripts — `01-split-manual.sh`, `02-archive-mode.sh`
> (Brotli / batch-size comparison), `03-profile-driven.sh` (the full
> `prepare` → `collect` → `split` loop), and
> [`04-complex-demo.sh`](./examples/04-complex-demo.sh) which runs the
> richer [`game.wat`](./examples/game.wat) (12 funcs, 4 cold type
> signatures, cold→hot + cold→cold rewriting, multi-batch archives,
> evict + re-inject) end-to-end and asserts every export's return value
> via [`game-verify.mjs`](./examples/game-verify.mjs) — plus three
> runtime demos:
> [`browser-vanilla`](./examples/browser-vanilla) (split mode),
> [`browser-archive`](./examples/browser-archive) (archive mode with a
> `trampolineFill` toggle and evict button), and
> [`node-load`](./examples/node-load) (programmatic load from Node,
> both modes).

## Archive mode (iOS WebView)

iOS WKWebView's JavaScriptCore **compiles the entire wasm module at
`WebAssembly.instantiate` time**. A ~20 MB secondary sends memory
through the roof in one step, which routinely trips the iOS Watchdog.
WeChat's iOS high-performance mode (wasmcode2) solves this by
**archiving cold function bodies on the side and compiling each one as
its own micro-module on demand** — JIT never sees the whole cold set
at once. This repo implements that pipeline end to end.

### Build

```bash
wat2wasm --debug-names examples/demo.wat -o /tmp/demo.wasm

./target/release/wasm-split archive \
  --input      /tmp/demo.wasm \
  --cold-list  examples/demo.split.txt \
  --output-dir /tmp/demo-archive
  # → /tmp/demo-archive/{primary.archive.wasm, func_archive.bin, archive-manifest.json}
  # optional: --batch-size 32 --brotli-quality 6 --no-compress
  #           --strict-cold-to-hot (reject instead of rewriting cold→hot call sites)
```

Produces **three files**:

- `primary.archive.wasm` — the eager module. Mostly the same as split mode's
  primary; its trampoline stubs `global.set waitTableId; call_indirect`
  instead of `call wait` (see the comparison table above).
- `func_archive.bin` — a custom binary archive (magic `WSAR`)
  containing: header (version + flags + table_size + batch_size),
  the verbatim Type and Import sections, a compact type-signature
  table, an index table (one row per cold function: tableIndex /
  typeIndex / bodyOffset / uncompressedSize / storedSize), and the
  function-body blob (each entry independently Brotli-compressed by
  default). `src/archive.rs` and `runtime/src/archive-format.ts`
  agree byte-for-byte.
- `archive-manifest.json` — the manifest consumed by the runtime
  (`schema_version`, `tool_version`, slot map, `batch_size`, whether
  Brotli was used, …). Module namespaces are **not** in the manifest —
  they're hardcoded protocol constants shared by CLI and runtime.

### Runtime (browser)

```ts
import { WasmSplitLoader } from '@wasm-split/runtime';

// The runtime refuses URLs for archive.manifest — parse it up-front
// so we fail fast on missing fields / version skew before any wasm
// is fetched.
const archiveManifest = await fetch('/dist/archive-manifest.json').then((r) =>
  r.json(),
);

const loader = new WasmSplitLoader<MyExports>({
  primary: '/dist/primary.archive.wasm',
  archive: {
    source:         '/dist/func_archive.bin',
    manifest:       archiveManifest,
    trampolineFill: 'eager',  // or 'incremental' / 'manual'
    // With Brotli on (default) and iOS < 17, supply a sync decoder:
    // decompressBrotli: (bytes, uncompressedSize) => myBrotli.decode(bytes),
  },
  imports: { env: { /* ... */ } },
  onColdHit: (ev) => {
    // Discriminated union; narrow on `mode` to hit archive-only fields.
    if (ev.mode === 'archive') telemetry.coldArchiveHit(ev.tableId);
  },
});

const inst = await loader.instantiate();
// `inst` is a discriminated union keyed on `mode`. Narrow to reach
// archive-mode-only fields like `archive` and `archiveFillReport`.
if (inst.mode !== 'archive') throw new Error('unreachable');

await inst.secondaryReady;                 // trampolines are in the table
inst.exports.call_cold_a(5);               // sync inject → run → returns 500

// Advanced: evict a whole injected batch (GC's its WebAssembly.Instance).
inst.archive.evictByTableIndex(1);
```

Three `trampolineFill` options:

| strategy | when trampolines are installed | use when |
| --- | --- | --- |
| `eager` (default) | Synchronously inside `instantiate()` | Simple, predictable |
| `incremental` | Asynchronously per type-group, yielding to the event loop | Low-end iOS: compiling ~100 trampolines in one shot can blow a frame budget |
| `manual` | Never — caller drives `archive.fillTableWithTrampolines()` / `injectByTableIndex()` | Fine-grained control (only warm up a specific path) |

### Tuning

- **`--batch-size`** (default 32) — how many cold bodies share one
  `WebAssembly.Instance`. Smaller → less code pulled in per first
  call, lower peak memory; larger → per-instance JIT metadata
  amortized more. 16–64 is usually the sweet spot on iOS. Must be
  `>= 1`; pass `--batch-size 1` if you want one instance per function.
- **`--brotli-quality`** (default 6) — per-function Brotli quality.
  6 is a reasonable tradeoff at build time; bump to 9–11 for
  production builds.
- **`--no-compress`** — turn off Brotli. Archive grows ~2× but the
  runtime skips decompression entirely and sidesteps the pre-iOS-17
  lack of `DecompressionStream('br')`.

### Caveats

- Direct calls from cold functions (cold → cold or cold → hot) are
  rewritten by the splitter to `global.set $waitTableId;
  call_indirect`, so cross-boundary calls also flow through a
  trampoline. Pre-existing `call_indirect` sites in cold code are
  **not** rewritten by this version — they'd hit the trampoline with
  `waitTableId=-1` and throw. See the caveat in `src/secondary.rs` if
  a hot path enters cold code via a native `call_indirect`.
- Within one batch, cold functions can only be evicted **as a whole**
  (they share a single `WebAssembly.Instance`, and the instance can't
  be GC'd while any slot in it is live). So
  `evictByTableIndex(slot)` restores trampolines for every slot in
  `slot`'s batch.

## Profile-driven split

Instead of authoring a split list by hand, instrument the wasm, exercise
the hot path, and let the toolchain discover the cold set.

```bash
# 1. instrument: every local function reports its funcidx once (bitmap mode)
./target/release/wasm-split prepare \
  --input        my-app.wasm \
  --output       my-app.instrumented.wasm \
  --manifest-out prepare-manifest.json \
  --client-js-out prepare-client.js \
  --mode         bitmap

# 2. run a local HTTP collector
./target/release/wasm-split collect \
  --listen 127.0.0.1:9876 \
  --out    hot-funcidx.txt
# …in another terminal: run `my-app.instrumented.wasm` in your
# browser/WeChat/Node host with prepare-client.js wiring (see
# `runtime/src/prepare.ts` for a reusable TS version).
# Ctrl-C or POST /finalize when you're done.

# 3. split using the collected hot list
./target/release/wasm-split split \
  --input         my-app.wasm \
  --hot-list      hot-funcidx.txt \
  --primary-out   primary.wasm \
  --secondary-out secondary.wasm \
  --manifest-out  split-manifest.json
```

`prepare` supports two reporting modes:

| mode     | behaviour                                            | use when |
| -------- | ---------------------------------------------------- | -------- |
| `bitmap` | in-wasm dedup via a bitmap in a second imported `Memory`; JS sees each fid at most once | recommended; lowest host overhead |
| `every`  | JS sees every entry, dedup is its problem            | you need call-count data, or your runtime can't import a second memory |

The collector accepts `--format text | u32-le | bitmap` for the
on-disk hot list (see [CLI reference](#cli-reference)).

## Browser runtime

[`@wasm-split/runtime`](./runtime) is a small TypeScript package that
implements the JS side of the contract — a `WasmSplitLoader` class that
handles trampoline imports, fetches secondary in the background, and
reports cold-path events.

```ts
import { WasmSplitLoader } from '@wasm-split/runtime';

const loader = new WasmSplitLoader<MyExports>({
  primary:   '/dist/primary.wasm',
  secondary: '/dist/secondary.wasm',
  manifest:  '/dist/split-manifest.json',
  strategy:  'eager',          // 'eager' | 'lazy' | 'on-demand'
  imports:   { env: { /* ... */ } },
});

const { mode, exports, secondaryReady } = await loader.instantiate();
// `mode` is narrowed to 'split' here because `archive` wasn't set.

exports.bootstrap();           // hot path: callable immediately
await secondaryReady;          // cold path: must await before calling
exports.openPlayerInventory();
```

Three loading modes, one API:

- **`eager`** *(default)* — secondary is fetched and instantiated in parallel
  with primary. Gate cold UI on `secondaryReady`.
- **`lazy`** — secondary is loaded only when you call `loadSecondary()`
  yourself. Best when you already have a preload pipeline (route-based,
  `<link rel=prefetch>`, service worker, etc.).
- **`on-demand`** — no up-front fetch. The first cold stub to fire
  auto-kicks `loadSecondary()` in the background; that one call still
  throws `SecondaryNotReadyError` (wasm is synchronous), but anything
  awaiting `secondaryReady` unblocks as soon as the load finishes.

`secondary` accepts more than a URL — any `WasmSource`, a pre-compiled
`WebAssembly.Module`, a `Promise` of either, or a thunk returning any of the
above. This lets the host's own prefetch hand the loader already-in-flight
bytes or a `compileStreaming`-warmed `Module` without re-fetching. See
[`runtime/README.md`](./runtime/README.md) for full API docs.

## CLI reference

```
wasm-split <SUBCOMMAND>

  split     Split a wasm into primary + secondary (takes a cold list or
            a hot list; the two are mutually exclusive)
  archive   Split into primary + a wasmcode2-style function archive
            (targets iOS WKWebView; cold functions are JIT'd one at a
            time on first call)
  prepare   Instrument a wasm so every local function reports its
            funcidx to a JS callback; used with `collect`
  collect   Run a local HTTP collector that ingests funcidx batches
            from the instrumented wasm and writes a hot-list file
```

### `wasm-split split`

| flag                         | default                 | notes |
| ---------------------------- | ----------------------- | ----- |
| `-i, --input <path>`         | *required*              | input wasm |
| `-l, --cold-list <path>`     | —                       | cold list (funcidxs / names); alias: `--split-list`; mutually exclusive with `--hot-list` |
| `--hot-list <path>`          | —                       | hot list; cold is derived as `all_local − hot` |
| `-O, --output-dir <dir>`     | —                       | write every output under `<dir>` using default filenames; individual `--*-out` flags override per-file |
| `--primary-out <path>`       | `primary.wasm`          | |
| `--secondary-out <path>`     | `secondary.wasm`        | |
| `--manifest-out <path>`      | `split-manifest.json`   | |
| `--strict-cold-to-hot`       | off                     | reject when cold functions directly call hot internals (default rewrites such calls to `call_indirect`) |
| `--keep-custom-sections`     | off                     | preserve `name`, `producers`, … in both outputs |
| `--json`                     | off                     | emit a machine-readable JSON summary on stdout |

### `wasm-split archive`

| flag                         | default                    | notes |
| ---------------------------- | -------------------------- | ----- |
| `-i, --input <path>`         | *required*                 | input wasm |
| `-l, --cold-list <path>`     | —                          | cold list; alias: `--split-list`; mutually exclusive with `--hot-list` |
| `--hot-list <path>`          | —                          | hot list; cold derived as `all_local − hot` |
| `-O, --output-dir <dir>`     | —                          | write every output under `<dir>` using default filenames |
| `--primary-out <path>`       | `primary.archive.wasm`     | differs from split mode's default so both can target one `--output-dir` |
| `--archive-out <path>`       | `func_archive.bin`         | `WSAR` binary archive |
| `--manifest-out <path>`      | `archive-manifest.json`    | |
| `--batch-size <n>`           | `32`                       | cold bodies per `WebAssembly.Instance`; must be `>= 1` |
| `--brotli-quality <0..=11>`  | `6`                        | per-function Brotli level |
| `--no-compress`              | off                        | turn off Brotli (~2× larger archive, zero-cost runtime) |
| `--strict-cold-to-hot`       | off                        | reject instead of rewriting direct cold→hot calls |
| `--keep-custom-sections`     | off                        | keep `name`, `producers`, … in the primary |
| `--json`                     | off                        | emit a machine-readable JSON summary on stdout |

### `wasm-split prepare`

| flag                         | default                    | notes |
| ---------------------------- | -------------------------- | ----- |
| `-i, --input <path>`         | *required*                 | |
| `-o, --output <path>`        | `instrumented.wasm`        | |
| `--mode <bitmap\|every>`     | `bitmap`                   | |
| `--manifest-out <path>`      | `prepare-manifest.json`    | counts + bitmap sizing |
| `--client-js-out <path>`     | `prepare-client.js`        | vanilla-JS host snippet |
| `--default-endpoint <url>`   | `http://127.0.0.1:9876/report` | baked into the JS snippet |

### `wasm-split collect`

| flag                            | default                 | notes |
| ------------------------------- | ----------------------- | ----- |
| `--listen <host:port>`          | `127.0.0.1:9876`        | |
| `-o, --out <path>`              | `hot-funcidx.txt`       | |
| `--summary-out <path>`          | `collect-summary.json`  | per-session stats |
| `--flush-interval-ms <n>`       | `5000`                  | `0` disables periodic flush |
| `--format <text\|u32-le\|bitmap>` | `text`                | only `text` round-trips through `split --hot-list` |
| `--bitmap-total-funcs <n>`      | —                       | stable bitmap sizing; read from `prepare-manifest.json`'s `total_local_funcs` |

Server endpoints:

| endpoint        | use                                                 |
| --------------- | --------------------------------------------------- |
| `POST /report`  | body = `Uint32Array` of funcidxs; accumulates unique |
| `GET  /stats`   | JSON `{ unique, batches, bytes }`                   |
| `GET  /health`  | `200 ok`                                            |
| `POST /finalize`| flush to disk, write summary, exit 0                |

## Manifest schema

### `split-manifest.json` (from `wasm-split split`)

```json
{
  "schema_version": 2,
  "tool_version":   "0.1.0",
  "primary":   { "size_bytes": 358, "function_count": 6 },
  "secondary": { "size_bytes": 218, "function_count": 2 },
  "split_functions": [
    { "label": "cold_a", "name": "cold_a", "func_index": 1, "table_index": 1 },
    { "label": "cold_b", "name": "cold_b", "func_index": 2, "table_index": 2 }
  ],
  "table_size": 4
}
```

`schema_version` is enforced by the runtime: `@wasm-split/runtime`
refuses a manifest whose version it doesn't recognize, so CLI / runtime
version skew fails loudly instead of producing subtly wrong behavior.
`tool_version` is informational (mirrors the CLI's `--version`).

Module namespaces (`primary`, `wasm_split`), the `wait` function name,
and the `__wasm_split_waitTableId` global name are **hardcoded protocol
constants** shared by CLI and runtime — they used to live in the
manifest, which made them look tunable when they really aren't.

On stripped builds the `name` field is absent and `label` reads
`"#1"`, `"#2"`, …

### `archive-manifest.json` (from `wasm-split archive`)

```json
{
  "schema_version": 2,
  "tool_version":   "0.1.0",
  "primary":  { "size_bytes": 303, "function_count": 6 },
  "archive":  {
    "size_bytes":        208,
    "function_count":    2,
    "raw_body_bytes":    15,
    "stored_body_bytes": 23
  },
  "split_functions": [
    { "label": "cold_a", "name": "cold_a", "func_index": 1, "table_index": 1 },
    { "label": "cold_b", "name": "cold_b", "func_index": 2, "table_index": 2 }
  ],
  "table_size":          4,
  "per_function_brotli": true,
  "batch_size":          32
}
```

Same `schema_version` / `tool_version` contract as the split manifest.
Differences from `split-manifest.json`: `archive.*` (compressed/raw
size stats), `per_function_brotli`, and `batch_size` — the runtime
uses the last two to decide whether to run a Brotli decoder and how to
group bodies into micro-modules.

## The runtime contract

**Primary imports** (the splitter injects these; the JS host provides them):

| import                                  | type              |
| --------------------------------------- | ----------------- |
| `wasm_split.wait`                       | `() -> ()`        |
| `wasm_split.__wasm_split_waitTableId`   | `i32 mut global`  |

**Primary exports** (injected in addition to whatever primary already
exported):

| export           | type     | consumer  |
| ---------------- | -------- | --------- |
| `memory`         | memory   | secondary |
| `table`          | table    | secondary |
| `__global_<n>`   | global   | secondary |

Secondary imports that mirror set under the `primary` namespace, plus
the same `wasm_split.{wait, __wasm_split_waitTableId}` pair (the latter
is kept for symmetry with WeChat's layout; `wait` from secondary's POV
is always a no-op).

## What's modeled vs. what's left out

| WeChat feature                                    | This tool |
| ------------------------------------------------- | --------- |
| Two modules sharing memory + table + globals      | ✅ |
| Cold-function trampoline (`wasm_split.wait`)      | ✅ |
| Active elem overwrite once secondary loads        | ✅ |
| Profile-guided cold/hot selection                 | ✅ (`prepare` + `collect` + `split --hot-list`) |
| `wx.createSignal()`-style synchronous blocking    | ❌ (split mode prefetches; archive mode injects synchronously and doesn't need to block) |
| Per-function JIT patch (iOS HP mode / wasmcode2)  | ✅ (`archive` subcommand + `WasmSplitLoader({ archive })`) |
| Performance reporting / jank classification       | ❌ |

## Limitations / invariants

- Input must have **exactly one table** (typical Rust / Emscripten /
  Unity layout).
- Cold functions must already live in an active element segment with a
  constant `i32` offset. The tool errors out otherwise; the fix is to
  take the function's address somewhere so the linker keeps it in the
  table.
- Selection is canonically by **function index**. Name-based selection
  only works while the name section is present.
- A cold function calling a hot internal function directly is rewritten
  to `call_indirect` via the shared table by default (matches WeChat's
  splitter on real Unity builds). Pass `--strict-cold-to-hot` to reject
  instead — useful as a correctness audit.
- Every defined global is re-exported by primary as `__global_<n>` and
  re-imported by secondary under the same name.
- Element segments with `ref.func` expressions (instead of plain
  function-index lists) aren't handled. Emscripten / rustc don't emit
  them.
- Hot function bodies in secondary are **deleted entirely** after the
  cold→hot rewrite (secondary has no direct references to them, and
  primary owns their table entries). Nothing to vacuum.

## Performance

Split wall-clock on a reference 51 MB Unity WebGL build (Apple M-series,
`cargo build --release`):

| stage                          | time   |
| ------------------------------ | ------ |
| parse + analyze + build both halves (pipelined) | **~2.6 s** |
| `prepare --mode bitmap`        | **~2.3 s**, 102 928 funcs instrumented, +6.9 % size |
| `prepare --mode every`         | **~2.2 s**, 102 928 funcs instrumented, +1.7 % size |

Output size on the same input, vs. WeChat's shipped binaries: primary
+secondary brotli total within **±0.2 %**, same module graph.

## Repository layout

```
wasm-split-tool/              repo root (also the Rust crate root)
├── Cargo.toml
├── src/
│   ├── lib.rs                public API (incl. archive re-exports)
│   ├── main.rs               CLI (clap: split / archive / prepare / collect)
│   ├── bin/wx-inspect.rs     debug tool: diff two wasms side-by-side
│   ├── splitter.rs           orchestration + both manifests (pipelined 2-thread build)
│   ├── analyze.rs            cold-set resolution
│   ├── primary.rs            primary builder (split stubs + archive stubs)
│   ├── secondary.rs          secondary builder (imports, elem rewrite, archive rewrite)
│   ├── archive.rs            `WSAR` archive binary format (serde)
│   ├── archive_builder.rs    extract bodies from archive-ready secondary, compress, pack
│   ├── prepare.rs            instrumentation
│   └── collect.rs            local HTTP collector
├── examples/
│   ├── README.md             example index
│   ├── demo.wat              minimal 4-function example (scripts 01-03)
│   ├── demo.split.txt        cold list (names, for readability)
│   ├── demo.split.funcidx.txt  same cold list as funcidxs
│   ├── game.wat              richer 12-function example (script 04)
│   ├── game.split.txt        cold list for game.wat (9 cold funcs)
│   ├── 01-split-manual.sh    CLI: classic split, hand-written cold list
│   ├── 02-archive-mode.sh    CLI: archive mode + Brotli / batch-size comparison
│   ├── 03-profile-driven.sh  CLI: full prepare → collect → split pipeline
│   ├── 04-complex-demo.sh    CLI + runtime: game.wat end-to-end with assertions
│   ├── game-verify.mjs       Node verifier driven by 04 (asserts every export)
│   ├── browser-vanilla/      runtime: split-mode browser demo
│   ├── browser-archive/      runtime: archive-mode browser demo (evict + trampolineFill toggle)
│   └── node-load/            runtime: programmatic Node demo covering both modes
├── tests/
│   ├── end_to_end.rs         splits demo.wat, runs both halves in wasmi
│   ├── archive.rs            archive format round-trip, manifest, primary import shape
│   └── prepare_collect.rs    instrument → run → harvest → split round-trip
└── runtime/                  @wasm-split/runtime (TS/ESM npm package)
    ├── package.json
    ├── src/
    │   ├── loader.ts                WasmSplitLoader (split strategies + archive trampolineFill)
    │   ├── archive-loader.ts        WasmArchiveLoader (parse + fill + inject + evict)
    │   ├── archive-format.ts        `WSAR` byte parser (mirrors Rust archive.rs)
    │   ├── archive-micro-modules.ts runtime builder for trampoline / body micro-modules
    │   ├── archive-manifest.ts      ArchiveManifest type + schema_version constant
    │   ├── wasm-encoder.ts          LEB128 + wasm section helpers
    │   ├── prepare.ts               createPrepareClient (Uint32Array batching)
    │   ├── manifest.ts              SplitManifest type + schema_version constant
    │   ├── internals.ts             opt-in re-exports of low-level primitives
    │   │                             (parseArchive, buildTrampolineModule, …)
    │   └── errors.ts
    └── test/                 vitest; fixtures cover both split and archive
```

## Testing

```bash
# Rust — 16 tests across 4 suites
cargo test --release

# TypeScript runtime — 27 tests
cd runtime && npm install && npm test
```

**Rust suites**

- `tests/end_to_end.rs` (×4) — splitter correctness. Splits `demo.wat`,
  instantiates both halves in wasmi, asserts the trampoline fires
  exactly when expected, plus rejection paths for unsplittable inputs.
- `tests/archive.rs` (×4) — archive-mode correctness. `WSAR`
  byte-format round-trip, manifest shape, Brotli on/off parity, and
  the primary's import shape in archive mode (imports
  `waitTableId` but **not** `wait`).
- `tests/prepare_collect.rs` (×4) — profile pipeline. Instruments the
  demo in both bitmap and every mode, runs it in wasmi, harvests the
  hot set, derives `cold = local − hot`, and re-splits.
- `src/collect.rs` unit tests (×4) — hot-list on-disk format
  (`text` round-trip, `u32-le` ordering, `bitmap` packing, reload
  semantics).

**TS suites**

- `runtime/test/loader.test.ts` — `WasmSplitLoader` across all
  three split-mode strategies (`eager` / `lazy` / `on-demand`),
  `SecondaryNotReadyError`, the `onColdHit` discriminated-event hook,
  `loadSecondary` idempotence, host-preloaded inputs
  (`WebAssembly.Module`, in-flight `Promise<ArrayBuffer>`, thunks),
  user-import merging, and fail-fast constructor validation
  (invalid/conflicting options, wrong `schema_version`).
- `runtime/test/archive.test.ts` — archive-mode end-to-end.
  `WSAR` parsing, byte-level micro-module construction +
  `WebAssembly.validate`, archive vs. split option exclusivity, all
  three `trampolineFill` options, `onColdHit` firing exactly once
  across a batch, `evictByTableIndex` evict → recall → re-inject,
  and schema-version rejection at construction time.
- `runtime/test/prepare.test.ts` (×6) — `createPrepareClient`
  batching, periodic flush ordering, i32↔u32 coercion, bitmap alloc,
  flush-error reporting.

## Migrating from 0.0.x

The API was overhauled after an API-audit pass. Old call sites still
compile in a lot of cases (aliases were kept where safe) but the
idiomatic surface has shifted. Here's the full list in one place.

### CLI

| before | after | notes |
|---|---|---|
| `wasm-split split --split-list cold.txt ...` | `wasm-split split --cold-list cold.txt ...` | `--split-list` kept as alias; all examples use the new name |
| `--primary-out primary.wasm --secondary-out secondary.wasm --manifest-out split-manifest.json` | `--output-dir ./out` | All defaults land in one directory; individual `--*-out` still override |
| `wasm-split archive ... --primary-out primary.wasm` (default) | default is `primary.archive.wasm` | So split + archive can share the same `--output-dir` without collisions |
| `wasm-split archive --batch-size 0` | `--batch-size 1` (must be `>= 1`) | CLI now rejects 0 with a clear error |
| *(no flag)* | `--json` on `split` / `archive` | Emits a machine-readable build summary to stdout |
| *(split only)* | `--strict-cold-to-hot` on `archive` too | Symmetrical with split mode |

### Rust library

| before | after |
|---|---|
| `ColdToHotPolicy::Reject` | `ColdToHotPolicy::Strict` |
| `ColdToHotPolicy::RewriteToIndirect` | `ColdToHotPolicy::Rewrite` |
| `local_funcidxs(...) -> Vec<u32>` | `local_funcidxs(...) -> Result<Range<u32>>` (cheap, iterator-friendly) |

### Manifests

- Added required `schema_version: number` + informational `tool_version: string`. Runtime rejects mismatched `schema_version` at construction time.
- **Removed** `primary_namespace`, `split_namespace`, `wait_function`, and (from split manifests) `wait_global`. They are hardcoded protocol constants shared by CLI and runtime.

### TypeScript runtime

| before | after | notes |
|---|---|---|
| `new WasmSplitLoader({...})` | `new WasmSplitLoader<MyExports>({...})` | Loader is now generic; `inst.exports` narrows to your type |
| `manifest: '/dist/split-manifest.json'` (URL) | `manifest: <parsed object>` | Fetch + parse yourself; constructor validates `schema_version` synchronously |
| `archive.manifest: WasmSource` | `archive.manifest: ArchiveManifest` (parsed object only) | Same reason |
| `archive.fillStrategy: 'eager' \| 'incremental' \| 'none'` | `archive.trampolineFill: 'eager' \| 'incremental' \| 'manual'` | Renamed; `'none'` → `'manual'` |
| `onColdHit: (tableId, ready) => void` | `onColdHit: (ev: ColdHitEvent) => void` | `ev` is a discriminated union: `{ mode: 'split', tableId, secondaryReady }` \| `{ mode: 'archive', tableId, trampolinesReady }` |
| `const { exports, archive } = await loader.instantiate()` | `const inst = await loader.instantiate(); if (inst.mode === 'archive') { inst.archive.evictByTableIndex(...) }` | `WasmSplitInstance` is a discriminated union on `mode`; `archive` / `archiveFillReport` are non-null once narrowed |
| `archive.setBodyImports({...})` (mutator) | `archive: { bodyImports: {...} }` (constructor option) | Set once at construction; no mid-life mutation |
| `evictByTableIndex(slot) => number` | `evictByTableIndex(slot) => boolean` | Was never "how many were evicted", just whether anything was |
| `import { parseArchive, DEFAULT_NAMING } from '@wasm-split/runtime'` | `import { parseArchive, DEFAULT_NAMING } from '@wasm-split/runtime/internals'` | Low-level primitives moved to a clearly-internal sub-path; top-level package is now the stable public surface |

### Behavioural

- `WasmSplitLoader` constructor is **fail-fast**: mutual-exclusion of split/archive options, required fields, and `schema_version` mismatches throw *before* any I/O.
- Archive mode with `per_function_brotli: true` and no user-provided `decompressBrotli` logs a one-shot `console.warn` when it falls back to `DecompressionStream` (which is async and not always available on iOS < 17).

If something you relied on isn't listed here, it's probably unchanged.
If it *should* be here, please file an issue.

## License

[MIT](./LICENSE).
