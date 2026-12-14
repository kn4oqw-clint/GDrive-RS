#!/bin/sh
# Build a release binary and install it for the current user (~/.local), with the
# desktop file and icon, so it shows up in the application menu.
set -eu

cd "$(dirname "$0")/.."
cargo build --release -p rclone-gdrive-manager

APP_ID=family.thechance.RcloneGDriveManager
BIN_DIR="$HOME/.local/bin"
APPS_DIR="${XDG_DATA_HOME:-$HOME/.local/share}/applications"
ICON_DIR="${XDG_DATA_HOME:-$HOME/.local/share}/icons/hicolor/scalable/apps"

install -Dm755 target/release/rclone-gdrive-manager "$BIN_DIR/rclone-gdrive-manager"
install -Dm644 "packaging/$APP_ID.svg" "$ICON_DIR/$APP_ID.svg"
mkdir -p "$APPS_DIR"
sed "s|^Exec=.*|Exec=$BIN_DIR/rclone-gdrive-manager|" "packaging/$APP_ID.desktop" > "$APPS_DIR/$APP_ID.desktop"
chmod 644 "$APPS_DIR/$APP_ID.desktop"
update-desktop-database "$APPS_DIR" 2>/dev/null || true
gtk-update-icon-cache -q "${ICON_DIR%/scalable/apps}" 2>/dev/null || true

echo "Installed $BIN_DIR/rclone-gdrive-manager"
echo "Existing jobs pick up the new binary path the next time the app starts (units are regenerated)."
