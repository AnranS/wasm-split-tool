# `@wasm-split/runtime`

[English](./README.md) · **简体中文**

[`wasm-split`](..)（[中文主页](../README.zh-CN.md)）工具链的浏览器运行时 —— 生成 primary / secondary wasm 双半的 Rust CLI 在本仓库的上一层目录里。

`wasm-split` 把一个 `.wasm` 切成立即启动的**首包（primary）**和延迟加载的**子包（secondary）**：两者共享 memory / table / global。这个包就是把两者粘合起来的 JS 胶水 —— 提供 primary 期望的 trampoline imports、在后台拉 secondary、并以 primary 的实例状态去实例化 secondary。

## 安装

```bash
npm install @wasm-split/runtime
```

ESM 优先，也提供 CJS。主要面向浏览器（用到 `WebAssembly.instantiateStreaming` / `fetch` 等）。Node 18+ 也能跑（用于测试 / SSR）。

## 快速上手

```ts
import { WasmSplitLoader } from '@wasm-split/runtime';

const loader = new WasmSplitLoader({
  primary:   '/dist/primary.wasm',
  secondary: '/dist/secondary.wasm',
  manifest:  '/dist/split-manifest.json',
  strategy: 'eager', // 详见下面 "加载策略"
  imports: {
    env: {
      // ……原始 wasm 本来就需要的 env imports
    },
  },
});

const { exports, secondaryReady } = await loader.instantiate();

// 热路径立即可调
exports.bootstrap();

// 冷 UI 要在 `secondaryReady` 之前拦住 —— 提前调冷函数会抛
// `SecondaryNotReadyError`。（浏览器无法把同步 wasm 调用堵在一个
// 异步 fetch 上，所以这一步没法自动 recover。）
await secondaryReady;
exports.openPlayerInventory();
```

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

| 选项 | 类型 | 说明 |
|---|---|---|
| `primary`   | `WasmSource`（`string \| URL \| Response \| Promise<Response> \| ArrayBuffer \| Uint8Array`） | 主包来源。始终主动 fetch。 |
| `secondary` | `DeferredWasmSource` —— 任何 `WasmSource`、`WebAssembly.Module`、以上二者的 `Promise`，或返回前述任一的零参 thunk | 子包来源。thunk 只在加载真正发生时被调用，天然配合 `strategy: 'on-demand'`。 |
| `manifest`  | `SplitManifest \| WasmSource` | 已解析好的 `split-manifest.json` 对象，或指向它的 URL / Response / bytes。 |
| `strategy`  | `'eager' \| 'lazy' \| 'on-demand'` | 何时开始拉 secondary。默认 `'eager'`。详见上面 "加载策略"。 |
| `imports`   | `WebAssembly.Imports` | 传给 primary 的用户 imports。 |
| `fetch`     | `typeof fetch` | 自定义 fetch —— 测试里会用。 |
| `onColdHit` | `(tableId, ready) => void` | 每次 stub 触发都会打一次的遥测钩子。适合发现"不该进冷路径的地方居然进了"、也方便自行在里面再触发一次 `loadSecondary()`。 |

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

`loadSecondary()` 幂等：后续调用返回同一个在飞的 Promise，不会重复 fetch。

### 错误类型

- **`SecondaryNotReadyError`** —— 冷函数在 secondary 加载完成之前被调用了。务必先 `await secondaryReady`。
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
3. 分包     │   split          │  产出 primary.wasm + secondary.wasm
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
