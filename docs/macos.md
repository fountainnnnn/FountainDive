# macOS Setup and Display Capture

How FountainDive captures the screen, handles permissions and listens on macOS. To install, see [getting-started.md](getting-started.md).

## First launch and permissions

- **Screen Recording and Accessibility**: macOS prompts separately for Screen Recording (display capture) and Accessibility (pointer and keyboard control). After enabling FountainDive in System Settings -> Privacy & Security, quit and reopen your terminal or coding agent host so the updated permissions apply.
- **Notch, safe-area HUD, and menu bar tray**: FountainDive reads `NSScreen.safeAreaInsets` and AppKit `visibleFrame` automatically to keep the pill, popover, and bottom-right companion inside the usable display area. You can add extra top padding with `--hud-top-offset <PX>`. Left-clicking the monochrome template `NSStatusBar` icon opens Quick Controls; right-clicking opens the native menu.
- **Headless runs (`--headless`)**: `fountaindive run --headless`, `fountaindive mcp --headless`, and `fountaindive mcp --print-config` skip AppKit initialization when you do not need the floating HUD.

## Display capture (`ScreenCaptureKit` and Quartz fallback)

- FountainDive uses `ScreenCaptureKit` (`SCScreenshotManager`) on macOS 14 and later with verified HUD window exclusion, and fall back to Quartz on older macOS releases.
- Build from source with the macOS 14 SDK or newer. The Objective-C bridge (`build.rs`) defaults to an `11.0` deployment target, matching the release workflow.
- If you override `MACOSX_DEPLOYMENT_TARGET`, keep it below `14.0` to retain the runtime Quartz fallback on older systems.

After each action FountainDive waits for the screen to change and then hold still before it takes the screenshot the model sees, and it tells the model whether anything changed. Changes that stay inside a display's menu bar strip (the top 38 points) are left out of that judgement, because menu bar extras such as clocks and CPU or network meters redraw on their own every second or so. The wait lasts at most 1.5 s; when, after the action's effect appeared, the only thing still changing is a small animation repeating in one place (a spinner, a fading hint, at most a tenth of the screen), it lasts at most 0.9 s, and the result still says the screen was changing. A `wait` step of 1 s or more ends early once the screen has changed (since the screenshot the model last saw) and then shown no change for 0.5 s over two looks; a screen that does not change gets the whole wait.

## Speech while other apps play sound

With a wake word configured, FountainDive checks whether another app is playing sound (CoreAudio process objects, macOS 14.2 or later; polled four times a second off the control loop). While one is, and for two seconds after it stops, speech without the wake word is presumed to be that audio and starts nothing; "stop" still stops a running task. On older macOS this check reports nothing and speech is handled as before. For automated spoken tests only, `FOUNTAINDIVE_MEDIA_GATE=off` turns this presumption off (see [configuration.md](configuration.md#testing-switches)). Separately, a turn started or steered by speech without the wake word always asks before sending, including prompts to AI assistants.

Without the wake word, speech goes through a fast request check that asks whether the words were said to the assistant. After two utterances within 40 s that were not for Dive, the room counts as in conversation: the check's bar rises, and what still reaches the model is labelled as heard during a conversation. Saying "Hey Dive", typing a command, or 40 quiet seconds end that; right after a task you asked for, follow-ups count as yours. The model is told to act only on words that make sense as an instruction to a computer assistant and never to open mail, messages or files because of an overheard sentence.

While a task you asked for is running, speech without the wake word also has to be about that task to reach the model: a change, correction, addition, pause, stop or question about it. The same check is asked a second question, in parallel, with the task and the last few exchanges; when that question gets no answer, words that open like a correction ("no", "actually", "instead" and similar) or a clearly scored request still pass. Talk in the room, a TV or a video that only sounds like an instruction is left out, and the step in flight carries on either way. "Stop", "wait", "pause", "hold on" and "cancel" said on their own always work, and with the check off or unreachable speech still goes through with the cautious label.

When the window in front has a password field, or belongs to a system authentication or permission prompt (SecurityAgent, UserNotificationCenter and similar), every step that acts on the desktop is refused on a turn started by speech without the wake word, and waits for your Confirm click otherwise. That covers clicks, keys, typing, drags, scrolling, element actions, each step of an action block, pastes, shell commands and AppleScript; only reading the screen or a page, watching a video, and opening or raising another app or a URL (which move focus away without answering the dialog) are exempt. The window in front is read again (accessibility, within 400 ms) just before each step, so a dialog that appeared after the model's screenshot is caught. If that read does not finish in time, a turn without the wake word is treated as facing such a dialog; a turn you started uses what the screenshot showed.

A "Hey X, …" whose name was probably misheard, heard while other apps play sound, reaches the model only with the cautious label, and from then on every step that acts on the desktop in that turn asks first (opening apps and pages, clicks, keys, typing, action-block steps, shell commands and AppleScript), including in a task you had started yourself. Looking and answering stay free. Its words never release a request Dive had started on a partial transcript, and while media plays its partials start none.

## Numbered elements (accessibility)

With Accessibility allowed, each screenshot the model gets comes with a numbered list of the controls in the app in front: its focused window, plus any open menu, sheet, popover or dialog, which are listed first. A line reads like `#12 button "Send" (0.82,0.91)`: role, label, value where useful, centre as fractions of the screen, and state (disabled, focused). The model can then use the `element` tool (`press`, `double_click`, `right_click`, `focus`, `set_value`) by number instead of guessing coordinates.

- The list is built off the control loop within 150 ms and at most 150 controls, skipping anything scrolled out of view; a hung app returns what was read so far. Password fields are listed without their value and never written.
- Only the latest list stays in the conversation. An unchanged list is not sent again, and an app that exposes fewer than three controls (canvas apps, games) gets one line saying to use coordinates.
- A number is read in the list that came with the screenshot the model was looking at when it chose it, not in whatever list is newest. If a newer list (for example after an earlier step in the same reply) shows a different control under that number, or the screenshot is no longer known, nothing happens and the model is told to look again.
- Before acting, the element is read again. If it is gone, renamed, has moved, or its app or window is no longer in front, nothing happens and the model gets a new screenshot and list.
- `press` uses the element's own action (AXPress) and falls back to a real click at its centre; `double_click` clicks twice; `right_click` opens its menu (AXShowMenu) or right-clicks. `focus` sets keyboard focus (AXFocused); if the element cannot take it, only a text field, text area, search field, combo box or date field is clicked instead, and anything else is refused without a click. `set_value` works only on those text-entry controls: it writes the value and falls back to focusing the field and typing.
- Every verb that can click or activate an element (`press`, `double_click`, `right_click`, `focus`) is gated exactly like a click on a control with that label: "Send", "Delete" and the like ask first, including inside an `action_block`, and the send check judges them like clicks. Text from `set_value` is judged like typed text, so a newline in it asks like pressing Return.
- `FOUNTAINDIVE_ELEMENTS=off` turns the lists off, for comparing runs.

## Scripting other apps (Automation permission)

macOS asks the user the first time an app sends Apple events to another app ("FountainDive wants to control Notes"). FountainDive never lets that prompt appear in the middle of a task. Before an `applescript` step, or a `run_shell` step that runs `osascript`, it reads the app names the script addresses (`tell application "…"`, `tell app "…"`, `application id "…"`) and asks macOS whether it may control each one with `AEDeterminePermissionToAutomateTarget` and `askUserIfNeeded` set to false, which answers without showing anything. An app that is not running is started in the background first, because the check needs it running and the script would start it anyway. If an app is not allowed yet, was refused, or is not found in the Applications folders (where AppleScript would show a "Where is …?" chooser), the script does not run, and the model is told to do the step in the app's window or to tell the user once that it needs the permission (System Settings > Privacy & Security > Automation).

## Shell commands that replace files

Deleting asks the user first, and so does a shell command that would replace data that already exists: `mv` or `cp` onto an existing file or into a folder that already holds a file of that name (unless `-n`), output redirection with `>`, `>|`, `2>` or `&>` onto an existing non-empty file, `tee` without `-a`, and `dd of=`. The destination is looked at on disk just before the command runs, so writing a new file, renaming to a free name, appending with `>>`, overwriting an empty file, and replacing a file made since the current task began go ahead without asking. Symlinks are followed and paths are resolved to the real file first, so a link or `..` cannot hide what would be replaced; only real character and block devices (such as `/dev/null`) are exempt. For `mv` and `cp` the last of `-f`, `-i` and `-n` counts, and `>& file` and `&> file` count as redirection. When the destination cannot be worked out from the command text (a glob, a variable other than `$HOME`, command substitution, `~user`, `xargs`, `find -exec`, `-t`, or commands run through another shell, `eval`, `source` or `.`), it asks. The body of a here-document is input text, not commands, so it is skipped; a shell fed a here-document still asks. Other programs that write files (`sed -i`, Python or Perl scripts, `rsync`, `ln -f`, `ditto`, archive tools) and shell run from inside AppleScript are not covered.

## Freehand drawing

For freehand drawing the model has `draw_strokes`: it selects the app's pen, brush or sketch tool, then sends the whole figure as strokes of screen points. Each stroke presses the left button at its first point, glides through the rest and releases at the last; the button is let go if a stroke is stopped part way. Each stroke is a click for every check: the send check is told each press and release point; a stroke that presses or lets go on a control whose label would ask as a click (Send, Delete), in the element list that went with the screenshot or in a fresh read, asks the same; password, sign-in and permission dialogs and the media-wake rule hold it back; exact repeats are caught. A stroke that does not move (fewer than two distinct points, or under 1% of the screen of travel) is refused with a pointer to `click`. One step holds at most 40 strokes, 200 points per stroke and 400 in all, within the screen, and is refused before the button goes down if it could not finish before the step deadline. Strokes are not an `action_block` step, but a straight `drag` is: shapes can be placed or joined several at a time, and each drag is gated like a lone drag.

## Verified on Apple Silicon

Tested on bare-metal Apple M4 (`macOS 27.3`, 4K `3840x2160` 2x Retina, `1920x1080` pt):
- `250/250` core/native tests and `113/113` post-fix cross-platform suite green (including Unix IPC `SUN_LEN` fallback for long `$HOME` paths and scoped symlink checks for `/var -> /private/var`).
- Hardware-event relinquishment measured `5.57–10.63 ms p50` across drag, modifier, wait, confirm, and motor cases (`n = 10` each).
- Calm `300 ms` pre-click guard allows `2 px` drift and cancels cleanly at `3 px` user pointer movement.

## Multi-display opt-in verification

With two extended displays connected and Screen Recording permission granted, leave a visible window on screen and run the live opt-in tests from the repository root:

```sh
cargo test --locked --lib screen_capture_kit_ -- --ignored --test-threads=1
```

If a display disappears mid-run or `ScreenCaptureKit` cannot identify every requested HUD window, capture fails explicitly instead of returning stale coordinates or capturing the visible HUD. Pass `monitor_id` in `desktop_observe` to target a single display.

Multi-monitor notch layouts and non-standard Dock positions can still have edge cases; please report anything unexpected with `fountaindive doctor --json`.
