#!/bin/bash
# Build FountainDive from source and install the app into ~/Applications.
# Most people should use the release DMG or the one-line installer instead;
# see docs/getting-started.md. Run from the repository root:
#   ./macos/install.sh            # keeps an existing FountainDive.app
#   ./macos/install.sh --replace  # replaces it (macOS asks for permissions again)
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
APP="$HOME/Applications/FountainDive.app"

say() { printf '\033[1;35m==>\033[0m %s\n' "$*"; }
die() { printf 'error: %s\n' "$*" >&2; exit 1; }

[ "$(uname)" = Darwin ] || die "this installer is for macOS"
command -v cargo >/dev/null || die "Rust is missing: install it from https://rustup.rs"
command -v xcrun >/dev/null || die "Xcode command line tools are missing: run xcode-select --install"
if ! command -v cmake >/dev/null; then
  command -v brew >/dev/null || die "cmake is missing: install Homebrew, then run brew install cmake"
  say "Installing cmake (needed to build the speech engine)"
  brew install cmake
fi

if [ -d "$APP" ] && [ "${1:-}" != "--replace" ]; then
  die "$APP already exists. Rerun with --replace to rebuild it (macOS will ask for its permissions again)."
fi

"$ROOT/macos/build-app.sh"

mkdir -p "$HOME/Applications"
rm -rf "$APP"
cp -R "$ROOT/dist/FountainDive.app" "$APP"
say "Installed $APP"
say "Open it: the first launch asks for your OpenRouter key and downloads the speech model (~550 MB)."
