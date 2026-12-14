# Architecture

## Processes

There is no long-running daemon of our own. Three kinds of processes cooperate,
all as the unprivileged user:

1. **The GUI** (`rclone-gdrive-manager`): edits configuration, generates units,
   polls status, runs the file watchers, shows the tray, raises notifications, and
   runs dry runs itself (so their output can be shown live).
2. **systemd user units per job:** `rclone-gdrive-<id>.timer` triggers
   `rclone-gdrive-<id>.service` (`Type=oneshot`). Re-baselines and forced runs use
   a transient `rclone-gdrive-<id>-manual.service` created with `systemd-run`, so
   they survive closing the GUI.
3. **Hooks:** the same binary invoked as `rclone-gdrive-manager hook pre-run|post-run|run
   <job> <kind>`. They never initialize GTK, so they work at boot (with lingering)
   when nobody is logged in.

## A sync run, step by step

```
timer / watcher / "Sync Now"
  -> systemctl --user start rclone-gdrive-<id>.service
     ExecCondition   /bin/sh: exit 1 if <id>.paused or <id>.blocked exists (skip, not failure)
     ExecStartPre    hook pre-run: rotate log, write START marker, mark run in state
     ExecStart       flock -n -E 75 <lock> rclone bisync <local> <remote:path>
                       --check-access --check-filename --max-delete --filters-file
                       --log-file --rc --rc-addr=127.0.0.1:<port> [user flags]
     ExecStopPost    hook post-run: read the run's log slice, classify (runlog::analyze_run),
                     append to history, write <id>.blocked on blocking issues
     Restart=on-failure (2 min), except exit 2 (critical) and 75 (locked)
```

The GUI polls (`app/src/poll.rs`) every second while a job runs and every 5 seconds
otherwise: `systemctl show` for all units, `list-timers --output=json`, the state
files, and the job's RC endpoint when running. `status::Watchdog::evaluate` turns
that into a `JobView` plus `Alert`s.

## State on disk

| File | Writer | Purpose |
|---|---|---|
| `~/.config/rclone-gdrive-manager/config.toml` | GUI | jobs and settings (source of truth) |
| `~/.config/rclone-gdrive-manager/filters/<id>.filter` | GUI | rendered from the job's rules |
| `~/.config/systemd/user/rclone-gdrive-<id>.{service,timer}` | GUI | rendered from config; regenerated at every start |
| `~/.local/state/rclone-gdrive-manager/jobs/<id>.json` | hooks, GUI | history, last success/error, baseline flag (flock-protected) |
| `.../jobs/<id>.blocked`, `.../jobs/<id>.paused` | hooks, GUI | markers the unit's ExecCondition checks |
| `.../locks/<id>.lock` | flock | one bisync per job at a time |
| `.../logs/<id>.log` | rclone, hooks | rclone output between START/END markers |

The units export `RCLONE_GDRIVE_MANAGER_CONFIG_ROOT` / `_STATE_ROOT` so hooks use
the same directories as the GUI even when it runs with non-default XDG paths.

## Safety gates

- **New job:** blocked (`NeedsBaseline`) until a reviewed `--resync` succeeds.
- **Filter change:** blocked (`FiltersChanged`): bisync itself refuses to run after a
  filter file change until `--resync`.
- **Too many deletes:** blocked by the app (rclone would retry and fail forever).
  Recovery is a `--force --dry-run` review, then a forced run.
- **Access check / critical errors:** blocked; recovery is a reviewed re-baseline.
- **Offline / auth errors:** not blocked; retried; auth expiry prompts re-authorization.

A successful real `--resync` or `--force` run clears the block (in `hooks::post_run`).

## Filters

Rules are stored structured in `config.toml` (`File`, `Folder` or `Pattern`, each
include or exclude) and rendered to an rclone filter file with the check file
always included first. `filters::FilterMatcher` reimplements rclone's glob
semantics (anchoring, `*`, `**`, `?`, classes, `{a,b}`, first match wins, directory
matching with a trailing `/`) so the watcher and the exclusion browser agree with
rclone. The watcher does not even place inotify watches on excluded directories.

## Deviations from docs/SPEC.md

| Spec | Implementation | Why |
|---|---|---|
| `tray-icon` crate | `ksni` (StatusNotifierItem) | `tray-icon` uses GTK3, which cannot load into a GTK4 process. The spec allows a ksni backend. |
| One shared `rclone rcd` | RC server per running job (`--rc` on the bisync itself) | A separate rcd cannot see another process's transfers. |
| `--max-delete 50` (count) | `--max-delete=50` is a percent in bisync | That is rclone's semantics; the UI labels it as percent. |
| Log in `/tmp` | `~/.local/state/.../logs`, rotated at 8 MiB | Private, persistent across reboots. |
| `Restart=on-failure` | Plus `RestartPreventExitStatus=2 75` and an app-level block | Retrying a critical bisync error cannot help. |
| Skips via conditions | `ExecCondition=` | Keeps `OnUnitActiveSec` timers scheduled while paused or blocked. |
