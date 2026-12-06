#!/usr/bin/env bash
# Renders the installer background (background.tiff) from docs/branding/skytender-mark.svg:
# the mark in the bottom-left corner of the Installer window, at 1x and 2x (Retina) in one
# TIFF. Run it again after changing the mark. Needs headless Google Chrome.
# Usage: packaging/macos/resources/render-background.sh
set -euo pipefail
cd "$(dirname "$0")/../../.."
out="$(pwd)/packaging/macos/resources/background.tiff"
work="$(mktemp -d)"
trap 'rm -rf "${work:?}"' EXIT

chrome="${CHROME:-/Applications/Google Chrome.app/Contents/MacOS/Google Chrome}"
command -v "$chrome" >/dev/null 2>&1 || [ -x "$chrome" ] || { echo "Chrome not found; set CHROME=/path/to/chrome" >&2; exit 1; }

# 160 × 160 pt, transparent; the mark (88 pt) sits 32 pt from the left and bottom edges.
cat > "$work/bg.html" <<HTML
<!doctype html><html><body style="margin:0;background:transparent">
<img src="file://$(pwd)/docs/branding/skytender-mark.svg" width="88" height="88"
     style="position:absolute;left:32px;top:40px;display:block">
</body></html>
HTML
for s in 1 2; do
  "$chrome" --headless=new --disable-gpu --hide-scrollbars --default-background-color=00000000 \
    --force-device-scale-factor=$s --user-data-dir="$work/profile" --window-size=160,160 \
    --screenshot="$work/bg-$s.png" "file://$work/bg.html" >/dev/null 2>&1
done
# As TIFFs with 72 and 144 dpi, so macOS takes the second one as the Retina (2x) image.
# (tiffutil -cathidpicheck would reset both to 72 dpi; -cat keeps them.)
for s in 1 2; do
  sips -s format tiff -s formatOptions lzw "$work/bg-$s.png" --out "$work/bg-$s.tiff" >/dev/null
  sips -s dpiWidth $((72 * s)) -s dpiHeight $((72 * s)) "$work/bg-$s.tiff" >/dev/null
done
tiffutil -cat "$work/bg-1.tiff" "$work/bg-2.tiff" -out "$out" >/dev/null
echo "$out"
