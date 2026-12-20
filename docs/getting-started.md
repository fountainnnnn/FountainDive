# Getting started on macOS

FountainDive is built for OpenRouter and macOS 14 or later, on Apple Silicon or Intel.

## 1. Before you install

- [Rust](https://rustup.rs) (`curl https://sh.rustup.rs -sSf | sh`)
- Xcode command line tools: `xcode-select --install`
- [Homebrew](https://brew.sh), which the installer uses to add whisper.cpp
- An OpenRouter key from [openrouter.ai/keys](https://openrouter.ai/keys), with a few dollars of credit. Typical tasks cost well under a cent; long ones a few cents.

## 2. Install

```bash
git clone https://github.com/fountainnnnn/FountainDive.git
cd FountainDive
./macos/install.sh
```

The installer asks for your OpenRouter key first and checks it with OpenRouter before it builds anything. The key is saved in `~/.config/fountaindive/env`, readable only by you, and never appears in a process list.

What goes where:

| Path | What it is |
| --- | --- |
| `~/.local/bin/fountaindive` | The engine |
| `~/.local/bin/dive` | Sends a typed command to the running app: `dive "open Calculator"` |
| `~/Applications/FountainDive.app` | The Dock app. It asks for permissions and keeps the engine running. |
| `~/.config/fountaindive/fountaindive.toml` | Model settings |
| `~/.config/fountaindive/instructions.md` | Your standing instructions to Dive |
| `~/.config/fountaindive/launch.sh` | What the app runs on launch |
| `~/.local/share/fountaindive/` | The whisper speech model |
| `~/Library/Logs/FountainDive.log` | The log |

Running the installer again updates the engine. It keeps your config and doesn't rebuild the app, because rebuilding the app would make macOS forget its permissions.

## 3. First launch

Open **FountainDive** from `~/Applications` (or drag it to the Dock). macOS asks for four permissions; allow each in System Settings → Privacy & Security:

- **Screen Recording**: to see the screen
- **Accessibility**: to move the pointer and type
- **Input Monitoring**: to notice when you take over the mouse or keyboard
- **Microphone**: to hear you

If you allowed something after the app started, quit it from the Dock and open it again.

The pill appears at the top centre of the screen. Say **"Hey Dive, what's on my screen?"** to check everything works.

## 4. Everyday use

- **Talk normally.** In a quiet room you can just speak. While another app is playing sound, start with "Hey Dive" so it knows you're talking to it.
- **Change your mind mid-task.** Say the correction and it carries on from where it is.
- **Take over.** Move the mouse or press a key and it pauses at once. Press Return to resume.
- **Stop.** Click the round stop button or press Esc twice. It keeps listening.
- **Stop listening.** Say "go to sleep". Say "Hey Dive" to wake it.
- **Type.** Click the I-beam on the pill, or use `dive "…"` from a terminal.
- **Confirmations.** It asks before sending a message or permanently deleting something. Say yes or no, or click Allow or Cancel.

## 5. Settings

Edit `~/.config/fountaindive/fountaindive.toml`, then quit and reopen the app.

- **Brain model**: `brain = "ember"` is the default and the fastest. `brain = "flash"` (Gemini 3.8 Flash) is more careful but about three times slower.
- **Speed of pointer motion**: `pacing = "fast"`, `"standard"` or `"calm"` under `[control]`.
- **Send check model**: set `FOUNTAINDIVE_SEND_JUDGE` in `launch.sh`.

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

The defaults were chosen by testing; see [skydive-comparison.md](skydive-comparison.md). Full config reference: [configuration.md](configuration.md).

To replace your OpenRouter key:

```bash
read -rs KEY && printf '%s' "$KEY" | fountaindive credential set openrouter --stdin; unset KEY
```

Paste the key (it stays hidden) and press Return.

## Troubleshooting

| Problem | Fix |
| --- | --- |
| Nothing happens when you speak | Check Microphone permission. Look in `~/Library/Logs/FountainDive.log` for "whisper-server or its model is missing" and rerun the installer. |
| It sees the screen but can't click | Accessibility or Input Monitoring is off. Allow it, then quit and reopen the app. |
| It pauses by itself | Something sent a mouse or key event. Press Return to resume. |
| "401" in the log | Your OpenRouter key is wrong or has run out of credit. |
| Check the whole setup | `fountaindive doctor` |
