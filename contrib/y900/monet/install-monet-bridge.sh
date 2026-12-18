#!/bin/bash
# Install the DroidLoom/Dux Matugen -> Android Monet theme bridge for the current user.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
install -Dm755 "$here/droidloom-matugen-theme" "$HOME/.local/libexec/droidloom-matugen-theme"
install -Dm644 "$here/droidloom-matugen-theme.service" "$HOME/.config/systemd/user/droidloom-matugen-theme.service"
install -Dm644 "$here/droidloom-matugen-theme.path" "$HOME/.config/systemd/user/droidloom-matugen-theme.path"
install -Dm644 "$here/droidloom-matugen-theme.timer" "$HOME/.config/systemd/user/droidloom-matugen-theme.timer"
export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
export DBUS_SESSION_BUS_ADDRESS="${DBUS_SESSION_BUS_ADDRESS:-unix:path=$XDG_RUNTIME_DIR/bus}"
systemctl --user daemon-reload
systemctl --user enable --now droidloom-matugen-theme.path droidloom-matugen-theme.timer
systemctl --user start droidloom-matugen-theme.service
systemctl --user --no-pager status droidloom-matugen-theme.path droidloom-matugen-theme.timer | sed -n '1,24p'
