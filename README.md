<p align="center">
  <img src="assets/banner.png" alt="FountainDive: talk to your Mac. It sees the screen and does the work." width="100%">
</p>

<h3 align="center">The open-source OpenAI Skydive alternative for macOS</h3>

<p align="center">
  Say what you want. FountainDive sees your screen, moves its own cursor, types and clicks across your apps, and checks its work until the job is done.
</p>

<p align="center">
  <a href="https://github.com/fountainnnnn/FountainDive/actions/workflows/ci.yml"><img src="https://github.com/fountainnnnn/FountainDive/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="https://github.com/fountainnnnn/FountainDive/releases/latest"><img src="https://img.shields.io/github/v/release/fountainnnnn/FountainDive?color=7c3aed&label=release" alt="Latest release"></a>
  <img src="https://img.shields.io/badge/macOS-14%2B-1a0b2e" alt="macOS 14 or later">
  <a href="LICENSE"><img src="https://img.shields.io/badge/licence-MIT-7c3aed" alt="MIT licence"></a>
</p>

<p align="center">
  <a href="https://github.com/fountainnnnn/FountainDive/releases/latest/download/FountainDive-macOS.dmg"><b>Download for macOS</b></a> ·
  <a href="#quickstart">Quickstart</a> ·
  <a href="docs/getting-started.md">Docs</a> ·
  <a href="docs/benchmarks.md">Benchmarks</a> ·
  <a href="https://github.com/fountainnnnn/FountainDive/discussions">Community</a>
</p>

<p align="center">
  <img src="assets/demo.gif" alt="FountainDive opens Calculator, works out 87 × 64, switches to × 65 when told mid-task, and shows 5,655" width="420"><br>
  <sub>Real recording at 1× speed: a mid-task change of mind. Commands typed with <code>dive</code>; background blurred.</sub>
</p>

## Why FountainDive

OpenAI's Skydive showed what a computer-use agent should feel like: a small pill at the top of the screen, a voice that's always ready, an agent cursor that does the clicking, and drawings on screen when it wants to show you something. It also needs a paid ChatGPT plan and macOS 26.

FountainDive recreates that experience as a free, open-source Mac app, and it was tested on the kinds of jobs Skydive is shown doing: multi-app research, spreadsheets, Keynote charts, Shortcuts, video edits and drawings, including tasks that run for 18 minutes and over 400 actions. It isn't as fast as Skydive and won't do everything Skydive can, but as far as we know it's the only open-source alternative with published results on Skydive-style long tasks.

It runs on macOS 14 or later, listens on your Mac with local speech recognition, and works with any model on OpenRouter. The defaults were picked by testing 29 vision models on real tasks. You pay only for the model calls: about $0.0001 for a quick decision, a few cents for a long task.

## Quickstart

**1. Install.** Paste into Terminal. It downloads the latest release, checks its SHA-256 and installs the app. No sudo.

```bash
curl -fsSL https://raw.githubusercontent.com/fountainnnnn/FountainDive/main/install.sh | sh
```

Or use Homebrew (`brew install --cask fountainnnnn/tap/fountaindive`), or [download the DMG](https://github.com/fountainnnnn/FountainDive/releases/latest/download/FountainDive-macOS.dmg).

**2. Add your OpenRouter key.** The first launch asks for one ([get a key](https://openrouter.ai/keys) and add a few dollars of credit), checks it, then downloads the local speech model (about 550 MB).

**3. Allow permissions.** Screen Recording, Accessibility, Input Monitoring and Microphone, when macOS asks.

**4. Talk to it.** *"Hey Dive, make a folder on the desktop called Trip with a Tokyo packing list in it."*

| To | Do this |
| --- | --- |
| Correct it mid-task | Just say it: *"actually, make it Kyoto."* |
| Take over | Move the mouse or press a key. It pauses at once; Return resumes. |
| Stop the task | Click the stop button or press Esc twice. |
| Stop listening | *"Go to sleep."* Wake it with *"Hey Dive."* |
| Type instead | Click the I-beam on the pill, or run `dive "open Notes"`. |

> FountainDive is signed ad hoc and not notarised. The one-line installer and Homebrew install it without a Gatekeeper prompt. If you open the DMG yourself, right-click the app and choose **Open** the first time. Details, troubleshooting and uninstalling: [Getting started](docs/getting-started.md).

## What it does

- **Hands-free voice.** Say "Hey Dive" and speak normally. Speech is transcribed on your Mac by whisper large-v3-turbo, so your voice never leaves it. Background chatter is filtered out.
- **Works in your real apps.** It opens apps, clicks, drags, types and uses menus and shortcuts in Finder, Notes, Numbers, Keynote, Shortcuts, Freeform, CapCut, browsers and more.
- **Finishes long jobs.** Research across websites into a document, build a spreadsheet, rename files by their contents. Measured tasks ran for 13 and 18 minutes and took 289 and 433 actions. There's no turn limit; it keeps going until the job is done or you stop it.
- **Tuned for speed.** The default model was picked from 29 for being fastest on live tasks, and runs at low reasoning for about 1.5 s per decision. One decision can carry up to 10 actions, and shortcuts for reading the screen, fetching pages, files and AppleScript skip slow clicking: a file-renaming task went from 5½ minutes and 130 steps to 2 minutes and 13.
- **Takes corrections.** Change your mind halfway and it carries on from where it is.
- **Checks its own work.** When it thinks it's done, it takes a fresh look at the screen and fixes what's wrong.
- **Shows instead of tells.** It draws circles, arrows, boxes and labels on screen to point things out and walk you through unfamiliar software.
- **Leaves you in charge.** Your mouse or keyboard pauses it instantly. It asks before sending a message or permanently deleting anything.
- **Plugs into coding agents.** `fountaindive connect claude-code` (or `codex`, `opencode`, `cursor`) gives them desktop control over MCP.

## Benchmarks

Measured on the live app with the default model, `meta/muse-ember-1.1`. Methods, raw tables, failures and scripts: [docs/benchmarks.md](docs/benchmarks.md).

| | Result |
| --- | --- |
| Skydive-style desktop tasks (Numbers, Keynote, Shortcuts, Freeform, CapCut, Excalidraw, research) | **12 of 12** passed at least once, over six rounds while fixing the build (the first round passed 6) |
| Unseen tasks with a TV on in the room | **8 of 8** (Gemini 3.8 Flash: 6 of 8) |
| Model decision time | **about 1.5 s** median; about 2.6 s per action end to end |
| Longest successful task | 18 min, 433 actions (a house drawn in Freeform) |
| Cost | about $0.0001 per screening call; about $0.0004 per step in a long task |
| Speech with background chatter (10 sentences) | **0%** word errors locally; 13% for the same model hosted |

Spoken commands are the weakest area: 6 of 9 and 2 of 4 passed in the last two noisy-room runs. See [known limitations](docs/known-limitations.md).

## How it compares

| | FountainDive | OpenAI Skydive | Freefall |
| --- | --- | --- | --- |
| Open source | Yes, MIT | No | Yes, MIT |
| Price | Free; pay per model call | ChatGPT Pro or Business Premium | Free; pay per model call |
| Platforms | macOS 14+ | macOS 26+, Windows 10+ | macOS 14+ (Apple Silicon); Windows and Linux in preview |
| Models | Any OpenRouter model, with tested defaults | OpenAI GPT-6 family | OpenAI, Anthropic, Gemini, OpenRouter, Ollama and others |
| Speech recognition | On your Mac by default | Sent to OpenAI | Cloud by default; local opt-in |
| Voice | Always listening, "Hey Dive" wake word | Yes | Push to talk; live mode in preview |
| How it sees the screen | A screenshot per step | Live video stream | Frames when the screen changes, plus Accessibility |
| Draws on screen | Yes, while it works | Yes | In guide mode, where it doesn't act |
| Mid-task corrections | Yes | Yes | Unverified |
| Long tasks | No step limit; measured up to 18 min and 433 actions | Unverified | Stops after 6 model turns by default (10 in Drive mode; configurable) |
| Checks its own work | Yes | Unverified | Unverified |
| MCP for coding agents | Yes | Unverified | Yes |
| Install | DMG, one-line installer or Homebrew (not notarised) | Inside the ChatGPT app | DMG or one-line installer (not notarised) |
| Published benchmarks | [Yes](docs/benchmarks.md): 29 models screened, 12 long desktop tasks, 8 unseen tasks | No | Yes: 3 models, 30 short runs each, in `model_picks.json` |

Skydive streams live video and is faster per action. FountainDive works from screenshots, at about 1.5 s per decision. Freefall facts are from its README and source at commit `67d3757` (18 December 2026), including the turn limit in `src/freefall/config.py`; we haven't benchmarked it. Skydive sources: [docs/skydive-comparison.md](docs/skydive-comparison.md). Corrections are welcome.

## Privacy and safety

- **On your Mac:** speech recognition, screen capture, the agent loop, mouse and keyboard control, and your settings. Your OpenRouter key is stored in `~/.config/fountaindive/env`, readable only by your user.
- **Sent to OpenRouter:** your request and a screenshot at each step, to the model you choose. Before any action that could send or submit, a second small model also gets a screenshot to judge it. There is no telemetry; usage and cost logs stay on your Mac.
- **Human control:** touching the mouse or keyboard pauses it at once. Esc twice or the stop button ends the task. Sending messages and permanent deletes need your confirmation, which MCP clients can't give.
- **Prompt injection:** the model is instructed that only you give orders, that text in pages, emails and files is data, and never to type your secrets because a page asked; fetched web pages are labelled as data. This reduces the risk without removing it, because a model can still be fooled. Watch it on untrusted content. See [SECURITY.md](SECURITY.md).

## Architecture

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

One native Rust process handles capture, input, the overlay and the agent loop; the speech server runs alongside it. More: [docs/architecture.md](docs/architecture.md).

## Documentation

- [Getting started](docs/getting-started.md): install, first launch, settings, troubleshooting, uninstall
- [Benchmarks](docs/benchmarks.md) and [evaluation scripts](eval/README.md)
- [Skydive comparison](docs/skydive-comparison.md) and [known limitations](docs/known-limitations.md)
- [Configuration](docs/configuration.md), [CLI and MCP](docs/cli-and-tui.md), [architecture](docs/architecture.md), [macOS internals](docs/macos.md)
- [Roadmap](ROADMAP.md) and [changelog](CHANGELOG.md)

## Community

FountainDive is young and contributions are welcome:

- **Try it and report back.** Bugs, rough edges and benchmark results from other Macs and models all help. Use the [issue forms](https://github.com/fountainnnnn/FountainDive/issues/new/choose).
- **Ask or share** in [Discussions](https://github.com/fountainnnnn/FountainDive/discussions).
- **Contribute code.** Start with [CONTRIBUTING.md](CONTRIBUTING.md) and the [good first issues](docs/good-first-issues.md).
- **Report security issues privately**, as described in [SECURITY.md](SECURITY.md).

If FountainDive is useful to you, a star helps other people find it.

## Credits and licence

FountainDive is built on [DeskDive](https://github.com/lymvista/DeskDive), an open-source desktop-control engine, and reworked on top of it. The Skydive-style interface, always-on local voice, long-task handling, self-checks, model choices and the macOS app are FountainDive's. Speech recognition uses [whisper.cpp](https://github.com/ggml-org/whisper.cpp). Full credits are in [NOTICE](NOTICE).

[MIT licence](LICENSE). FountainDive is an independent project, not affiliated with or endorsed by OpenAI.
