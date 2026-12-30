#!/bin/sh
# The browser playground, ready to serve, in target/playground.
# Needs: rustup target add wasm32-wasip1
set -eu
cd "$(dirname "$0")/.."
RUSTFLAGS="-C target-feature=+simd128" cargo build --release --target wasm32-wasip1 -p scanio-cli
rm -rf target/playground
cp -r web target/playground
cp target/wasm32-wasip1/release/scanio.wasm target/playground/
