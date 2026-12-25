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
import android.os.ParcelFileDescriptor;
import android.provider.Settings;
import android.util.Log;
import android.view.accessibility.AccessibilityEvent;
import android.view.accessibility.AccessibilityNodeInfo;
import android.view.accessibility.AccessibilityWindowInfo;
import com.android.systemui.clipboard.DragBridge;
import java.io.File;
import java.io.FileInputStream;
import java.io.FileOutputStream;
import java.io.InputStream;
import java.io.OutputStream;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import org.json.JSONArray;
import org.json.JSONObject;

/**
 * Captures exact TextView/ImageView content when the app's framework hook can
 * provide it, and falls back to a window screenshot otherwise.
 */
public final class SuperDragService extends AccessibilityService {
    private static final String TAG = "DroidloomSuperDrag";
    private static final long EXACT_TIMEOUT_MS = 700;
    private static final long MAX_EXACT_BYTES = 128L * 1024 * 1024;
    private static volatile SuperDragService sInstance;
    private final Handler main = new Handler(Looper.getMainLooper());
    private final ExecutorService queryWorker = Executors.newCachedThreadPool(r -> {
        Thread thread = new Thread(r, "droidloom-superdrag-query");
        thread.setDaemon(true);
        return thread;
    });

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
        Log.i(TAG, "content provider connected");
    }

    @Override public boolean onUnbind(Intent intent) {
        if (sInstance == this) sInstance = null;
        return super.onUnbind(intent);
    }

    @Override public void onDestroy() {
        if (sInstance == this) sInstance = null;
        queryWorker.shutdownNow();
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

    private static final class ExactContent {
        static final int TEXT = 1;
        static final int IMAGE = 2;
        final int kind;
        final String text;
        final File image;
        final String name;
        final String mime;
        final String preview;
        final Rect bounds;

        private ExactContent(int kind, String text, File image, String name, String mime,
                String preview, Rect bounds) {
            this.kind = kind;
            this.text = text;
            this.image = image;
            this.name = name;
            this.mime = mime;
            this.preview = preview;
            this.bounds = bounds;
        }

        static ExactContent text(String text, Rect bounds) {
            return new ExactContent(TEXT, text, null, null, null, null, bounds);
        }

        static ExactContent image(File image, String name, String mime, String preview,
                Rect bounds) {
            return new ExactContent(IMAGE, null, image, name, mime, preview, bounds);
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

    private static String packageNameOf(AccessibilityWindowInfo window) {
        try {
            AccessibilityNodeInfo root = window.getRoot();
            if (root != null) {
                CharSequence name = root.getPackageName();
                if (name != null && name.length() > 0) return name.toString();
            }
        } catch (Throwable error) {
            Log.w(TAG, "window package lookup failed: " + error);
        }
        return null;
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
        final String packageName = packageNameOf(target);
        final Rect windowBounds = new Rect();
        target.getBoundsInScreen(windowBounds);
        queryWorker.execute(() -> {
            final ExactContent exact = getExactContent(packageName, id);
            main.post(() -> takeShot(id, task, nx, ny, windowId, windowBounds, hint, exact));
        });
    }

    private ExactContent getExactContent(String packageName, String id) {
        SuperDragCallbackProvider.Captured captured = packageName == null ? null
                : SuperDragCallbackProvider.getContent(packageName, EXACT_TIMEOUT_MS);
        if (captured == null && packageName == null) {
            captured = SuperDragCallbackProvider.getLatestContent(EXACT_TIMEOUT_MS, 5000);
        }
        if (captured == null) return null;
        File exactFile = null;
        try {
            Rect bounds = new Rect(captured.left, captured.top, captured.right, captured.bottom);
            if (bounds.width() <= 0 || bounds.height() <= 0) bounds = null;
            if (captured.kind == ExactContent.TEXT && captured.text != null
                    && !captured.text.isEmpty()) {
                return ExactContent.text(captured.text, bounds);
            }
            if (captured.kind == ExactContent.IMAGE && captured.file != null) {
                exactFile = new File(getCacheDir(), "super-exact-" + id + ".png");
                long total = 0;
                try (InputStream input = new FileInputStream(captured.file.getFileDescriptor());
                        OutputStream output = new FileOutputStream(exactFile)) {
                    byte[] buffer = new byte[65536];
                    int n;
                    while ((n = input.read(buffer)) >= 0) {
                        total += n;
                        if (total > MAX_EXACT_BYTES) {
                            throw new java.io.IOException("exact image too large");
                        }
                        output.write(buffer, 0, n);
                    }
                }
                if (exactFile.length() <= 0) {
                    throw new java.io.IOException("empty exact image");
                }
                String name = captured.name == null || captured.name.isEmpty()
                        ? "super-image.png" : captured.name;
                String mime = captured.mime == null || captured.mime.isEmpty()
                        ? "image/png" : captured.mime;
                String preview = DragBridge.makePreview(exactFile);
                ExactContent result = ExactContent.image(exactFile, name, mime, preview, bounds);
                exactFile = null;
                return result;
            }
        } catch (Throwable error) {
            Log.w(TAG, "exact content failed: " + error);
        } finally {
            if (captured.file != null) {
                try { captured.file.close(); } catch (Throwable ignored) { }
            }
            if (exactFile != null) exactFile.delete();
        }
        return null;
    }

    private static void putNormalizedBounds(JSONObject metadata, Rect bounds, Rect windowBounds)
            throws Exception {
        if (bounds == null || windowBounds.width() <= 0 || windowBounds.height() <= 0) return;
        double w = windowBounds.width();
        double h = windowBounds.height();
        double left = Math.max(0.0, Math.min(1.0, (bounds.left - windowBounds.left) / w));
        double top = Math.max(0.0, Math.min(1.0, (bounds.top - windowBounds.top) / h));
        double right = Math.max(0.0, Math.min(1.0, (bounds.right - windowBounds.left) / w));
        double bottom = Math.max(0.0, Math.min(1.0, (bounds.bottom - windowBounds.top) / h));
        if (right <= left || bottom <= top) return;
        metadata.put("hintBounds", new JSONArray().put(left).put(top).put(right).put(bottom));
    }

    private void takeShot(String id, long task, double nx, double ny, int windowId,
            Rect windowBounds, Hint hint, ExactContent exact) {
        takeScreenshotOfWindow(windowId, command -> main.post(command), new TakeScreenshotCallback() {
            @Override public void onSuccess(ScreenshotResult result) {
                Bitmap bitmap = null;
                File file = null;
                File exactFile = exact == null ? null : exact.image;
                try (HardwareBuffer buffer = result.getHardwareBuffer()) {
                    Bitmap hardware = Bitmap.wrapHardwareBuffer(buffer, result.getColorSpace());
                    if (hardware != null) bitmap = hardware.copy(Bitmap.Config.ARGB_8888, false);
                } catch (Throwable error) {
                    Log.w(TAG, "screenshot wrap failed: " + error);
                }
                if (bitmap == null) {
                    if (exactFile != null) exactFile.delete();
                    Log.w(TAG, "screenshot returned no bitmap id=" + id);
                    return;
                }
                try {
                    file = new File(getCacheDir(), "super-shot-" + id + ".png");
                    try (FileOutputStream output = new FileOutputStream(file)) {
                        if (!bitmap.compress(Bitmap.CompressFormat.PNG, 100, output)) {
                            throw new java.io.IOException("PNG encode failed");
                        }
                    }
                    JSONObject metadata = new JSONObject()
                            .put("task", task)
                            .put("nx", nx)
                            .put("ny", ny)
                            .put("width", bitmap.getWidth())
                            .put("height", bitmap.getHeight());
                    if (hint != null && hint.bounds != null
                            && windowBounds.width() > 0 && windowBounds.height() > 0) {
                        metadata.put("hint", hint.kind);
                        putNormalizedBounds(metadata, hint.bounds, windowBounds);
                        if (hint.text != null && !hint.text.isEmpty()) {
                            metadata.put("hintText", hint.text);
                        }
                    }
                    if (exact != null) {
                        if (exact.kind == ExactContent.TEXT) {
                            metadata.put("exactText", exact.text);
                            if (exact.bounds != null) {
                                metadata.put("hint", "text");
                                putNormalizedBounds(metadata, exact.bounds, windowBounds);
                            }
                        } else if (exact.kind == ExactContent.IMAGE && exactFile != null) {
                            metadata.put("exactImage", true);
                            metadata.put("exactName", exact.name);
                            metadata.put("exactMime", exact.mime);
                            if (exact.preview != null) metadata.put("exactPreview", exact.preview);
                            if (exact.bounds != null) {
                                metadata.put("hint", "image");
                                putNormalizedBounds(metadata, exact.bounds, windowBounds);
                            }
                        }
                    }
                    DragBridge.getInstance().sendSuperShot(
                            id, metadata.toString(), file, exactFile,
                            exact == null ? null : exact.name,
                            exact == null ? null : exact.mime);
                    exactFile = null;
                    Log.i(TAG, "captured id=" + id + " task=" + task
                            + " " + bitmap.getWidth() + "x" + bitmap.getHeight()
                            + " exact=" + (exact == null ? "none"
                                    : exact.kind == ExactContent.TEXT ? "text" : "image"));
                } catch (Throwable error) {
                    if (file != null) file.delete();
                    if (exactFile != null) exactFile.delete();
                    Log.w(TAG, "capture send failed: " + error);
                } finally {
                    bitmap.recycle();
                    if (exactFile != null) exactFile.delete();
                }
            }

            @Override public void onFailure(int errorCode) {
                if (exact != null && exact.image != null) exact.image.delete();
                Log.w(TAG, "screenshot failed id=" + id + " error=" + errorCode);
            }
        });
    }
}
