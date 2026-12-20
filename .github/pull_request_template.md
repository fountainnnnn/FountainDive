## What this changes

<!-- One or two sentences. Link the issue if there is one: Fixes #123 -->

## Why

<!-- The problem this solves. -->

## How you tested it

- macOS version and chip:
- Commands run (for example `cargo build --release --locked`, `cargo test --locked`):
- Anything you checked by hand on a real screen:

## Checklist

- [ ] The change is small and focused on one thing.
- [ ] `cargo build --release --locked` and `cargo test --locked` pass.
- [ ] `cargo fmt` and `cargo clippy --locked` report nothing in the lines I changed.
- [ ] I added or updated tests, or I explained above why that is not practical.
- [ ] I updated the docs, README or `fountaindive.example.toml` where they mention this behaviour.
- [ ] User-visible text is added for all six locales in `src/i18n/catalog.rs` (or this does not apply).
- [ ] This does not weaken the confirmation card, takeover pause, stop controls or the rule that page text cannot give orders (or I explained the change above).
- [ ] No secrets, logs with private screen content, or personal data are included.
- [ ] I agree that my contribution is licensed under the MIT licence of this project.

## Notes for the reviewer

<!-- Risks, follow-ups, parts you are unsure about. -->
