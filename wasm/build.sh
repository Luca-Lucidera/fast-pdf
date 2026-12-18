#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
DIST="$ROOT/wasm/dist"

EXTRA_ARGS=()
NO_BUNDLED_FONT=0
# WebAssembly SIMD (128-bit) speeds up JPEG decoding and image drawing; every current browser,
# Node.js, Bun and Deno support it. `--no-simd` builds for older runtimes (e.g. Safari < 16.4).
SIMD=1
for arg in "$@"; do
  case "$arg" in
    --no-bundled-font)
      EXTRA_ARGS+=(--no-default-features)
      NO_BUNDLED_FONT=1
      ;;
    --no-simd) SIMD=0 ;;
    *) echo "unknown option: $arg" >&2; exit 2 ;;
  esac
done

RUST_FLAGS="-D warnings"
WASM_OPT_FEATURES=(--enable-bulk-memory --enable-sign-ext)
if [[ "$SIMD" -eq 1 ]]; then
  RUST_FLAGS="$RUST_FLAGS -C target-feature=+simd128"
  WASM_OPT_FEATURES+=(--enable-simd)
fi

cd "$ROOT"
RUSTFLAGS="$RUST_FLAGS" cargo build -p fpdf-wasm --target wasm32-unknown-unknown --profile wasm-release "${EXTRA_ARGS[@]}"

rm -rf "$DIST"
mkdir -p "$DIST"
cp "$ROOT/target/wasm32-unknown-unknown/wasm-release/fpdf_wasm.wasm" "$DIST/fpdf_wasm.wasm"

if command -v wasm-opt >/dev/null 2>&1; then
  wasm-opt -O3 "${WASM_OPT_FEATURES[@]}" -o "$DIST/fpdf_wasm.wasm" "$DIST/fpdf_wasm.wasm"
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
