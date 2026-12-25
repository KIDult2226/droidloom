/* Copyright 2026 Droidloom. SPDX-License-Identifier: GPL-3.0-or-later */
package com.android.systemui.clipboard;

import android.content.BroadcastReceiver;
import android.content.ClipData;
import android.content.Context;
import android.content.Intent;
import android.content.IntentFilter;
import android.graphics.Bitmap;
import android.graphics.BitmapFactory;
import android.graphics.Canvas;
import android.graphics.Color;
import android.graphics.Paint;
import android.graphics.RectF;
import android.net.Uri;
import android.os.Handler;
import android.os.HandlerThread;
import android.os.ParcelFileDescriptor;
import android.provider.OpenableColumns;
import android.util.Base64;
import android.util.Log;
import com.android.droidloom.runtime.HostChannel;
import java.io.ByteArrayOutputStream;
import java.io.DataInputStream;
import java.io.DataOutputStream;
import java.io.File;
import java.io.FileInputStream;
import java.io.FileOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.io.PrintWriter;
import java.nio.ByteBuffer;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.LinkedBlockingQueue;
import java.util.concurrent.TimeUnit;
import org.json.JSONArray;
import org.json.JSONObject;

/**
 * Bridges Android-originated drag payloads to the presenter's drag channel and
 * forwards Wayland target events back to system_server.
 */
public final class DragBridge implements AutoCloseable {
    private static final String TAG = "DroidloomDrag";
    private static final int ABI = 1, MAX_TEXT = 1024 * 1024, MAX_FRAME = 3 * MAX_TEXT + 65536;
    private static final long MAX_BYTES = 256L * 1024 * 1024;
    private static final int MAX_PREVIEW = 512 * 1024;
    public static final String ACTION_START = "com.android.droidloom.action.START_ANDROID_DRAG";
    public static final String ACTION_CANCEL = "com.android.droidloom.action.CANCEL_ANDROID_DRAG";
    public static final String ACTION_EVENT = "com.android.droidloom.action.ANDROID_DRAG_EVENT";

    private final Context context;
    private final File directory;
    private final HandlerThread receiverThread;
    private final Handler receiverHandler;
    private final ExecutorService worker = Executors.newSingleThreadExecutor(r -> {
        Thread thread = new Thread(r, "droidloom-drag-prepare");
        thread.setDaemon(true);
        return thread;
    });
    private final LinkedBlockingQueue<SendJob> queue = new LinkedBlockingQueue<>();
    private final Object lock = new Object();
    private volatile HostChannel socket;
    private volatile DataOutputStream output;
    private volatile boolean stopped;
    private String activeId;
    private long sequence;
    private BroadcastReceiver receiver;
    private static volatile DragBridge sInstance;

    public static boolean hasActiveDrag() {
        DragBridge instance = sInstance;
        if (instance == null) return false;
        synchronized (instance.lock) {
            return instance.activeId != null;
        }
    }

    public static DragBridge getInstance() {
        return sInstance;
    }

    public DragBridge(Context context) {
        this.context = context;
        directory = new File(context.getCacheDir(), "droidloom-drag");
        sInstance = this;
        receiverThread = new HandlerThread("droidloom-drag-events");
        receiverThread.start();
        receiverHandler = new Handler(receiverThread.getLooper());
    }

    public void start() {
        if (!android.os.SystemProperties.getBoolean(
                "ro.vendor.droidloom.surfaceflinger_tasks", false)) return;
        directory.mkdirs();
        File[] old = directory.listFiles();
        if (old != null) for (File f : old) if (f.isFile()) f.delete();
        receiver = new BroadcastReceiver() {
            @Override public void onReceive(Context c, Intent intent) {
                if (intent == null || intent.getAction() == null) return;
                if (ACTION_START.equals(intent.getAction())) {
                    final String id = intent.getStringExtra("id");
                    final long task = intent.getLongExtra("task", -1);
                    final float x = intent.getFloatExtra("x", 0f);
                    final float y = intent.getFloatExtra("y", 0f);
                    final ClipData clip = intent.getParcelableExtra("clip", ClipData.class);
                    Log.i(TAG, "receive START id=" + id + " task=" + task + " clip=" + (clip != null));
                    if (id != null) {
                        Intent started = eventIntent("started", id);
                        context.sendBroadcast(started, android.Manifest.permission.STATUS_BAR_SERVICE);
                    }
                    worker.execute(() -> startDrag(id, task, x, y, clip));
                } else if (ACTION_CANCEL.equals(intent.getAction())) {
                    final String id = intent.getStringExtra("id");
                    worker.execute(() -> cancelDrag(id));
                }
            }
        };
        IntentFilter filter = new IntentFilter();
        filter.addAction(ACTION_START);
        filter.addAction(ACTION_CANCEL);
        context.registerReceiver(receiver, filter, android.Manifest.permission.STATUS_BAR_SERVICE,
                receiverHandler, Context.RECEIVER_EXPORTED);
        Thread connect = new Thread(this::connectLoop, "droidloom-drag-connect");
        connect.setDaemon(true);
        connect.start();
    }

    public void close() {
        if (sInstance == this) sInstance = null;
        stopped = true;
        if (receiver != null) try { context.unregisterReceiver(receiver); } catch (Exception ignored) { }
        HostChannel client = socket;
        if (client != null) try { client.close(); } catch (Exception ignored) { }
        failQueue();
        worker.shutdownNow();
        receiverThread.quitSafely();
    }

    public void dump(PrintWriter out) {
        out.println("dragConnected=" + (socket != null) + " dragActive=" + (activeId != null));
    }

    private void connectLoop() {
        while (!stopped) {
            HostChannel client = null;
            try {
                client = HostChannel.open(HostChannel.DRAG);
                DataInputStream in = new DataInputStream(client.getInputStream());
                DataOutputStream out = new DataOutputStream(client.getOutputStream());
                message(out, new JSONObject().put("type", "hello").put("abi", ABI));
                JSONObject hello = json(readFrame(in));
                if (!"hello".equals(hello.optString("type")) || hello.optInt("abi") != ABI) {
                    throw new IOException("Drag ABI mismatch");
                }
                synchronized (lock) {
                    socket = client;
                    output = out;
                }
                Log.i(TAG, "host drag channel connected");
                final HostChannel active = client;
                Thread reader = new Thread(() -> readLoop(active, in), "droidloom-drag-reader");
                reader.setDaemon(true);
                reader.start();
                while (!stopped && socket == client) {
                    SendJob job = queue.poll(250, TimeUnit.MILLISECONDS);
                    if (job != null) sendJob(out, job);
                }
            } catch (Exception error) {
                Log.w(TAG, "Drag transport disconnected: " + error.getClass().getSimpleName());
            } finally {
                closeQuietly(client);
                synchronized (lock) {
                    if (socket == client) {
                        socket = null;
                        output = null;
                    }
                }
                if (client != null) failQueue();
            }
            if (!stopped) try { Thread.sleep(1000); } catch (InterruptedException e) { return; }
        }
    }

    private void readLoop(HostChannel client, DataInputStream in) {
        try {
            while (!stopped && socket == client) {
                JSONObject message = json(readFrame(in));
                String type = message.optString("type");
                if ("hello".equals(type)) continue;
                String id = message.optString("id", "");
                if ("drag_result".equals(type)) {
                    boolean accepted = message.optBoolean("accepted", false);
                    Log.i(TAG, "drag_result id=" + id + " accepted=" + accepted);
                    clearActive(id);
                    broadcastResult(id, accepted);
                } else if ("target_hover".equals(type)) {
                    broadcastTarget("hover", id, message);
                } else if ("target_leave".equals(type)) {
                    Intent intent = eventIntent("leave", id);
                    context.sendBroadcast(intent, android.Manifest.permission.STATUS_BAR_SERVICE);
                } else if ("target_drop".equals(type)) {
                    Log.i(TAG, "target_drop id=" + id);
                    clearActive(id);
                    broadcastTarget("drop", id, message);
                } else if ("super_capture".equals(type)) {
                    com.android.systemui.drag.SuperDragService.requestCapture(
                            id,
                            message.optLong("task", -1),
                            message.optDouble("nx", 0.5),
                            message.optDouble("ny", 0.5));
                }
            }
        } catch (Exception error) {
            Log.w(TAG, "Drag reader stopped: " + error.getClass().getSimpleName());
        } finally {
            closeQuietly(client);
            synchronized (lock) {
                if (socket == client) {
                    socket = null;
                    output = null;
                }
            }
        }
    }

    private void sendJob(DataOutputStream out, SendJob job) throws Exception {
        if (job instanceof CancelJob cancel) {
            message(out, new JSONObject().put("type", "source_cancel").put("id", cancel.id));
            return;
        }
        ClipJob clip = (ClipJob) job;
        try (ClipboardBridge.Stored data = clip.data) {
            message(out, new JSONObject().put("type", "begin").put("clip", data.description));
            byte[] buffer = new byte[65536];
            for (int i = 0; i < data.files.size(); i++) {
                try (InputStream input = new FileInputStream(data.files.get(i))) {
                    int n;
                    while ((n = input.read(buffer)) >= 0) {
                        out.writeInt(n + 5);
                        out.writeByte(2);
                        out.writeInt(i);
                        out.write(buffer, 0, n);
                    }
                }
            }
            message(out, new JSONObject().put("type", "end").put("id", clip.id));
        }
    }

    public void sendSuperShot(String token, String metadata, File file) {
        sendSuperShot(token, metadata, file, null, null, null);
    }

    public void sendSuperShot(String token, String metadata, File file, File exactFile,
            String exactName, String exactMime) {
        boolean hasExact = exactFile != null;
        if (hasExact && (exactName == null || exactName.isEmpty() || exactMime == null
                || exactMime.isEmpty() || !exactFile.isFile() || exactFile.length() <= 0)) {
            try { exactFile.delete(); } catch (Throwable ignored) { }
            exactFile = null;
            hasExact = false;
        }
        if (token == null || token.isEmpty() || file == null || !file.isFile()
                || file.length() <= 0) {
            if (file != null) file.delete();
            if (exactFile != null) exactFile.delete();
            return;
        }
        try {
            String id = "super-shot-" + token;
            JSONArray blobs = new JSONArray().put(new JSONObject()
                    .put("name", "window.png")
                    .put("mime", "image/png")
                    .put("size", file.length()));
            if (hasExact) {
                blobs.put(new JSONObject()
                        .put("name", exactName)
                        .put("mime", exactMime)
                        .put("size", exactFile.length()));
            }
            JSONObject desc = new JSONObject()
                    .put("id", id)
                    .put("base", 0)
                    .put("text", metadata)
                    .put("html", JSONObject.NULL)
                    .put("blobs", blobs);
            validate(desc);
            ClipboardBridge.Stored data = new ClipboardBridge.Stored(desc);
            data.files.add(file);
            if (hasExact) data.files.add(exactFile);
            if (socket == null) {
                data.close();
                Log.w(TAG, "super screenshot dropped: no host connection id=" + id);
                return;
            }
            queue.put(new ClipJob(id, data));
        } catch (Throwable error) {
            try { file.delete(); } catch (Throwable ignored) { }
            if (exactFile != null) {
                try { exactFile.delete(); } catch (Throwable ignored) { }
            }
            Log.w(TAG, "super screenshot send failed: " + error);
        }
    }

    /** Base64 PNG preview (max 180px) for a drag payload image, or null. */
    public static String makePreview(File file) {
        if (file == null || !file.isFile()) return null;
        Bitmap bitmap = null;
        try {
            BitmapFactory.Options bounds = new BitmapFactory.Options();
            bounds.inJustDecodeBounds = true;
            BitmapFactory.decodeFile(file.getAbsolutePath(), bounds);
            if (bounds.outWidth <= 0 || bounds.outHeight <= 0) return null;
            int sample = 1;
            while (bounds.outWidth / sample > 180 || bounds.outHeight / sample > 180) {
                sample *= 2;
            }
            BitmapFactory.Options options = new BitmapFactory.Options();
            options.inSampleSize = sample;
            options.inPreferredConfig = Bitmap.Config.ARGB_8888;
            bitmap = BitmapFactory.decodeFile(file.getAbsolutePath(), options);
            if (bitmap == null) return null;
            int max = Math.max(bitmap.getWidth(), bitmap.getHeight());
            if (max > 180) {
                float scale = 180f / max;
                int width = Math.max(1, Math.round(bitmap.getWidth() * scale));
                int height = Math.max(1, Math.round(bitmap.getHeight() * scale));
                Bitmap scaled = Bitmap.createScaledBitmap(bitmap, width, height, true);
                bitmap.recycle();
                bitmap = scaled;
            }
            ByteArrayOutputStream out = new ByteArrayOutputStream();
            if (!bitmap.compress(Bitmap.CompressFormat.PNG, 100, out)) return null;
            byte[] bytes = out.toByteArray();
            if (bytes.length > MAX_PREVIEW / 2) return null;
            return Base64.encodeToString(bytes, Base64.NO_WRAP);
        } catch (Throwable error) {
            return null;
        } finally {
            if (bitmap != null) bitmap.recycle();
        }
    }

    private void startDrag(String id, long task, float x, float y, ClipData clip) {
        if (id == null || clip == null || task <= 0) {
            Log.w(TAG, "startDrag missing fields id=" + id + " task=" + task + " clip=" + (clip != null));
            return;
        }
        synchronized (lock) {
            if (activeId != null && !activeId.equals(id)) {
                broadcastResult(id, false);
                return;
            }
            activeId = id;
        }
        if (!waitConnected(1500)) {
            Log.w(TAG, "startDrag not connected id=" + id);
            clearActive(id);
            broadcastResult(id, false);
            return;
        }
        ClipboardBridge.Stored data = null;
        try {
            data = snapshot(clip, id, task);
            synchronized (lock) {
                if (!id.equals(activeId)) {
                    data.close();
                    return;
                }
            }
            String textLength = data.description.isNull("text") ? "0"
                    : String.valueOf(data.description.optString("text", "").length());
            Log.i(TAG, "drag snapshot id=" + id + " text=" + textLength
                    + " blobs=" + data.description.optJSONArray("blobs").length()
                    + " preview=" + data.description.has("preview"));
            queue.put(new ClipJob(id, data));
            data = null;
        } catch (Exception error) {
            if (data != null) data.close();
            Log.w(TAG, "Drag payload unavailable: " + error.getClass().getSimpleName()
                    + " " + error.getMessage());
            clearActive(id);
            broadcastResult(id, false);
        }
    }

    private void cancelDrag(String id) {
        if (id == null) return;
        synchronized (lock) {
            if (!id.equals(activeId)) return;
            activeId = null;
        }
        if (socket != null) queue.offer(new CancelJob(id));
    }

    private boolean waitConnected(long timeoutMs) {
        long deadline = android.os.SystemClock.elapsedRealtime() + timeoutMs;
        while (!stopped && android.os.SystemClock.elapsedRealtime() < deadline) {
            if (socket != null) return true;
            try { Thread.sleep(50); } catch (InterruptedException e) { Thread.currentThread().interrupt(); return false; }
        }
        return socket != null;
    }

    private void clearActive(String id) {
        synchronized (lock) {
            if (id != null && id.equals(activeId)) activeId = null;
        }
    }

    private void failQueue() {
        SendJob job;
        while ((job = queue.poll()) != null) {
            String id = job.id();
            job.close();
            clearActive(id);
            broadcastResult(id, false);
        }
        String active;
        synchronized (lock) {
            active = activeId;
            activeId = null;
        }
        if (active != null) broadcastResult(active, false);
    }

    private void broadcastTarget(String kind, String id, JSONObject message) {
        Intent intent = eventIntent(kind, id);
        intent.putExtra("task", message.optLong("task", -1));
        intent.putExtra("x", (float) message.optDouble("x", 0));
        intent.putExtra("y", (float) message.optDouble("y", 0));
        context.sendBroadcast(intent, android.Manifest.permission.STATUS_BAR_SERVICE);
    }

    private void broadcastResult(String id, boolean accepted) {
        if (id == null) return;
        Log.i(TAG, "broadcast result id=" + id + " accepted=" + accepted);
        Intent intent = eventIntent("result", id);
        intent.putExtra("accepted", accepted);
        context.sendBroadcast(intent, android.Manifest.permission.STATUS_BAR_SERVICE);
    }

    private Intent eventIntent(String kind, String id) {
        Intent intent = new Intent(ACTION_EVENT);
        intent.setPackage("android");
        intent.addFlags(Intent.FLAG_RECEIVER_FOREGROUND);
        intent.putExtra("id", id);
        intent.putExtra("kind", kind);
        return intent;
    }

    private ClipboardBridge.Stored snapshot(ClipData clip, String id, long task) throws Exception {
        JSONObject desc = new JSONObject().put("id", id).put("base", 0)
                .put("source_task", task)
                .put("text", JSONObject.NULL).put("html", JSONObject.NULL)
                .put("blobs", new JSONArray());
        ClipboardBridge.Stored result = new ClipboardBridge.Stored(desc);
        long total = 0;
        try {
            if (clip.getItemCount() > 64) throw new IOException("Too many drag items");
            StringBuilder text = new StringBuilder();
            String html = null;
            for (int i = 0; i < clip.getItemCount(); i++) {
                ClipData.Item item = clip.getItemAt(i);
                if (item.getText() != null) {
                    if (text.length() > 0) text.append('\n');
                    text.append(item.getText());
                }
                if (i == 0) html = item.getHtmlText();
                Uri uri = item.getUri();
                if (uri == null) continue;
                if (!"content".equals(uri.getScheme()) && !"file".equals(uri.getScheme())) {
                    if (text.length() > 0) text.append('\n');
                    text.append(uri);
                    continue;
                }
                String mime = context.getContentResolver().getType(uri);
                if (mime == null) mime = "application/octet-stream";
                String name = "drag.bin";
                try (android.database.Cursor cursor = context.getContentResolver().query(uri,
                        new String[]{OpenableColumns.DISPLAY_NAME}, null, null, null)) {
                    if (cursor != null && cursor.moveToFirst() && !cursor.isNull(0)) {
                        name = cursor.getString(0);
                    }
                } catch (Exception ignored) { }
                name = safeName(name);
                File target = File.createTempFile("export-", ".bin", directory);
                result.files.add(target);
                long count = 0;
                long deadline = android.os.SystemClock.elapsedRealtime() + 30000;
                if ("file".equals(uri.getScheme())) {
                    try (InputStream input = new FileInputStream(new File(uri.getPath()));
                         OutputStream out = new FileOutputStream(target)) {
                        byte[] buffer = new byte[65536];
                        int n;
                        while ((n = input.read(buffer)) >= 0) {
                            count += n;
                            if (total + count > MAX_BYTES
                                    || android.os.SystemClock.elapsedRealtime() > deadline) {
                                throw new IOException("Drag payload limit");
                            }
                            out.write(buffer, 0, n);
                        }
                    }
                } else {
                    try (android.content.res.AssetFileDescriptor asset =
                            context.getContentResolver().openAssetFileDescriptor(uri, "r")) {
                        if (asset == null) throw new IOException("Unreadable drag content");
                        try (InputStream input = asset.createInputStream();
                             OutputStream out = new FileOutputStream(target)) {
                            byte[] buffer = new byte[65536];
                            android.system.StructPollfd poll = new android.system.StructPollfd();
                            poll.fd = asset.getFileDescriptor();
                            poll.events = (short) android.system.OsConstants.POLLIN;
                            int n;
                            while (true) {
                                if (stopped || android.os.SystemClock.elapsedRealtime() > deadline) {
                                    throw new IOException("Drag transfer cancelled");
                                }
                                if (android.system.Os.poll(
                                        new android.system.StructPollfd[]{poll}, 100) == 0) continue;
                                n = input.read(buffer);
                                if (n < 0) break;
                                count += n;
                                if (total + count > MAX_BYTES) throw new IOException("Drag payload limit");
                                out.write(buffer, 0, n);
                            }
                        }
                    }
                }
                total += count;
                desc.getJSONArray("blobs").put(new JSONObject().put("name", name)
                        .put("mime", mime).put("size", count));
            }
            if (text.length() > 0) {
                desc.put("text", ClipboardBridge.normalizeFileText(
                        text.toString(), !result.files.isEmpty()));
            }
            if (html != null) desc.put("html", html);
            validate(desc);
            String preview = makePreview(text.toString(), result);
            if (preview != null && preview.length() <= MAX_PREVIEW) desc.put("preview", preview);
            validate(desc);
            return result;
        } catch (Exception error) {
            result.close();
            throw error;
        }
    }

    private String makePreview(String text, ClipboardBridge.Stored data) {
        try {
            Bitmap bitmap = null;
            JSONArray blobs = data.description.getJSONArray("blobs");
            if (blobs.length() == 1) {
                String mime = blobs.getJSONObject(0).optString("mime");
                if (mime.startsWith("image/") && !data.files.isEmpty()) {
                    BitmapFactory.Options bounds = new BitmapFactory.Options();
                    bounds.inJustDecodeBounds = true;
                    BitmapFactory.decodeFile(data.files.get(0).getAbsolutePath(), bounds);
                    if (bounds.outWidth > 0 && bounds.outHeight > 0) {
                        int sample = 1;
                        while (bounds.outWidth / sample > 160 || bounds.outHeight / sample > 160) {
                            sample *= 2;
                        }
                        BitmapFactory.Options options = new BitmapFactory.Options();
                        options.inSampleSize = sample;
                        bitmap = BitmapFactory.decodeFile(data.files.get(0).getAbsolutePath(), options);
                    }
                }
            }
            if (bitmap == null && text != null && !text.isEmpty()) {
                String snippet = text.replace('\n', ' ');
                if (snippet.length() > 100) snippet = snippet.substring(0, 100);
                int width = 180, height = 64;
                bitmap = Bitmap.createBitmap(width, height, Bitmap.Config.ARGB_8888);
                Canvas canvas = new Canvas(bitmap);
                Paint fill = new Paint(Paint.ANTI_ALIAS_FLAG);
                fill.setColor(0xFF3478F6);
                RectF box = new RectF(2, 2, width - 2, height - 2);
                canvas.drawRoundRect(box, 14, 14, fill);
                Paint border = new Paint(Paint.ANTI_ALIAS_FLAG);
                border.setStyle(Paint.Style.STROKE);
                border.setStrokeWidth(3);
                border.setColor(Color.WHITE);
                canvas.drawRoundRect(box, 14, 14, border);
                Paint paint = new Paint(Paint.ANTI_ALIAS_FLAG);
                paint.setColor(Color.WHITE);
                paint.setTextSize(18);
                float baseline = 27;
                int start = 0;
                for (int line = 0; line < 2 && start < snippet.length(); line++) {
                    int count = paint.breakText(snippet, start, snippet.length(), true,
                            width - 24, null);
                    if (count <= 0) break;
                    canvas.drawText(snippet, start, start + count, 12, baseline, paint);
                    start += count;
                    baseline += 22;
                }
            }
            if (bitmap == null) return null;
            ByteArrayOutputStream out = new ByteArrayOutputStream();
            bitmap.compress(Bitmap.CompressFormat.PNG, 100, out);
            bitmap.recycle();
            byte[] bytes = out.toByteArray();
            if (bytes.length > MAX_PREVIEW / 2) return null;
            return Base64.encodeToString(bytes, Base64.NO_WRAP);
        } catch (Exception error) {
            return null;
        }
    }

    private static void validate(JSONObject desc) throws Exception {
        String id = desc.getString("id");
        if (!id.matches("[A-Za-z0-9-]{1,96}") || desc.getLong("base") < 0) {
            throw new IOException("Drag identity");
        }
        for (String key : new String[]{"text", "html"}) {
            if (!desc.isNull(key)
                    && desc.getString(key).getBytes(StandardCharsets.UTF_8).length > MAX_TEXT) {
                throw new IOException("Drag text limit");
            }
        }
        if (!desc.isNull("preview") && desc.getString("preview").length() > MAX_PREVIEW) {
            throw new IOException("Drag preview limit");
        }
        JSONArray blobs = desc.getJSONArray("blobs");
        if (blobs.length() > 64) throw new IOException("Drag file count");
        long total = 0;
        for (int i = 0; i < blobs.length(); i++) {
            JSONObject b = blobs.getJSONObject(i);
            long size = b.getLong("size");
            if (size < 0 || size > MAX_BYTES - total) throw new IOException("Drag size limit");
            total += size;
            String name = b.getString("name"), mime = b.getString("mime");
            if (name.getBytes(StandardCharsets.UTF_8).length > 255 || mime.length() > 128
                    || !mime.contains("/") || mime.chars().anyMatch(Character::isISOControl)) {
                throw new IOException("Drag metadata limit");
            }
        }
    }

    private static String safeName(String name) {
        String clean = name.replaceAll("[\\p{Cntrl}/\\\\]", "");
        if (clean.isEmpty()) return "drag.bin";
        while (clean.getBytes(StandardCharsets.UTF_8).length > 255) {
            clean = clean.substring(0, clean.length() - 1);
        }
        return clean;
    }

    private static byte[] readFrame(DataInputStream input) throws IOException {
        int n = input.readInt();
        if (n < 1 || n > MAX_FRAME) throw new IOException("Drag frame limit");
        byte[] bytes = new byte[n];
        input.readFully(bytes);
        return bytes;
    }

    private static JSONObject json(byte[] frame) throws Exception {
        if (frame[0] != 1) throw new IOException("Expected drag metadata");
        return new JSONObject(new String(frame, 1, frame.length - 1, StandardCharsets.UTF_8));
    }

    private static void message(DataOutputStream output, JSONObject message) throws Exception {
        byte[] bytes = message.toString().getBytes(StandardCharsets.UTF_8);
        if (bytes.length + 1 > MAX_FRAME) throw new IOException("Drag frame limit");
        output.writeInt(bytes.length + 1);
        output.writeByte(1);
        output.write(bytes);
    }

    private static void closeQuietly(HostChannel client) {
        if (client == null) return;
        try { client.shutdownInput(); } catch (Exception ignored) { }
        try { client.shutdownOutput(); } catch (Exception ignored) { }
        try { client.close(); } catch (Exception ignored) { }
    }

    private interface SendJob {
        String id();
        void close();
    }

    private static final class ClipJob implements SendJob {
        final String id;
        final ClipboardBridge.Stored data;
        ClipJob(String id, ClipboardBridge.Stored data) { this.id = id; this.data = data; }
        @Override public String id() { return id; }
        @Override public void close() { data.close(); }
    }

    private static final class CancelJob implements SendJob {
        final String id;
        CancelJob(String id) { this.id = id; }
        @Override public String id() { return id; }
        @Override public void close() { }
    }
}
