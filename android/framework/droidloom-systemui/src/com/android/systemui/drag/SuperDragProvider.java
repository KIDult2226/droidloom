/* Copyright 2026 Droidloom. SPDX-License-Identifier: GPL-3.0-or-later */
package com.android.systemui.drag;

import android.content.ContentProvider;
import android.content.ContentValues;
import android.database.Cursor;
import android.database.MatrixCursor;
import android.net.Uri;
import android.os.ParcelFileDescriptor;
import android.provider.OpenableColumns;
import java.io.File;
import java.io.FileNotFoundException;
import java.util.Iterator;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Locale;

/** Read-only URI payloads for host-originated system drags. */
public final class SuperDragProvider extends ContentProvider {
    static final String AUTHORITY = "com.android.systemui.droidloom.superdrag";
    private static final long ENTRY_TTL_MS = 5 * 60 * 1000L;
    private static final int MAX_ENTRIES = 16;

    private static final LinkedHashMap<String, Entry> ENTRIES = new LinkedHashMap<>();

    private static final class Entry {
        final File file;
        final String name;
        final String mime;
        final long created;

        Entry(File file, String name, String mime) {
            this.file = file;
            this.name = name;
            this.mime = mime;
            this.created = android.os.SystemClock.elapsedRealtime();
        }
    }

    static synchronized Uri register(String id, String name, String mime, File file) {
        if (id == null || name == null || mime == null || file == null || !file.isFile()) {
            return null;
        }
        String clean = name.replaceAll("[^A-Za-z0-9._-]", "_");
        if (clean.isEmpty()) clean = "image.png";
        pruneLocked();
        ENTRIES.remove(id);
        Entry entry = new Entry(file, clean, mime);
        ENTRIES.put(id, entry);
        while (ENTRIES.size() > MAX_ENTRIES) {
            Iterator<java.util.Map.Entry<String, Entry>> it = ENTRIES.entrySet().iterator();
            if (!it.hasNext()) break;
            Entry removed = it.next().getValue();
            it.remove();
            if (removed != null && removed.file.exists()) removed.file.delete();
        }
        return uri(id, clean);
    }

    private static Uri uri(String id, String name) {
        return new Uri.Builder().scheme("content").authority(AUTHORITY)
                .appendPath(id).appendPath(name).build();
    }

    private static void pruneLocked() {
        long now = android.os.SystemClock.elapsedRealtime();
        Iterator<Entry> it = ENTRIES.values().iterator();
        while (it.hasNext()) {
            Entry entry = it.next();
            if (now - entry.created > ENTRY_TTL_MS || !entry.file.isFile()) {
                if (entry.file.exists()) entry.file.delete();
                it.remove();
            }
        }
    }

    private static synchronized Entry entry(Uri uri) throws FileNotFoundException {
        try {
            List<String> parts = uri.getPathSegments();
            if (!AUTHORITY.equals(uri.getAuthority()) || parts.size() != 2) {
                throw new Exception();
            }
            Entry entry = ENTRIES.get(parts.get(0));
            if (entry == null || !entry.file.isFile()) throw new Exception();
            return entry;
        } catch (Exception error) {
            throw new FileNotFoundException("Super drag content expired");
        }
    }

    @Override public boolean onCreate() { return true; }

    @Override public ParcelFileDescriptor openFile(Uri uri, String mode)
            throws FileNotFoundException {
        if (!"r".equals(mode)) throw new FileNotFoundException("Read-only super drag");
        Entry entry = entry(uri);
        return ParcelFileDescriptor.open(entry.file, ParcelFileDescriptor.MODE_READ_ONLY);
    }

    @Override public String getType(Uri uri) {
        try {
            return entry(uri).mime;
        } catch (FileNotFoundException error) {
            return null;
        }
    }

    @Override public Cursor query(Uri uri, String[] projection, String selection,
            String[] args, String sort) {
        try {
            Entry entry = entry(uri);
            if (projection == null) {
                projection = new String[] {
                        OpenableColumns.DISPLAY_NAME, OpenableColumns.SIZE, "_data"
                };
            }
            MatrixCursor cursor = new MatrixCursor(projection);
            Object[] row = new Object[projection.length];
            for (int i = 0; i < projection.length; i++) {
                String column = projection[i].toLowerCase(Locale.ROOT);
                if (OpenableColumns.DISPLAY_NAME.equals(column)) row[i] = entry.name;
                if (OpenableColumns.SIZE.equals(column)) row[i] = entry.file.length();
                if ("_data".equals(column)) row[i] = uri.toString();
            }
            cursor.addRow(row);
            return cursor;
        } catch (FileNotFoundException error) {
            return null;
        }
    }

    @Override public Uri insert(Uri uri, ContentValues values) {
        throw new UnsupportedOperationException();
    }

    @Override public int update(Uri uri, ContentValues values, String selection, String[] args) {
        throw new UnsupportedOperationException();
    }

    @Override public int delete(Uri uri, String selection, String[] args) {
        throw new UnsupportedOperationException();
    }
}
