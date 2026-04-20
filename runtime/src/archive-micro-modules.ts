/**
 * Construct the tiny wasm modules that back the archive loader:
 *
 * - **Trampoline module** — one per unique cold type signature. Minimal
 *   hand-crafted imports (wait + waitTableId + table only, ~30 bytes),
 *   one local function whose body reads `$waitTableId` and re-dispatches
 *   via `call_indirect`. Elem section installs the trampoline into every
 *   cold table slot that uses this type.
 *
 * - **Body module** — one (or one per N-sized batch) for the real
 *   function bodies. Reuses the *verbatim* Type + Import sections from
 *   the archive so the body's `type N` / `global.get N` / `call N`
 *   references stay valid without any rewriting. An active Elem segment
 *   overwrites the trampoline at the owning table slot.
 *
 * The split between the two module kinds is deliberate: the trampoline
 * module stays featherweight (no verbatim 20KB-ish import sections
 * attached to it), so it's cheap to compile at startup even when we
 * emit ~100 of them (one per unique type). The heavy verbatim imports
 * only ride along with the body modules, whose count we can amortise
 * via batching.
 */

import type { Archive, ArchiveEntry, CompactTypeSig } from './archive-format.js';
import {
  BytesBuilder,
  SectionId,
  ValType,
  writeSection,
  writeWasmPreamble,
} from './wasm-encoder.js';

/**
 * How the runtime tells the trampoline module which host names to
 * import for its `wait` / `waitTableId` / `table` imports. The default
 * matches the Rust-side constants (`wasm_split` / `primary`) and the
 * fields of `ArchiveManifest`.
 */
export interface MicroModuleNaming {
  /** e.g. `"wasm_split"` — namespace for wait + waitTableId. */
  splitNamespace: string;
  /** e.g. `"primary"` — namespace for the shared table. */
  primaryNamespace: string;
  /** Name of the wait function import (must match manifest.wait_function or archive convention). */
  waitFunction: string;
  /** Name of the waitTableId global import (must match manifest.wait_global). */
  waitGlobal: string;
  /** Table name under the primary namespace (always `"table"` for wasm-split). */
  tableName: string;
}

export const DEFAULT_NAMING: MicroModuleNaming = {
  splitNamespace: 'wasm_split',
  primaryNamespace: 'primary',
  waitFunction: 'wait',
  waitGlobal: '__wasm_split_waitTableId',
  tableName: 'table',
};

/**
 * Build a trampoline module for a single type signature. Every cold
 * slot in `tableSlots` will be overwritten (on instantiation) with a
 * funcref to this module's one function, whose body does:
 *
 * ```
 * call $wait                      ;; (import): runs JS handleWait(),
 *                                 ;;          which reads waitTableId and injects
 * local.get 0 .. local.get (n-1)  ;; forward params
 * global.get $waitTableId         ;; target slot, set by the primary stub
 * call_indirect (type T) (table 0)
 * ```
 *
 * The caller (a primary-side stub, in our system) is responsible for
 * `global.set $waitTableId = <slot>` *before* the `call_indirect` that
 * lands on this trampoline — otherwise the trampoline re-dispatches to
 * a stale slot. The archive-mode primary builder does exactly that.
 *
 * `tableSize` is the initial size of the imported table; wasm requires
 * the import declaration's initial to be ≤ the imported table's actual
 * initial, so we pass the archive's `tableSize` through.
 */
export function buildTrampolineModule(
  sig: CompactTypeSig,
  tableSlots: readonly number[],
  tableSize: number,
  naming: MicroModuleNaming = DEFAULT_NAMING,
): Uint8Array {
  if (tableSlots.length === 0) {
    throw new Error('buildTrampolineModule: needs at least one table slot');
  }

  const out = new BytesBuilder(256);
  writeWasmPreamble(out);

  // Type section: two types.
  //   type 0 = () -> ()             (for $wait)
  //   type 1 = (params) -> (results) (the trampoline itself)
  const types = new BytesBuilder(32);
  types.u32(2);
  // type 0: () -> ()
  types.byte(0x60).u32(0).u32(0);
  // type 1: trampoline
  types
    .byte(0x60)
    .u32(sig.params.length)
    .bytes(sig.params)
    .u32(sig.results.length)
    .bytes(sig.results);
  writeSection(out, SectionId.Type, types.toUint8Array());

  // Import section.
  //   import 0 (func):   splitNamespace.waitFunction      type 0
  //   import 1 (global): splitNamespace.waitGlobal        i32 mut
  //   import 2 (table):  primaryNamespace.tableName       funcref, initial=tableSize
  const imports = new BytesBuilder(96);
  imports.u32(3);
  // func import
  imports
    .name(naming.splitNamespace)
    .name(naming.waitFunction)
    .byte(0x00) // import kind = func
    .u32(0); // type index 0
  // global import
  imports
    .name(naming.splitNamespace)
    .name(naming.waitGlobal)
    .byte(0x03) // import kind = global
    .byte(ValType.I32)
    .byte(0x01); // mutable
  // table import: kind=0x01, elemtype=funcref, limits: 0 = no max, 1 = has max.
  // We emit "no max" (flag=0) + initial — wasm allows importing a table as
  // long as the import's declared initial is ≤ the exported initial.
  imports
    .name(naming.primaryNamespace)
    .name(naming.tableName)
    .byte(0x01) // import kind = table
    .byte(ValType.FuncRef)
    .byte(0x00) // flags: no max
    .u32(tableSize);
  writeSection(out, SectionId.Import, imports.toUint8Array());

  // Function section: one function with type index 1 (the trampoline type).
  const funcs = new BytesBuilder(4);
  funcs.u32(1).u32(1);
  writeSection(out, SectionId.Function, funcs.toUint8Array());

  // Element section: one passive-looking active segment per table slot.
  // We don't try to coalesce here because the trampoline is a single
  // funcref and slots for a given type aren't necessarily contiguous.
  //
  // Our trampoline's funcidx is `1` (index 0 = imported $wait, index 1 =
  // our local function).
  const elems = new BytesBuilder(32);
  elems.u32(tableSlots.length);
  for (const slot of tableSlots) {
    // Active segment, default table (flag 0): offset expr + funcref list.
    elems.byte(0x00);
    // i32.const <slot>; end
    elems.byte(0x41).i32(slot).byte(0x0b);
    elems.u32(1).u32(1); // 1 funcref; funcidx = 1 (our local)
  }
  writeSection(out, SectionId.Element, elems.toUint8Array());

  // Code section: one function.
  //   locals: none (we use params directly).
  //   body:
  //     call 0               ;; 0x10 0x00  (wait — JS reads waitTableId)
  //     local.get 0..n-1     ;; 0x20 <idx>
  //     global.get 0         ;; 0x23 0x00  (waitTableId — set by primary stub)
  //     call_indirect t=1 x=0;; 0x11 0x01 0x00
  //     end                  ;; 0x0b
  //
  // The `wait` import is typed `() -> ()` (same as the traditional split
  // mode) — JS reads the `waitTableId` global directly because the
  // primary stub already set it before `call_indirect`-ing into us.
  const body = new BytesBuilder(32);
  body.u32(0); // 0 local-group entries
  body.byte(0x10).u32(0);
  for (let i = 0; i < sig.params.length; i++) {
    body.byte(0x20).u32(i);
  }
  body.byte(0x23).u32(0);
  body.byte(0x11).u32(1).u32(0);
  body.byte(0x0b);

  const code = new BytesBuilder(body.length + 8);
  code.u32(1); // 1 function body
  code.u32(body.length).bytes(body.toUint8Array());
  writeSection(out, SectionId.Code, code.toUint8Array());

  return out.toCopy();
}

/**
 * Body to inject into the Code section of a body micro-module. The
 * runtime supplies `bytes` — the *already-decompressed* raw body of one
 * archive entry (the exact bytes the Rust side extracted from the
 * archive-ready secondary's Code section, including the leading local
 * declarations).
 */
export interface DecodedBody {
  entry: ArchiveEntry;
  bytes: Uint8Array;
}

/**
 * Build a body micro-module for one or more archive entries. The
 * returned module, when instantiated against primary's exports, writes
 * each entry's real function body into its owning shared-table slot
 * via an active Elem segment — overwriting the trampoline that was
 * sitting there.
 *
 * Preconditions:
 * - Every entry in `bodies` must belong to the passed-in `archive`
 *   (same index-table identity).
 * - Batching more than one entry per module is fine as long as the
 *   caller groups entries that can share the same Code section
 *   (type-checking happens at wasm instantiation time, so passing
 *   mismatched types will throw a clear `LinkError`).
 */
export function buildBodyModule(archive: Archive, bodies: readonly DecodedBody[]): Uint8Array {
  if (bodies.length === 0) {
    throw new Error('buildBodyModule: needs at least one body');
  }

  const out = new BytesBuilder(256 + archive.typeSection.length + archive.importSection.length);
  writeWasmPreamble(out);

  // Reuse the archive's Type + Import sections verbatim. Any funcidx /
  // typeidx / globalidx reference baked into the body bytes is still
  // valid in the new module because these section contents are bit-
  // identical to what the archive-ready secondary emitted.
  writeSection(out, SectionId.Type, archive.typeSection);
  writeSection(out, SectionId.Import, archive.importSection);

  // Function section: one entry per body, each with its recorded typeIndex.
  const funcs = new BytesBuilder(16);
  funcs.u32(bodies.length);
  for (const b of bodies) {
    funcs.u32(b.entry.typeIndex);
  }
  writeSection(out, SectionId.Function, funcs.toUint8Array());

  // Element section: one active segment per body, writing that body's
  // local-function funcref into its target slot.
  //
  // Local funcidxs start at `archive.importFuncCount` (imports come
  // first in the funcidx space). Our locals are in the same order as
  // `bodies`, so body[i]'s funcidx is `importFuncCount + i`.
  const elems = new BytesBuilder(16 + 12 * bodies.length);
  elems.u32(bodies.length);
  for (let i = 0; i < bodies.length; i++) {
    const slot = bodies[i]!.entry.tableIndex;
    const funcidx = archive.importFuncCount + i;
    elems.byte(0x00); // active, table 0
    elems.byte(0x41).i32(slot).byte(0x0b); // offset = i32.const slot
    elems.u32(1).u32(funcidx);
  }
  writeSection(out, SectionId.Element, elems.toUint8Array());

  // Code section: one entry per body, using the raw bytes verbatim.
  //
  // Each entry in the wasm Code section is `u32 body_size; body_bytes`
  // where body_bytes = locals_count_leb + local_decls + expr + end.
  // The archive body is already that exact shape — we just prefix its
  // length.
  let codeTotal = 0;
  for (const b of bodies) {
    codeTotal += b.bytes.length + lebU32Size(b.bytes.length);
  }
  const code = new BytesBuilder(codeTotal + 8);
  code.u32(bodies.length);
  for (const b of bodies) {
    code.u32(b.bytes.length);
    code.bytes(b.bytes);
  }
  writeSection(out, SectionId.Code, code.toUint8Array());

  return out.toCopy();
}

/** Bytes a value takes in unsigned LEB128. */
function lebU32Size(v: number): number {
  let value = v >>> 0;
  let n = 0;
  do {
    n++;
    value >>>= 7;
  } while (value !== 0);
  return n;
}
