#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
DIST="$ROOT/wasm/dist"

EXTRA_ARGS=()
if [[ "${1:-}" == "--no-bundled-font" ]]; then
  EXTRA_ARGS+=(--no-default-features)
fi

cd "$ROOT"
RUSTFLAGS="-D warnings" cargo build -p fpdf-wasm --target wasm32-unknown-unknown --profile wasm-release "${EXTRA_ARGS[@]}"

mkdir -p "$DIST"
cp "$ROOT/target/wasm32-unknown-unknown/wasm-release/fpdf_wasm.wasm" "$DIST/fpdf_wasm.wasm"

if command -v wasm-opt >/dev/null 2>&1; then
  wasm-opt -O3 --enable-bulk-memory --enable-sign-ext -o "$DIST/fpdf_wasm.wasm" "$DIST/fpdf_wasm.wasm"
fi

cp "$ROOT/wasm/js/"* "$DIST/"

SIZE=$(wc -c < "$DIST/fpdf_wasm.wasm")
echo "Built $DIST/fpdf_wasm.wasm ($SIZE bytes)"
