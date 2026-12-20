# Contributing to FountainDive

Thanks for helping. FountainDive is an open-source macOS voice-and-screen agent written in Rust. Bug reports, benchmark results, docs fixes and code are all welcome.

Please read the [Code of Conduct](CODE_OF_CONDUCT.md) first. For security problems, do not open a public issue; follow [SECURITY.md](SECURITY.md).

## Ways to help

- **Report a bug.** Use the [bug report form](https://github.com/fountainnnnn/FountainDive/issues/new/choose) and include the output of `fountaindive doctor --json`.
- **Submit a benchmark.** Run a task on your Mac and report the result with the benchmark form (see below). Results from Intel Macs, other macOS versions and other models are the most useful.
- **Pick a small task.** [docs/good-first-issues.md](docs/good-first-issues.md) lists changes that are easy to review.
- **Check the plans.** [ROADMAP.md](ROADMAP.md) and [docs/known-limitations.md](docs/known-limitations.md) say what is missing today.
- **Ask a question.** Use [Discussions](https://github.com/fountainnnnn/FountainDive/discussions) for usage questions and ideas that are not yet a concrete request.

For anything bigger than a small fix, open an issue or a discussion before you write the code, so you do not spend time on a change that does not fit.

## Development setup (macOS)

You need macOS 14 or later, the Xcode command line tools, and Rust 1.89 or newer (the crate uses edition 2024).

```bash
xcode-select --install
curl https://sh.rustup.rs -sSf | sh      # rustup, if you do not have it
git clone https://github.com/fountainnnnn/FountainDive.git
cd FountainDive
cargo build --release --locked
cargo test --locked
```

Always pass `--locked`. It makes cargo use the committed `Cargo.lock`, which is what the installer and CI-style checks use.

Some tests are marked `#[ignore]` because they need a live account, a second display or Screen Recording permission. They do not run by default. For example, the multi-display ScreenCaptureKit checks run with:

```bash
cargo test --locked --lib screen_capture_kit_ -- --ignored --test-threads=1
```

Do not run ignored live tests against accounts or keys you do not want to spend.

### Running the engine from source

Install and open the app once (release DMG, the one-line installer, or [macos/install.sh](macos/install.sh) to build it from source) so that the config, the whisper model and the OpenRouter key exist. See [docs/getting-started.md](docs/getting-started.md). `macos/build-app.sh` builds the self-contained app, DMG and checksums into `dist/`; release builds come from GitHub Actions on version tags.

After that you can run your own build instead of the installed one:

```bash
cargo run --release --locked -- run                 # voice and text session with the on-screen pill
cargo run --release --locked -- run --text-only     # typed commands only, no microphone
cargo run --release --locked -- run --headless      # no on-screen pill
cargo run --release --locked -- doctor              # check permissions and setup
```

Notes:

- Voice needs the local whisper server on `127.0.0.1:8178`. The app starts it through its bundled `launch.sh` (source: [macos/launch.sh](macos/launch.sh)). If you run the engine yourself and want voice, start `whisper-server` the same way that script does, or use `--text-only`.
- macOS grants Screen Recording, Accessibility, Input Monitoring and Microphone per app. A binary you run from a terminal uses the permissions of that terminal. After changing a permission, quit and reopen the terminal.
- Do not rebuild `FountainDive.app` while testing. A rebuilt app makes macOS forget its permissions. The installer deliberately leaves an existing app alone.
- The app runs the engine bundled inside it (`FountainDive.app/Contents/Resources/bin/fountaindive`). To try your build through the app, quit it, copy your binary over that file and reopen it; expect macOS to ask for permissions again.
- Logs go to `~/Library/Logs/FountainDive.log`. Start the app with `FOUNTAINDIVE_LOG=fountaindive=debug open -a FountainDive` for more detail (default `fountaindive=info`), or set `RUST_LOG` when you run the engine directly.
- Use a test OpenRouter key with a small credit balance while developing. Every step sends a screenshot to the model and costs a fraction of a cent.

## Code layout

[docs/architecture.md](docs/architecture.md) describes the layers and has a table of which files to touch for each kind of change. A short map:

| Path | What lives there |
| --- | --- |
| `src/main.rs`, `src/cli/` | Command-line entry points |
| `src/control/` | Safety gate, takeover pause, confirmations, pacing, stop |
| `src/models/` | Brain, speech, motor, decide and verify roles, and the routing between them |
| `src/desktop/macos/` | ScreenCaptureKit capture and CGEvent input |
| `src/overlay/` | The pill, reply card, drawings and agent cursor (`src/overlay/macos/` for AppKit) |
| `src/daemon/`, `src/host/` | Resident process and local IPC |
| `src/mcp.rs`, `src/connect/` | MCP server and coding-agent registration |
| `src/config/` | `fountaindive.toml`, credentials and memory |
| `src/i18n/` | UI text in six locales |
| `macos/` | Installer, launcher script, Dock app source and helper programs |
| `tests/` | Integration suites, one file per area |

The Linux and Windows backends inherited from DeskDive are still in the tree. Keep them compiling when you touch shared code. If you change shared code in a way you cannot test on those platforms, say so in the pull request.

## Pull requests

- **Keep it small and focused.** One fix or feature per pull request. Do not mix a refactor with a behaviour change.
- **Add tests.** A bug fix should come with a test that fails without the fix. A new behaviour needs a test where one is practical. If a change cannot be tested automatically (for example, it depends on a real screen), describe how you checked it by hand.
- **Run the checks.** `cargo build --release --locked` and `cargo test --locked` must pass. Run `cargo fmt` and `cargo clippy --locked` as well, and fix what they report in the lines you touched.
- **Update the docs in the same pull request.** If you change a command, a setting, a default model or a user-visible behaviour, update the matching file in `docs/`, the README and `fountaindive.example.toml` where they mention it. If you add a user-visible string, add it for all six locales in `src/i18n/catalog.rs`.
- **Do not weaken safety checks.** The confirmation card, the takeover pause, the stop controls and the rule that page text cannot give orders are core behaviour. A change that touches them needs a clear explanation and tests, and will get a closer review.
- **Do not commit secrets or personal data.** No API keys, no logs with private screen content, no screenshots of private windows.
- **Describe what you tested.** The pull request template asks for the macOS version, the chip, and what you ran.

Commit messages should say what changed and why in plain language. There is no required format.

### Dependencies and licences

Add a dependency only when it earns its place. New dependencies must have a licence compatible with MIT. If the dependency has to be credited, add its licence text to `THIRD_PARTY_LICENSES/` and an entry to [NOTICE](NOTICE).

## Benchmark submissions

FountainDive's defaults were chosen by testing, and more data makes them better. The [benchmark submission form](https://github.com/fountainnnnn/FountainDive/issues/new/choose) asks for:

- the task, worded the way you spoke or typed it;
- the brain model and whether you changed any other setting;
- macOS version and chip;
- the result (passed, partly passed, failed) and how you checked it;
- the total time and the number of actions;
- a log excerpt from `~/Library/Logs/FountainDive.log` with secrets removed.

Before you paste a log, read it. Logs can contain text that was on your screen, file names, and the commands you spoke. Remove anything private. Never paste your OpenRouter key.

Compare like with like: say whether a TV or music was playing, and whether you spoke or typed. Run each task more than once if you can and report each run. Failures are as useful as passes.

The existing results are in [docs/skydive-comparison.md](docs/skydive-comparison.md) and [docs/benchmarks.md](docs/benchmarks.md).

## Licence of contributions

FountainDive is released under the [MIT licence](LICENSE). By submitting a contribution you agree that it is licensed under the same terms. Only submit work you wrote or have the right to submit under MIT. If you include third-party code, say where it came from and under what licence.

FountainDive builds on DeskDive and credits other projects in [NOTICE](NOTICE). FountainDive is an independent project and is not affiliated with OpenAI. Do not add OpenAI code, assets or model outputs that you do not have the right to redistribute.
