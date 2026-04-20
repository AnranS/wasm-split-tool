# wasm-split

> 把一个大的 `.wasm` 拆成**首包（primary）**和**子包（secondary）**：首包立即启动，子包在后台流式加载；两者共享 memory、table 和 global。启动时只传输必要的代码，剩下的边用边下。

[English](./README.md) · **简体中文**

[![license: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](./LICENSE)
[![rust 1.85+](https://img.shields.io/badge/rust-1.85%2B%20%7C%20edition%202024-orange.svg)](./Cargo.toml)
[![tests](https://img.shields.io/badge/tests-16%20rust%20%2B%2027%20ts-brightgreen)](#%E6%B5%8B%E8%AF%95)

这是 [微信小游戏分包机制](https://developers.weixin.qq.com/miniprogram/dev/framework/subpackages/)（服务着数亿终端上的 Unity WebGL 实包）的 Rust 复刻。技术本身并不局限于微信 —— 任何一个"大 wasm + 有明显冷热边界"的场景都可以用。

**亮点**

- 在参考 Unity 实包（51 MB 原始 wasm）上，产出的 primary / secondary 与微信线上包 **模块图一致，brotli 体积误差 ±0.2 %**。
- **两种分包模式**：经典 `split`（primary + secondary 双 wasm）和 `archive`（primary + 冷函数归档）。archive 模式复刻微信 iOS 高性能（wasmcode2）链路 —— 冷函数**按需、逐个**实例化成 micro-module，JIT 永远不会一次性编译整个冷集合，专治 iOS WKWebView 的内存尖峰。
- **profile-driven** 闭环：`prepare` 给 wasm 插桩，`collect` 起本地 HTTP 收集器，`split --hot-list` / `archive --hot-list` 把热函数集合反推出冷集合再分包 —— 不需要手工维护列表。
- 配套 TypeScript 运行时 [`@wasm-split/runtime`](./runtime)：负责在浏览器侧串起加载、trampoline 和 profile 上报；archive 模式下还负责按需拼 micro-module、注入到共享 table、以及批次驱逐。
- 在 51 MB Unity wasm 上 split wall-clock **约 2.6 秒**（parser 和 builder 做了双线程流水线）。

---

## 目录

- [工作原理](#%E5%B7%A5%E4%BD%9C%E5%8E%9F%E7%90%86)
- [两种模式对比](#%E4%B8%A4%E7%A7%8D%E6%A8%A1%E5%BC%8F%E5%AF%B9%E6%AF%94)
- [完整工作流](#%E5%AE%8C%E6%95%B4%E5%B7%A5%E4%BD%9C%E6%B5%81)
- [安装](#%E5%AE%89%E8%A3%85)
- [快速上手（手写分包清单）](#%E5%BF%AB%E9%80%9F%E4%B8%8A%E6%89%8B%E6%89%8B%E5%86%99%E5%88%86%E5%8C%85%E6%B8%85%E5%8D%95)
- [Archive 模式（iOS WebView）](#archive-%E6%A8%A1%E5%BC%8Fios-webview)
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
- [从 0.0.x 迁移](#%E4%BB%8E-00x-%E8%BF%81%E7%A7%BB)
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

## 两种模式对比

| 维度 | `split`（经典） | `archive`（wasmcode2） |
| --- | --- | --- |
| **构建产物** | `primary.wasm` + `secondary.wasm` + `split-manifest.json` | `primary.wasm` + `func_archive.bin` + `archive-manifest.json` |
| **冷包形态** | 一整个 wasm 模块 | 一份二进制归档（magic `WSAR`）：里面是 Type/Import section + 每个冷函数的 body bytes（可选 brotli 逐函数压缩） |
| **首次冷调用** | 需要等 secondary 下载并 `WebAssembly.instantiate` 完成 | JS 侧同步从归档抽出这一条（或这一批）函数体、拼出 micro-module、`new WebAssembly.Instance`，立刻通过 active `elem` 段覆盖 table 槽位。wasm 调用同步返回。 |
| **编译粒度** | secondary 整包一次性 JIT | 逐函数（或按 `batch_size` 一批）JIT，冷集合从不会被整体编译 |
| **运行期内存峰值** | 整个 secondary 编译产物常驻 | 只有已触达的 batch 的 `WebAssembly.Instance` 在内存里；未触达的冷函数只占"压缩字节 + 索引"这点空间；还可以 `evictByTableIndex()` 主动驱逐整批 |
| **冷首调延迟** | 一次大型 download + compile（毫秒~几十毫秒） | per-batch micro-module 编译（微秒~毫秒级） |
| **典型场景** | 通用 web / Android / 桌面；宿主内存充裕 | iOS WKWebView / JSC；Watchdog 敏感场景 |
| **CLI** | `wasm-split split …` | `wasm-split archive …` |
| **Runtime API** | `new WasmSplitLoader({ secondary, manifest })` | `new WasmSplitLoader({ archive: { source, manifest } })` |

两种模式 primary 的 trampoline stub 略有不同：`split` 模式下 stub 会 `call $wasm_split.wait`（JS 把整包拉下来实例化、trampoline 之后的 `call_indirect` 命中真正的冷函数）；`archive` 模式下 stub 只 `global.set $waitTableId` + `call_indirect`，第一次命中的是运行时拼出来的 per-type **trampoline micro-module**，trampoline 自己再 `call $wait` 把 JS 唤起来做 per-batch 注入 —— 这样冷函数能在一次同步调用内完成"触发 → 编译 → 执行"。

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
  --input       /tmp/demo.wasm \
  --cold-list   examples/demo.split.txt \
  --output-dir  /tmp/demo-split
# 产出：/tmp/demo-split/{primary.wasm, secondary.wasm, split-manifest.json}
```

`--cold-list` 是现在推荐的名字（旧的 `--split-list` 保留为 alias）；
`--output-dir` 会把所有产物按默认文件名写到同一目录，单独的
`--primary-out` / `--secondary-out` / `--manifest-out` 仍可按需覆盖。
加 `--json` 可以输出机器可读的 JSON 摘要，方便 CI。

分包清单是纯文本，每行一项（`#` 开头是注释）。支持三种表达：

- **十进制函数下标**（`42`）—— 最稳定的形式；能抗 name section 被 strip 掉，也是 profile 流水线输出的格式。
- **`0x` 前缀十六进制下标**（`0x2a`）。
- **name section 里的函数名**（`cold_a`）—— 开发期手写时最顺手。

三种写法可以在同一文件里混用。选中的函数必须是**本地函数**（不是 imported），且必须已经在间接调用表中有槽位。如果链接器没把它放进 table，工具会直接报错并提示如何修。

> 想看完整的端到端用例？[`examples/`](./examples/) 下统一整合了两类示例：四份可直接跑的 shell 脚本——`01-split-manual.sh`、`02-archive-mode.sh`（brotli / batch-size 对比）、`03-profile-driven.sh`（跑通 prepare → collect → split 全链路），以及 [`04-complex-demo.sh`](./examples/04-complex-demo.sh)：用更丰满的 [`game.wat`](./examples/game.wat)（12 函数、4 种冷类型签名、cold→hot + cold→cold 改写、多 batch 档案、evict + 重注入）做端到端，再调用 [`game-verify.mjs`](./examples/game-verify.mjs) 对每个导出的返回值逐个 `assert`；外加三份运行时 demo——[`browser-vanilla`](./examples/browser-vanilla)（split 模式）、[`browser-archive`](./examples/browser-archive)（archive 模式，带 `trampolineFill` 切换与驱逐按钮）、[`node-load`](./examples/node-load)（Node 端编程式加载，两种模式都跑）。

## Archive 模式（iOS WebView）

iOS WKWebView 的 JavaScriptCore 会在 `WebAssembly.instantiate` 时**立刻编译整个模块**，一个 ~20 MB 的 secondary wasm 在实例化瞬间常驻内存 ×10，很容易触发 Watchdog 杀进程。微信 iOS 高性能模式（wasmcode2）的做法是：**把冷函数的函数体单独归档，运行时按需把单个函数拼成一个 micro-module 再编译**，JIT 从来不会一次性看到全部冷代码。本仓完整复刻了这条链路。

### 构建

```bash
wat2wasm --debug-names examples/demo.wat -o /tmp/demo.wasm

./target/release/wasm-split archive \
  --input      /tmp/demo.wasm \
  --cold-list  examples/demo.split.txt \
  --output-dir /tmp/demo-archive
  # 产出：/tmp/demo-archive/{primary.archive.wasm, func_archive.bin, archive-manifest.json}
  # 可选：--batch-size 32 --brotli-quality 6 --no-compress
  #        --strict-cold-to-hot（默认会把直接 cold→hot 改写成 call_indirect，
  #                              加这个 flag 就让 CLI 直接报错而不是改写）
```

产出**三份文件**：

- `primary.archive.wasm` —— 首包。和 `split` 模式的 primary 基本一致，但 trampoline stub 不 `call wait`，只 `global.set waitTableId; call_indirect`（见上一节对比表）。archive 模式默认文件名与 split 模式不同，方便两种模式共用同一个 `--output-dir` 而不互相覆盖。
- `func_archive.bin` —— 自定义二进制归档（magic `WSAR`），包含：头（版本 + flags + table_size + batch_size）、原样 Type section、原样 Import section、紧凑 type 签名表、索引表（每条冷函数：tableIndex / typeIndex / bodyOffset / uncompressedSize / storedSize），以及函数体数据区（默认每函数独立 brotli 压缩）。`src/archive.rs` / `runtime/src/archive-format.ts` 两侧字节级对齐。
- `archive-manifest.json` —— 供运行时使用的清单（`schema_version`、`tool_version`、冷函数槽位映射、`batch_size`、是否 brotli 等）。**命名空间字段不在 manifest 里**——它们是 CLI / runtime 共享的硬编码协议常量。

### 运行时（浏览器）

```ts
import { WasmSplitLoader } from '@wasm-split/runtime';

// archive.manifest 必须是已解析好的对象：runtime 构造器会在同步阶段
// 校验 schema_version / 必填项，让版本错配尽早失败。
const archiveManifest = await fetch('/dist/archive-manifest.json').then((r) =>
  r.json(),
);

const loader = new WasmSplitLoader<MyExports>({
  primary: '/dist/primary.archive.wasm',
  archive: {
    source:         '/dist/func_archive.bin',
    manifest:       archiveManifest,
    trampolineFill: 'eager',  // 或 'incremental' / 'manual'
    // 如果用了 --brotli（默认）：iOS 17 以下得自己塞一个同步 brotli 解码器
    // decompressBrotli: (bytes, uncompressedSize) => myBrotli.decode(bytes),
  },
  imports: { env: { /* ... */ } },
  onColdHit: (ev) => {
    // ev 是带判别标签的 union，用 ev.mode 收窄即可拿到 archive 独有字段。
    if (ev.mode === 'archive') telemetry.coldArchiveHit(ev.tableId);
  },
});

const inst = await loader.instantiate();
// inst 也是判别 union（mode: 'split' | 'archive'），收窄后才能访问
// archive 模式独有的 archive / archiveFillReport。
if (inst.mode !== 'archive') throw new Error('unreachable');

await inst.secondaryReady;                 // 所有 cold 槽的 trampoline 已就位
inst.exports.call_cold_a(5);               // 首次触发 → 同步注入 → 执行 → 返回 500

// 进阶：主动驱逐已注入的冷函数批次（释放 Instance，让 GC 回收 JIT 产物）
inst.archive.evictByTableIndex(1);         // 整批（同一 Instance）一起恢复成 trampoline
```

三种 `trampolineFill`：

| 策略 | trampoline 填充时机 | 适用场景 |
| --- | --- | --- |
| `eager`（默认） | `instantiate()` 返回前同步填满 | 简单、可预测 |
| `incremental` | 后台按 type 分组异步填，`await yield` 到事件循环 | 低端 iOS：~100 个 trampoline 全部同步编译可能爆一两帧预算 |
| `manual` | 完全不填，由业务自己调 `archive.fillTableWithTrampolines()` / `injectByTableIndex()` | 需要超细粒度控制（仅预热某一路径）时 |

### 调参建议

- **`--batch-size`**（默认 32）：一个 `WebAssembly.Instance` 里装几个冷函数体。越小 ⇒ 首次调用带起来的代码越少、内存越好看；越大 ⇒ per-Instance JIT 元数据摊薄越充分。iOS 实测 16~64 通常是甜区。必须 `>= 1`；想要「一个函数一个 Instance」就显式传 `--batch-size 1`。
- **`--brotli-quality`**（默认 6）：每个冷函数体独立 brotli 压缩。6 在压缩率和构建时间之间比较平衡，上线包可以给到 9~11。
- **`--no-compress`**：关掉 brotli。归档体积大 ~2×，但运行时**完全免解压**，也绕开 iOS 17 以下没有 `DecompressionStream('br')` 的坑。

### 注意事项

- archive 模式的冷函数**直接调用**（cold → cold 或 cold → hot）会被 splitter 改写成 `global.set $waitTableId; call_indirect`，所以这些跨域调用也会走同一条 trampoline 路径。原本就是 `call_indirect` 的冷代码在当前版本里保持不变（它们默认没有 `waitTableId`，会命中 trampoline 后按 `waitTableId=-1` 报错）—— 如果你的热路径里有冷函数被外部通过原生 `call_indirect` 入口进入，见 `src/secondary.rs` 里的 caveat。
- 同一个 batch 内的冷函数只能**整批**驱逐（共享一个 `WebAssembly.Instance`，部分释放 = Instance 没法 GC）。所以 `evictByTableIndex(slot)` 内部会把这个 slot 所在的整批恢复成 trampoline。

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

const loader = new WasmSplitLoader<MyExports>({
  primary:   '/dist/primary.wasm',
  secondary: '/dist/secondary.wasm',
  manifest:  '/dist/split-manifest.json',
  strategy:  'eager',          // 'eager' | 'lazy' | 'on-demand'
  imports:   { env: { /* ... */ } },
});

const { mode, exports, secondaryReady } = await loader.instantiate();
// 没传 archive，mode 被收窄成 'split'。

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
  archive   把 wasm 拆成 primary + wasmcode2 风格的函数归档
            （面向 iOS WKWebView；冷函数按需逐条 JIT）
  prepare   给 wasm 插桩：每个本地函数把自己的 funcidx 上报给 JS 回调
            ，配合 `collect` 使用
  collect   起一个本地 HTTP 收集器，吃进已插桩 wasm 上报的 funcidx
            批次并写出热清单文件
```

### `wasm-split split`

| 参数                         | 默认                     | 说明 |
| ---------------------------- | ------------------------ | ---- |
| `-i, --input <path>`         | *必填*                   | 输入 wasm |
| `-l, --cold-list <path>`     | —                        | 冷函数清单（funcidx / name）；与 `--hot-list` 互斥；别名 `--split-list` |
| `--hot-list <path>`          | —                        | 热函数清单；cold 集合按 `all_local − hot` 反推 |
| `-O, --output-dir <dir>`     | —                        | 把所有产物按默认文件名写到同一目录，单个 `--*-out` 可按需覆盖 |
| `--primary-out <path>`       | `primary.wasm`           | |
| `--secondary-out <path>`     | `secondary.wasm`         | |
| `--manifest-out <path>`      | `split-manifest.json`    | |
| `--strict-cold-to-hot`       | off                      | 冷函数直接调用热内部函数时报错（默认是改写成 `call_indirect` 间接调用） |
| `--keep-custom-sections`     | off                      | 在两份产物里都保留 `name`、`producers` 等 custom section |
| `--json`                     | off                      | 把构建摘要以 JSON 打到 stdout（方便 CI） |

### `wasm-split archive`

| 参数                         | 默认                       | 说明 |
| ---------------------------- | -------------------------- | ---- |
| `-i, --input <path>`         | *必填*                     | 输入 wasm |
| `-l, --cold-list <path>`     | —                          | 冷函数清单；与 `--hot-list` 互斥；别名 `--split-list` |
| `--hot-list <path>`          | —                          | 热函数清单；cold 集合按 `all_local − hot` 反推 |
| `-O, --output-dir <dir>`     | —                          | 把所有产物按默认文件名写到同一目录 |
| `--primary-out <path>`       | `primary.archive.wasm`     | 与 split 模式的默认文件名刻意区分，方便两种模式共用同一个 `--output-dir` |
| `--archive-out <path>`       | `func_archive.bin`         | `WSAR` 二进制归档 |
| `--manifest-out <path>`      | `archive-manifest.json`    | |
| `--batch-size <n>`           | `32`                       | 每个 `WebAssembly.Instance` 装多少个冷函数体；必须 `>= 1` |
| `--brotli-quality <0..=11>`  | `6`                        | 逐函数 brotli 质量 |
| `--no-compress`              | off                        | 关闭 brotli 压缩（归档 ~2× 大，运行时免解压） |
| `--strict-cold-to-hot`       | off                        | 冷→热直接调用时报错而不是改写 |
| `--keep-custom-sections`     | off                        | 在 primary 里保留 `name` 等 custom section |
| `--json`                     | off                        | 把构建摘要以 JSON 打到 stdout |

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

### `split-manifest.json`（`wasm-split split` 产出）

```json
{
  "schema_version": 2,
  "tool_version":   "0.1.0",
  "primary":  { "size_bytes": 358, "function_count": 6 },
  "secondary":{ "size_bytes": 218, "function_count": 2 },
  "split_functions": [
    { "label": "cold_a", "name": "cold_a", "func_index": 1, "table_index": 1 },
    { "label": "cold_b", "name": "cold_b", "func_index": 2, "table_index": 2 }
  ],
  "table_size": 4
}
```

`schema_version` 是强约束：`@wasm-split/runtime` 在构造阶段会校验版本，不认识就直接抛错，这样 CLI 与 runtime 的版本错配会立刻暴露而不是在冷路径上「偷偷地算错」。`tool_version` 是提示性的（和 CLI 的 `--version` 一致）。

命名空间（`primary`、`wasm_split`）、wait 函数名、`__wasm_split_waitTableId` global 名现在是 **CLI / runtime 共享的硬编码协议常量**，不再出现在 manifest 里——过去放在 manifest 里看起来像是可配的，实际上不是。

当输入 wasm 被 strip 过时，`name` 字段不存在，`label` 退化成 `"#1"`、`"#2"` 之类的占位。

### `archive-manifest.json`（`wasm-split archive` 产出）

```json
{
  "schema_version": 2,
  "tool_version":   "0.1.0",
  "primary":  { "size_bytes": 303, "function_count": 6 },
  "archive":  {
    "size_bytes": 208,
    "function_count": 2,
    "raw_body_bytes": 15,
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

`schema_version` / `tool_version` 与 `split-manifest.json` 同一套语义。
和 `split-manifest.json` 的关键区别：多了 `archive.*`（含压缩/未压缩体积统计）、`per_function_brotli`、`batch_size` —— 分别决定运行时走不走 brotli 解码、以及如何按 batch 组织 micro-module。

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
| `wx.createSignal()` 风格的同步阻塞                | ❌（split 模式改成预拉取；archive 模式做到同步注入不需要阻塞） |
| 逐函数 JIT 补丁（iOS 高性能模式 / wasmcode2）     | ✅（`archive` 子命令 + `WasmSplitLoader({ archive })`） |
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
│   ├── lib.rs                公共 API（包括 archive 相关导出）
│   ├── main.rs               CLI（clap subcommand：split / archive / prepare / collect）
│   ├── bin/wx-inspect.rs     debug 工具：并排对比两份 wasm
│   ├── splitter.rs           主编排 + 两种 manifest（split / archive，双线程流水线）
│   ├── analyze.rs            冷集合解析
│   ├── primary.rs            primary 构造器（split stub + archive stub）
│   ├── secondary.rs          secondary 构造器（imports、elem 改写、archive 改写）
│   ├── archive.rs            `WSAR` 归档二进制格式（序列化 / 反序列化）
│   ├── archive_builder.rs    从 archive-ready secondary 抽函数体、压缩、打包
│   ├── prepare.rs            插桩实现
│   └── collect.rs            本地 HTTP 收集器
├── examples/
│   ├── README.md             示例索引
│   ├── demo.wat              最小 4 函数样例（脚本 01-03 用）
│   ├── demo.split.txt        冷清单（按名字，便于阅读）
│   ├── demo.split.funcidx.txt  同一份冷清单，但按 funcidx
│   ├── game.wat              更丰满的 12 函数样例（脚本 04 用）
│   ├── game.split.txt        game.wat 的冷清单（9 个冷函数）
│   ├── 01-split-manual.sh    CLI：split 模式（手写冷清单）
│   ├── 02-archive-mode.sh    CLI：archive 模式 + brotli / batch-size 对比
│   ├── 03-profile-driven.sh  CLI：prepare → collect → split 全链路
│   ├── 04-complex-demo.sh    CLI + 运行时：game.wat 端到端 + 断言
│   ├── game-verify.mjs       脚本 04 调用的 Node 验证器（断言每个导出）
│   ├── browser-vanilla/      运行时：split 模式浏览器 demo
│   ├── browser-archive/      运行时：archive 模式浏览器 demo（含驱逐按钮、trampolineFill 切换）
│   └── node-load/            运行时：Node 端两种模式的编程式 demo
├── tests/
│   ├── end_to_end.rs         拆 demo.wat 再用 wasmi 跑两半
│   ├── archive.rs            archive 格式往返、manifest 正确性、primary 导入关系
│   └── prepare_collect.rs    插桩 → 跑 → 采集 → 再拆的 round-trip
└── runtime/                  @wasm-split/runtime（TS/ESM npm 包）
    ├── package.json
    ├── src/
    │   ├── loader.ts                WasmSplitLoader（split 三策略 + archive 三 trampolineFill）
    │   ├── archive-loader.ts        WasmArchiveLoader（解析 + trampoline 填充 + 按需注入 + 驱逐）
    │   ├── archive-format.ts        `WSAR` 纯字节解析器（对齐 Rust 侧 archive.rs）
    │   ├── archive-micro-modules.ts 运行时拼 trampoline / body micro-module
    │   ├── archive-manifest.ts      ArchiveManifest 类型
    │   ├── wasm-encoder.ts          LEB128 + section 拼装工具
    │   ├── prepare.ts               createPrepareClient（Uint32Array 批量上报）
    │   ├── manifest.ts              SplitManifest 类型
    │   └── errors.ts
    └── test/                 vitest；fixture 含 split + archive 两套真实 wasm
```

## 测试

```bash
# Rust — 4 个 suite 共 16 个测试
cargo test --release

# TypeScript runtime — 27 个测试
cd runtime && npm install && npm test
```

**Rust suite**

- `tests/end_to_end.rs`（×4）—— 分包正确性。拆 `demo.wat`、在 wasmi 里实例化双半、断言 trampoline 在预期的时机触发，以及各种"该拒绝就拒绝"的路径。
- `tests/archive.rs`（×4）—— archive 模式正确性。`WSAR` 字节格式往返、manifest 校验、brotli 开关对比、primary 在 archive 模式下的 import 关系（只 import `waitTableId`、不 import `wait`）。
- `tests/prepare_collect.rs`（×4）—— profile 全链路。在 bitmap 和 every 两种模式下插桩、在 wasmi 里跑完、采集热集合、反推 `cold = local − hot`、再拆一次。
- `src/collect.rs` 单元测试（×4）—— 热清单落盘格式（`text` round-trip、`u32-le` 排序、`bitmap` 位图打包、续跑加载语义）。

**TS suite**

- `runtime/test/loader.test.ts` —— `WasmSplitLoader` 在 split 模式三种 strategy（`eager` / `lazy` / `on-demand`）下的行为、`SecondaryNotReadyError`、`onColdHit` 判别 union 事件、`loadSecondary` 幂等性、宿主预加载入口（`WebAssembly.Module`、在飞的 `Promise<ArrayBuffer>`、thunk）、用户 imports 合并，以及构造器 fail-fast 校验（非法/冲突选项、`schema_version` 不匹配）。
- `runtime/test/archive.test.ts` —— archive 模式端到端。`WSAR` 解析、micro-module 字节级构造 + `WebAssembly.validate`、archive 与 split 选项互斥、三种 `trampolineFill`、`onColdHit` 在 batch 场景下只触发一次、`evictByTableIndex` 驱逐 → 重调用 → 重注入，以及构造阶段对 `schema_version` 错误的硬拒绝。
- `runtime/test/prepare.test.ts`（×6）—— `createPrepareClient` 的批量、周期刷写顺序、i32↔u32 coerce、bitmap 分配、刷写失败上报。

## 从 0.0.x 迁移

接口在一轮 API 审计之后做了一次整理。大部分旧调用站点还能编译通过（安全的地方都保留了 alias），但推荐的用法已经变了，这里一次列齐。

### CLI

| 旧 | 新 | 说明 |
|---|---|---|
| `wasm-split split --split-list cold.txt ...` | `wasm-split split --cold-list cold.txt ...` | `--split-list` 作为 alias 保留；文档 / 示例全部改用新名字 |
| `--primary-out primary.wasm --secondary-out secondary.wasm --manifest-out split-manifest.json` | `--output-dir ./out` | 默认产物统一落盘；单个 `--*-out` 仍可覆盖 |
| `wasm-split archive ... --primary-out primary.wasm`（默认） | 默认 `primary.archive.wasm` | split 和 archive 现在可以共用同一个 `--output-dir` 而不互相覆盖 |
| `wasm-split archive --batch-size 0` | `--batch-size 1`（必须 `>= 1`） | CLI 现在直接拒绝 0 并报错 |
| *(无)* | `split` / `archive` 都加了 `--json` | 把构建摘要以机器可读格式打到 stdout |
| *(原来只 split 有)* | `archive` 也支持 `--strict-cold-to-hot` | 两种模式语义对齐 |

### Rust 库

| 旧 | 新 |
|---|---|
| `ColdToHotPolicy::Reject` | `ColdToHotPolicy::Strict` |
| `ColdToHotPolicy::RewriteToIndirect` | `ColdToHotPolicy::Rewrite` |
| `local_funcidxs(...) -> Vec<u32>` | `local_funcidxs(...) -> Result<Range<u32>>`（省一次 Vec 分配、原生 iterator） |

### Manifest

- 新增必填 `schema_version: number` + 提示性 `tool_version: string`。runtime 会在构造阶段直接拒绝不匹配的 `schema_version`。
- **删除** `primary_namespace` / `split_namespace` / `wait_function`，以及 split manifest 里的 `wait_global`。它们现在是 CLI 与 runtime 共享的硬编码协议常量。

### TypeScript runtime

| 旧 | 新 | 说明 |
|---|---|---|
| `new WasmSplitLoader({...})` | `new WasmSplitLoader<MyExports>({...})` | 泛型化；`inst.exports` 会被收窄成你声明的类型 |
| `manifest: '/dist/split-manifest.json'`（URL） | `manifest: <已解析对象>` | 自己 fetch + parse；构造器在同步阶段校验 `schema_version` |
| `archive.manifest: WasmSource` | `archive.manifest: ArchiveManifest`（只接对象） | 同上 |
| `archive.fillStrategy: 'eager' \| 'incremental' \| 'none'` | `archive.trampolineFill: 'eager' \| 'incremental' \| 'manual'` | 改名；`'none'` → `'manual'` |
| `onColdHit: (tableId, ready) => void` | `onColdHit: (ev: ColdHitEvent) => void` | `ev` 是判别 union：`{ mode: 'split', tableId, secondaryReady }` \| `{ mode: 'archive', tableId, trampolinesReady }` |
| `const { exports, archive } = await loader.instantiate()` | `const inst = await loader.instantiate(); if (inst.mode === 'archive') { inst.archive.evictByTableIndex(...) }` | `WasmSplitInstance` 按 `mode` 收窄；`archive` / `archiveFillReport` 在 archive 分支下非空 |
| `archive.setBodyImports({...})`（mutator） | `archive: { bodyImports: {...} }`（构造时传入） | 只在构造时设置一次，不再半路 mutate |
| `evictByTableIndex(slot) => number` | `evictByTableIndex(slot) => boolean` | 以前那个数字也只表示"是否驱逐到了东西" |
| `import { parseArchive, DEFAULT_NAMING } from '@wasm-split/runtime'` | `import { parseArchive, DEFAULT_NAMING } from '@wasm-split/runtime/internals'` | 低层原语挪到明确的 internals 子路径；顶层包从此是稳定的公共面 |

### 行为变化

- `WasmSplitLoader` 构造器是 **fail-fast** 的：split / archive 互斥、必填字段、`schema_version` 不匹配都会在任何 I/O 之前抛。
- archive 模式开着 `per_function_brotli: true` 但没传 `decompressBrotli` 时，会打一次 `console.warn`，提醒你回退到的 `DecompressionStream` 是异步的、并且在 iOS 17 以下可能不可用。

没列在这里的东西大概率没变。如果你觉得**应该**列但没列，请开 issue。

## 许可证

MIT.
