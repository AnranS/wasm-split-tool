// run.mjs — programmatic loader demo (Node ≥ 18).
//
// Shows both modes side-by-side:
//   * classic split : primary + secondary, strategy = 'eager'
//   * archive mode  : primary + func_archive.bin, trampolineFill = 'eager',
//                     plus a call → evict → re-call round-trip that
//                     proves cold instances are re-created on demand.
//
// All fixtures come from the runtime test suite so you can run this
// immediately after `cd runtime && npm install && npm run build`.
//
//   node examples/node-load/run.mjs

import { readFile } from 'node:fs/promises';
import { fileURLToPath } from 'node:url';
import { dirname, resolve } from 'node:path';
import { WasmSplitLoader } from '../../runtime/dist/index.js';

const HERE = dirname(fileURLToPath(import.meta.url));
const FIX  = resolve(HERE, '../../runtime/test/fixtures');

const banner = (s) => console.log('\n' + '─'.repeat(56) + '\n' + s + '\n' + '─'.repeat(56));

// ──────────────────────────── split mode ────────────────────────────
banner('1. split mode (primary + secondary)');

{
  const [primary, secondary, manifest] = await Promise.all([
    readFile(resolve(FIX, 'primary.wasm')),
    readFile(resolve(FIX, 'secondary.wasm')),
    readFile(resolve(FIX, 'manifest.json')).then((b) => JSON.parse(b.toString())),
  ]);

  const t0 = performance.now();
  const loader = new WasmSplitLoader({
    primary,
    secondary,
    manifest,
    strategy: 'eager',
    // onColdHit receives a discriminated event. In split mode it exposes
    // `secondaryReady` (true once the secondary module is live).
    onColdHit: (ev) =>
      console.log(`  [stub mode=${ev.mode} tid=${ev.tableId} ready=${ev.secondaryReady}]`),
  });

  const { exports, secondaryReady } = await loader.instantiate();
  console.log(`instantiate() : ${(performance.now() - t0).toFixed(1)} ms`);

  // Hot path is callable immediately.
  console.log(`  call_hot(41)    = ${exports.call_hot(41)}`);

  // Gate cold calls on secondaryReady, then they just work.
  await secondaryReady;
  console.log('  secondaryReady resolved');
  console.log(`  call_cold_a(5)  = ${exports.call_cold_a(5)}`);
  console.log(`  call_cold_b(10) = ${exports.call_cold_b(10)}`);
}

// ─────────────────────────── archive mode ──────────────────────────
banner('2. archive mode (primary + func_archive.bin)');

{
  const [primary, archive, manifest] = await Promise.all([
    readFile(resolve(FIX, 'primary-archive.wasm')),
    readFile(resolve(FIX, 'func_archive.bin')),
    readFile(resolve(FIX, 'archive-manifest.json')).then((b) =>
      JSON.parse(b.toString()),
    ),
  ]);

  const t0 = performance.now();
  const loader = new WasmSplitLoader({
    primary,
    archive: {
      source:         archive,
      manifest,
      trampolineFill: 'eager',
      // Fixture archive is --no-compress (per_function_brotli=false),
      // so no decompressBrotli needed. For a compressed archive on a
      // host without DecompressionStream('br'), wire a sync decoder:
      //   decompressBrotli: (bytes, size) => myBrotli.decode(bytes),
    },
    // In archive mode the event carries `trampolinesReady` (true once
    // the initial fill has completed).
    onColdHit: (ev) =>
      console.log(
        `  [stub mode=${ev.mode} tid=${ev.tableId} ready=${ev.trampolinesReady}]`,
      ),
  });

  const inst = await loader.instantiate();
  if (inst.mode !== 'archive') throw new Error('expected archive mode');
  const tMs = (performance.now() - t0).toFixed(1);
  console.log(`instantiate() : ${tMs} ms`);
  console.log(
    `  trampoline fill: ${inst.archiveFillReport.modulesInstantiated} modules, ` +
      `${inst.archiveFillReport.slotsFilled} slots`,
  );

  // First cold call → JS synchronously compiles a micro-module for the
  // whole batch, swaps the table entries, and the wasm call returns.
  console.log(`  call_cold_a(5)  = ${inst.exports.call_cold_a(5)}`);
  // cold_b is in the same batch, so it hits the already-injected body
  // directly (no trampoline → no onColdHit this time).
  console.log(`  call_cold_b(10) = ${inst.exports.call_cold_b(10)}`);

  // Evict the batch. The underlying WebAssembly.Instance becomes GC-able
  // and both slots snap back to trampolines.
  const evicted = inst.archive.evictByTableIndex(1);
  console.log(`  evictByTableIndex(1) → ${evicted}`);

  // Re-calling triggers a fresh injection. onColdHit fires again.
  console.log(`  call_cold_a(7)  = ${inst.exports.call_cold_a(7)}  (re-injected)`);
}

banner('done');
