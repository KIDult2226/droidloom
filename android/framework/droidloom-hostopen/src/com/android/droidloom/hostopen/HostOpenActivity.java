/* Copyright 2026 Droidloom. SPDX-License-Identifier: GPL-3.0-or-later */
package com.android.droidloom.hostopen;

import android.app.Activity;
import android.content.ContentResolver;
import android.content.ContentValues;
import android.content.Intent;
import android.database.Cursor;
import android.net.Uri;
import android.os.Bundle;
import android.os.Environment;
import android.provider.MediaStore;
import android.provider.OpenableColumns;
import android.util.Log;
import android.widget.Toast;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.nio.charset.StandardCharsets;
import java.util.Locale;
import java.util.UUID;
import org.json.JSONObject;

/**
 * Appears in Android's Open With chooser for document URIs and copies the
 * selected document plus a marker into the shared Download folder. The host
 * Droidloom presenter watches that folder and opens the file with the host's
 * xdg-mime / desktop handlers.
 */
public final class HostOpenActivity extends Activity {
    private static final String TAG = "DroidloomHostOpen";
    private static final String PREFIX = "droidloom-host-open-";
    private static final long MAX_BYTES = 2L * 1024L * 1024L * 1024L;

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        final Intent intent = getIntent();
        final Uri uri = intent == null ? null : intent.getData();
        if (uri == null) {
            finishWith("没有可打开的文件");
            return;
        }
        final String mime = resolveMime(uri, intent == null ? null : intent.getType());
        final String displayName = queryDisplayName(getContentResolver(), uri, null);
        final Thread worker = new Thread(() -> {
            try {
                spool(uri, displayName, mime);
                finishWith("已在主机系统中打开");
            } catch (Throwable error) {
                Log.w(TAG, "host open failed", error);
                finishWith("无法用主机系统打开此文件");
            }
        }, "droidloom-host-open");
        worker.start();
    }

    private void finishWith(final String message) {
        runOnUiThread(() -> {
            Toast.makeText(getApplicationContext(), message, Toast.LENGTH_SHORT).show();
            if (!isFinishing()) {
                finish();
            }
        });
    }

    private String resolveMime(Uri uri, String supplied) {
        if (supplied != null && !supplied.isEmpty()) {
            return supplied;
        }
        String detected = null;
        try {
            detected = getContentResolver().getType(uri);
        } catch (RuntimeException ignored) {
            // Fall back to the generic MIME type below.
        }
        return detected == null || detected.isEmpty() ? "application/octet-stream" : detected;
    }

    private static String queryDisplayName(ContentResolver resolver, Uri uri, String fallback) {
        String name = null;
        try (Cursor cursor = resolver.query(
                uri, new String[] {OpenableColumns.DISPLAY_NAME}, null, null, null)) {
            if (cursor != null && cursor.moveToFirst()) {
                int column = cursor.getColumnIndex(OpenableColumns.DISPLAY_NAME);
                if (column >= 0) {
                    name = cursor.getString(column);
                }
            }
        } catch (RuntimeException ignored) {
            // Use the last URI segment as a readable fallback.
        }
        if (name == null || name.isEmpty()) {
            name = uri.getLastPathSegment();
        }
        if (name == null || name.isEmpty()) {
            name = fallback;
        }
        if (name == null || name.isEmpty()) {
            name = "shared-file";
        }
        if (name.length() > 1024) {
            name = name.substring(0, 1024);
        }
        return name;
    }

    private void spool(Uri source, String displayName, String mime) throws Exception {
        final ContentResolver resolver = getContentResolver();
        final String id = UUID.randomUUID().toString();
        final String dataName = PREFIX + id + extensionFor(displayName, mime);
        Uri dataUri = null;
        Uri markerUri = null;
        try {
            dataUri = insertDownload(resolver, dataName, mime);
            if (dataUri == null) {
                throw new IOException("MediaStore refused the spool file");
            }
            long total = 0;
            try (InputStream input = resolver.openInputStream(source)) {
                if (input == null) {
                    throw new IOException("source has no readable stream");
                }
                try (OutputStream output = resolver.openOutputStream(dataUri, "w")) {
                    if (output == null) {
                        throw new IOException("spool file has no writable stream");
                    }
                    byte[] buffer = new byte[64 * 1024];
                    int read;
                    while ((read = input.read(buffer)) != -1) {
                        total += read;
                        if (total > MAX_BYTES) {
                            throw new IOException("file exceeds host-open size limit");
                        }
                        output.write(buffer, 0, read);
                    }
                }
            }
            finalizeDownload(resolver, dataUri);
            final String actualDataName = queryDisplayName(resolver, dataUri, dataName);
            final JSONObject marker = new JSONObject();
            marker.put("version", 1);
            marker.put("file", actualDataName);
            marker.put("name", displayName);
            marker.put("mime", mime);
            final byte[] markerBytes = marker.toString().getBytes(StandardCharsets.UTF_8);
            markerUri = insertDownload(resolver, PREFIX + id + ".json", "application/json");
            if (markerUri == null) {
                throw new IOException("MediaStore refused the open marker");
            }
            try (OutputStream output = resolver.openOutputStream(markerUri, "w")) {
                if (output == null) {
                    throw new IOException("marker has no writable stream");
                }
                output.write(markerBytes);
            }
            finalizeDownload(resolver, markerUri);
        } catch (Exception error) {
            if (markerUri != null) {
                resolver.delete(markerUri, null, null);
            }
            if (dataUri != null) {
                resolver.delete(dataUri, null, null);
            }
            throw error;
        }
    }

    private static Uri insertDownload(ContentResolver resolver, String name, String mime) {
        ContentValues values = new ContentValues();
        values.put(MediaStore.MediaColumns.DISPLAY_NAME, name);
        values.put(MediaStore.MediaColumns.MIME_TYPE, mime);
        values.put(MediaStore.MediaColumns.RELATIVE_PATH, Environment.DIRECTORY_DOWNLOADS);
        values.put(MediaStore.MediaColumns.IS_PENDING, 1);
        return resolver.insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, values);
    }

    private static void finalizeDownload(ContentResolver resolver, Uri uri) {
        ContentValues values = new ContentValues();
        values.put(MediaStore.MediaColumns.IS_PENDING, 0);
        resolver.update(uri, values, null, null);
    }

    private static String extensionFor(String displayName, String mime) {
        if (displayName != null) {
            int dot = displayName.lastIndexOf('.');
            if (dot > 0 && dot + 1 < displayName.length()) {
                String extension = displayName.substring(dot + 1);
                if (extension.matches("[A-Za-z0-9]{1,12}")) {
                    return "." + extension.toLowerCase(Locale.ROOT);
                }
            }
        }
        String normalized = mime == null ? "" : mime.split(";", 2)[0].trim().toLowerCase(Locale.ROOT);
        switch (normalized) {
            case "text/plain":
                return ".txt";
            case "text/csv":
                return ".csv";
            case "text/html":
                return ".html";
            case "application/json":
                return ".json";
            case "application/pdf":
                return ".pdf";
            case "application/rtf":
                return ".rtf";
            case "application/zip":
                return ".zip";
            case "application/msword":
                return ".doc";
            case "application/vnd.ms-excel":
                return ".xls";
            case "application/vnd.ms-powerpoint":
                return ".ppt";
            case "application/vnd.openxmlformats-officedocument.wordprocessingml.document":
                return ".docx";
            case "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet":
                return ".xlsx";
            case "application/vnd.openxmlformats-officedocument.presentationml.presentation":
                return ".pptx";
            case "image/png":
                return ".png";
            case "image/jpeg":
                return ".jpg";
            case "image/gif":
                return ".gif";
            case "image/webp":
                return ".webp";
            default:
                return ".bin";
        }
    }
}
