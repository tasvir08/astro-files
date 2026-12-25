#!/usr/bin/env bash
# Install Astro Files for the current user (no sudo needed).
set -euo pipefail
cd "$(dirname "$0")"

BIN_DIR="$HOME/.local/bin"
APP_DIR="$HOME/.local/share/applications"
ICON_DIR="$HOME/.local/share/icons/hicolor/256x256/apps"
mkdir -p "$BIN_DIR" "$APP_DIR" "$ICON_DIR"

if [ -f ./astro-files ]; then
    install -m 0755 ./astro-files "$BIN_DIR/astro-files"
elif [ -f ./target/release/astro-files ]; then
    install -m 0755 ./target/release/astro-files "$BIN_DIR/astro-files"
else
    echo "No astro-files binary found. Build it first: cargo build --release" >&2
    exit 1
fi

# App icon (menu + window).
if [ -f ./assets/astro-files.png ]; then
    install -m 0644 ./assets/astro-files.png "$ICON_DIR/astro-files.png"
elif [ -f ./astro-files.png ]; then
    install -m 0644 ./astro-files.png "$ICON_DIR/astro-files.png"
fi

# Desktop entry with an absolute Exec path so the menu always finds it.
sed "s|^Exec=.*|Exec=$BIN_DIR/astro-files %U|" astro-files.desktop \
    > "$APP_DIR/astro-files.desktop"
chmod 0644 "$APP_DIR/astro-files.desktop"

echo "Installed:"
echo "  $BIN_DIR/astro-files"
echo "  $APP_DIR/astro-files.desktop"
echo "  $ICON_DIR/astro-files.png"
echo "Launch 'Astro Files' from your application menu, or run: astro-files"
echo "(If 'astro-files' is not found in a terminal, ~/.local/bin may not be on your PATH yet — log out/in, or run it by full path.)"
