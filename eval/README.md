# Evaluation scripts

Two small scripts behind the numbers in [docs/benchmarks.md](../docs/benchmarks.md). Both are
sanitised: no keys, no personal paths, and no screenshots. You supply your own.

| Script | What it measures | Needs |
| --- | --- | --- |
| `bench.py` | Model screening: does a vision model's first tool call hit the right control on a screenshot, how long did the call take, what did it cost | Python 3, an OpenRouter key, your own screenshots |
| `suite.sh` | End-to-end timing of full tasks (T1 to T12) run through the installed macOS app | macOS, the FountainDive app running with debug logs, `python3` |

## bench.py: model screening

This scores one decision per scenario, not whole tasks. A scenario passes when the
model's first tool call is a click inside a target box, a key chord, a reply with
given words, or a drag, as set in the scenarios file.

1. Capture full-screen screenshots of apps you use (for example a browser page,
   a Finder window, a Notes checklist, Calculator, a drawing app, a Freeform
   board). Save them as PNG files in `shots/`. They show your own desktop, so keep
   them out of anything you publish.
2. `cp scenarios.example.json scenarios.json`, then for each scenario set `image`,
   the `ask` text, and the target `box` as fractions of the image:
   `x = pixel_x / image_width`, `y = pixel_y / image_height`, box = `[x0, y0, x1, y1]`
   around the control. The example lists the nine scenario types we used
   (click a search box, open a file by double-click, tick a checklist item, new
   note, a Calculator key, pick a pen tool, drag an object, translate a sentence).
3. Validate without spending anything: `./bench.py --scenarios scenarios.json --check`
4. Run it. This makes paid API calls (from about $0.00006 to $0.0025 per call across the
   models we tried; 9 scenarios x 3 repeats x 5 models is 135 calls):

   ```
   export OPENROUTER_API_KEY=...
   ./bench.py --scenarios scenarios.json --out results.jsonl --repeat 3 \
       meta/muse-ember-1.1 google/gemini-3.8-flash openai/gpt-6-luna
   ```

Output is one JSON line per call (`model, sid, ok, secs, tool, args, cost`) and a
summary table. Details worth knowing:

- `secs` is the wall time of one chat call. The default is 12 parallel requests, as in
  our runs; use `--jobs 1` for cleaner latency numbers.
- `cost` is the `usage.cost` OpenRouter returns for that one call (one screenshot,
  no history). A live task sends a growing history, so cost per step in a long task
  is higher than this figure.
- The call uses `reasoning: {effort: low}` and `tool_choice: required`. Models that
  reject either need `PLAIN=1`, which drops both.
- Models that return pixel coordinates instead of fractions fail the click checks;
  that was the cause of all four misses from `meta/muse-ember-1.1` in our 27-call comparison.
- API errors count as failures (flagged `error:` in `note`), so a model that was
  rate-limited scores low. Check the errors column before reading anything into a low score.

## suite.sh: end-to-end tasks

Runs the task prompts in `tests.json` one at a time through the running app, waits
until the app finishes, and prints wall time and action count.

1. `cp tests.example.json tests.json` (T1 to T12; T6 has a timed follow-up).
   Some tasks expect apps and files: Keynote, Numbers, Freeform, CapCut, Shortcuts,
   a short video in Downloads (T11).
2. The app must be running and logging at debug level with a `HH:MM:SS` prefix on
   each line. `macos/launch.sh` adds the prefix; for debug level, quit the app and
   start it with `FOUNTAINDIVE_LOG=fountaindive=debug open -a FountainDive`.
3. `./suite.sh T4 T2 T9` (set `LIMIT=1800` for long drawing tasks).

Settings come from environment variables: `TESTS`, `FD_LOG` (default
`$HOME/Library/Logs/FountainDive.log`), `DIVE_SEND` (default
`$HOME/.local/bin/dive`, which the app links on launch) and `OUT`
(default `./results`, one `<task>.app.log` each).

How to read the output line, for example
`=== T9 end 10:59:57 secs=1098 steps=433 active_secs=1063 median_request_ms=940`:

- `secs` is wall time as the harness sees it. It stops 25 to 35 seconds after the
  last model event, so it includes an idle tail and the app's own final self-check.
  The task itself ends earlier; `active_secs` (first log line to last tool call, an
  addition to the original script) is closer to the real duration. On a 4-step task
  the difference is 40 s against about 7 s.
- `steps` counts logged tool calls (actions), not model requests. Some requests do
  other work (speech classifier, send checks), so requests can outnumber tool calls.
- `median_request_ms` is the median time to HTTP response headers over all model
  requests in the task. It is a model-latency figure, not a task time. Over a
  whole task, wall time per action was about 2.5 s: the model's ~1 to 1.5 s plus
  capture, the action itself and waiting for the screen to settle.
- Pass or fail is not judged by the script. Check the end state yourself (the file,
  the note, the drawing). We did, by hand, and logged a task as passed only if the
  result was right; the model saying "Done" is not evidence.
- The logs contain screen text and typed text. Read them before sharing.
