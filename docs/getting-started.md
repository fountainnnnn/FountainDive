# Getting started on macOS

From download to a first task in about five minutes, most of it the speech model download.

## Requirements

- macOS 14 (Sonoma) or later. Tested on Apple Silicon; the universal build also runs on Intel, which is untested.
- About 1 GB of free disk space (the app is about 30 MB, the speech model about 550 MB).
- An [OpenRouter](https://openrouter.ai) account with a key from [openrouter.ai/keys](https://openrouter.ai/keys) and a few dollars of credit. FountainDive is built for OpenRouter: one key covers every model it uses. A typical task costs well under a cent; a 15-minute task about 10 cents.

## 1. Install

Pick one.

**One line in Terminal (recommended).** Downloads the latest release, checks its SHA-256 against the release's `SHA256SUMS`, copies the app to `/Applications` and opens it. No sudo.

```bash
curl -fsSL https://raw.githubusercontent.com/fountainnnnn/FountainDive/main/install.sh | sh
```

**Homebrew.**

```bash
brew install --cask fountainnnnn/tap/fountaindive
```

**DMG.** Download [`FountainDive-macOS.dmg`](https://github.com/fountainnnnn/FountainDive/releases/latest/download/FountainDive-macOS.dmg), open it and drag FountainDive to Applications.

> **About signing.** FountainDive is signed ad hoc and is not notarised by Apple (that needs a paid developer account). If you install from the DMG, macOS blocks the first open: right-click FountainDive → **Open**, or go to System Settings → Privacy & Security and click **Open Anyway**. The one-line installer and Homebrew avoid that prompt. Each release lists SHA-256 checksums; check a download with `shasum -a 256 -c SHA256SUMS`.

**With an AI agent.** Ask Claude Code, Codex or a similar agent: *"Install FountainDive from github.com/fountainnnnn/FountainDive."* The repository's [AGENTS.md](../AGENTS.md) tells it to use the verified installer and to leave your key and permissions to you.

**From source.** See [Building from source](#building-from-source) below.

## 2. First launch

Open **FountainDive** from Applications. On the first launch it:

1. **asks for your OpenRouter key**, checks it with OpenRouter and saves it in `~/.config/fountaindive/env`, readable only by you;
2. **downloads the speech model** (whisper large-v3-turbo, about 550 MB) and checks its SHA-256. A notification tells you when it's ready;
3. **asks for four macOS permissions.** Allow each in System Settings → Privacy & Security:
   - **Screen Recording**, to see the screen
   - **Accessibility**, to move the pointer and type
   - **Input Monitoring**, to notice when you take over the mouse or keyboard
   - **Microphone**, to hear you

If you allowed something after the app started, quit FountainDive from the Dock and open it again.

The pill appears at the top centre of the screen. Say **"Hey Dive, what's on my screen?"** to check everything works.

### Things to try

- "Hey Dive, make a folder on the desktop called Trip with a Tokyo packing list in it."
- "Open Notes and make a Groceries checklist with eggs, milk and bread."
- "What's 87 times 64?" and then, while it works, "actually, make it times 65."
- "Find the populations of Tokyo, Delhi and Shanghai on Wikipedia and put them in a text file."
- "Show me where Find and Replace is in TextEdit." It points with a drawing and doesn't click.

## 3. Everyday use

- **Talk normally.** In a quiet room you can just speak. While another app is playing sound, start with "Hey Dive" so it knows you're talking to it.
- **Change your mind mid-task.** Say the correction and it carries on from where it is.
- **Take over.** Move the mouse or press a key and it pauses at once. Press Return to resume.
- **Stop.** Click the round stop button or press Esc twice. It keeps listening.
- **Stop listening.** Say "go to sleep". Say "Hey Dive" to wake it.
- **Type.** Click the I-beam on the pill, or use `dive "…"` from a terminal.
- **Confirmations.** It asks before sending a message or permanently deleting something. Say yes or no, or click Allow or Cancel. Removing only something it made earlier in the same task, or a path that does not exist, does not ask.
- **Ready while it double-checks.** After the answer is shown, Dive may still check its work in the background. It already counts as ready: a new request starts at once, and the check shows only if it finds something to fix.

## 4. Settings

Edit `~/.config/fountaindive/fountaindive.toml`, then quit and reopen the app.

- **Brain model**: `brain = "ember"` is the default and the fastest. `brain = "flash"` (Gemini 3.8 Flash) is more careful but about three times slower.
- **Speed of pointer motion**: `pacing = "fast"`, `"standard"` or `"calm"` under `[control]`.
- **Send check model**: set `FOUNTAINDIVE_SEND_JUDGE` before launching (default `google/gemini-3.1-flash-lite`).
- **More logging**: quit the app and run `FOUNTAINDIVE_LOG=fountaindive=debug open -a FountainDive`.

Any OpenRouter model with vision and tool use can be the brain:

```toml
[providers.mymodel]
kind = "openai-compat"
endpoint = "https://openrouter.ai/api/v1"
model = "<openrouter-model-id>"
credential_name = "openrouter"
vision_max_edge = 1920

[routing]
brain = "mymodel"
speech = "ears"
```

The defaults were chosen by testing; see [benchmarks.md](benchmarks.md). Full config reference: [configuration.md](configuration.md).

To replace your OpenRouter key:

```bash
read -rs KEY && printf '%s' "$KEY" | fountaindive credential set openrouter --stdin; unset KEY
```

Paste the key (it stays hidden) and press Return.

## Troubleshooting

| Problem | Fix |
| --- | --- |
| Nothing happens when you speak | Check Microphone permission. Look in `~/Library/Logs/FountainDive.log` for "whisper-server or its model is missing". Quit and reopen FountainDive while online to retry the model download. |
| It sees the screen but can't click | Accessibility or Input Monitoring is off. Allow it, then quit and reopen the app. |
| It pauses by itself | Something sent a mouse or key event. Press Return to resume. |
| "401" or "402" in the log | Your OpenRouter key is wrong or out of credit. Replace it with the command above. |
| "FountainDive is damaged" or "can't be opened" | The download is quarantined: right-click → Open, or run `xattr -dr com.apple.quarantine /Applications/FountainDive.app`. |
| Check the whole setup | `fountaindive doctor` |

## What goes where

| Path | What it is |
| --- | --- |
| `/Applications/FountainDive.app` | The app. It bundles the engine, the speech server and helpers. |
| `~/.local/bin/fountaindive`, `~/.local/bin/dive` | Links to the command-line tools, made on launch (for terminals and coding agents) |
| `~/.config/fountaindive/` | Settings, your key (`env`), instructions and memory |
| `~/.local/share/fountaindive/` | The speech model |
| `~/Library/Logs/FountainDive.log` | The log |

## Uninstall

Quit FountainDive, then:

```bash
rm -rf /Applications/FountainDive.app ~/Applications/FountainDive.app
rm -f ~/.local/bin/fountaindive ~/.local/bin/dive
rm -rf ~/.config/fountaindive ~/.local/share/fountaindive ~/Library/Logs/FountainDive.log
```

With Homebrew: `brew uninstall --cask fountaindive` (add `--zap` to remove settings too). Remove FountainDive from the lists in System Settings → Privacy & Security if you like.

## Building from source

Needs [Rust](https://rustup.rs), Xcode command line tools (`xcode-select --install`) and cmake (`brew install cmake`).

```bash
git clone https://github.com/fountainnnnn/FountainDive.git
cd FountainDive
./macos/install.sh
```

This builds the same self-contained app as the release (engine, whisper.cpp speech server, helpers) and installs it to `~/Applications`. `macos/build-app.sh --universal` builds the release DMG and checksums into `dist/`. See [CONTRIBUTING.md](../CONTRIBUTING.md) for development.

