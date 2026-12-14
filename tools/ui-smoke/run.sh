#!/bin/sh
# GUI smoke test: creates a demo job (a local folder plus a local "drive" alias
# remote) under $XDG_RUNTIME_DIR, launches the app against it with GTK
# accessibility enabled, drives it with drive_ui.py, then removes everything.
#
# Needs a desktop session, python3-gi with Atspi 2.0, and a built binary
# (default target/debug/rclone-gdrive-manager; override with RCGM_EXE).
# Units go to $XDG_RUNTIME_DIR/systemd/user, which systemd reads and logout wipes.
# Paths stay short on purpose: rclone 1.60 bisync fails on very long paths.
set -eu

# Run inside a private D-Bus session: GTK allows one instance per application ID
# per session, so without this a test launch would hand off to (and click through)
# an instance the user already has open. The private session also gets its own
# accessibility bus. systemctl --user does not use the session bus, so it still works.
if [ -z "${RCGM_SMOKE_PRIVATE_BUS:-}" ]; then
    RCGM_SMOKE_PRIVATE_BUS=1 exec dbus-run-session -- "$0" "$@"
fi

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
EXE=${RCGM_EXE:-$ROOT/target/debug/rclone-gdrive-manager}
RUN=${XDG_RUNTIME_DIR:?XDG_RUNTIME_DIR must be set}
DEMO=$RUN/rcgm-demo
JOB=demo

[ -x "$EXE" ] || { echo "build first: cargo build (or set RCGM_EXE)"; exit 1; }

cleanup() {
    [ -n "${APP_PID:-}" ] && kill "$APP_PID" 2>/dev/null || true
    systemctl --user stop "rclone-gdrive-$JOB.timer" "rclone-gdrive-$JOB.service" "rclone-gdrive-$JOB-manual.service" 2>/dev/null || true
    rm -f "$RUN/systemd/user/rclone-gdrive-$JOB.service" "$RUN/systemd/user/rclone-gdrive-$JOB.timer"
    rmdir "$RUN/systemd/user" 2>/dev/null || true
    systemctl --user daemon-reload
    systemctl --user reset-failed "rclone-gdrive-$JOB-manual.service" 2>/dev/null || true
    [ -d "$DEMO" ] && find "$DEMO" -delete
    [ -d "$RUN/rclone-gdrive-manager" ] && find "$RUN/rclone-gdrive-manager" -delete
    return 0
}
trap cleanup EXIT INT TERM
cleanup

mkdir -p "$DEMO/local/Docs" "$DEMO/local/Photos/raw" "$DEMO/local/Projects/app" "$DEMO/drive/FromDrive" \
    "$DEMO/state/rclone-gdrive-manager/jobs" "$RUN/rclone-gdrive-manager"
echo a > "$DEMO/local/Docs/report.odt"
echo b > "$DEMO/local/Photos/raw/IMG_001.CR2"
echo c > "$DEMO/local/Projects/app/main.rs"
echo d > "$DEMO/drive/FromDrive/shared.pdf"
printf '[demodrive]\ntype = alias\nremote = %s\n' "$DEMO/drive" > "$DEMO/rclone.conf"
cat > "$RUN/rclone-gdrive-manager/config.toml" <<EOF
[settings]
rclone_config = "$DEMO/rclone.conf"
rc_base_port = 5695
notify_failures = false
notify_auth_problems = false

[[job]]
id = "$JOB"
display_name = "Demo Documents"
remote = "demodrive"
remote_path = ""
local_path = "$DEMO/local"
start_on_login = false
watch_enabled = false
extra_flags = "--workdir=$DEMO/workdir"
EOF
# What the app writes when a job is created: blocked until the reviewed resync.
echo '{"reason":"needs_baseline","message":"New job: review the initial sync before it starts.","since":"2026-01-01T00:00:00Z"}' \
    > "$DEMO/state/rclone-gdrive-manager/jobs/$JOB.blocked"

GTK_A11Y=atspi XDG_CONFIG_HOME="$RUN" XDG_STATE_HOME="$DEMO/state" "$EXE" > "$DEMO/app.log" 2>&1 &
APP_PID=$!
python3 -I "$ROOT/tools/ui-smoke/drive_ui.py" "$APP_PID"
