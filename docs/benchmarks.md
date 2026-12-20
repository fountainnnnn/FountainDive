# Benchmarks

What FountainDive achieved on a real Mac, with the failures included. Every number here was checked against the raw run logs. The scripts are in [`eval/`](../eval/README.md), so you can rerun them on your own Mac.

**Setup.** FountainDive's installed app on one Apple Silicon Mac, 20 December 2026. Brain: `meta/muse-ember-1.1` on OpenRouter with low reasoning effort. Commands were typed with `dive` unless marked as spoken. A task counts as passed only when the tester checked the end state (the file, the note, the drawing). The model saying "done" was not counted as evidence.

> Measurements of the underlying desktop engine (capture speed, takeover latency, local worker models on Linux and Windows) are in [engine-benchmarks.md](engine-benchmarks.md).

## Speed and cost

| Measure | Result | What it includes |
| --- | --- | --- |
| Model decision | **about 1.5 s** median (2,078 calls) | Time from sending the screenshot to the model's reply starting |
| Per action, end to end | **about 2.6 s** (1,427 actions, range 1.8 to 3.6 s per task) | Model call, screen capture, the action itself and waiting for the screen to settle |
| Cost per model call | **about $0.0001** (screening test, one screenshot, no history) | OpenRouter's reported `usage.cost` |
| Cost per step in a long task | **about $0.0004** (15-minute drawing task, 287 steps, about $0.11) | Estimated from tokens and rates, because history grows during a task |

Several actions can be sent in one decision, so a step can cover more than one click or keystroke.

## Desktop task suite

Twelve tasks modelled on Skydive's public demos. **Every task passed at least once**, but not in a single run: this took six rounds overnight while the build was being fixed. Round 1 passed 6 of 12. T9 and T10 needed five attempts each. The suite was not rerun after the final evening changes.

Times are wall clock as the harness measures them, so each includes a 25 to 35 s idle tail after the last action (T4's 40 s was about 7 s of activity).

| Task | What it does | Time | Actions |
| --- | --- | --- | --- |
| T1 | Research city populations on Wikipedia, save them to a text file | 7 m 12 s | 118 |
| T2 | Create 3 files, then rename each by its contents | 5 m 33 s | 130 |
| T3 | Point at TextEdit's Find feature without clicking | 60 s | 10 |
| T4 | Make a Notes checklist and tick item 2 | 40 s | 4 |
| T5 | 3 text files and a Numbers table with a SUM, saved | 4 m 51 s | 139 |
| T6 | Keynote chart, with a change of mind mid-task | 6 m 1 s | 91 |
| T7 | Build a Shortcuts shortcut: Text → Change Case | 2 m 11 s | 31 |
| T8 | Wikipedia → Calculator → Numbers table and a report | 13 m | 289 |
| T9 | Draw a house from shapes in Freeform | 18 m 18 s | 433 |
| T10 | Draw a freehand smiley (Freeform has no pen, so it used Excalidraw) | 2 m 22 s | 57 |
| T11 | CapCut: split a clip at 3 s and add a text overlay | 2 m 11 s | 47 |
| T12 | Excalidraw flowchart Listen → Think → Act | 1 m 20 s | 22 |

**Failures along the way**
- Round 1: T1 was paused by a stray click (the macOS app switcher posts a mouse event that looked like the user taking over; fixed). T2 was lost when the engine exited. T8, T9, T10 and T11 timed out at 15 minutes.
- Round 2: T8, T9, T10 and T2 failed again. Round 3: T10 failed, and T9 hit the 30-minute limit.
- Switching to a stronger model (Claude Haiku) after repeated failures made T9 and T10 worse: it gave up within minutes. That escalation is now off by default.
- T2 left one stray file behind. T8 corrected its own sum once.

## Unseen tasks with a TV on

Eight typed tasks the prompts were never tuned for: files, a mid-task correction in TextEdit, drawing, advice without changes, battery level, Calculator, largest download, and a web lookup into a note. A TV was audible in the room. One run each.

| Brain | Passed | Total time |
| --- | --- | --- |
| `meta/muse-ember-1.1` (default) | **8 of 8** | 143 s (median about 14 s a task) |
| `google/gemini-3.8-flash` | 6 of 8 | 297 s |

Both Gemini failures hit the 90 s per-task limit. On the six tasks both passed, Ember took 98 s and Gemini 116 s.

## Model screening

29 OpenRouter models with vision and tool use. Each got 9 tasks on 6 real screenshots (click a search box, open a file, tick a checklist item, start a note, press a Calculator key, pick a pen tool, drag an object, translate a sentence). Only the first action was scored. The top seven ran three times.

| Model | Correct (27 calls) | Median per call | Mean cost per call |
| --- | --- | --- | --- |
| google/gemini-3.8-flash | 100% | 4.3 s | $0.0022 |
| thinkingmachines/inkling-2-small | 96% | 1.9 s | $0.00065 |
| openai/gpt-6-luna | 93% | 1.3 s | $0.00016 |
| qwen/qwen3.7-flash | 93% | 3.2 s | $0.0001 |
| meta/muse-ember-1.1 | 85% | 1.5 s | $0.000076 |

Ember's four misses were all coordinates given in pixels instead of fractions of the screen. API errors counted as misses, which hurt eight of the other models.

**Why Ember is the default despite ranking fifth.** On live tasks it was the fastest and kept going where others stopped. Translation took 72 s (Inkling 81 s, Luna 192 s), and a Freeform drag took 51 to 71 s (Inkling 71 s, Luna 101 s). Luna and Inkling both timed out on the Notes checklist. A live video model (Gemini 3.8 Live) was neither faster nor more accurate, and it failed the file task.

## Speech recognition

Ten short test sentences, scored by word error rate.

| Engine | With background chatter | Muffled, quiet audio |
| --- | --- | --- |
| whisper large-v3-turbo, local (default) | **0%** | 32% |
| whisper small, local | 4% | 62% |
| whisper large-v3-turbo, hosted | 13% | 58% |

That is a small sample (68 words), so read it as a ranking rather than precise rates. Local transcription took 0.5 to 0.9 s per sentence.

## Spoken commands in a noisy room

Commands were played through the Mac's speakers into its microphone, with hum, music or background voices. The last two runs passed **6 of 9** and **2 of 4**. The same command sometimes passed in one run and failed in the other.

- **Passed:** make a folder, open Calculator then a spoken correction to Clock, create a text file over hum, open Wikipedia over music, "Open Notes" with a spoken follow-up, Tokyo time over two background voices.
- **Failed:** arithmetic spoken at the same volume as two other voices, and a screen question over loud music.
- **Chatter only:** it correctly did nothing in 5 of 5.

## Test suite

On 20 December the full suite ran 1,061 passed, 0 failed, 13 ignored. Later changes left a few failing tests on `main`; the [CI badge](https://github.com/fountainnnnn/FountainDive/actions/workflows/ci.yml) shows the current state.

## Reproduce it

- [`eval/bench.py`](../eval/bench.py) screens models on your own screenshots (paid OpenRouter calls; about $0.00006 to $0.0025 each).
- [`eval/suite.sh`](../eval/suite.sh) runs the task suite through the installed app and reports wall time, active time and actions.

See [eval/README.md](../eval/README.md). Results from other Macs and models are welcome through the [benchmark submission form](https://github.com/fountainnnnn/FountainDive/issues/new?template=benchmark_submission.yml).
