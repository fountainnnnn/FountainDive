<p align="center">
  <img src="assets/banner.png" alt="FountainDive: talk to your Mac. It sees the screen and does the work." width="100%">
</p>

<p align="center">
  <b>An open-source Skydive-style agent for your Mac.</b><br>
  Say what you want. FountainDive watches the screen, moves the pointer, types, and checks its own work until the job is done.
</p>

<p align="center">
  <a href="LICENSE"><img src="https://img.shields.io/badge/licence-MIT-7c3aed" alt="MIT licence"></a>
  <img src="https://img.shields.io/badge/macOS-14%2B-1a0b2e" alt="macOS 14 or later">
  <img src="https://img.shields.io/badge/built%20for-OpenRouter-7c3aed" alt="Built for OpenRouter">
  <img src="https://img.shields.io/badge/written%20in-Rust-1a0b2e" alt="Rust">
</p>

---

FountainDive was built to recreate the OpenAI Skydive experience on any Mac, with no ChatGPT plan: a small pill at the top of the screen, a voice that's always listening, an agent cursor that does the clicking, and drawings on screen when it wants to show you something. Few open Skydive alternatives get through real multi-app tasks. FountainDive passes all 12 of our Skydive-style test tasks on a live Mac, from a Numbers spreadsheet built from three text files to a house drawn in Freeform. It is free and open source, and you pay only for the model calls, usually a fraction of a cent per task.

> FountainDive is an independent project. It is not affiliated with or endorsed by OpenAI.

<p align="center">
  <img src="assets/demo.gif" alt="FountainDive opens Calculator, works out 87 × 64, switches to × 65 when asked mid-task, and shows 5,655" width="420"><br>
  <sub>Real recording at 1× speed. Commands were typed with <code>dive</code>; the background is blurred.</sub>
</p>

## What it does

- **Hands-free voice.** Say "Hey Dive" and talk normally. Speech is transcribed on your Mac by whisper large-v3-turbo, so it's free, private and copes with background chatter. Say "go to sleep" to stop it listening.
- **Sees and acts.** It reads the screen, opens apps, clicks, drags, types and uses menus and shortcuts in any app: Finder, Notes, Numbers, Keynote, Freeform, Shortcuts, browsers, CapCut, Excalidraw and more.
- **Long tasks.** Research across sites into a document, build spreadsheets and charts, rename files by their contents. Tasks can run for many minutes, and you can change your mind halfway.
- **Checks its own work.** When it thinks it's finished it takes a fresh look at the screen and fixes anything that's wrong.
- **Shows and teaches.** It draws circles, arrows, boxes and labels on screen to point things out, and can walk you through a video step by step.
- **You stay in charge.** Touch the mouse or keyboard and it pauses at once (Return resumes). Press Esc twice or click Stop to end a task. It asks before sending a message or permanently deleting anything. Text on web pages can't give it orders.

## Built for OpenRouter

FountainDive runs on [OpenRouter](https://openrouter.ai), so one key covers every model it uses. We didn't leave the model choice to chance: we screened 29 vision models on real screenshots and then raced the best on live tasks. The defaults are the ones that came closest to Skydive's feel.

| Role | Model | Why |
| --- | --- | --- |
| Brain | `meta/muse-ember-1.1` (reasoning: low) | Fastest on live tasks, about 1.5 s per step at roughly $0.0001 a step. It passed 8 of 8 unseen tasks while a TV played in the room. |
| Send check | `google/gemini-3.1-flash-lite` | Looks at the screen before any Return or submit click and decides whether that action would send something. |
| Speech | whisper large-v3-turbo, on your Mac | 0% word errors with background chatter in our tests, versus 13% for the same model in the cloud. |
| Optional brain | `google/gemini-3.8-flash` | Most accurate in screening, but about three times slower per step. Switch with one line in the config. |

The installer asks for your OpenRouter key, checks it with OpenRouter, and stores it in a private file on your Mac.

## Install

Requirements: macOS 14 or later, [Rust](https://rustup.rs), Xcode command line tools (`xcode-select --install`), [Homebrew](https://brew.sh), and an [OpenRouter key](https://openrouter.ai/keys) with a few dollars of credit.

```bash
git clone https://github.com/fountainnnnn/FountainDive.git
cd FountainDive
./macos/install.sh
```

The installer:

1. asks for your OpenRouter key and checks it;
2. installs whisper.cpp with Homebrew if it's missing;
3. builds the engine and installs `fountaindive` and `dive` into `~/.local/bin`;
4. downloads the whisper large-v3-turbo model (about 550 MB);
5. builds `FountainDive.app` in `~/Applications`.

Open **FountainDive** from `~/Applications` and allow Screen Recording, Accessibility, Input Monitoring and Microphone when macOS asks. Then say "Hey Dive, what's on my screen?"

See [docs/getting-started.md](docs/getting-started.md) for permissions, settings and troubleshooting.

## Using it

| You want to | Do this |
| --- | --- |
| Start a task | "Hey Dive, make a folder on the desktop called Trip with a Tokyo packing list in it." |
| Change course mid-task | Just say it: "actually make it Kyoto." |
| Type instead of talk | Click the I-beam on the pill, or run `dive "open Notes and start a grocery list"` in a terminal. |
| Pause or take over | Move the mouse or press a key. Press Return to resume. |
| Stop a task | Click the stop button or press Esc twice. It keeps listening. |
| Stop listening | "Go to sleep." Wake it with "Hey Dive." |
| Give it standing instructions | Write them in `~/.config/fountaindive/instructions.md`. |

FountainDive can also drive your desktop for coding agents over MCP (`fountaindive connect claude-code`, or `codex`, `opencode`, `cursor`). See [docs/cli-and-tui.md](docs/cli-and-tui.md).

## How it compares with Skydive

| | FountainDive | OpenAI Skydive |
| --- | --- | --- |
| Price | Free and open source; you pay OpenRouter per use | Needs a paid ChatGPT plan |
| Models | Tuned OpenRouter defaults, and any model can be swapped in | OpenAI's own models |
| Speech | On your Mac (whisper) | Cloud |
| Interface | Pill with logo, stop button, reply card, drawings, agent cursor | Pill with logo, stop button, drawings, agent cursor |
| Speed | About 1.5 s per decision, with several actions per decision | Faster per action, using a model only OpenAI has |
| Source | MIT, read and change anything | Closed |

The full feature-by-feature table and every test result are in [docs/skydive-comparison.md](docs/skydive-comparison.md).

## Documentation

- [Getting started on macOS](docs/getting-started.md)
- [Skydive comparison and test results](docs/skydive-comparison.md)
- [Configuration](docs/configuration.md)
- [CLI, terminal console and MCP](docs/cli-and-tui.md)
- [Architecture](docs/architecture.md)
- [macOS internals](docs/macos.md)
- [Engine benchmarks](docs/benchmarks.md)

## Credits

FountainDive is built on [DeskDive](https://github.com/lymvista/DeskDive), an open-source desktop-control engine, and was heavily reworked on top of it: the Skydive-style interface, always-on local voice, long-task handling, self-checking, the model choices and the macOS app. See [NOTICE](NOTICE) for full credits.

## Licence

[MIT](LICENSE). Third-party licences are in [THIRD_PARTY_LICENSES](THIRD_PARTY_LICENSES) and [NOTICE](NOTICE).
