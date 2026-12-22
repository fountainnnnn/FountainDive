# Known limitations

This page lists what FountainDive does not do well or does not do yet. The sources are our own live test results in [benchmarks.md](benchmarks.md) and [skydive-comparison.md](skydive-comparison.md), the macOS notes in [macos.md](macos.md), and the installer and launcher scripts. Planned fixes are in [../ROADMAP.md](../ROADMAP.md).

If you hit something that is not here, open an issue with the output of `fountaindive doctor --json`.

## Interface gaps compared with Skydive

- **Drawings can only be cleared all at once.** There is no X on each drawing, and you cannot change a drawing's colour by voice.
- **Typing a follow-up pauses the task.** Clicking the I-beam on the pill opens a text field and the task waits while you type. Skydive lets you type while it works. Saying a correction out loud does not pause the task.
- **No settings window.** Settings live in `~/.config/fountaindive/fountaindive.toml` and `instructions.md`. Changes to the config need a quit and reopen of the app.
- **No keyboard shortcut to open it.** It is always listening and uses the wake word "Hey Dive" after sleep or while other apps play sound. There is no Control+Space.
- **No spoken replies.** Answers appear on a reply card on screen.

## Speed and method

- **It works in steps.** FountainDive looks at the screen at every step, about 1.5 s per decision with the default model, and sends several actions at once. It does not watch a live video stream. Skydive works from live video with OpenAI's own models and is faster per action.
- **The more careful model is slower.** `google/gemini-3.8-flash` was the most accurate in screening but takes about three times as long per step. It also timed out on two of eight unseen tasks.
- **Long drawing tasks are slow when built from shapes.** Drawing a house from shapes in Freeform took 18 minutes and 433 actions. Freehand drawing in an app with a pen, brush or sketch tool (Preview's markup, web sketch pads) is one step per figure with `draw_strokes`, but the figure is only as neat as the points the model plans: circles come out slightly lumpy. Freeform has no freehand pen.
- **The overwrite check reads shell syntax only.** A command that replaces an existing file through `mv`, `cp`, `>`, `tee` or `dd` asks first, but other programs that write files (`sed -i`, Python or Perl, `rsync`, `ln -f`, `ditto`, archive tools) and shell run from AppleScript do not.
- **Scripting a new app needs the user's permission first.** FountainDive will not trigger macOS's Automation prompt mid-task, so a task that can only be done by scripting an app the user has not allowed yet stops and says so.
- **Menu bar changes are not seen as an action's effect.** So that ticking clocks and meters in the menu bar do not count as changes, an action whose only visible effect is in the menu bar (a status icon that toggles) is reported as making no visible change.
- **Element lists need accessibility.** Canvas apps, games and some Catalyst or Electron apps expose few or no controls, so the model falls back to coordinates there. The realtime (video) brains get no element list.
- **Weak spots seen in testing.** One research task hit a site that blocks automated reading and needed a workaround.

## Speech

- **Noisy rooms.** In our tests local whisper coped with background chatter, but two cases are still weak: a command spoken at the same volume as two other voices, and a command over loud music in the room. Very quiet, muffled audio still has a high word error rate (32% in our test).
- **Wake word while other apps play sound.** While another app is playing audio, and for two seconds after, speech without "Hey Dive" is treated as that audio. This check needs macOS 14.2 or later. On older versions it reports nothing, and speech is handled as before.
- **Telling the user from people nearby.** Without the wake word, FountainDive judges from the words whether they were said to it, helped by a fast request check and by how recent speech went: after two utterances that were not for it within 40 s, the room counts as in conversation and only clear requests get through until you say "Hey Dive", type, or the room goes quiet. A plain command said right after other people's talk usually still gets through (18 of 20 in our test), but a terse correction like "no, the other one" can be ignored then; say "Hey Dive" in that case. While a task runs, speech without the wake word reaches the model when the check judges it to be about that task or to be a clear command; a vaguely worded new request said mid-task can be ignored then (say "Hey Dive"). It does not identify voices.
- **English only.** The launcher starts the local whisper server with English set.
- **A large download.** The speech model is about 550 MB and is downloaded on first launch.
- **Speech runs on your Mac.** The local whisper server uses six threads and took 0.5 to 0.9 s per sentence in our tests. Speed on older or Intel Macs has not been measured.

## Features that are built but not tested live

These are in the code, but we have no live test results for them:

- live translation, captions, note taking and fact-checking of what it hears ("standing jobs");
- the camera and room view through Photo Booth;
- teaching from a video, with a pause and a pointer at each step;
- prompting AI apps to build something, then checking and following up.

Treat them as experimental, and tell us what you see.

## Platform and testing

- **Apple Silicon is the tested platform.** Release builds are universal and run on Intel Macs, but the recorded results are from an Apple M-series Mac. Intel is untested.
- **macOS 14 or later is required.** Capture uses ScreenCaptureKit. Some checks, such as detecting other apps playing sound, need 14.2.
- **Multi-display and layout edge cases.** Notched screens with several displays and unusual Dock positions can still behave in unexpected ways. If a display disappears during a run, capture fails with an error instead of returning stale coordinates.
- **Linux and Windows are not supported by FountainDive's app.** The engine inherited from DeskDive still contains X11, Wayland and Windows backends, and [engine-benchmarks.md](engine-benchmarks.md) lists what was verified for them. The installer, launcher and Dock app are macOS only. Some Wayland compositors cannot confirm that input is physical, so confirmation cards return Unavailable there.

## Installation and permissions

- **Not notarised.** Release DMGs are signed ad hoc. The first open needs right-click → Open (or System Settings → Privacy & Security → Open Anyway), and each update asks for macOS permissions again. The one-line installer avoids the Gatekeeper prompt because it downloads with curl.
- **Permissions are tied to the app build.** Rebuilding or updating `FountainDive.app` makes macOS forget its permissions, so the source installer keeps an existing app unless you pass `--replace`. After you allow a permission, quit and reopen the app.
- **Four permissions are needed:** Screen Recording, Accessibility, Input Monitoring and Microphone.

## Safety and privacy

- **Prompt-injection resistance is a mitigation.** The model is told that only you give orders and that page text is data, FountainDive asks before sending or permanently deleting, and it pauses when you touch the mouse or keyboard. These reduce the risk. They do not make it zero. See [../SECURITY.md](../SECURITY.md).
- **Screenshots go to OpenRouter.** Each step sends a screenshot and your request to the brain model, and the send check model sees a screenshot before submit-type actions. Speech recognition, capture and control stay on your Mac.
- **The send check is a general vision model.** It decides from the screen whether a Return or a submit click would send something. It can be wrong.
- **No confirmation for shell commands on speech without the wake word.** FountainDive is meant to work hands-free without saying "Hey Dive", so in a quiet room a turn started without the wake word can run shell commands and AppleScript without asking; only sends, permanent deletes and sign-in or permission dialogs ask. This is a deliberate trade-off. The exception is a probably misheard "Hey …" while other apps play sound, where the Mac's own speakers are the likeliest source: every step that acts on the desktop then asks first, also in a task you had started yourself, from the moment those words reach it.
- **Standing instructions are trusted.** Anything you write in `~/.config/fountaindive/instructions.md` is read at start and given to the model.

## Costs

You pay OpenRouter for model calls. A typical task costs a fraction of a cent, and a 15-minute task about 10 cents, but a run that loops or a model you switch to can cost more. Check your balance on OpenRouter, and set a credit limit on the key in your OpenRouter settings.
