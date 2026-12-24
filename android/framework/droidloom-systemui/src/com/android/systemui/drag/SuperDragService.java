/* Copyright 2026 Droidloom. SPDX-License-Identifier: GPL-3.0-or-later */
package com.android.systemui.drag;

import android.accessibilityservice.AccessibilityService;
import android.content.ClipData;
import android.content.ClipDescription;
import android.content.ComponentName;
import android.content.ContentResolver;
import android.content.Context;
import android.content.Intent;
import android.graphics.Bitmap;
import android.graphics.Rect;
import android.hardware.HardwareBuffer;
import android.hardware.input.InputManager;
import android.net.Uri;
import android.os.Handler;
import android.os.HandlerThread;
import android.os.Looper;
import android.os.SystemClock;
import android.os.SystemProperties;
import android.provider.Settings;
import android.util.Log;
import android.view.Display;
import android.view.InputChannel;
import android.view.InputDevice;
import android.view.InputEvent;
import android.view.InputEventReceiver;
import android.view.InputMonitor;
import android.view.MotionEvent;
import android.view.ViewConfiguration;
import android.view.accessibility.AccessibilityEvent;
import android.view.accessibility.AccessibilityNodeInfo;
import android.view.accessibility.AccessibilityWindowInfo;
import com.android.systemui.clipboard.DragBridge;
import java.io.File;
import java.io.FileOutputStream;
import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.util.List;
import java.util.Locale;

/**
 * System-wide long-press drag for DroidLoom app content.
 *
 * <p>A gesture-monitor spy window observes touchscreen input without taking it
 * from applications. After a long press stays on a text or image node, the
 * accessibility service snapshots that content; once the finger moves past
 * touch slop it pilfers the active touch (so the app receives ACTION_CANCEL)
 * and hands the payload to the existing Android &lt;-&gt; Wayland drag bridge as a
 * system-originated drag. Holding and releasing without moving leaves the
 * application's own long-press menu untouched.
 */
public final class SuperDragService extends AccessibilityService {
    public static final String ACTION_START_SYSTEM_DRAG =
            "com.android.droidloom.action.START_SYSTEM_DRAG";
    private static final String TAG = "DroidloomSuperDrag";
    private static final long INSPECT_DELAY_MS = 200;
    private static final long ARM_MARGIN_MS = 70;
    private static final int MAX_TEXT_BYTES = 512 * 1024;
    private static final int MAX_IMAGE_EDGE = 2048;

    private static final int KIND_NONE = 0;
    private static final int KIND_TEXT = 1;
    private static final int KIND_IMAGE = 2;

    private static volatile SuperDragService sInstance;

    private final Handler mainHandler = new Handler(Looper.getMainLooper());
    private HandlerThread inputThread;
    private Handler inputHandler;
    private InputMonitor monitor;
    private InputEventReceiver inputReceiver;

    private float density = 1f;
    private int touchSlop = 16;
    private long generation;
    private int dragSequence;
    private boolean down;
    private boolean pilfered;
    private boolean armReached;
    private boolean dragRequested;
    private boolean waitingForScreenshot;
    private float downX, downY;
    private float lastX, lastY;
    private Candidate candidate;
    private Runnable inspectTask;
    private Runnable armTask;

    public static void ensureEnabled(Context context) {
        if (!SystemProperties.getBoolean("ro.vendor.droidloom.surfaceflinger_tasks", false)) {
            return;
        }
        try {
            ComponentName component = new ComponentName(context, SuperDragService.class);
            ContentResolver resolver = context.getContentResolver();
            String raw = Settings.Secure.getStringForUser(resolver,
                    Settings.Secure.ENABLED_ACCESSIBILITY_SERVICES, 0);
            boolean present = false;
            if (raw != null && !raw.isEmpty()) {
                for (String entry : raw.split(":")) {
                    if (component.equals(ComponentName.unflattenFromString(entry))) {
                        present = true;
                        break;
                    }
                }
            }
            if (!present) {
                String entry = component.flattenToShortString();
                String next = raw == null || raw.isEmpty() ? entry : raw + ":" + entry;
                Settings.Secure.putStringForUser(resolver,
                        Settings.Secure.ENABLED_ACCESSIBILITY_SERVICES, next, 0);
            }
            Settings.Secure.putIntForUser(resolver, Settings.Secure.ACCESSIBILITY_ENABLED, 1, 0);
        } catch (Throwable error) {
            Log.w(TAG, "Unable to enable accessibility service", error);
        }
    }

    private static final class Candidate {
        int kind = KIND_NONE;
        String text;
        String packageName;
        int taskId;
        int windowId;
        Rect nodeBounds;
        Rect windowBounds;
        long generation;
        boolean captureStarted;
        boolean captureFailed;
        File imageFile;
        String imageName;
        long area;
        boolean imageRegistered;

        Candidate(int kind, long generation) {
            this.kind = kind;
            this.generation = generation;
        }
    }

    @Override protected void onServiceConnected() {
        super.onServiceConnected();
        sInstance = this;
        density = getResources().getDisplayMetrics().density;
        touchSlop = Math.max(12, ViewConfiguration.get(this).getScaledTouchSlop());
        startMonitor();
        Log.i(TAG, "Super drag service connected");
    }

    @Override public void onDestroy() {
        stopMonitor();
        if (sInstance == this) sInstance = null;
        super.onDestroy();
    }

    private void startMonitor() {
        if (monitor != null) return;
        inputThread = new HandlerThread("droidloom-superdrag-input");
        inputThread.start();
        inputHandler = new Handler(inputThread.getLooper());
        try {
            InputManager inputManager = getSystemService(InputManager.class);
            if (inputManager == null) throw new IllegalStateException("InputManager unavailable");
            monitor = inputManager.monitorGestureInput("droidloom-superdrag", Display.DEFAULT_DISPLAY);
            InputChannel channel = monitor.getInputChannel();
            if (channel == null) throw new IllegalStateException("Input channel unavailable");
            inputReceiver = new InputEventReceiver(channel, inputThread.getLooper()) {
                @Override public void onInputEvent(InputEvent event) {
                    try {
                        if (!(event instanceof MotionEvent)) return;
                        MotionEvent motion = (MotionEvent) event;
                        if ((motion.getSource() & InputDevice.SOURCE_TOUCHSCREEN) == 0) return;
                        final int action = motion.getActionMasked();
                        final int pointers = motion.getPointerCount();
                        final float x = motion.getX(0);
                        final float y = motion.getY(0);
                        mainHandler.post(() -> onMonitorMotion(action, pointers, x, y));
                    } finally {
                        finishInputEvent(event, false);
                    }
                }
            };
            Log.i(TAG, "Gesture monitor ready");
        } catch (Throwable error) {
            Log.w(TAG, "Unable to start gesture monitor", error);
            stopMonitor();
        }
    }

    private void stopMonitor() {
        if (inputHandler != null && inputReceiver != null) {
            final InputEventReceiver receiver = inputReceiver;
            final HandlerThread thread = inputThread;
            inputHandler.post(() -> {
                try { receiver.dispose(); } catch (Throwable ignored) { }
                if (thread != null) thread.quitSafely();
            });
        } else if (inputThread != null) {
            inputThread.quitSafely();
        }
        inputReceiver = null;
        inputHandler = null;
        inputThread = null;
        if (monitor != null) {
            try { monitor.dispose(); } catch (Throwable ignored) { }
            monitor = null;
        }
        cancelPendingCandidate();
        down = false;
        pilfered = false;
    }

    @Override public void onInterrupt() { }

    @Override public void onAccessibilityEvent(AccessibilityEvent event) { }

    private void onMonitorMotion(int action, int pointers, float x, float y) {
        switch (action) {
            case MotionEvent.ACTION_DOWN:
                if (pointers != 1) {
                    cancelPendingCandidate();
                    down = false;
                    return;
                }
                beginTouch(x, y);
                return;
            case MotionEvent.ACTION_POINTER_DOWN:
                if (!pilfered) cancelPendingCandidate();
                return;
            case MotionEvent.ACTION_MOVE:
                lastX = x;
                lastY = y;
                if (down && !pilfered) {
                    float dx = x - downX;
                    float dy = y - downY;
                    boolean moved = dx * dx + dy * dy > (float) touchSlop * touchSlop;
                    if (!armReached) {
                        if (moved) cancelPendingCandidate();
                    } else if (candidate != null && moved) {
                        dragRequested = true;
                        if (candidate.kind == KIND_TEXT || candidate.imageFile != null) {
                            launch(candidate);
                        }
                    }
                }
                return;
            case MotionEvent.ACTION_UP:
            case MotionEvent.ACTION_CANCEL:
                resetGesture();
                return;
            default:
                return;
        }
    }

    private void beginTouch(float x, float y) {
        cancelPendingCandidate();
        generation++;
        final long token = generation;
        down = true;
        pilfered = false;
        armReached = false;
        dragRequested = false;
        waitingForScreenshot = false;
        downX = lastX = x;
        downY = lastY = y;
        inspectTask = () -> {
            if (!down || generation != token || pilfered) return;
            inspectAt(token);
        };
        armTask = () -> {
            if (!down || generation != token || pilfered) return;
            armAt(token);
        };
        long longPress = ViewConfiguration.getLongPressTimeout();
        mainHandler.postDelayed(inspectTask, INSPECT_DELAY_MS);
        mainHandler.postDelayed(armTask, Math.max(INSPECT_DELAY_MS + 120, longPress + ARM_MARGIN_MS));
    }

    private void resetGesture() {
        cancelPendingCandidate();
        discardCandidate(candidate);
        down = false;
        pilfered = false;
        armReached = false;
        dragRequested = false;
        waitingForScreenshot = false;
        candidate = null;
    }

    private void cancelPendingCandidate() {
        if (inspectTask != null) mainHandler.removeCallbacks(inspectTask);
        if (armTask != null) mainHandler.removeCallbacks(armTask);
        inspectTask = null;
        armTask = null;
        if (!down || !pilfered) {
            discardCandidate(candidate);
            candidate = null;
            waitingForScreenshot = false;
            dragRequested = false;
            armReached = false;
        }
    }

    private static void discardCandidate(Candidate current) {
        if (current == null || current.imageRegistered) return;
        if (current.imageFile != null && current.imageFile.exists()) current.imageFile.delete();
    }

    private void inspectAt(long token) {
        Candidate found = inspectContent(lastX, lastY, token);
        if (!down || generation != token || pilfered || found == null) return;
        candidate = found;
        if (found.kind == KIND_IMAGE) requestWindowScreenshot(found);
    }

    private void armAt(long token) {
        if (!down || generation != token || pilfered) return;
        armReached = true;
        Candidate current = candidate;
        if (current == null) return;
        if (current.kind == KIND_IMAGE) {
            if (current.captureFailed) {
                cancelPendingCandidate();
            } else if (current.imageFile == null) {
                waitingForScreenshot = true;
            }
        }
    }

    private Candidate inspectContent(float x, float y, long token) {
        List<AccessibilityWindowInfo> windows = getWindows();
        if (windows == null || windows.isEmpty()) return null;
        Candidate best = null;
        for (AccessibilityWindowInfo window : windows) {
            if (window == null) continue;
            if (window.getType() == AccessibilityWindowInfo.TYPE_INPUT_METHOD) continue;
            Rect windowBounds = new Rect();
            window.getBoundsInScreen(windowBounds);
            if (windowBounds.isEmpty() || !contains(windowBounds, x, y)) continue;
            int taskId = window.getTaskId();
            AccessibilityNodeInfo root = window.getRoot();
            if (root == null) continue;
            try {
                CharSequence pkgChars = root.getPackageName();
                String pkg = pkgChars == null ? null : pkgChars.toString();
                if (pkg == null || pkg.equals(getPackageName())) continue;
                Candidate candidate = new Candidate(KIND_NONE, token);
                walkNode(root, 0, false, x, y, windowBounds, window.getId(), taskId, pkg,
                        candidate);
                if (candidate.kind != KIND_NONE
                        && (best == null || candidate.area < best.area)) {
                    best = candidate;
                }
            } finally {
                root.recycle();
            }
        }
        if (best == null) {
            AccessibilityNodeInfo activeRoot = getRootInActiveWindow();
            if (activeRoot != null) {
                try {
                    AccessibilityWindowInfo activeWindow = null;
                    for (AccessibilityWindowInfo window : windows) {
                        if (window != null && window.isActive()) {
                            activeWindow = window;
                            break;
                        }
                    }
                    if (activeWindow != null) {
                        Rect windowBounds = new Rect();
                        activeWindow.getBoundsInScreen(windowBounds);
                        if (!windowBounds.isEmpty() && contains(windowBounds, x, y)) {
                            CharSequence pkgChars = activeRoot.getPackageName();
                            String pkg = pkgChars == null ? null : pkgChars.toString();
                            if (pkg != null && !pkg.equals(getPackageName())) {
                                Candidate candidate = new Candidate(KIND_NONE, token);
                                walkNode(activeRoot, 0, false, x, y, windowBounds,
                                        activeWindow.getId(), activeWindow.getTaskId(), pkg,
                                        candidate);
                                if (candidate.kind != KIND_NONE) best = candidate;
                            }
                        }
                    }
                } finally {
                    activeRoot.recycle();
                }
            }
        }
        return best;
    }

    private void walkNode(AccessibilityNodeInfo node, int depth, boolean ancestorControl,
            float x, float y, Rect windowBounds, int windowId, int taskId, String packageName,
            Candidate best) {
        if (node == null || depth > 64) return;
        Rect bounds = new Rect();
        node.getBoundsInScreen(bounds);
        if (bounds.isEmpty() || !contains(bounds, x, y)) return;

        CharSequence classChars = node.getClassName();
        String className = classChars == null ? "" : classChars.toString();
        String lowerClass = className.toLowerCase(Locale.ROOT);
        CharSequence descChars = node.getContentDescription();
        String description = descChars == null ? "" : descChars.toString();
        boolean control = ancestorControl || isControlClass(lowerClass)
                || node.isEditable() || node.isPassword() || node.isCheckable();

        long area = (long) bounds.width() * bounds.height();
        if (!control) {
            CharSequence textChars = node.getText();
            boolean hasText = textChars != null && textChars.length() > 0;
            if (hasText) {
                String text = selectedText(node, textChars);
                if (text != null && !text.trim().isEmpty()
                        && text.getBytes(StandardCharsets.UTF_8).length <= MAX_TEXT_BYTES) {
                    if (best.kind == KIND_NONE || area < best.area) {
                        best.kind = KIND_TEXT;
                        best.text = text;
                        best.packageName = packageName;
                        best.taskId = taskId;
                        best.windowId = windowId;
                        best.nodeBounds = new Rect(bounds);
                        best.windowBounds = new Rect(windowBounds);
                        best.area = area;
                    }
                }
            } else if (looksLikeImage(node, lowerClass, description, bounds, windowBounds, area)) {
                if (best.kind == KIND_NONE || area < best.area) {
                    best.kind = KIND_IMAGE;
                    best.text = null;
                    best.packageName = packageName;
                    best.taskId = taskId;
                    best.windowId = windowId;
                    best.nodeBounds = new Rect(bounds);
                    best.windowBounds = new Rect(windowBounds);
                    best.area = area;
                }
            }
        }

        int children = node.getChildCount();
        for (int i = 0; i < children; i++) {
            AccessibilityNodeInfo child = node.getChild(i);
            if (child == null) continue;
            try {
                walkNode(child, depth + 1, control, x, y, windowBounds, windowId, taskId,
                        packageName, best);
            } finally {
                child.recycle();
            }
        }
    }

    private static boolean contains(Rect bounds, float x, float y) {
        return x >= bounds.left && x < bounds.right && y >= bounds.top && y < bounds.bottom;
    }

    private static boolean isControlClass(String lowerClass) {
        return lowerClass.contains("button") || lowerClass.contains("edittext")
                || lowerClass.contains("autocompletetextview") || lowerClass.contains("checkbox")
                || lowerClass.contains("radiobutton") || lowerClass.contains("switch")
                || lowerClass.contains("togglebutton") || lowerClass.contains("seekbar")
                || lowerClass.contains("spinner") || lowerClass.contains("tabwidget")
                || lowerClass.contains("tablayout") || lowerClass.contains("compoundbutton");
    }

    private static String selectedText(AccessibilityNodeInfo node, CharSequence raw) {
        int length = raw.length();
        int start = node.getTextSelectionStart();
        int end = node.getTextSelectionEnd();
        if (start >= 0 && end >= 0 && start != end && start <= length && end <= length) {
            return raw.subSequence(Math.min(start, end), Math.max(start, end)).toString();
        }
        return raw.toString();
    }

    private boolean looksLikeImage(AccessibilityNodeInfo node, String lowerClass, String description,
            Rect bounds, Rect windowBounds, long area) {
        if (descriptionMatchesControl(description)) return false;
        int minSide = Math.min(bounds.width(), bounds.height());
        if (minSide < Math.round(56 * density)) return false;
        long windowArea = (long) windowBounds.width() * windowBounds.height();
        if (windowArea <= 0 || area > (long) (windowArea * 0.70)) return false;
        if (bounds.width() >= windowBounds.width() * 0.95
                && bounds.height() >= windowBounds.height() * 0.95) return false;
        boolean imageClass = lowerClass.contains("imageview")
                || (lowerClass.contains("image") && !lowerClass.contains("background"));
        boolean hasDescription = description != null && !description.trim().isEmpty();
        int children = node.getChildCount();
        if (imageClass || hasDescription) return true;
        return children == 0 && area >= (long) (96 * density) * (long) (96 * density);
    }

    private static boolean descriptionMatchesControl(String description) {
        if (description == null || description.isEmpty()) return false;
        String lower = description.toLowerCase(Locale.ROOT);
        return lower.contains("按住") || lower.contains("说话") || lower.contains("录音")
                || lower.contains("语音输入") || lower.contains("按住说话");
    }

    private void requestWindowScreenshot(final Candidate current) {
        if (current.captureStarted) return;
        current.captureStarted = true;
        try {
            takeScreenshotOfWindow(current.windowId, command -> mainHandler.post(command),
                    new TakeScreenshotCallback() {
                        @Override public void onSuccess(ScreenshotResult result) {
                            mainHandler.post(() -> handleWindowScreenshot(current, result));
                        }

                        @Override public void onFailure(int errorCode) {
                            mainHandler.post(() -> handleScreenshotFailure(current, errorCode));
                        }
                    });
        } catch (Throwable error) {
            handleScreenshotFailure(current, -1);
        }
    }

    private void handleScreenshotFailure(Candidate current, int code) {
        if (current != candidate || !down || current.generation != generation || pilfered) return;
        current.captureFailed = true;
        Log.w(TAG, "Window screenshot failed: " + code);
        if (armReached) cancelPendingCandidate();
    }

    private void handleWindowScreenshot(Candidate current, ScreenshotResult result) {
        HardwareBuffer buffer = result.getHardwareBuffer();
        Bitmap source = null;
        try {
            Bitmap hardware = Bitmap.wrapHardwareBuffer(buffer, result.getColorSpace());
            if (hardware != null) {
                source = hardware.copy(Bitmap.Config.ARGB_8888, true);
            }
        } catch (Throwable error) {
            Log.w(TAG, "Unable to decode screenshot", error);
        } finally {
            try { buffer.close(); } catch (Throwable ignored) { }
        }
        if (source == null) {
            handleScreenshotFailure(current, -2);
            return;
        }
        Bitmap cropped = null;
        try {
            cropped = cropScreenshot(source, current.nodeBounds, current.windowBounds);
            if (cropped == null) {
                handleScreenshotFailure(current, -3);
                return;
            }
            if (!down || current != candidate || current.generation != generation || pilfered) {
                return;
            }
            File file = writeImage(cropped);
            if (file == null) {
                handleScreenshotFailure(current, -4);
                return;
            }
            current.imageFile = file;
            current.imageName = "image-" + System.currentTimeMillis() + ".png";
            if (dragRequested && armReached && down && current == candidate
                    && current.generation == generation && !pilfered) {
                launch(current);
            }
        } finally {
            if (cropped != null && cropped != source) cropped.recycle();
            source.recycle();
        }
    }

    private static Bitmap cropScreenshot(Bitmap source, Rect nodeBounds, Rect windowBounds) {
        if (source == null || nodeBounds == null || windowBounds == null
                || windowBounds.width() <= 0 || windowBounds.height() <= 0) return null;
        float sx = (float) source.getWidth() / (float) windowBounds.width();
        float sy = (float) source.getHeight() / (float) windowBounds.height();
        int left = Math.round((nodeBounds.left - windowBounds.left) * sx);
        int top = Math.round((nodeBounds.top - windowBounds.top) * sy);
        int right = Math.round((nodeBounds.right - windowBounds.left) * sx);
        int bottom = Math.round((nodeBounds.bottom - windowBounds.top) * sy);
        left = Math.max(0, Math.min(left, source.getWidth() - 1));
        top = Math.max(0, Math.min(top, source.getHeight() - 1));
        right = Math.max(left + 1, Math.min(right, source.getWidth()));
        bottom = Math.max(top + 1, Math.min(bottom, source.getHeight()));
        Bitmap crop = Bitmap.createBitmap(source, left, top, right - left, bottom - top);
        if (crop == null) return null;
        int maxEdge = Math.max(crop.getWidth(), crop.getHeight());
        if (maxEdge > MAX_IMAGE_EDGE) {
            float scale = (float) MAX_IMAGE_EDGE / (float) maxEdge;
            int width = Math.max(1, Math.round(crop.getWidth() * scale));
            int height = Math.max(1, Math.round(crop.getHeight() * scale));
            Bitmap scaled = Bitmap.createScaledBitmap(crop, width, height, true);
            if (scaled != crop) crop.recycle();
            return scaled;
        }
        return crop;
    }

    private File writeImage(Bitmap bitmap) {
        File directory = new File(getCacheDir(), "droidloom-superdrag");
        if (!directory.isDirectory() && !directory.mkdirs()) return null;
        File file = null;
        try {
            file = File.createTempFile("super-", ".png", directory);
            try (FileOutputStream output = new FileOutputStream(file)) {
                if (!bitmap.compress(Bitmap.CompressFormat.PNG, 100, output)) {
                    throw new IOException("PNG compression failed");
                }
            }
            return file;
        } catch (Throwable error) {
            Log.w(TAG, "Unable to store dragged image", error);
            if (file != null) file.delete();
            return null;
        }
    }

    private void launch(Candidate current) {
        if (pilfered || !down || current != candidate || current.generation != generation) return;
        if (DragBridge.hasActiveDrag()) {
            Log.i(TAG, "Another drag is already active; leaving touch to the app");
            cancelPendingCandidate();
            return;
        }
        final String id = "super-" + Long.toHexString(SystemClock.elapsedRealtimeNanos())
                + "-" + (++dragSequence);
        final ClipData clip;
        if (current.kind == KIND_TEXT) {
            clip = ClipData.newPlainText("DroidLoom text", current.text);
        } else if (current.kind == KIND_IMAGE && current.imageFile != null) {
            Uri uri = SuperDragProvider.register(id, current.imageName, "image/png",
                    current.imageFile);
            if (uri == null) {
                Log.w(TAG, "Unable to register dragged image");
                cancelPendingCandidate();
                return;
            }
            current.imageRegistered = true;
            ClipDescription description = new ClipDescription("DroidLoom image",
                    new String[] {"image/png"});
            clip = new ClipData(description, new ClipData.Item(uri));
        } else {
            cancelPendingCandidate();
            return;
        }
        if (monitor == null) {
            cancelPendingCandidate();
            return;
        }
        try {
            monitor.pilferPointers();
        } catch (Throwable error) {
            Log.w(TAG, "Unable to take over touch gesture", error);
            cancelPendingCandidate();
            return;
        }
        pilfered = true;
        candidate = null;
        waitingForScreenshot = false;
        dragRequested = false;
        try {
            InputManager inputManager = getSystemService(InputManager.class);
            if (inputManager != null) inputManager.cancelCurrentTouch();
        } catch (Throwable error) {
            Log.w(TAG, "Unable to clear cancelled touch stream", error);
        }
        Intent intent = new Intent(ACTION_START_SYSTEM_DRAG);
        intent.setPackage("android");
        intent.addFlags(Intent.FLAG_RECEIVER_FOREGROUND);
        intent.putExtra("id", id);
        intent.putExtra("task", current.taskId);
        intent.putExtra("package", current.packageName);
        intent.putExtra("x", lastX);
        intent.putExtra("y", lastY);
        intent.putExtra("clip", clip);
        try {
            sendBroadcast(intent, android.Manifest.permission.STATUS_BAR_SERVICE);
            Log.i(TAG, "System drag started: id=" + id + " task=" + current.taskId
                    + " kind=" + current.kind + " package=" + current.packageName);
        } catch (Throwable error) {
            Log.w(TAG, "Unable to start host drag", error);
        }
    }
}
