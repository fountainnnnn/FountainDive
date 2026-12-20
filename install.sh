#!/bin/sh
# FountainDive one-line installer for macOS.
#   curl -fsSL https://raw.githubusercontent.com/fountainnnnn/FountainDive/main/install.sh | sh
# Downloads the latest release DMG, checks its SHA-256 against the release's
# SHA256SUMS, and copies FountainDive.app into /Applications (or
# ~/Applications if /Applications isn't writable). No sudo, no other changes.
# FOUNTAINDIVE_APP_DIR picks another folder; FOUNTAINDIVE_NO_OPEN=1 skips opening.
set -eu

REPO="fountainnnnn/FountainDive"
BASE="https://github.com/$REPO/releases/latest/download"
DMG_NAME="FountainDive-macOS.dmg"

say() { printf '\033[1;35m==>\033[0m %s\n' "$*"; }
die() { printf 'error: %s\n' "$*" >&2; exit 1; }

[ "$(uname)" = Darwin ] || die "FountainDive runs on macOS only."
major="$(sw_vers -productVersion | cut -d. -f1)"
[ "$major" -ge 14 ] || die "FountainDive needs macOS 14 (Sonoma) or later."

TMP="$(mktemp -d)"
MNT=""
cleanup() { [ -n "$MNT" ] && hdiutil detach -quiet "$MNT" 2>/dev/null; rm -rf "$TMP"; }
trap cleanup EXIT INT TERM

say "Downloading $DMG_NAME"
curl -fL --progress-bar -o "$TMP/$DMG_NAME" "$BASE/$DMG_NAME"
curl -fsSL -o "$TMP/SHA256SUMS" "$BASE/SHA256SUMS"

say "Checking SHA-256"
expected="$(grep " $DMG_NAME\$" "$TMP/SHA256SUMS" | cut -d' ' -f1)"
actual="$(shasum -a 256 "$TMP/$DMG_NAME" | cut -d' ' -f1)"
[ -n "$expected" ] && [ "$expected" = "$actual" ] || die "checksum mismatch; nothing was installed."

DEST="${FOUNTAINDIVE_APP_DIR:-/Applications}"
[ -w "$DEST" ] || [ -n "${FOUNTAINDIVE_APP_DIR:-}" ] || DEST="$HOME/Applications"
mkdir -p "$DEST"
if [ -d "$DEST/FountainDive.app" ]; then
  say "Replacing $DEST/FountainDive.app (macOS will ask for its permissions again)"
  rm -rf "$DEST/FountainDive.app"
fi

say "Installing to $DEST"
MNT="$TMP/mnt"
mkdir -p "$MNT"
hdiutil attach -quiet -nobrowse -readonly -mountpoint "$MNT" "$TMP/$DMG_NAME"
cp -R "$MNT/FountainDive.app" "$DEST/"
hdiutil detach -quiet "$MNT"; MNT=""

[ -n "${FOUNTAINDIVE_NO_OPEN:-}" ] && { say "Installed to $DEST/FountainDive.app"; exit 0; }
say "Installed. Opening FountainDive."
echo "   First launch asks for your OpenRouter key, then downloads the speech model (~550 MB)."
echo "   Allow Screen Recording, Accessibility, Input Monitoring and Microphone when macOS asks."
open "$DEST/FountainDive.app" || echo "   Open FountainDive from $DEST."
