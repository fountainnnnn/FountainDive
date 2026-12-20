# CLI, TUI Console, MCP, and Local ACP Guide

FountainDive gives you three interchangeable ways to work: an interactive terminal console (`fountaindive ui`), 18 scriptable CLI subcommands (all supporting `--json`), and native MCP / local ACP integrations.

## 1. Terminal console (`fountaindive ui`)

Run `fountaindive ui` in any terminal (works locally and over SSH):

- **First-run wizard** (when no `fountaindive.toml` exists yet):
  1. Choose interface language (auto-selects from your system locale across 6 languages).
  2. Pick a model provider preset, select an auto-detected local ACP CLI tool, or skip for later.
  3. Choose execution mode (`Standard`, `Confirm all`, `Dry run`) and pacing.
- **Four console views** (switch with `1`–`4` or `Tab`, exit with `q`):
  - **`1 Live`**: Resident daemon status, `[s] Start daemon`, active route, execution defaults, and most recent run.
  - **`2 Models`**: Manage named providers, assign the 5 roles (`Brain`, `Decide`, `Motor`, `Verify`, `Speech`), set credentials, and test reachability. When a shared provider omits a provider-level `model`, the detail pane displays `Model override`.
  - **`3 Activity`**: Recent 7-day execution history (`u` opens usage and estimated cost).
  - **`4 System`**: Persistent preferences (language, desktop HUD style/anchor/skin, execution mode, pacing), memory browser (`g`), diagnostics (`h`), and session reset (`x`).

## 2. Full CLI reference (18 commands)

Every command accepts `--json` for scripting and agent callers, plus `--config <TOML>`, `--locale`, `--hud-style`, `--hud-anchor`, `--hud-scale`, `--skin`, and `--session <wayland|x11>`.

| Group | Commands | Purpose |
| --- | --- | --- |
| **Console & interactive** | `fountaindive ui`<br>`fountaindive run [--prompt TEXT] [--text-only] [--headless]` | Open the terminal console or start a direct voice/text session. |
| **Daemon & session** | `fountaindive daemon start\|stop\|status\|run\|logs`<br>`fountaindive session status\|pause\|resume\|stop\|reset` | Manage the single-writer background service and inspect or control the live session. |
| **Config & models** | `fountaindive config show\|migrate`<br>`fountaindive provider list\|add\|edit\|remove\|route\|test`<br>`fountaindive credential list\|set\|remove` | Inspect/migrate `fountaindive.toml`, wire named providers to roles, test reachability without leaking secrets, and store keys privately via stdin. |
| **Host integration & MCP** | `fountaindive connect <claude-code\|codex\|opencode\|cursor>`<br>`fountaindive disconnect <host>`<br>`fountaindive mcp [--headless] [--print-config]` | Register/remove FountainDive cleanly in coding agent configs, or serve the 6 desktop tools over JSON-RPC stdio. |
| **Local ACP uplinks** | `fountaindive uplink list\|prompt\|cancel` | List auto-detected local ACP CLI agents, send jobs, or cancel running work. |
| **Memory & diagnostics** | `fountaindive memory list\|add\|forget\|edit\|reload`<br>`fountaindive self-check`<br>`fountaindive doctor [--all-routes] [--auth]` | Manage private persistent memory, test local capture/HUD/input monitoring, and check environment health. |
| **Records & benchmarks** | `fountaindive usage [--days N]`<br>`fountaindive history [--days N]`<br>`fountaindive bench --output <DIR> [--gui]`<br>`fountaindive register [--overwrite]` | Summarize token usage and cost, list recorded runs, benchmark capture/models, or register KWin Wayland desktop authorization. |

> **Note**: Changing and persisting UI/pacing preferences (`locale`, `hud_style`, `hud_anchor`, `skin`, `execution_mode`, `pacing`) is currently done in `fountaindive ui` (`4 System`) or by editing `fountaindive.toml`. CLI flags apply per invocation.

### Common CLI examples

```sh
# Check host readiness in JSON
fountaindive doctor --json

# Add an OpenAI-compatible provider (explicit --model required) and route brain to it
fountaindive provider add local_vllm --kind openai-compat --endpoint http://127.0.0.1:8000/v1 --model my-model
fountaindive provider route brain local_vllm

# Store a secret via stdin without placing it in shell argv
printf '%s\n' "$MY_API_KEY" | fountaindive credential set work

# Register FountainDive inside Claude Code without touching other settings
fountaindive connect claude-code

# Preview migration of an older config file before applying
fountaindive config migrate
```

## 3. What local ACP uplinks are (`fountaindive uplink`)

**ACP (Agent Client Protocol)** lets FountainDive talk to local command-line agents over stdin/stdout JSON-RPC without asking you to configure a separate API key.

During first-run setup, FountainDive checks `PATH` for five supported local CLIs:
- `codex-acp`
- `claude-agent-acp`
- `qwen` (invoked with `--acp`)
- `gemini` (invoked with `--acp`)
- `qodercli` (invoked with `--acp`)

If any are found, FountainDive lists them dynamically under setup step 2 (machines without them do not see those entries). Choosing one adds an `[uplinks.<name>]` entry so you can dispatch jobs via `fountaindive uplink prompt` while permission requests route through FountainDive's native desktop approval card.

## 4. MCP desktop tools (`fountaindive mcp`)

| Tool | Purpose |
| --- | --- |
| `desktop_observe` | Capture a HUD-excluded screenshot and display geometry (`monitor_id`, `max_size` optional). |
| `desktop_act` | Submit one pointer/key/wait action or semantic update (`envelope` fences stale coordinates; risky clicks wait at `Confirm`). |
| `overlay_annotate` | Draw click-through highlights (`circle`, `box`, `arrow`, `label`) or clear with an empty list. |
| `session_status` | Read current state (`Active`, `Paused`, `Reviewing`, etc.) and revision counters. |
| `session_resume` | Resume a paused or stopped session explicitly. |
| `session_stop` | Halt automation, release held inputs, and flush pending audio immediately. |

Pass `--headless` to keep desktop tools available without rendering the floating HUD pill.
