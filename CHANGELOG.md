# Changelog

All notable changes to FountainDive. Versions follow [Semantic Versioning](https://semver.org).

## [0.5.0] - 2026-12-21

First packaged release.

### Added
- Downloadable `FountainDive-macOS.dmg`: a self-contained, universal (Apple Silicon and Intel) app that bundles the engine, the local speech server (whisper.cpp v1.9.6, built with Metal) and the macOS helpers. Nothing else to install.
- First-launch setup inside the app: it asks for your OpenRouter key, checks it with OpenRouter, stores it privately, then downloads the whisper large-v3-turbo speech model (about 550 MB) and verifies its SHA-256.
- One-line installer (`install.sh`) that verifies the DMG against `SHA256SUMS` before installing.
- Homebrew cask: `brew install --cask fountainnnnn/tap/fountaindive`.
- `fountaindive-cli-macOS.tar.gz` with the `fountaindive` and `dive` command-line tools for terminals and coding agents (MCP).
- Release builds and checksums are produced by GitHub Actions.

### Changed
- `macos/install.sh` now builds the same self-contained app from source.
- The app links `fountaindive` and `dive` into `~/.local/bin` on launch unless you already have your own copies there.
- The default engine log level is `info` (set `FOUNTAINDIVE_LOG=fountaindive=debug` for more).

### Fixed
- Two comment lines in the launch script had lost their `#`, so every launch logged "command not found".

## [0.4.0] - 2026-12-21

First public source release: Skydive-style pill, agent cursor and on-screen drawings; always-on local voice with "Hey Dive"; long tasks with self-checks; OpenRouter defaults chosen by testing 29 vision models; MCP for coding agents.
