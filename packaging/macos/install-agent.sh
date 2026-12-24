#!/bin/sh
# Finish a kompressor install by hand, for the case the package could not: no
# console user at install time (an unattended or remote install), or the agent
# failed to load. Run it as the user who will use the proxy, not with sudo.
#
# The package's postinstall runs this too, as the console user and with
# `--no-load`: everything written under a home directory is written by its
# owner, never by root. Root writing there follows whatever the user left at
# those paths -- a symlink at the plist's name is a root-owned file overwritten
# and then chowned to them -- and creates `~/.config` root-owned on a Mac that
# had none.
set -e
# Overridable so the packaging test can run this against the templates in the
# source tree; an installed copy never has it set (sudo does not pass it on).
SHARE="${KOMPRESSOR_SHARE:-/usr/local/share/kompressor}"
LABEL=com.kompressor.proxy
CONF_DIR="$HOME/.config/kompressor"; CONF="$CONF_DIR/config.toml"
STATE="$HOME/Library/Application Support/kompressor"
LOGS="$HOME/Library/Logs"; AGENTS="$HOME/Library/LaunchAgents"
PLIST="$AGENTS/$LABEL.plist"

LOAD=1
[ "${1:-}" != "--no-load" ] || LOAD=0

[ "$(id -u)" -ne 0 ] || { echo "run this as yourself, not with sudo" >&2; exit 2; }
mkdir -p "$CONF_DIR" "$STATE" "$LOGS" "$AGENTS"
# Never clobber an existing config: it is where a changed mount or an upstream
# key lives, and a reinstall is not a reason to lose it.
[ -f "$CONF" ] || { ( umask 077; sed "s|@STATE@|$STATE|g" "$SHARE/config.toml.in" > "$CONF" ); chmod 600 "$CONF"; }
# launchd expands neither ~ nor $HOME inside a plist, so the real paths are
# substituted here, at install time. Staged and renamed, so the plist is
# replaced rather than written through.
sed -e "s|@CONFIG@|$CONF|g" -e "s|@LOGS@|$LOGS|g" -e "s|@STATE@|$STATE|g" "$SHARE/$LABEL.plist.in" > "$PLIST.new.$$"
chmod 644 "$PLIST.new.$$"
mv -f "$PLIST.new.$$" "$PLIST"
[ "$LOAD" -eq 1 ] || exit 0
launchctl bootout "gui/$(id -u)/$LABEL" 2>/dev/null || true
launchctl bootstrap "gui/$(id -u)" "$PLIST"
echo "loaded. config $CONF, logs $LOGS/kompressor.log"
