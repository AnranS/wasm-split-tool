#!/usr/bin/env bash
# 02-archive-mode.sh — wasmcode2-style archive mode for iOS WebViews.
#
# Input : demo.wat
# Output: examples/out/02/{default,nocompress,batch1}/{
#           primary.archive.wasm,
#           func_archive.bin,
#           archive-manifest.json
#         }
#
# Archive mode produces primary + ONE function archive (WSAR format). At
# runtime the archive is parsed and decomposed into micro-modules, one per
# cold function (or per batch). The iOS JavaScriptCore JIT never sees the
# whole cold set at once, so memory stays flat.
#
# Showcases:
#   * --cold-list        (preferred name; --split-list is still an alias)
#   * --output-dir       (single-arg output routing, no output collisions)
#   * --json             (machine-readable summary for CI)
#   * --no-compress      (skip Brotli on the function bodies)
#   * --batch-size 1     (one WebAssembly.Instance per cold fn)
#   * --strict-cold-to-hot (bail if any cold-body still calls a hot fn
#                           directly; use when you want the CLI to fail
#                           loudly instead of rewriting the call).

set -euo pipefail

HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$HERE/.." && pwd)
OUT="$HERE/out/02"
WASM_SPLIT=${WASM_SPLIT:-"$ROOT/target/release/wasm-split"}

mkdir -p "$OUT"

echo "==> compiling demo.wat → demo.wasm"
wat2wasm --debug-names "$HERE/demo.wat" -o "$OUT/demo.wasm"

echo
echo "==> variant A — default (batch_size=32, per-function brotli q=6)"
"$WASM_SPLIT" archive \
  --input      "$OUT/demo.wasm" \
  --cold-list  "$HERE/demo.split.txt" \
  --output-dir "$OUT/default" \
  --json

echo
echo "==> variant B — --no-compress (bigger archive, zero runtime decompress)"
"$WASM_SPLIT" archive \
  --input      "$OUT/demo.wasm" \
  --cold-list  "$HERE/demo.split.txt" \
  --output-dir "$OUT/nocompress" \
  --no-compress

echo
echo "==> variant C — --batch-size 1 (one WebAssembly.Instance per cold fn)"
"$WASM_SPLIT" archive \
  --input      "$OUT/demo.wasm" \
  --cold-list  "$HERE/demo.split.txt" \
  --output-dir "$OUT/batch1" \
  --batch-size 1

echo
echo "==> size comparison"
for d in default nocompress batch1; do
  f="$OUT/$d/func_archive.bin"
  p="$OUT/$d/primary.archive.wasm"
  printf "  [%-10s] primary=%8d B  archive=%8d B\n" "$d" "$(wc -c <"$p")" "$(wc -c <"$f")"
done

echo
echo "==> default archive manifest (abbreviated)"
if command -v jq >/dev/null; then
  jq '{
    schema_version,
    tool_version,
    primary,
    archive,
    table_size,
    per_function_brotli,
    batch_size,
    num_functions: (.split_functions | length)
  }' "$OUT/default/archive-manifest.json"
else
  cat "$OUT/default/archive-manifest.json"
fi

echo
echo "Done. Use these artifacts from the runtime via:"
echo "  const manifest = await fetch('…/archive-manifest.json').then(r => r.json());"
echo "  new WasmSplitLoader({"
echo "    primary: '…/primary.archive.wasm',"
echo "    archive: { source: '…/func_archive.bin', manifest,"
echo "               trampolineFill: 'eager' }"
echo "  })"
echo
echo "Browser demo: examples/browser-archive/"
echo "Node demo:    examples/node-load/"
