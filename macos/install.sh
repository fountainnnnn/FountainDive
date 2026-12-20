#!/bin/bash
# Install FountainDive on a Mac (Apple Silicon or Intel, macOS 14 or later).
# Run from the repository root:  ./macos/install.sh
# Safe to run again: it never overwrites your config or rebuilds an existing
# FountainDive.app (rebuilding the app makes macOS forget its permissions).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
CONF="$HOME/.config/fountaindive"
SHARE="$HOME/.local/share/fountaindive"
BIN="$HOME/.local/bin"
APP="$HOME/Applications/FountainDive.app"
MODEL="$SHARE/ggml-large-v3-turbo-q5_0.bin"
MODEL_URL="https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-large-v3-turbo-q5_0.bin"

say() { printf '\033[1;35m==>\033[0m %s\n' "$*"; }
die() { printf 'error: %s\n' "$*" >&2; exit 1; }

[ "$(uname)" = Darwin ] || die "this installer is for macOS"
command -v cargo >/dev/null || die "Rust is missing: install it from https://rustup.rs"
command -v xcrun >/dev/null || die "Xcode command line tools are missing: run xcode-select --install"

if ! command -v whisper-server >/dev/null && [ ! -x /opt/homebrew/bin/whisper-server ]; then
  command -v brew >/dev/null || die "whisper-server is missing: install Homebrew, then run brew install whisper-cpp"
  say "Installing whisper.cpp (local speech recognition)"
  brew install whisper-cpp
fi

# FountainDive is built for OpenRouter: its models were picked and tuned for it.
EXISTING=0
if [ -x "$BIN/fountaindive" ] && "$BIN/fountaindive" credential list 2>/dev/null | grep -q openrouter; then
  EXISTING=1
fi
KEY=""
if [ "$EXISTING" = 0 ]; then
  echo
  echo "FountainDive runs on OpenRouter (https://openrouter.ai). One key covers every"
  echo "model it uses; a typical task costs well under a cent."
  echo "Create a key at https://openrouter.ai/keys and add a few dollars of credit."
  while :; do
    printf 'Paste your OpenRouter API key (hidden): '
    read -rs KEY; echo
    [ -n "$KEY" ] || continue
    code=$(curl -s -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $KEY" https://openrouter.ai/api/v1/key || true)
    [ "$code" = 200 ] && { say "Key accepted"; break; }
    echo "OpenRouter did not accept that key (HTTP $code). Try again, or Ctrl+C to stop."
  done
fi

say "Building the engine (a few minutes the first time)"
(cd "$ROOT" && cargo build --release --locked)
mkdir -p "$BIN"
cp "$ROOT/target/release/fountaindive" "$BIN/fountaindive"
cp "$ROOT/macos/dive" "$BIN/dive"; chmod +x "$BIN/dive"

say "Building the macOS helpers"
mkdir -p "$CONF/bin" "$CONF/probe" "$CONF/run"
xcrun swiftc -O "$ROOT/tools/ocr.swift" -o "$CONF/bin/ocr"
xcrun clang -O2 "$ROOT/macos/probe.c" -o "$CONF/probe/probe" \
  -framework CoreGraphics -framework IOKit -framework ApplicationServices
cp "$ROOT/macos/launch.sh" "$CONF/launch.sh"
[ -f "$CONF/fountaindive.toml" ] || cp "$ROOT/macos/fountaindive.toml" "$CONF/fountaindive.toml"
[ -f "$CONF/instructions.md" ] || printf '# Custom instructions for Dive (plain text, read at start)\n' >"$CONF/instructions.md"

if [ ! -f "$MODEL" ]; then
  say "Downloading the whisper large-v3-turbo model (~550 MB)"
  mkdir -p "$SHARE"
  curl -fL --progress-bar -o "$MODEL.part" "$MODEL_URL"
  mv "$MODEL.part" "$MODEL"
fi

if [ -d "$APP" ]; then
  say "Keeping the existing $APP (its permissions stay as they are)"
else
  say "Building FountainDive.app"
  TMP="$(mktemp -d)"
  mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources" "$TMP/FountainDive.iconset"
  xcrun clang -O2 -fobjc-arc "$ROOT/macos/main.m" -o "$APP/Contents/MacOS/FountainDive" \
    -framework Cocoa -framework ApplicationServices
  cp "$ROOT/macos/Info.plist" "$APP/Contents/Info.plist"
  for s in 16 32 128 256 512; do
    sips -z $s $s "$ROOT/assets/fountaindive-icon.png" --out "$TMP/FountainDive.iconset/icon_${s}x${s}.png" >/dev/null
    sips -z $((s*2)) $((s*2)) "$ROOT/assets/fountaindive-icon.png" --out "$TMP/FountainDive.iconset/icon_${s}x${s}@2x.png" >/dev/null
  done
  iconutil -c icns "$TMP/FountainDive.iconset" -o "$APP/Contents/Resources/FountainDive.icns"
  codesign --force --sign - "$APP"
  rm -rf "$TMP"
fi

if [ -n "$KEY" ]; then
  say "Saving your OpenRouter key"
  printf '%s' "$KEY" | "$BIN/fountaindive" credential set openrouter --stdin >/dev/null
fi
unset KEY

say "Done. Open FountainDive from ~/Applications and allow Screen Recording,"
say "Accessibility, Input Monitoring and Microphone when macOS asks. Then say \"Hey Dive\"."
