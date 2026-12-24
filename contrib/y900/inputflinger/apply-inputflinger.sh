#!/usr/bin/bash
# Install the DroidLoom Y900 libinputflinger.so override and register it in
# /etc/droidloom/cell.json. Run as root on the Y900 host.
set -Eeuo pipefail
export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
EXPECTED_SHA=90c827c5116e4192aa041a9e9fc877477b0a76406d4e4b06c66c87c50b1f6159
SRC="${1:-$(cd "$(dirname "$0")" && pwd)/libinputflinger.so}"
DST=/usr/local/share/droidloom/libinputflinger.so
CELL=/etc/droidloom/cell.json
TARGET=/system/lib64/libinputflinger.so
RESTART=0
[ "${2:-}" = "--restart" ] && RESTART=1
[ "$(id -u)" = 0 ] || { echo "run as root" >&2; exit 1; }
[ -f "$SRC" ] || { echo "missing libinputflinger.so: $SRC" >&2; exit 1; }
[ "$(sha256sum "$SRC" | cut -d' ' -f1)" = "$EXPECTED_SHA" ] || {
  echo "unexpected libinputflinger.so SHA-256; expected $EXPECTED_SHA" >&2
  exit 1
}
[ -f "$CELL" ] || { echo "missing $CELL" >&2; exit 1; }
install -Dm755 "$SRC" "$DST"
python3 - "$DST" "$CELL" "$TARGET" <<'PY'
import json, os, pathlib, shutil, stat, sys
from datetime import datetime, timezone

dst, cell, target = sys.argv[1], pathlib.Path(sys.argv[2]), sys.argv[3]
backup_dir = pathlib.Path('/var/lib/tb522fu/droidloom-inputflinger-backup')
backup_dir.mkdir(parents=True, exist_ok=True)
stamp = datetime.now(timezone.utc).strftime('%Y%m%d-%H%M%S')
shutil.copy2(cell, backup_dir / f'cell.json.{stamp}.bak')
data = json.loads(cell.read_text())
overrides = data.get('android_file_overrides', [])
prior = [x for x in overrides if x.get('target') == target]
prev_file = backup_dir / 'previous-source.txt'
if not prev_file.exists() and prior:
    prev_file.write_text(prior[0].get('source', '') + '\n')
overrides = [x for x in overrides if x.get('target') != target]
overrides.append({'source': dst, 'target': target})
data['android_file_overrides'] = overrides
tmp = cell.with_suffix('.json.y900-inputflinger.tmp')
tmp.write_text(json.dumps(data, indent=2) + '\n')
os.chmod(tmp, stat.S_IMODE(cell.stat().st_mode))
os.replace(tmp, cell)
print(f'registered {dst} -> {target} in {cell}')
PY
if [ "$RESTART" = 1 ]; then
  user="${DROIDLOOM_USER:-kidult226}"
  uid=$(id -u "$user")
  runuser -u "$user" -- env HOME="/home/$user" XDG_RUNTIME_DIR="/run/user/$uid" \
    DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/$uid/bus" \
    systemctl --user restart droidloom.service
  echo "DroidLoom restarted"
fi
cat <<'MSG'
Done. Restart DroidLoom (droidloomctl restart, or reboot) so the cell mounts
the fixed libinputflinger.so; the original runtime file is left untouched.
MSG
