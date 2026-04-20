import { describe, expect, it } from 'vitest';
import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { dirname, resolve } from 'node:path';

import {
  WasmSplitLoader,
  type ArchiveManifest,
} from '../src/index.js';
import {
  parseArchive,
  ArchiveFlags,
  ARCHIVE_VERSION,
  buildTrampolineModule,
  buildBodyModule,
  type DecodedBody,
} from '../src/internals.js';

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

interface DemoExports extends WebAssembly.Exports {
  call_hot: (x: number) => number;
  call_cold_a: (x: number) => number;
  call_cold_b: (x: number) => number;
}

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
  it("rejects 'archive' together with 'secondary' / 'manifest' at construction time", () => {
    expect(
      () =>
        new WasmSplitLoader({
          primary: PRIMARY_AB,
          secondary: new Uint8Array(ARCHIVE),
          archive: { source: new Uint8Array(ARCHIVE), manifest: MANIFEST },
        }),
    ).toThrow(/mutually exclusive/);
  });

  it("requires 'secondary' + 'manifest' in split mode at construction time", () => {
    expect(() => new WasmSplitLoader({ primary: PRIMARY_AB } as never)).toThrow(
      /pass either `archive`.*or both `secondary` \+ `manifest`/,
    );
  });

  it('eager trampolineFill: cold paths are call-ready after instantiate()', async () => {
    const loader = new WasmSplitLoader<DemoExports>({
      primary: PRIMARY_AB,
      archive: {
        source: new Uint8Array(ARCHIVE),
        manifest: MANIFEST,
        trampolineFill: 'eager',
      },
    });
    const inst = await loader.instantiate();
    if (inst.mode !== 'archive') throw new Error('expected archive instance');

    const { exports, isSecondaryReady, archive, archiveFillReport } = inst;
    expect(isSecondaryReady()).toBe(true);
    expect(archive).toBeDefined();
    expect(archiveFillReport?.slotsFilled).toBe(MANIFEST.split_functions.length);

    // Hot path works without touching any trampoline.
    expect(exports.call_hot(41)).toBe(42);

    // Cold paths: first call triggers the trampoline → wait → inject.
    // After injection the body module is installed in the table slot,
    // and the trampoline's re-dispatch lands on it.
    expect(exports.call_cold_a(5)).toBe(500);
    expect(exports.call_cold_b(10)).toBe(17);

    // Second call re-enters the (now-injected) body directly via the
    // primary stub's call_indirect; the wait JS callback runs again,
    // but handleWait is a no-op when the batch is already live.
    expect(exports.call_cold_a(3)).toBe(300);
  });

  it('onColdHit receives a discriminated event in archive mode', async () => {
    const hits: Array<{ mode: string; tableId: number; trampolinesReady: boolean }> = [];
    const loader = new WasmSplitLoader<DemoExports>({
      primary: PRIMARY_AB,
      archive: {
        source: new Uint8Array(ARCHIVE),
        manifest: MANIFEST,
        trampolineFill: 'eager',
      },
      onColdHit: (ev) => {
        if (ev.mode === 'archive') {
          hits.push({
            mode: ev.mode,
            tableId: ev.tableId,
            trampolinesReady: ev.trampolinesReady,
          });
        }
      },
    });
    const inst = await loader.instantiate();
    if (inst.mode !== 'archive') throw new Error('expected archive instance');

    inst.exports.call_cold_a(2);
    inst.exports.call_cold_b(2);

    // Because cold_a + cold_b share one batch (fixture batch_size=32),
    // the first call (cold_a, slot 1) triggers `wait`, injects both
    // bodies, and cold_b's later call then lands on the injected body
    // directly — no second `wait` fires. So exactly one cold-hit,
    // reported with `trampolinesReady: true` because fillStrategy:
    // 'eager' resolves `secondaryReady` before instantiate returns.
    expect(hits).toEqual([{ mode: 'archive', tableId: 1, trampolinesReady: true }]);
  });

  it('evictByTableIndex restores the trampoline + drops the batch instance', async () => {
    const loader = new WasmSplitLoader<DemoExports>({
      primary: PRIMARY_AB,
      archive: {
        source: new Uint8Array(ARCHIVE),
        manifest: MANIFEST,
        trampolineFill: 'eager',
      },
    });
    const inst = await loader.instantiate();
    if (inst.mode !== 'archive') throw new Error('expected archive instance');
    const { exports, archive } = inst;

    expect(exports.call_cold_a(1)).toBe(100);
    // Cold_b is already live (shared batch). No fresh compile.
    expect(exports.call_cold_b(1)).toBe(8);

    // Evict the batch (semantically: drop the injected instance). Both
    // slots in the batch get their trampolines restored.
    expect(archive.evictByTableIndex(1)).toBe(true);

    // Evicting the same slot twice is a no-op.
    expect(archive.evictByTableIndex(1)).toBe(false);

    // A subsequent cold_a call must still work — the trampoline +
    // wait path re-injects the batch.
    expect(exports.call_cold_a(4)).toBe(400);
    expect(exports.call_cold_b(3)).toBe(10);
  });

  it("trampolineFill: 'manual' skips the initial trampoline fill", async () => {
    const loader = new WasmSplitLoader({
      primary: PRIMARY_AB,
      archive: {
        source: new Uint8Array(ARCHIVE),
        manifest: MANIFEST,
        trampolineFill: 'manual',
      },
    });
    const inst = await loader.instantiate();
    if (inst.mode !== 'archive') throw new Error('expected archive instance');
    expect(inst.archiveFillReport).toBeUndefined();
    // Caller can still drive the fill themselves.
    const report = await inst.archive.fillTableWithTrampolines();
    expect(report.slotsFilled).toBe(MANIFEST.split_functions.length);
  });

  it("trampolineFill: 'incremental' resolves secondaryReady asynchronously", async () => {
    const loader = new WasmSplitLoader<DemoExports>({
      primary: PRIMARY_AB,
      archive: {
        source: new Uint8Array(ARCHIVE),
        manifest: MANIFEST,
        trampolineFill: 'incremental',
      },
    });
    const inst = await loader.instantiate();
    if (inst.mode !== 'archive') throw new Error('expected archive instance');
    const { secondaryReady, isSecondaryReady, exports } = inst;
    expect(isSecondaryReady()).toBe(false);
    await secondaryReady;
    expect(isSecondaryReady()).toBe(true);
    expect(exports.call_cold_b(11)).toBe(18);
  });

  it('rejects an archive manifest whose schema_version is wrong', () => {
    expect(
      () =>
        new WasmSplitLoader({
          primary: PRIMARY_AB,
          archive: {
            source: new Uint8Array(ARCHIVE),
            manifest: { ...MANIFEST, schema_version: 1 } as ArchiveManifest,
          },
        }),
    ).toThrow(/schema_version=1/);
  });
});
