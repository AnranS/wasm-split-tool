#!/usr/bin/env bash
# 04-complex-demo.sh — end-to-end demo on a richer module (game.wat).
#
# Input : game.wat (12 funcs; 9 cold across 4 distinct type sigs; cold→hot
#         and cold→cold direct calls; shared mutable globals + data seg)
# Output: examples/out/04/{split,archive,archive-batch3}/…
# Verify: runs `node examples/game-verify.mjs` against the default archive
#         build, asserting every cold/hot export's return value.
#
# This is the script to run if you want to see:
#   - archive mode's trampoline dedup by type signature (4 types → 4 trampoline
#     WebAssembly.Instances, regardless of how many cold functions share them);
#   - batching (9 cold funcs, batch_size=3 → 3 body batches);
#   - cold→hot direct-call rewriting (open_inventory calls $rand);
#   - cold→cold direct-call rewriting in archive mode (boss_battle_init →
#     open_inventory, achievement_unlock → save_game);
#   - evict + re-inject through the runtime API.

set -euo pipefail

HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$HERE/.." && pwd)
OUT="$HERE/out/04"
WASM_SPLIT=${WASM_SPLIT:-"$ROOT/target/release/wasm-split"}

mkdir -p "$OUT/split" "$OUT/archive" "$OUT/archive-batch3"

if [[ ! -x "$WASM_SPLIT" ]]; then
  echo "wasm-split not found at $WASM_SPLIT — run 'cargo build --release' first" >&2
  exit 1
fi
if ! command -v wat2wasm >/dev/null; then
  echo "wat2wasm (wabt) required on PATH" >&2
  exit 1
fi

echo "==> compiling game.wat → game.wasm"
wat2wasm --debug-names "$HERE/game.wat" -o "$OUT/game.wasm"

echo
echo "==> A. classic split mode (primary.wasm + secondary.wasm)"
"$WASM_SPLIT" split \
  --input      "$OUT/game.wasm" \
  --cold-list  "$HERE/game.split.txt" \
  --output-dir "$OUT/split"

echo
echo "==> B. archive mode, default batch_size=32 (all 9 bodies in 1 batch)"
"$WASM_SPLIT" archive \
  --input      "$OUT/game.wasm" \
  --cold-list  "$HERE/game.split.txt" \
  --output-dir "$OUT/archive"

echo
echo "==> C. archive mode, --batch-size 3 (9 cold funcs → 3 batches)"
"$WASM_SPLIT" archive \
  --input      "$OUT/game.wasm" \
  --cold-list  "$HERE/game.split.txt" \
  --output-dir "$OUT/archive-batch3" \
  --batch-size 3

echo
echo "==> artifact sizes"
for f in \
  "$OUT/game.wasm" \
  "$OUT/split/primary.wasm" \
  "$OUT/split/secondary.wasm" \
  "$OUT/archive/primary.archive.wasm" \
  "$OUT/archive/func_archive.bin" \
  "$OUT/archive-batch3/primary.archive.wasm" \
  "$OUT/archive-batch3/func_archive.bin"
do
  rel=${f#"$HERE/"}
  printf "  %-48s %8d bytes\n" "$rel" "$(wc -c <"$f")"
done

echo
summarize_manifest() {
  local path=$1
  if command -v jq >/dev/null; then
    jq '{
      table_size,
      per_function_brotli,
      batch_size,
      num_cold_funcs: (.split_functions | length),
      archive_raw_bytes: .archive.raw_body_bytes,
      archive_stored_bytes: .archive.stored_body_bytes
    }' "$path"
  else
    cat "$path"
  fi
}

echo "==> default archive manifest summary"
summarize_manifest "$OUT/archive/archive-manifest.json"

echo
echo "==> batch=3 archive manifest summary"
summarize_manifest "$OUT/archive-batch3/archive-manifest.json"

echo
echo "==> running Node verifier (asserts every export)"
cd "$ROOT"
node examples/game-verify.mjs examples/out/04/archive

echo
echo "Done. Try also:"
echo "  node examples/game-verify.mjs examples/out/04/archive-batch3"
