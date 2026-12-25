#!/usr/bin/env bash
# Build Astro Files release packages: .deb + .zip (source + binary).
# Usage: packaging/package.sh [output-dir]   (default: dist/)
set -euo pipefail
cd "$(dirname "$0")/.."
OUT="${1:-dist}"
VERSION="$(grep -m1 '^version' Cargo.toml | sed 's/.*"\(.*\)".*/\1/')"
mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"
cargo build --release
BIN=target/release/astro-files

# ---- .deb ----
PKG="$(mktemp -d)"
mkdir -p "$PKG/DEBIAN" "$PKG/usr/bin" "$PKG/usr/share/applications" \
         "$PKG/usr/share/icons/hicolor/256x256/apps" "$PKG/usr/share/doc/astro-files"
install -m 0755 "$BIN" "$PKG/usr/bin/astro-files"
install -m 0644 astro-files.desktop "$PKG/usr/share/applications/astro-files.desktop"
install -m 0644 assets/astro-files.png "$PKG/usr/share/icons/hicolor/256x256/apps/astro-files.png"
install -m 0644 README.md "$PKG/usr/share/doc/astro-files/README.md"
install -m 0644 LICENSE "$PKG/usr/share/doc/astro-files/copyright"
cat > "$PKG/DEBIAN/control" <<EOF
Package: astro-files
Version: $VERSION
Section: utils
Priority: optional
Architecture: amd64
Maintainer: Tasvir
Depends: libxkbcommon-x11-0, libxcb-xkb1, libgl1, libx11-6, libc6 (>= 2.39)
Recommends: poppler-utils, librsvg2-bin, ffmpeg, p7zip-full
Description: Astro Files - extremely fast clean file manager for Linux Mint
 Native Rust file manager with tabs, dual pane, archives as folders,
 indexed instant search, fast parallel copy, preview, thumbnails,
 drag-and-drop, undo/redo, and auto-refresh when files change.
EOF
(cd "$PKG" && find usr -type f -exec md5sum {} + > DEBIAN/md5sums)
cat > "$PKG/DEBIAN/postinst" <<'EOS'
#!/bin/sh
update-desktop-database -q /usr/share/applications 2>/dev/null || true
gtk-update-icon-cache -q /usr/share/icons/hicolor 2>/dev/null || true
EOS
cat > "$PKG/DEBIAN/postrm" <<'EOS'
#!/bin/sh
update-desktop-database -q /usr/share/applications 2>/dev/null || true
gtk-update-icon-cache -q /usr/share/icons/hicolor 2>/dev/null || true
EOS
chmod 0755 "$PKG/DEBIAN/postinst" "$PKG/DEBIAN/postrm"
chmod -R a+rX "$PKG"
chmod 0755 "$PKG" "$PKG/DEBIAN"
dpkg-deb --build --root-owner-group "$PKG" "$OUT/astro-files_${VERSION}_amd64.deb"
rm -rf "$PKG"

# ---- .zip (full source + binary + install script) ----
rm -f "$OUT/astro-files.zip"
STAGE="$(mktemp -d)/astro-files"
mkdir -p "$STAGE/src" "$STAGE/assets" "$STAGE/packaging"
cp Cargo.toml Cargo.lock README.md LICENSE astro-files.desktop install.sh .gitignore "$STAGE/"
cp src/*.rs "$STAGE/src/"
cp assets/astro-files.png "$STAGE/assets/"
cp packaging/package.sh "$STAGE/packaging/"
cp screenshot-astro.png screenshot-astro-v2.png screenshot-astro-v2.1.png "$STAGE/" 2>/dev/null || true
install -m 0755 "$BIN" "$STAGE/astro-files"
(cd "$(dirname "$STAGE")" && zip -qr "$OUT/astro-files.zip" astro-files) 2>/dev/null || \
  (cd "$(dirname "$STAGE")" && python3 -c "import shutil,sys; shutil.make_archive(sys.argv[1],'zip',root_dir='.',base_dir='astro-files')" "$OUT/astro-files")
rm -rf "$(dirname "$STAGE")"
echo "Built in $OUT/: astro-files_${VERSION}_amd64.deb, astro-files.zip"
