#!/usr/bin/env bash
# Build the static macroquad/WASM bundle into ./dist.
#
# macroquad boots through miniquad's mq_js_bundle.js, not wasm-bindgen, so the
# client is built with plain `cargo build --target wasm32-unknown-unknown`.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

WASM_TARGET="target/wasm32-unknown-unknown/release/game-client.wasm"
DIST="$ROOT/dist"

cargo build --release -p game-client --bin game-client --target wasm32-unknown-unknown

if [[ ! -f "$WASM_TARGET" ]]; then
  echo "error: expected wasm artifact not found at $WASM_TARGET" >&2
  exit 1
fi

rm -rf "$DIST"
mkdir -p "$DIST"

cp game-client/index.html \
  game-client/styles.css \
  game-client/favicon.svg \
  game-client/robots.txt \
  game-client/sitemap.xml \
  game-client/og-image.png \
  "$DIST"/
cp game-client/web/mq_js_bundle.js \
  game-client/web/netcode_js_plugin.js \
  "$DIST"/
cp "$WASM_TARGET" "$DIST/game-client.wasm"

if command -v wasm-opt >/dev/null 2>&1; then
  echo "Optimizing game-client.wasm with wasm-opt..."
  wasm-opt -Oz \
    --enable-bulk-memory \
    --enable-nontrapping-float-to-int \
    --enable-mutable-globals \
    --enable-sign-ext \
    --enable-reference-types \
    --enable-multivalue \
    "$DIST/game-client.wasm" \
    -o "$DIST/game-client.wasm.opt"
  mv "$DIST/game-client.wasm.opt" "$DIST/game-client.wasm"
else
  echo "warning: wasm-opt not found; shipping unoptimized wasm" >&2
fi

echo "Built static bundle in $DIST"
ls -la "$DIST"
