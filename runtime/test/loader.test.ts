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

describe('WasmSplitLoader', () => {
  it('eager strategy: secondary loads in parallel and cold paths work after secondaryReady', async () => {
    const loader = new WasmSplitLoader({
      primary: PRIMARY_AB,
      secondary: SECONDARY_AB,
      manifest: MANIFEST,
      strategy: 'eager',
    });
    const { exports, secondaryReady, isSecondaryReady } = await loader.instantiate();

    // Hot path is callable immediately, no wait trampoline involved.
    const callHot = exports['call_hot'] as (x: number) => number;
    expect(callHot(41)).toBe(42);

    await secondaryReady;
    expect(isSecondaryReady()).toBe(true);

    // Cold paths (cold_a = x*100, cold_b = x+7) now resolve through the
    // overwritten table slots, NOT through the trampoline.
    const callColdA = exports['call_cold_a'] as (x: number) => number;
    const callColdB = exports['call_cold_b'] as (x: number) => number;
    expect(callColdA(5)).toBe(500);
    expect(callColdB(10)).toBe(17);
  });

  it('lazy strategy: cold path throws SecondaryNotReadyError until loadSecondary() resolves', async () => {
    const loader = new WasmSplitLoader({
      primary: PRIMARY_AB,
      secondary: SECONDARY_AB,
      manifest: MANIFEST,
      strategy: 'lazy',
    });
    const { exports, isSecondaryReady, loadSecondary } = await loader.instantiate();

    expect(isSecondaryReady()).toBe(false);
    const callColdA = exports['call_cold_a'] as (x: number) => number;
    expect(() => callColdA(5)).toThrow(SecondaryNotReadyError);

    await loadSecondary();
    expect(isSecondaryReady()).toBe(true);
    expect(callColdA(5)).toBe(500);
  });

  it('onColdHit fires on every stub entry with the right table id', async () => {
    const hits: Array<{ tid: number; ready: boolean }> = [];
    const loader = new WasmSplitLoader({
      primary: PRIMARY_AB,
      secondary: SECONDARY_AB,
      manifest: MANIFEST,
      strategy: 'lazy',
      onColdHit: (tid, ready) => hits.push({ tid, ready }),
    });
    const { exports, loadSecondary } = await loader.instantiate();

    const callColdA = exports['call_cold_a'] as (x: number) => number;
    const callColdB = exports['call_cold_b'] as (x: number) => number;
    expect(() => callColdA(0)).toThrow();
    expect(() => callColdB(0)).toThrow();
    await loadSecondary();
    // call_cold_a (in primary) does a *direct* `call cold_a`, which still
    // hits primary's stub — but the stub's wait() is now a no-op and the
    // subsequent call_indirect lands in secondary's real body. So we
    // expect another hit per call, with `ready: true`.
    expect(callColdA(1)).toBe(100);
    expect(callColdB(1)).toBe(8);

    // Cold_a sits at table_index 1, cold_b at 2 (per the manifest).
    expect(hits).toEqual([
      { tid: 1, ready: false },
      { tid: 2, ready: false },
      { tid: 1, ready: true },
      { tid: 2, ready: true },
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
});
