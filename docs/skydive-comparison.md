# FountainDive and OpenAI Skydive, feature by feature

FountainDive was built to match the experience of OpenAI's Skydive. This page lines the two up one feature at a time. Skydive's side comes from OpenAI's [announcement](https://openai.com/index/meet-skydive/) (14 December 2026), its [help centre](https://help.openai.com/en/articles/20001745-using-skydive-on-your-mac) and [docs](https://learn.chatgpt.com/docs/features/skydive); we have not run the two side by side. Measured results are on the [benchmarks page](benchmarks.md).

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
| Watches a live video stream of the desktop | Takes a screenshot each step (about 1.5 s per model decision, 2.6 s per action end to end) and can send several actions per decision | Differs (screenshots per step, not a video stream) |
| Long tasks end to end | Tasks of 13 and 18 minutes with 289 and 433 actions completed ([benchmarks](benchmarks.md)) | Same |
| Checks its own work | Fresh look at the screen after "done", fixes problems, up to 2 rounds | Same |
| Live translation and captions | "Standing jobs": translate, caption, take notes or fact-check everything it hears until told to stop | Built |
| Camera and the room | Opens Photo Booth when asked to look at you | Built |
| Teaching from a video | Watches a video (frames plus transcript), pauses at each step and points at it | Built |
| Prompting Claude, ChatGPT or Codex to build something, then checking it | Prompts AI apps, waits, opens and clicks what they built, sends follow-ups | Built |
| Resistant to prompt injection | Only you give orders; page text is ignored; it never types secrets because a page asked | Same, minus OpenAI's cloud safety model |
| Spoken replies | None, same as Skydive | Same |
| Fast: OpenAI says Skydive is 17× faster than its earlier computer-use feature | About 1.5 s per model decision with Muse Ember. Skydive works from live video with OpenAI's GPT-6 models, which aren't available to other apps | Differs (slower per step) |

## Platforms and price

| | FountainDive | OpenAI Skydive |
| --- | --- | --- |
| Platforms | macOS 14 or later; tested on Apple Silicon (Intel builds ship but are untested) | macOS 26 or later, Windows 10 2004 or later |
| Price | Free and open source; you pay OpenRouter per use | Needs a ChatGPT Pro or Business Premium plan (a promotion for other plans runs until 2 January 2027) |
| Models | Any OpenRouter model; tested defaults | OpenAI's GPT-6 family |
| Speech | whisper on your Mac | Audio is sent to OpenAI's model (not retained, per OpenAI) |
