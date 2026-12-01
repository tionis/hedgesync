#!/bin/sh
# Build the WASM package for Node into crates/hedgesync-wasm/pkg.
# Needs the wasm32-unknown-unknown target and a wasm-bindgen CLI matching
# the wasm-bindgen version in Cargo.lock.
set -eu
cd "$(dirname "$0")/../.."
cargo build -p hedgesync-wasm --target wasm32-unknown-unknown --release
wasm-bindgen --target nodejs --out-dir crates/hedgesync-wasm/pkg \
  target/wasm32-unknown-unknown/release/hedgesync_wasm.wasm
# The repository's package.json says "type": "module"; this output is CommonJS.
printf '{ "type": "commonjs" }\n' > crates/hedgesync-wasm/pkg/package.json
