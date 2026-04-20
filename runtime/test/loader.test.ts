import { describe, expect, it, vi } from 'vitest';
import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { dirname, resolve } from 'node:path';

import { WasmSplitLoader, SecondaryNotReadyError } from '../src/index.js';
import type { SplitManifest } from '../src/manifest.js';

const FIXTURES = resolve(dirname(fileURLToPath(import.meta.url)), 'fixtures');
const PRIMARY = readFileSync(resolve(FIXTURES, 'primary.wasm'));
const SECONDARY = readFileSync(resolve(FIXTURES, 'secondary.wasm'));
const MANIFEST = JSON.parse(
  readFileSync(resolve(FIXTURES, 'manifest.json'), 'utf8'),
) as SplitManifest;

function bufToArrayBuffer(b: Buffer): ArrayBuffer {
  return b.buffer.slice(b.byteOffset, b.byteOffset + b.byteLength) as ArrayBuffer;
}

const PRIMARY_AB = bufToArrayBuffer(PRIMARY);
const SECONDARY_AB = bufToArrayBuffer(SECONDARY);

// Typed exports for the fixture wasm. Using the generic on WasmSplitLoader
// gives us end-to-end type-checking for these on every test.
interface DemoExports extends WebAssembly.Exports {
  call_hot: (x: number) => number;
  call_cold_a: (x: number) => number;
  call_cold_b: (x: number) => number;
}

describe('WasmSplitLoader', () => {
  it('eager strategy: secondary loads in parallel and cold paths work after secondaryReady', async () => {
    const loader = new WasmSplitLoader<DemoExports>({
      primary: PRIMARY_AB,
      secondary: SECONDARY_AB,
      manifest: MANIFEST,
      strategy: 'eager',
    });
    const inst = await loader.instantiate();
    expect(inst.mode).toBe('split');
    const { exports, secondaryReady, isSecondaryReady } = inst;

    // Hot path is callable immediately, no wait trampoline involved.
    expect(exports.call_hot(41)).toBe(42);

    await secondaryReady;
    expect(isSecondaryReady()).toBe(true);

    // Cold paths (cold_a = x*100, cold_b = x+7) now resolve through the
    // overwritten table slots, NOT through the trampoline.
    expect(exports.call_cold_a(5)).toBe(500);
    expect(exports.call_cold_b(10)).toBe(17);
  });

  it('lazy strategy: cold path throws SecondaryNotReadyError until loadSecondary() resolves', async () => {
    const loader = new WasmSplitLoader<DemoExports>({
      primary: PRIMARY_AB,
      secondary: SECONDARY_AB,
      manifest: MANIFEST,
      strategy: 'lazy',
    });
    const { exports, isSecondaryReady, loadSecondary } = await loader.instantiate();

    expect(isSecondaryReady()).toBe(false);
    expect(() => exports.call_cold_a(5)).toThrow(SecondaryNotReadyError);

    await loadSecondary();
    expect(isSecondaryReady()).toBe(true);
    expect(exports.call_cold_a(5)).toBe(500);
  });

  it('onColdHit receives a discriminated event in split mode', async () => {
    const hits: Array<{ mode: string; tableId: number; secondaryReady: boolean }> = [];
    const loader = new WasmSplitLoader<DemoExports>({
      primary: PRIMARY_AB,
      secondary: SECONDARY_AB,
      manifest: MANIFEST,
      strategy: 'lazy',
      onColdHit: (ev) => {
        if (ev.mode === 'split') {
          hits.push({ mode: ev.mode, tableId: ev.tableId, secondaryReady: ev.secondaryReady });
        }
      },
    });
    const { exports, loadSecondary } = await loader.instantiate();

    expect(() => exports.call_cold_a(0)).toThrow();
    expect(() => exports.call_cold_b(0)).toThrow();
    await loadSecondary();
    // call_cold_a (in primary) does a *direct* `call cold_a`, which still
    // hits primary's stub — but the stub's wait() is now a no-op and the
    // subsequent call_indirect lands in secondary's real body. So we
    // expect another hit per call, with `secondaryReady: true`.
    expect(exports.call_cold_a(1)).toBe(100);
    expect(exports.call_cold_b(1)).toBe(8);

    expect(hits).toEqual([
      { mode: 'split', tableId: 1, secondaryReady: false },
      { mode: 'split', tableId: 2, secondaryReady: false },
      { mode: 'split', tableId: 1, secondaryReady: true },
      { mode: 'split', tableId: 2, secondaryReady: true },
    ]);
  });

  it('loadSecondary is idempotent and dedups in-flight calls', async () => {
    const fetchSpy = vi.fn(async (..._args: unknown[]) => {
      throw new Error('fetch should not run with inline ArrayBuffers');
    });
    const loader = new WasmSplitLoader({
      primary: PRIMARY_AB,
      secondary: SECONDARY_AB,
      manifest: MANIFEST,
      strategy: 'lazy',
      fetch: fetchSpy as unknown as typeof fetch,
    });
    const { loadSecondary } = await loader.instantiate();
    const a = loadSecondary();
    const b = loadSecondary();
    expect(a).toBe(b);
    await a;
    const c = loadSecondary();
    await c;
    expect(fetchSpy).not.toHaveBeenCalled();
  });

  it("on-demand strategy: first cold hit auto-kicks loadSecondary in the background", async () => {
    const hits: Array<{ tableId: number; ready: boolean }> = [];
    const loader = new WasmSplitLoader<DemoExports>({
      primary: PRIMARY_AB,
      secondary: SECONDARY_AB,
      manifest: MANIFEST,
      strategy: 'on-demand',
      onColdHit: (ev) => {
        if (ev.mode === 'split') hits.push({ tableId: ev.tableId, ready: ev.secondaryReady });
      },
    });
    const { exports, secondaryReady, isSecondaryReady } = await loader.instantiate();

    // Before anyone touches a cold path, the secondary load has NOT been kicked.
    expect(isSecondaryReady()).toBe(false);

    // First cold call throws (wasm is sync; we can't block it on a fetch)
    // but it DID kick the load — secondaryReady is now pending a real load.
    expect(() => exports.call_cold_a(5)).toThrow(SecondaryNotReadyError);

    await secondaryReady;
    expect(isSecondaryReady()).toBe(true);

    // Retry after secondaryReady resolves: real impl runs.
    expect(exports.call_cold_a(5)).toBe(500);

    // Exactly one "ready: false" hit (the kicker), plus the post-load hit.
    const firstHits = hits.filter((h) => !h.ready);
    expect(firstHits).toEqual([{ tableId: 1, ready: false }]);
  });

  it('accepts a pre-compiled WebAssembly.Module for secondary (skips compile)', async () => {
    const secondaryModule = await WebAssembly.compile(SECONDARY_AB);
    const loader = new WasmSplitLoader<DemoExports>({
      primary: PRIMARY_AB,
      secondary: secondaryModule,
      manifest: MANIFEST,
      strategy: 'eager',
    });
    const { exports, secondaryReady } = await loader.instantiate();
    await secondaryReady;

    expect(exports.call_cold_a(7)).toBe(700);
  });

  it('accepts a Promise<ArrayBuffer> already in flight (host-driven preload)', async () => {
    // Simulates: host kicked off its own prefetch, hands the in-flight
    // Promise straight to the loader without re-fetching.
    const inFlight: Promise<ArrayBuffer> = Promise.resolve(SECONDARY_AB);
    const loader = new WasmSplitLoader<DemoExports>({
      primary: PRIMARY_AB,
      secondary: inFlight as unknown as ArrayBuffer,
      manifest: MANIFEST,
      strategy: 'eager',
    });
    const { exports, secondaryReady } = await loader.instantiate();
    await secondaryReady;
    expect(exports.call_cold_a(3)).toBe(300);
  });

  it('secondary thunk is not invoked until first actual load (on-demand)', async () => {
    const thunk = vi.fn(() => SECONDARY_AB);
    const loader = new WasmSplitLoader<DemoExports>({
      primary: PRIMARY_AB,
      secondary: thunk,
      manifest: MANIFEST,
      strategy: 'on-demand',
    });
    const { exports, secondaryReady, isSecondaryReady, loadSecondary } =
      await loader.instantiate();

    // Primary is live but the thunk hasn't been called — it's only evaluated
    // the first time we actually need secondary.
    expect(thunk).not.toHaveBeenCalled();
    expect(isSecondaryReady()).toBe(false);

    // Firing a cold stub kicks the load in the background.
    expect(() => exports.call_cold_a(1)).toThrow(SecondaryNotReadyError);

    await secondaryReady;
    expect(thunk).toHaveBeenCalledTimes(1);

    // Second call from user code should hit the same in-flight promise.
    await loadSecondary();
    expect(thunk).toHaveBeenCalledTimes(1);
    expect(exports.call_cold_a(2)).toBe(200);
  });

  it('extra user imports do not collide with the trampoline namespace', async () => {
    // Primary doesn't import anything from `env`, but a user passing extra
    // imports under unrelated namespaces shouldn't trip up the merge. The
    // trampoline namespace (`wasm_split`) is reserved and we always win.
    const loader = new WasmSplitLoader({
      primary: PRIMARY_AB,
      secondary: SECONDARY_AB,
      manifest: MANIFEST,
      strategy: 'lazy',
      imports: {
        env: { unused: 42 } as unknown as WebAssembly.ModuleImports,
      },
    });
    await expect(loader.instantiate()).resolves.toBeDefined();
  });

  it('constructor fails fast on invalid / conflicting options', () => {
    expect(() => new WasmSplitLoader({} as never)).toThrow(/primary is required/);
    expect(() =>
      new WasmSplitLoader({ primary: PRIMARY_AB } as never),
    ).toThrow(/pass either `archive`.*or both `secondary` \+ `manifest`/);
    expect(
      () =>
        new WasmSplitLoader({
          primary: PRIMARY_AB,
          secondary: SECONDARY_AB,
          manifest: MANIFEST,
          archive: { source: new Uint8Array(), manifest: {} as never },
        }),
    ).toThrow(/mutually exclusive/);
    expect(
      () =>
        new WasmSplitLoader({
          primary: PRIMARY_AB,
          secondary: SECONDARY_AB,
          manifest: MANIFEST,
          strategy: 'bogus' as never,
        }),
    ).toThrow(/strategy must be one of/);
  });

  it('rejects a manifest whose schema_version is wrong', async () => {
    const bad = { ...MANIFEST, schema_version: 1 } as SplitManifest;
    const loader = new WasmSplitLoader({
      primary: PRIMARY_AB,
      secondary: SECONDARY_AB,
      manifest: bad,
      strategy: 'eager',
    });
    await expect(loader.instantiate()).rejects.toThrow(/schema_version=1/);
  });
});
