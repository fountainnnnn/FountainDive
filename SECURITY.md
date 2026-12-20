# Security policy

FountainDive can see your screen, move the pointer, type, and hear you. A flaw in it can matter more than one in an ordinary app, so we want to hear about security problems and fix them quickly.

## Supported versions

Security fixes go into the latest release and the `main` branch. Older releases do not get backports. If you are on an older version, update first and check whether the problem is still there.

## Reporting a vulnerability

Please report privately through GitHub:

1. Open the [Security tab](https://github.com/fountainnnnn/FountainDive/security) of the repository.
2. Choose **Report a vulnerability**.
3. Describe the problem, how to reproduce it, and what you think the impact is.

Do not open a public issue or discussion for a vulnerability, and do not post exploit details publicly before a fix is out.

Useful things to include: the FountainDive version or commit, your macOS version and chip, the model in use, the exact steps or prompt, and what happened on screen. Remove your OpenRouter key and anything private from logs and screenshots before you attach them.

This is a volunteer project. We will acknowledge a report as soon as we can, tell you whether we consider it a vulnerability, and keep you updated until it is fixed. We cannot promise a fixed response time. We are happy to credit you in the release notes if you want that.

## What is in scope

- **Prompt injection through screen content.** Text on a web page, in a document, an email, a file name or an image that makes FountainDive do something you did not ask for. Only the person at the keyboard and microphone should be able to give orders.
- **Confirmation bypass.** Any way to send a message, submit a form, or permanently delete something without the confirmation card, including tricking the send check, or making a confirmation appear to be approved by synthetic input or by an external MCP caller.
- **Takeover and stop failures.** The pointer or keyboard keeps being driven after the user moves the mouse, presses a key, presses Esc twice, or clicks Stop.
- **Credential handling.** The OpenRouter key is stored at `~/.config/fountaindive/env` and is meant to be readable only by you (mode `0600`). Reports about the key leaking into logs, process lists, the on-screen text, the model prompts, the memory file or any other file are in scope. So is the model typing a secret because screen content asked it to.
- **The local control surface.**
  - the MCP server started by `fountaindive mcp` and the entries written by `fountaindive connect`;
  - the local IPC socket and lock file used by the resident daemon;
  - the typed-command FIFO at `~/.config/fountaindive/run/commands.fifo`, which the `dive` command writes to;
  - the local whisper server on `127.0.0.1:8178` that the launcher starts.
  
  Anything that lets another user, another machine, or a web page reach these, or lets a less-trusted local program get more control than it should, is in scope.
- **The installers, build and launcher.** `install.sh`, `macos/install.sh`, `macos/build-app.sh` and `macos/launch.sh`, for example unsafe temporary files, unchecked downloads, or command injection.

## What is out of scope

- A model making a wrong decision with no injection and no safety check involved. Please report that as a normal bug.
- Problems that need an attacker who already runs code as you on your Mac. Such a program can already read your files and control your screen. Reports that show FountainDive widening what such a program can do are still welcome.
- Findings in OpenRouter, the model providers, whisper.cpp, Homebrew or macOS itself. Report those to their owners.
- The app being signed ad hoc and not notarised. This is a known limitation, documented in the README.
- Denial of service by a user who already controls the session.

## Things to know about the design

- **Screen contents leave your Mac.** At each step the brain model receives a screenshot and your request, through OpenRouter. The send check model also receives a screenshot before submit-type actions. Speech recognition is local, so your voice does not leave the machine. Do not use FountainDive with content you cannot send to those providers.
- **Prompt-injection resistance is a mitigation.** FountainDive tells the model that only the user gives orders and that page text is data. It asks before sending or permanently deleting. It pauses when you touch the mouse or keyboard. These steps reduce the risk. They do not remove it. A model can be fooled, and a confirmation card can be approved too quickly. We cannot guarantee that a hostile page will never cause an unwanted action. Do not leave FountainDive running unattended on sensitive accounts, and watch what it does when it works on content from untrusted sources.
- **No safety model of our own.** The send check is a general vision model with a narrow prompt. It is not a trained classifier.
- **Permissions are broad.** Screen Recording and Accessibility give an app a lot of reach. Grant them only to a build you trust. Release DMGs are built by GitHub Actions from the tagged commit and listed with SHA-256 checksums; you can also build from source at a commit you have read.

## Disclosure

After a fix is released we publish a GitHub security advisory that describes the problem, the affected versions and the fix, and credits the reporter if they agree.
