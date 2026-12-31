/* Copyright 2026 Droidloom. SPDX-License-Identifier: GPL-3.0-or-later */
package com.android.server.wm;

import android.app.UriGrantsManager;
import android.content.BroadcastReceiver;
import android.content.ClipData;
import android.content.ClipDescription;
import android.content.Context;
import android.content.Intent;
import android.content.IntentFilter;
import android.graphics.Rect;
import android.net.Uri;
import android.os.Binder;
import android.os.Handler;
import android.os.HandlerThread;
import android.os.IBinder;
import android.os.RemoteException;
import android.os.SystemClock;
import android.util.ArrayMap;
import android.util.ArraySet;
import android.util.Slog;
import android.view.DragEvent;
import android.view.IWindow;
import android.view.SurfaceControl;
import android.view.View;
import com.android.internal.view.IDragAndDropPermissions;
import com.android.server.LocalServices;
import com.android.server.uri.UriGrantsManagerInternal;
import java.util.ArrayDeque;
import java.util.ArrayList;

/**
 * Android-originated drags cross the presenter's Wayland drag channel. The
 * framework remains the owner of target windows and DragEvent dispatch while
 * the presenter decides whether the pointer is over a Wayland or Android
 * surface.
 */
final class DroidloomDragBridge {
    private static final String TAG = "DroidloomDrag";
    private static final String ACTION_START = "com.android.droidloom.action.START_ANDROID_DRAG";
    private static final String ACTION_CANCEL = "com.android.droidloom.action.CANCEL_ANDROID_DRAG";
    private static final String ACTION_EVENT = "com.android.droidloom.action.ANDROID_DRAG_EVENT";
    private static final String ACTION_SYSTEM_START =
            "com.android.droidloom.action.START_SYSTEM_DRAG";
    private static final int EVENT_TIMEOUT_MS = 1500;
    private static final int DROP_TIMEOUT_MS = 5000;
    private static final int KNOWN_TOKEN_LIMIT = 128;

    private final ActivityTaskManagerService mAtm;
    private final WindowManagerService mWms;
    private final Handler mHandler;
    private final Object mLock = new Object();
    private final ArrayMap<String, Session> mSessions = new ArrayMap<>();
    private final ArrayMap<IBinder, Session> mTokens = new ArrayMap<>();
    private final ArraySet<IBinder> mKnownTokens = new ArraySet<>();
    private final ArrayDeque<IBinder> mKnownTokenOrder = new ArrayDeque<>();
    private final ArrayMap<IBinder, Session> mDropWait = new ArrayMap<>();
    private long mNextId;

    DroidloomDragBridge(ActivityTaskManagerService atm, WindowManagerService wms) {
        mAtm = atm;
        mWms = wms;
        HandlerThread thread = new HandlerThread("DroidloomDrag");
        thread.start();
        mHandler = new Handler(thread.getLooper());
        IntentFilter events = new IntentFilter(ACTION_EVENT);
        events.addAction(ACTION_SYSTEM_START);
        mAtm.mContext.registerReceiver(new BroadcastReceiver() {
            @Override public void onReceive(Context context, Intent intent) {
                if (intent != null && ACTION_SYSTEM_START.equals(intent.getAction())) {
                    onSystemStart(intent);
                } else {
                    onSystemUiEvent(intent);
                }
            }
        }, events, android.Manifest.permission.STATUS_BAR_SERVICE, mHandler,
                Context.RECEIVER_EXPORTED);
    }

    private static final class Session {
        final String id;
        final IBinder token;
        final long taskId;
        final IWindow sourceClient;
        final IBinder sourceBinder;
        final int sourceUid;
        final int flags;
        final ClipData data;
        final ClipDescription description;
        final DragAndDropPermissionsHandler exportPermissions;
        final boolean system;
        final ArraySet<IBinder> notified = new ArraySet<>();
        final ArrayMap<IBinder, IWindow> clients = new ArrayMap<>();
        IBinder currentTarget;
        IWindow currentTargetClient;
        String currentTargetPackage;
        int currentTargetUser;
        DragAndDropPermissionsHandler dropPermissions;
        IBinder dropWindow;
        boolean active = true;
        boolean hadHostContact;
        Runnable startTimeout;
        Runnable dropTimeout;

        Session(String id, IBinder token, long taskId, IWindow sourceClient, IBinder sourceBinder,
                int sourceUid, int flags, ClipData data,
                DragAndDropPermissionsHandler exportPermissions, boolean system) {
            this.id = id;
            this.token = token;
            this.taskId = taskId;
            this.sourceClient = sourceClient;
            this.sourceBinder = sourceBinder;
            this.sourceUid = sourceUid;
            this.flags = flags;
            this.data = data;
            this.description = data.getDescription();
            this.exportPermissions = exportPermissions;
            this.system = system;
        }

        int eventFlags() {
            return flags | View.DRAG_FLAG_GLOBAL | View.DRAG_FLAG_GLOBAL_URI_READ;
        }
    }

    boolean isHostDragWindow(IWindow window) {
        if (window == null) return false;
        synchronized (mWms.mGlobalLock) {
            WindowState win = mWms.windowForClient(null, window);
            if (win == null) return false;
            Task task = win.getTask();
            return task != null && task.isAttached() && task.mUserId == 0
                    && task.getDisplayId() == 0 && task.isLeafTask()
                    && task.isActivityTypeStandard() && task.realActivity != null;
        }
    }

    /**
     * Called from DragDropController with WMS's global lock held.
     */
    IBinder startHostDrag(int callerPid, int callerUid, IWindow window, int flags, float touchX,
            float touchY, float thumbCenterX, float thumbCenterY, ClipData data) {
        if (!DroidloomTaskBackend.ENABLED || data == null || window == null) return null;
        final Task task;
        final WindowState source;
        final Rect bounds;
        synchronized (mWms.mGlobalLock) {
            source = mWms.windowForClient(null, window);
            if (source == null || source.mClient == null) return null;
            task = source.getTask();
            if (task == null || !task.isAttached() || task.mUserId != 0
                    || task.getDisplayId() != 0 || !task.isLeafTask()
                    || !task.isActivityTypeStandard() || task.realActivity == null) return null;
            bounds = new Rect(task.getBounds());
        }
        final IBinder token = new Binder();
        final String id;
        final DragAndDropPermissionsHandler exportPermissions;
        synchronized (mLock) {
            if (!mSessions.isEmpty()) return null;
            id = "droidloom-drag-" + Long.toHexString(SystemClock.elapsedRealtimeNanos())
                    + "-" + (++mNextId);
        }
        try {
            exportPermissions = new DragAndDropPermissionsHandler(mWms.mGlobalLock, data,
                    callerUid, "com.android.systemui", Intent.FLAG_GRANT_READ_URI_PERMISSION,
                    0 /* source user */, 0 /* target user */);
            exportPermissions.takeTransient();
        } catch (Exception error) {
            Slog.w(TAG, "Unable to grant SystemUI drag URI access", error);
            return null;
        }
        final float startX = Math.max(0f, Math.min(touchX, Math.max(0, bounds.width() - 1)));
        final float startY = Math.max(0f, Math.min(touchY, Math.max(0, bounds.height() - 1)));
        final Session session = new Session(id, token, task.mTaskId, source.mClient,
                source.mClient.asBinder(), callerUid, flags, data, exportPermissions, false);
        synchronized (mLock) {
            if (!mSessions.isEmpty()) {
                releaseQuietly(exportPermissions);
                return null;
            }
            mSessions.put(id, session);
            mTokens.put(token, session);
            rememberTokenLocked(token);
        }
        session.startTimeout = () -> {
            synchronized (mLock) {
                if (session.active && !session.hadHostContact) finishSessionLocked(session, false);
            }
        };
        mHandler.post(() -> beginSession(session, startX, startY));
        mHandler.postDelayed(session.startTimeout, EVENT_TIMEOUT_MS);
        return token;
    }

    /**
     * A system-wide gesture (long-press text/image) starts a drag without an
     * app having called View.startDragAndDrop. The originating task still
     * supplies the Wayland origin surface and the Android task id.
     */
    private void onSystemStart(Intent intent) {
        if (!DroidloomTaskBackend.ENABLED || intent == null) return;
        final String id = intent.getStringExtra("id");
        final ClipData data = intent.getParcelableExtra("clip", ClipData.class);
        final long extraTask = intent.getLongExtra("task", -1);
        final String packageName = intent.getStringExtra("package");
        final float touchX = intent.getFloatExtra("x", 0f);
        final float touchY = intent.getFloatExtra("y", 0f);
        if (id == null || !id.matches("[A-Za-z0-9-]{1,96}") || data == null) return;
        final int sourceUid;
        try {
            sourceUid = mAtm.mContext.getPackageManager().getPackageUid(
                    "com.android.systemui", 0);
        } catch (Exception error) {
            Slog.w(TAG, "System drag: SystemUI package unavailable", error);
            return;
        }
        final IWindow client;
        final IBinder sourceBinder;
        final long taskId;
        final Rect bounds;
        synchronized (mWms.mGlobalLock) {
            Task task = null;
            if (extraTask > 0 && extraTask <= Integer.MAX_VALUE) {
                task = findSystemDragTask((int) extraTask, packageName);
            }
            if (task == null && packageName != null) {
                task = findSystemDragTask(-1, packageName);
            }
            if (task == null) return;
            taskId = task.mTaskId;
            bounds = new Rect(task.getBounds());
            final ActivityRecord top = task.getTopNonFinishingActivity();
            final WindowState window = top == null ? null : top.findMainWindow();
            client = window == null ? null : window.mClient;
            sourceBinder = client == null ? null : client.asBinder();
        }
        final IBinder token = new Binder();
        final float startX = Math.max(0f, Math.min(touchX, Math.max(0, bounds.width() - 1)));
        final float startY = Math.max(0f, Math.min(touchY, Math.max(0, bounds.height() - 1)));
        final Session session = new Session(id, token, taskId, client, sourceBinder,
                sourceUid, View.DRAG_FLAG_GLOBAL | View.DRAG_FLAG_GLOBAL_URI_READ, data, null,
                true);
        synchronized (mLock) {
            if (!mSessions.isEmpty()) return;
            mSessions.put(id, session);
            mTokens.put(token, session);
            rememberTokenLocked(token);
        }
        session.startTimeout = () -> {
            synchronized (mLock) {
                if (session.active && !session.hadHostContact) finishSessionLocked(session, false);
            }
        };
        mHandler.post(() -> beginSession(session, startX, startY));
        mHandler.postDelayed(session.startTimeout, EVENT_TIMEOUT_MS);
    }

    private Task findSystemDragTask(int taskId, String packageName) {
        final Task[] found = new Task[1];
        mAtm.mRootWindowContainer.forAllLeafTasks(task -> {
            if (found[0] != null || task == null || !task.isAttached() || task.mUserId != 0
                    || task.getDisplayId() != 0 || !task.isLeafTask()
                    || !task.isActivityTypeStandard() || task.realActivity == null) return;
            if (taskId > 0 && task.mTaskId != taskId) return;
            if (taskId <= 0 && (packageName == null
                    || !packageName.equals(task.realActivity.getPackageName()))) return;
            if (found[0] == null || (task.isFocused()
                    && !found[0].isFocused())) {
                found[0] = task;
            }
        }, true);
        return found[0];
    }

    private void rememberTokenLocked(IBinder token) {
        if (mKnownTokens.add(token)) {
            mKnownTokenOrder.addLast(token);
            while (mKnownTokenOrder.size() > KNOWN_TOKEN_LIMIT) {
                mKnownTokens.remove(mKnownTokenOrder.removeFirst());
            }
        }
    }

    private void beginSession(Session session, float x, float y) {
        synchronized (mLock) {
            if (!session.active || mSessions.get(session.id) != session) return;
        }
        if (!session.system && session.sourceClient != null) {
            sendEvent(session.sourceClient, DragEvent.ACTION_DRAG_STARTED, x, y,
                    session.eventFlags(), session.description, session.data, null);
            synchronized (mLock) {
                if (!session.active) return;
                session.notified.add(session.sourceBinder);
                session.clients.put(session.sourceBinder, session.sourceClient);
            }
        }
        Intent start = new Intent(ACTION_START);
        start.setPackage("com.android.systemui");
        start.addFlags(Intent.FLAG_RECEIVER_FOREGROUND);
        start.putExtra("id", session.id);
        start.putExtra("task", session.taskId);
        start.putExtra("x", x);
        start.putExtra("y", y);
        start.putExtra("clip", session.data);
        try {
            mWms.mContext.sendBroadcast(start, android.Manifest.permission.STATUS_BAR_SERVICE);
        } catch (Exception error) {
            Slog.w(TAG, "Unable to start SystemUI drag export", error);
            synchronized (mLock) {
                if (session.active) finishSessionLocked(session, false);
            }
        }
    }

    private void onSystemUiEvent(Intent intent) {
        if (intent == null) return;
        String id = intent.getStringExtra("id");
        String kind = intent.getStringExtra("kind");
        if (id == null || kind == null) return;
        switch (kind) {
            case "started":
                synchronized (mLock) {
                    Session session = mSessions.get(id);
                    if (session != null && session.active) {
                        session.hadHostContact = true;
                        removeCallbacksLocked(session);
                    }
                }
                break;
            case "result":
                finishById(id, intent.getBooleanExtra("accepted", false));
                break;
            case "hover":
                hover(id, intent.getLongExtra("task", -1),
                        intent.getFloatExtra("x", 0), intent.getFloatExtra("y", 0));
                break;
            case "drop":
                drop(id, intent.getLongExtra("task", -1),
                        intent.getFloatExtra("x", 0), intent.getFloatExtra("y", 0));
                break;
            case "leave":
                leave(id);
                break;
            default:
                break;
        }
    }

    private void finishById(String id, boolean accepted) {
        synchronized (mLock) {
            Session session = mSessions.get(id);
            if (session == null || !session.active) return;
            session.hadHostContact = true;
            removeCallbacksLocked(session);
            finishSessionLocked(session, accepted);
        }
    }

    private void hover(String id, long taskId, float x, float y) {
        final Session session;
        final Target target;
        synchronized (mLock) {
            session = mSessions.get(id);
            if (session == null || !session.active) return;
            session.hadHostContact = true;
            removeCallbacksLocked(session);
        }
        target = findTarget(taskId, x, y);
        if (target == null) return;
        synchronized (mLock) {
            if (!session.active || mSessions.get(id) != session) return;
            if (session.currentTarget != null && !session.currentTarget.equals(target.binder)) {
                sendEvent(session.currentTargetClient, DragEvent.ACTION_DRAG_EXITED, 0, 0,
                        session.eventFlags(), session.description, null, null);
            }
            if (!session.notified.contains(target.binder)) {
                session.notified.add(target.binder);
                session.clients.put(target.binder, target.client);
                sendEvent(target.client, DragEvent.ACTION_DRAG_STARTED, target.x, target.y,
                        session.eventFlags(), session.description, session.data, null);
            }
            session.currentTarget = target.binder;
            session.currentTargetClient = target.client;
            session.currentTargetPackage = target.packageName;
            session.currentTargetUser = target.user;
            sendEvent(target.client, DragEvent.ACTION_DRAG_LOCATION, target.x, target.y,
                    session.eventFlags(), session.description, session.data, null);
        }
    }

    private void leave(String id) {
        synchronized (mLock) {
            Session session = mSessions.get(id);
            if (session == null || !session.active || session.currentTarget == null) return;
            session.hadHostContact = true;
            removeCallbacksLocked(session);
            sendEvent(session.currentTargetClient, DragEvent.ACTION_DRAG_EXITED, 0, 0,
                    session.eventFlags(), session.description, null, null);
            session.currentTarget = null;
            session.currentTargetClient = null;
            session.currentTargetPackage = null;
        }
    }

    private void drop(String id, long taskId, float x, float y) {
        final Session session;
        final Target target;
        synchronized (mLock) {
            session = mSessions.get(id);
            if (session == null || !session.active) return;
            session.hadHostContact = true;
            removeCallbacksLocked(session);
        }
        target = findTarget(taskId, x, y);
        if (target == null) {
            finishById(id, false);
            return;
        }
        grantDropUris(session.data, session.sourceUid, target.packageName, target.user);
        synchronized (mLock) {
            if (!session.active || mSessions.get(id) != session) return;
            if (!session.notified.contains(target.binder)) {
                session.notified.add(target.binder);
                session.clients.put(target.binder, target.client);
                sendEvent(target.client, DragEvent.ACTION_DRAG_STARTED, target.x, target.y,
                        session.eventFlags(), session.description, session.data, null);
            }
            session.currentTarget = target.binder;
            session.currentTargetClient = target.client;
            session.currentTargetPackage = target.packageName;
            session.currentTargetUser = target.user;
            DragAndDropPermissionsHandler permissions = null;
            if (session.data != null) {
                permissions = new DragAndDropPermissionsHandler(mWms.mGlobalLock, session.data,
                        session.sourceUid, target.packageName, Intent.FLAG_GRANT_READ_URI_PERMISSION,
                        0 /* source user */, target.user);
            }
            session.dropPermissions = permissions;
            session.dropWindow = target.binder;
            mDropWait.put(target.binder, session);
            sendEvent(target.client, DragEvent.ACTION_DROP, target.x, target.y,
                    session.eventFlags(), session.description, session.data, permissions);
            session.dropTimeout = () -> {
                synchronized (mLock) {
                    if (session.active && mDropWait.get(target.binder) == session) {
                        mDropWait.remove(target.binder);
                        finishSessionLocked(session, false);
                    }
                }
            };
            mHandler.postDelayed(session.dropTimeout, DROP_TIMEOUT_MS);
        }
    }

    private Target findTarget(long taskId, float x, float y) {
        if (taskId <= 0) return null;
        synchronized (mWms.mGlobalLock) {
            Task task = mAtm.mRootWindowContainer.anyTaskForId((int) taskId,
                    RootWindowContainer.MATCH_ATTACHED_TASK_ONLY);
            if (task == null || !task.isAttached() || task.mUserId != 0
                    || task.getDisplayId() != 0 || !task.isLeafTask()
                    || !task.isActivityTypeStandard() || task.realActivity == null) return null;
            ActivityRecord top = task.getTopNonFinishingActivity();
            WindowState window = top == null ? null : top.findMainWindow();
            if (window == null || window.mClient == null) return null;
            Rect bounds = task.getBounds();
            return new Target(window.mClient, window.mClient.asBinder(),
                    window.getOwningPackage(), window.getDisplayId(), window.getOwningUid(),
                    scaleNormalized(x, bounds.width()), scaleNormalized(y, bounds.height()));
        }
    }

    private static final class Target {
        final IWindow client;
        final IBinder binder;
        final String packageName;
        final int displayId;
        final int user;
        final float x, y;

        Target(IWindow client, IBinder binder, String packageName, int displayId, int uid,
                float x, float y) {
            this.client = client;
            this.binder = binder;
            this.packageName = packageName;
            this.displayId = displayId;
            this.user = android.os.UserHandle.getUserId(uid);
            this.x = x;
            this.y = y;
        }
    }

    private static float scaleNormalized(float value, int length) {
        if (length <= 0) return 0f;
        if (!Float.isFinite(value)) return length / 2f;
        return Math.max(0f, Math.min(value, 1f)) * Math.max(0, length - 1);
    }

    private void grantDropUris(ClipData data, int sourceUid, String targetPackage,
            int targetUser) {
        if (data == null) return;
        final ArrayList<Uri> uris = new ArrayList<>();
        data.collectUris(uris);
        if (uris.isEmpty()) return;
        final UriGrantsManagerInternal grants =
                LocalServices.getService(UriGrantsManagerInternal.class);
        if (grants == null) return;
        final IBinder owner = grants.newUriPermissionOwner("droidloom-drag");
        for (Uri uri : uris) {
            try {
                UriGrantsManager.getService().grantUriPermissionFromOwner(owner, sourceUid,
                        targetPackage, uri, Intent.FLAG_GRANT_READ_URI_PERMISSION, 0, targetUser);
            } catch (Exception error) {
                Slog.w(TAG, "Drag URI grant failed", error);
            }
        }
        mHandler.postDelayed(() -> {
            try {
                grants.revokeUriPermissionFromOwner(owner, null,
                        Intent.FLAG_GRANT_READ_URI_PERMISSION, 0);
            } catch (Exception error) {
                Slog.w(TAG, "Drag URI revoke failed", error);
            }
        }, 30_000);
    }

    boolean handleDropResult(IWindow window, boolean consumed) {
        if (window == null) return false;
        final Session session;
        synchronized (mLock) {
            session = mDropWait.remove(window.asBinder());
            if (session == null || !session.active) return false;
            session.hadHostContact = true;
            removeCallbacksLocked(session);
        }
        mHandler.post(() -> {
            synchronized (mLock) {
                if (session.active) finishSessionLocked(session, consumed);
            }
        });
        return true;
    }

    boolean cancelHostDrag(IBinder token) {
        if (token == null) return false;
        final Session session;
        synchronized (mLock) {
            if (!mKnownTokens.contains(token)) return false;
            session = mTokens.get(token);
        }
        if (session == null) return true;
        Intent cancel = new Intent(ACTION_CANCEL);
        cancel.setPackage("com.android.systemui");
        cancel.putExtra("id", session.id);
        try {
            mWms.mContext.sendBroadcast(cancel, android.Manifest.permission.STATUS_BAR_SERVICE);
        } catch (Exception ignored) { }
        synchronized (mLock) {
            if (session.active) {
                removeCallbacksLocked(session);
                finishSessionLocked(session, false);
            }
        }
        return true;
    }

    private void removeCallbacksLocked(Session session) {
        if (session.startTimeout != null) mHandler.removeCallbacks(session.startTimeout);
        if (session.dropTimeout != null) mHandler.removeCallbacks(session.dropTimeout);
    }

    private void finishSessionLocked(Session session, boolean result) {
        if (!session.active) return;
        session.active = false;
        mSessions.remove(session.id);
        mTokens.remove(session.token);
        if (session.dropWindow != null) mDropWait.remove(session.dropWindow);
        removeCallbacksLocked(session);
        for (IBinder binder : session.notified) {
            IWindow client = session.clients.get(binder);
            if (client == null && binder.equals(session.sourceBinder)) client = session.sourceClient;
            if (client == null) continue;
            sendEvent(client, DragEvent.ACTION_DRAG_ENDED, 0, 0, session.eventFlags(),
                    null, null, null, result);
        }
        releaseQuietly(session.dropPermissions);
        releaseQuietly(session.exportPermissions);
    }

    private static void releaseQuietly(DragAndDropPermissionsHandler permissions) {
        if (permissions == null) return;
        try {
            permissions.release();
        } catch (Exception ignored) { }
    }

    private void sendEvent(IWindow client, int action, float x, float y, int flags,
            ClipDescription description, ClipData data, IDragAndDropPermissions permissions) {
        sendEvent(client, action, x, y, flags, description, data, permissions, false);
    }

    private void sendEvent(IWindow client, int action, float x, float y, int flags,
            ClipDescription description, ClipData data, IDragAndDropPermissions permissions,
            boolean result) {
        if (client == null) return;
        DragEvent event = DragEvent.obtain(action, x, y, 0f, 0f, 0, flags, 0 /* inputSource */,
                0 /* metaState */, null, description, data, null, permissions, result);
        try {
            client.dispatchDragEvent(event);
        } catch (RemoteException error) {
            Slog.w(TAG, "Drag event dispatch failed", error);
        } finally {
            event.recycle();
        }
    }
}
