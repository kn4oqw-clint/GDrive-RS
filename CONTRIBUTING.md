# Contributing

Thanks for helping. Bug reports, fixes, features and documentation are all welcome,
including contributions written with AI coding assistants.

## Getting started

1. Install dependencies (Debian/Ubuntu):
   `sudo apt install rclone libgtk-4-dev libadwaita-1-dev build-essential pkg-config`
   and a Rust toolchain from [rustup](https://rustup.rs).
2. `cargo build && cargo test --workspace`
3. Read [AGENTS.md](AGENTS.md). It lists the commands, the repository map, the hard
   safety rules, and recipes for common changes. It is written for AI agents but is
   the best orientation for people too.

## Pull requests

- Keep each PR focused on one change. Explain why in the description.
- `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`
  and `cargo test --workspace` must pass (CI runs them).
- Add or update tests for every behavior change. Parser changes need fixtures
  captured from real rclone output, not written from memory.
- If you touch unit templates or hooks, run the opt-in live systemd test
  (see AGENTS.md) and say in the PR that you did.
- UI changes: describe what you clicked through, or run `tools/ui-smoke/run.sh`.

## Using AI assistants

You are welcome to use them. Point your agent at `AGENTS.md` (Claude Code reads it
through `CLAUDE.md`). You remain responsible for the change: read the diff, run the
tests, and make sure the safety rules in AGENTS.md still hold. Please do not add AI
attribution trailers to commits.

## Style

- Rust 2021, rustfmt defaults, clippy clean.
- Logic belongs in `crates/core` (GTK-free, tested); `crates/app` renders and wires.
- Stay within GTK 4.8 / libadwaita 1.2 APIs so Debian 12 keeps building.
- Prose (comments, docs, UI strings, commit messages) avoids em dashes and en dashes.

## Reporting bugs

Open an issue with the app version (`rclone-gdrive-manager --version`), `rclone
version`, your distribution and desktop, what you did, and what happened. The *View
Log* window and `journalctl --user -u 'rclone-gdrive-*'` usually show the cause;
remove anything private before pasting.

Security issues: see [SECURITY.md](SECURITY.md).
