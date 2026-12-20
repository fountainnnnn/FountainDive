# Benchmarks and Verified Platform Boundaries

These measurements cover the desktop-control engine underneath FountainDive (capture, input, takeover and local models) across Linux, macOS and Windows, December 2026. For results on real tasks with the default OpenRouter models, see [skydive-comparison.md](skydive-comparison.md). Known limitations and unverified paths are listed directly alongside passing numbers.

## Release binary sizes

| Platform | Target / Features | Size |
| --- | --- | --- |
| **Linux x86_64** | `x86_64-unknown-linux-gnu` (`--features wayland` + TUI + Daemon + 6 locales) | **18,953,976 B (`18.1 MiB`)** |
| **macOS Apple Silicon** | `aarch64-apple-darwin` | **14,055,040 B (`13.4 MiB`)** |
| **Windows x64** | `x86_64-pc-windows-gnu` (cross-compiled release verification) | **15,561,216 B (`14.8 MiB`)** |

## Linux X11 (`i9-14900KF + RTX 4090`, Ubuntu Kylin 22.04)

| Measurement | Condition | Result |
| --- | --- | --- |
| `1920x1080` screen capture (`MIT-SHM`) | Live X11 desktop (`n = 20`) | **5.74 ms p50** / `8.71 ms p95` |
| OS window-focus check (`FocusChanged`) | Active X11 display (`n = 19`) | **2.3 us p50** (`0.0023 ms`) |
| Isolated `os_gui_20` loop | `1280x720` Xvfb (`n = 20`) | **49.32 ms p50** / `78.09 ms p95` |
| Real Chrome + Excalidraw `Stop` ack | `1440x900`, `284` frames | **10.74 ms** (`Cancel` ack: **15.89 ms**) |
| `SteelmanLabs/Dexter-1-0.8B` (`engine/dexter`) | RTX 4090 (`3,082 MiB` VRAM) | Cold **40.97 ms** -> paired-cache **24.83 ms** (`-39.4%`) |
| `omlab/VLX-Decide-1.0-2B` (`engine/vlx`) | RTX 4090 (`5,700 MiB` VRAM) | **403.71 ms p50** (`12/12` verdict checks) |
| `deepseek-chat` (fast / low reasoning) | API session (`n = 5`) | **1,358.83 ms p50** / **1,489.22 ms p50** TTFT |
| `models/gemini-4-live` | Live bidirectional WebSocket | Text setup `1,622.71 ms`, first audio `2,426.12 ms` |
| TUI PTY matrix | 6 locales x 4 views x 3 sizes (`120x32`, `80x24`, `60x24`) | **72/72** distinct renders |
| Qwen DashScope typed turn fix | Real Chrome target via local protocol peer | **1.146 s** (`SAVE: 0 -> 1`) |

## Linux Native Wayland (compiled into Linux releases via `--features wayland`)

| Compositor | Capture / UI verified | Median capture | Honest boundary |
| --- | --- | --- | --- |
| **KDE Plasma (KWin)** | `ScreenShot2` + `wlr-layer-shell` Pill/Popover + 6 locales + `StatusNotifierWatcher` tray (`fountaindive register`) | **21.24 ms** (`n = 6`, virtual KWin) | Trusted `Confirm`/ACP cards refuse (`Unavailable`) without hardware input provenance |
| **Sway** | `wlr-layer-shell` HUD + live resize & HiDPI scale `1.0 -> 1.5 -> 1.0` | Verified | Same hardware-origin boundary on trusted confirmation |
| **GNOME Shell** | `xdg-desktop-portal` ScreenCast capture + structured `doctor`/`self-check` JSON | **266.5 ms** (`n = 6`, nested) | No `wlr-layer-shell` overlay support on GNOME |
| **Hyprland** | Headless nested test attempted under llvmpipe | Not verified in container | Container hit KMS dumb-buffer/GLES errors; real-GPU reports welcome |

## macOS Apple Silicon (bare-metal Apple M4, macOS 27.3, 4K `3840x2160` 2x Retina)

- **Test suites**: `250/250` core/native tests (`--lib`, `native_macos_suite`, `authority_suite`, `host_suite`, `tui_suite`, `sensory_fluidity_suite`, 6 ignored) + `113/113` post-fix cross-platform suite (`daemon_suite`, `host_suite`, `memory_suite`, `native_macos_suite`, `qwen_suite`, `realtime_suite`, `verify_suite`).
- **Capture & chrome**: `ScreenCaptureKit` with verified HUD exclusion on black/white backgrounds, monochrome `NSStatusBar` template icon (left-click Quick Controls, right-click `NSMenu`), AppKit `visibleFrame` safe-area layout.
- **Hardware-event relinquishment** (`n = 10` trials each, `CLOCK_MONOTONIC_RAW`):
  - `drag`: **10.63 ms p50** (max `13.09 ms`)
  - `modifier`: **6.04 ms p50** (max `6.28 ms`)
  - `wait`: **6.51 ms p50** (max `6.81 ms`)
  - `confirm`: **5.69 ms p50** (max `8.03 ms`)
  - `motor`: **5.57 ms p50** (max `8.19 ms`)
- **Calm `300 ms` pre-click guard**: `2 px` pointer drift still clicks; `3 px` drift cancels cleanly (`Err(Cancelled)`).

## Windows 10/11 (`1920x1080`, `96` and `144` DPI)

- **Test suites**: `54/54` passed (`native_win32_suite` 9, `lib win32` 16, `authority_suite` 10, `host_suite` 8, `tui_suite` 11).
- **Desktop & IPC**: Layered HUD (`Pill`, `Popover`, `Confirm`, `ACP`) verified on black and white backgrounds at `100%` and `150%` DPI without taskbar overlap; `TaskbarCreated` tray recovery after Explorer restart; UTF-8/CJK typing verified via clipboard; `dry_run` verified zero side effects; current-SID Named Pipe IPC (`DACL` locked).
- **TUI daemon start**: Starting the daemon from `fountaindive ui` reaches `Ready` at **~872 ms** and exits cleanly (`q` closes UI window within `68 ms`, leaving zero blank console windows).
- **Known limitation**: Simultaneous mixed-DPI multi-monitor verification is still pending.

## Decider model comparison (RTX 4090, 46-case fixture suite)

Suite covers addressability (16 text), risk escalation (12 text), frame verification (10 vision), and 4-way candidate reranking (8 vision).

| Model | License | Peak VRAM | 46-case correct | Text p50 | Vision p50 |
| --- | --- | --- | --- | --- | --- |
| `LiquidAI/d1-2B` | Conditional (`lfm1.0`) | `5,934 MiB` | **41/46** | `9.5 ms` | `111.3 ms` |
| `StrandsAgents/strands-decider-E2B` | `Apache-2.0` | `9,950 MiB` | **40/46** | `48.7 ms` | `135.0 ms` |
| `omlab/VLX-Decide-1.0-2B` | Conditional (`OmAI v1.0`) | `5,150 MiB` | **38/46** | `36.6 ms` | `171.7 ms` |
| OpenCode SystemOne hosted text routes | Hosted | Off GPU | **28/28 text** | `368–386 ms` warm | **Rejected image payloads** (text-only) |

## Uncovered environments and community feedback

Four operating systems and multiple compositors exceed what a small set of test machines covers. Current gaps include:

- Wayland compositors that do not expose physical input origin (`Confirm` and ACP cards return `Unavailable`).
- GNOME lacking `wlr-layer-shell`, and Hyprland testing on physical GPUs.
- Windows simultaneous mixed-DPI multi-monitor setups and multi-channel laptop microphones.
- Hosted SystemOne endpoints rejecting image payloads in tested wire formats.
- Physical USB HID latency measurements on macOS and Windows (automated suites used injected OS events where noted).

Issues and PRs with `fountaindive doctor --json` output are welcome.
