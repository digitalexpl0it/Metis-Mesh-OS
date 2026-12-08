#!/usr/bin/env bash
# Build the browser Try-demo WASM into web/demo/pkg/ for local serving or CI.
#
# Usage:
#   ./scripts/prepare-web-demo.sh
#   python3 -m http.server -d web 8080
#   open http://127.0.0.1:8080/demo/

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

unset LIBCLANG_PATH BINDGEN_EXTRA_CLANG_ARGS || true
export CARGO_PROFILE_RELEASE_STRIP=none

if ! command -v wasm-pack >/dev/null 2>&1; then
  echo "ERROR: wasm-pack not found. Install with: cargo install wasm-pack" >&2
  exit 2
fi

rustup target add wasm32-unknown-unknown >/dev/null

DEVICE_PNG="$REPO_ROOT/assets/devices/tdeck_mmos.png"
if [[ ! -f "$DEVICE_PNG" ]]; then
  echo "ERROR: device frame missing: $DEVICE_PNG" >&2
  exit 2
fi
echo "==> Copy device frame into web/demo/"
cp -f "$DEVICE_PNG" "$REPO_ROOT/web/demo/tdeck_mmos.png"

echo "==> wasm-pack build metis-mesh-web-demo"
(cd crates/metis-mesh-web-demo && wasm-pack build --release --target web --out-dir ../../web/demo/pkg)

echo "==> Demo artifacts"
ls -lah web/demo/pkg/ web/demo/tdeck_mmos.png
echo "Serve with: python3 -m http.server -d web 8080"
