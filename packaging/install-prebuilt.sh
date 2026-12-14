#!/bin/sh
# Install the prebuilt binary from the release tarball for the current user.
# Run from the extracted tarball directory: ./install.sh
set -eu

cd "$(dirname "$0")"
APP_ID=family.thechance.RcloneGDriveManager
BIN_DIR="$HOME/.local/bin"
DATA="${XDG_DATA_HOME:-$HOME/.local/share}"

for dep in rclone flock systemctl; do
    command -v "$dep" >/dev/null || echo "warning: '$dep' not found; install it (Debian: sudo apt install rclone util-linux systemd)" >&2
done

install -Dm755 rclone-gdrive-manager "$BIN_DIR/rclone-gdrive-manager"
install -Dm644 "$APP_ID.svg" "$DATA/icons/hicolor/scalable/apps/$APP_ID.svg"
mkdir -p "$DATA/applications"
sed "s|^Exec=.*|Exec=$BIN_DIR/rclone-gdrive-manager|" "$APP_ID.desktop" > "$DATA/applications/$APP_ID.desktop"
update-desktop-database "$DATA/applications" 2>/dev/null || true
# The user hicolor dir has no index.theme, so gtk-update-icon-cache cannot keep a
# cache there; a leftover one goes stale and hides a replaced icon. GTK scans the
# directory without it.
rm -f "$DATA/icons/hicolor/.icon-theme.cache"
touch "$DATA/icons/hicolor"
# Plasma keeps its own icon cache and service database; without a refresh the
# panel and menu show a blank icon for a newly installed or replaced one.
rm -f "${XDG_CACHE_HOME:-$HOME/.cache}/icon-cache.kcache"
for sycoca in kbuildsycoca6 kbuildsycoca5; do
    if command -v "$sycoca" >/dev/null; then
        "$sycoca" >/dev/null 2>&1 || true
        break
    fi
done

echo "Installed $BIN_DIR/rclone-gdrive-manager. Start it from the application menu."
