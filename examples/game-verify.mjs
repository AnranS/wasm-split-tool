// game-verify.mjs — end-to-end verifier for the `game.wat` archive build.
//
// Loads examples/out/04/archive/{primary.wasm, func_archive.bin,
// archive-manifest.json}, exercises every cold/hot export, and asserts
// each return value against an expected value computed in pure JS.
//
// Run:   node examples/game-verify.mjs  [path/to/archive/dir]

import { readFile } from 'node:fs/promises';
import { fileURLToPath } from 'node:url';
import { dirname, resolve } from 'node:path';
import { strict as assert } from 'node:assert';
import { brotliDecompressSync } from 'node:zlib';
import { WasmSplitLoader } from '../runtime/dist/index.js';

const HERE = dirname(fileURLToPath(import.meta.url));
const ARCHIVE_DIR =
  process.argv[2] !== undefined
    ? resolve(process.cwd(), process.argv[2])
    : resolve(HERE, 'out/04/archive');

// ─────────────────────── shared JS model of game.wat ──────────────────
//
// Mirrors the in-wasm LCG so we can predict rand() without calling it.
let modelRandState = 1;
function nextRand() {
  modelRandState = (Math.imul(modelRandState, 1103515245) + 12345) | 0;
  return modelRandState;
}

const banner = (s) =>
  console.log('\n' + '─'.repeat(58) + '\n' + s + '\n' + '─'.repeat(58));

// ─────────────────────────── load the archive ─────────────────────────
banner('loading archive from ' + ARCHIVE_DIR);

// When `wasm-split archive --output-dir DIR` is used, the primary lands
// at `DIR/primary.archive.wasm` (the archive-mode default). We still
// accept a legacy `primary.wasm` in case the caller overrode the name.
async function readFirst(paths) {
  for (const p of paths) {
    try {
      return await readFile(p);
    } catch (e) {
      if (e.code !== 'ENOENT') throw e;
    }
  }
  throw new Error(`none of these files exist: ${paths.join(', ')}`);
}

const [primary, archiveBin, manifest] = await Promise.all([
  readFirst([
    resolve(ARCHIVE_DIR, 'primary.archive.wasm'),
    resolve(ARCHIVE_DIR, 'primary.wasm'),
  ]),
  readFile(resolve(ARCHIVE_DIR, 'func_archive.bin')),
  readFile(resolve(ARCHIVE_DIR, 'archive-manifest.json')).then((b) =>
    JSON.parse(b.toString()),
  ),
]);

const coldCount = manifest.split_functions.length;
const batchSize = manifest.batch_size || coldCount;
const expectedBatches = Math.max(1, Math.ceil(coldCount / batchSize));

console.log(
  `  primary.wasm        ${primary.byteLength.toString().padStart(7)} bytes`,
);
console.log(
  `  func_archive.bin    ${archiveBin.byteLength.toString().padStart(7)} bytes`,
);
console.log(`  cold functions      ${coldCount}`);
console.log(
  `  batch_size          ${batchSize}  → ${expectedBatches} body batch(es)`,
);
console.log(
  `  per_function_brotli ${manifest.per_function_brotli}`,
);

const t0 = performance.now();
const coldHits = [];
const loader = new WasmSplitLoader({
  primary,
  archive: {
    source: archiveBin,
    manifest,
    trampolineFill: 'eager',
    // Node has no DecompressionStream('br') by default, and our archive
    // was built with per-function Brotli. Wire Node's sync Brotli so the
    // synchronous trampoline-inject path works. In a browser with
    // DecompressionStream('br') the default decoder is enough.
    decompressBrotli: manifest.per_function_brotli
      ? (bytes) => brotliDecompressSync(bytes)
      : undefined,
  },
  // `ev` is a discriminated union. Narrow on `mode` if you need archive-
  // only fields — here we just record the slot.
  onColdHit: (ev) => coldHits.push(ev.tableId),
});
const inst = await loader.instantiate();
if (inst.mode !== 'archive') {
  throw new Error(`expected archive mode, got ${inst.mode}`);
}
const tInstantiate = (performance.now() - t0).toFixed(1);

console.log(`  instantiate()       ${tInstantiate} ms`);
console.log(
  `  fillReport          ${inst.archiveFillReport.modulesInstantiated} trampoline modules / ${inst.archiveFillReport.slotsFilled} slots`,
);

// game.wat has exactly 4 distinct cold type signatures — one trampoline
// WebAssembly.Instance each, regardless of how many cold functions share
// them. This is archive mode's type-dedup guarantee.
const EXPECTED_TYPE_GROUPS = 4;
assert.equal(
  inst.archiveFillReport.modulesInstantiated,
  EXPECTED_TYPE_GROUPS,
  `expected ${EXPECTED_TYPE_GROUPS} trampoline modules (one per unique cold type), got ${inst.archiveFillReport.modulesInstantiated}`,
);
assert.equal(
  inst.archiveFillReport.slotsFilled,
  coldCount,
  'every cold slot got a trampoline',
);

const {
  frame_step,
  entity_update,
  rand,
  open_inventory,
  boss_battle_init,
  save_game,
  load_game,
  settings_apply,
  achievement_unlock,
  credits_show,
  credits_version,
  debug_dump,
  frame_count,
  read_mem,
  dispatch_i_i,
} = inst.exports;

// ─────────────────────── hot path (no cold compile) ───────────────────
banner('1. hot-only exports (must not trigger trampoline)');

const hitsBefore = coldHits.length;
assert.equal(frame_step(10), 10);
assert.equal(frame_step(7), 17);
assert.equal(frame_count(), 17);
entity_update(0, 5);
assert.equal(read_mem(0), 5);
entity_update(0, 3);
assert.equal(read_mem(0), 8);
assert.equal(
  coldHits.length,
  hitsBefore,
  'hot-only calls must not hit any cold trampoline',
);
console.log('  frame_step / entity_update / memory : ok (no cold hits)');

// ─────────────────────────── pure cold paths ──────────────────────────
banner('2. cold functions — pure (no dependencies)');

// credits_version is the simplest cold: no params, constant return.
assert.equal(credits_version(), 20260420);
// credits_show reads the shared mutable global.
assert.equal(credits_show(), 17);
// settings_apply takes 2 args, pure arithmetic.
assert.equal(settings_apply(3, 42), 72);
console.log('  credits_version / credits_show / settings_apply : ok');

// ───────────────── cold + shared memory + shared globals ──────────────
banner('3. cold paths touching memory + globals');

save_game(1); // writes mem[1028] = frame_count (17)
assert.equal(load_game(1), 17);
save_game(2); // writes mem[1032] = 17
assert.equal(load_game(2), 17);

// achievement_unlock calls save_game (cold→cold): writes mem[1024+id*4]=17,
// returns score + 1.
assert.equal(achievement_unlock(0, 99), 100);
assert.equal(load_game(0), 17);

// debug_dump writes mem[0].
debug_dump(4242);
assert.equal(read_mem(0), 4242);
console.log('  save_game / load_game / achievement_unlock / debug_dump : ok');

// ───────────────────── cold → hot direct-call rewrite ─────────────────
banner('4. cold → hot rewrite (open_inventory calls $rand)');

// open_inventory(n) = n*10 + (rand() & 0xff)
const oi5 = open_inventory(5);
const expectedOi5 = 5 * 10 + (nextRand() & 0xff);
assert.equal(oi5, expectedOi5);
console.log(`  open_inventory(5)   = ${oi5}  (expected ${expectedOi5})`);

// ───────────────── cold → cold direct-call rewrite (archive) ──────────
banner('5. cold → cold rewrite (boss_battle_init → open_inventory → rand)');

// boss_battle_init(level) = level*1000 + (level*10 + (rand() & 0xff))
const bb3 = boss_battle_init(3);
const expectedBb3 = 3 * 1000 + (3 * 10 + (nextRand() & 0xff));
assert.equal(bb3, expectedBb3);
console.log(`  boss_battle_init(3) = ${bb3}  (expected ${expectedBb3})`);

// ─────────────────────── call_indirect dispatcher ─────────────────────
banner('6. dispatch_i_i — indirect calls through the shared table');

// Layout (from game.wat comment): funcidx 0 = frame_step (hot),
// 3 = open_inventory (cold), 6 = load_game (cold).
assert.equal(dispatch_i_i(6, 1), 17, 'dispatch → load_game(1) == 17');

// dispatch → open_inventory(4) consumes one rand tick.
const dispOi = dispatch_i_i(3, 4);
const expectedDispOi = 4 * 10 + (nextRand() & 0xff);
assert.equal(dispOi, expectedDispOi);
console.log(`  dispatch_i_i(3,4)   = ${dispOi}  (open_inventory via call_indirect)`);

// ─────────────────── evict then re-call (re-inject path) ──────────────
banner('7. evict + re-call');

// table slot 3 is open_inventory. Eviction snaps the whole batch that
// contained it back to its trampoline; the next call synthesizes a new
// body instance.
const hitsBeforeEvict = coldHits.length;
const evicted = inst.archive.evictByTableIndex(3);
assert.equal(evicted, true, 'evicting a live batch must return true');
console.log(`  archive.evictByTableIndex(3) → ${evicted}`);

const oi7 = open_inventory(7);
const expectedOi7 = 7 * 10 + (nextRand() & 0xff);
assert.equal(oi7, expectedOi7);
assert.ok(
  coldHits.length > hitsBeforeEvict,
  'post-eviction call must re-trigger the trampoline (onColdHit fires)',
);
console.log(
  `  open_inventory(7)   = ${oi7} (trampoline fired ${coldHits.length - hitsBeforeEvict}× after eviction)`,
);

// ─────────────────────────────── summary ──────────────────────────────
banner('ALL ASSERTIONS PASSED');
console.log(`  total cold trampoline hits observed: ${coldHits.length}`);
console.log(`  rand() sequence advanced: ${modelRandState | 0}`);
