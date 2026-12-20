# FountainDive and OpenAI Skydive, feature by feature

FountainDive was built to match the experience of OpenAI's Skydive. This page lines the two up one feature at a time and lists every live test we ran. Skydive's side comes from OpenAI's public announcements, demos and user videos; we have not run it side by side.

Status key: **Same** works the same way and was checked live; **Built** is in place but not yet tested live; **Differs** works another way; **Missing** isn't there yet.

FountainDive is not affiliated with OpenAI.

## Interface

| Skydive | FountainDive | Status |
| --- | --- | --- |
| Small widget at top centre: logo above a dark pill with the task title and a round stop button | Cloud logo above a pill showing the current step, a type-a-follow-up button and a round stop button | Same |
| Listening state with a waveform | Five-bar waveform reading "Listening", with Hearing, Muted and Can't-hear states | Same |
| Pauses when you take the mouse; Return resumes | "Paused · Return to resume", with resume and stop buttons | Same |
| Stop button and Esc twice end the task; the app stays open | Both end the task and keep listening | Same |
| Text replies on screen | A reply card under the pill that fades after reading time | Same |
| Draws circles, arrows, boxes and notes | Hand-drawn circle, box and arrow plus label cards; "clear" removes them | Same |
| X on each drawing; colours by voice | Only "clear everything" | Missing |
| Agent cursor | Lavender orb pointer with a click ripple | Same |
| Confirms before sending or deleting | Allow/Cancel card, or say yes or no | Same |
| Typed follow-ups while it works | I-beam button opens a text field (pauses the task while you type) | Differs |
| Dock icon | FountainDive.app in the Dock, restarts the engine if it stops | Same |
| Opens with Control+Space | Always listening; "Hey Dive" after sleep or while media plays | Differs |
| Settings window | Plain files: `instructions.md` and `fountaindive.toml` | Differs |

## Abilities

| Skydive | FountainDive | Status |
| --- | --- | --- |
| Sees the screen and acts | Looks at the screen every step (about 1.5 s per decision) and sends several actions at once | Differs (step loop, not a video stream) |
| Long tasks end to end | Tasks of 10 to 18 minutes and over 400 actions completed (see below) | Same |
| Checks its own work | Fresh look at the screen after "done", fixes problems, up to 2 rounds | Same |
| Live translation and captions | "Standing jobs": translate, caption, take notes or fact-check everything it hears until told to stop | Built |
| Camera and the room | Opens Photo Booth when asked to look at you | Built |
| Teaching from a video | Watches a video (frames plus transcript), pauses at each step and points at it | Built |
| Prompting Claude, ChatGPT or Codex to build something, then checking it | Prompts AI apps, waits, opens and clicks what they built, sends follow-ups | Built |
| Resistant to prompt injection | Only you give orders; page text is ignored; it never types secrets because a page asked | Same, minus OpenAI's cloud safety model |
| Spoken replies | None, same as Skydive | Same |
| Speed | About 1.5 s per decision; Skydive's own action model is faster per action and only OpenAI has it | Differs |

## Live task suite: 12 of 12 pass

Run on a real Mac with the installed app, Muse Ember as the brain.

| Test | Task | Result | Time | Actions |
| --- | --- | --- | --- | --- |
| T1 | Research city populations on Wikipedia and save them to a text file | Passed, values checked | 7 m 12 s | 118 |
| T2 | Create 3 files, then rename each by its contents | Passed, names checked | 5 m 33 s (2 min after later speed work) | 130 |
| T3 | Point at TextEdit's Find feature without clicking | Passed | 60 s | 10 |
| T4 | Make a Notes checklist and tick item 2 | Passed | 40 s | 4 |
| T5 | 3 text files and a Numbers table with a SUM, saved | Passed, total checked | 4 m 51 s | 139 |
| T6 | Keynote chart, with a change of mind mid-task | Passed | 6 m 1 s | 91 |
| T7 | Shortcuts: build a Text → Change Case shortcut | Passed | 2 m 11 s | 31 |
| T8 | Wikipedia → Calculator → Numbers table and a report | Passed, corrected its own sum once | 13 m | 289 |
| T9 | Draw a house from shapes in Freeform | Passed | 18 m 18 s | 433 |
| T10 | Draw a freehand smiley | Passed (found Freeform has no pen and used Excalidraw) | about 2 min | |
| T11 | CapCut: split a clip at 3 s and add a text overlay | Passed | 2 m 11 s | 47 |
| T12 | Excalidraw flowchart Listen → Think → Act | Passed | 1 m 20 s | 22 |

## Unseen tasks with a TV on

Eight end-to-end tasks the system had never been tuned for (files, a correction mid-task in TextEdit, drawing, advice without changes, battery level, Calculator, largest download, a web lookup into a note), with a TV audible in the room:

| Brain | Passed | Total time |
| --- | --- | --- |
| Muse Ember 1.1 (default) | 8 of 8 | 143 s (median ~14 s a task) |
| Gemini 3.8 Flash | 6 of 8 | 297 s (two timed out) |

## Everyday requests

| Request | Time | Result |
| --- | --- | --- |
| "What's on my screen right now?" | ~4 s | Accurate summary |
| "What's the weather today?" | ~4 s | Correct forecast |
| New "Groceries" checklist note | ~10 s | Created with the items asked for |
| Calculator 123 × 45, changed to × 46 six seconds in | 15 s | 5,658: followed the change |
| Research three universities' CS curricula into a note | ~2 min | Note created; worked around a site that blocks automated reading |

## Spoken commands in a noisy room

Commands played through the speakers into the microphone, with hum, music or background voices:

- **Passed:** make a folder (14 s), open Calculator then a spoken correction to Clock (19–25 s), create a text file over hum (12 s), open Wikipedia over music (8 s), "Open Notes" then a spoken follow-up (19 s), Tokyo time over two background voices (17 s), chatter only (correctly did nothing).
- **Still weak:** a command spoken at the same volume as two other voices, and a command over loud music in the room.

## How the models were chosen

29 OpenRouter models with vision and tool use were given 9 real screenshots each: click a search box, open a tab, open a file, tick a checklist item, start a note, press a Calculator key, pick Excalidraw's pen, drag in Freeform, translate a Malay sentence. The top seven ran three times.

| Model | Correct | Median per step | Cost per step |
| --- | --- | --- | --- |
| google/gemini-3.8-flash | 100% | 4.3 s | $0.0022 |
| thinkingmachines/inkling-2-small | 96% | 1.9 s | $0.0007 |
| openai/gpt-6-luna | 92% | 1.3 s | $0.0002 |
| qwen/qwen3.7-flash | 92% | 3.2 s | $0.0001 |
| meta/muse-ember-1.1 | 85% | 1.5 s | $0.0001 |

On live tasks Ember was fastest and most persistent: translation 72 s (Inkling 81 s, Luna 192 s) and a Freeform drag in 51–71 s (Inkling 71 s, Luna 101 s), while Luna timed out on the Notes checklist. A live video model (Gemini 3.8 Live) was neither faster nor more accurate. Switching to a stronger model after repeated failures made long drawing tasks worse, because it gave up sooner, so Ember stays in charge.

**Speech.** Local whisper large-v3-turbo had 0% word errors with background chatter, against 4% for whisper small and 13% for the same large model in the cloud. On very quiet, muffled audio: 32%, against 62% and 58%. About 0.8 s per sentence, free and private.
