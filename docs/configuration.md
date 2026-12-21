# Configuration Guide (`fountaindive.toml` v1)

FountainDive stores configuration in `~/.config/fountaindive/fountaindive.toml` (or pass `--config <FILE>` on any command). Secrets never belong in `fountaindive.toml`.

See the full annotated template in [`fountaindive.example.toml`](../fountaindive.example.toml).

## Why five roles (and why you only need one model)

FountainDive separates desktop automation into five independent roles under `[routing]`:

| Role | What it does | Built-in default (no model needed) |
| --- | --- | --- |
| `speech` | Turns voice into text or forwards realtime audio | `"disabled"` (or `"passthrough"` for realtime voice+screen models) |
| `brain` | Reads the goal and screenshot, plans the next step | **Required for standalone `fountaindive run`** |
| `decide` | Fast yes/no/choice guardrails (addressability, risk checks) | `"local"` (built-in deterministic rules) |
| `motor` | Translates a target into pointer coordinates | `"direct"` (direct coordinates, zero CUDA) |
| `verify` | Checks whether an action changed the expected screen/window state | `"os"` (instant OS predicate checks, zero CUDA) |

You can reuse one provider across multiple roles and override `model` per role, just like the default template in `fountaindive.example.toml`:

```toml
version = 1

[providers.shared]
kind = "deepseek-chat"
endpoint = "https://api.deepseek.com"
api_key_env = "DEEPSEEK_API_KEY"
credential_name = "work"
thinking = false

[routing]
speech = "disabled"
brain = { provider = "shared", model = "deepseek-chat" }
decide = "local"
motor = "direct"
verify = { provider = "shared", model = "deepseek-reasoner" }

[control]
model_timeout_secs = 60
action_block_enabled = false

[ui]
locale = "en"
hud_scale = 1.0
```

## Explicit model IDs (no hidden stale defaults)

Generic and local provider kinds do **not** silently inject hardcoded legacy model IDs. Set `model = "<your-model-id>"` explicitly (either on `[providers.<name>]` or per role inside `[routing]`) for:

- `openai`, `openai-compat`, `openai-compatible`, `openai-responses`
- `anthropic`
- `gemini-http`
- `ollama`
- `openai-transcribe`
- `cerebras`
- `sglang-omni`, `openai-grounding`

If `model` is omitted on these kinds, FountainDive returns a configuration error. Official single-protocol endpoints keep aligned defaults: `deepseek-chat` -> `deepseek-chat`, `gemini-live` -> `gemini-4-live`, and `qwen-omni-realtime` -> `qwen3.8-omni-flash-realtime`.

## Storing API keys privately

Use either standard environment variables (`DEEPSEEK_API_KEY`, `GEMINI_API_KEY`, `DASHSCOPE_API_KEY`, `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`) or FountainDive's owner-only credentials store (`~/.config/fountaindive/env`, `chmod 600`):

```sh
# Preferred: reads one secret from stdin (never appears in process argv)
printf '%s\n' "$DEEPSEEK_API_KEY" | fountaindive credential set work

# Inspect stored key names (values are never printed)
fountaindive credential list
```

Local loopback endpoints (`127.0.0.1`, `localhost`) skip API keys unless you explicitly set `api_key_env` or `credential_name`.

## Execution modes, pacing, and HUD settings

Under `[control]`:
- `execution_mode`:
  - `"standard"` (default): runs routine actions directly and pauses risky actions at the local `Confirm` card.
  - `"confirm_all"`: asks for local confirmation before every action.
  - `"dry_run"`: plans and reports actions without touching the desktop (`executed = false`).
- `pacing`:
  - `"quick"`: minimal pause before clicking.
  - `"standard"` (default): balanced human-readable motion.
  - `"calm"`: adds a `300 ms` pre-click guard; any user pointer movement past the guard threshold (`3 px` observed on 2x macOS M4) cancels the click cleanly.

Under `[ui]`:
- `locale`: `"en"`, `"zh-cn"`, `"ja"`, `"ko"`, `"es"`, `"pt-br"`
- `hud_style`: `"pill"`, `"companion"`, `"tray_only"`
- `hud_anchor`: `"top_left"`, `"top_right"`, `"middle_left"`, `"middle_right"`, `"bottom_left"`, `"bottom_right"`
- `hud_scale`: `0.5` to `3.0`

These preferences can be changed persistently in `fountaindive ui` (`4 System`) or by editing `fountaindive.toml`, and temporarily overridden per command via `--locale`, `--hud-style`, `--hud-anchor`, `--hud-scale`, and `--skin`.

## Experimental latency switches

Environment variables; the first two are read once when the engine starts and are off by default.

- `FOUNTAINDIVE_STREAM_DISPATCH=on`: start each tool call, and each step of an `action_block`, as soon as the model has finished writing it, while it is still writing the rest. Every step still goes through the usual checks (confirmation, repeat guard, takeover pause). A step that is refused, needs confirmation or fails stops the rest of the reply. Once a step has run, the request is never sent again; a reply that breaks off after that ends the block with a partial result. Replies held back for a speculative voice turn never start early. Only OpenAI-style Chat Completions providers (including OpenRouter) stream steps; other providers behave as before.
- `FOUNTAINDIVE_CAPTURE_STREAM=on`: while an action runs, keep capturing the screen in the background (about 8 frames a second) so a fresh frame is ready and settling after an action reads the stream's frames instead of taking its own. It uses the same capture path as every other screenshot, so the HUD stays out of frames; it turns itself off where the HUD would have to hide for each frame. It pauses when no task is running. In our measurement it made the first frame after an action slower than capturing on demand and used about a fifth of one core while running, so leave it off.
- `FOUNTAINDIVE_PROVIDER_SORT`: how OpenRouter picks among a model's providers: `latency`, `throughput`, `price` or `off`. Unset, the send check sorts by latency and the brain uses OpenRouter's own routing. Applies only to requests sent to OpenRouter. Read on every request; sorting the brain by latency took its first token from about 4.0 s to 2.4 s in an isolated test but did not shorten tasks (eight tasks, three runs: time to ready 10.0 s against 10.5 s).

Measured on 2026-12-21 with eight typed end-to-end tasks on an M-series Mac (one run each, model `meta/muse-ember-1.1`): with streamed dispatch on, 6 of 8 tasks passed in 295 s against 7 of 8 in 296 s with it off, and a Calculator task took 24 actions instead of 11, so it stays off by default. The capture stream made the first frame after an action about 75 ms slower (194 ms against 119 ms mean), so it stays off too. In the same comparison, numbered elements (on by default, see [macos.md](macos.md)) passed 8 of 8 in 167 s.

## Testing switches

Read once when the engine starts. Not for everyday use.

- `FOUNTAINDIVE_MEDIA_GATE=off`: stop presuming that speech without the wake word is the sound other apps are playing (see [macos.md](macos.md)). This is for automated spoken tests that play their test voice through the Mac's own speakers, which the presumption rightly treats as media. **Warning:** with it off, audio the Mac itself plays (a video, a call, music with vocals) can be heard as speech and start or steer a task. Turns started or steered without the wake word still ask before sending. Default: on.

## Checking your config

Run `fountaindive config show --json` to verify the resolved providers and role bindings.
