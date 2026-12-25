#!/usr/bin/env bash
# Regenerates the README screenshots from the real templates with invented sample data
# (crates/skytender-server/src/web_screenshots.rs) using headless Google Chrome.
# Usage: docs/screenshots/render.sh
set -euo pipefail
cd "$(dirname "$0")/../.."
out="$(pwd)/docs/screenshots"
work="$(mktemp -d)"
trap 'rm -rf "${work:?}"' EXIT

chrome="${CHROME:-/Applications/Google Chrome.app/Contents/MacOS/Google Chrome}"
command -v "$chrome" >/dev/null 2>&1 || [ -x "$chrome" ] || { echo "Chrome not found; set CHROME=/path/to/chrome" >&2; exit 1; }

SHOT_OUT="$work" cargo test -q -p skytender-server render_screenshot_pages -- --ignored >/dev/null

shot() { # name width,height
  "$chrome" --headless=new --disable-gpu --hide-scrollbars --force-device-scale-factor=2 \
    --user-data-dir="$work/profile" --window-size="$2" --screenshot="$out/$1.png" "file://$work/$1.html" >/dev/null 2>&1
}
shot login          680,520
shot dashboard      1440,1000
shot dashboard-dark 1440,1000
shot node           1440,1720
shot restore        1440,860
shot target         1440,1380
shot settings       1440,2850
ls -l "$out"/*.png
