#!/bin/sh
# Remove Skytender from macOS, or only its agent or its server.
#
#   sudo uninstall.sh                     agent and server (and the command)
#   sudo uninstall.sh --agent             only the agent
#   sudo uninstall.sh --server            only the server
#   ... --purge                           also delete configuration and data of what is removed
#
# Without --purge, configuration, repo passwords and data are kept, so a later installation
# picks them up again. CAUTION with --purge: the agent's repo passwords and the server's fleet
# CA can't be recovered; without the emergency kit the backups can no longer be read.
# Once neither agent nor server is left, the command itself is removed too.
# Also used by the Skytender uninstaller package (skytender-uninstall-<version>.pkg).
set -e
[ "$(id -u)" = 0 ] || { echo "please run with sudo"; exit 1; }

agent= server= purge=
for a in "$@"; do
    case "$a" in
        --agent) agent=1 ;;
        --server) server=1 ;;
        --purge) purge=1 ;;
        -h|--help) sed -n '2,13p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) echo "unknown option: $a (see --help)" >&2; exit 2 ;;
    esac
done
[ -z "$agent$server" ] && agent=1 server=1

AGENT_PLIST=/Library/LaunchDaemons/de.skytender.agent.plist
SRV_PLIST=/Library/LaunchDaemons/de.skytender.server.plist
AGENT_DATA="/Library/Application Support/skytender"
SRV_DATA="/Library/Application Support/skytender-server"
LOGS=/Library/Logs/skytender

if [ -n "$agent" ]; then
    launchctl bootout system/de.skytender.agent 2>/dev/null || true
    rm -f "$AGENT_PLIST"
    pkgutil --forget de.skytender.agent.pkg >/dev/null 2>&1 || true
    if [ -n "$purge" ]; then
        rm -rf "$AGENT_DATA" "$LOGS/agent.log"
        echo "Agent removed, including its configuration, repo passwords and data."
    else
        echo "Agent removed. Its configuration is kept in $AGENT_DATA."
    fi
fi

if [ -n "$server" ]; then
    launchctl bootout system/de.skytender.server 2>/dev/null || true
    rm -f "$SRV_PLIST"
    if [ -n "$purge" ]; then
        rm -rf "$SRV_DATA" "$LOGS/server.log"
        # The server's system user owned only that data
        dscl . -delete /Users/_skytender 2>/dev/null || true
        dscl . -delete /Groups/_skytender 2>/dev/null || true
        echo "Server removed, including its data (fleet CA, database) and the user _skytender."
    elif [ -d "$SRV_DATA" ]; then
        echo "Server removed. Its data is kept in $SRV_DATA (owned by _skytender)."
    else
        echo "Server removed."
    fi
fi

# Nothing left that needs the command: remove it as well
if [ ! -f "$AGENT_PLIST" ] && [ ! -f "$SRV_PLIST" ]; then
    rm -f /usr/local/bin/skytender
    rm -rf /usr/local/share/skytender
    pkgutil --forget de.skytender.pkg >/dev/null 2>&1 || true
    [ -n "$purge" ] && rmdir "$LOGS" 2>/dev/null || true
    echo "The skytender command was removed too."
fi
if [ -n "$agent" ]; then
    echo "Please remove Full Disk Access for skytender in System Settings manually."
fi
