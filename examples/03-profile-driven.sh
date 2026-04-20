#!/usr/bin/env bash
# 03-profile-driven.sh — full prepare → collect → split loop, no
# hand-written cold list.
#
# Real pipeline: a playtester runs the instrumented wasm and
# `prepare-client.js` POSTs funcidxs it sees to `collect`'s HTTP endpoint.
# This script simulates that role with a few `curl` uploads, then splits
# using the harvested hot list.
#
# Output: examples/out/03/{
#   demo.wasm, instrumented.wasm,
#   prepare-manifest.json, prepare-client.js,
#   hot-funcidx.txt, collect-summary.json,
#   primary.wasm, secondary.wasm, split-manifest.json,
#   archive.primary.wasm, func_archive.bin, archive-manifest.json
# }

set -euo pipefail

HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$HERE/.." && pwd)
OUT="$HERE/out/03"
WASM_SPLIT=${WASM_SPLIT:-"$ROOT/target/release/wasm-split"}
PORT=${PORT:-9876}

mkdir -p "$OUT"

echo "==> compiling demo.wat → demo.wasm"
wat2wasm --debug-names "$HERE/demo.wat" -o "$OUT/demo.wasm"

echo
echo "==> 1/4 prepare — instrument every local function (bitmap mode)"
"$WASM_SPLIT" prepare \
  --input          "$OUT/demo.wasm" \
  --output         "$OUT/instrumented.wasm" \
  --manifest-out   "$OUT/prepare-manifest.json" \
  --client-js-out  "$OUT/prepare-client.js" \
  --mode           bitmap

echo "    instrumented: $(wc -c <"$OUT/instrumented.wasm") bytes \
(original $(wc -c <"$OUT/demo.wasm")), \
$(jq -r .total_local_funcs "$OUT/prepare-manifest.json") local funcs"

echo
echo "==> 2/4 collect — spawn local HTTP sink on :$PORT"
"$WASM_SPLIT" collect \
  --listen      "127.0.0.1:$PORT" \
  --out         "$OUT/hot-funcidx.txt" \
  --summary-out "$OUT/collect-summary.json" \
  --flush-interval-ms 0 \
  --format text \
  >"$OUT/collect.log" 2>&1 &
COLLECT_PID=$!
trap 'kill $COLLECT_PID 2>/dev/null || true' EXIT

# wait for /health
for _ in $(seq 1 50); do
  if curl -fsS "http://127.0.0.1:$PORT/health" >/dev/null 2>&1; then break; fi
  sleep 0.05
done

echo "    collector up (pid $COLLECT_PID)"

echo
echo "==> 3/4 simulate a playthrough — POST funcidxs as Uint32Array"
# Send { $hot=0, $hot2=3 } as two separate batches.
# curl reads raw little-endian u32 bytes from stdin; printf builds them.
#   0x00 0x00 0x00 0x00   → fid 0  (hot)
printf '\x00\x00\x00\x00' | curl -fsS --data-binary @- \
  -H 'Content-Type: application/octet-stream' \
  "http://127.0.0.1:$PORT/report"
#   0x03 0x00 0x00 0x00   → fid 3  (hot2)
printf '\x03\x00\x00\x00' | curl -fsS --data-binary @- \
  -H 'Content-Type: application/octet-stream' \
  "http://127.0.0.1:$PORT/report"

echo "    /stats → $(curl -fsS "http://127.0.0.1:$PORT/stats")"

curl -fsS -X POST "http://127.0.0.1:$PORT/finalize" >/dev/null || true
wait $COLLECT_PID 2>/dev/null || true
trap - EXIT

echo "    hot list:"
sed 's/^/      /' "$OUT/hot-funcidx.txt"

echo
echo "==> 4a/4 split using the harvested hot list (cold = local − hot)"
"$WASM_SPLIT" split \
  --input         "$OUT/demo.wasm" \
  --hot-list      "$OUT/hot-funcidx.txt" \
  --primary-out   "$OUT/primary.wasm" \
  --secondary-out "$OUT/secondary.wasm" \
  --manifest-out  "$OUT/split-manifest.json"

echo "    primary $(wc -c <"$OUT/primary.wasm") B, \
secondary $(wc -c <"$OUT/secondary.wasm") B, \
cold fns: $(jq '.split_functions | length' "$OUT/split-manifest.json")"

echo
echo "==> 4b/4 same hot list, but archive mode"
"$WASM_SPLIT" archive \
  --input         "$OUT/demo.wasm" \
  --hot-list      "$OUT/hot-funcidx.txt" \
  --primary-out   "$OUT/archive.primary.wasm" \
  --archive-out   "$OUT/func_archive.bin" \
  --manifest-out  "$OUT/archive-manifest.json"

echo "    archive primary $(wc -c <"$OUT/archive.primary.wasm") B, \
archive $(wc -c <"$OUT/func_archive.bin") B"

echo
echo "Done. The hot list drove both modes without manual curation."
