# Notes for AI coding agents

## Installing FountainDive for a user

If a user asks you to install FountainDive on their Mac:

1. Check the requirements: `sw_vers -productVersion` must be 14 or later.
2. Run the official installer. It downloads the latest release, verifies it against the release's `SHA256SUMS` and copies the app to `/Applications`:
   ```bash
   curl -fsSL https://raw.githubusercontent.com/fountainnnnn/FountainDive/main/install.sh | sh
   ```
3. Tell the user that the first launch asks them for an OpenRouter API key (from https://openrouter.ai/keys) and then downloads a 550 MB speech model. **Do not ask for the key, type it or store it yourself.** The app's own dialog collects it and checks it with OpenRouter.
4. Tell the user to allow Screen Recording, Accessibility, Input Monitoring and Microphone when macOS asks. Do not click permission dialogs for them.
5. To let a coding agent control the desktop over MCP: `fountaindive connect claude-code` (or `codex`, `opencode`, `cursor`).

Troubleshooting and uninstalling: [docs/getting-started.md](docs/getting-started.md).

## Working on the code

- Rust engine in `src/`, macOS app and packaging in `macos/`, evaluation scripts in `eval/`. Overview: [docs/architecture.md](docs/architecture.md).
- Build: `cargo build --release --locked`. Test: `cargo test --locked`. Build the app: `macos/build-app.sh` (output in `dist/`).
- Keep changes small and focused, update docs in the same pull request, and follow [CONTRIBUTING.md](CONTRIBUTING.md).
- Never commit keys, logs, screenshots or recordings. Logs and screenshots contain the user's screen.
