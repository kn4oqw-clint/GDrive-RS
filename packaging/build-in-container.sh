#!/bin/sh
# Runs inside debian:bookworm (see build-release.sh). /src is the read-only
# checkout, /dist receives artifacts, /cache persists downloads between builds.
set -eu

export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
apt-get install -y -qq --no-install-recommends \
    ca-certificates curl file build-essential pkg-config git \
    libgtk-4-dev libadwaita-1-dev librsvg2-common gdk-pixbuf2.0-bin \
    rclone systemd desktop-file-utils >/dev/null

export CARGO_HOME=/cache/cargo RUSTUP_HOME=/cache/rustup PATH="/cache/cargo/bin:$PATH"
if ! command -v cargo >/dev/null; then
    curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain stable >/dev/null
fi
rustup -q update stable >/dev/null 2>&1 || true
command -v cargo-deb >/dev/null || cargo install --locked -q cargo-deb

# Build from a copy so the read-only checkout stays untouched.
rm -rf /build && cp -a /src /build && rm -rf /build/target /build/dist /build/.release-cache
cd /build
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
echo "Building rclone-gdrive-manager $VERSION"
cargo test --workspace --release -q
cargo build --release -p rclone-gdrive-manager
BIN=target/release/rclone-gdrive-manager
"$BIN" --version

# .deb
cargo deb -p rclone-gdrive-manager --no-build -o /dist/

# Portable tarball: binary, desktop file, icon, installer.
NAME="rclone-gdrive-manager-$VERSION-x86_64-linux"
STAGE=/tmp/$NAME
rm -rf "$STAGE" && mkdir -p "$STAGE"
cp "$BIN" "$STAGE/"
cp packaging/family.thechance.RcloneGDriveManager.desktop packaging/family.thechance.RcloneGDriveManager.svg README.md LICENSE "$STAGE/"
cp packaging/install-prebuilt.sh "$STAGE/install.sh"
chmod 755 "$STAGE/install.sh" "$STAGE/rclone-gdrive-manager"
tar -C /tmp -czf "/dist/$NAME.tar.gz" "$NAME"

# AppImage via linuxdeploy + its GTK plugin (bundles GTK4, libadwaita and their data).
TOOLS=/cache/appimage-tools
mkdir -p "$TOOLS"
fetch() { [ -s "$TOOLS/$1" ] || curl -sSfL -o "$TOOLS/$1" "$2"; chmod +x "$TOOLS/$1"; }
fetch linuxdeploy-x86_64.AppImage https://github.com/linuxdeploy/linuxdeploy/releases/download/continuous/linuxdeploy-x86_64.AppImage
fetch linuxdeploy-plugin-gtk.sh https://raw.githubusercontent.com/linuxdeploy/linuxdeploy-plugin-gtk/master/linuxdeploy-plugin-gtk.sh
export APPIMAGE_EXTRACT_AND_RUN=1 DEPLOY_GTK_VERSION=4 ARCH=x86_64 LINUXDEPLOY_OUTPUT_VERSION="$VERSION"
export PATH="$TOOLS:$PATH"
APPDIR=/tmp/AppDir
rm -rf "$APPDIR"
cd /tmp
linuxdeploy-x86_64.AppImage --appdir "$APPDIR" \
    --executable "/build/$BIN" \
    --desktop-file /build/packaging/family.thechance.RcloneGDriveManager.desktop \
    --icon-file /build/packaging/family.thechance.RcloneGDriveManager.svg \
    --plugin gtk --output appimage >/tmp/linuxdeploy.log 2>&1 || { tail -40 /tmp/linuxdeploy.log; exit 1; }
mv /tmp/rclone*Sync*.AppImage "/dist/rclone-gdrive-manager-$VERSION-x86_64.AppImage" 2>/dev/null \
    || mv /tmp/*.AppImage "/dist/rclone-gdrive-manager-$VERSION-x86_64.AppImage"

cd /dist
sha256sum ./*.deb ./*.tar.gz ./*.AppImage | sed 's| \./| |' > SHA256SUMS
chown -R "$HOST_UID:$HOST_GID" /dist /cache
cat SHA256SUMS
