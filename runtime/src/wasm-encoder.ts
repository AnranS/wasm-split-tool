/**
 * Minimal WebAssembly binary encoder. Just enough to assemble a
 * trampoline / single-function micro-module at runtime. Everything here
 * is push-style: a byte buffer with cursor bookkeeping, so allocations
 * stay down to O(1) `Uint8Array` per section instead of O(instruction)
 * arrays.
 *
 * Intentional non-goals:
 * - no validation (we feed the result straight to
 *   `WebAssembly.Module`, which will validate),
 * - no general "emit arbitrary wasm" abstraction — we only cover the
 *   handful of opcodes the trampolines and body modules actually need.
 */

export const WASM_MAGIC = [0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];

export const SectionId = {
  Type: 1,
  Import: 2,
  Function: 3,
  Table: 4,
  Memory: 5,
  Global: 6,
  Export: 7,
  Start: 8,
  Element: 9,
  Code: 10,
  Data: 11,
} as const;

/** Wasm value-type bytes (matches spec encoding). */
export const ValType = {
  I32: 0x7f,
  I64: 0x7e,
  F32: 0x7d,
  F64: 0x7c,
  V128: 0x7b,
  FuncRef: 0x70,
  ExternRef: 0x6f,
} as const;

/**
 * Growable byte buffer. We intentionally avoid `TextEncoder` / `Buffer`
 * so this file is usable in any JS runtime (browser, Node, Deno, JSC).
 */
export class BytesBuilder {
  private buf: Uint8Array;
  private len = 0;

  constructor(initialCapacity = 64) {
    this.buf = new Uint8Array(initialCapacity);
  }

  get length(): number {
    return this.len;
  }

  toUint8Array(): Uint8Array {
    return this.buf.subarray(0, this.len);
  }

  toCopy(): Uint8Array {
    return new Uint8Array(this.buf.subarray(0, this.len));
  }

  byte(v: number): this {
    this.ensure(1);
    this.buf[this.len++] = v & 0xff;
    return this;
  }

  bytes(src: ArrayLike<number>): this {
    const n = src.length;
    this.ensure(n);
    this.buf.set(src as Uint8Array | number[], this.len);
    this.len += n;
    return this;
  }

  /** Unsigned LEB128. */
  u32(v: number): this {
    let value = v >>> 0; // coerce to unsigned
    while (true) {
      const byte = value & 0x7f;
      value = value >>> 7;
      if (value === 0) {
        this.byte(byte);
        return this;
      }
      this.byte(byte | 0x80);
    }
  }

  /** Signed LEB128. */
  i32(v: number): this {
    let value = v | 0;
    while (true) {
      const byte = value & 0x7f;
      const next = value >> 7;
      const signBit = byte & 0x40;
      if ((next === 0 && signBit === 0) || (next === -1 && signBit !== 0)) {
        this.byte(byte);
        return this;
      }
      this.byte(byte | 0x80);
      value = next;
    }
  }

  /** UTF-8 name: `u32 len; bytes[len]`. Names are 7-bit ASCII in our case. */
  name(s: string): this {
    // Fast path: assume pure ASCII (it's all JS-side identifiers).
    const n = s.length;
    const bytes = new Uint8Array(n);
    for (let i = 0; i < n; i++) {
      const cc = s.charCodeAt(i);
      if (cc > 0x7f) {
        // Fallback for non-ASCII (shouldn't happen with our import
        // namespaces but handle it for robustness).
        return this.utf8Name(s);
      }
      bytes[i] = cc;
    }
    this.u32(n);
    return this.bytes(bytes);
  }

  private utf8Name(s: string): this {
    const bytes = new TextEncoder().encode(s);
    this.u32(bytes.length);
    return this.bytes(bytes);
  }

  private ensure(extra: number): void {
    const needed = this.len + extra;
    if (needed <= this.buf.length) return;
    let cap = this.buf.length * 2;
    while (cap < needed) cap *= 2;
    const next = new Uint8Array(cap);
    next.set(this.buf);
    this.buf = next;
  }
}

/**
 * Append `[sectionId, u32(payload.length), payload]` to `out`.
 *
 * If `payload` is empty, nothing is written — emitting an empty section
 * is legal but pointless, and some tooling (e.g. Safari on old iOS)
 * has historically rejected empty section headers it didn't expect.
 */
export function writeSection(
  out: BytesBuilder,
  sectionId: number,
  payload: Uint8Array,
): void {
  if (payload.length === 0) return;
  out.byte(sectionId);
  out.u32(payload.length);
  out.bytes(payload);
}

/** Write a wasm module preamble `\0asm\1\0\0\0`. */
export function writeWasmPreamble(out: BytesBuilder): void {
  out.bytes(WASM_MAGIC);
}
