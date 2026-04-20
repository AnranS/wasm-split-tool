# wasm-split

> 把一个大的 `.wasm` 拆成**首包（primary）**和**子包（secondary）**：首包立即启动，子包在后台流式加载；两者共享 memory、table 和 global。启动时只传输必要的代码，剩下的边用边下。

[English](./README.md) · **简体中文**

[![license: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](./LICENSE)
[![rust 1.85+](https://img.shields.io/badge/rust-1.85%2B%20%7C%20edition%202024-orange.svg)](./Cargo.toml)
[![tests](https://img.shields.io/badge/tests-13%20rust%20%2B%2015%20ts-brightgreen)](#%E6%B5%8B%E8%AF%95)

这是 [微信小游戏分包机制](https://developers.weixin.qq.com/miniprogram/dev/framework/subpackages/)（服务着数亿终端上的 Unity WebGL 实包）的 Rust 复刻。技术本身并不局限于微信 —— 任何一个"大 wasm + 有明显冷热边界"的场景都可以用。

**亮点**

- 在参考 Unity 实包（51 MB 原始 wasm）上，产出的 primary / secondary 与微信线上包 **模块图一致，brotli 体积误差 ±0.2 %**。
- **profile-driven** 闭环：`prepare` 给 wasm 插桩，`collect` 起本地 HTTP 收集器，`split --hot-list` 把热函数集合反推出冷集合再分包 —— 不需要手工维护列表。
- 配套 TypeScript 运行时 [`@wasm-split/runtime`](./runtime)：负责在浏览器侧串起加载、trampoline 和 profile 上报。
- 在 51 MB Unity wasm 上 split wall-clock **约 2.6 秒**（parser 和 builder 做了双线程流水线）。

---

## 目录

- [工作原理](#%E5%B7%A5%E4%BD%9C%E5%8E%9F%E7%90%86)
- [完整工作流](#%E5%AE%8C%E6%95%B4%E5%B7%A5%E4%BD%9C%E6%B5%81)
- [安装](#%E5%AE%89%E8%A3%85)
- [快速上手（手写分包清单）](#%E5%BF%AB%E9%80%9F%E4%B8%8A%E6%89%8B%E6%89%8B%E5%86%99%E5%88%86%E5%8C%85%E6%B8%85%E5%8D%95)
- [基于 profile 的分包](#%E5%9F%BA%E4%BA%8E-profile-%E7%9A%84%E5%88%86%E5%8C%85)
- [浏览器运行时](#%E6%B5%8F%E8%A7%88%E5%99%A8%E8%BF%90%E8%A1%8C%E6%97%B6)
- [CLI 参考](#cli-%E5%8F%82%E8%80%83)
- [Manifest 结构](#manifest-%E7%BB%93%E6%9E%84)
- [运行时契约](#%E8%BF%90%E8%A1%8C%E6%97%B6%E5%A5%91%E7%BA%A6)
- [复刻了什么，又故意留下了什么](#%E5%A4%8D%E5%88%BB%E4%BA%86%E4%BB%80%E4%B9%88%E5%8F%88%E6%95%85%E6%84%8F%E7%95%99%E4%B8%8B%E4%BA%86%E4%BB%80%E4%B9%88)
- [边界条件 / 不变量](#%E8%BE%B9%E7%95%8C%E6%9D%A1%E4%BB%B6--%E4%B8%8D%E5%8F%98%E9%87%8F)
- [性能](#%E6%80%A7%E8%83%BD)
- [仓库结构](#%E4%BB%93%E5%BA%93%E7%BB%93%E6%9E%84)
- [测试](#%E6%B5%8B%E8%AF%95)
- [贡献](#%E8%B4%A1%E7%8C%AE)
- [许可证](#%E8%AE%B8%E5%8F%AF%E8%AF%81)

---

## 工作原理

两个 wasm 模块只要都 import 同一份 `Memory`、同一份 `Table`、同一批可变 `Global`，就能共享运行时状态。WebAssembly 1.0 起就支持这种玩法：

- **Table** 是以下标寻址的 `funcref` 表。secondary 通过 active `elem` 段，在自己实例化时把 primary 预先填好的 trampoline 槽位覆盖成真正的函数。之后一条普通的 `call_indirect i` 就落在 secondary 里的真正实现上。
- **Memory** 共享 —— 原有的堆、数据段、shadow stack、Unity allocator 状态全部保留。secondary 自己不再声明 data 段。
- 像 `__stack_pointer` 这种可变 **global** 必须共享，不能各自拷贝一份，否则两个模块就在各自的栈上算东西了。

当 primary 需要在 secondary 加载完成**之前**就调用某个冷函数时，分包工具会把冷函数的函数体替换成一段 trampoline stub：

```wat
(func $cold_fn_stub (param $a i32) (param $b i32) (result i32)
  i32.const TABLE_INDEX
  global.set $__wasm_split_waitTableId    ;; 告诉 JS 要哪个 table 槽
  call $wasm_split.wait                   ;; JS：加载 secondary，然后 block
  local.get $a                            ;; 参数重新压栈
  local.get $b
  i32.const TABLE_INDEX
  call_indirect (type $orig_type))        ;; 二次尝试 —— 打到真正的实现
```

JS 宿主提供的 `wasm_split.wait` 负责把 secondary 拉下来并实例化。微信那边用 `wx.createSignal()` **同步地卡住 JS 事件循环**等子包下完，所以 trampoline 能同步返回。浏览器没有同步阻塞能力，所以本仓自带的 [`@wasm-split/runtime`](./runtime) loader 会在 primary 实例化的同时并行拉 secondary，并暴露一个 `secondaryReady: Promise<void>`，由调用方在进入纯冷 UI 之前 `await` 一下。

## 完整工作流

```
┌──────────────┐    插桩              ┌───────────────────────┐
│ original.wasm├────────────────────►│ instrumented.wasm     │
└──────┬───────┘   `prepare`         │ + prepare-client.js   │
       │                             └──────────┬────────────┘
       │                                        │ 在浏览器 /
       │                                        │ 微信 / Node 里跑
       │                                        ▼
       │                             ┌───────────────────────┐
       │                             │ POST /report 批量上报 │
       │                             │ (Uint32Array of fids) │
       │                             └──────────┬────────────┘
       │                                        │
       │                             ┌──────────▼────────────┐
       │                             │ wasm-split collect    │
       │                             │ （本地 HTTP 接收端）  │
       │                             └──────────┬────────────┘
       │                                        │ Ctrl-C / /finalize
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
                                     │ （生产环境里加载）    │
                                     └───────────────────────┘
```

如果你已经知道哪些函数是冷的（比如编译器输出的清单、或者靠符号前缀推断），可以跳过 `prepare` / `collect`，直接给 `split` 一份冷函数清单即可。

## 安装

目前还没有预编译 release，从源码构建：

```bash
git clone <this-repo>
cd wasm-split
cargo build --release --bin wasm-split
# 产物在 ./target/release/wasm-split

# 可选：浏览器运行时
cd runtime && npm install && npm run build
```

最低工具链要求：

- Rust 1.85+（edition 2024，对应 `Cargo.toml` 里的 `rust-version`）
- Node 18+（只有在用 runtime 包时才需要）

## 快速上手（手写分包清单）

当你已经知道哪些是冷函数：

```bash
# 把 demo .wat 编译成 .wasm（保留函数名，便于阅读）
wat2wasm --debug-names examples/demo.wat -o /tmp/demo.wasm

./target/release/wasm-split split \
  --input          /tmp/demo.wasm \
  --split-list     examples/demo.split.txt \
  --primary-out    /tmp/primary.wasm \
  --secondary-out  /tmp/secondary.wasm \
  --manifest-out   /tmp/split.json
```

分包清单是纯文本，每行一项（`#` 开头是注释）。支持三种表达：

- **十进制函数下标**（`42`）—— 最稳定的形式；能抗 name section 被 strip 掉，也是 profile 流水线输出的格式。
- **`0x` 前缀十六进制下标**（`0x2a`）。
- **name section 里的函数名**（`cold_a`）—— 开发期手写时最顺手。

三种写法可以在同一文件里混用。选中的函数必须是**本地函数**（不是 imported），且必须已经在间接调用表中有槽位。如果链接器没把它放进 table，工具会直接报错并提示如何修。

## 基于 profile 的分包

与其手写分包清单，不如给 wasm 插桩，跑一遍热路径，让工具自己算出冷集合。

```bash
# 1. 插桩：每个本地函数一次性把自己的 funcidx 报出来（bitmap 模式）
./target/release/wasm-split prepare \
  --input        my-app.wasm \
  --output       my-app.instrumented.wasm \
  --manifest-out prepare-manifest.json \
  --client-js-out prepare-client.js \
  --mode         bitmap

# 2. 起一个本地 HTTP 收集器
./target/release/wasm-split collect \
  --listen 127.0.0.1:9876 \
  --out    hot-funcidx.txt
# ……在另一个终端：用 prepare-client.js 把 my-app.instrumented.wasm
# 跑在你的浏览器 / 微信 / Node 宿主里（runtime/src/prepare.ts 有一份
# 可直接复用的 TypeScript 版本）。
# 完事后 Ctrl-C 或 POST /finalize。

# 3. 用采集到的热函数清单反推出冷集合再分包
./target/release/wasm-split split \
  --input         my-app.wasm \
  --hot-list      hot-funcidx.txt \
  --primary-out   primary.wasm \
  --secondary-out secondary.wasm \
  --manifest-out  split-manifest.json
```

`prepare` 支持两种上报模式：

| 模式     | 行为 | 使用场景 |
| -------- | ---- | -------- |
| `bitmap` | 在 wasm 内部通过第二个 imported `Memory` 做 bitmap 去重，JS 侧每个 fid **最多** 看到一次 | 推荐；对宿主开销最小 |
| `every`  | JS 看到每一次进入，去重自己做 | 需要调用次数统计；或者运行时不支持导入第二块 memory |

收集器的落盘格式可以用 `--format text | u32-le | bitmap` 切换（见 [CLI 参考](#cli-%E5%8F%82%E8%80%83)）。只有 `text` 格式能被 `split --hot-list` 直接读回。

## 浏览器运行时

[`@wasm-split/runtime`](./runtime) 是一个小的 TypeScript 包，负责 JS 这一侧的契约实现 —— `WasmSplitLoader` 类管好 trampoline 导入、在后台拉 secondary、并把冷路径事件暴露给业务。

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

exports.bootstrap();           // 热路径：立即可调
await secondaryReady;          // 冷路径：先 await 再调
exports.openPlayerInventory();
```

三种加载模式，共用一套 API：

- **`eager`** *(默认)* —— secondary 与 primary 并行拉取并实例化。冷 UI 在 `secondaryReady` 之前应当被拦住。
- **`lazy`** —— 只有当你自己主动调 `loadSecondary()` 时才开始加载。**业务自己有预加载流水线**（按路由预拉、`<link rel=prefetch>`、Service Worker 等）时用这个。
- **`on-demand`** —— 不预拉。第一次 cold stub 命中时自动在后台 kick 一次 `loadSecondary()`；那一次调用本身仍然会抛 `SecondaryNotReadyError`（wasm 是同步的，堵不住），但所有 `await secondaryReady` 的地方会在加载完成后解锁。

`secondary` 并不局限于 URL —— 任何 `WasmSource`、已 `compileStreaming` 好的 `WebAssembly.Module`、`Promise` 包裹的前两者、或返回上述任一的零参 thunk 都可以直接传进来。这样宿主自己的预加载就能把**已经在飞的 fetch** 或**已编译好的 Module** 交给 loader，不会触发第二次网络请求。完整 API 见 [`runtime/README.md`](./runtime/README.md)（[中文版](./runtime/README.zh-CN.md)）。

## CLI 参考

```
wasm-split <SUBCOMMAND>

  split     把 wasm 拆成 primary + secondary
            （接受冷清单或热清单，二选一，互斥）
  prepare   给 wasm 插桩：每个本地函数把自己的 funcidx 上报给 JS 回调
            ，配合 `collect` 使用
  collect   起一个本地 HTTP 收集器，吃进已插桩 wasm 上报的 funcidx
            批次并写出热清单文件
```

### `wasm-split split`

| 参数                         | 默认                     | 说明 |
| ---------------------------- | ------------------------ | ---- |
| `-i, --input <path>`         | *必填*                   | 输入 wasm |
| `-l, --split-list <path>`    | —                        | 冷函数清单（funcidx / name）；与 `--hot-list` 互斥 |
| `--hot-list <path>`          | —                        | 热函数清单；cold 集合按 `all_local − hot` 反推 |
| `--primary-out <path>`       | `primary.wasm`           | |
| `--secondary-out <path>`     | `secondary.wasm`         | |
| `--manifest-out <path>`      | `split-manifest.json`    | |
| `--strict-cold-to-hot`       | off                      | 冷函数直接调用热内部函数时报错（默认是改写成 `call_indirect` 间接调用） |
| `--keep-custom-sections`     | off                      | 在两份产物里都保留 `name`、`producers` 等 custom section |

### `wasm-split prepare`

| 参数                         | 默认                       | 说明 |
| ---------------------------- | -------------------------- | ---- |
| `-i, --input <path>`         | *必填*                     | |
| `-o, --output <path>`        | `instrumented.wasm`        | |
| `--mode <bitmap\|every>`     | `bitmap`                   | |
| `--manifest-out <path>`      | `prepare-manifest.json`    | 计数 + bitmap 尺寸 |
| `--client-js-out <path>`     | `prepare-client.js`        | 原生 JS 宿主对接片段 |
| `--default-endpoint <url>`   | `http://127.0.0.1:9876/report` | 烘焙进上面那份 JS 片段里的默认上报地址 |

### `wasm-split collect`

| 参数                                | 默认                     | 说明 |
| ----------------------------------- | ------------------------ | ---- |
| `--listen <host:port>`              | `127.0.0.1:9876`         | |
| `-o, --out <path>`                  | `hot-funcidx.txt`        | |
| `--summary-out <path>`              | `collect-summary.json`   | 本次会话的统计信息 |
| `--flush-interval-ms <n>`           | `5000`                   | `0` = 禁用周期性刷盘 |
| `--format <text\|u32-le\|bitmap>`   | `text`                   | 只有 `text` 可以被 `split --hot-list` 直接读回 |
| `--bitmap-total-funcs <n>`          | —                        | 稳定 bitmap 尺寸，从 `prepare-manifest.json` 的 `total_local_funcs` 填入 |

HTTP 接口：

| endpoint          | 用途 |
| ----------------- | ---- |
| `POST /report`    | body = `Uint32Array` funcidx 批次；累计去重 |
| `GET  /stats`     | 返回 JSON `{ unique, batches, bytes }` |
| `GET  /health`    | `200 ok` |
| `POST /finalize`  | 强制刷盘、写 summary、退出码 0 |

## Manifest 结构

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

当输入 wasm 被 strip 过时，`name` 字段不存在，`label` 退化成 `"#1"`、`"#2"` 之类的占位。

## 运行时契约

**Primary 需要的导入**（由 splitter 写进 primary，要求 JS 宿主提供）：

| import                                  | 类型              |
| --------------------------------------- | ----------------- |
| `wasm_split.wait`                       | `() -> ()`        |
| `wasm_split.__wasm_split_waitTableId`   | `i32 mut global`  |

**Primary 新增的导出**（在 primary 原有导出之上额外注入）：

| export           | 类型     | 谁来消费  |
| ---------------- | -------- | --------- |
| `memory`         | memory   | secondary |
| `table`          | table    | secondary |
| `__global_<n>`   | global   | secondary |

Secondary 把上面这批东西在 `primary` 命名空间下镜像 import，同时也 import 那对 `wasm_split.{wait, __wasm_split_waitTableId}`（为了和微信的布局对称而保留；从 secondary 的视角看 `wait` 永远是 no-op）。

## 复刻了什么，又故意留下了什么

| 微信那边的特性                                    | 这个工具 |
| ------------------------------------------------- | -------- |
| 两个模块共享 memory + table + global              | ✅ |
| 冷函数 trampoline（`wasm_split.wait`）            | ✅ |
| secondary 加载时用 active elem 覆盖 table 槽位    | ✅ |
| profile 驱动的冷热划分                            | ✅（`prepare` + `collect` + `split --hot-list`） |
| `wx.createSignal()` 风格的同步阻塞                | ❌（运行时改成预拉取；否则抛 `SecondaryNotReadyError`） |
| 逐函数 JIT 补丁（iOS HP 模式）                    | ❌ |
| 性能上报 / 卡顿分类                               | ❌ |

## 边界条件 / 不变量

- 输入 wasm 必须**恰好只有一个 table**（典型 Rust / Emscripten / Unity 产物都满足）。
- 冷函数必须已经在某个 active element 段里（且 offset 是常量 `i32`）有槽位。如果不满足，工具会直接报错；修法一般是在某处拿一下这个函数的地址，让链接器把它写进 table。
- 选中函数的规范形式是**函数下标**。按函数名选中只在 name section 还在时有效。
- 默认情况下，冷函数直接调用热内部函数这种跨域直接调用会被改写成走共享 table 的 `call_indirect`（和微信 splitter 在真实 Unity 包上的行为一致）。传 `--strict-cold-to-hot` 会改成报错 —— 作为一次正确性审计很有用。
- 所有 defined global 都会被 primary 以 `__global_<n>` 的名字重新导出，secondary 用同样的名字 import 回来。
- 以 `ref.func` 表达式（而不是普通函数下标列表）写的 element 段暂时不处理。Emscripten / rustc 默认不会产出这种形式。
- 热函数的函数体在 secondary 里是 **整个删除**（cold→hot 调用改写后 secondary 就不再直接引用它们了，table 槽位也归 primary 管），不需要另外 vacuum。

## 性能

在参考 51 MB Unity WebGL wasm 上的 split wall-clock（Apple M 系列，`cargo build --release`）：

| 阶段                                         | 时间   |
| -------------------------------------------- | ------ |
| parse + analyze + 双半 build（流水线并行）   | **~2.6 秒** |
| `prepare --mode bitmap`                      | **~2.3 秒**，102 928 个函数插桩，体积 +6.9 % |
| `prepare --mode every`                       | **~2.2 秒**，102 928 个函数插桩，体积 +1.7 % |

同一份输入下，primary+secondary 的 brotli 体积相对微信线上包 **±0.2 %**，模块图一致。

## 仓库结构

```
wasm-split-tool/              仓库根目录（也是 Rust crate 根）
├── Cargo.toml
├── src/
│   ├── lib.rs                公共 API
│   ├── main.rs               CLI（clap subcommand）
│   ├── bin/wx-inspect.rs     debug 工具：并排对比两份 wasm
│   ├── splitter.rs           主编排 + manifest（双线程流水线构建）
│   ├── analyze.rs            冷集合解析
│   ├── primary.rs            primary 构造器（trampoline stub、导出）
│   ├── secondary.rs          secondary 构造器（imports、elem 改写）
│   ├── prepare.rs            插桩实现
│   └── collect.rs            本地 HTTP 收集器
├── examples/
│   ├── demo.wat              最小 4 函数样例
│   ├── demo.split.txt        冷清单（按名字，便于阅读）
│   └── demo.split.funcidx.txt  同一份冷清单，但按 funcidx
├── tests/
│   ├── end_to_end.rs         拆 demo.wat 再用 wasmi 跑两半
│   └── prepare_collect.rs    插桩 → 跑 → 采集 → 再拆的 round-trip
└── runtime/                  @wasm-split/runtime（TS/ESM npm 包）
    ├── package.json
    ├── src/
    │   ├── loader.ts         WasmSplitLoader（eager / lazy / on-demand）
    │   ├── prepare.ts        createPrepareClient（Uint32Array 批量上报）
    │   ├── manifest.ts       SplitManifest 类型
    │   └── errors.ts
    ├── test/                 vitest；fixture 是真实的 primary/secondary wasm
    └── examples/browser-vanilla/  手写 HTML/JS demo
```

## 测试

```bash
# Rust — 3 个 suite 共 13 个测试
cargo test --release

# TypeScript runtime — 15 个测试
cd runtime && npm install && npm test
```

**Rust suite**

- `tests/end_to_end.rs`（×4）—— 分包正确性。拆 `demo.wat`、在 wasmi 里实例化双半、断言 trampoline 在预期的时机触发，以及各种"该拒绝就拒绝"的路径。
- `tests/prepare_collect.rs`（×4）—— profile 全链路。在 bitmap 和 every 两种模式下插桩、在 wasmi 里跑完、采集热集合、反推 `cold = local − hot`、再拆一次。
- `src/collect.rs` 单元测试（×5）—— 热清单落盘格式（`text` round-trip、`u32-le` 排序、`bitmap` 位图打包、溢出、续跑加载语义）。

**TS suite**

- `runtime/test/loader.test.ts`（×9）—— `WasmSplitLoader` 在三种 strategy（`eager` / `lazy` / `on-demand`）下的行为、`SecondaryNotReadyError`、`onColdHit` 上报钩子、`loadSecondary` 幂等性、宿主预加载入口（`WebAssembly.Module`、在飞的 `Promise<ArrayBuffer>`、thunk）、用户 imports 合并。
- `runtime/test/prepare.test.ts`（×6）—— `createPrepareClient` 的批量、周期刷写顺序、i32↔u32 coerce、bitmap 分配、刷写失败上报。

## 贡献

欢迎 PR，几点约定：

- 请保持 `cargo test --release` 和 `cd runtime && npm test` 全绿。新增行为请同时加对应测试。
- Rust 代码请 `cargo fmt`。`cargo clippy` 现在还是有些噪音 —— 帮助减少 lint 的 PR 非常欢迎，但请不要在新代码里引入新的 lint。
- 分包器刻意保守：宁可早报错，也不要产出一个运行时才 trap 的 wasm。遇到"新输入形态让 checker 误判"时，**改 checker 让它认识这种形态**，而不是放松不变量。
- 报 bug 时最好带一个最小 `.wat` reproduce（以及你用的 `wasm-split` 命令行）—— 比十段文字描述都管用。

## 许可证

MIT.
