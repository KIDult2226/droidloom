# Parallel view / ActivityEmbedding on Y900

DroidLoom `0.1.0-66` / Android 17 (base `15885347`) on Lenovo Y900 / TB522FU.

## What enables the split

The Y900 supervisor already sets the tablet identity and ActivityEmbedding
properties in `runtime/droidloom-supervisor/src/identity.rs`:

- `persist.wm.extensions.activity_embedding_guard_with_android_15=false`
- `persist.settings.large_screen_opt.enabled=true`
- `persist.sys.app.layout=tablet`

This activates ActivityEmbedding for apps that carry their own rules. Verified
with AOSP Settings (`SettingsHomepageActivity` + `Settings$NetworkDashboardActivity`
both `isEmbedded=true`) and WeChat 8.0.81 (`LauncherUI` + `ChattingUI` split with
a draggable divider).

Only apps with native ActivityEmbedding rules/properties split this way. QQ 9.3.95
has neither, so ZUI-style system-defined parallel view for QQ is **not**
implemented: it would require changing `services.jar`
(`ActivityTaskManager`/`ActivityEmbeddingController`) and rebuilding its oat,
which is not part of this fork.

## WeChat split touch fix (`libinputflinger.so`)

`DroidloomTaskBackend.Snapshot` publishes only the top non-finishing activity's
input application token. In an ActivityEmbedding task the top activity was the
right-pane `EmptyActivity`, so application-token-targeted injection only reached
the right pane and left-pane host taps were dropped (`adb shell input tap` worked
because it hit-tests the display).

A 4-byte ARM64 patch in `DroidloomInput::inject` at file offset `0x3cd670`:

| | bytes (file order) | instruction | target |
| --- | --- | --- | --- |
| before | `c4 fa 04 94` | `bl InputDispatcher::injectInputEventToApplication@plt` | `0x9404fac4` |
| after | `11 af 01 94` | `bl InputDispatcher::injectInputEvent` | `0x9401af11` (`0x4392b4`) |

The first five ABI arguments are the same; injected input now goes through
normal display hit-testing/focus so both TaskFragment windows receive touch.

- Install path: `/usr/lib/droidloom/runtime/lib64/libinputflinger.so`
- Original SHA-256: `c01c0ad92b56dd45dcb9998274e91811f8bca1208b8b02c374a0ba0526dac800`
- Patched SHA-256: `3b51b58b6f667162bbb718135271384bbb51966cd99c1b641b7b25269c0e5ee7`
- Backup before patching: `/home/kidult226/.local/state/y900/droidloom-wechat221-backup/libinputflinger.orig.so`

Example patch application after verifying the original SHA-256:

```sh
printf '\x11\xaf\x01\x94' | dd of=/path/to/libinputflinger.so bs=1 seek=$((0x3cd670)) conv=notrunc
```

The Dec 24 logging-fix rebuild includes this patch and is released as
`y900-inputflinger-20261224` (`SHA-256 90c827c5…`); it is installed via a
`/etc/droidloom/cell.json` override instead of modifying the runtime file.
See [`../inputflinger/README.md`](../inputflinger/README.md). The offset and
hashes above describe the Dec 17 directly-patched runtime copy.

## Draggable divider (`androidx.window.extensions.jar` override)

DroidLoom loads `/system_ext/framework/androidx.window.extensions.jar` for
ActivityEmbedding. `/etc/droidloom/cell.json` overrides it with a patched copy
at `/usr/lib/droidloom/current/framework-ext/androidx.window.extensions.jar`.
Back up `cell.json` before changing the override (Y900 backup:
`/home/kidult226/.local/state/y900/droidloom-embedding218-backup/cell.json.orig`).

Patched jar SHA-256 (v4): `312db5ea3c96a5217eefaee30b6f0ea676ee2cc2b69b9ecbd2b1244e453c9427`
(v3 `d4ff5ec3…` used a translucent divider and crashed Settings' AndroidX
`EmbeddingAdapter` with `Divider color must be opaque`).

Smali changes in the override jar:

1. `SplitAttributes.<init>`: when divider attributes are null, inject a
   draggable default (`DIVIDER_TYPE_DRAGGABLE`, `widthDp=4`, min/max ratios
   0.2/0.8, color `0xFF666666`, allow drag to fullscreen).
2. `DividerPresenter` (`getBoundsOffsetForDivider`, `updateDivider`): bypass the
   `activityEmbeddingInteractiveDividerFlag()` gate so Android 17 interactive
   divider handling runs on this image.
3. `DividerPresenter$Renderer.drawDragHandle`: handle button width equals the
   4dp divider stripe, centered at the line edge with `ImageView.ScaleType.CENTER`
   (keeps the AOSP 4×48dp pill inside the stripe); handle click/focus disabled;
   the `mDividerLayout` root gets the same listener so the full-height 24dp touch
   strip starts dragging.
4. `DividerPresenter.updateDivider`: decor surface owner changed from primary to
   secondary container so `Embedded{AE Divider}` sits above both TaskFragment
   windows and receives the 24dp touch strip instead of the apps' expanded
   touchable regions.

Rollback: restore the pre-override jar/cell.json and restart `droidloom.service`.

## Screenshots

- [Android Settings two-pane](../screenshots/parallel-settings.png) — `SettingsHomepageActivity` + `Settings$NetworkDashboardActivity`
- [WeChat parallel view](../screenshots/parallel-wechat.png) — WeChat tablet mode with left navigation + right Settings pane
- [DroidLoom overview](../screenshots/overview.png) — Settings and PiliPlus as separate Wayland windows tiled in niri + Dux
