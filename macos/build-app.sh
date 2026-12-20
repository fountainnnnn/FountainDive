#!/bin/bash
# Build a self-contained FountainDive.app, plus the DMG and CLI archive that
# GitHub Releases ship. Run from anywhere:
#   macos/build-app.sh             # this Mac's architecture
#   macos/build-app.sh --universal # Apple Silicon + Intel (what releases use)
# Output goes to dist/. Needs Rust, Xcode command line tools and cmake.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
DIST="$ROOT/dist"
WHISPER_TAG="v1.9.6"
UNIVERSAL=0
[ "${1:-}" = "--universal" ] && UNIVERSAL=1
VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' "$ROOT/Cargo.toml" | head -1)"
export MACOSX_DEPLOYMENT_TARGET=14.0

say() { printf '\033[1;35m==>\033[0m %s\n' "$*"; }

if [ "$UNIVERSAL" = 1 ]; then
  ARCHS=(arm64 x86_64)
else
  ARCHS=("$(uname -m)")
fi
rust_target() { [ "$1" = arm64 ] && echo aarch64-apple-darwin || echo x86_64-apple-darwin; }
arch_flags() { for a in "${ARCHS[@]}"; do printf -- '-arch %s ' "$a"; done; }

TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
WORK="$TARGET_DIR/app-build"
rm -rf "$WORK" "$DIST"
mkdir -p "$WORK/bin" "$DIST"

say "Building the engine ($VERSION, ${ARCHS[*]})"
engines=()
for a in "${ARCHS[@]}"; do
  t="$(rust_target "$a")"
  (cd "$ROOT" && cargo build --release --locked --target "$t")
  engines+=("$TARGET_DIR/$t/release/fountaindive")
done
lipo -create "${engines[@]}" -output "$WORK/bin/fountaindive"

if [ -n "${WHISPER_SERVER:-}" ]; then
  say "Using whisper-server from WHISPER_SERVER"
  cp "$WHISPER_SERVER" "$WORK/bin/whisper-server"
else
  say "Building whisper-server $WHISPER_TAG (static, Metal)"
  WSRC="$TARGET_DIR/whisper.cpp-$WHISPER_TAG"
  [ -d "$WSRC" ] || git clone -q --depth 1 --branch "$WHISPER_TAG" https://github.com/ggml-org/whisper.cpp "$WSRC"
  cmake -S "$WSRC" -B "$WSRC/build" -DCMAKE_BUILD_TYPE=Release -DBUILD_SHARED_LIBS=OFF \
    -DWHISPER_BUILD_TESTS=OFF -DWHISPER_BUILD_EXAMPLES=ON -DWHISPER_BUILD_SERVER=ON \
    -DGGML_METAL=ON -DGGML_METAL_EMBED_LIBRARY=ON -DGGML_NATIVE=OFF \
    -DCMAKE_OSX_ARCHITECTURES="$(IFS=';'; echo "${ARCHS[*]}")" >/dev/null
  cmake --build "$WSRC/build" --target whisper-server -j "$(sysctl -n hw.ncpu)" >/dev/null
  cp "$WSRC/build/bin/whisper-server" "$WORK/bin/whisper-server"
fi

say "Building the macOS helpers"
ocrs=()
for a in "${ARCHS[@]}"; do
  xcrun swiftc -O -target "$a-apple-macos14.0" "$ROOT/tools/ocr.swift" -o "$WORK/ocr-$a"
  ocrs+=("$WORK/ocr-$a")
done
lipo -create "${ocrs[@]}" -output "$WORK/bin/ocr"
# shellcheck disable=SC2046
xcrun clang -O2 $(arch_flags) -mmacosx-version-min=14.0 "$ROOT/macos/probe.c" -o "$WORK/bin/probe" \
  -framework CoreGraphics -framework IOKit -framework ApplicationServices
cp "$ROOT/macos/dive" "$WORK/bin/dive"; chmod +x "$WORK/bin/dive"

say "Assembling FountainDive.app"
APP="$DIST/FountainDive.app"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
# shellcheck disable=SC2046
xcrun clang -O2 -fobjc-arc $(arch_flags) -mmacosx-version-min=14.0 "$ROOT/macos/main.m" \
  -o "$APP/Contents/MacOS/FountainDive" -framework Cocoa -framework ApplicationServices
sed "s|<key>CFBundleShortVersionString</key><string>[^<]*</string>|<key>CFBundleShortVersionString</key><string>$VERSION</string>|" \
  "$ROOT/macos/Info.plist" >"$APP/Contents/Info.plist"
cp -R "$WORK/bin" "$APP/Contents/Resources/bin"
cp "$ROOT/macos/launch.sh" "$APP/Contents/Resources/launch.sh"
cp "$ROOT/macos/fountaindive.toml" "$APP/Contents/Resources/fountaindive.toml"
cp "$ROOT/LICENSE" "$ROOT/NOTICE" "$APP/Contents/Resources/"
cp -R "$ROOT/THIRD_PARTY_LICENSES" "$APP/Contents/Resources/THIRD_PARTY_LICENSES"
ICONSET="$WORK/FountainDive.iconset"
mkdir -p "$ICONSET"
for s in 16 32 128 256 512; do
  sips -z $s $s "$ROOT/assets/fountaindive-icon.png" --out "$ICONSET/icon_${s}x${s}.png" >/dev/null
  sips -z $((s*2)) $((s*2)) "$ROOT/assets/fountaindive-icon.png" --out "$ICONSET/icon_${s}x${s}@2x.png" >/dev/null
done
iconutil -c icns "$ICONSET" -o "$APP/Contents/Resources/FountainDive.icns"

say "Signing (ad hoc: the app is not notarised)"
for f in "$APP/Contents/Resources/bin/"*; do
  [ "$(basename "$f")" = dive ] || codesign --force --sign - "$f"
done
codesign --force --sign - "$APP"
codesign --verify --strict "$APP"

say "Packaging"
STAGE="$WORK/dmg"
mkdir -p "$STAGE"
cp -R "$APP" "$STAGE/"
ln -s /Applications "$STAGE/Applications"
hdiutil create -quiet -volname "FountainDive" -srcfolder "$STAGE" -format UDZO -ov "$DIST/FountainDive-macOS.dmg"
CLI="$WORK/fountaindive-cli"
mkdir -p "$CLI"
cp "$WORK/bin/fountaindive" "$WORK/bin/dive" "$CLI/"
cp "$ROOT/LICENSE" "$ROOT/NOTICE" "$CLI/"
tar -C "$WORK" -czf "$DIST/fountaindive-cli-macOS.tar.gz" fountaindive-cli
(cd "$DIST" && shasum -a 256 FountainDive-macOS.dmg fountaindive-cli-macOS.tar.gz >SHA256SUMS)

say "Done: $DIST"
ls -lh "$DIST"
