#!/bin/bash
# Root-side installer for the DroidLoom Dux Matugen Monet overlay service.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
src="$here/droidloom-monet-overlay"
[ -f "$src" ] || src="$here/../droidloom-monet-overlay"
helper="$here/droidloom-monet-palette"
[ -f "$helper" ] || helper="$here/palette-gen/droidloom-monet-palette"
install -Dm755 "$src" /usr/local/libexec/droidloom-monet-overlay
if [ -x "$helper" ]; then
    install -Dm755 "$helper" /usr/local/libexec/droidloom-monet-palette
fi
install -Dm644 "$here/droidloom-monet-overlay.service" /etc/systemd/system/droidloom-monet-overlay.service
install -Dm644 "$here/droidloom-monet-overlay.path" /etc/systemd/system/droidloom-monet-overlay.path
install -Dm644 "$here/droidloom-monet-overlay.timer" /etc/systemd/system/droidloom-monet-overlay.timer
systemctl daemon-reload
systemctl enable --now droidloom-monet-overlay.path droidloom-monet-overlay.timer
systemctl start droidloom-monet-overlay.service
systemctl --no-pager status droidloom-monet-overlay.service droidloom-monet-overlay.path droidloom-monet-overlay.timer | sed -n '1,40p'
