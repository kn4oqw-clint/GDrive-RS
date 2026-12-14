#!/bin/sh
# Build release artifacts inside a Debian 12 (bookworm) container, so the binary
# links against glibc 2.36 and GTK 4.8 and runs on Debian 12, Debian 13 and newer.
#
#   packaging/build-release.sh            # outputs to dist/
#
# Produces:
#   dist/rclone-gdrive-manager_<ver>-1_amd64.deb
#   dist/rclone-gdrive-manager-<ver>-x86_64-linux.tar.gz   (binary + install script)
#   dist/rclone-gdrive-manager-<ver>-x86_64.AppImage       (bundles GTK4/libadwaita)
#   dist/SHA256SUMS
#
# Requires Docker. Caches (cargo registry, tools) live in .release-cache/ (git-ignored).
set -eu

ROOT=$(cd "$(dirname "$0")/.." && pwd)
mkdir -p "$ROOT/dist" "$ROOT/.release-cache"

docker run --rm \
    -v "$ROOT:/src:ro" \
    -v "$ROOT/dist:/dist" \
    -v "$ROOT/.release-cache:/cache" \
    -e HOST_UID="$(id -u)" -e HOST_GID="$(id -g)" \
    debian:bookworm /bin/sh /src/packaging/build-in-container.sh
ls -l "$ROOT/dist"
