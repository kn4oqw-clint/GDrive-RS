# Test plan

## Automated tests

Run with `cargo test --workspace`. None of them change the user's systemd setup.

| Area | Where | What it checks |
|---|---|---|
| Filter generation | `core/src/filters.rs` | Rendering in both modes, check file always first, escaping of literal paths, text round trip, parse errors with line numbers |
| Filter matching | `core/src/filters.rs` | Anchored vs floating patterns, `*`/`**`/`?`/`[]`/`{}`, folder rules, include mode, excluded ancestors |
| Unit rendering | `core/src/units.rs` | Exact `ExecStart=` line, quoting (`%`, `$`, spaces, quotes), `ExecCondition`, hooks, restart policy, timer contents |
| Unit validity | `core/tests/systemd_verify.rs` | `systemd-analyze verify` reports nothing for generated units |
| rclone args | `core/src/rclone.rs` | Safety flags on every run kind, RC and log options, `flock` wrapper, version parsing |
| RC parsing | `core/src/rc.rs` | Real `core/stats` / `core/transferred` payloads captured from rclone 1.60.1 |
| RC to UI state | `core/tests/rc_mock.rs` | A mock RC HTTP server feeds stats through the watchdog into the dashboard view (headline, detail, live transfers, overall tray status) |
| Log classification | `core/src/runlog.rs` | Real 1.60.1 messages: too many deletes, access check, filters changed, offline, auth expired, success; both log line formats; dry-run plan parsing, including resync direction and the phantom-delete artifact |
| State and markers | `core/src/state.rs` | History bounds, baseline tracking, block/pause markers, `flock` exclusivity |
| Hooks | `core/src/hooks.rs` | Blocking on critical issues, lock-conflict skips, dry runs never block, `ExecCondition` skips are ignored |
| Watcher | `core/src/watcher.rs` | Debounce fires once per burst, excluded folders get no inotify watch, new folders are picked up, single follow-up queue |
| Watchdog | `core/src/status.rs` | Status priorities, prolonged-failure and auth alerts once per episode, recovery, stall detection, overdue detection |
| End to end | `core/tests/e2e_bisync.rs` | Real rclone with a local alias remote: check files, reviewed resync, sync, max-delete block, forced recovery, filters-changed block, access-check block |
| Live systemd (opt-in) | `core/tests/systemd_live.rs` | Real user manager: blocked start skipped without failing, timer stays scheduled, transient resync via `systemd-run`, service run recorded by hooks, live RC transfer seen, pause skip |
| Tray icon | `app/src/tray.rs` | ARGB layout and status colors |

## Manual test plan

Use a scratch Google Drive folder. Each step lists the expected result.

### 1. First-time setup with dry-run resync
1. Menu, *Google Drive Remotes...*, name `gdrive-test`, *Authorize in Browser*.
   Expect: the browser opens; after allowing access the dialog reports success.
2. *Add Sync Job*: local `~/SyncTest` (with a few files), remote `gdrive-test`,
   folder `SyncTest`. Click *Create and Review*.
   Expect: `RCLONE_TEST` appears on both sides; the review lists uploads and
   downloads with no deletions; *Run Re-baseline* is enabled only after the dry run.
3. Cancel once. Expect: the job shows "Initial sync not done yet" and the timer
   does not sync (`journalctl --user -u rclone-gdrive-<id>` shows "run skipped").
4. Review again and confirm. Expect: "Re-baseline (resync) in progress", then "Up
   to date"; the files exist on Drive.

### 2. Excluding a single file and a folder
1. *Exclusions...*, open a subfolder, *Exclude* one file; at the root *Exclude* a
   folder. Expect: rows show "excluded by its own rule"; the preview lists
   `- /path/file` and `- /folder/**`.
2. *Save Rules*. Expect: the job blocks with "Filters changed"; the review opens.
   Confirm. Expect: success, and the excluded items are untouched on both sides.
3. Edit an excluded file. Expect: no sync is triggered (the watcher ignores it).

### 3. Timer trigger
1. Set the interval to 2 minutes. Expect: *Next scheduled run* about 2 minutes
   ahead; a sync runs on schedule (history entry with origin "systemd").

### 4. File-change trigger with debounce
1. Save a file in the folder several times within a few seconds. Expect: exactly
   one sync about 8 s after the last change.
2. Change a file while a sync runs. Expect: "follow-up run queued" in the watcher
   field, then exactly one more sync.

### 5. Error injection
1. **Network down:** disconnect, click *Sync Now*. Expect: "Offline", no block;
   systemd retries after 2 minutes. Reconnect; the next run succeeds.
2. **Too many deletes:** delete more than half the files locally, *Sync Now*.
   Expect: "Stopped: too many deletes", a notification, Drive untouched.
   *Review Deletions...* lists them; *Force Sync* applies them and unblocks.
3. **Access check:** delete `RCLONE_TEST` on Drive. Expect: "access check failed"
   block; the re-baseline review recreates the check file.
4. **Expired token:** revoke the app at myaccount.google.com/permissions. Expect:
   "Authorization expired" and a notification; *Re-authorize...* fixes it.
5. **Stall:** set the stall timeout to 1 minute and throttle a big upload
   (`--bwlimit 1k` in additional flags). Expect: "Stalled" with *Restart Now*.

### 6. Tray
1. Expect the icon to be green when idle, blue while syncing, red when blocked.
2. Left click opens the window; the menu has Open, Pause All / Resume All, Quit.
3. Closing the window hides it to the tray; Quit exits.
4. On GNOME without the AppIndicator extension, expect the banner explaining it.

### 7. Enable/disable on startup
1. Turn *Start syncing at login* off. Expect: `systemctl --user is-enabled
   rclone-gdrive-<id>.timer` reports `disabled`, while the timer still runs in this
   session.
2. Preferences, *Start the app at login*. Expect: the autostart desktop file
   exists; after re-login the app starts hidden in the tray.
3. Preferences, lingering *Enable*. Expect: `loginctl show-user $USER -p Linger`
   reports `yes`; after a reboot, before login, the timer runs.
