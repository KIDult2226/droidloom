#!/bin/bash
# Root-side installer for the DroidLoom Dux Matugen Monet overlay service.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
target_user="${SUDO_USER:-}"
if [ -z "${DROIDLOOM_THEME_HOME:-}" ]; then
    if [ -n "$target_user" ] && [ "$target_user" != root ]; then
        target_home=$(getent passwd "$target_user" | cut -d: -f6)
    else
        target_home=$(getent passwd "${DROIDLOOM_UID:-1000}" | cut -d: -f6)
    fi
else
    target_home="$DROIDLOOM_THEME_HOME"
fi
if [ -z "${target_home:-}" ] || [ ! -d "$target_home" ]; then
    echo "cannot determine the desktop user's home; set DROIDLOOM_THEME_HOME" >&2
    exit 1
fi
escaped_home=$(printf '%s' "$target_home" | sed 's/[&|\\]/\\&/g')
src="$here/droidloom-monet-overlay"
[ -f "$src" ] || src="$here/../droidloom-monet-overlay"
helper="$here/droidloom-monet-palette"
[ -f "$helper" ] || helper="$here/palette-gen/droidloom-monet-palette"
install -Dm755 "$src" /usr/local/libexec/droidloom-monet-overlay
if [ -x "$helper" ]; then
    install -Dm755 "$helper" /usr/local/libexec/droidloom-monet-palette
fi
install -d /etc/systemd/system
sed "s|@HOME@|$escaped_home|g" "$here/droidloom-monet-overlay.service" > /etc/systemd/system/droidloom-monet-overlay.service
sed "s|@HOME@|$escaped_home|g" "$here/droidloom-monet-overlay.path" > /etc/systemd/system/droidloom-monet-overlay.path
install -Dm644 "$here/droidloom-monet-overlay.timer" /etc/systemd/system/droidloom-monet-overlay.timer
chmod 0644 /etc/systemd/system/droidloom-monet-overlay.service /etc/systemd/system/droidloom-monet-overlay.path
echo "Configured droidloom-monet-overlay for $target_home"
systemctl daemon-reload
systemctl enable --now droidloom-monet-overlay.path droidloom-monet-overlay.timer
systemctl start droidloom-monet-overlay.service
systemctl --no-pager status droidloom-monet-overlay.service droidloom-monet-overlay.path droidloom-monet-overlay.timer | sed -n '1,40p'
