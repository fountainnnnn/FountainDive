# Good first issues

Small tasks that are easy to review and do not need deep knowledge of the engine. Each one points at files in the repository. If you want one, comment on the matching issue (or open one that links to this page) so two people do not do the same work. Read [CONTRIBUTING.md](../CONTRIBUTING.md) for setup and what we expect in a pull request.

Line numbers drift, so search for the quoted text instead of trusting them.

## 1. Make `dive` fail clearly when the app is not running

**File:** `macos/dive`

`dive` writes your text straight to `~/.config/fountaindive/run/commands.fifo`. If the app is not running, there is nothing reading that file. Depending on whether the FIFO exists, the command either blocks forever or writes into a plain file that nobody reads, and the user sees no message.

Check that the path exists and is a FIFO (`[ -p ... ]`), print a one-line explanation if not ("FountainDive is not running. Open it from ~/Applications."), and exit non-zero. Also make `dive` with no arguments print a usage line. Test it with the app closed and with the app open.

## 2. Recognise more secret formats in `looks_secret`

**Files:** `src/config/mod.rs` (`looks_secret`), tests in `tests/memory_suite.rs` and `tests/config_v04_suite.rs`

The function that stops secrets from being stored in config or memory checks for a short list of prefixes (`sk-`, `sk_live_`, `sk_test_`, `ghp_`, `github_pat_`, `xoxb-`, `aiza`, `eyj`) and the word `bearer`. Add other common prefixes, for example GitLab `glpat-`, Slack `xoxp-` and `xoxa-`, and AWS access key IDs starting with `AKIA`. Add tests that show each new prefix is rejected and that ordinary words and file names that look similar are not. Be careful with short prefixes that could match normal text.

## 3. Document the status messages in the troubleshooting table

**Files:** `docs/getting-started.md` (Troubleshooting), message text in `src/ui_copy.rs`

The pill can show "Can't hear · mic", "Speech engine failed", "Muted" and "Hearing you", but the troubleshooting table in the getting-started guide does not explain them. Add rows that say what each message means and what to check (Microphone permission, whether `whisper-server` is running on port 8178, the log line "whisper-server or its model is missing", and "go to sleep" muting). Confirm each meaning by reading where the message is raised in the source, and run the app to see it where you can.

## 4. Report an Intel Mac run

**Files:** `docs/macos.md` ("Verified on Apple Silicon"), `docs/known-limitations.md`

Release builds are universal, but the recorded results come from an Apple M-series Mac. If you have an Intel Mac on macOS 14 or later, install the DMG (or run `./macos/install.sh`), then `cargo test --locked`, then a few tasks from the live suite in [skydive-comparison.md](skydive-comparison.md), and file a benchmark submission. For a documentation pull request, add a short "Verified on Intel" section to `docs/macos.md` with your macOS version, chip, build time and results, and update the Intel entry in `docs/known-limitations.md`.

## 5. Review one locale's wording

**File:** `src/i18n/catalog.rs`

The interface text is available in English, Simplified Chinese, Japanese, Korean, Spanish and Brazilian Portuguese. If you are a native or fluent speaker, read the entries for your language (for example the status, button and confirmation texts) and fix anything that is unnatural, wrong, or too long for the pill. Check the result on screen with `--locale` if the text is shown there. List the changes in the pull request with a short reason for each, so that reviewers who do not read the language can follow.

## 6. Fill in the missing action count for test T10

**File:** `docs/skydive-comparison.md` (live task suite table, row T10)

The freehand smiley test (T10) has no entry in the Actions column. If you can run the task ("draw a freehand smiley", where the agent finds Freeform has no pen and uses Excalidraw), count the actions from `~/Library/Logs/FountainDive.log` and propose the number with your model, macOS version and chip. State how you counted. Please do not guess a number.
