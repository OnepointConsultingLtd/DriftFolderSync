#!/usr/bin/env bash
# Build DriftFolderSync-<version>-x86_64.AppImage.
#
# Meant to run in an Ubuntu 26.04 environment (the oldest supported base):
# CI uses an ubuntu:26.04 container, and `packaging/appimage/build.sh --podman`
# does the same locally. The result lands in the project root.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
root="$(dirname "$(dirname "$here")")"
app_id=io.github.OnepointConsultingLtd.DriftFolderSync
appimagetool_version=1.9.1

if [[ "${1:-}" == "--podman" ]]; then
    shift
    mkdir -p "$HOME/.cargo/registry"
    exec podman run --rm -v "$root:/src:Z" -v "$HOME/.cargo/registry:/root/.cargo/registry:Z" \
        -w /src docker.io/library/ubuntu:26.04 packaging/appimage/build.sh "$@"
fi

version="${1:-$(grep -m1 '^version = ' "$root/Cargo.toml" | cut -d'"' -f2)}"

if [[ ! -x /usr/bin/qmake6 ]] || ! command -v cc > /dev/null || ! command -v cmake > /dev/null; then
    echo "==> Installing build dependencies"
    export DEBIAN_FRONTEND=noninteractive
    apt-get update -qq
    apt-get install -y -qq --no-install-recommends ca-certificates curl build-essential pkg-config file \
        libfontconfig-dev libxkbcommon-dev qt6-base-dev qt6-base-dev-tools \
        cmake extra-cmake-modules libkf6kio-dev > /dev/null
fi
if ! command -v cargo > /dev/null && [[ ! -x "$HOME/.cargo/bin/cargo" ]]; then
    echo "==> Installing Rust"
    curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain stable > /dev/null
fi
export PATH="$HOME/.cargo/bin:$PATH"

cd "$root"
export CARGO_TARGET_DIR="$root/target/appimage"
echo "==> Building the Qt variant"
QMAKE=/usr/bin/qmake6 SLINT_STYLE=qt cargo build --release --locked
cp "$CARGO_TARGET_DIR/release/driftfoldersync" "$CARGO_TARGET_DIR/driftfoldersync-qt"
if ! ldd "$CARGO_TARGET_DIR/driftfoldersync-qt" | grep -q libQt6Core; then
    echo "error: the Qt variant was built without Qt (qmake6 not found?)" >&2
    exit 1
fi
echo "==> Building the variant without Qt"
SLINT_STYLE=fluent cargo build --release --locked --no-default-features --target-dir "$CARGO_TARGET_DIR/noqt"
if ldd "$CARGO_TARGET_DIR/noqt/release/driftfoldersync" | grep -q libQt6; then
    echo "error: the variant without Qt links Qt" >&2
    exit 1
fi

echo "==> Building the Dolphin overlay-icon plugin"
cmake -S packaging/integration/dolphin-overlay -B "$CARGO_TARGET_DIR/dolphin-overlay" -DCMAKE_BUILD_TYPE=Release > /dev/null
cmake --build "$CARGO_TARGET_DIR/dolphin-overlay" > /dev/null
overlay="$(find "$CARGO_TARGET_DIR/dolphin-overlay" -name driftfoldersync-overlay.so | head -1)"
[[ -f "$overlay" ]] || { echo "error: the Dolphin plugin was not built" >&2; exit 1; }

echo "==> Assembling the AppDir"
appdir="$CARGO_TARGET_DIR/AppDir"
rm -rf "$appdir"
install -Dm755 "$here/AppRun" "$appdir/AppRun"
install -Dm755 "$CARGO_TARGET_DIR/driftfoldersync-qt" "$appdir/usr/bin/driftfoldersync-qt"
install -Dm755 "$CARGO_TARGET_DIR/noqt/release/driftfoldersync" "$appdir/usr/bin/driftfoldersync"
install -Dm755 "$overlay" "$appdir/usr/lib/driftfoldersync/driftfoldersync-overlay.so"
install -Dm644 "data/$app_id.desktop" "$appdir/usr/share/applications/$app_id.desktop"
install -Dm644 "data/$app_id.desktop" "$appdir/$app_id.desktop"
install -Dm644 "data/$app_id.metainfo.xml" "$appdir/usr/share/metainfo/$app_id.appdata.xml"
install -Dm644 "data/icons/$app_id.svg" "$appdir/usr/share/icons/hicolor/scalable/apps/$app_id.svg"
install -Dm644 "data/icons/$app_id.svg" "$appdir/$app_id.svg"
ln -sf "$app_id.svg" "$appdir/.DirIcon"

tool="$CARGO_TARGET_DIR/appimagetool-$appimagetool_version"
if [[ ! -x "$tool" ]]; then
    curl -sSfL -o "$tool" \
        "https://github.com/AppImage/appimagetool/releases/download/$appimagetool_version/appimagetool-x86_64.AppImage"
    chmod +x "$tool"
fi
out="$root/DriftFolderSync-$version-x86_64.AppImage"
echo "==> Creating $(basename "$out")"
ARCH=x86_64 APPIMAGE_EXTRACT_AND_RUN=1 "$tool" --no-appstream "$appdir" "$out" > "$CARGO_TARGET_DIR/appimagetool.log" 2>&1 \
    || { cat "$CARGO_TARGET_DIR/appimagetool.log"; exit 1; }
(cd "$root" && sha256sum "$(basename "$out")" > "$(basename "$out").sha256")
ls -l "$out"
