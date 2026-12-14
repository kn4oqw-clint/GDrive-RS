# rclone Google Drive Sync (rclone-gdrive-manager)

A native GTK4 / libadwaita desktop app, written in Rust with Relm4, that manages
two-way synchronization between local folders and Google Drive using
`rclone bisync` and systemd user units.

The main improvement over the official Google Drive client: you can exclude
**individual files and folders anywhere in the tree** (and glob patterns), not just
whole top-level folders.

## Features

- **Guided Google Drive setup.** Creates or re-authorizes an rclone `drive` remote
  through rclone's own browser OAuth flow. Tokens stay in rclone's config; the app
  stores only the remote name.
- **Multiple sync jobs**, each a local folder paired with a Drive folder.
- **Per-file exclusions.** Browse the local folder (or the Drive folder), click
  "Exclude" on any file or folder, add patterns such as `*.tmp` or
  `**/node_modules/**`, reorder rules, edit them as text, and preview the generated
  rclone filter file. Exclude-style and include-style modes are supported.
- **Two triggers.** A systemd user timer per job, plus an in-app file watcher with
  debounce (default 8 s) that ignores excluded paths and queues at most one
  follow-up run when a sync is already in progress.
- **Safety first.**
  - Every run uses `--check-access` and `--max-delete`.
  - A new job only starts after you review a dry-run `--resync` and confirm it.
  - Critical errors stop automatic runs until you review them.
- **Live status.** Each running job serves rclone's RC API on 127.0.0.1. The
  dashboard shows the files transferring right now (progress, speed, ETA), files
  completed in this run, and the run history.
- **Watchdog.** Detects repeated failures, overdue syncs, stalled transfers (no
  progress for 30 min by default), offline and expired-authorization states. It
  sends desktop notifications and offers "Restart" and "View Log".
- **System tray** with a status-colored icon (green idle, blue syncing, red error,
  grey paused) and Open / Pause All / Resume All / Quit.
- **Full log viewer** for the rclone log file or the systemd journal, with
  severity filter, search and error highlighting.

## Download and install

Prebuilt x86_64 files are on the
[Releases page](https://github.com/kn4oqw-clint/GDrive-RS/releases). All of them need
`rclone` (Debian/Ubuntu: `sudo apt install rclone`).

- **Debian 12/13 and derivatives (.deb):**
  `sudo apt install ./rclone-gdrive-manager_<version>-1_amd64.deb`
- **AppImage (bundles GTK4 and libadwaita, any recent distribution):**
  `chmod +x rclone-gdrive-manager-<version>-x86_64.AppImage` and run it. Keep the
  file where it is after creating jobs: the generated systemd units call it. Needs
  FUSE 2 (`libfuse2`).
- **Tarball (per-user install, needs GTK 4.8+ and libadwaita 1.2+):** extract it and
  run `./install.sh`, which installs to `~/.local/bin` with a menu entry.

`SHA256SUMS` lists checksums for every file.

## Requirements

Debian 13 (trixie) is the tested platform. The UI sticks to GTK 4.8 and
libadwaita 1.2 APIs so it can also build on Debian 12 (bookworm); that has not been
tested yet (see "Untested on Debian 12" below).

```sh
sudo apt install rclone libgtk-4-dev libadwaita-1-dev build-essential pkg-config
```

A Rust toolchain from [rustup](https://rustup.rs) (Rust 1.85 or newer). Debian's
packaged `rustc` is too old on Debian 12.

Runtime: `rclone` 1.58 or newer (Debian ships 1.60.1, which works), `systemd`,
and `util-linux` (`flock`). No AppIndicator library is needed (see "System tray").

## Build and install

```sh
cargo build --release
./scripts/install-local.sh        # installs to ~/.local/bin plus menu entry and icon
```

A Debian package can be built with [cargo-deb](https://github.com/kornelski/cargo-deb):

```sh
cargo install cargo-deb
cargo deb -p rclone-gdrive-manager   # target/debian/rclone-gdrive-manager_*.deb
```

The package depends on `rclone (>= 1.58)`, `util-linux` and `systemd`, and
recommends `gnome-shell-extension-appindicator`.

## Using it

1. **Add a remote.** Open the menu, then *Google Drive Remotes...*, choose a name,
   and click *Authorize in Browser*.
2. **Add a sync job.** Pick the local folder, the remote and the folder on Drive,
   the timer interval, and whether to watch for local changes.
3. **Review the initial sync.** The app creates the `RCLONE_TEST` check file on
   both sides, runs `bisync --resync --dry-run`, and lists every planned upload and
   download. Nothing runs until you click *Run Re-baseline*.
4. **Exclude things.** Open *Exclusions...*, browse, click *Exclude* on files or
   folders, or add patterns. Saving changed rules requires a reviewed re-baseline,
   because rclone bisync refuses to run after a filter change until `--resync`.
   Excluding something does not delete it anywhere; it simply stops syncing.
5. **Optional:** in *Preferences*, enable *Start the app at login* (needed for the
   file watcher) and *lingering* (timers run at boot without logging in).

## How it works

```
 GUI (Relm4)                     systemd --user
 ----------                      ---------------
 config.toml  --generates-->     rclone-gdrive-<job>.timer   (OnUnitActiveSec=N min)
 filter files                    rclone-gdrive-<job>.service (Type=oneshot)
 file watcher --systemctl start->    ExecCondition  skip if paused/blocked
 poller <-- systemctl show          ExecStartPre   <app> hook pre-run
        <-- RC core/stats            ExecStart      flock -n <lock> rclone bisync ...
        <-- job state JSON          ExecStopPost   <app> hook post-run
                                 rclone-gdrive-<job>-manual.service (systemd-run)
                                     resync / forced runs; survives closing the app
```

- **One binary.** `rclone-gdrive-manager` is the GUI and also the `hook`
  subcommands the units call. Hooks never touch GTK, so they work headless (for
  example at boot with lingering).
- **The post-run hook** classifies the run from its log and records it in
  `~/.local/state/rclone-gdrive-manager/jobs/<job>.json`. On a critical error it
  writes `<job>.blocked`; the unit's `ExecCondition=` then skips further automatic
  runs, even when the GUI is not running.
- **Every bisync of a job runs under `flock -n`**, whoever starts it (timer,
  watcher, "Sync Now", resync, or the app's own dry runs), so two runs of one job
  can never overlap.
- **Monitoring.** Each job's rclone gets `--rc --rc-addr=127.0.0.1:<base+slot>`.
  Only the unauthenticated read-only endpoints (`core/stats`, `core/transferred`)
  are polled. `--rc-no-auth` is never passed, so rclone keeps its config endpoints
  locked. When RC is unavailable, the dashboard falls back to the newest log lines.

### Example generated service

```ini
[Unit]
Description=rclone bisync job Documents
After=network-online.target
Wants=network-online.target
StartLimitIntervalSec=1h
StartLimitBurst=4

[Service]
Type=oneshot
ExecCondition=/bin/sh -c "for m in \"$$@\"; do ...; done" sh <state>/jobs/docs.paused <state>/jobs/docs.blocked
ExecStartPre=-/usr/bin/rclone-gdrive-manager hook pre-run docs sync
ExecStart=/usr/bin/flock -n -E 75 <state>/locks/docs.lock /usr/bin/rclone bisync /home/me/Documents gdrive:Documents --check-access --check-filename=RCLONE_TEST --max-delete=50 --filters-file=<config>/filters/docs.filter --log-level=INFO --log-file=<state>/logs/docs.log --rc --rc-addr=127.0.0.1:5590
ExecStopPost=-/usr/bin/rclone-gdrive-manager hook post-run docs sync
Environment=RCLONE_GDRIVE_MANAGER_CONFIG_ROOT=/home/me/.config RCLONE_GDRIVE_MANAGER_STATE_ROOT=/home/me/.local/state
SuccessExitStatus=75
Restart=on-failure
RestartSec=2min
RestartPreventExitStatus=2 75
TimeoutStartSec=infinity
Nice=10
IOSchedulingClass=best-effort
IOSchedulingPriority=7
StandardOutput=journal
StandardError=journal

[Install]
WantedBy=default.target
```

## Safety model

| Situation | What happens | How to recover |
|---|---|---|
| New job | Blocked until the reviewed initial `--resync` succeeds | *Review and Re-baseline...* |
| Filter rules changed | Blocked (bisync requires `--resync`) | Review the dry run, confirm the re-baseline |
| Too many deletes (`--max-delete`) | Blocked. rclone itself would just retry and fail forever | *Review Deletions...* shows a `--force --dry-run`; confirm to force |
| Access check failed (`RCLONE_TEST` missing) | Blocked | Fix the path or mount, then re-baseline |
| Other critical bisync error | Blocked | Re-baseline after reviewing |
| Offline / network errors | Not blocked: retried by `Restart=on-failure` and the timer | Automatic |
| Expired Google token | Status "Authorization expired" plus a notification | *Re-authorize...* |
| Paused | `ExecCondition` skips runs; the timer keeps its schedule | *Resume* |
| Local folder is an rclone or other FUSE mount | Refused when saving the job, before every run, and at startup | *Edit Job...* and choose a folder on a local disk |

`--max-delete` in bisync is a **percentage** of the files on either side (default
50%). A re-baseline never deletes: files on only one side are copied to the other,
and where both differ the **newer** copy wins. Files newer on Drive are downloaded
first and the older local copy is moved to
`~/.local/state/rclone-gdrive-manager/backups/<job>/<date-time>/`; then rclone's
`--resync` (where local wins) runs on the result.

## File locations

| What | Where |
|---|---|
| App config (jobs, settings) | `~/.config/rclone-gdrive-manager/config.toml` |
| Filter files | `~/.config/rclone-gdrive-manager/filters/<job>.filter` |
| Units | `~/.config/systemd/user/rclone-gdrive-<job>.{service,timer}` |
| Job state, pause/block markers | `~/.local/state/rclone-gdrive-manager/jobs/` |
| rclone logs (rotated at 8 MiB) | `~/.local/state/rclone-gdrive-manager/logs/<job>.log` |
| Login autostart | `~/.config/autostart/family.thechance.RcloneGDriveManager.desktop` |
| rclone tokens | rclone's own config (`rclone config file`), never copied |

## System tray

The tray uses the StatusNotifierItem D-Bus protocol (the `ksni` crate). The spec
allowed either backend; the `tray-icon` crate's Linux backend draws through GTK3,
which cannot be loaded into a GTK4 process. KDE Plasma, Xfce, Cinnamon, MATE and
Budgie show it natively.

**GNOME Shell has no tray by default.** Install and enable the AppIndicator
extension:

```sh
sudo apt install gnome-shell-extension-appindicator
gnome-extensions enable ubuntu-appindicators@ubuntu.com   # then log out and back in
```

Without a tray the app shows a banner, and closing the window quits it, which also
stops file watching. Timers keep running regardless.

## Limitations and notes

- **Native Google Docs, Sheets and Slides are not synced.** They stay in Drive
  (open them in the browser). bisync cannot sync them, and uploading their Office
  exports back over them fails or loses Docs-only content.
- **Never point a job at a mounted drive** (for example an `rclone mount` of the
  same remote). The app refuses FUSE mounts; use a folder on a local disk.
- **bisync is marked experimental in rclone 1.60.** The app adds its own guard
  rails, but keep backups of anything important.
- **The file watcher runs inside the app.** Enable *Start the app at login* to keep
  it running. Timers do not need the app.
- **Very long paths:** rclone 1.60 names its bisync listing files after both full
  paths joined together, so very long local and remote paths can fail with "file
  name too long". Shorter paths, or a newer rclone, avoid it.
- **Sync-triggered follow-up run:** a sync that downloads files changes the local
  folder, so the watcher triggers one more (no-op) sync afterwards. It converges
  immediately.
- **`network-online.target` has no effect for user units** (it is a system unit).
  It is kept because the spec requires it; offline runs fail, are classified as
  "Offline", and are retried.
- **`Persistent=true`** only affects `OnCalendar=` timers; it is kept because the
  spec requires it and is harmless.
- **Encrypted rclone.conf:** set a *password command* in Preferences, or
  unattended runs cannot decrypt the config.
- **Untested on Debian 12:** the code avoids newer GTK/libadwaita APIs, but it has
  only been built and tested on Debian 13. `systemctl list-timers --output=json`
  may be missing on older systemd; the dashboard then shows the next run as "Not
  scheduled".

## Development

```sh
cargo test --workspace                    # unit and integration tests (no systemd changes)
cargo clippy --workspace --all-targets

# Opt-in: drives the real systemd user manager with a throwaway job in
# $XDG_RUNTIME_DIR/systemd/user, then removes it.
cargo build -p rclone-gdrive-manager
RCGM_EXE=$PWD/target/debug/rclone-gdrive-manager \
  cargo test -p gdrive-sync-core --test systemd_live -- --ignored --nocapture
```

Workspace layout:

- `crates/core` (`gdrive-sync-core`): everything testable without a display:
  config, filters (render, parse, rclone-compatible matcher), rclone command
  building, systemd unit rendering and control, run-log classification, RC client,
  file watcher, watchdog/status model, hooks.
- `crates/app` (`rclone-gdrive-manager`): the Relm4 main window, dialogs, tray,
  notifications and the `hook` CLI.

See [docs/TEST_PLAN.md](docs/TEST_PLAN.md) for the automated test inventory and the
manual test plan.

## License

MIT
