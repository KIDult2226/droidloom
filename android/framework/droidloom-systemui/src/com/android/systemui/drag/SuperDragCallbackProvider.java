/* Copyright 2026 Droidloom. SPDX-License-Identifier: GPL-3.0-or-later */
package com.android.systemui.drag;

import android.app.AppGlobals;
import android.content.ContentProvider;
import android.content.ContentValues;
import android.database.Cursor;
import android.net.Uri;
import android.os.Binder;
import android.os.Bundle;
import android.os.IBinder;
import android.os.Parcel;
import android.os.ParcelFileDescriptor;
import android.os.RemoteException;
import android.os.SystemClock;
import android.util.ArrayMap;
import android.util.Log;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.Future;
import java.util.concurrent.TimeUnit;

/**
 * Receives app-side DroidloomSuperDrag binder callbacks and serves exact
 * TextView/ImageView content to SuperDragService on demand.
 *
 * Only content exposed by the app's own View hook is available. Apps register
 * their binder with package/UID validation; no clipboard or storage data is
 * read here.
 */
public final class SuperDragCallbackProvider extends ContentProvider {
    private static final String TAG = "DroidloomSuperDrag";
    private static final int TRANSACTION_GET = 1;
    private static final Object LOCK = new Object();
    private static final ArrayMap<String, Entry> ENTRIES = new ArrayMap<>();
    private static Entry sLatest;
    private static final ExecutorService QUERY = Executors.newCachedThreadPool(r -> {
        Thread thread = new Thread(r, "droidloom-superdrag-content");
        thread.setDaemon(true);
        return thread;
    });

    static final class Captured {
        final int kind;
        final String text;
        final String name;
        final String mime;
        final int left;
        final int top;
        final int right;
        final int bottom;
        final ParcelFileDescriptor file;

        Captured(int kind, String text, String name, String mime, int left, int top,
                int right, int bottom, ParcelFileDescriptor file) {
            this.kind = kind;
            this.text = text;
            this.name = name;
            this.mime = mime;
            this.left = left;
            this.top = top;
            this.right = right;
            this.bottom = bottom;
            this.file = file;
        }
    }

    private static final class Entry {
        final String packageName;
        final IBinder binder;
        final IBinder.DeathRecipient death;
        final int uid;
        long touchedAt;

        Entry(String packageName, IBinder binder, IBinder.DeathRecipient death, int uid) {
            this.packageName = packageName;
            this.binder = binder;
            this.death = death;
            this.uid = uid;
            this.touchedAt = SystemClock.uptimeMillis();
        }
    }

    @Override public boolean onCreate() {
        return true;
    }

    @Override public Cursor query(Uri uri, String[] projection, String selection,
            String[] selectionArgs, String sortOrder) {
        return null;
    }

    @Override public String getType(Uri uri) {
        return null;
    }

    @Override public Uri insert(Uri uri, ContentValues values) {
        return null;
    }

    @Override public int delete(Uri uri, String selection, String[] selectionArgs) {
        return 0;
    }

    @Override public int update(Uri uri, ContentValues values, String selection,
            String[] selectionArgs) {
        return 0;
    }

    @Override public Bundle call(String method, String arg, Bundle extras) {
        int callingUid = Binder.getCallingUid();
        if ("touch".equals(method)) {
            if (arg != null) {
                synchronized (LOCK) {
                    Entry entry = ENTRIES.get(arg);
                    if (entry != null && entry.uid == callingUid) {
                        entry.touchedAt = SystemClock.uptimeMillis();
                        sLatest = entry;
                    }
                }
            }
            return null;
        }
        if (!"register".equals(method) || arg == null || extras == null) {
            return null;
        }
        IBinder binder = extras.getBinder("callback");
        if (binder == null) {
            return null;
        }
        try {
            int expected = getContext().getPackageManager().getPackageUid(arg, 0);
            if (expected != callingUid) {
                Log.w(TAG, "callback rejected package=" + arg
                        + " uid=" + callingUid + " expected=" + expected);
                return null;
            }
        } catch (Throwable error) {
            Log.w(TAG, "callback package lookup failed: " + error);
            return null;
        }
        register(arg, binder, callingUid);
        return new Bundle();
    }

    private static void register(String packageName, IBinder binder, int uid) {
        Entry previous = null;
        Entry entry = new Entry(packageName, binder, () -> unregister(packageName, binder), uid);
        try {
            binder.linkToDeath(entry.death, 0);
        } catch (RemoteException error) {
            Log.w(TAG, "callback binder already dead: " + error);
            return;
        }
        synchronized (LOCK) {
            previous = ENTRIES.put(packageName, entry);
            sLatest = entry;
        }
        if (previous != null) {
            try {
                previous.binder.unlinkToDeath(previous.death, 0);
            } catch (Throwable ignored) {
            }
        }
    }

    private static void unregister(String packageName, IBinder binder) {
        synchronized (LOCK) {
            Entry entry = ENTRIES.get(packageName);
            if (entry != null && entry.binder == binder) {
                ENTRIES.remove(packageName);
                if (sLatest == entry) sLatest = null;
            }
        }
    }

    /** Returns the current content for packageName, or null if unavailable. */
    public static Captured getContent(String packageName, long timeoutMs) {
        if (packageName == null) {
            return null;
        }
        final IBinder binder;
        synchronized (LOCK) {
            Entry entry = ENTRIES.get(packageName);
            binder = entry == null ? null : entry.binder;
        }
        if (binder == null) {
            return null;
        }
        return query(binder, timeoutMs);
    }

    /**
     * Fallback for when the accessibility window does not expose a package
     * name. Only a callback registered within maxAgeMs of the touch can belong
     * to the foreground gesture, so stale entries from other apps are ignored.
     */
    public static Captured getLatestContent(long timeoutMs, long maxAgeMs) {
        final IBinder binder;
        long age;
        synchronized (LOCK) {
            Entry entry = sLatest;
            age = entry == null ? -1 : SystemClock.uptimeMillis() - entry.touchedAt;
            binder = entry == null ? null : entry.binder;
        }
        if (binder == null || age > maxAgeMs) {
            return null;
        }
        return query(binder, timeoutMs);
    }

    private static Captured query(IBinder binder, long timeoutMs) {
        Future<Captured> future = QUERY.submit(() -> transact(binder));
        try {
            return future.get(timeoutMs, TimeUnit.MILLISECONDS);
        } catch (Throwable error) {
            future.cancel(true);
            return null;
        }
    }

    private static Captured transact(IBinder binder) {
        Parcel data = Parcel.obtain();
        Parcel reply = Parcel.obtain();
        ParcelFileDescriptor file = null;
        try {
            if (!binder.transact(TRANSACTION_GET, data, reply, 0)) {
                return null;
            }
            int kind = reply.readInt();
            String text = reply.readString();
            String name = reply.readString();
            String mime = reply.readString();
            int left = reply.readInt();
            int top = reply.readInt();
            int right = reply.readInt();
            int bottom = reply.readInt();
            int hasFile = reply.readInt();
            if (hasFile != 0) {
                file = reply.readFileDescriptor();
            }
            if (kind == 0) {
                if (file != null) {
                    try { file.close(); } catch (Throwable ignored) { }
                }
                return null;
            }
            return new Captured(kind, text, name, mime, left, top, right, bottom, file);
        } catch (Throwable error) {
            if (file != null) {
                try { file.close(); } catch (Throwable ignored) { }
            }
            return null;
        } finally {
            reply.recycle();
            data.recycle();
        }
    }
}
