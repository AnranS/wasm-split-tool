# `@wasm-split/runtime`

[English](./README.md) · **简体中文**

[`wasm-split`](..)（[中文主页](../README.zh-CN.md)）工具链的浏览器运行时 —— 生成 primary / secondary wasm 双半（split 模式），或 `primary.archive.wasm` + `WSAR` 函数归档（archive 模式）的 Rust CLI 在本仓库的上一层目录里。

`wasm-split` 支持两种分包模式，本运行时都兼容：

- **`split` 模式** —— 把 `.wasm` 切成立即启动的**首包（primary）**和延迟加载的**子包（secondary）**：两者共享 memory / table / global。运行时的职责是提供 primary 期望的 trampoline imports、在后台拉 secondary、并以 primary 的实例状态去实例化 secondary。
- **`archive` 模式（wasmcode2，面向 iOS WKWebView）** —— 把 `.wasm` 切成 primary 和一份 `func_archive.bin` 归档（原样 Type/Import section + 每个冷函数的函数体字节，可选逐函数 brotli）。运行时拉下归档之后**不整体实例化**，而是按需把"单个冷函数 / 一批冷函数"拼成一个 micro-module 再 `new WebAssembly.Instance`，通过 active `elem` 段覆盖共享 table 的 trampoline 槽位。这样 JSC 永远不会一次性 JIT 完整的冷代码集，iOS 内存尖峰问题自然就没了。

## 安装

```bash
npm install @wasm-split/runtime
```

ESM 优先，也提供 CJS。主要面向浏览器（用到 `WebAssembly.instantiateStreaming` / `fetch` 等）。Node 18+ 也能跑（用于测试 / SSR）。

## 给 exports 加类型

`WasmSplitLoader` 是泛型的 —— 把你的 wasm 模块对外暴露的接口声明一次，之后每个调用站点都会被收窄：

```ts
// exports.d.ts —— 和你 wasm 的其它胶水代码放一起
export interface MyExports extends WebAssembly.Exports {
  // WebAssembly.Exports 本身是 Record<string, ExportValue>，
  // 所以具体签名需要自己写。下面这些是 **JS 侧** 的视角，不是
  // wasm 原始类型。

  // 热路径——`instantiate()` 返回后就可以同步调
  bootstrap(): void;
  frame_step(dt: number): void;

  // 冷路径——必须先 `await inst.secondaryReady`
  openPlayerInventory(seed: number): number;

  // primary 重新暴露出来的共享 memory / table
  memory: WebAssembly.Memory;
  __indirect_function_table: WebAssembly.Table;
}
```

```ts
import { WasmSplitLoader } from '@wasm-split/runtime';
import type { MyExports } from './exports';

const loader = new WasmSplitLoader<MyExports>({ /* ... */ });
const inst = await loader.instantiate();
// inst.exports 类型是 MyExports——拼写 / 参数个数错误在编译期就报，
// 不再拖到 wasm trap 才发现
```

不想要类型就直接省掉泛型，`inst.exports` 会默认成 `WebAssembly.Exports`。

## 快速上手（split 模式）

```ts
import { WasmSplitLoader } from '@wasm-split/runtime';

// manifest 必须是解析好的对象：loader 构造器会在同步阶段校验
// schema_version，版本错配立刻抛，不会拖到冷路径才"偷偷地算错"。
const manifest = await fetch('/dist/split-manifest.json').then((r) => r.json());

const loader = new WasmSplitLoader<MyExports>({
  primary:   '/dist/primary.wasm',
  secondary: '/dist/secondary.wasm',
  manifest,
  strategy: 'eager', // 详见下面 "加载策略"
  imports: {
    env: {
      // ……原始 wasm 本来就需要的 env imports
    },
  },
});

const inst = await loader.instantiate();
// inst 是判别 union（mode: 'split' | 'archive'），这里会被收窄到 'split'。
if (inst.mode !== 'split') throw new Error('unreachable');

// 热路径立即可调
inst.exports.bootstrap();

// 冷 UI 要在 `secondaryReady` 之前拦住 —— 提前调冷函数会抛
// `SecondaryNotReadyError`。（浏览器无法把同步 wasm 调用堵在一个
// 异步 fetch 上，所以这一步没法自动 recover。）
await inst.secondaryReady;
inst.exports.openPlayerInventory();
```

## 快速上手（archive 模式 / iOS 优化）

把 `secondary` + `manifest` 换成一个 `archive` 对象即可 —— 公共接口（`exports`、`secondaryReady`）不变：

```ts
import { WasmSplitLoader } from '@wasm-split/runtime';

const archiveManifest = await fetch('/dist/archive-manifest.json').then((r) =>
  r.json(),
);

const loader = new WasmSplitLoader<MyExports>({
  primary: '/dist/primary.archive.wasm',
  archive: {
    source:         '/dist/func_archive.bin',    // WSAR 归档
    manifest:       archiveManifest,             // 解析好的 archive-manifest.json
    trampolineFill: 'eager',                     // 'eager' | 'incremental' | 'manual'
    // brotli 开着时（默认）iOS 17 以下没有 DecompressionStream('br')，
    // 得自己注入一个同步 brotli 解码器：
    // decompressBrotli: (bytes, uncompressedSize) => myBrotli.decode(bytes),
  },
  imports: { env: { /* ... */ } },
  onColdHit: (ev) => {
    // ev 是带判别标签的 union，按 ev.mode 收窄即可拿到 archive 独有字段
    if (ev.mode === 'archive') telemetry.coldArchiveHit(ev.tableId);
  },
});

const inst = await loader.instantiate();
if (inst.mode !== 'archive') throw new Error('unreachable');

await inst.secondaryReady;                // trampoline 全部就位
inst.exports.call_cold_a(5);              // 首次触发 → 同步注入 batch → 执行 → 返回

// 主动释放某批冷函数（连带释放它们共享的 WebAssembly.Instance）。
// `evictByTableIndex` 返回 boolean。
inst.archive.evictByTableIndex(1);
```

关键点：

- **`secondaryReady`** 在 archive 模式下等价于"trampoline 已经按 `trampolineFill` 填完"，不涉及冷函数实例化。冷函数是**首次调用时按需**编译、同步完成。
- **`archive`** 是 `WasmArchiveLoader` 实例，暴露 `injectByTableIndex(slot)`（async）/ `injectByTableIndexSync(slot)` / `evictByTableIndex(slot)` / `fillTableWithTrampolines()` 等低层 API，方便业务做预热或释放。
- **`archive.manifest` 必须已经是解析好的对象**（`ArchiveManifest`）—— 构造器会在同步阶段校验 `schema_version`；需要 fetch 请自行处理。
- `archive` 和 `split` 模式下的选项**互斥**：构造器在同步阶段就会校验（同时传 / 缺必填 / schema 不匹配都会立即抛）。

### `trampolineFill`

| 策略 | 行为 | 适用 |
| --- | --- | --- |
| `eager`（默认） | `instantiate()` 返回前同步把所有冷槽填上 trampoline | 简单、可预测 |
| `incremental` | 按 type 分组异步填，期间 `await` 让出事件循环 | 低端 iOS：~100 个 trampoline 同步编译可能爆一两帧预算 |
| `manual` | 完全不填；业务自己调 `archive.fillTableWithTrampolines()` 或 `archive.injectByTableIndex()` | 需要超细粒度预热（只预热某条路径）时 |

## 加载策略

`strategy` 控制 **secondary 什么时候被 fetch + 实例化**。三种策略共用同一套 `secondaryReady` / `loadSecondary()` 接口，切换策略不需要改调用点。

| strategy | secondary 何时加载 | 冷函数在 ready 之前被调 |
| --- | --- | --- |
| `eager`（默认） | 和 primary 实例化并行 | 抛 `SecondaryNotReadyError` |
| `lazy` | 只在你显式调 `loadSecondary()` 时 | 抛 `SecondaryNotReadyError` |
| `on-demand` | 第一次 cold stub 命中时自动在后台 kick 一次 `loadSecondary()` | 当次仍抛 `SecondaryNotReadyError`；后续调用在 `await secondaryReady` 后可用 |

### 对接业务自己的预加载流水线

`secondary` 不止接受 URL —— 任何**字节形态**或 **`WebAssembly.Module` 形态**的东西都可以，包括 `Promise` 和 thunk。这样宿主自己的预加载（按路由 prefetch、idle-callback、`<link rel=prefetch>`、Service Worker 等等）就能把**已有的对象**直接交给 loader，不会被重复 fetch：

```ts
// 1. 业务自己发起预加载 —— 直接把还在飞的 fetch 丢给 loader。
const inflight = fetch('/dist/secondary.wasm');
new WasmSplitLoader({ /* ... */, secondary: inflight, strategy: 'eager' });

// 2. 启动期就编译好 —— 把 compile 从关键路径里挪开。
const secondaryModule = await WebAssembly.compileStreaming(
  fetch('/dist/secondary.wasm'),
);
new WasmSplitLoader({ /* ... */, secondary: secondaryModule });

// 3. 完全懒 —— thunk 只在首次冷调用时才会被调用。
new WasmSplitLoader({
  /* ... */,
  secondary: () => fetch('/dist/secondary.wasm'),
  strategy: 'on-demand',
});
```

## API

### `new WasmSplitLoader(options)`

顶层选项（通用）：

| 选项 | 类型 | 说明 |
|---|---|---|
| `primary`   | `WasmSource`（`string \| URL \| Response \| Promise<Response> \| ArrayBuffer \| Uint8Array`） | 主包来源。始终主动 fetch。 |
| `imports`   | `WebAssembly.Imports` | 传给 primary 的用户 imports。 |
| `fetch`     | `typeof fetch` | 自定义 fetch —— 测试里会用。 |
| `onColdHit` | `(ev: ColdHitEvent) => void` | 每次 stub 触发都会打一次的遥测钩子。`ev` 是判别 union：`{ mode: 'split', tableId, secondaryReady }` 或 `{ mode: 'archive', tableId, trampolinesReady }`。 |

构造器是 **fail-fast** 的：在同步阶段就会校验选项（split / archive 互斥、必填字段、manifest `schema_version`），任何 I/O 之前就能抛错。

`WasmSplitLoader` 是泛型的 —— `new WasmSplitLoader<MyExports>({...})` 会把 `inst.exports` 收窄成你声明的类型。

**Split 模式专属**（与 `archive` 互斥）：

| 选项 | 类型 | 说明 |
|---|---|---|
| `secondary` | `DeferredWasmSource` —— 任何 `WasmSource`、`WebAssembly.Module`、以上二者的 `Promise`，或返回前述任一的零参 thunk | 子包来源。thunk 只在加载真正发生时被调用，天然配合 `strategy: 'on-demand'`。 |
| `manifest`  | `SplitManifest` | 已经解析好的 `split-manifest.json` 对象，请自行 fetch + parse 后再传入。 |
| `strategy`  | `'eager' \| 'lazy' \| 'on-demand'` | 何时开始拉 secondary。默认 `'eager'`。详见上面 "加载策略"。 |

**Archive 模式专属**（与 `secondary` / `manifest` / `strategy` 互斥）：

| 选项 | 类型 | 说明 |
|---|---|---|
| `archive.source`             | `WasmSource` | `WSAR` 归档字节来源 |
| `archive.manifest`           | `ArchiveManifest` | 已解析好的 `archive-manifest.json` 对象（构造器会同步校验 `schema_version`） |
| `archive.trampolineFill`     | `'eager' \| 'incremental' \| 'manual'` | 见上面 "trampolineFill"。默认 `'eager'` |
| `archive.batchSize`          | `number` | 覆盖 manifest 里的 `batch_size` |
| `archive.bodyImports`        | `WebAssembly.Imports` | 额外合并进每一个 body micro-module 的 imports；适用于冷函数需要引用 primary 没 re-export 的宿主函数的场景 |
| `archive.decompressBrotli`   | `(bytes: Uint8Array, uncompressedSize: number) => Uint8Array` | 同步 brotli 解码器；归档是 `per_function_brotli: true` 且宿主没有原生同步 brotli 解码能力时必填 —— 运行时检测到这种情况会打一次性 warning |

### `loader.instantiate()` → `Promise<WasmSplitInstance>`

`WasmSplitInstance` 是**带判别标签的 union**（按 `mode` 收窄）：

```ts
type WasmSplitInstance<T = WebAssembly.Exports> =
  | {
      mode: 'split';
      instance: WebAssembly.Instance;
      exports: T;
      secondaryReady: Promise<void>;
      isSecondaryReady(): boolean;
      loadSecondary(): Promise<void>;
    }
  | {
      mode: 'archive';
      instance: WebAssembly.Instance;
      exports: T;
      secondaryReady: Promise<void>;       // trampoline 填完后 resolve
      isSecondaryReady(): boolean;
      loadSecondary(): Promise<void>;      // 与 secondaryReady 同一 Promise
      archive: WasmArchiveLoader;          // archive 模式下非空
      archiveFillReport: FillTrampolinesReport;
    };
```

- Split 模式：`loadSecondary()` 幂等，后续调用返回同一个在飞的 Promise，不会重复 fetch。
- Archive 模式：`secondaryReady` 的语义变成"按 `trampolineFill` 把 trampoline 填完"；`loadSecondary()` 的返回值与之等价。收窄到 `mode: 'archive'` 之后，`archive` / `archiveFillReport` 必定非空。

### `WasmArchiveLoader`（archive 模式下 `instance.archive`）

| 方法 / 属性 | 说明 |
|---|---|
| `fillTableWithTrampolines(options?)` | 把每个冷槽填上一条 trampoline（按 type signature 复用），返回 `{ compiledModules, filledSlots }`。`async`。`options.incremental: true` 时会在 type group 之间 `await` 到事件循环。 |
| `injectByTableIndexSync(slot)` | 编译 `slot` 所在 batch 的 body micro-module、`new WebAssembly.Instance`、active elem 覆盖所有同 batch 的 slot。**完全同步**，这就是 trampoline 的 `wait` handler 底下调的东西。幂等。 |
| `injectByTableIndex(slot)` | 上一个的 async 包装，方便做预热。 |
| `evictByTableIndex(slot)` | **批级驱逐**：把 `slot` 所在整批的所有 slot 恢复成 trampoline、释放它们共享的 `WebAssembly.Instance` 引用，让 GC 能回收 JIT 产物。成功时返回 `true`。 |
| `handleWait()` | trampoline 的 `wait` import 实现；已经默认接到 primary。 |
| `archive` / `manifest` | 读出解析后的归档 / manifest 元数据。 |

### 错误类型

- **`SecondaryNotReadyError`** —— split 模式下冷函数在 secondary 加载完成之前被调用了。archive 模式永远不会抛这个（注入同步发生）。务必先 `await secondaryReady`。
- **`IncompatiblePrimaryError`** —— primary 没有暴露期望的 `memory` / `table` 等 export。几乎一定是 primary 的构建 `wasm-split` 版本与当前 runtime 不匹配。

## 插桩阶段的辅助工具

当你用 `wasm-split prepare`（profile 采集模式）插桩过一份 wasm 后，产出的模块会 import `wasm_split_prepare.report`，bitmap 模式下还会额外 import `wasm_split_prepare.bitmap`。本包直接内置了对接这两个 import 的小工具：

```ts
import { createPrepareClient } from '@wasm-split/runtime/prepare';

const client = createPrepareClient({
  endpoint: 'http://127.0.0.1:9876/report', // wasm-split collect
  bitmapPages: 1, // 来自 prepare-manifest.json
});

const { instance } = await WebAssembly.instantiate(wasmBytes, {
  env: { /* ... */ },
  wasm_split_prepare: client.imports,
});

// ……把热路径跑一遍……
await client.flush();
```

## 端到端流水线

```
            ┌──────────────────┐
            │ wasm-split       │
1. 插桩     │   prepare        │  产出 instrumented.wasm + prepare-client.js
            └────────┬─────────┘
                     │
                     v
            ┌──────────────────┐
            │ runtime 在       │  用 createPrepareClient → POST /report
            │ 浏览器里跑       │
            └────────┬─────────┘
                     │
                     v
            ┌──────────────────┐
            │ wasm-split       │  累计 fid → hot-funcidx.txt
2. 采集     │   collect        │
            └────────┬─────────┘
                     │
                     v
            ┌──────────────────┐
            │ wasm-split       │  cold = local − hot
3. 分包     │   split          │  split 模式：primary.wasm + secondary.wasm
            │                  │  archive 模式：primary.archive.wasm +
            │                  │                 func_archive.bin
            └────────┬─────────┘
                     │
                     v
            ┌──────────────────┐
            │ WasmSplitLoader  │
4. 上线     │   生产环境加载   │
            └──────────────────┘
```

## 兼容性

- 所有 evergreen 浏览器（Chrome / Edge / Firefox / Safari）均支持 `WebAssembly.instantiateStreaming`。
- Node 18+（用于 SSR / 测试）。当流式接口在 Node-风格 response 上失败时会自动降级到 `WebAssembly.instantiate(arrayBuffer)`。

## 许可证

MIT.
