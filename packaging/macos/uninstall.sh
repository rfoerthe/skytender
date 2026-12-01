#!/bin/sh
# Remove Skytender from macOS. Configuration, repo passwords and data are kept unless
# --purge is given (CAUTION: without the emergency kit the backups can no longer be read).
set -e
[ "$(id -u)" = 0 ] || { echo "please run with sudo"; exit 1; }
for l in de.skytender.agent de.skytender.server; do launchctl bootout "system/$l" 2>/dev/null || true; done
rm -f /Library/LaunchDaemons/de.skytender.agent.plist /Library/LaunchDaemons/de.skytender.server.plist /usr/local/bin/skytender
rm -rf /usr/local/share/skytender
pkgutil --forget de.skytender.pkg >/dev/null 2>&1 || true
if [ "${1:-}" = "--purge" ]; then
    rm -rf "/Library/Application Support/skytender" "/Library/Application Support/skytender-server" /Library/Logs/skytender
    echo "Skytender removed, including configuration and data."
else
    echo "Skytender removed. Configuration is kept in /Library/Application Support/skytender* (to remove it too: --purge)."
fi
echo "Please remove Full Disk Access for Skytender in System Settings manually."
