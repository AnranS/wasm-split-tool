# wasm-split

> Split a big `.wasm` into an eager **primary** module and a lazily-loaded
> **secondary** module that share memory, table, and globals. Ship less
> wasm at boot, stream the rest in the background.

**English** · [简体中文](./README.zh-CN.md)

[![license: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](./LICENSE)
[![rust 1.85+](https://img.shields.io/badge/rust-1.85%2B%20%7C%20edition%202024-orange.svg)](./Cargo.toml)
[![tests](https://img.shields.io/badge/tests-13%20rust%20%2B%2015%20ts-brightgreen)](#testing)

This is a Rust re-implementation of the WebAssembly code-splitting trick
that ships inside [WeChat's mini-game](https://developers.weixin.qq.com/miniprogram/dev/framework/subpackages/)
engine and powers real Unity WebGL builds downloaded by hundreds of
millions of devices. The technique is generally useful though — anywhere
you have a large wasm module and a clear hot/cold boundary.

**Highlights**

- Byte-for-byte aligned with WeChat's shipped primary/secondary on the
  reference Unity build (51 MB input, ±0.2 % brotli size, same module
  graph).
- End-to-end profile-driven pipeline: `prepare` instruments the module,
  `collect` runs a local HTTP sink, `split --hot-list` inverts the hot
  set into a cold set and splits. No manual list curation needed.
- A TypeScript runtime ([`@wasm-split/runtime`](./runtime)) that wires
  the loader, trampoline, and profile client together for the browser.
- ~2.6 s wall-clock split on the 51 MB Unity wasm (pipelined parser +
  builder).

---

## Contents

- [How it works](#how-it-works)
- [The full workflow](#the-full-workflow)
- [Install](#install)
- [Quick start (manual split list)](#quick-start-manual-split-list)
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
- [Contributing](#contributing)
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
  --input          /tmp/demo.wasm \
  --split-list     examples/demo.split.txt \
  --primary-out    /tmp/primary.wasm \
  --secondary-out  /tmp/secondary.wasm \
  --manifest-out   /tmp/split.json
```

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

const loader = new WasmSplitLoader({
  primary:   '/dist/primary.wasm',
  secondary: '/dist/secondary.wasm',
  manifest:  '/dist/split-manifest.json',
  strategy:  'eager',          // 'eager' | 'lazy' | 'on-demand'
  imports:   { env: { /* ... */ } },
});

const { exports, secondaryReady } = await loader.instantiate();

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
  prepare   Instrument a wasm so every local function reports its
            funcidx to a JS callback; used with `collect`
  collect   Run a local HTTP collector that ingests funcidx batches
            from the instrumented wasm and writes a hot-list file
```

### `wasm-split split`

| flag                         | default                 | notes |
| ---------------------------- | ----------------------- | ----- |
| `-i, --input <path>`         | *required*              | input wasm |
| `-l, --split-list <path>`    | —                       | cold list (funcidxs / names); mutually exclusive with `--hot-list` |
| `--hot-list <path>`          | —                       | hot list; cold is derived as `all_local − hot` |
| `--primary-out <path>`       | `primary.wasm`          | |
| `--secondary-out <path>`     | `secondary.wasm`        | |
| `--manifest-out <path>`      | `split-manifest.json`   | |
| `--strict-cold-to-hot`       | off                     | reject when cold functions directly call hot internals (default rewrites such calls to `call_indirect`) |
| `--keep-custom-sections`     | off                     | preserve `name`, `producers`, … in both outputs |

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

```json
{
  "primary":  { "size_bytes": 358, "function_count": 6 },
  "secondary":{ "size_bytes": 218, "function_count": 2 },
  "split_functions": [
    { "label": "cold_a", "name": "cold_a", "func_index": 1, "table_index": 1 },
    { "label": "cold_b", "name": "cold_b", "func_index": 2, "table_index": 2 }
  ],
  "table_size": 4,
  "primary_namespace":  "primary",
  "split_namespace":    "wasm_split",
  "wait_function":      "wait",
  "wait_global":        "__wasm_split_waitTableId"
}
```

On stripped builds the `name` field is absent and `label` reads
`"#1"`, `"#2"`, …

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
| `wx.createSignal()`-style synchronous blocking    | ❌ (runtime prefetches; `SecondaryNotReadyError` otherwise) |
| Per-function JIT patch (iOS HP mode)              | ❌ |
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
│   ├── lib.rs                public API
│   ├── main.rs               CLI (clap subcommands)
│   ├── bin/wx-inspect.rs     debug tool: diff two wasms side-by-side
│   ├── splitter.rs           orchestration + manifest (pipelined 2-thread build)
│   ├── analyze.rs            cold-set resolution
│   ├── primary.rs            primary builder (trampoline stubs, exports)
│   ├── secondary.rs          secondary builder (imports, elem rewrite)
│   ├── prepare.rs            instrumentation
│   └── collect.rs            local HTTP collector
├── examples/
│   ├── demo.wat              minimal 4-function example
│   ├── demo.split.txt        cold list (names, for readability)
│   └── demo.split.funcidx.txt  same cold list as funcidxs
├── tests/
│   ├── end_to_end.rs         splits demo.wat, runs both halves in wasmi
│   └── prepare_collect.rs    instrument → run → harvest → split round-trip
└── runtime/                  @wasm-split/runtime (TS/ESM npm package)
    ├── package.json
    ├── src/
    │   ├── loader.ts         WasmSplitLoader (eager / lazy / on-demand)
    │   ├── prepare.ts        createPrepareClient (Uint32Array batching)
    │   ├── manifest.ts       SplitManifest type
    │   └── errors.ts
    ├── test/                 vitest; fixtures are real primary/secondary wasm
    └── examples/browser-vanilla/  hand-written HTML/JS demo
```

## Testing

```bash
# Rust — 13 tests across 3 suites
cargo test --release

# TypeScript runtime — 15 tests
cd runtime && npm install && npm test
```

**Rust suites**

- `tests/end_to_end.rs` (×4) — splitter correctness. Splits `demo.wat`,
  instantiates both halves in wasmi, asserts the trampoline fires
  exactly when expected, plus rejection paths for unsplittable inputs.
- `tests/prepare_collect.rs` (×4) — profile pipeline. Instruments the
  demo in both bitmap and every mode, runs it in wasmi, harvests the
  hot set, derives `cold = local − hot`, and re-splits.
- `src/collect.rs` unit tests (×5) — hot-list on-disk format
  (`text` round-trip, `u32-le` ordering, `bitmap` packing, overflow,
  reload semantics).

**TS suites**

- `runtime/test/loader.test.ts` (×9) — `WasmSplitLoader` across all
  three strategies (`eager` / `lazy` / `on-demand`),
  `SecondaryNotReadyError`, the `onColdHit` telemetry hook,
  `loadSecondary` idempotence, host-preloaded inputs
  (`WebAssembly.Module`, in-flight `Promise<ArrayBuffer>`, thunks),
  and user-import merging.
- `runtime/test/prepare.test.ts` (×6) — `createPrepareClient`
  batching, periodic flush ordering, i32↔u32 coercion, bitmap alloc,
  flush-error reporting.

## Contributing

Contributions welcome. A few notes:

- Please keep `cargo test --release` and `cd runtime && npm test`
  green. Adding a new behaviour? Add the corresponding test.
- Rust code should be `cargo fmt` clean. `cargo clippy` output is
  still noisy in spots — PRs that reduce it are welcome; please don't
  introduce new lints on top.
- The splitter is intentionally conservative: it errors out early
  instead of producing a wasm that will trap at runtime. If a new
  input shape trips the checker, prefer teaching the checker over
  relaxing the invariant.
- For bug reports that involve a specific wasm, a minimal `.wat`
  reproducer (and the `wasm-split` invocation) is worth ten paragraphs.

## License

[MIT](./LICENSE).
