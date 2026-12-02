#!/bin/sh
# Build the WASM package: build.sh [nodejs|web] [out-dir]
#   nodejs (default): crates/hedgesync-wasm/pkg, CommonJS, for the Node tests.
#   web: an ES module whose initSync() takes the .wasm bytes, for bundling
#        (the Obsidian plugin embeds them in main.js).
# Needs the wasm32-unknown-unknown target and a wasm-bindgen CLI matching
# the wasm-bindgen version in Cargo.lock.
set -eu
target=${1:-nodejs}
cd "$(dirname "$0")/../.."
case "$target" in
  nodejs) out=${2:-crates/hedgesync-wasm/pkg} ;;
  web) out=${2:-crates/hedgesync-wasm/pkg-web} ;;
  *) echo "usage: $0 [nodejs|web] [out-dir]" >&2; exit 2 ;;
esac
cargo build -p hedgesync-wasm --target wasm32-unknown-unknown --profile wasm-release
extra=
# Hosts embed the bytes and call initSync; no fetch of a file next to the module.
[ "$target" = web ] && extra=--omit-default-module-path
wasm-bindgen --target "$target" --out-dir "$out" --remove-name-section --remove-producers-section $extra \
  target/wasm32-unknown-unknown/wasm-release/hedgesync_wasm.wasm
if [ "$target" = nodejs ]; then
  # Marks the output as CommonJS for Node, whatever an enclosing package.json says.
  printf '{ "type": "commonjs" }\n' > "$out/package.json"
fi
