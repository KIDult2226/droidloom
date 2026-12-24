/* Copyright 2026 Droidloom. SPDX-License-Identifier: GPL-3.0-or-later */
package com.android.systemui.drag;

import android.accessibilityservice.AccessibilityService;
import android.content.ContentResolver;
import android.content.Context;
import android.content.Intent;
import android.graphics.Bitmap;
import android.graphics.Rect;
import android.hardware.HardwareBuffer;
import android.os.Handler;
import android.os.Looper;
import android.provider.Settings;
import android.util.Log;
import android.view.accessibility.AccessibilityEvent;
import android.view.accessibility.AccessibilityNodeInfo;
import android.view.accessibility.AccessibilityWindowInfo;
import com.android.systemui.clipboard.DragBridge;
import java.io.File;
import java.io.FileOutputStream;
import org.json.JSONArray;
import org.json.JSONObject;

/**
 * Captures a window screenshot for the presenter's long-press drag helper.
 *
 * Chat applications commonly hide their view hierarchy from accessibility
 * services, so the service only needs the screenshot capability: the host
 * presenter decides whether the touch is on text or an image and starts the
 * drag itself.  No input monitor or accessibility node inspection is used.
 */
public final class SuperDragService extends AccessibilityService {
    private static final String TAG = "DroidloomSuperDrag";
    private static volatile SuperDragService sInstance;
    private final Handler main = new Handler(Looper.getMainLooper());

    public static void ensureEnabled(Context context) {
        try {
            ContentResolver resolver = context.getContentResolver();
            String full = context.getPackageName() + "/" + SuperDragService.class.getName();
            String shortName = context.getPackageName() + "/.drag.SuperDragService";
            String current = Settings.Secure.getString(
                    resolver, Settings.Secure.ENABLED_ACCESSIBILITY_SERVICES);
            boolean present = current != null
                    && (current.contains(full) || current.contains(shortName));
            if (!present) {
                String next = current == null || current.isEmpty() ? full : current + ":" + full;
                Settings.Secure.putString(
                        resolver, Settings.Secure.ENABLED_ACCESSIBILITY_SERVICES, next);
            }
            Settings.Secure.putInt(resolver, Settings.Secure.ACCESSIBILITY_ENABLED, 1);
            Log.i(TAG, "ensureEnabled present=" + present + " enabled="
                    + Settings.Secure.getInt(resolver, Settings.Secure.ACCESSIBILITY_ENABLED, 0));
        } catch (Throwable error) {
            Log.w(TAG, "ensureEnabled failed: " + error);
        }
    }

    @Override protected void onServiceConnected() {
        super.onServiceConnected();
        sInstance = this;
        Log.i(TAG, "screenshot provider connected");
    }

    @Override public boolean onUnbind(Intent intent) {
        if (sInstance == this) sInstance = null;
        return super.onUnbind(intent);
    }

    @Override public void onDestroy() {
        if (sInstance == this) sInstance = null;
        super.onDestroy();
    }

    @Override public void onAccessibilityEvent(AccessibilityEvent event) { }

    @Override public void onInterrupt() { }

    public static void requestCapture(String id, long task, double nx, double ny) {
        SuperDragService service = sInstance;
        if (service == null) {
            Log.w(TAG, "capture requested before service connected id=" + id);
            return;
        }
        service.main.post(() -> service.capture(id, task, nx, ny));
    }

    private static long area(Rect bounds) {
        return (long) bounds.width() * (long) bounds.height();
    }

    private static final class Hint {
        final String kind;
        final String text;
        final Rect bounds;

        Hint(String kind, String text, Rect bounds) {
            this.kind = kind;
            this.text = text;
            this.bounds = bounds;
        }
    }

    private static boolean isTextNode(AccessibilityNodeInfo node, String cls, String text) {
        if (text.isEmpty()) return false;
        return cls.contains("TextView") || cls.contains("Text");
    }

    private static boolean isImageNode(AccessibilityNodeInfo node, String cls, String desc) {
        String lower = desc.toLowerCase(java.util.Locale.ROOT);
        boolean named = desc.contains("图片") || desc.contains("照片")
                || lower.contains("image") || lower.contains("photo");
        Rect bounds = new Rect();
        node.getBoundsInScreen(bounds);
        if (bounds.width() <= 0 || bounds.height() <= 0) return false;
        if (named) return bounds.width() >= 96 && bounds.height() >= 96;
        return cls.contains("ImageView") && bounds.width() >= 160 && bounds.height() >= 160;
    }

    private static void walkNodes(AccessibilityNodeInfo root, int px, int py, Rect window,
            Hint[] bestText, long[] bestTextArea, Hint[] bestImage, long[] bestImageArea) {
        if (root == null) return;
        Rect bounds = new Rect();
        root.getBoundsInScreen(bounds);
        boolean contains = bounds.contains(px, py) && root.isVisibleToUser();
        if (contains) {
            String cls = String.valueOf(root.getClassName());
            CharSequence textValue = root.getText();
            String text = textValue == null ? "" : textValue.toString().trim();
            CharSequence descValue = root.getContentDescription();
            String desc = descValue == null ? "" : descValue.toString().trim();
            boolean editable = root.isEditable() || cls.endsWith("EditText");
            long area = area(bounds);
            if (!editable && area > 0) {
                if (isTextNode(root, cls, text) && area <= bestTextArea[0]) {
                    bestTextArea[0] = area;
                    bestText[0] = new Hint("text", text, new Rect(bounds));
                }
                if (text.isEmpty() && isImageNode(root, cls, desc) && area <= bestImageArea[0]) {
                    bestImageArea[0] = area;
                    bestImage[0] = new Hint("image", null, new Rect(bounds));
                }
            }
        }
        int count = root.getChildCount();
        for (int i = 0; i < count; i++) {
            AccessibilityNodeInfo child = root.getChild(i);
            if (child != null) {
                walkNodes(child, px, py, window, bestText, bestTextArea, bestImage, bestImageArea);
            }
        }
    }

    private Hint findHint(AccessibilityWindowInfo window, double nx, double ny) {
        try {
            Rect bounds = new Rect();
            window.getBoundsInScreen(bounds);
            if (bounds.width() <= 0 || bounds.height() <= 0) return null;
            int px = bounds.left + (int) Math.round(nx * Math.max(0, bounds.width() - 1));
            int py = bounds.top + (int) Math.round(ny * Math.max(0, bounds.height() - 1));
            AccessibilityNodeInfo root = window.getRoot();
            if (root == null) return null;
            Hint[] bestText = new Hint[1];
            Hint[] bestImage = new Hint[1];
            long[] bestTextArea = {Long.MAX_VALUE};
            long[] bestImageArea = {Long.MAX_VALUE};
            walkNodes(root, px, py, bounds, bestText, bestTextArea, bestImage, bestImageArea);
            return bestText[0] != null ? bestText[0] : bestImage[0];
        } catch (Throwable error) {
            Log.w(TAG, "hint lookup failed: " + error);
            return null;
        }
    }

    private void capture(String id, long task, double nx, double ny) {
        AccessibilityWindowInfo target = null;
        long targetArea = -1;
        try {
            for (AccessibilityWindowInfo window : getWindows()) {
                if (window == null || window.getType() != AccessibilityWindowInfo.TYPE_APPLICATION) {
                    continue;
                }
                Rect bounds = new Rect();
                window.getBoundsInScreen(bounds);
                if (bounds.width() <= 0 || bounds.height() <= 0) continue;
                if (task > 0 && window.getTaskId() == task) {
                    long current = area(bounds);
                    if (current > targetArea) {
                        target = window;
                        targetArea = current;
                    }
                }
            }
            if (target == null) {
                for (AccessibilityWindowInfo window : getWindows()) {
                    if (window != null && window.isActive()
                            && window.getType() == AccessibilityWindowInfo.TYPE_APPLICATION) {
                        target = window;
                        break;
                    }
                }
            }
        } catch (Throwable error) {
            Log.w(TAG, "window lookup failed: " + error);
        }
        if (target == null) {
            Log.w(TAG, "no window for capture id=" + id + " task=" + task);
            return;
        }
        final int windowId = target.getId();
        final Hint hint = findHint(target, nx, ny);
        final Rect windowBounds = new Rect();
        target.getBoundsInScreen(windowBounds);
        takeScreenshotOfWindow(windowId, command -> main.post(command), new TakeScreenshotCallback() {
            @Override public void onSuccess(ScreenshotResult result) {
                Bitmap bitmap = null;
                try (HardwareBuffer buffer = result.getHardwareBuffer()) {
                    Bitmap hardware = Bitmap.wrapHardwareBuffer(buffer, result.getColorSpace());
                    if (hardware != null) bitmap = hardware.copy(Bitmap.Config.ARGB_8888, false);
                } catch (Throwable error) {
                    Log.w(TAG, "screenshot wrap failed: " + error);
                }
                if (bitmap == null) {
                    Log.w(TAG, "screenshot returned no bitmap id=" + id);
                    return;
                }
                File file = new File(getCacheDir(), "super-shot-" + id + ".png");
                try (FileOutputStream output = new FileOutputStream(file)) {
                    if (!bitmap.compress(Bitmap.CompressFormat.PNG, 100, output)) {
                        throw new java.io.IOException("PNG encode failed");
                    }
                    JSONObject metadata = new JSONObject()
                            .put("task", task)
                            .put("nx", nx)
                            .put("ny", ny)
                            .put("width", bitmap.getWidth())
                            .put("height", bitmap.getHeight());
                    if (hint != null && hint.bounds != null
                            && windowBounds.width() > 0 && windowBounds.height() > 0) {
                        double w = windowBounds.width();
                        double h = windowBounds.height();
                        JSONArray normalized = new JSONArray()
                                .put((hint.bounds.left - windowBounds.left) / w)
                                .put((hint.bounds.top - windowBounds.top) / h)
                                .put((hint.bounds.right - windowBounds.left) / w)
                                .put((hint.bounds.bottom - windowBounds.top) / h);
                        metadata.put("hint", hint.kind);
                        metadata.put("hintBounds", normalized);
                        if (hint.text != null && !hint.text.isEmpty()) {
                            metadata.put("hintText", hint.text);
                        }
                    }
                    DragBridge.getInstance().sendSuperShot(id, metadata.toString(), file);
                    Log.i(TAG, "captured id=" + id + " task=" + task
                            + " " + bitmap.getWidth() + "x" + bitmap.getHeight());
                } catch (Throwable error) {
                    file.delete();
                    Log.w(TAG, "capture send failed: " + error);
                } finally {
                    bitmap.recycle();
                }
            }

            @Override public void onFailure(int errorCode) {
                Log.w(TAG, "screenshot failed id=" + id + " error=" + errorCode);
            }
        });
    }
}
