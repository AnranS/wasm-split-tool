import { describe, expect, it } from 'vitest';
import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { dirname, resolve } from 'node:path';

import {
  WasmSplitLoader,
  parseArchive,
  ArchiveFlags,
  ARCHIVE_VERSION,
  buildTrampolineModule,
  buildBodyModule,
  type ArchiveManifest,
  type DecodedBody,
} from '../src/index.js';

const FIXTURES = resolve(dirname(fileURLToPath(import.meta.url)), 'fixtures');
const PRIMARY = readFileSync(resolve(FIXTURES, 'primary-archive.wasm'));
const ARCHIVE = readFileSync(resolve(FIXTURES, 'func_archive.bin'));
const MANIFEST = JSON.parse(
  readFileSync(resolve(FIXTURES, 'archive-manifest.json'), 'utf8'),
) as ArchiveManifest;

function ab(b: Buffer): ArrayBuffer {
  return b.buffer.slice(b.byteOffset, b.byteOffset + b.byteLength) as ArrayBuffer;
}
const PRIMARY_AB = ab(PRIMARY);

describe('parseArchive', () => {
  it('reads the expected header fields from func_archive.bin', () => {
    const archive = parseArchive(new Uint8Array(ARCHIVE));
    expect(archive.version).toBe(ARCHIVE_VERSION);
    expect(archive.tableSize).toBe(MANIFEST.table_size);
    expect(archive.batchSize).toBe(MANIFEST.batch_size);
    expect(archive.entries).toHaveLength(MANIFEST.split_functions.length);
    // Fixture was produced with `--no-compress`, so the brotli flag is off.
    expect(archive.flags & ArchiveFlags.BROTLI_PER_FUNCTION).toBe(0);
  });

  it('exposes slot -> entry mapping that matches the JSON manifest', () => {
    const archive = parseArchive(new Uint8Array(ARCHIVE));
    const manifestSlots = MANIFEST.split_functions.map((f) => f.table_index).sort();
    const archiveSlots = archive.entries.map((e) => e.tableIndex).sort();
    expect(archiveSlots).toEqual(manifestSlots);
  });

  it('rejects bad magic', () => {
    const bytes = new Uint8Array(ARCHIVE);
    bytes[0] = 0xff;
    expect(() => parseArchive(bytes)).toThrow(/bad magic/);
  });
});

describe('buildTrampolineModule + buildBodyModule', () => {
  it('produces a wasm module that passes WebAssembly.validate', () => {
    const archive = parseArchive(new Uint8Array(ARCHIVE));
    const sig = archive.compactTypes[0]!;
    const slots = archive.entries
      .filter((e) => e.typeIndex === sig.typeIndex)
      .map((e) => e.tableIndex);
    const bytes = buildTrampolineModule(sig, slots, archive.tableSize);
    expect(WebAssembly.validate(bytes as BufferSource)).toBe(true);
  });

  it('body module also validates (verbatim Type + Import sections)', () => {
    const archive = parseArchive(new Uint8Array(ARCHIVE));
    const bodies: DecodedBody[] = archive.entries.map((entry) => ({
      entry,
      bytes: archive.bodyBlob.subarray(
        entry.bodyOffset,
        entry.bodyOffset + entry.bodyStoredSize,
      ),
    }));
    const bytes = buildBodyModule(archive, bodies);
    expect(WebAssembly.validate(bytes as BufferSource)).toBe(true);
  });
});

describe('WasmSplitLoader archive mode', () => {
  it("rejects 'archive' together with 'secondary' / 'manifest'", async () => {
    const loader = new WasmSplitLoader({
      primary: PRIMARY_AB,
      secondary: new Uint8Array(ARCHIVE),
      archive: { source: new Uint8Array(ARCHIVE), manifest: MANIFEST },
    });
    await expect(loader.instantiate()).rejects.toThrow(/mutually exclusive/);
  });

  it("requires 'secondary' + 'manifest' in split mode", async () => {
    const loader = new WasmSplitLoader({ primary: PRIMARY_AB });
    await expect(loader.instantiate()).rejects.toThrow(/split mode requires/);
  });

  it('eager fillStrategy: cold paths are call-ready after instantiate()', async () => {
    const loader = new WasmSplitLoader({
      primary: PRIMARY_AB,
      archive: {
        source: new Uint8Array(ARCHIVE),
        manifest: MANIFEST,
        fillStrategy: 'eager',
      },
    });
    const { exports, isSecondaryReady, archive, archiveFillReport } =
      await loader.instantiate();
    expect(isSecondaryReady()).toBe(true);
    expect(archive).toBeDefined();
    expect(archiveFillReport?.slotsFilled).toBe(MANIFEST.split_functions.length);

    // Hot path works without touching any trampoline.
    const callHot = exports['call_hot'] as (x: number) => number;
    expect(callHot(41)).toBe(42);

    // Cold paths: first call triggers the trampoline → wait → inject.
    // After injection the body module is installed in the table slot,
    // and the trampoline's re-dispatch lands on it.
    const callColdA = exports['call_cold_a'] as (x: number) => number;
    const callColdB = exports['call_cold_b'] as (x: number) => number;
    expect(callColdA(5)).toBe(500);
    expect(callColdB(10)).toBe(17);

    // Second call re-enters the (now-injected) body directly via the
    // primary stub's call_indirect; the wait JS callback runs again,
    // but handleWait is a no-op when the batch is already live.
    expect(callColdA(3)).toBe(300);
  });

  it('onColdHit fires for archive-mode cold calls with the right slot', async () => {
    const hits: Array<{ tid: number; ready: boolean }> = [];
    const loader = new WasmSplitLoader({
      primary: PRIMARY_AB,
      archive: {
        source: new Uint8Array(ARCHIVE),
        manifest: MANIFEST,
        fillStrategy: 'eager',
      },
      onColdHit: (tid, ready) => hits.push({ tid, ready }),
    });
    const { exports } = await loader.instantiate();
    (exports['call_cold_a'] as (x: number) => number)(2);
    (exports['call_cold_b'] as (x: number) => number)(2);

    // Because cold_a + cold_b share one batch (fixture batch_size=32),
    // the first call (cold_a, slot 1) triggers `wait`, injects both
    // bodies, and cold_b's later call then lands on the injected body
    // directly — no second `wait` fires. So exactly one cold-hit.
    //
    // Every archive-mode hit reports `ready: true` because
    // `fillStrategy: 'eager'` resolves `secondaryReady` before
    // `instantiate()` returns.
    expect(hits).toEqual([{ tid: 1, ready: true }]);
  });

  it('evictByTableIndex restores the trampoline + drops the batch instance', async () => {
    const loader = new WasmSplitLoader({
      primary: PRIMARY_AB,
      archive: {
        source: new Uint8Array(ARCHIVE),
        manifest: MANIFEST,
        fillStrategy: 'eager',
      },
    });
    const { exports, archive } = await loader.instantiate();

    const callColdA = exports['call_cold_a'] as (x: number) => number;
    const callColdB = exports['call_cold_b'] as (x: number) => number;
    expect(callColdA(1)).toBe(100);
    // Cold_b is already live (shared batch). No fresh compile.
    expect(callColdB(1)).toBe(8);

    // Evict the batch (semantically: drop the injected instance). Both
    // slots in the batch get their trampolines restored.
    const released = archive!.evictByTableIndex(1);
    expect(released).toBe(true);

    // Evicting the same slot twice is a no-op.
    expect(archive!.evictByTableIndex(1)).toBe(false);

    // A subsequent cold_a call must still work — the trampoline +
    // wait path re-injects the batch.
    expect(callColdA(4)).toBe(400);
    expect(callColdB(3)).toBe(10);
  });

  it("fillStrategy: 'none' skips the initial trampoline fill", async () => {
    const loader = new WasmSplitLoader({
      primary: PRIMARY_AB,
      archive: {
        source: new Uint8Array(ARCHIVE),
        manifest: MANIFEST,
        fillStrategy: 'none',
      },
    });
    const { archive, archiveFillReport } = await loader.instantiate();
    expect(archiveFillReport).toBeUndefined();
    // Caller can still drive the fill themselves.
    const report = await archive!.fillTableWithTrampolines();
    expect(report.slotsFilled).toBe(MANIFEST.split_functions.length);
  });

  it("fillStrategy: 'incremental' resolves secondaryReady asynchronously", async () => {
    const loader = new WasmSplitLoader({
      primary: PRIMARY_AB,
      archive: {
        source: new Uint8Array(ARCHIVE),
        manifest: MANIFEST,
        fillStrategy: 'incremental',
      },
    });
    const { secondaryReady, isSecondaryReady, exports } =
      await loader.instantiate();
    expect(isSecondaryReady()).toBe(false);
    await secondaryReady;
    expect(isSecondaryReady()).toBe(true);
    expect((exports['call_cold_b'] as (x: number) => number)(11)).toBe(18);
  });
});
