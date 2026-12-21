# Changelog

All notable changes to FountainDive. Versions follow [Semantic Versioning](https://semver.org).

## [Unreleased]

### Fixed
- Speech without the wake word right after other people talked: a plain command ("Create a text file on my desktop called hello.txt that says good morning.") was ignored, because the request check was told that people nearby had been talking and then scored even clear commands as part of their talk (0.13). The check now judges the words alone; the conversation still raises its bar and still reaches the model in the label, whose rules now say that a plain instruction to a computer assistant, or a follow-up to its last task, is for it even during other people's talk. With the room in conversation and two bystander lines just before each line, commands acted on went from 2/20 to 18/20 (two passes), bystander lines stayed at 0/20; without a conversation, commands 20/20 and bystander lines 0/20.
- Speech in a room with steady background noise: the recogniser invented short phrases from the noise ("Thank you.", "you", "Okay.") many times a minute, and Dive answered them or took them for a conversation and ignored real commands. A transcript of four words or fewer is now checked against the recogniser's own confidence and dropped when it is low; a dropped phrase is remembered for 60 s, and a repeat of the previous transcript in a turn that did not start from a quiet room is dropped too. A sentence with a pause in it ("Create a text file on my desktop ... that says good morning.") no longer ends early with the middle lost: an utterance does not end while words are still arriving, and audio between two utterances is kept. In a live spoken run of nine tasks in such a room, invented phrases went from more than 20 to none and tasks completed from 2 to 5. In a noisy room short commands pay for the confidence check with a later pickup, about 0.5–0.9 s. In a quiet room a voice near the microphone skips it (short commands went from about 1.6 s to 0.8 s after the last word), while knocks and clicks, far quieter than a voice, are still checked. A command followed by knocks or shuffles no longer waits up to 10 s to end: once the voice has stopped for the pause plus 2 s, the utterance ends.
- Speech without the wake word: Dive acted on people talking near the Mac ("Did you see the email?" opened Mail). The request check now asks whether words were said to the assistant, not whether an assistant could act on them. After two recent utterances that were not for Dive, the room counts as in conversation: only clear requests reach the model, labelled as heard during a conversation, until the user says "Hey Dive", types, or 40 s pass. A transcript that starts mid-sentence or runs several sentences together is labelled so. The labels now state evidence instead of a verdict, and the model's rules say to act only on words that make sense as an instruction to a computer assistant, to skip talk between people, and never to open mail, messages or files because of an overheard sentence. Right after a task the user asked for, follow-ups keep working. On 20 fresh commands and 20 bystander lines (plus four lines from a live recording) through the real request check and model: commands acted on 19/20 before and after; bystander lines 5/20 before, 0/20 after; recorded lines 2/4 before, 0/4 after.
- A possibly misheard "Hey Dive" ("Hey, Dot. What's two plus two?") was dropped as media while other apps played sound. A greeting followed by one short d- or t- word and a pause, at the start of what was said, now goes to the request check like other speech without the wake word, without the greeting, and stays untrusted. While other apps play sound, such speech always reaches the model with the cautious label, whatever the request check scored, and every step that acts on the desktop in the turn it starts or reaches asks first (opening apps and pages, clicks, keys, typing, action-block steps, shell commands and AppleScript; looking and answering do not). The words never release a request started on a partial transcript, and their partials start none.
- Speech in a noisy room: a short command that was recognised in full on the first pass was dropped, because its own passes were filed as background and then matched against it. An utterance now ends when two passes agree on the words, and an utterance that showed words always ends in a final transcript or an explicit "that was background".

### Added
- Speech over music or other voices: when the room hides the pause after a sentence, the growing clip is transcribed about once a second and the utterance ends when the words stop changing, instead of waiting for the 10-second bound. On recordings from a room with music, the final text arrived 1.0–2.0 s after the last word. Music-only stretches no longer produce stray transcripts. Quiet rooms use the acoustic pause as before.
- Numbered accessibility elements: each screenshot comes with a list of the controls in the app in front, and the new `element` tool (also usable inside `action_block`) presses, focuses or fills one by number instead of clicking at guessed coordinates. The element is checked again before acting, and send, submit and delete controls still ask first. See [docs/macos.md](docs/macos.md).
- `FOUNTAINDIVE_MEDIA_GATE=off`, a testing switch that stops presuming speech without the wake word is media while other apps play sound, for spoken tests played through the Mac's own speakers. On by default. See [docs/configuration.md](docs/configuration.md#testing-switches).

### Security
- Password, sign-in and permission dialogs are now the user's by construction, not only by the model's rules. When the window in front has a password field or belongs to a system authentication or permission prompt, every step that acts on the desktop (clicks, keys, typing, drags, scrolling, element actions, each action-block step, pastes, shell commands and AppleScript) is refused on a turn started by speech without the wake word, and waits for the user's Confirm click otherwise. Only reading the screen or a page, watching a video, and opening or raising another app or a URL are exempt. The window in front is read again just before each step, so a dialog that appears after the model's last screenshot is caught; if that read does not finish in time, a turn without the wake word is treated as facing such a dialog.
- Element `focus` could click a control without confirmation. When an element could not take keyboard focus, `focus` fell back to a real click, but the confirmation rules and the send check did not treat it as a click, so `focus` on a "Send" or "Delete" button pressed it unconfirmed. `focus` is now gated like a click on a control with that label, and it only ever clicks text-entry controls (text field or area, search field, combo box, date field); any other control that cannot take focus is refused without a click.
- An element number could resolve to a different control than the one the model chose. Numbers were read in the newest element list, which can be rebuilt between the screenshot the model looked at and its tool call (an earlier step in the same reply, a refresh, speech mid-task). Numbers are now read in the list that went with the screenshot named in the call, and the step is refused if a newer list shows something else under that number or that screenshot is no longer known.

## [0.5.0] - 2026-12-21

First packaged release.

### Added
- Downloadable `FountainDive-macOS.dmg`: a self-contained, universal (Apple Silicon and Intel) app that bundles the engine, the local speech server (whisper.cpp v1.9.6, built with Metal) and the macOS helpers. Nothing else to install.
- First-launch setup inside the app: it asks for your OpenRouter key, checks it with OpenRouter, stores it privately, then downloads the whisper large-v3-turbo speech model (about 550 MB) and verifies its SHA-256.
- One-line installer (`install.sh`) that verifies the DMG against `SHA256SUMS` before installing.
- Homebrew cask: `brew install --cask fountainnnnn/tap/fountaindive`.
- `fountaindive-cli-macOS.tar.gz` with the `fountaindive` and `dive` command-line tools for terminals and coding agents (MCP).
- Release builds and checksums are produced by GitHub Actions.

### Changed
- `macos/install.sh` now builds the same self-contained app from source.
- The app links `fountaindive` and `dive` into `~/.local/bin` on launch unless you already have your own copies there.
- The default engine log level is `info` (set `FOUNTAINDIVE_LOG=fountaindive=debug` for more).

### Fixed
- Two comment lines in the launch script had lost their `#`, so every launch logged "command not found".

## [0.4.0] - 2026-12-21

First public source release: Skydive-style pill, agent cursor and on-screen drawings; always-on local voice with "Hey Dive"; long tasks with self-checks; OpenRouter defaults chosen by testing 29 vision models; MCP for coding agents.
