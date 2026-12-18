#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
DIST="$ROOT/wasm/dist"

EXTRA_ARGS=()
NO_BUNDLED_FONT=0
if [[ "${1:-}" == "--no-bundled-font" ]]; then
  EXTRA_ARGS+=(--no-default-features)
  NO_BUNDLED_FONT=1
fi

cd "$ROOT"
RUSTFLAGS="-D warnings" cargo build -p fpdf-wasm --target wasm32-unknown-unknown --profile wasm-release "${EXTRA_ARGS[@]}"

rm -rf "$DIST"
mkdir -p "$DIST"
cp "$ROOT/target/wasm32-unknown-unknown/wasm-release/fpdf_wasm.wasm" "$DIST/fpdf_wasm.wasm"

if command -v wasm-opt >/dev/null 2>&1; then
  wasm-opt -O3 --enable-bulk-memory --enable-sign-ext -o "$DIST/fpdf_wasm.wasm" "$DIST/fpdf_wasm.wasm"
fi

cp "$ROOT/wasm/js/"* "$DIST/"
cp "$ROOT/wasm/README.md" "$DIST/README.md"
cp "$ROOT/wasm/llms.txt" "$DIST/llms.txt"
cp "$ROOT/LICENSE" "$DIST/LICENSE"
if [[ "$NO_BUNDLED_FONT" -eq 0 ]]; then
  cp "$ROOT/wasm/fonts/LICENSE_LIBERATION" "$DIST/LICENSE_LIBERATION"
fi

SIZE=$(wc -c < "$DIST/fpdf_wasm.wasm")
echo "Built $DIST/fpdf_wasm.wasm ($SIZE bytes)"
