#!/bin/bash
# Read-only Droidloom port audit. Never starts, stops or reconfigures anything.
set -u
P="${DROIDLOOM_PORT_DIR:-$HOME/.cache/y900-daily/droidloom-port}"
RELEASE="$HOME/.cache/y900-daily/droidloom/release.json"
board=$(sed -n "s/^board=//p" /etc/y900-arch-root 2>/dev/null)
kernel=$(uname -r)
arch=$(uname -m)
chassis=$(hostnamectl chassis 2>/dev/null | tr -d "\n"); [ -z "$chassis" ] && chassis=$(sed -n "s/^CHASSIS=//p" /etc/machine-info 2>/dev/null)
host_locale=$(systemctl --user show-environment 2>/dev/null | sed -n "s/^LANG=//p" | head -1)
[ -z "$host_locale" ] && host_locale=$(sed -n "s/^LANG=//p" /etc/locale.conf 2>/dev/null)
runtime=$(pacman -Q droidloom-runtime 2>/dev/null | awk '{print $2}')
image=$(pacman -Q droidloom-image 2>/dev/null | awk '{print $2}')
base=$(pacman -Q droidloom-base 2>/dev/null | awk '{print $2}')
altered=$(pacman -Qkk droidloom-runtime droidloom-image 2>/dev/null | grep -vc " 0 altered files")
upstream=""
if [ -f "$RELEASE" ]; then
  upstream=$(python3 -c '
import json,re,sys
d=json.load(open(sys.argv[1]))
a=[x["name"] for x in d["assets"] if x["name"].endswith("-aarch64.pkg.tar.zst")]
def latest(pkg):
    m=[n for n in a if n.startswith(pkg+"-")]
    return max(m, key=lambda n: int(re.search(r"-(\d+)-aarch64", n).group(1))) if m else ""
print(latest("droidloom-runtime"), latest("droidloom-image"), latest("droidloom-base"), d["tag_name"])
' "$RELEASE" 2>/dev/null)
fi
u_runtime=$(printf "%s\n" "$upstream" | awk '{print $1}')
u_image=$(printf "%s\n" "$upstream" | awk '{print $2}')
u_base=$(printf "%s\n" "$upstream" | awk '{print $3}')
niri_version=$(niri --version 2>/dev/null | head -1)
ti=$(strings /usr/bin/niri 2>/dev/null | grep -c "zwp_text_input_manager_v3")
dmabuf=$(strings /usr/bin/niri 2>/dev/null | grep -c "zwp_linux_dmabuf_feedback_v1_events")
syncobj=$(strings /usr/bin/niri 2>/dev/null | grep -c "wp_linux_drm_syncobj_manager_v1")
insets=$(strings /usr/bin/niri 2>/dev/null | grep -c "denial_insets")
timeline=$(strings /usr/bin/niri 2>/dev/null | grep -c "denial_frame_timeline")
panel=$(strings /usr/bin/niri 2>/dev/null | grep -c "denial_text_input_panel")
locale_prop=$(dump.erofs --cat --path=/system/build.prop /usr/lib/droidloom/images/images/system.img 2>/dev/null | sed -n "s/^ro.product.locale=//p" | head -1)
cjk=$(dump.erofs --ls --path=/system/fonts /usr/lib/droidloom/images/images/system.img 2>/dev/null | grep -c "NotoSansCJK")
ime_apk=$(sha256sum /usr/lib/droidloom/runtime/ime/DroidloomIME.apk 2>/dev/null | cut -d" " -f1)
ime_rc=$(grep -c "droidloom-ime-setup" /usr/lib/droidloom/runtime/ime/droidloom-framework.rc 2>/dev/null)
entries=$(ls "$HOME"/.local/share/applications/droidloom-*.desktop 2>/dev/null | wc -l)
packages=$(grep -h "^X-Droidloom-Package=" "$HOME"/.local/share/applications/droidloom-*.desktop 2>/dev/null | cut -d= -f2 | paste -sd, -)
enabled=$(systemctl --user is-enabled droidloom.service 2>/dev/null)
active=$(systemctl --user is-active droidloom.service 2>/dev/null)
daemon=$(systemctl is-active droidloomd.service 2>/dev/null)
state=$(droidloomctl --json status 2>/dev/null | sed -n 's/.*"state": *"\([a-z]*\)".*/\1/p')
android_locale=""; android_ime=""
if adb devices 2>/dev/null | grep -q "10.177.0.2:5555"; then
  android_locale=$(adb -s 10.177.0.2:5555 shell getprop persist.sys.locale 2>/dev/null | tr -d "\r")
  android_ime=$(adb -s 10.177.0.2:5555 shell settings get secure default_input_method 2>/dev/null | tr -d "\r")
fi
idle=no; [ -x "$P/bin/droidloom-idle-stop" ] && idle=yes
idle_timer=$(systemctl --user is-enabled droidloom-idle-stop.timer 2>/dev/null)
export board kernel arch chassis host_locale runtime image base altered u_runtime u_image u_base locale_prop cjk ime_apk ime_rc entries packages enabled active daemon state android_locale android_ime idle idle_timer niri_version ti dmabuf syncobj insets timeline panel
python3 - <<'PY'
import json,os,datetime
g=os.environ.get
print(json.dumps({
 "generated": datetime.datetime.now().astimezone().isoformat(timespec="seconds"),
 "host":{"board":g("board"),"kernel":g("kernel"),"arch":g("arch"),"chassis":g("chassis"),"locale":g("host_locale")},
 "packages":{"runtime":g("runtime"),"image":g("image"),"base":g("base"),"altered_files":int(g("altered") or 0)},
 "upstream":{"source":"github.com/denialwm/droidloom release tag packages","latest_aarch64":{"runtime":g("u_runtime"),"image":g("u_image"),"base":g("u_base")}},
 "android_image":{"system_build_locale":g("locale_prop"),"noto_cjk_fonts":int(g("cjk") or 0),"host_ime_apk_sha256":g("ime_apk"),"ime_setup_service":int(g("ime_rc") or 0)>0},
 "compositor":{"niri":g("niri_version"),"text_input_v3":int(g("ti") or 0)>0,"linux_dmabuf_feedback":int(g("dmabuf") or 0)>0,"drm_syncobj":int(g("syncobj") or 0)>0,"denial_insets":int(g("insets") or 0)>0,"denial_frame_timeline":int(g("timeline") or 0)>0,"denial_text_input_panel":int(g("panel") or 0)>0},
 "session":{"user_service_enabled":g("enabled"),"user_service_active":g("active"),"daemon_active":g("daemon"),"runtime_state":g("state")},
 "android_live":{"locale":g("android_locale"),"default_input_method":g("android_ime")},
 "application_entries":{"count":int(g("entries") or 0),"packages":g("packages")},
 "idle_stop":{"script":g("idle"),"timer_enabled":g("idle_timer") or "not-found"}
}, indent=2))
PY
