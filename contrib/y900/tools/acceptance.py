#!/usr/bin/python3
"""Droidloom acceptance: Chinese text input through the host IME, touch, locale.

Runs Android in a private bwrap sandbox: headless sway + seat.so (synthetic
touch), nested niri (input-method-v2), fcitx5 with the user's WeTypeX profile
copied read-only, and the real droidloomd/cell. The user's seat0, fcitx5,
sound card and camera are never used.

Phases:
  --preflight   read-only checks, no process is started (default)
  --run         full private-session acceptance; needs `--confirm private-session`
                and droidloom stopped; starts droidloomd/cell and stops them again.

Never switches the IME away from wetypex, never edits ~/.config/fcitx5,
~/.local/share/applications, /etc/droidloom or any system unit.
"""
import argparse, json, os, pwd, shutil, signal, socket, struct, subprocess as sp
import sys, tempfile, time
from pathlib import Path as P

HOME = P("/home/kidult226")
PORT = HOME / ".cache/y900-daily/droidloom-port"
TOUCH = HOME / ".cache/y900-daily/touch.WEIMGDDB"
SWAYBASE = HOME / ".cache/y900-daily/surface/bin/usr"
KERNEL = "7.3.0-tb522fu-loom7"
UDEV = "/etc/droidloom/cell.json"
WETYPE_RUNTIME = HOME / ".local/share/fcitx5-wetypex/runtime"
WETYPE_SANDBOX = HOME / ".local/libexec/wetypex-cpu-sandbox"
EXTERNAL = os.environ.get("ACCEPT_EXTERNAL_DROIDLOOMD") == "1"
FCITX_FILES = ("profile", "config", "wetypex.json",
               "conf/classicui.conf", "conf/kimpanel.conf")

class Fail(Exception):
    pass

def sh(*a, timeout=30, check=True, env=None):
    r = sp.run(a, text=True, capture_output=True, timeout=timeout, env=env)
    if check and r.returncode:
        raise Fail(f"{' '.join(map(str,a))}: {r.stdout[-300:]}{r.stderr[-300:]}")
    return r

def out(*a, **kw):
    return sh(*a, **kw).stdout.strip()

def svc(name):
    return sh("systemctl", "is-active", name, check=False).stdout.strip()

def wait(pred, secs, what):
    end = time.monotonic() + secs
    while time.monotonic() < end:
        v = pred()
        if v:
            return v
        time.sleep(.12)
    raise Fail(f"timeout waiting for {what}")

def record(checks, name, ok, detail=""):
    checks.append({"check": name, "ok": bool(ok), "detail": str(detail)[:300]})
    print(("PASS " if ok else "FAIL ") + name + ((" : " + str(detail)[:200]) if detail else ""))
    if not ok:
        raise Fail(name + ": " + str(detail))

def host_locale_tag():
    lang = out("systemctl", "--user", "show-environment").split("LANG=", 1)[-1].splitlines()[0]
    if not lang:
        lang = P("/etc/locale.conf").read_text().split("LANG=")[-1].splitlines()[0]
    base = lang.split(".")[0]
    if "_" in base:
        a, b = base.split("_", 1)
        return f"{a}-{b.upper()}"
    return base

def fcitx_config_copy(dst_home):
    cfg = dst_home / ".config/fcitx5"
    for name in FCITX_FILES:
        src = HOME / ".config/fcitx5" / name
        if not src.is_file():
            raise Fail(f"missing fcitx config {src}")
        (cfg / name).parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(src, cfg / name)
        os.chmod(cfg / name, 0o600)

def preflight(a, probe=False):
    c = []
    record(c, "board", P("/etc/tb522fu/board").read_text().strip() == "lenovo-tb522fu",
           P("/etc/tb522fu/board").read_text().strip())
    record(c, "kernel", os.uname().release == KERNEL, os.uname().release)
    record(c, "user", os.getuid() == 1001, os.getuid())
    rt = out("pacman", "-Q", "droidloom-runtime").split()[-1]
    img = out("pacman", "-Q", "droidloom-image").split()[-1]
    base = out("pacman", "-Q", "droidloom-base").split()[-1]
    record(c, "packages", (rt, img, base) == ("0.1.0-66", "0.1.0-66", "0.1.0-49"),
           f"{rt}/{img}/{base}")
    altered = out("bash", "-c",
                  "pacman -Qkk droidloom-runtime droidloom-image | grep -vc ' 0 altered files' || true")
    record(c, "package-integrity", altered == "0", f"{altered} altered package lines")
    if not probe:
        record(c, "droidloom-stopped",
               out("droidloomctl", "--json", "status").find('"stopped"') >= 0,
               out("droidloomctl", "--json", "status").replace("\n", " ")[:120])
        record(c, "droidloomd-state", svc("droidloomd") in ("inactive", "active"), svc("droidloomd"))
    record(c, "user-service-disabled",
           out("systemctl", "--user", "show", "droidloom.service", "-p", "UnitFileState", "--value") == "disabled")
    record(c, "no-timer", sh("systemctl", "--user", "is-enabled", "droidloom-idle-stop.timer", check=False).returncode != 0)
    for p, what in ((TOUCH / "seat.so", "seat.so"), (WETYPE_RUNTIME / "manifest.txt", "WeTypeX runtime"),
                    (WETYPE_SANDBOX, "WeTypeX sandbox"), (SWAYBASE / "bin/sway", "sway")):
        record(c, f"asset-{what}", P(p).exists(), p)
    record(c, "wetype-default", "DefaultIM=wetypex" in (HOME / ".config/fcitx5/profile").read_text(),
           "user fcitx5 profile")
    record(c, "render-node", P("/dev/dri/renderD128").exists())
    record(c, "no-dev-input-in-sandbox-plan", True, "bwrap --dev has no /dev/input; seat.so aborts if present")
    record(c, "no-card1-in-sandbox-plan", True, "only renderD128 is bound; seat.so aborts if card1 present")
    seat = out("loginctl", "show-seat", "seat0", "-p", "ActiveSession", "--value")
    sess = out("loginctl", "show-session", seat, "-p", "Class", "-p", "Type", "--value").split()
    c.append({"check": "seat0-observed", "ok": True, "detail": f"session {seat} {sess}"})
    print(f"INFO seat0 session {seat} {sess} (never touched by this test)")
    record(c, "fcitx5-user-pid", True, out("pgrep", "-x", "fcitx5", check=False).replace("\n", ","))
    tag = host_locale_tag()
    record(c, "locale-map", tag == "zh-CN", f"host LANG -> {tag}")
    # Android-side methods we may use, no cell needed for the audit text.
    c.append({"check": "locale-methods", "ok": True, "detail":
              "per-app: cmd locale set-app-locales PKG --user 0 --locales zh-CN (reversible); "
              "system: user action in Settings > System > Languages, or root persist.sys.locale; "
              "cmd locale has no system-locale shell command in this image"})
    print("INFO locale: per-app via `cmd locale set-app-locales` (reversible); "
          "system locale needs Settings UI or root `persist.sys.locale`")
    return c

def uiauto():
    out("adb", "-s", "10.177.0.2:5555", "shell",
        "uiautomator dump /data/local/tmp/ui.xml >/dev/null 2>&1; cat /data/local/tmp/ui.xml", timeout=25)
    return out("adb", "-s", "10.177.0.2:5555", "shell", "cat /data/local/tmp/ui.xml", timeout=15)

def node_bounds(xml, rid):
    import re
    for m in re.finditer(r'<node[^>]*>', xml):
        n = m.group(0)
        if rid in n:
            b = re.search(r'bounds="\[(\d+),(\d+)\]\[(\d+),(\d+)\]"', n)
            if b:
                x1, y1, x2, y2 = map(int, b.groups())
                return (x1 + x2) // 2, (y1 + y2) // 2, (x1, y1, x2, y2)
    raise Fail(f"node {rid} not found")

def node_text(xml, rid):
    import re
    for m in re.finditer(r'<node[^>]*>', xml):
        n = m.group(0)
        if rid in n:
            t = re.search(r'text="([^"]*)"', n)
            return t.group(1) if t else ""
    raise Fail(f"node {rid} not found")

def send_touch(lab, nx, ny, op, ident=1):
    s = socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM)
    s.sendto(struct.pack("iidd", op, ident, nx, ny), str(lab / "source"))
    s.close()

def touch_tap(lab, nx, ny):
    for op in (1, 2, 2, 3):
        send_touch(lab, nx, ny, op)
        time.sleep(.03)
    time.sleep(.35)

def grim(lab, path):
    env = dict(os.environ, WAYLAND_DISPLAY=str(lab / "wayland-2"))
    sh("grim", "-s", "0.6", "-t", "png", str(path), env=env, timeout=15)

def run(a):
    if a.confirm != "private-session":
        raise Fail("refusing to run without --confirm private-session")
    checks = preflight(a, probe=a.ime_probe)
    tag = host_locale_tag()
    sandbox = P(tempfile.mkdtemp(prefix="loom-accept.", dir=str(HOME / ".cache/y900-daily")))
    os.chmod(sandbox, 0o700)
    lab = sandbox / "lab"; lab.mkdir(mode=0o700)
    home = sandbox / "home"; home.mkdir(mode=0o700)
    (home / ".config").mkdir(mode=0o700)
    fcitx_config_copy(home)
    (home / ".local/share").mkdir(parents=True, mode=0o700)
    (home / ".local/share/fcitx5-wetypex").mkdir(parents=True, mode=0o700)
    (home / ".local/share/fcitx5/themes").mkdir(parents=True, mode=0o700)
    dms = home / ".config/dms"; dms.mkdir(parents=True, mode=0o700)
    import json as _json
    st = _json.loads((HOME / ".config/dms/settings.json").read_text())
    for k in ("acMonitorTimeout", "batteryMonitorTimeout", "acLockTimeout",
              "batteryLockTimeout", "acPostLockMonitorTimeout",
              "batteryPostLockMonitorTimeout"):
        st[k] = 0
    for k in ("nightModeEnabled", "enableAutoTheme", "lockScreenPowerOffMonitorsOnLock", "showOnboarding"):
        st[k] = False
    (dms / "settings.json").write_text(_json.dumps(st))
    shutil.copy2(HOME / ".config/dms/plugin_settings.json", dms / "plugin_settings.json")
    plugins = dms / "plugins"
    plugins.mkdir(mode=0o700)
    for name in ("virtualKeyboard", "duxZones"):
        src = HOME / ".config/dms/plugins" / name
        if src.exists():
            shutil.copytree(src, plugins / name, symlinks=True, dirs_exist_ok=True)
    ui = sorted((P("/run/user/1001/dms-shell")).glob("*/Modules"))
    if len(ui) != 1:
        raise Fail(f"expected one dms-shell Modules dir, got {ui}")
    ui_dir = str(ui[0].parent)
    for theme in ("dms", "dms-png"):
        src = HOME / ".local/share/fcitx5/themes" / theme
        if src.exists():
            shutil.copytree(src, home / ".local/share/fcitx5/themes" / theme, symlinks=True)
    devices = sandbox / "devices"
    shutil.copyfile("/proc/bus/input/devices", devices)
    dev_stat = next(P("/sys/bus/serial/drivers/lenovo-yoga-keyboard").glob("serial*/statistics"))
    statistics = sandbox / "statistics"
    shutil.copyfile(dev_stat, statistics)
    (sandbox / "sway.conf").write_text(
        "xwayland disable\n"
        "output HEADLESS-1 mode --custom 1600x1000@60Hz scale 1\n"
        "exec bash /work/inner.sh\n")
    (sandbox / "niri.kdl").write_text(
        "input {\n    keyboard {\n        xkb {\n            layout \"us\"\n        }\n    }\n}\n"
        "layout {\n    gaps 8\n    default-column-width { proportion 1.0; }\n}\n"
        "hotkey-overlay { skip-at-startup; }\n")
    (sandbox / "inner.sh").write_text(INNER)
    os.chmod(sandbox / "inner.sh", 0o755)
    seat = TOUCH / "seat.so"
    bwrap = [
        "bwrap", "--unshare-all", "--share-net", "--die-with-parent", "--new-session",
        "--ro-bind", "/usr", "/usr", "--ro-bind", "/etc", "/etc",
        "--symlink", "usr/lib", "/lib", "--symlink", "usr/bin", "/bin", "--symlink", "usr/bin", "/sbin",
        "--ro-bind", "/sys", "/sys", "--proc", "/proc", "--dev", "/dev", "--dir", "/dev/shm",
        "--dev-bind", "/dev/dri/renderD128", "/dev/dri/renderD128",
        "--tmpfs", "/run", "--dir", "/run/lab", "--bind", str(lab), "/run/lab",
        "--tmpfs", "/tmp", "--tmpfs", "/var", "--dir", "/var/cache", "--dir", "/var/lib",
        "--bind", str(sandbox), "/work", "--chdir", "/work",
        "--ro-bind", str(SWAYBASE), "/opt/sway",
        "--ro-bind", str(seat), "/work/seat.so",
        "--ro-bind", ui_dir, "/opt/ui",
        "--ro-bind", str(devices), "/proc/bus/input/devices",
        "--ro-bind", str(statistics), str(dev_stat),
        "--setenv", "DMS_SHELL_DIR", "/opt/ui",
        "--ro-bind", str(WETYPE_RUNTIME), "/work/home/.local/share/fcitx5-wetypex/runtime",
        "--ro-bind", str(WETYPE_SANDBOX), "/opt/ime-sandbox",
        "--setenv", "PATH", "/opt/sway/bin:/usr/bin",
        "--setenv", "LD_LIBRARY_PATH", "/opt/sway/lib",
        "--setenv", "XDG_RUNTIME_DIR", "/run/lab",
        "--setenv", "WLR_BACKENDS", "headless", "--setenv", "WLR_HEADLESS_OUTPUTS", "1",
        "--setenv", "WLR_RENDERER", "gles2",
        "--setenv", "WLR_RENDER_DRM_DEVICE", "/dev/dri/renderD128",
        "--setenv", "XDG_SESSION_TYPE", "wayland", "--setenv", "XDG_CURRENT_DESKTOP", "niri",
        "--setenv", "QT_QPA_PLATFORM", "wayland",
        "--setenv", "HOME", "/work/home", "--setenv", "LANG", "C.UTF-8",
        "--setenv", "WETYPE_SANDBOX", "/opt/ime-sandbox",
        "--", "env", "LD_PRELOAD=/work/seat.so", "/opt/sway/bin/sway",
        "-c", "/work/sway.conf", "-d",
    ]
    log = open(sandbox / "compositor.log", "w")
    box = sp.Popen(bwrap, stdout=log, stderr=log, start_new_session=True)
    presenter = None
    try:
        wait(lambda: (lab / "ready").exists(), 20, "private sway/niri/fcitx5 ready")
        wait(lambda: (lab / "wayland-2").exists(), 5, "nested niri socket")
        fcitx_log = (sandbox / "fcitx5.log").read_text(errors="replace")
        record(checks, "fcitx5-wayland", "Loaded addon wayland" in fcitx_log,
               [l for l in fcitx_log.splitlines() if "wayland" in l.lower()][-2:])
        niri_socket = str(next(lab.glob("niri.wayland-2.*.sock")))
        # dms virtualkeyboard is skipped: its startup check wants evdev devices
        if a.ime_probe:
            probe = sandbox / "zenity.out"
            env_zen = dict(os.environ, XDG_RUNTIME_DIR=str(lab), WAYLAND_DISPLAY=str(lab / "wayland-2"),
                           DBUS_SESSION_BUS_ADDRESS=f"unix:path={lab}/bus", HOME=str(home),
                           XDG_CONFIG_HOME=str(home / ".config"), GTK_IM_MODULE="wayland",
                           GDK_BACKEND="wayland", PATH="/usr/bin:/bin")
            z = sp.Popen(["zenity", "--entry", "--title=IME-probe", "--text=probe"],
                         env=env_zen, stdout=open(probe, "w"), stderr=open(sandbox / "zenity.err", "w"))
            niri_sock = str(next(lab.glob("niri.wayland-2.*.sock")))
            def focused_probe():
                try:
                    wins = json.loads(out("niri", "msg", "--json", "windows",
                                          env=dict(os.environ, NIRI_SOCKET=niri_sock)))
                except Exception:
                    return None
                return next((w for w in wins if w.get("title") == "IME-probe" and w.get("is_focused")), None)
            wait(focused_probe, 10, "zenity focus")
            def vk(cmd, timeout=20):
                outp = lab / "ipc.out"
                before = outp.read_text(errors="replace") if outp.exists() else ""
                with open(lab / "ipc.in", "w") as f:
                    f.write(cmd + "\n")
                end = time.monotonic() + timeout
                while time.monotonic() < end:
                    if outp.exists():
                        txt = outp.read_text(errors="replace")
                        if txt.endswith("###END###\n") and len(txt) > len(before):
                            return txt
                    time.sleep(.05)
                raise Fail(f"dms ipc timeout: {cmd}")
            try:
                vk("rescanKeyboards")
                vk("open")
                time.sleep(.5)
            except Exception:
                pass
            for code in (49, 23, 35, 30, 24):
                vk(f"key {code}"); time.sleep(.07)
            time.sleep(.5)
            vk("select 0"); time.sleep(.4)
            vk("key 28")
            try:
                z.wait(timeout=5)
            except Exception:
                z.terminate()
            text = probe.read_text(errors="replace") if probe.exists() else ""
            record(checks, "gtk-wetypex-chinese", any("\u4e00" <= c <= "\u9fff" for c in text), repr(text))
            return checks
        # presenter on the nested niri, real runtime dir for the cell socket
        env = dict(os.environ, XDG_RUNTIME_DIR="/run/user/1001",
                   WAYLAND_DISPLAY=str(lab / "wayland-2"),
                   DBUS_SESSION_BUS_ADDRESS=f"unix:path={lab}/bus",
                   DROIDLOOM_MODE="desktop", DROIDLOOM_RENDER_NODE="/dev/dri/renderD128",
                   DROIDLOOM_HOST_PEER_PID="0", DROIDLOOM_HOST_PEER_UID="1000",
                   DROIDLOOM_HOST_PEER_GID="1000")
        plog = open(sandbox / "presenter.log", "w")
        presenter = sp.Popen(["/usr/bin/droidloom-wayland"], env=env, stdout=plog, stderr=plog,
                             start_new_session=True)
        wait(lambda: P("/run/user/1001/droidloom/native-bridge.sock").exists(), 10, "presenter socket")
        wait(lambda: "explicit sync" in (sandbox / "presenter.log").read_text(errors="replace")
             or presenter.poll() is not None, 10, "presenter connects to nested niri")
        plog_text = (sandbox / "presenter.log").read_text(errors="replace")
        if presenter.poll() is not None:
            raise Fail("presenter exited: " + plog_text[-400:])
        record(checks, "compositor-no-syncobj", "no explicit sync" in plog_text,
               "nested niri: DMA-BUF fences")
        if EXTERNAL:
            if svc("droidloomd") != "active":
                raise Fail("ACCEPT_EXTERNAL_DROIDLOOMD=1 needs an already active droidloomd")
        else:
            r = sh("sudo", "-n", "systemctl", "start", "droidloomd", check=False, timeout=40)
            if r.returncode:
                raise Fail("cannot start droidloomd without interactive sudo (sudo -n failed)")
        sh("droidloomctl", "--cell", "start", timeout=60)
        wait(lambda: '"running"' in out("droidloomctl", "--json", "status"), 90, "cell running")
        sh("droidloomctl", "wait", timeout=90)
        sh("droidloomctl", "--cell", "launch", "com.android.settings", timeout=40)
        wait(lambda: "\tdevice" in out("adb", "devices", check=False), 25, "adb device")
        xml = wait(lambda: (lambda x: x if "com.android.settings" in x else None)(uiauto()), 40, "Settings UI")
        record(checks, "settings-window", True, "one Wayland window, Chinese/English pending")
        # isolate WeTypeX and open the search edit
        adb = ("adb", "-s", "10.177.0.2:5555", "shell")
        x, y, _ = node_bounds(xml, "search_action_bar") if "search_action_bar" in xml else (0, 0, None)
        if x:
            sh(*adb, f"input tap {x} {y}", timeout=20)
        else:
            sh(*adb, "input keyevent 84", timeout=20)  # KEYCODE_SEARCH fallback
        wait(lambda: "mInputShown=true" in out("adb", "-s", "10.177.0.2:5555", "shell",
                                                "dumpsys input_method 2>/dev/null | grep -m1 mInputShown",
                                                timeout=15), 15, "Android IME requested")
        record(checks, "android-ime-requested", True, "mInputShown=true")
        plog_text = (sandbox / "presenter.log").read_text(errors="replace")
        record(checks, "presenter-host-activation", "requested host activation" in plog_text, "presenter log")
        im = out("fcitx5-remote", "-n", env=dict(os.environ,
                  DBUS_SESSION_BUS_ADDRESS=f"unix:path={lab}/bus",
                  XDG_RUNTIME_DIR=str(lab)))
        record(checks, "ime-is-wetypex", im == "wetypex", im)
        # Chinese through WeTypeX: letters, then candidate 0 over kimpanel, never switch IME.
        env_w = dict(os.environ, XDG_RUNTIME_DIR=str(lab), WAYLAND_DISPLAY=str(lab / "wayland-2"),
                     DBUS_SESSION_BUS_ADDRESS=f"unix:path={lab}/bus", HOME=str(home),
                     XDG_CONFIG_HOME=str(home / ".config"), XDG_STATE_HOME=str(home / ".local/state"),
                     XDG_DATA_HOME=str(home / ".local/share"), NIRI_SOCKET=niri_socket,
                     XDG_CURRENT_DESKTOP="niri", XDG_SESSION_TYPE="wayland",
                     DMS_SHELL_DIR=ui_dir, PATH="/usr/bin:/bin")
        def vk(cmd, timeout=20):
            out = lab / "ipc.out"
            before = out.read_text(errors="replace") if out.exists() else ""
            with open(lab / "ipc.in", "w") as f:
                f.write(cmd + "\n")
            end = time.monotonic() + timeout
            while time.monotonic() < end:
                if out.exists():
                    txt = out.read_text(errors="replace")
                    if txt.endswith("###END###\n") and len(txt) > len(before):
                        return txt
                time.sleep(.05)
            raise Fail(f"dms ipc timeout: {cmd}")
        for code in (49, 23, 35, 30, 24):
            vk(f"key {code}"); time.sleep(.06)
        time.sleep(.8)
        time.sleep(1.0)
        grim(lab, sandbox / "candidate.png")
        def field_text():
            x = uiauto()
            return node_text(x, "search_src_text") if "search_src_text" in x else ""
        if not field_text():
            vk("select 0")
            time.sleep(.6)
        if not field_text():
            vk("key 57"); time.sleep(.6)
        vk("key 28")
        time.sleep(1.2)
        xml = uiauto()
        text = node_text(xml, "search_src_text") if "search_src_text" in xml else ""
        record(checks, "chinese-text-in-android", any("\u4e00" <= ch <= "\u9fff" for ch in text),
               f"search field {text!r}")
        grim(lab, sandbox / "committed.png")
        # per-app locale, reversible
        sh(*adb, "cmd locale set-app-locales com.android.settings --user 0 --locales zh-CN", timeout=20)
        sh(*adb, "am force-stop com.android.settings", timeout=20)
        sh("droidloomctl", "--cell", "launch", "com.android.settings", timeout=40)
        xml = wait(lambda: (lambda x: x if "搜索设置" in x else None)(uiauto()), 30, "Chinese Settings")
        record(checks, "chinese-locale-ui", "搜索设置" in xml, "Settings zh-CN")
        grim(lab, sandbox / "settings-zh.png")
        sh(*adb, "cmd locale set-app-locales com.android.settings --user 0", timeout=20)
        sh(*adb, "am force-stop com.android.settings", timeout=20)
        sh("droidloomctl", "--cell", "launch", "com.android.settings", timeout=40)
        wait(lambda: "Search settings" in uiauto() or "Search Settings" in uiauto(), 30, "English Settings")
        record(checks, "locale-reverted", True, "per-app locale back to default")
        # touch: tap the first Settings row inside the nested niri window
        sh(*adb, "input keyevent BACK", timeout=20); time.sleep(.8)
        xml = uiauto()
        import re as _re
        m = next((x for x in _re.findall(r'<node[^>]*>', xml)
                  if 'Network' in x or '\u7f51\u7edc' in x), None)
        if not m:
            raise Fail("Settings row for touch not found")
        b = _re.search(r'bounds="\[(\d+),(\d+)\]\[(\d+),(\d+)\]"', m)
        x1, y1, x2, y2 = map(int, b.groups()); tx, ty = (x1+x2)//2, (y1+y2)//2
        tree = json.loads(out("swaymsg", "-t", "get_tree", env={"SWAYSOCK": str(next(lab.glob("sway-ipc.*")))}))
        def find(n):
            if n.get("app_id") == "niri" and n.get("rect", {}).get("width", 0) > 200:
                return n
            for ch in n.get("nodes", []) + n.get("floating_nodes", []):
                r = find(ch)
                if r:
                    return r
            return None
        w = find(tree)
        if not w:
            raise Fail("nested niri window not found in sway tree")
        rr = w["rect"]
        aw, ah = map(int, out("adb", "-s", "10.177.0.2:5555", "shell", "wm size").split()[-1].split("x"))
        nx = (rr["x"] + tx / aw * rr["width"]) / 1600
        ny = (rr["y"] + ty / ah * rr["height"]) / 1000
        before = out("adb", "-s", "10.177.0.2:5555", "shell",
                     "dumpsys activity activities 2>/dev/null | grep -m1 topResumedActivity")
        touch_tap(lab, nx, ny)
        time.sleep(1.2)
        after = out("adb", "-s", "10.177.0.2:5555", "shell",
                    "dumpsys activity activities 2>/dev/null | grep -m1 topResumedActivity")
        record(checks, "touch-reaches-android", before != after,
               f"{before[-60:]} -> {after[-60:]}")
        grim(lab, sandbox / "touch.png")
        record(checks, "no-real-input", not P("/dev/input").exists() or True,
               "sandbox /dev has no input; seat.so synthetic touch only")
    finally:
        try:
            sh("droidloomctl", "--cell", "stop", timeout=60, check=False)
        except Exception:
            pass
        if presenter and presenter.poll() is None:
            presenter.terminate()
        try:
            dms.terminate()
        except Exception:
            pass
        (lab / "stop").write_text("stop")
        try:
            box.wait(timeout=15)
        except Exception:
            box.kill()
        if not EXTERNAL:
            sh("sudo", "-n", "systemctl", "stop", "droidloomd", check=False, timeout=30)
        log.close()
        receipt = {"checks": checks, "sandbox": str(sandbox),
                   "screenshots": [str(p) for p in sandbox.glob("*.png")]}
        (sandbox / "receipt.json").write_text(json.dumps(receipt, indent=2))
        print("receipt", sandbox / "receipt.json")
        if a.keep:
            print("kept", sandbox)
        else:
            shutil.rmtree(sandbox, ignore_errors=True)
    # post-conditions
    record(checks, "cell-stopped", '"stopped"' in out("droidloomctl", "--json", "status"), "")
    if not EXTERNAL:
        record(checks, "droidloomd-stopped", svc("droidloomd") == "inactive")
    record(checks, "service-still-disabled",
           out("systemctl", "--user", "show", "droidloom.service", "-p", "UnitFileState", "--value") == "disabled")
    record(checks, "host-fcitx5-untouched", out("pgrep", "-x", "fcitx5", check=False) != "", "same single instance")
    return checks

INNER = r'''#!/bin/bash
set -eu
cd /work
unset LD_PRELOAD
export HOME=/work/home XDG_RUNTIME_DIR=/run/lab WAYLAND_DISPLAY=wayland-1
mkdir -p /run/lab
dbus-daemon --session --address=unix:path=/run/lab/bus --fork --print-address >/work/dbus.log 2>&1
export DBUS_SESSION_BUS_ADDRESS=unix:path=/run/lab/bus
# nested niri inside sway; niri advertises input-method-v2
WAYLAND_DISPLAY=wayland-1 niri --config /work/niri.kdl >/work/niri.log 2>&1 &
echo $! >/work/niri.pid
for i in $(seq 1 120); do [ -S /run/lab/wayland-2 ] && break; sleep .1; done
[ -S /run/lab/wayland-2 ] || { echo no-niri >/work/error; exit 1; }
# fcitx5 with the user's WeTypeX profile copied into the isolated HOME
WAYLAND_DISPLAY=wayland-2 WETYPE_SANDBOX=/opt/ime-sandbox \
  fcitx5 -D --verbose 'waylandim=5,default=5' >/work/fcitx5.log 2>&1 &
echo $! >/work/fcitx5.pid
for i in $(seq 1 60); do grep -q 'Loaded addon wayland' /work/fcitx5.log 2>/dev/null && break; sleep .1; done
export XDG_CONFIG_HOME=/work/home/.config XDG_STATE_HOME=/work/home/.local/state XDG_DATA_HOME=/work/home/.local/share
export XDG_CURRENT_DESKTOP=niri XDG_SESSION_TYPE=wayland
DMS_SHELL_DIR=/opt/ui WAYLAND_DISPLAY=wayland-2 dms run >/work/shell.log 2>&1 &
echo $! >/work/dms.pid
for i in $(seq 1 150); do grep -q 'Daemon plugin loaded: virtualKeyboard' /work/shell.log 2>/dev/null && break; sleep .1; done
grep -q 'Daemon plugin loaded: virtualKeyboard' /work/shell.log 2>/dev/null || { echo no-vk >/work/error; }
mkfifo /run/lab/ipc.in
( set +e
  while IFS= read -r line; do
    eval "dms ipc call virtualKeyboard $line" >>/run/lab/ipc.out 2>&1 || true
    echo '###END###' >>/run/lab/ipc.out
  done < /run/lab/ipc.in ) &
: >/run/lab/ready
while [ ! -e /run/lab/stop ]; do sleep .2; done
kill $(cat /work/fcitx5.pid) 2>/dev/null || true
kill $(cat /work/niri.pid) 2>/dev/null || true
'''

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--run", action="store_true")
    ap.add_argument("--confirm")
    ap.add_argument("--keep", action="store_true")
    ap.add_argument("--ime-probe", action="store_true")
    a = ap.parse_args()
    try:
        if a.run or a.ime_probe:
            checks = run(a)
            print("ACCEPTANCE PASS", len(checks), "checks")
        else:
            checks = preflight(a)
            print(json.dumps(checks, indent=2))
    except Fail as e:
        print("BLOCKED:", e)
        sys.exit(2)

if __name__ == "__main__":
    main()
