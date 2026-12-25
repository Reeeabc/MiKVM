import android.content.AttributionSource;
import android.content.ContentResolver;
import android.content.Context;
import android.content.ContextWrapper;
import android.content.IContentProvider;
import java.io.BufferedReader;
import java.io.InputStreamReader;
import java.lang.reflect.Constructor;
import java.lang.reflect.InvocationHandler;
import java.lang.reflect.Method;
import java.lang.reflect.Proxy;

/**
 * Ultra-lightweight, 100% self-contained 3px transparent TV edge hover sensor for MiKVM Phase 2.
 * Runs via `app_process` with ZERO dependency on `scrcpy-server` internal classes (supports both
 * rootless `com.android.shell` with `appops SYSTEM_ALERT_WINDOW allow` and rooted `su 1000`).
 *
 * Protocol:
 *   stdout:
 *     READY <w> <h>     - Overlay attached & ready
 *     H <0..10000>      - Mouse hovering on edge strip at normalized position ratio (x10000)
 *     L                 - Mouse left edge strip
 *     ERR <reason>      - Startup failed
 *   stdin:
 *     S LEFT|RIGHT|TOP|BOTTOM|HIDE  - Move or hide edge strip dynamically
 *     Q                             - Remove view cleanly & System.exit(0)
 */
public class MiTVEdge {
    /**
     * Minimal no-op ContentResolver backed by a dynamic IContentProvider proxy so ViewRootImpl /
     * Settings.System / Settings.Global queries inside `app_process` cleanly fall back to defaults
     * instead of throwing SecurityException or NullPointerException.
     */
    private static final class SafeContentResolver extends ContentResolver {
        private final IContentProvider dummyProvider;

        SafeContentResolver(Context ctx) {
            super(ctx);
            this.dummyProvider = createDummyProvider();
        }

        private static IContentProvider createDummyProvider() {
            try {
                final Class<?> bundleCls = Class.forName("android.os.Bundle");
                final Constructor<?> bundleCtor = bundleCls.getConstructor();
                return (IContentProvider) Proxy.newProxyInstance(
                        IContentProvider.class.getClassLoader(),
                        new Class<?>[]{IContentProvider.class},
                        new InvocationHandler() {
                            @Override
                            public Object invoke(Object proxy, Method method, Object[] args) throws Throwable {
                                String name = method.getName();
                                if ("toString".equals(name)) return "MiTVEdgeDummyProvider";
                                if ("hashCode".equals(name)) return 0;
                                if ("equals".equals(name)) return proxy == (args != null && args.length > 0 ? args[0] : null);
                                Class<?> rt = method.getReturnType();
                                if (rt == bundleCls) return bundleCtor.newInstance();
                                if (rt == boolean.class) return Boolean.FALSE;
                                if (rt == byte.class) return (byte) 0;
                                if (rt == short.class) return (short) 0;
                                if (rt == char.class) return (char) 0;
                                if (rt == int.class) return 0;
                                if (rt == long.class) return 0L;
                                if (rt == float.class) return 0.0f;
                                if (rt == double.class) return 0.0d;
                                return null;
                            }
                        }
                );
            } catch (Throwable ignored) {
                return null;
            }
        }

        @Override
        protected IContentProvider acquireProvider(Context c, String name) {
            return dummyProvider;
        }

        @Override
        public boolean releaseProvider(IContentProvider icp) {
            return true;
        }

        @Override
        protected IContentProvider acquireUnstableProvider(Context c, String name) {
            return dummyProvider;
        }

        @Override
        public boolean releaseUnstableProvider(IContentProvider icp) {
            return true;
        }

        @Override
        public void unstableProviderDied(IContentProvider icp) {
        }
    }

    /**
     * Self-contained ContextWrapper for `com.android.shell` / system `app_process` sessions
     * (replaces any dependency on scrcpy's internal FakeContext).
     * Keeps zero direct bytecode reference to API 31+ AttributionSource so Android 10/11 loads cleanly.
     */
    private static class ShellContext extends ContextWrapper {
        protected final int uid;
        protected final String pkgName;
        private final ContentResolver safeCr;

        ShellContext(Context base, int uid, String pkgName, ContentResolver safeCr) {
            super(base);
            this.uid = uid;
            this.pkgName = pkgName;
            this.safeCr = safeCr;
        }

        @Override
        public String getPackageName() {
            return pkgName;
        }

        @Override
        public String getOpPackageName() {
            return pkgName;
        }

        @Override
        public Context getApplicationContext() {
            return this;
        }

        @Override
        public ContentResolver getContentResolver() {
            return safeCr;
        }

        @Override
        public Context createPackageContext(String packageName, int flags) {
            return this;
        }

        @Override
        public int getDeviceId() {
            return 0; // Context.DEVICE_ID_DEFAULT (Android 14+)
        }
    }

    /**
     * API 31+ (Android 12+) extension loaded reflectively only when AttributionSource exists.
     */
    private static final class ShellContextApi31 extends ShellContext {
        private volatile AttributionSource cachedAttrSrc;

        ShellContextApi31(Context base, int uid, String pkgName, ContentResolver safeCr) {
            super(base, uid, pkgName, safeCr);
        }

        @Override
        public AttributionSource getAttributionSource() {
            AttributionSource cached = cachedAttrSrc;
            if (cached != null) {
                return cached;
            }
            try {
                Class<?> builderCls = Class.forName("android.content.AttributionSource$Builder");
                Object builder = builderCls.getConstructor(int.class).newInstance(uid);
                builderCls.getMethod("setPackageName", String.class).invoke(builder, pkgName);
                AttributionSource built = (AttributionSource) builderCls.getMethod("build").invoke(builder);
                cachedAttrSrc = built;
                return built;
            } catch (Throwable ignored) {
                return null;
            }
        }
    }

    private static Context wrapShellContext(Context sysCtx, int uid, String pkgName, ContentResolver safeCr) {
        int effectiveUid = uid >= 0 ? uid : 0;
        try {
            Class.forName("android.content.AttributionSource");
            Class<?> api31Cls = Class.forName(MiTVEdge.class.getName() + "$ShellContextApi31");
            Constructor<?> ctor = api31Cls.getDeclaredConstructor(
                    Context.class, int.class, String.class, ContentResolver.class);
            ctor.setAccessible(true);
            return (Context) ctor.newInstance(sysCtx, effectiveUid, pkgName, safeCr);
        } catch (Throwable ignored) {
            return new ShellContext(sysCtx, effectiveUid, pkgName, safeCr);
        }
    }
    private static final int TYPE_APPLICATION_OVERLAY = 2038;
    private static final int FLAG_NOT_FOCUSABLE = 0x00000008;
    private static final int FLAG_NOT_TOUCHABLE = 0x00000010;
    private static final int FLAG_NOT_TOUCH_MODAL = 0x00000020;
    private static final int FLAG_LAYOUT_IN_SCREEN = 0x00000100;
    private static final int FLAG_LAYOUT_NO_LIMITS = 0x00000200;
    private static final int BASE_OVERLAY_FLAGS =
            FLAG_NOT_FOCUSABLE | FLAG_NOT_TOUCH_MODAL | FLAG_LAYOUT_IN_SCREEN | FLAG_LAYOUT_NO_LIMITS;
    private static final int PIXEL_FORMAT_TRANSLUCENT = -3;

    private static final int GRAVITY_TOP = 0x30;
    private static final int GRAVITY_BOTTOM = 0x50;
    private static final int GRAVITY_LEFT = 0x03;
    private static final int GRAVITY_RIGHT = 0x05;

    private static final int ACTION_HOVER_MOVE = 7;
    private static final int ACTION_HOVER_ENTER = 9;
    private static final int ACTION_HOVER_EXIT = 10;

    private static final int VIEW_VISIBLE = 0;
    private static final int VIEW_GONE = 8;
    private static final int STRIP_PX = 3;
    private static final long HOVER_THROTTLE_NS = 16_000_000L;

    private static volatile String currentSide = "RIGHT";
    private static volatile int screenW = 1920;
    private static volatile int screenH = 1080;
    private static volatile long lastEmitNs = 0L;
    private static volatile int lastEmittedR10k = -1;
    private static int pendingTrailingR10k = -1;
    private static boolean trailingScheduled = false;

    private static Object windowMgr;
    private static Object edgeView;
    private static Object layoutParams;
    private static Object mainHandler;
    private static Method handlerPostDelayed;
    private static Method handlerRemoveCallbacks;
    private static Method wmUpdateView;
    private static Method wmRemoveView;
    private static Method viewSetVisibility;
    private static Method evGetActionMasked;
    private static Method evGetRawX;
    private static Method evGetRawY;

    private static final Runnable TRAILING_EMIT_RUNNABLE = new Runnable() {
        @Override
        public void run() {
            trailingScheduled = false;
            int r10k = pendingTrailingR10k;
            pendingTrailingR10k = -1;
            if (r10k < 0 || "HIDE".equals(currentSide) || r10k == lastEmittedR10k) {
                return;
            }
            lastEmitNs = System.nanoTime();
            lastEmittedR10k = r10k;
            emitHover(r10k);
        }
    };

    private static String normalizeSide(String raw) {
        if (raw == null) return "RIGHT";
        String up = raw.trim().toUpperCase(java.util.Locale.ROOT);
        if ("LEFT".equals(up) || "RIGHT".equals(up) || "TOP".equals(up)
                || "BOTTOM".equals(up) || "HIDE".equals(up)) {
            return up;
        }
        return "RIGHT";
    }

    public static void main(String[] args) {
        if (args != null && args.length > 0 && args[0] != null && !args[0].trim().isEmpty()) {
            currentSide = normalizeSide(args[0]);
        }

        try {
            Class<?> looperCls = Class.forName("android.os.Looper");
            looperCls.getMethod("prepareMainLooper").invoke(null);
            Object mainLooper = looperCls.getMethod("getMainLooper").invoke(null);

            Class<?> atCls = Class.forName("android.app.ActivityThread");
            Object at = atCls.getMethod("systemMain").invoke(null);

            int uid = -1;
            try {
                Class<?> procCls = Class.forName("android.os.Process");
                Object r = procCls.getMethod("myUid").invoke(null);
                if (r instanceof Integer) uid = (Integer) r;
            } catch (Throwable ignored) {
            }

            String pkgName = (uid == 2000) ? "com.android.shell" : "android";
            // Self-contained ActivityThread setup (replaces scrcpy Workarounds.apply())
            applyLocalWorkarounds(at, pkgName);

            Context sysCtx = (Context) atCls.getMethod("getSystemContext").invoke(at);
            if (uid == 2000) {
                patchShellContext(sysCtx, uid, pkgName);
            }

            // Always wrap sysCtx with SafeContentResolver + ShellContext (or ShellContextApi31 on
            // Android 12+) for both rootless uid 2000 and system/root sessions so ViewRootImpl.<init>
            // -> Settings.System.getInt() never fails in app_process without scrcpy-server.jar.
            ContentResolver safeCr = new SafeContentResolver(sysCtx);
            Context ctx = wrapShellContext(sysCtx, uid, pkgName, safeCr);
            attachInitialApplication(at, ctx);

            windowMgr = ctx.getClass().getMethod("getSystemService", String.class).invoke(ctx, "window");
            if (windowMgr == null) {
                fail("NO_WM");
                return;
            }

            queryScreenSize(windowMgr);

            Class<?> viewCls = Class.forName("android.view.View");
            Class<?> ctxCls = Class.forName("android.content.Context");
            Constructor<?> viewCtor = viewCls.getConstructor(ctxCls);
            edgeView = viewCtor.newInstance(ctx);
            viewSetVisibility = viewCls.getMethod("setVisibility", int.class);
            try {
                viewCls.getMethod("setBackgroundColor", int.class).invoke(edgeView, 0x00000000);
            } catch (Throwable ignored) {
            }

            Class<?> evCls = Class.forName("android.view.MotionEvent");
            evGetActionMasked = evCls.getMethod("getActionMasked");
            evGetRawX = evCls.getMethod("getRawX");
            evGetRawY = evCls.getMethod("getRawY");

            Class<?> hoverIfc = Class.forName("android.view.View$OnHoverListener");
            Object hoverProxy = Proxy.newProxyInstance(
                    hoverIfc.getClassLoader(),
                    new Class<?>[]{hoverIfc},
                    new InvocationHandler() {
                        @Override
                        public Object invoke(Object proxy, Method method, Object[] mArgs) {
                            String mName = method.getName();
                            if ("onHover".equals(mName) && mArgs != null && mArgs.length >= 2) {
                                handleHoverEvent(mArgs[1]);
                                return Boolean.TRUE;
                            }
                            if ("toString".equals(mName)) return "MiTVEdgeHover";
                            if ("hashCode".equals(mName)) return 0;
                            if ("equals".equals(mName)) return Boolean.valueOf(proxy == (mArgs != null && mArgs.length > 0 ? mArgs[0] : null));
                            return Boolean.FALSE;
                        }
                    }
            );
            viewCls.getMethod("setOnHoverListener", hoverIfc).invoke(edgeView, hoverProxy);

            Class<?> lpCls = Class.forName("android.view.WindowManager$LayoutParams");
            Class<?> vgLpCls = Class.forName("android.view.ViewGroup$LayoutParams");
            layoutParams = lpCls.getConstructor().newInstance();
            lpCls.getField("type").setInt(layoutParams, TYPE_APPLICATION_OVERLAY);
            int initFlags = BASE_OVERLAY_FLAGS;
            if ("HIDE".equals(currentSide)) {
                initFlags |= FLAG_NOT_TOUCHABLE;
            }
            lpCls.getField("flags").setInt(layoutParams, initFlags);
            lpCls.getField("format").setInt(layoutParams, PIXEL_FORMAT_TRANSLUCENT);
            lpCls.getField("packageName").set(layoutParams, pkgName);
            try {
                lpCls.getMethod("setTitle", CharSequence.class).invoke(layoutParams, "MiTVEdge");
            } catch (Throwable ignored) {
            }

            applySideToParams(currentSide);
            if ("HIDE".equals(currentSide)) {
                viewSetVisibility.invoke(edgeView, VIEW_GONE);
            }

            Class<?> handlerCls = Class.forName("android.os.Handler");
            mainHandler = handlerCls.getConstructor(looperCls).newInstance(mainLooper);
            final Method handlerPost = handlerCls.getMethod("post", Runnable.class);
            handlerPostDelayed = handlerCls.getMethod("postDelayed", Runnable.class, long.class);
            handlerRemoveCallbacks = handlerCls.getMethod("removeCallbacks", Runnable.class);

            Method wmAddView = windowMgr.getClass().getMethod("addView", viewCls, vgLpCls);
            wmUpdateView = windowMgr.getClass().getMethod("updateViewLayout", viewCls, vgLpCls);
            try {
                wmRemoveView = windowMgr.getClass().getMethod("removeViewImmediate", viewCls);
            } catch (Throwable ignored) {
                wmRemoveView = windowMgr.getClass().getMethod("removeView", viewCls);
            }
            wmAddView.invoke(windowMgr, edgeView, layoutParams);

            synchronized (System.out) {
                System.out.println("READY " + screenW + " " + screenH);
                System.out.flush();
            }

            Thread stdinThread = new Thread(new Runnable() {
                @Override
                public void run() {
                    try (BufferedReader br = new BufferedReader(new InputStreamReader(System.in))) {
                        String line;
                        while ((line = br.readLine()) != null) {
                            final String cmd = line.trim();
                            if (cmd.isEmpty()) continue;
                            if ("Q".equals(cmd)) {
                                break;
                            }
                            if (cmd.startsWith("S ")) {
                                final String side = normalizeSide(cmd.substring(2));
                                try {
                                    handlerPost.invoke(mainHandler, new Runnable() {
                                        @Override
                                        public void run() {
                                            updateSideOnMain(side);
                                        }
                                    });
                                } catch (Throwable ignored) {
                                }
                            }
                        }
                    } catch (Throwable ignored) {
                    }
                    try {
                        handlerPost.invoke(mainHandler, new Runnable() {
                            @Override
                            public void run() {
                                cleanupAndExit();
                            }
                        });
                        Thread.sleep(250);
                    } catch (Throwable ignored) {
                    }
                    System.exit(0);
                }
            }, "MiTVEdge-Stdin");
            stdinThread.setDaemon(true);
            stdinThread.start();

            looperCls.getMethod("loop").invoke(null);
        } catch (Throwable t) {
            Throwable cause = t;
            while (cause instanceof java.lang.reflect.InvocationTargetException && cause.getCause() != null) {
                cause = cause.getCause();
            }
            if (cause == t && t.getCause() != null) {
                cause = t.getCause();
            }
            fail(cause.getClass().getSimpleName() + ": " + cause.getMessage());
        }
        System.exit(0);
    }

    private static Object readField(Object obj, String fieldName) {
        Class<?> c = obj.getClass();
        while (c != null) {
            try {
                java.lang.reflect.Field f = c.getDeclaredField(fieldName);
                f.setAccessible(true);
                return f.get(obj);
            } catch (Throwable ignored) {
            }
            c = c.getSuperclass();
        }
        return null;
    }

    private static void applyLocalWorkarounds(Object at, String pkgName) {
        // 1. Populate ActivityThread.mBoundApplication with minimal ApplicationInfo
        try {
            if (readField(at, "mBoundApplication") == null) {
                Class<?> appInfoCls = Class.forName("android.content.pm.ApplicationInfo");
                Object appInfo = appInfoCls.getConstructor().newInstance();
                patchField(appInfo, "packageName", pkgName);

                Class<?> bindDataCls = Class.forName("android.app.ActivityThread$AppBindData");
                Constructor<?> bindCtor = bindDataCls.getDeclaredConstructor();
                bindCtor.setAccessible(true);
                Object bindData = bindCtor.newInstance();
                patchField(bindData, "appInfo", appInfo);
                patchField(bindData, "processName", pkgName);
                patchField(at, "mBoundApplication", bindData);
            }
        } catch (Throwable ignored) {
        }

        // 2. Populate ActivityThread.mConfigurationController on Android 12+ (API 31+) if absent
        try {
            if (readField(at, "mConfigurationController") == null) {
                Class<?> ccCls = Class.forName("android.app.ConfigurationController");
                for (Constructor<?> ctor : ccCls.getDeclaredConstructors()) {
                    Class<?>[] params = ctor.getParameterTypes();
                    if (params.length == 1 && params[0].isAssignableFrom(at.getClass())) {
                        ctor.setAccessible(true);
                        Object cc = ctor.newInstance(at);
                        patchField(at, "mConfigurationController", cc);
                        break;
                    }
                }
            }
        } catch (Throwable ignored) {
        }
    }

    private static void attachInitialApplication(Object at, Context ctx) {
        try {
            if (readField(at, "mInitialApplication") == null) {
                Class<?> appCls = Class.forName("android.app.Application");
                Object app = appCls.getConstructor().newInstance();
                Method attach = appCls.getDeclaredMethod("attach", Context.class);
                attach.setAccessible(true);
                attach.invoke(app, ctx);
                patchField(at, "mInitialApplication", app);
            }
        } catch (Throwable ignored) {
        }
    }

    private static void patchField(Object obj, String fieldName, Object value) {
        Class<?> c = obj.getClass();
        while (c != null) {
            try {
                java.lang.reflect.Field f = c.getDeclaredField(fieldName);
                f.setAccessible(true);
                f.set(obj, value);
                return;
            } catch (Throwable ignored) {
            }
            c = c.getSuperclass();
        }
    }

    private static void patchShellContext(Object ctx, int uid, String pkgName) {
        boolean patchedAttr = false;
        Class<?> c = ctx.getClass();
        while (c != null) {
            for (String fieldName : new String[]{"mBasePackageName", "mOpPackageName"}) {
                try {
                    java.lang.reflect.Field f = c.getDeclaredField(fieldName);
                    f.setAccessible(true);
                    f.set(ctx, pkgName);
                } catch (Throwable ignored) {
                }
            }
            if (!patchedAttr) {
                try {
                    java.lang.reflect.Field af = c.getDeclaredField("mAttributionSource");
                    af.setAccessible(true);
                    Class<?> builderCls = Class.forName("android.content.AttributionSource$Builder");
                    Object builder = builderCls.getConstructor(int.class).newInstance(uid);
                    builderCls.getMethod("setPackageName", String.class).invoke(builder, pkgName);
                    Object attrSrc = builderCls.getMethod("build").invoke(builder);
                    af.set(ctx, attrSrc);
                    patchedAttr = true;
                } catch (Throwable ignored) {
                }
            }
            c = c.getSuperclass();
        }
    }

    private static void queryScreenSize(Object wm) {
        try {
            // Try API 30+ WindowMetrics first, fallback to Display.getRealSize
            try {
                Object metrics = wm.getClass().getMethod("getMaximumWindowMetrics").invoke(wm);
                Object bounds = metrics.getClass().getMethod("getBounds").invoke(metrics);
                int w = (Integer) bounds.getClass().getMethod("width").invoke(bounds);
                int h = (Integer) bounds.getClass().getMethod("height").invoke(bounds);
                if (w > 0 && h > 0) {
                    screenW = w;
                    screenH = h;
                    return;
                }
            } catch (Throwable ignored) {
            }
            Object disp = wm.getClass().getMethod("getDefaultDisplay").invoke(wm);
            Class<?> ptCls = Class.forName("android.graphics.Point");
            Object pt = ptCls.getConstructor().newInstance();
            disp.getClass().getMethod("getRealSize", ptCls).invoke(disp, pt);
            int w = ptCls.getField("x").getInt(pt);
            int h = ptCls.getField("y").getInt(pt);
            if (w > 0 && h > 0) {
                screenW = w;
                screenH = h;
            }
        } catch (Throwable ignored) {
        }
    }

    private static void applySideToParams(String side) throws Exception {
        Class<?> lpCls = layoutParams.getClass();
        int w;
        int h;
        int gravity;
        if ("LEFT".equals(side)) {
            w = STRIP_PX;
            h = -1; // MATCH_PARENT
            gravity = GRAVITY_LEFT | GRAVITY_TOP;
        } else if ("TOP".equals(side)) {
            w = -1;
            h = STRIP_PX;
            gravity = GRAVITY_TOP | GRAVITY_LEFT;
        } else if ("BOTTOM".equals(side)) {
            w = -1;
            h = STRIP_PX;
            gravity = GRAVITY_BOTTOM | GRAVITY_LEFT;
        } else {
            // Default RIGHT
            w = STRIP_PX;
            h = -1;
            gravity = GRAVITY_RIGHT | GRAVITY_TOP;
        }
        lpCls.getField("width").setInt(layoutParams, w);
        lpCls.getField("height").setInt(layoutParams, h);
        lpCls.getField("gravity").setInt(layoutParams, gravity);
        lpCls.getField("x").setInt(layoutParams, 0);
        lpCls.getField("y").setInt(layoutParams, 0);
    }

    private static void emitHover(int r10k) {
        synchronized (System.out) {
            System.out.println("H " + r10k);
            System.out.flush();
        }
    }

    private static void cancelTrailingEmit() {
        pendingTrailingR10k = -1;
        if (trailingScheduled) {
            trailingScheduled = false;
            try {
                if (mainHandler != null && handlerRemoveCallbacks != null) {
                    handlerRemoveCallbacks.invoke(mainHandler, TRAILING_EMIT_RUNNABLE);
                }
            } catch (Throwable ignored) {
            }
        }
    }

    private static void updateSideOnMain(String side) {
        try {
            if (side.equals(currentSide)) {
                return;
            }
            cancelTrailingEmit();
            Class<?> lpCls = layoutParams.getClass();
            if ("HIDE".equals(side)) {
                lpCls.getField("flags").setInt(layoutParams, BASE_OVERLAY_FLAGS | FLAG_NOT_TOUCHABLE);
                viewSetVisibility.invoke(edgeView, VIEW_GONE);
                wmUpdateView.invoke(windowMgr, edgeView, layoutParams);
                currentSide = "HIDE";
                lastEmittedR10k = -1;
            } else {
                queryScreenSize(windowMgr);
                applySideToParams(side);
                lpCls.getField("flags").setInt(layoutParams, BASE_OVERLAY_FLAGS);
                viewSetVisibility.invoke(edgeView, VIEW_VISIBLE);
                wmUpdateView.invoke(windowMgr, edgeView, layoutParams);
                currentSide = side;
                lastEmittedR10k = -1;
            }
        } catch (Throwable ignored) {
        }
    }

    private static void handleHoverEvent(Object ev) {
        try {
            String side = currentSide;
            if ("HIDE".equals(side)) {
                return;
            }
            int action = (Integer) evGetActionMasked.invoke(ev);
            if (action == ACTION_HOVER_EXIT) {
                cancelTrailingEmit();
                lastEmittedR10k = -1;
                synchronized (System.out) {
                    System.out.println("L");
                    System.out.flush();
                }
                return;
            }
            if (action == ACTION_HOVER_ENTER || action == ACTION_HOVER_MOVE) {
                float ratio;
                if ("TOP".equals(side) || "BOTTOM".equals(side)) {
                    float rx = (Float) evGetRawX.invoke(ev);
                    ratio = screenW > 0 ? rx / (float) screenW : 0.5f;
                } else {
                    float ry = (Float) evGetRawY.invoke(ev);
                    ratio = screenH > 0 ? ry / (float) screenH : 0.5f;
                }
                int r10k = Math.max(0, Math.min(10000, Math.round(ratio * 10000.0f)));
                long nowNs = System.nanoTime();
                // Always emit immediately on HOVER_ENTER or any meaningful position shift (>= 0.6%),
                // so multi-packet bursts NEVER lose their final landed coordinate to throttling;
                // for sub-threshold HOVER_MOVE inside the 16ms window, schedule a trailing flush
                // so small final nudges (< 0.6%) are still delivered once the throttle window ends.
                boolean jumped = (lastEmittedR10k < 0) || Math.abs(r10k - lastEmittedR10k) >= 60;
                long elapsedNs = nowNs - lastEmitNs;
                if (action == ACTION_HOVER_MOVE && !jumped && elapsedNs < HOVER_THROTTLE_NS) {
                    if (r10k == lastEmittedR10k) {
                        cancelTrailingEmit();
                    } else {
                        pendingTrailingR10k = r10k;
                        if (!trailingScheduled && mainHandler != null && handlerPostDelayed != null) {
                            long remainingNs = HOVER_THROTTLE_NS - elapsedNs;
                            if (remainingNs < 0L) remainingNs = 0L;
                            long delayMs = Math.max(1L, (remainingNs + 999_999L) / 1_000_000L);
                            try {
                                handlerPostDelayed.invoke(mainHandler, TRAILING_EMIT_RUNNABLE, delayMs);
                                trailingScheduled = true;
                            } catch (Throwable ignored) {
                            }
                        }
                    }
                    return;
                }
                cancelTrailingEmit();
                lastEmitNs = nowNs;
                lastEmittedR10k = r10k;
                emitHover(r10k);
            }
        } catch (Throwable ignored) {
        }
    }

    private static void cleanupAndExit() {
        cancelTrailingEmit();
        try {
            if (windowMgr != null && edgeView != null && wmRemoveView != null) {
                wmRemoveView.invoke(windowMgr, edgeView);
            }
        } catch (Throwable ignored) {
        }
        System.exit(0);
    }

    private static void fail(String reason) {
        String clean = (reason == null ? "UNKNOWN" : reason)
                .replace('\r', ' ')
                .replace('\n', ' ')
                .trim();
        if (clean.isEmpty()) {
            clean = "UNKNOWN";
        }
        synchronized (System.out) {
            System.out.println("ERR " + clean);
            System.out.flush();
        }
        System.exit(1);
    }
}
