#!/usr/bin/env bash
# Phase-0: macOS Full-Disk-Access test for a launchd daemon that spawns restic.
# Usage:  sudo ./fda-test.sh install | run | uninstall
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
BIN=/usr/local/libexec/cbspike
LABEL=de.cbackup.spike.fda
PLIST=/Library/LaunchDaemons/$LABEL.plist
LOG=/var/tmp/cbspike-fda.log
REPO=/var/tmp/cbspike-fda-repo
RESTIC=$(command -v restic || echo /opt/homebrew/bin/restic)
TARGET_USER=${SUDO_USER:-$USER}
PROTECTED="/Users/$TARGET_USER/Library/Safari"
export RESTIC_PASSWORD=fda-spike

[ "$(id -u)" = 0 ] || { echo "please run with sudo"; exit 1; }

case "${1:-}" in
install)
  install -d /usr/local/libexec
  install -m 755 "$HERE/cbspike/target/release/cbspike" "$BIN"
  [ -f "$REPO/config" ] || "$RESTIC" -r "$REPO" init >/dev/null
  cat > "$PLIST" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>$LABEL</string>
  <key>ProgramArguments</key><array>
    <string>$BIN</string><string>spawn</string><string>--log</string><string>$LOG</string>
    <string>$RESTIC</string><string>-r</string><string>$REPO</string>
    <string>backup</string><string>--no-cache</string><string>$PROTECTED</string>
  </array>
  <key>EnvironmentVariables</key><dict><key>RESTIC_PASSWORD</key><string>fda-spike</string></dict>
  <key>RunAtLoad</key><false/>
</dict></plist>
EOF
  launchctl bootstrap system "$PLIST"
  echo "installed: $BIN as launchd daemon $LABEL"
  ;;
run)
  rm -f "$LOG"
  launchctl kickstart -k "system/$LABEL"
  for _ in $(seq 1 60); do [ -f "$LOG" ] && break; sleep 1; done
  cat "$LOG"
  if grep -q "operation not permitted" "$LOG"; then echo ">>> RESULT: NO access (FDA missing)";
  elif grep -q "exit=Some(0)" "$LOG"; then echo ">>> RESULT: access OK, restic inherited FDA from the daemon"; fi
  ;;
uninstall)
  launchctl bootout "system/$LABEL" 2>/dev/null || true
  rm -f "$PLIST" "$BIN" "$LOG"; rm -rf "$REPO"
  echo "removed (please delete the FDA entry in System Settings manually)"
  ;;
*) echo "Usage: sudo $0 install|run|uninstall"; exit 1;;
esac
