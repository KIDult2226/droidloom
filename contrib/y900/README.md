# Lenovo Y900 / TB522FU DroidLoom port modifications

Fork of `denialwm/droidloom` carrying the Y900 (SM8750 / TB522FU tablet) source changes and runtime helpers found while bringing DroidLoom up on mainline Linux.

## Y900 screenshots

| Overview | Parallel view — Settings | Parallel view — WeChat | QQ tablet login |
| --- | --- | --- | --- |
| ![DroidLoom overview](screenshots/overview.png) | ![Settings parallel view](screenshots/parallel-settings.png) | ![WeChat parallel view](screenshots/parallel-wechat.png) | ![QQ login device management](screenshots/qq-tablet-login.png) |

Captured on Lenovo Y900 13" (TB522FU / SM8750), Arch Linux ARM64, niri + Dux Shell 2.0, 3840×2560 @120Hz 3×. Overview shows DroidLoom Settings and PiliPlus as separate Wayland windows; profile avatar is blurred and the QQ device identifiers are masked in the source screenshot. Screenshots are from `Pictures/screenshots/2026-12` on the tablet (`2026-12-17_15-32`, `2026-12-17_11-29`, `2026-12-17_11-40`, `2026-12-18_16-47`).

## Source changes in this fork

### 1. Supervisor (`runtime/droidloom-supervisor/src/development.rs`, `identity.rs`)

- **Cell `/dev/hw_random`**: Android `ueventd` expects `/dev/hw_random` (0400 `prng_seeder`, uid/gid 1092), while mainline names the misc device `/dev/hwrng` and the cell `/dev` is a synthetic tmpfs. `create_private_dev()` now reads `/sys/class/misc/hw_random/dev` and creates `/dev/hw_random` c 10:183 owned by 1092:1092 mode 0400 when the host exposes a hardware RNG. Without it Android `prng_seeder` hangs forever at boot.
- **Tablet identity**:
  - Prefer `HARDWARE_MODEL` from `/etc/machine-info` over the diagnostic device-tree model; TB522FU becomes `ro.product.model=TB522FU`.
  - For Y900 (`chassis=tablet`, model `TB522FU`, device `y900`): product/device codename `y900`, marketname `Lenovo Legion Y900 13`, `ro.build.characteristics=tablet`, `ro.product.characteristics=tablet`.
  - Panel defaults the upstream phone image lacks: `ro.sf.lcd_density=400`, `vendor.display.lcd_density=400`.
  - `debug.mesa.vk.enable.submit.thread=false` for the Y900 Turnip stack to avoid assisted-submit blocking during Surface changes.
  - Large-screen/embedding defaults: `persist.wm.extensions.activity_embedding_guard_with_android_15=false`, `persist.settings.large_screen_opt.enabled=true`, `persist.sys.app.layout=tablet`.
  - `product_properties()` replaces those keys only when the host is the Y900 tablet; other hosts are unchanged. Unit test `tablet_properties_replace_generic_defaults_without_changing_other_hosts` covers it.

### 2. Wayland presenter (`graphics/droidloom-wayland/src/`)

- **Title bar hit-box fix** (`title_bar.rs`): only forward `update_wm_capabilities()` when capabilities actually change and force a relayout; `sctk-adwaita` otherwise rebuilds buttons with zero hit boxes on focus changes.
- **CSD back button** (`title_bar.rs`, from `frame-back/title_bar_add.rs` / `back-button-v2.patch`): 32x32 logical hit area at the title bar's left edge (outside the 30px touch resize corner), separate shm subsurface, white chevron, paired press/release, drift/leave/cancel handling, multi-finger isolation, and focused-task only. Emits one evdev `KEY_BACK` (158) down/up pair; Android maps it to `KEYCODE_BACK`. Full `back_tests.rs` unit-test block is included.
- **Touch routing** (`main.rs`, `touch-routing.patch`): second contacts during a back-button gesture are swallowed/cancelled instead of reaching Android; back-button touch moves/cancels are consumed.
- **10-bit window formats** (`main.rs`, `ten-bit-format.patch`): prefer linear `ABGR2101010` over 8-bit for the presenter's published window target formats, with `preferred_window_format()` and unit test. `XRGB2101010` is not offered because it has no renderable SurfaceFlinger format; falls back to `ARGB8888`/`XRGB8888`.
- **Colour-space regression tests** (`colour.rs`, `presenter-colour-tests.patch`): SDR dataspaces never acquire an HDR transfer, and only PQ/HLG transfers are classified HDR.

### 2a. HDR10 capability and HDR/SDR ratio

- Product properties enable `ro.surface_flinger.has_wide_color_display=true` and
  `ro.surface_flinger.has_HDR_display=true` in both DroidLoom products (the
  tablet runtime `overrides/vendor/build.prop` carries the same values).
- The composer reports `OutputType.HDR10` for display configurations when the
  host EDID advertises HDR10, so `Display` modes carry `supportedHdrTypes=[2]`,
  `supportedColorModes` includes the wide/HDR modes, and app configurations
  receive `hdr widecg`.
- `android/framework/0020-droidloom-hdr-sdr-ratio.patch` publishes
  `Display.getHdrSdrRatio()` and its change listener: 1.0 with no HDR layers,
  then updated from SurfaceFlinger's HDR layer-info listener (Coolapk's HDR
  test layer requests ratio 5.0), capped by panel peak luminance over the
  203-nit SDR reference.
- SurfaceFlinger maps linear `AB30` composition targets to
  `PIXEL_FORMAT_RGBA_1010102` (commit `203c290`) so 10-bit client composition
  no longer fails with `BAD_VALUE` while Coolapk is in parallel view.
- Verified on the tablet via Coolapk `设置 → 图片设置 → HDR检测 → 开始HDR测试`:
  the page reports `HDR / Wide Color Gamut / HDR/SDR`, `HDR10`, ratio `5.0`,
  shows the success message, and the HDR box draws `COOLAPK HDR`.

### 3. `debug.renderengine.backend=skiavkthreaded` was a regression — do not enable

A custom experiment set `debug.renderengine.backend=skiavkthreaded` in the vendor build.prop / `droidloom_arm64.mk`. On this Turnip/msm setup that forces SurfaceFlinger's threaded `GaneshVkRenderEngine`; the render engine crashes in its destructor every ~2 min:

```
FORTIFY: pthread_mutex_lock called on a destroyed mutex
#04 /vendor/lib64/hw/vulkan.freedreno.so
#06 surfaceflinger (GrAHardwareBufferUtils::delete_vk_image(void*)+56)
#07 android::renderengine::skia::GaneshBackendTexture::~GaneshBackendTexture()
#12 android::renderengine::skia::SkiaRenderEngine::~SkiaRenderEngine()
#13 android::renderengine::skia::GaneshVkRenderEngine::~GaneshVkRenderEngine()
#14 RenderEngineThreaded::threadMain
```

The resulting SurfaceFlinger restarts caused framework restarts, app exits/freezes, and compositor colour anomalies. Removing the property restores the default `Threaded RenderEngine with SkiaGL Backend (Ganesh)` and stops the crash loop. Therefore this fork does **not** carry the `skiavkthreaded` line; the runtime override at `/usr/lib/droidloom/runtime/overrides/vendor/build.prop` must not set it.

### 4. Runtime helpers (`contrib/y900/`)

- `wrappers/tb522fu-droidloomd`: checksum-gated wrapper passing `--supervisor` to the patched aarch64 supervisor; falls back to packaged binaries after a package update.
- `wrappers/tb522fu-droidloom-window`: checksum-gated wrapper selecting the patched presenter (back button / wide colour) and falling back to the packaged presenter.
- The v75 rebase carries the Y900 memory-limiter/cgroup/`/proc` patches in `runtime/droidloom-supervisor` and ships `packaging/compat/lmkd-real.rc` in the image package's runtime tree. The old `droidloom-y900-memlimiter-poc` package and its `55-memlimiter-poc.conf` drop-in are obsolete; use `/usr/lib/droidloom/current/compat/lmkd-real.rc` for real LMKD and remove the old package/drop-in.
- `monet/`: Dux/DMS Matugen → Android Monet bridge:
  - `droidloom-matugen-theme` + user units (`ThemeManagerService` settings payload from `dms-colors.json`); inactive on this Android 17 image because it has no `ThemeManagerService`.
  - `droidloom-monet-overlay` root script fabricating `com.android.shell:DroidloomMonet` via `cmd overlay fabricate` / `enable`; `install-root-overlay.sh` installs it plus `palette-gen/` build output (`droidloom-monet-palette`).
  - Reads the newest `~/.cache/dms/dms-colors.json` / `~/.local/state/dms/dms-colors.json` for all 49 semantic roles × light/dark (98 items) and reads `~/.config/dms/settings.json` (`matugenScheme`, `matugenSpec`, `matugenContrast`) plus the seed for the Go helper. The helper mirrors DMS `core/internal/matugen/spec.go` (dux-go) and emits the 13 tones × 5 palettes (`system_accent1/2/3`, `system_neutral1/2`) and 10 `system_palette_key_color_*` resources, for 173 framework resources in total. Current seed `#d89133` / `scheme-tonal-spot` / `dms`: 173/173 `cmd overlay lookup` values match the generated XML.
  - Settings/Compose apps follow the semantic roles live (palette changes recreate them without a restart); Play Store 55's server-driven home feed selects its own baseline Material theme (`bszc` `MATERIAL` instead of `MATERIAL_DYNAMIC_COLOR`) and stays Google blue even though `com.android.vending:color/sud_system_*` resolves through the overlay.
  - `overlay/droidloom-monet-overlay.path` watches the palette and DMS settings files; `overlay/droidloom-monet-overlay.timer` retries every 15s because a full DroidLoom cell restart loses the fabricated overlay until the next sync. Both path and timer are enabled.
- Adaptive icon shape is set in the vendor static RRO `android/device/droidloom_arm64/framework-display-overlay/res/values/config.xml` (`config_icon_mask` circular path). `AdaptiveIconDrawable` and SettingsLib's `AdaptiveIconShapeDrawable` (Settings category tiles) both read this framework string; no `services.jar` icon mask or per-icon shell mask is used. For existing 0.1.0-67 images, bind-mount the rebuilt `DroidloomFrameworkDisplayOverlay.apk` over `/vendor/overlay/DroidloomFrameworkDisplayOverlay.apk` via `/etc/droidloom/cell.json` (`android_file_overrides`) so it applies at boot before system_server and survives app installs/updates and cell restarts.
- `droidloom-gui` (upstream release 68/69+) is the host management window for Start/Stop/Restart, Android app list and per-app actions; release 67 runtime does not ship it. Upstream `droidloom-gui-0.1.0-71-aarch64.pkg.tar.zst` is cached in `private/build/tb522fu-loom7/cp91/droidloom-gui-20261224/` and registered in `y900-local-pkgs/inventory.json`.
- `idle-stop/`: optional `droidloom-idle-stop` script + systemd timer to stop Android after 300s with no Android window (keeps running while MPRIS `droidloom_*` is active); not enabled by default.
- `systemd/50-tb522fu-hwrng.conf`, `55-tb522fu-titlebar.conf`: drop-ins pointing DroidLoom services at the wrappers.
- `fonts/title-fonts.conf`: font fallback config for the presenter title bar.
- `network/`: `tb522fu-droidloom-route` and sing-box TUN configuration used to isolate cell traffic via the local proxy.
- `tools/audit.sh`, `tools/acceptance.py`: read-only runtime audit and port acceptance harness.
- `FINDINGS-hwrng.md`: original prng_seeder finding.

### 5. Parallel view / ActivityEmbedding (Settings & WeChat)

- **Supervisor** (`runtime/droidloom-supervisor/src/identity.rs`): enables
  `persist.wm.extensions.activity_embedding_guard_with_android_15=false`,
  `persist.settings.large_screen_opt.enabled=true` and `persist.sys.app.layout=tablet`
  for the Y900 tablet. This activates ActivityEmbedding for apps with native rules:
  AOSP Settings and WeChat 8.0.81 show two embedded panes
  ([Settings](screenshots/parallel-settings.png), [WeChat](screenshots/parallel-wechat.png)).
- **WeChat split touch**: patched `/usr/lib/droidloom/runtime/lib64/libinputflinger.so`
  at offset `0x3cd670` (`bl injectInputEventToApplication@plt` → `bl injectInputEvent`)
  so host input uses display hit-testing and reaches both TaskFragment windows;
  original/patched SHA-256 `c01c0ad9…` → `3b51b58b…`.
- **`DroidloomInput` stderr-lock crash fix**: rebuilt
  `libinputflinger.so` (release `y900-inputflinger-20261224`, SHA-256
  `90c827c5…`) replaces window-policy `eprintln!` with a raw `libc::write(2)`
  logger, avoiding a `RefCell already borrowed` abort when `libinputflinger.so`
  and `libinput.so` interpose duplicate Rust std stderr symbols; it keeps the
  WeChat split touch patch and is installed through a `cell.json` override.
  See [`inputflinger/README.md`](inputflinger/README.md).
- **Draggable divider**: `cell.json` override of `/system_ext/framework/androidx.window.extensions.jar`
  with a smali-patched jar (SHA-256 `312db5ea…`): draggable divider defaults, interactive-divider
  gate bypassed, 24dp touch strip + 4dp centered handle, and decor surface owner moved to the
  secondary container. Full details, patch bytes and rollback: [`wechat-split/README.md`](wechat-split/README.md).
- **Boundary**: only apps that declare ActivityEmbedding rules (Settings, WeChat) split.
  QQ 9.3.95 has no embedding rules; ZUI-style system-defined parallel view requires patching
  `services.jar`/`ActivityTaskManager`/`ActivityEmbeddingController` and rebuilding oat — not implemented.

### 6. QQ / WeChat tablet login

- WeChat and QQ run under the Y900 tablet identity (`ro.product.characteristics=tablet`,
  `persist.sys.app.layout=tablet`, `ro.product.marketname=Lenovo Legion Y900 13`, density 400).
- WeChat tablet login and split-screen are verified in
  [`screenshots/parallel-wechat.png`](screenshots/parallel-wechat.png).
- QQ tablet login is verified in [`screenshots/qq-tablet-login.png`](screenshots/qq-tablet-login.png):
  QQ's 登录设备管理 shows `TB522FU` as 本机, with the phone (`PLG110`) and Linux desktop
  (`CachyOS-GPD`) listed 当前在线; device identifiers are masked in the source screenshot.
- No QR codes, account credentials or chat content are stored in this repository.

### 7. THP runtime policy persistence

The kernel still defaults to `TRANSPARENT_HUGEPAGE_ALWAYS`; previously the
runtime switch to `madvise` was lost on reboot. `systemd/tb522fu-thp-madvise.service`
is a oneshot unit that writes `madvise` to
`/sys/kernel/mm/transparent_hugepage/enabled` during early boot and stays
`active (exited)` as a marker. On the board it is enabled and verified:
`always [madvise] never`. Rollback is `echo always > .../enabled` and
`systemctl disable --now tb522fu-thp-madvise.service`.

### 8. DroidLoom host-side memory pressure policy

Android's LMKD endpoint in DroidLoom is `droidloom-lmkd-compat`, an explicitly
non-killing protocol stub. To cover real host memory pressure without imposing
`memory.max`/`memory.high` on DroidLoom (kept `max` for games like Genshin),
`memory-pressure/droidloom-memory-pressure` runs as a root systemd service:

- Samples every 5 s: `/proc/pressure/memory` (`some`/`full`), `MemAvailable`,
  DroidLoom cgroup `memory.current` (`/sys/fs/cgroup/system.slice/droidloomd.service/supervisor`).
- Requires sustained pressure (default 2 samples) and DroidLoom holding at
  least the computed `min_group_mb`. Defaults scale with `MemTotal` (so
  12+256 units do not use the 16GB reference thresholds): available trigger
  `11%` clamped 768..1536 MiB, severe `4%` clamped 256..512 MiB, min group
  `8%` clamped 512..1024 MiB; explicit `DROIDLOOM_MP_*` overrides still win.
- Action: `nsenter --target <host system_server pid> ... /system/bin/am kill-all`
  (Android ActivityManager's safe cached/background process kill; foreground
  games/visible apps are not cached processes and are preserved). 30 s cooldown
  limits thrashing; failures/absence of the cell are logged and skipped.
- Tunables: `DROIDLOOM_MP_INTERVAL`, `_SAMPLES`, `_PSI_SOME`, `_PSI_FULL`,
  `_AVAILABLE_MB`, `_SEVERE_MB`, `_MIN_GROUP_MB`, `_COOLDOWN`, `_DRY_RUN`,
  `_ONCE`.
- Board install: `/usr/local/libexec/droidloom-memory-pressure` +
  `/etc/systemd/system/droidloom-memory-pressure.service`, enabled and active.
  Dry-run forced-pressure check identified host `system_server` pid and emitted
  `would run am kill-all via nsenter target=...`; normal live sample was idle
  (`avail≈4825 MiB, PSI some=0.41, droidloom≈4981 MiB`) and killed nothing.

### 9. Host view of Android shared storage (`runtime/droidloom-sdcardfs`)

`droidloom-sdcardfs` is a small root FUSE bridge that exposes the cell's
`/sdcard` backing (`.../data/media/0`) at `/run/droidloom-sdcard`, with
`~/DroidLoom/SDCard` as a stable symlink. Host code sees every entry as the
host user, while the bridge writes the ownership Android expects:

- files under `Android/data/<pkg>` and `Android/obb/<pkg>` inherit the package
  UID/GID (for example QQ `10114:1078`);
- other shared-storage files get MediaProvider's UID and the parent directory
  group (for example `10082:1023`);
- `Download`, `Pictures`, `Documents`, `Music`, `Movies` remain symlinks to the
  already-shared host XDG folders, matching Android's overlaid view.

Build and deploy:

```sh
cargo build --release --target aarch64-unknown-linux-gnu -p droidloom-sdcardfs
sudo install -m 0755 target/aarch64-unknown-linux-gnu/release/droidloom-sdcardfs \
  /usr/local/libexec/tb522fu-droidloom-sdcardfs
sudo install -m 0644 contrib/y900/sdcardfs/tb522fu-droidloom-sdcardfs.service \
  /etc/systemd/system/tb522fu-droidloom-sdcardfs.service
sudo install -D -m 0644 contrib/y900/sdcardfs/70-tb522fu-sdcardfs.conf \
  /etc/systemd/system/droidloomd.service.d/70-tb522fu-sdcardfs.conf
sudo systemctl daemon-reload && sudo systemctl enable --now tb522fu-droidloom-sdcardfs
```

Dux Files bookmarks (user config `~/.config/dfiles/bookmarks.json`) include
`DroidLoom 存储` (`/run/droidloom-sdcard`) and per-app shortcuts for QQ,
WeChat and Coolapk. App icons are extracted from the installed APKs into
`~/.local/share/icons/hicolor/192x192/apps/droidloom-*.png`.

Host-originated creates, writes, renames and deletes through the bridge are
queued and sent to Android's framework as `MEDIA_SCAN`; `DroidloomMediaScan`
calls `MediaProvider.scan_file` for each changed `/storage/emulated/0/...`
path, so gallery and media indexes update within a second. Writes to the five
host-shared XDG folders are handled by the supervisor's existing media watcher.

## Verification performed

- Supervisor identity/unit tests and hwrng node verified inside the cell (`/dev/hw_random` 0400 1092:1092, `prng_seeder` starts, host `/dev/hwrng` untouched).
- Presenter builds and unit tests: title-bar hit box, back-button state machine, placement, touch routing, 10-bit format selection, colour dataspace tests (host/tree build as recorded in `droidloom-port/frame-back/evidence/` and board aarch64 build).
- Cell restart with `debug.renderengine.backend` removed: `Threaded RenderEngine with SkiaGL Backend (Ganesh)`, zero `RenderEngine` crashes after restart (previously 38 crashes in the crash buffer, every ~2 minutes).
- Monet overlay: re-applies after cell restart; path + 15s timer active; 173 resource overrides (98 semantic + 65 tonal + 10 palette key colours); verified in Settings light/dark and live palette swaps; Play Store home remains on its server-selected baseline theme.
- Panel/window: density 400, Settings renders coherent dark/light Monet themes; adaptive icon shape is switched to `config_icon_mask` circle in `DroidloomFrameworkDisplayOverlay` (board validation pending when Y900 is online; Settings `AdaptiveIconShapeDrawable` reads the same resource).
