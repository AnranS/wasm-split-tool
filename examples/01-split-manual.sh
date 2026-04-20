#!/usr/bin/env bash
# 01-split-manual.sh — classic split mode with a hand-written cold list.
#
# Input : demo.wat
# Output: examples/out/01/{primary.wasm, secondary.wasm, split-manifest.json}
#
# The cold list lives in demo.split.txt and selects cold_a + cold_b by name.
# After the split, `primary.wasm` holds hot + hot2 + trampoline stubs for
# cold_a / cold_b; `secondary.wasm` holds the real cold bodies.

set -euo pipefail

HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$HERE/.." && pwd)
OUT="$HERE/out/01"
WASM_SPLIT=${WASM_SPLIT:-"$ROOT/target/release/wasm-split"}

mkdir -p "$OUT"

echo "==> compiling demo.wat → demo.wasm (with name section)"
wat2wasm --debug-names "$HERE/demo.wat" -o "$OUT/demo.wasm"

echo "==> wasm-split split"
"$WASM_SPLIT" split \
  --input       "$OUT/demo.wasm" \
  --cold-list   "$HERE/demo.split.txt" \
  --output-dir  "$OUT"

echo
echo "==> sizes"
du -b "$OUT/demo.wasm" "$OUT/primary.wasm" "$OUT/secondary.wasm" 2>/dev/null \
  || wc -c "$OUT/demo.wasm" "$OUT/primary.wasm" "$OUT/secondary.wasm"

echo
echo "==> manifest"
cat "$OUT/split-manifest.json"

echo
echo "Done. Inspect the split further with:"
echo "  wasm-objdump -x $OUT/primary.wasm | less"
echo "  wasm-objdump -x $OUT/secondary.wasm | less"
