# Architecture and Extension Guide

## The FountainDive app loop

![FountainDive architecture](../assets/architecture.png)

The diagram as Mermaid source (also used to render the image above):

```mermaid
flowchart LR
  you([You]) -- voice --> asr[Local whisper<br/>speech recognition]
  you -- mouse or keyboard --> takeover[Takeover detection<br/>pause and stop]
  asr --> agent[Agent loop<br/>Rust engine]
  cap[Screen capture<br/>ScreenCaptureKit] --> agent
  agent <-- screenshot and request --> brain[OpenRouter model<br/>default: Muse Ember]
  agent --> act[Native mouse and<br/>keyboard control]
  agent --> hud[Pill, agent cursor<br/>and drawings]
  act --> verify[Self-check<br/>fresh screenshot]
  verify --> agent
  takeover --> agent
  mcp[Coding agents<br/>via MCP] --> agent
```

The rest of this page describes the engine underneath that loop.

FountainDive organizes the codebase into clear, decoupled layers so new models, desktop environments, and agent integrations plug into existing interfaces instead of patching across unrelated modules.

## System overview

```mermaid
flowchart TB
  subgraph L1["1. Entry Points"]
    UI["fountaindive ui\n(Wizard + 4-view TUI)"]
    CLI["18 CLI commands\n(--json)"]
    MCP["fountaindive mcp / connect\n(Claude Code, Codex, OpenCode, Cursor)"]
    ACP["Local ACP uplinks\n(qwen, gemini, codex-acp, claude-agent-acp)"]
    HUD["Native HUD & Tray\n(Pill, Companion, Confirm cards)"]
  end

  subgraph L2["2. Resident Daemon & Local Control"]
    IPC["Local IPC v2\n(0700 Unix socket / SID-locked Named Pipe)"]
    CLAIM["Single-writer DesktopClaim\n(runtime.lock)"]
    OWNER["Owner / Authority / Gate / Motion\n(Takeover pause, Confirm, Calm 300 ms)"]
  end

  subgraph L3["3. Five-Role Inference Catalog"]
    CAT["Catalog & RoutePlan\n(version = 1 TOML, 0600 credentials)"]
    ROLES["Speech | Brain (required) | Decide | Motor | Verify"]
    EX["Bounded HTTP & Realtime WebSocket exchanges"]
  end

  subgraph L4["4. Four Unified Desktop Backends"]
    X11["Linux X11\n(MIT-SHM, XTest, XI2)"]
    WL["Linux Wayland\n(ScreenShot2 / Portal, layer-shell)"]
    MAC["macOS\n(ScreenCaptureKit, CGEvent, AppKit)"]
    WIN["Windows\n(Win32, layered HUD, tray recovery)"]
  end

  L1 --> IPC
  IPC --> CLAIM --> OWNER
  OWNER --> CAT --> ROLES --> EX
  OWNER --> L4
  HUD --> OWNER
```

## Module structure

The engine separates responsibilities into explicit contracts:

1. **Entry points (`src/cli/`, `src/tui/`, `src/mcp.rs`, `src/connect/`, `src/overlay/`, `src/tray/`)**
   All user-facing surfaces talk to the same daemon IPC or direct control interfaces. The TUI never duplicates safety logic, and `fountaindive connect` edits only FountainDive's own MCP entry inside supported host configurations.
2. **Resident daemon and local IPC (`src/daemon/`, `src/host/`)**
   A single background process owns active desktop sessions under an exclusive lock (`DesktopClaim`). Local IPC runs over a `0700` Unix domain socket (falling back cleanly to `$XDG_RUNTIME_DIR` or `/tmp/fountaindive-<uid>-<hash>` when `$HOME` exceeds `SUN_LEN`) or a current-SID-restricted Windows Named Pipe. Local ACP agent jobs (`src/daemon/acp.rs`, `src/daemon/uplink.rs`) run through this same layer so permission prompts reach the native desktop card.
3. **Single-writer control and safety gate (`src/control/`)**
   `Owner`, `Authority`, `Gate`, and `Motion` enforce execution modes (`standard`, `confirm_all`, `dry_run`), physical input takeover pause, instant stop, repeat guards, and the `Calm` `300 ms` pre-click guard. External MCP calls and synthetic inputs cannot approve `Confirm` or ACP permission cards.
4. **Five-role inference router (`src/models/`, `src/config/`)**
   `Catalog` resolves provider definitions and role bindings from `fountaindive.toml` (`version = 1`) into a unified `RoutePlan` across bounded HTTP and realtime WebSocket exchanges (`src/models/exchange/`). Generic endpoints never silently substitute stale default model IDs.
5. **Four unified desktop backends (`src/desktop/`)**
   `driver.rs` defines the shared capture, input, monitor, and window contract implemented by `x11/`, `wayland.rs` + `kwin.rs`, `macos/`, and `win32/`. Each backend reports supported capabilities explicitly; when a native Wayland compositor cannot verify physical input origin, confirmation cards return `Unavailable`.
6. **Private state and telemetry (`src/config/memory.rs`, `src/telemetry/`)**
   Secrets stay in the environment or owner-only credential store (`0600`), memory rejects secret-like lines and scopes symlink checks to FountainDive's own config/memory boundaries, and token/latency ledgers power `fountaindive usage` and `fountaindive history`.

## Where to extend FountainDive

| Task | Primary files |
| --- | --- |
| Add or fix a model provider protocol | `src/models/catalog.rs`, `src/models/brain/`, `src/models/exchange/` |
| Add a local decision or verify backend | `src/models/decider/`, `src/models/verify/`, `engine/vlx/` |
| Add a motor or grounding adapter | `src/models/motor/`, `engine/dexter/`, `engine/grounder/` |
| Fix Linux X11 capture, input, or overlay | `src/desktop/x11/`, `src/overlay/x11.rs` |
| Fix Linux Wayland compositors (KWin, Sway, Hyprland, GNOME) | `src/desktop/wayland.rs`, `src/desktop/kwin.rs`, `src/overlay/wayland/` |
| Fix macOS capture, input, tray, or safe-area HUD | `src/desktop/macos/`, `src/overlay/macos/`, `src/tray/macos.rs` |
| Fix Windows capture, input, DPI, HUD, or tray | `src/desktop/win32/`, `src/overlay/win32.rs`, `src/tray/win32.rs` |
| Adjust safety gate, takeover, or pacing rules | `src/control/owner.rs`, `src/control/gate.rs`, `src/control/motion.rs` |
| Add a CLI subcommand or TUI view | `src/cli/`, `src/tui/` |
| Add or adjust a coding agent host in `connect` | `src/connect/mod.rs` |
| Update 6-locale UI copy | `src/i18n/catalog.rs` |

