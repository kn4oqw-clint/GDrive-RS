# AGENTS.md

Instructions for AI coding agents (and humans) working on this repository. Read this
file first; it is the single source of truth for how the project is built, tested
and changed. `CLAUDE.md` imports it.

## What this is

`rclone-gdrive-manager`: a Rust GTK4/libadwaita desktop app (Relm4) that manages
two-way Google Drive sync with `rclone bisync`, driven by systemd **user** units.
Key promise: per-file and per-folder exclusions, plus strict safety rails so bisync
cannot silently destroy data. The original product spec is
[docs/SPEC.md](docs/SPEC.md); [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) explains
how it is put together.

## Repository map

```
crates/core/   gdrive-sync-core: ALL logic, no GTK. Testable headless.
  src/config.rs    Job + GlobalSettings model, validation, config.toml I/O
  src/filters.rs   filter rules, filter-file rendering/parsing, rclone glob matcher
  src/rclone.rs    bisync argv builder (shared by units and in-app runs), process streaming
  src/units.rs     systemd unit rendering, quoting, systemctl control, show/list-timers parsing
  src/hooks.rs     pre-run / post-run / run hooks called by the units
  src/runlog.rs    log line parsing, run classification (Issue), dry-run plan parsing
  src/state.rs     per-job state JSON, pause/block marker files, flock helper
  src/status.rs    Watchdog: observations -> JobView + Alerts (pure logic)
  src/rc.rs        rclone RC API client and payload types
  src/watcher.rs   inotify watcher with debounce, FollowUpQueue
  src/remote.rs    listremotes, lsjson browsing, check files, OAuth flows
  src/sysinfo.rs   linger, autostart, tray/GNOME detection
  tests/           e2e with real rclone, mock RC server, systemd-analyze, live systemd (opt-in)
crates/app/    rclone-gdrive-manager binary: Relm4 UI, tray, notifications, `hook` CLI
  src/main.rs      CLI dispatch (hooks never initialize GTK)
  src/app.rs       main Component: state, message handling, dashboard rendering
  src/poll.rs      background observation gathering (systemctl, RC, state files)
  src/dialogs/     job editor, exclusions, dry-run review, log viewer, settings, remotes, about
  src/tray.rs      ksni StatusNotifierItem + generated status icons
packaging/     desktop file, icon, release build (Docker, Debian 12), installers
tools/ui-smoke/  AT-SPI driver for clicking through the real GUI
docs/          SPEC.md, ARCHITECTURE.md, TEST_PLAN.md
```

## Commands

```sh
sudo apt install rclone libgtk-4-dev libadwaita-1-dev build-essential pkg-config  # once
cargo build                                   # debug build
cargo test --workspace                        # must pass; needs rclone + systemd-analyze for some tests
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all --check

# Opt-in live test against the real systemd user manager (installs and removes a
# throwaway job under $XDG_RUNTIME_DIR/systemd/user):
cargo build -p rclone-gdrive-manager
RCGM_EXE=$PWD/target/debug/rclone-gdrive-manager \
  cargo test -p gdrive-sync-core --test systemd_live -- --ignored --nocapture

# GUI smoke test through accessibility (see tools/ui-smoke/README.md)
tools/ui-smoke/run.sh

# Release artifacts (.deb, tarball, AppImage) built in a Debian 12 container
packaging/build-release.sh
```

## Hard rules (do not break these)

1. **Safety flags on every bisync.** `--check-access`, `--check-filename`,
   `--max-delete` and `--filters-file` are added by `rclone::bisync_args` for every
   run kind. Never add a code path that runs bisync without going through it.
2. **Never `--resync` or `--force` without a reviewed dry run.** The UI flow is
   `dialogs/review.rs`: dry run, show the plan, enable confirm only on exit 0.
3. **Every bisync runs under `flock -n`** (`rclone::locked_bisync_argv`), so runs of
   one job never overlap. Exit code 75 means "locked, skipped", not failure.
4. **Blocking is the app's job.** rclone does not treat "too many deletes" as
   critical; `hooks::post_run` writes the `.blocked` marker for any issue where
   `Issue::blocks_automatic_runs()` is true. Filter changes also block (bisync needs
   a resync after any filter-file change).
5. **Units skip with `ExecCondition=`, not `ConditionPathExists=`.** A condition skip
   gives `OnUnitActiveSec` timers no activation to reschedule from, so the timer
   would never fire again. `ExecStopPost=` still runs on an ExecCondition skip with
   `SERVICE_RESULT=exec-condition`; the hook ignores it (`hooks::skipped_by_condition`).
6. **`gdrive-sync-core` stays GTK-free.** Put logic in core with tests; the app
   crate only renders and wires messages.
7. **GTK 4.8 / libadwaita 1.2 API floor** (relm4 feature `gnome_43`) so it builds
   on Debian 12. No `adw::Banner`, `adw::ToolbarView`, `adw::AboutDialog`,
   `adw::SwitchRow`/`SpinRow`, `gtk::FileDialog`, `ListBox::remove_all`. Use the
   helpers in `crates/app/src/ui.rs` instead.
8. **rclone tokens never leave rclone's config.** The app stores remote names only.
   The RC server binds 127.0.0.1 and `--rc-no-auth` is never passed.
9. **Never delete user files.** Deleting a job removes units, state and filters,
   never synced data.
10. **The local folder must be on a local disk.** `sysinfo::unsafe_local_folder`
    refuses rclone and other FUSE mounts (not `fuseblk`) at save time, before every
    run (the pre-run hook fails, which skips `ExecStart`), and at app startup.
    Syncing a drive against a mount of itself writes downloads back to the drive.
11. **Native Google Docs/Sheets/Slides are never synced** (`--drive-skip-gdocs` on
    every bisync, copy and listing). Their exports cannot be uploaded back safely.
12. **Newer wins before every `--resync`.** `rclone::newer_from_remote_argv` runs
    `copy --update` from the remote first, moving replaced local files to
    `<state>/backups/<job>/<time>/`, because 1.60's resync lets local overwrite remote.

## rclone 1.60 facts the code relies on (verified, see tests)

- bisync `--max-delete` is a **percentage**. Critical errors exit 2; "too many
  deletes" exits 1 and says "try again".
- Log lines come as `2026/12/14 09:41:32 ERROR : msg` (log file) or `<3>ERROR : msg`
  (journal). `runlog::parse_line` handles both.
- `--resync --dry-run` prints a phantom "Skipped delete" for files it would first
  download; `runlog::planned_changes` drops it. Resync never deletes.
- Listing file names join both full paths; very long paths fail ("file name too long").
- RC `core/stats` and `core/transferred` work without auth.
- Backend flags rename the remote: any `--drive-*` option set on the command line
  makes `gdrive{xxxxx}` (md5 of the sorted `key='value'` overrides), and bisync names
  its listings after it. `listings::adopt_newest` carries the prior listings over
  before every run, so a flag change does not abort as "cannot find prior listings".

When you change a parser, capture real rclone output (run bisync between two local
folders; see `crates/core/tests/e2e_bisync.rs` for the alias-remote trick) and add
it as a test fixture. Do not write fixtures from memory.

## How to make common changes

- **New job setting:** add the field to `config::Job` (with `#[serde(default)]`
  semantics via `Default`), validate in `Job::validate`, thread it into
  `rclone::bisync_args` if it is an rclone flag (and add it to `RESERVED_FLAGS` so
  users cannot pass it twice), add a row in `dialogs/job_editor.rs`, and test the
  argv in `rclone.rs` tests.
- **New failure classification:** add an `Issue` variant in `runlog.rs`, match it in
  `analyze_run` using real rclone text, decide `blocks_automatic_runs`, map it in
  `state::BlockReason::from_issue` if blocking, and handle it in `status.rs`.
- **Unit template change:** edit `units::render_service`/`render_timer`, update the
  exact-line test, and run `systemd_verify` plus the live test.
- **UI change:** keep logic in core; render from `JobView`. Verify with
  `tools/ui-smoke/run.sh` (it reads widget text through AT-SPI).

## Conventions

- Rust 2021, `cargo fmt`, clippy clean with `-D warnings`.
- Errors: `anyhow` with context in core; user-facing strings say what happened and
  what to do next.
- Comments explain why, not what. Match the density of the surrounding code.
- Prose in code, docs, commits and UI: no em dashes or en dashes; use commas,
  colons, parentheses or separate sentences.
- Commits: imperative subject line, body explaining why. No AI attribution trailers.
- Tests accompany every behavior change. Prefer real-rclone and real-systemd
  verification over mocks when behavior depends on those tools.
