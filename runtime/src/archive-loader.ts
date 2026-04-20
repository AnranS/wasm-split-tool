/**
 * Runtime half of the wasmcode2-style archive: keeps cold-function wasm
 * bodies out of the JIT's input until a given function is actually
 * called.
 *
 * Lifecycle:
 *   1. `new WasmArchiveLoader(archiveBytes, deps).parse()` reads the
 *      binary archive (header, index, compact types, body blob) with
 *      zero instantiate cost.
 *   2. `fillTableWithTrampolines()` compiles *one* tiny wasm module per
 *      unique cold type signature and installs its trampoline into
 *      every shared-table slot that uses that type. The trampolines
 *      share the shared wait / waitTableId imports so they can call
 *      back into JS on first use.
 *   3. On first cold call, primary's stub sets `waitTableId = slot` and
 *      does `call_indirect (slot)` → the trampoline runs, which does
 *      `call $wait`. The JS `wait` handler reads `waitTableId.value`
 *      (which was set by the primary stub) and hands control to
 *      `injectByTableIndex(slot)`, which compiles a tiny body module
 *      whose active Elem segment overwrites that slot with the real
 *      function body. The trampoline's subsequent `global.get
 *      $waitTableId; call_indirect` re-dispatches into the newly
 *      installed body.
 *   4. Optional `evictByTableIndex(slot)` puts the trampoline back and
 *      drops the loader's handle to the body `WebAssembly.Instance`,
 *      making it GC-eligible. Useful for long sessions where the set
 *      of resident cold functions should cycle.
 */

import {
  Archive,
  ArchiveFlags,
  ArchiveEntry,
  parseArchive,
} from './archive-format.js';
import {
  buildBodyModule,
  buildTrampolineModule,
  DEFAULT_NAMING,
  DecodedBody,
  MicroModuleNaming,
} from './archive-micro-modules.js';

/**
 * Host-provided imports the trampoline modules need. All three must
 * reference the *same* objects the archive-mode primary was
 * instantiated with — they're the shared linkage between primary,
 * trampolines, and body micro-modules.
 */
export interface ArchiveHostBindings {
  /** Imported by primary stubs *and* every trampoline module. */
  waitTableId: WebAssembly.Global;
  /**
   * The shared function table exported by primary (e.g. the
   * `primary.exports.table` object). Trampolines and body modules
   * write into it via active Elem segments.
   */
  table: WebAssembly.Table;
}

/**
 * JS-side entry point that trampolines call as `call $wait`. The
 * archive loader installs this when it wires its own `wait` into the
 * trampoline's import object. Callers typically don't need to build it
 * manually — the loader exposes a `makeWaitImport()` helper that
 * handles both the archive path (funcId === -1 → inject) and the
 * compatibility path (funcId >= 0 → fall back to eager load).
 */
export type ArchiveWaitHandler = () => void;

/**
 * Decompress a Brotli-compressed function body. The runtime calls this
 * lazily, on first injection of each archive entry. Return the
 * decompressed raw body bytes (locals + expr + end — exactly the bytes
 * the Rust side extracted from the archive-ready secondary's Code
 * section).
 */
export type BrotliDecompressor = (
  compressed: Uint8Array,
  uncompressedSize: number,
) => Uint8Array | Promise<Uint8Array>;

export interface WasmArchiveLoaderOptions {
  /** The archive's binary bytes, as produced by `wasm-split archive`. */
  archive: Uint8Array;
  /**
   * Handles to the shared state. The loader never creates these — they
   * must come from the archive-mode primary's instantiation.
   */
  bindings: ArchiveHostBindings;
  /**
   * Override the namespace / name conventions used by trampoline
   * modules. Defaults to the same strings the Rust-side manifest
   * emits (see `DEFAULT_NAMING`). Pass this if you shipped a customized
   * wasm-split build with non-default names.
   */
  naming?: MicroModuleNaming;
  /**
   * Brotli decoder. Required only when the archive was built with
   * `per_function_brotli = true` (the default). Supplying `undefined`
   * asks the loader to fall back to
   * `new DecompressionStream('br')`, which works on Chrome ≥ 110,
   * Firefox ≥ 113, Safari ≥ 17 / iOS 17. Older iOS WebViews must
   * provide an explicit decoder.
   */
  decompressBrotli?: BrotliDecompressor;
  /**
   * Batch size used at *archive build time*. The loader reads this
   * from the archive header by default; this option lets the caller
   * override it at runtime (e.g. to disable batching temporarily
   * while diagnosing a specific slot).
   */
  batchSize?: number;
  /**
   * Optional body-module imports. Required when the archive's embedded
   * Import section references host symbols (e.g. `env.*` for emscripten
   * / Unity) that the default minimum doesn't cover. When omitted the
   * loader builds a minimum import object that covers
   * `{ primary: { table }, wasm_split: { waitTableId, wait (no-op) } }`.
   */
  bodyImports?: WebAssembly.Imports;
}

/**
 * Report returned by `fillTableWithTrampolines()`. Useful in tests and
 * for telemetry ("how long did iOS JSC take to compile my 100
 * trampolines?").
 */
export interface FillTrampolinesReport {
  /** Count of unique type signatures = `WebAssembly.Instance`s created. */
  modulesInstantiated: number;
  /** Total cold-slot-level writes performed via elem segments. */
  slotsFilled: number;
}

export class WasmArchiveLoader {
  private archive!: Archive;
  private readonly naming: MicroModuleNaming;
  private readonly bindings: ArchiveHostBindings;
  private readonly decompressBrotli: BrotliDecompressor;
  private readonly batchSizeOverride: number | undefined;

  /**
   * slot → archive entry index. Initialised in `parse()` so every
   * subsequent lookup is O(1), even for 100k-slot tables.
   */
  private slotToEntryIdx = new Map<number, number>();
  /**
   * typeIndex → slots owned by that type. Used by
   * `fillTableWithTrampolines` and by `evictByTableIndex`.
   */
  private typeToSlots = new Map<number, number[]>();
  /**
   * typeIndex → trampoline funcref (as stored in the shared table
   * after `fillTableWithTrampolines`). We grab it via `table.get`
   * right after instantiation so eviction can restore it later.
   */
  private typeToTrampoline = new Map<number, unknown>();

  /** Instances currently keeping cold bodies alive. Key = batch id. */
  private liveBatches = new Map<number, WebAssembly.Instance>();
  /** Reverse index: entry index → batch id. */
  private entryToBatch = new Map<number, number>();
  /**
   * batchId → live (un-evicted) entry indices. When it hits 0 we drop
   * the `liveBatches` entry so the WebAssembly.Instance can GC.
   */
  private batchRefCount = new Map<number, Set<number>>();

  private readonly bodyImports: WebAssembly.Imports | undefined;
  private readonly userSuppliedBrotli: boolean;

  constructor(private readonly opts: WasmArchiveLoaderOptions) {
    this.naming = opts.naming ?? DEFAULT_NAMING;
    this.bindings = opts.bindings;
    this.userSuppliedBrotli = !!opts.decompressBrotli;
    this.decompressBrotli = opts.decompressBrotli ?? defaultBrotliDecompressor();
    this.batchSizeOverride = opts.batchSize;
    this.bodyImports = opts.bodyImports;
  }

  /** Parse the archive. Idempotent — safe to call twice. */
  parse(): void {
    if (this.archive) return;
    this.archive = parseArchive(this.opts.archive);

    for (let i = 0; i < this.archive.entries.length; i++) {
      const entry = this.archive.entries[i]!;
      this.slotToEntryIdx.set(entry.tableIndex, i);
      let slots = this.typeToSlots.get(entry.typeIndex);
      if (!slots) {
        slots = [];
        this.typeToSlots.set(entry.typeIndex, slots);
      }
      slots.push(entry.tableIndex);
    }

    // If the archive demands Brotli but the host left us with the built-in
    // async fallback, that silently breaks `injectByTableIndexSync` — which
    // is the path the trampoline uses. Warn once so people actually notice
    // before ship: `DecompressionStream('br')` exists on iOS 17+ but is
    // fundamentally async, and iOS < 17 will throw outright.
    if (
      (this.archive.flags & ArchiveFlags.BROTLI_PER_FUNCTION) !== 0 &&
      !this.userSuppliedBrotli &&
      !hasSyncBrotliGlobal()
    ) {
      warnOnce(
        'wasm-split archive: Brotli-compressed archive but no synchronous ' +
          '`decompressBrotli` supplied. The built-in fallback is async, which ' +
          'will break the trampoline inject path (synchronous by construction). ' +
          'Pass `decompressBrotli` or install a sync decoder on ' +
          'globalThis.wasmSplitBrotliDecompress — see README.',
      );
    }
  }

  /**
   * Materialise a trampoline into every cold slot. Groups by type so
   * we create exactly one `WebAssembly.Instance` per unique
   * signature; each instance's Elem segments batch-write all the
   * slots owned by that type.
   *
   * When `incremental: true`, the loader yields to the event loop
   * between type groups, which keeps the main thread responsive on
   * low-end iOS devices where instantiating ~100 trampolines can add
   * up to several frame-budgets.
   */
  async fillTableWithTrampolines(
    options: { incremental?: boolean } = {},
  ): Promise<FillTrampolinesReport> {
    this.parse();
    const archive = this.archive;

    const trampolineImports: WebAssembly.Imports = {
      [this.naming.splitNamespace]: {
        [this.naming.waitFunction]: () => this.handleWait(),
        [this.naming.waitGlobal]: this.bindings.waitTableId,
      },
      [this.naming.primaryNamespace]: {
        [this.naming.tableName]: this.bindings.table,
      },
    };

    let modulesInstantiated = 0;
    let slotsFilled = 0;

    // Iterate in type-index order for determinism (eases debugging).
    const typeEntries = [...this.typeToSlots.entries()].sort((a, b) => a[0] - b[0]);
    for (const [typeIndex, slots] of typeEntries) {
      const sig = archive.compactTypes.find((t) => t.typeIndex === typeIndex);
      if (!sig) {
        throw new Error(
          `wasm-split archive: type ${typeIndex} missing from compact types table`,
        );
      }
      const moduleBytes = buildTrampolineModule(
        sig,
        slots,
        archive.tableSize,
        this.naming,
      );
      const module = await WebAssembly.compile(moduleBytes as BufferSource);
      await WebAssembly.instantiate(module, trampolineImports);
      modulesInstantiated += 1;
      slotsFilled += slots.length;

      // Record the trampoline funcref for eviction. All slots of this
      // type now hold the same funcref, so one lookup is enough.
      const ref = this.bindings.table.get(slots[0]!);
      this.typeToTrampoline.set(typeIndex, ref);

      if (options.incremental) {
        await yieldToEventLoop();
      }
    }

    return { modulesInstantiated, slotsFilled };
  }

  /**
   * Called by the `wait` import from trampoline modules. Reads the
   * `waitTableId` global (set by the primary stub) and injects the
   * corresponding body. Public so a host can wire it manually if
   * needed; normally the loader plugs it in itself via
   * `fillTableWithTrampolines`.
   */
  handleWait(): void {
    this.parse();
    const slot = this.bindings.waitTableId.value as number;
    if (slot < 0) {
      // Shouldn't happen: we only ever wire the -1 sentinel from the
      // trampoline, and the trampoline sets `waitTableId` via
      // `global.get` (which *reads*, not writes, so this assertion
      // catches "caller forgot to set the global before calling into a
      // cold slot").
      throw new Error(
        `wasm-split archive: wait() invoked with waitTableId=${slot} (expected ≥ 0)`,
      );
    }
    // Kick off the injection synchronously: the calling trampoline will
    // immediately do `global.get waitTableId; call_indirect` after
    // returning from us, so the body has to be in the table by then.
    this.injectByTableIndexSync(slot);
  }

  /**
   * Synchronously inject the body (plus any batch-mates) that owns the
   * given table slot. Throws if the archive has no such slot.
   *
   * The synchronous variant is the one the trampoline's `wait` import
   * uses — wasm can't await from inside a call, so the decoder + byte
   * build + `new WebAssembly.Module` all have to run inline. This
   * works on every modern runtime; the `compile`/`instantiate`
   * *streaming* async variants are optional.
   */
  injectByTableIndexSync(slot: number): void {
    this.parse();
    const entryIdx = this.slotToEntryIdx.get(slot);
    if (entryIdx === undefined) {
      throw new Error(`wasm-split archive: slot ${slot} has no archive entry`);
    }

    // Already injected in this batch? Fast-path out.
    const batchId = this.batchIdFor(entryIdx);
    if (this.liveBatches.has(batchId)) {
      // Body was installed as part of another entry's injection in the
      // same batch. Nothing to do — the table was overwritten back
      // then, and the body is still live.
      this.trackBatchMembership(batchId, entryIdx);
      return;
    }

    const batch = this.batchEntryIndices(batchId);
    const bodies: DecodedBody[] = batch.map((i) => {
      const e = this.archive.entries[i]!;
      return { entry: e, bytes: this.readBodySync(e) };
    });

    const moduleBytes = buildBodyModule(this.archive, bodies);
    const module = new WebAssembly.Module(moduleBytes as BufferSource);
    const instance = new WebAssembly.Instance(
      module,
      this.buildBodyImports(),
    );

    this.liveBatches.set(batchId, instance);
    for (const i of batch) {
      this.trackBatchMembership(batchId, i);
    }
  }

  /**
   * Async variant of `injectByTableIndexSync`. Prefer this from host
   * code (preload pipelines, prefetch-on-idle) because it can use
   * streaming compile where available. The sync variant is reserved
   * for the `wait` callback path.
   */
  async injectByTableIndex(slot: number): Promise<void> {
    this.parse();
    const entryIdx = this.slotToEntryIdx.get(slot);
    if (entryIdx === undefined) {
      throw new Error(`wasm-split archive: slot ${slot} has no archive entry`);
    }

    const batchId = this.batchIdFor(entryIdx);
    if (this.liveBatches.has(batchId)) {
      this.trackBatchMembership(batchId, entryIdx);
      return;
    }

    const batch = this.batchEntryIndices(batchId);
    const bodies: DecodedBody[] = await Promise.all(
      batch.map(async (i) => {
        const e = this.archive.entries[i]!;
        return { entry: e, bytes: await this.readBody(e) };
      }),
    );

    const moduleBytes = buildBodyModule(this.archive, bodies);
    const module = await WebAssembly.compile(moduleBytes as BufferSource);
    const instance = await WebAssembly.instantiate(module, this.buildBodyImports());

    this.liveBatches.set(batchId, instance);
    for (const i of batch) {
      this.trackBatchMembership(batchId, i);
    }
  }

  /**
   * Evict the batch that owns `slot`. Restores trampolines for *every*
   * slot in the batch and drops the loader's reference to the batch's
   * `WebAssembly.Instance`, making it GC-eligible.
   *
   * Batch-level granularity is forced by the design: all slots in a
   * batch are backed by the same `WebAssembly.Instance`, so the memory
   * only actually drops when all of them are released. Evicting "just
   * one slot" while keeping the others live would leave the trampoline
   * in an inconsistent state (the released slot would re-trigger
   * injection → no-op → re-dispatch to a still-hot trampoline → loop).
   *
   * Returns `true` if a batch was evicted, `false` if the slot wasn't
   * currently live.
   */
  evictByTableIndex(slot: number): boolean {
    this.parse();
    const entryIdx = this.slotToEntryIdx.get(slot);
    if (entryIdx === undefined) return false;

    const batchId = this.entryToBatch.get(entryIdx);
    if (batchId === undefined) return false;
    if (!this.liveBatches.has(batchId)) return false;

    // Restore trampolines for every slot in this batch.
    for (const i of this.batchEntryIndices(batchId)) {
      const e = this.archive.entries[i]!;
      const trampoline = this.typeToTrampoline.get(e.typeIndex);
      if (trampoline === undefined) continue;
      this.bindings.table.set(e.tableIndex, trampoline as never);
      this.entryToBatch.delete(i);
    }
    this.batchRefCount.delete(batchId);
    this.liveBatches.delete(batchId);
    return true;
  }

  // -------------------------------------------------------------------------
  // internal helpers
  // -------------------------------------------------------------------------

  private effectiveBatchSize(): number {
    const b = this.batchSizeOverride ?? this.archive.batchSize;
    return b > 0 ? b : 1;
  }

  private batchIdFor(entryIdx: number): number {
    return Math.floor(entryIdx / this.effectiveBatchSize());
  }

  private batchEntryIndices(batchId: number): number[] {
    const size = this.effectiveBatchSize();
    const start = batchId * size;
    const end = Math.min(start + size, this.archive.entries.length);
    const out: number[] = new Array(end - start);
    for (let i = 0; i < out.length; i++) out[i] = start + i;
    return out;
  }

  private trackBatchMembership(batchId: number, entryIdx: number): void {
    let live = this.batchRefCount.get(batchId);
    if (!live) {
      live = new Set();
      this.batchRefCount.set(batchId, live);
    }
    live.add(entryIdx);
    this.entryToBatch.set(entryIdx, batchId);
  }

  private buildBodyImports(): WebAssembly.Imports {
    // Body modules only need the primary-side shared state and the
    // waitTableId global — they never call `wait`, but we still expose
    // it under the split namespace because the archive's verbatim
    // Import section *may* (depending on how the Rust secondary was
    // built) include a wait function import. Exposing a no-op keeps
    // the linker happy.
    //
    // If the host supplied a complete `bodyImports`, trust it verbatim —
    // that's the escape hatch for emscripten / Unity hosts whose
    // archives reference `env.*`.
    if (this.bodyImports) return this.bodyImports;

    return {
      [this.naming.splitNamespace]: {
        [this.naming.waitFunction]: () => {
          // Injected bodies *shouldn't* call wait (the archive-ready
          // secondary only leaves direct calls to env.* imports, which
          // aren't wait). If they ever do, that's a genuine bug —
          // throw instead of silently returning so the user sees it.
          throw new Error(
            'wasm-split archive: injected body called wait() — did you mis-rewrite cold calls?',
          );
        },
        [this.naming.waitGlobal]: this.bindings.waitTableId,
      },
      [this.naming.primaryNamespace]: {
        [this.naming.tableName]: this.bindings.table,
      },
    };
  }

  private async readBody(entry: ArchiveEntry): Promise<Uint8Array> {
    const raw = this.archive.bodyBlob.subarray(
      entry.bodyOffset,
      entry.bodyOffset + entry.bodyStoredSize,
    );
    if ((this.archive.flags & ArchiveFlags.BROTLI_PER_FUNCTION) === 0) {
      return raw;
    }
    return this.decompressBrotli(raw, entry.bodyUncompressedSize);
  }

  private readBodySync(entry: ArchiveEntry): Uint8Array {
    const raw = this.archive.bodyBlob.subarray(
      entry.bodyOffset,
      entry.bodyOffset + entry.bodyStoredSize,
    );
    if ((this.archive.flags & ArchiveFlags.BROTLI_PER_FUNCTION) === 0) {
      return raw;
    }
    const out = this.decompressBrotli(raw, entry.bodyUncompressedSize);
    if (out instanceof Promise) {
      throw new Error(
        'wasm-split archive: synchronous inject path needs a synchronous brotli decoder; ' +
          'pass a `decompressBrotli` that returns Uint8Array (not Promise)',
      );
    }
    return out;
  }
}

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

/**
 * The default Brotli decompressor: synchronous and browser-safe if a
 * wasm polyfill is loaded on `globalThis.wasmSplitBrotliDecompress`,
 * otherwise async via `DecompressionStream`. Because the trampoline
 * injection path has to be synchronous (wasm's `call` can't await), the
 * *synchronous* path is what most production setups need — so we
 * strongly prefer the synchronous global hook over the async stream.
 */
function defaultBrotliDecompressor(): BrotliDecompressor {
  return (compressed, uncompressedSize) => {
    const sync = (globalThis as unknown as {
      wasmSplitBrotliDecompress?: (bytes: Uint8Array, uncompressed: number) => Uint8Array;
    }).wasmSplitBrotliDecompress;
    if (typeof sync === 'function') {
      return sync(compressed, uncompressedSize);
    }
    if (typeof DecompressionStream === 'function') {
      // Async fallback; only usable from `injectByTableIndex`, not from
      // the trampoline's sync `wait` path.
      return (async () => {
        const stream = new Blob([compressed as BlobPart]).stream().pipeThrough(
          new DecompressionStream('br' as unknown as CompressionFormat),
        );
        const out = new Uint8Array(await new Response(stream).arrayBuffer());
        if (out.length !== uncompressedSize) {
          throw new Error(
            `wasm-split archive: brotli decoded ${out.length}B, expected ${uncompressedSize}B`,
          );
        }
        return out;
      })();
    }
    throw new Error(
      'wasm-split archive: per-function Brotli archive but no decoder available; ' +
        "pass `decompressBrotli` or install a sync decoder on globalThis.wasmSplitBrotliDecompress",
    );
  };
}

function hasSyncBrotliGlobal(): boolean {
  return (
    typeof (
      globalThis as unknown as {
        wasmSplitBrotliDecompress?: unknown;
      }
    ).wasmSplitBrotliDecompress === 'function'
  );
}

const WARN_SEEN = new Set<string>();
function warnOnce(msg: string): void {
  if (WARN_SEEN.has(msg)) return;
  WARN_SEEN.add(msg);
  // eslint-disable-next-line no-console
  if (typeof console !== 'undefined' && typeof console.warn === 'function') {
    console.warn(msg);
  }
}

function yieldToEventLoop(): Promise<void> {
  // Prefer the scheduler API if the host exposes it (keeps us off the
  // microtask queue, which would starve rendering on low-end iOS). Fall
  // back to MessageChannel for a clean task yield; setTimeout is the
  // last resort because ≥ 4ms clamping hurts.
  const scheduler = (globalThis as unknown as {
    scheduler?: { yield?: () => Promise<void> };
  }).scheduler;
  if (scheduler && typeof scheduler.yield === 'function') {
    return scheduler.yield();
  }
  if (typeof MessageChannel === 'function') {
    return new Promise<void>((resolve) => {
      const { port1, port2 } = new MessageChannel();
      port1.onmessage = () => resolve();
      port2.postMessage(null);
    });
  }
  return new Promise<void>((resolve) => setTimeout(resolve, 0));
}
