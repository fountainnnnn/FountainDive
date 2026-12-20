# Roadmap

This is a list of what we want to work on and in what order. It is not a schedule. No item has a date, and the order can change when something breaks, when a contributor picks something up, or when testing shows a different problem matters more.

Most items come from the gaps listed in [docs/skydive-comparison.md](docs/skydive-comparison.md) and [docs/known-limitations.md](docs/known-limitations.md). If you want to work on one, open an issue or a discussion first so we can agree on the approach.

## Now

Work that fixes things users hit today.

- **Test on Intel Macs.** The installer and the docs say Intel is supported, but the recorded test results are from Apple Silicon. We need install, build and live-task reports from Intel hardware, and fixes for whatever they show. Use the benchmark form.
- **Speech in noisy rooms.** Spoken commands played at the same volume as two other voices, and commands over loud music, are still weak. Look at the voice-activity settings (`min_silence_ms`, `early_asr_ms`) and the wake-word check while other apps play sound.
- **Typed follow-ups without pausing the task.** Clicking the I-beam on the pill pauses the task while you type. Skydive lets you type while it works. The goal is a text field that sends a follow-up and leaves the task running.
- **Launcher and installer hardening.** Small fixes in `macos/launch.sh`, `macos/dive` and the installers (see [docs/good-first-issues.md](docs/good-first-issues.md)).
- **More benchmark data.** More tasks, more Macs, more models, and repeat runs of the 12-task suite so that pass rates have error bars.

## Next

Work that closes the gap with Skydive's interface and behaviour.

- **Dismiss a single drawing.** Skydive puts an X on each drawing. FountainDive can only clear everything. Each circle, box, arrow and label should be dismissible on its own, by click and by voice.
- **Change a drawing's colour by voice.** Skydive allows colour changes by voice. FountainDive has no equivalent.
- **Streaming decisions instead of a step loop.** FountainDive looks at the screen every step (about 1.5 s per decision) and sends several actions at once. Skydive works from a live view. We want to cut the time between seeing and acting, for example by overlapping the next screenshot with the current actions, and measure whether that helps or only adds mistakes. A live video model was tested earlier and was neither faster nor more accurate, so this needs a measured design, not an assumption.
- **A settings window.** Settings are plain files today (`fountaindive.toml` and `instructions.md`). A small native window for the common choices (brain model, pacing, wake word, listening on or off) would remove the need to edit TOML.
- **Better drawing and drag apps.** Freeform has no pen, and the Freeform house task took 18 minutes and 433 actions. Look at why synthetic drags and shape edits need so many steps in Freeform-like canvases, and whether the model, the pacing or the way input events are sent is the cause.
- **Live checks for the features that are built but untested.** Live translation and captions, the camera and room view, teaching from a video, and prompting AI apps to build something are in place but have no live test results yet. Add tasks for each to the live suite and record the results.
- **Multi-display and notch layouts.** Check the pill, drawings and capture on more than one display, on notched screens and with the Dock in different positions.

## Later

Larger pieces of work, or ones that need a decision first.

- **Notarised releases.** Releases ship a prebuilt DMG signed ad hoc, so the first open needs a right-click → Open and every update asks for macOS permissions again. A Developer ID signature and notarisation would remove both. Permissions are tied to the app's signature, so a properly signed release keeps them across updates.
- **A faster action model.** Skydive's action model is faster per action and is not available to us. We want a path for a small local or hosted model for pointer grounding, using the `motor` role that already exists in the config.
- **Speech beyond English.** The launcher starts whisper with English set. Other languages need a setting for the language and testing with the wake words.
- **Spoken replies.** Skydive does not speak either, so this is low priority. A text-to-speech option would help people who cannot look at the screen.
- **Clearer provider choices.** More tested brain presets in `macos/fountaindive.toml` with measured numbers, so that changing model is a one-line choice with known trade-offs.
- **Linux and Windows.** The engine inherited from DeskDive contains backends for both. The Skydive-style app, installer and tests are macOS only. We will not claim support for another platform until someone maintains and tests it.

## How items move

An item moves up when someone is ready to work on it, when it blocks many users, or when it makes the safety behaviour better. Safety fixes jump the queue. If something here matters to you, say so on the issue. A concrete use case helps more than a vote.
