/* Copyright 2026 Droidloom. SPDX-License-Identifier: GPL-3.0-or-later */
package com.android.systemui.clipboard;

import android.content.ContentProvider;
import android.content.ContentValues;
import android.database.Cursor;
import android.database.MatrixCursor;
import android.net.Uri;
import android.os.ParcelFileDescriptor;
import android.provider.OpenableColumns;
import java.io.File;
import java.io.FileNotFoundException;
import java.util.List;

/** Imported content is read-only and accessible only through Android URI grants. */
public final class ClipboardProvider extends ContentProvider {
    static final String AUTHORITY = "com.android.systemui.droidloom.clipboard";
    private static ClipboardBridge.Stored current;
    private static volatile String openedId;
    static synchronized void replace(ClipboardBridge.Stored next) {
        ClipboardBridge.Stored old = current; current = next;
        if (old != null && old != next) old.close();
    }
    static Uri uri(String id, int index, String name) {
        return new Uri.Builder().scheme("content").authority(AUTHORITY)
                .appendPath(id).appendPath(Integer.toString(index))
                .appendEncodedPath(encodePathSegment(name)).build();
    }
    /**
     * Keep non-ASCII filename characters literal in the URI path segment.
     * Android decodes percent-encoded segments correctly, but some paste
     * consumers (WeChat) copy the encoded path text into the attachment name;
     * literal UTF-8 keeps both decoded and string-based consumers readable.
     * Encode only ASCII characters that are unsafe inside a path segment.
     */
    static String encodePathSegment(String value) {
        if (value == null || value.isEmpty()) return "";
        StringBuilder out = new StringBuilder(value.length());
        for (int i = 0; i < value.length(); ) {
            int cp = value.codePointAt(i);
            if (cp >= 0x80) {
                out.appendCodePoint(cp);
            } else if (isPathSegmentChar(cp)) {
                out.append((char) cp);
            } else {
                byte[] bytes = new String(Character.toChars(cp))
                        .getBytes(java.nio.charset.StandardCharsets.UTF_8);
                for (byte b : bytes) {
                    int v = b & 0xff;
                    out.append('%');
                    out.append(Character.toUpperCase(Character.forDigit((v >> 4) & 0xf, 16)));
                    out.append(Character.toUpperCase(Character.forDigit(v & 0xf, 16)));
                }
            }
            i += Character.charCount(cp);
        }
        return out.toString();
    }
    private static boolean isPathSegmentChar(int c) {
        return (c >= 'A' && c <= 'Z') || (c >= 'a' && c <= 'z')
                || (c >= '0' && c <= '9')
                || "-._~!$&'()*+,;=:@".indexOf(c) >= 0;
    }
    static boolean wasOpened(String id) { return id != null && id.equals(openedId); }
    private static synchronized Entry entry(Uri uri) throws FileNotFoundException {
        try {
            List<String> parts = uri.getPathSegments();
            if (!AUTHORITY.equals(uri.getAuthority()) || parts.size() < 2 || parts.size() > 3
                    || current == null
                    || !parts.get(0).equals(current.description.getString("id"))) throw new Exception();
            int index = Integer.parseInt(parts.get(1));
            if (index < 0 || index >= current.files.size()) throw new Exception();
            org.json.JSONObject blob = current.description.getJSONArray("blobs").getJSONObject(index);
            return new Entry(current.files.get(index), blob.getString("name"), blob.getString("mime"));
        } catch (Exception e) { throw new FileNotFoundException("Clipboard content expired"); }
    }
    private static final class Entry {
        final File file; final String name; final String mime;
        Entry(File f, String n, String m) { file=f; name=n; mime=m; }
    }
    @Override public boolean onCreate() { return true; }
    @Override public ParcelFileDescriptor openFile(Uri uri, String mode) throws FileNotFoundException {
        if (!"r".equals(mode)) throw new FileNotFoundException("Read-only clipboard");
        synchronized (ClipboardProvider.class) {
            Entry e = entry(uri);
            List<String> parts = uri.getPathSegments();
            if (!parts.isEmpty()) openedId = parts.get(0);
            return ParcelFileDescriptor.open(e.file, ParcelFileDescriptor.MODE_READ_ONLY);
        }
    }
    @Override public String getType(Uri uri) { try {return entry(uri).mime;}catch(FileNotFoundException e){return null;} }
    @Override public Cursor query(Uri uri, String[] projection, String selection, String[] args, String sort) {
        try {
            Entry e=entry(uri);
            List<String> parts=uri.getPathSegments();
            if(!parts.isEmpty()) openedId=parts.get(0);
            if(projection==null) projection=new String[]{OpenableColumns.DISPLAY_NAME,OpenableColumns.SIZE,"_data"};
            MatrixCursor cursor=new MatrixCursor(projection);Object[] row=new Object[projection.length];
            for(int i=0;i<projection.length;i++){
                if(OpenableColumns.DISPLAY_NAME.equals(projection[i]))row[i]=e.name;
                if(OpenableColumns.SIZE.equals(projection[i]))row[i]=e.file.length();
                if("_data".equals(projection[i]))row[i]=e.file.getAbsolutePath();
            }
            cursor.addRow(row);return cursor;
        }catch(FileNotFoundException e){return null;}
    }
    @Override public Uri insert(Uri uri, ContentValues v){throw new UnsupportedOperationException();}
    @Override public int update(Uri uri,ContentValues v,String s,String[] a){throw new UnsupportedOperationException();}
    @Override public int delete(Uri uri,String s,String[] a){throw new UnsupportedOperationException();}
}
