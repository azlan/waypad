#!/usr/bin/env bash
# Build waypad and install it for the current user:
#   ~/.local/bin/waypad
#   ~/.local/share/icons/hicolor/scalable/apps/waypad.svg
#   ~/.local/share/applications/waypad.desktop
# Re-running updates everything in place.
set -euo pipefail
cd "$(dirname "$0")"

PREFIX="${PREFIX:-$HOME/.local}"
BIN_DIR="$PREFIX/bin"
DATA_DIR="${XDG_DATA_HOME:-$PREFIX/share}"
ICON_DIR="$DATA_DIR/icons/hicolor/scalable/apps"
APP_DIR="$DATA_DIR/applications"

echo "==> building release"
cargo build --release -p waypad

echo "==> installing binary to $BIN_DIR"
install -d "$BIN_DIR"
install -m755 target/release/waypad "$BIN_DIR/waypad"

echo "==> installing icon"
install -d "$ICON_DIR"
install -m644 packaging/waypad.svg "$ICON_DIR/waypad.svg"

echo "==> writing desktop entry"
install -d "$APP_DIR"
cat > "$APP_DIR/waypad.desktop" <<EOF
[Desktop Entry]
Type=Application
Name=waypad
GenericName=Text Editor
Comment= text editor for Wayland
Exec=$BIN_DIR/waypad %F
Icon=waypad
Terminal=false
Categories=Utility;TextEditor;
MimeType=text/plain;
Keywords=text;editor;wayland;
StartupNotify=true
EOF
chmod 644 "$APP_DIR/waypad.desktop"

# Refresh caches when the tools are available.
if command -v update-desktop-database >/dev/null; then
    update-desktop-database "$APP_DIR"
fi
if command -v gtk-update-icon-cache >/dev/null; then
    gtk-update-icon-cache -f -t "$DATA_DIR/icons/hicolor" >/dev/null 2>&1 || true
fi

echo "==> done"
echo "    binary:        $BIN_DIR/waypad"
echo "    desktop entry: $APP_DIR/waypad.desktop"
case ":$PATH:" in
    *":$BIN_DIR:"*) ;;
    *) echo "note: $BIN_DIR is not on PATH" ;;
esac
