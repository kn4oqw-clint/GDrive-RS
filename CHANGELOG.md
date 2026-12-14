# Changelog

## 0.1.1 (2026-12-14)

- The dashboard and sidebar show "Synchronizing" (with live progress) while the
  initial sync, a re-baseline or a forced sync runs, instead of the "Initial sync
  not done yet" banner (#1).
- New app icon: a network folder.

## 0.1.0 (2026-12-14)

First public release.

- Multiple bisync jobs managed through systemd user timers and oneshot services.
- Exclusion manager: browse local or Drive folders, exclude or include single files
  and folders, glob patterns, rule ordering, text editor, filter file preview.
- Safety: `--check-access` and `--max-delete` on every run, reviewed dry-run before
  any `--resync` or `--force`, automatic runs blocked on critical errors,
  too-many-deletes and filter changes, `flock` so runs never overlap.
- File watcher with debounce that ignores excluded paths and queues one follow-up run.
- Live transfer table via the rclone RC API, run history, log viewer with search.
- Watchdog: repeated failures, overdue syncs, stalls, offline and expired-token
  detection with desktop notifications.
- System tray (StatusNotifierItem), guided Google Drive OAuth setup, lingering helper.
- Refuses local folders on rclone or other FUSE mounts, skips native Google Docs,
  and makes every re-baseline "newer wins" with backups of replaced local files.
- Adding a job and saving exclusions stay in one window: a loading page while the
  job is set up, then the review.
- Releases: `.deb` and tarball built on Debian 12 (run on Debian 12 and 13), plus an
  AppImage that bundles GTK4 and libadwaita.
