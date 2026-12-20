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

## Checking your config

Run `fountaindive config show --json` to verify the resolved providers and role bindings.
