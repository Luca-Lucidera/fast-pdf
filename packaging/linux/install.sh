#!/usr/bin/env sh
set -eu

SCRIPT_DIR="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"
BIN_DIR="${HOME}/.local/bin"
APP_DIR="${HOME}/.local/share/applications"
ICON_DIR="${HOME}/.local/share/icons/hicolor/256x256/apps"

mkdir -p "$BIN_DIR" "$APP_DIR" "$ICON_DIR"
install -m 755 "$SCRIPT_DIR/fpdf" "$BIN_DIR/fpdf"
install -m 644 "$SCRIPT_DIR/fpdf.desktop" "$APP_DIR/fpdf.desktop"
install -m 644 "$SCRIPT_DIR/fpdf.png" "$ICON_DIR/fpdf.png"

if command -v update-desktop-database >/dev/null 2>&1; then
  update-desktop-database "$APP_DIR" >/dev/null 2>&1 || true
fi

echo "Installed fpdf to $BIN_DIR/fpdf"
echo "Make sure $BIN_DIR is in your PATH."
