<!-- Original product specification this project was built from (wording kept as written, punctuation normalized). Deviations and their reasons are listed in README.md and docs/ARCHITECTURE.md. -->

RClone Google Drive Two-Way Sync Manager
Extremely Detailed Specification Document for Claude Code Implementation
Target Platform: Debian Linux (and derivatives). UI Toolkit: Relm4 + GTK4. Language: Rust. Date: December 2026.
This document is intentionally exhaustive. Every architectural decision, every systemd unit detail, every UI behavior, every safety rule, and every edge case is spelled out so that an AI coding assistant has virtually nothing left to invent or guess. Follow this specification precisely.
1. Project Overview and Goals
The application is a native desktop tool written in Rust using Relm4/GTK4 that manages bidirectional synchronization between one or more local directories and Google Drive remotes using rclone bisync. It provides:
•	Guided creation and maintenance of rclone Google Drive remotes and multi-job sync configurations.
•	Fine-grained exclusion of individual files and folders (and patterns), a major improvement over the official Google Drive client which only supports folder-level selective sync.
•	Automatic triggers via configurable systemd timers AND optional local file-change detection (inotify-based with debounce).
•	Full service lifecycle control: start, stop, restart, enable/disable on startup (systemd user units), and status viewing.
•	Real-time status of ongoing transfers and recent file changes displayed in the UI.
•	A robust watchdog that ensures rclone continues working, with automatic restarts and clear error surfacing.
•	System tray icon with status indicators and quick actions.
The application must run as a normal user (not root). All systemd units are user units. It must work cleanly on Debian 12/13 with GTK4 and the standard rclone package.
2. High-Level Architecture
The application is a single binary that contains both the GTK UI (Relm4) and the management logic. It does not require a separate long-running daemon process, but it does manage long-running systemd units and optionally a short-lived rclone RC server for monitoring.
2.1 Process Model
•	Main process: Relm4 GTK application. Runs in the user session. Responsible for UI, configuration, generating/managing systemd units, polling status, and tray icon.
•	Per-job oneshot services: systemd user services that run `rclone bisync ...` when triggered. These are short-lived.
•	Per-job timers: systemd timers that periodically trigger the oneshot service.
•	Optional per-job path units or dedicated watcher: detect local file changes and trigger the oneshot service after debounce.
•	Optional shared rclone RC instance: a long-running `rclone rcd` or a dedicated monitoring process that the UI polls for live transfer statistics via the RC HTTP API on localhost.
2.2 Key Dependencies
•	Rust toolchain (stable, recent).
•	Relm4 + gtk4-rs + libadwaita (optional but recommended for polished GNOME look).
•	tray-icon crate (with libappindicator or ksni backend) for the system tray.
•	tokio for async operations (RC polling, file watching if done in-process).
•	serde + toml or serde_json for configuration persistence.
•	notify crate or direct inotify if implementing the file watcher inside the app (preferred over pure systemd path units for better debounce and filter awareness).
•	System packages on Debian: libgtk-4-dev, libadwaita-1-dev, rclone, and for tray: libayatana-appindicator3-dev or equivalent.
3. Configuration and Job Model
The application stores its own configuration in a TOML or JSON file under the user's config directory (e.g., ~/.config/rclone-gdrive-manager/config.toml). This is separate from rclone's own rclone.conf.
3.1 Job Definition (per job)
Each job must contain at minimum:
•	Unique job ID / name (user-editable, used in systemd unit names).
•	rclone remote name (e.g., "gdrive").
•	Remote path (subdirectory on the remote, e.g., "MySyncFolder").
•	Local path (absolute path on the local filesystem).
•	Path to the filter file for this job (generated and managed by the app).
•	Timer interval (e.g., 15 minutes).
•	Whether file-change watching is enabled.
•	Debounce duration for file changes (default 8 seconds).
•	Additional rclone flags (bandwidth limit, verbose level, etc.).
•	Whether the job is enabled for startup.
•	Last successful sync timestamp, last error, and status history (persisted).
3.2 Google Drive Remote Setup
The application must provide a guided flow to create or select a Google Drive remote using rclone's standard OAuth process. This typically involves launching `rclone config` or using the RC config endpoints / spawning rclone with the interactive config, then detecting when the browser-based authorization completes. Store only the remote name in the app config; the actual tokens remain in rclone's encrypted or plain config file as usual. Provide a button to re-authorize if tokens expire.
4. Bisync Safety Requirements (Critical)
rclone bisync is powerful but can cause data loss if misused. The application must enforce safety at every step.
4.1 Initial Setup of a New Job
1.	User selects local directory and remote path.
2.	App creates matching RCLONE_TEST (or user-configurable check filename) files on both sides using rclone touch / copyto.
3.	App presents a dry-run of `rclone bisync ... --resync --dry-run --verbose` and shows the user the full planned changes. User must explicitly confirm.
4.	Only after confirmation does the app run the real `--resync`.
5.	Subsequent runs never use --resync unless the user explicitly chooses "Re-baseline" after reviewing a dry-run.
4.2 Ongoing Safety
•	Always pass --check-access (and the matching --check-filename).
•	Always set a reasonable --max-delete (default 50 or lower; user-configurable).
•	Surface any bisync critical errors (too many deletes, access check failure, listing failures) prominently. Block further automatic runs until the user reviews and either accepts a force or performs a controlled re-resync.
•	Provide a clear "Dry Run Now" button for any job.
•	Log every run with enough detail that the user can reconstruct what happened.
5. Exclusion / Filter Management (Key Differentiator)
This is the primary user-facing improvement over the official Google Drive client. Users must be able to exclude specific individual files and folders, not merely whole top-level folders.
5.1 Implementation
Each job owns a filter file (rclone --filters-file format). The UI provides:
•	A file browser / tree view of the local directory. Right-click or button to "Exclude this file" or "Exclude this folder".
•	Optional remote listing view for the same purpose.
•	A list of current exclusion rules with the ability to remove them.
•	Support for pattern rules (*.tmp, **/node_modules/**, etc.) via an advanced editor.
•	Preview of the generated filter file.
•	The ability to switch between exclude-style (default everything included, explicit excludes) and include-style filters.
When the user excludes a path, the app appends the appropriate line (e.g., `- /path/to/file` or `- /path/to/folder/**`) to the filter file and reloads the unit if necessary. Excluded paths must also be ignored by the file-change watcher.
6. Triggers: Timer + File Change Detection
6.1 Systemd Timer
For each job, generate a systemd user timer unit that triggers the corresponding oneshot service at the configured interval. Example structure (the app must generate these files correctly):
[Unit]
Description=Timer for rclone bisync job JOBNAME

[Timer]
OnBootSec=2min
OnUnitActiveSec=15min
Persistent=true

[Install]
WantedBy=timers.target
6.2 File Change Detection
Implement a reliable local file watcher. Preferred approach: the main application (or a small helper process it manages) uses the notify crate or inotify to watch the local directory recursively. On events (create, modify, delete, move):
6.	Ignore events inside excluded paths.
7.	Start a debounce timer (configurable, default 8 seconds). Reset the timer on every new event.
8.	When the debounce expires, if no bisync is currently running for this job, trigger the oneshot service via `systemctl --user start jobname.service`.
9.	If a run is already in progress, queue a single follow-up run after it finishes.
Alternative or complementary: systemd path units. The in-app watcher is preferred because it can respect filters and provide better debounce control.
7. Systemd Integration Details
All units live under ~/.config/systemd/user/. The application must:
•	Create/update/delete unit files as jobs are added/edited/removed.
•	Run `systemctl --user daemon-reload` after changes.
•	Enable/disable timers and path units according to the job's "start on login/boot" setting.
•	Provide guidance (and a one-click helper if possible) for `loginctl enable-linger $USER` so units can start at boot without an active graphical session.
7.1 Example Oneshot Service Unit
[Unit]
Description=rclone bisync job JOBNAME
After=network-online.target
Wants=network-online.target

[Service]
Type=oneshot
ExecStart=/usr/bin/rclone bisync /local/path remote:path --filters-file=/path/to/filters.txt --check-access --max-delete 50 --log-level INFO --log-file=/tmp/rclone-JOBNAME.log
# Additional flags as configured
StandardOutput=journal
StandardError=journal

[Install]
WantedBy=default.target
The application must generate the exact ExecStart line from the job configuration, including all safety flags and the filter file.
8. Real-Time Status and Monitoring
The UI must show live information about files being transferred or modified.
8.1 Preferred Method: rclone RC API
Start a long-running rclone process with --rc (localhost only, preferably with --rc-no-auth or simple basic auth) that the application can query. Poll these endpoints every 1 to 2 seconds while a job is running or on a slower cadence otherwise:
•	core/stats: overall bytes, speed, errors, ETA, and the critical `transferring` array (name, percentage, speed, size, eta per file).
•	core/transferred: recent completed transfers.
•	job/list and job/status for tracking specific operations.
Display the transferring list in a live table in the UI. Fall back to parsing journalctl -u jobname.service -f or the log file if the RC API is unavailable.
8.2 Status Indicators
•	Idle / waiting for next trigger
•	Syncing (with progress summary)
•	Error (with last error message)
•	Offline / network or remote unreachable
•	Paused
9. Watchdog and Reliability
•	systemd Restart=on-failure with a reasonable RestartSec on the oneshot units (or use a wrapper if needed).
•	The application itself monitors: process existence, last successful completion time, RC stats freshness, and recent fatal log lines.
•	On prolonged failure, show a desktop notification and mark the job as failed in the UI.
•	Provide a "Restart now" and "View full log" action for failed jobs.
•	Prevent concurrent runs of the same job (rclone bisync already uses a lock file; reinforce with application-level checks).
10. User Interface (Relm4 / GTK4)
The UI must feel native on Debian/GNOME. Use Relm4 components. Recommended structure:
10.1 Main Window Layout
•	Left sidebar or top bar: list of jobs with status icons.
•	Main area: selected job dashboard (status, last success, next scheduled, current speed, error count).
•	Live transfer table (from RC transferring array).
•	Recent activity / completed files list.
•	Buttons: Sync Now, Dry Run, Pause/Resume, Open Local Folder, Open Remote in browser (if applicable), View Log.
10.2 Other Screens / Dialogs
•	Add/Edit Job wizard (paths, remote selection, interval, watcher toggle, initial resync confirmation).
•	Filter / Exclusion manager (tree + rule list).
•	Full log viewer with search and error highlighting.
•	Global settings (default intervals, notification preferences, RC port, etc.).
•	About / rclone version check.
10.3 System Tray
Use the tray-icon crate. Icon changes color or glyph based on overall status (all idle = green/normal, any syncing = blue/active, any error = red). Right-click menu: Open, Pause All / Resume All, Quit. Left-click opens the main window. On pure GNOME Shell the user may need the AppIndicator extension; document this clearly and optionally detect/warn.
11. Error Handling, Notifications, and Logging
•	Desktop notifications (via notify-rust or GTK) for job failures, successful large syncs (optional), and token expiry.
•	All rclone output captured to per-job log files and/or the systemd journal.
•	The UI log viewer must support filtering by severity and free-text search.
•	Never silently swallow errors. Every failure mode must be visible either in the status indicator or in a notification + log.
12. Security and Permissions
•	Run entirely as the unprivileged user.
•	RC API bound only to 127.0.0.1. Prefer --rc-no-auth only on loopback; otherwise use simple credentials stored securely.
•	rclone config tokens remain in the standard location; the app never copies them into its own config.
•	Confirmations required before any operation that can delete large numbers of files.
•	Filter files and unit files are created with appropriate user permissions.
13. Packaging and Distribution Notes
Provide clear build instructions for Debian. A .deb or AppImage is desirable but not mandatory for the first version. The binary should declare its runtime dependencies (GTK4, rclone). Include a desktop file so it appears in the application menu. Document the need for the AppIndicator extension on GNOME if tray support is desired.
14. Testing Expectations
•	Unit tests for filter file generation, systemd unit template rendering, and RC response parsing.
•	Integration tests that mock the RC API and verify UI state updates.
•	Manual test plan covering: first-time resync with dry-run, exclusion of a single file and a folder, timer trigger, file-change trigger with debounce, error injection (network down, too many deletes), tray behavior, and enable/disable on startup.
15. Implementation Order Suggestion for Claude
10.	Project skeleton with Relm4 + basic window + tray icon.
11.	Configuration loading/saving and job model.
12.	Systemd unit generation and basic start/stop/enable controls.
13.	Bisync safety wizard (check files + dry-run resync).
14.	Filter/exclusion manager.
15.	RC API polling and live transfer table.
16.	File watcher with debounce.
17.	Watchdog logic, notifications, and polish.
18.	Full log viewer and remaining UI screens.
End of Specification
This document is the single source of truth. Any implementation must adhere to the safety rules, the systemd user-unit model, the Relm4 UI structure, the filter management requirements, and the dual trigger (timer + file change) design described above. Leave nothing to assumption.
