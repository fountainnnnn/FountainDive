# Linux Wayland and X11 Guide

On Linux, FountainDive detects your display server automatically and verifies that it answers, so a Wayland desktop that also exposes XWayland is recognized accurately. Run `fountaindive doctor --json` to inspect the active backend and fix commands.

## Building with Wayland support

FountainDive is built and tested for macOS. The engine also builds on Linux; Wayland support needs the `wayland` feature:

```sh
cargo install --locked --features wayland --path .
```

## Session selection

In rare ambiguous cases (such as nested compositors), an interactive terminal asks once and remembers your choice. In non-interactive contexts (pipes or `fountaindive mcp`), FountainDive follows the declared session automatically.

```sh
fountaindive run --session wayland                  # choose explicitly (also: --session x11)
FOUNTAINDIVE_SESSION=x11 fountaindive run               # override from environment
fountaindive run --forget-session                   # clear a remembered choice
fountaindive mcp --print-config --session wayland   # keep --session in the printed MCP command
```

## Compositor matrix

| Compositor | Screen capture | Overlay & tray | Honest boundary |
| --- | --- | --- | --- |
| **KDE Plasma (KWin)** | `org.kde.KWin.ScreenShot2` (`21.24 ms` median on virtual KWin; `spectacle` fallback) | `wlr-layer-shell` Pill/Popover, 6 locales, `StatusNotifierWatcher` tray | Trusted `Confirm` / ACP approval cards refuse (`Unavailable`) without hardware input provenance |
| **Sway (wlroots)** | `grim` | `wlr-layer-shell` HUD, verified live `1.0 <-> 1.5` scale switching | Same hardware-origin boundary on trusted confirmation |
| **GNOME Shell** | `xdg-desktop-portal` ScreenCast (`266.5 ms` median nested) | No `wlr-layer-shell` on GNOME | Overlay unavailable; `doctor` and `self-check` report it explicitly |
| **Hyprland (wlroots)** | `grim` | `wlr-layer-shell` | Nested container test lacked a usable output; real-GPU reports and PRs welcome |

## KDE Plasma registration

Run `fountaindive register` once (or `fountaindive register --overwrite` to update an existing entry while keeping unrelated keys) so KWin authorizes `ScreenShot2` in `~/.local/share/applications/fountaindive.desktop`. `fountaindive doctor` checks whether the entry is present without modifying it.

## Safety boundary on native Wayland

Because current Wayland pointer backends do not expose physical input origin, `Confirm` and ACP permission cards return `Unavailable` on native Wayland (fail-closed). On Wayland desktops that provide XWayland, `--session x11` remains available for full interactive confirmation.

Wayland compositors vary across distributions and GPU drivers. Issues and PRs with `fountaindive doctor --json` output are welcome in the issue tracker or the Wayland thread in GitHub Discussions.
