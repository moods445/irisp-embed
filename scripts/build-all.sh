#!/usr/bin/env bash
# Build every distributable artefact into embed/dist/.
#
#   dist/python/irisp_embed-<platform>.whl
#   dist/node/irisp-embed-0.1.0.tgz
#   dist/cpp/{include,lib}
#
# Windows: run the equivalent commands from a Developer PowerShell (see
# docs/embed/build.md); CI does it automatically.
set -euo pipefail

cd "$(dirname "$0")/.."
ROOT="$(pwd)"
DIST="$ROOT/dist"

rm -rf "$DIST"
mkdir -p "$DIST/python" "$DIST/node" "$DIST/cpp/lib"

echo "==> cargo build --release"
cargo build --release -p irisp-embed-ffi -p irisp-embed-node

case "$(uname -s)" in
  Darwin) LIB="libirisp_embed.dylib" ;;
  MINGW* | MSYS* | CYGWIN*) LIB="irisp_embed.dll" ;;
  *) LIB="libirisp_embed.so" ;;
esac

echo "==> stage native libraries ($LIB)"
mkdir -p bindings/python/irisp_embed/lib
cp "target/release/$LIB" "bindings/python/irisp_embed/lib/"
cp "target/release/$LIB" "$DIST/cpp/lib/"
cp bindings/cpp/include/irisp_embed.h bindings/cpp/include/irisp_embed.hpp "$DIST/cpp/"
if [ -f "target/release/irisp_embed.dll.lib" ]; then
  cp target/release/irisp_embed.dll.lib "$DIST/cpp/lib/"
fi

echo "==> python wheel"
python3 -m pip wheel bindings/python --no-deps --no-build-isolation -w "$DIST/python"

echo "==> node native addon"
# cargo produces libirisp_embed_node.{so,dylib,dll}; the package needs it renamed
# to *.node, which build.mjs does (it also re-runs the cargo build, cheaply).
(cd bindings/node && node scripts/build.mjs)

echo "==> node package"
(cd bindings/node && npm pack --pack-destination "$DIST/node" > /dev/null)

TARBALL="$(ls "$DIST"/node/*.tgz)"
LISTING="$(tar -tzf "$TARBALL")"
if ! printf '%s\n' "$LISTING" | grep -q '\.node$'; then
  echo "error: $TARBALL is missing the native addon" >&2
  exit 1
fi

echo "==> artefacts"
find "$DIST" -maxdepth 3 -type f | sort
