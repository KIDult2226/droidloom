#!/bin/bash
# Install the Y900 shared-storage FUSE service for the desktop user.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
target_user="${DROIDLOOM_USER:-${SUDO_USER:-}}"
if [ -z "$target_user" ] || [ "$target_user" = root ]; then
    target_user=$(getent passwd 1000 | cut -d: -f1)
fi
entry=$(getent passwd "$target_user" || true)
[ -n "$entry" ] || { echo "unknown desktop user: $target_user" >&2; exit 1; }
uid=$(printf '%s' "$entry" | cut -d: -f3)
gid=$(printf '%s' "$entry" | cut -d: -f4)
home=$(printf '%s' "$entry" | cut -d: -f6)
[ -d "$home" ] || { echo "home directory missing: $home" >&2; exit 1; }
escaped_home=$(printf '%s' "$home" | sed 's/[&|\\]/\\&/g')
sed -e "s|@UID@|$uid|g" -e "s|@GID@|$gid|g" -e "s|@HOME@|$escaped_home|g" \
    "$here/tb522fu-droidloom-sdcardfs.service" \
    > /etc/systemd/system/tb522fu-droidloom-sdcardfs.service
chmod 0644 /etc/systemd/system/tb522fu-droidloom-sdcardfs.service
install -Dm644 "$here/70-tb522fu-sdcardfs.conf" \
    /etc/systemd/system/droidloomd.service.d/70-tb522fu-sdcardfs.conf
systemctl daemon-reload
echo "Installed sdcardfs service for $target_user (uid $uid, home $home)"
echo "Enable with: systemctl enable --now tb522fu-droidloom-sdcardfs.service"
