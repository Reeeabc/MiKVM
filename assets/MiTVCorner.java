import android.content.AttributionSource;
import android.content.ContentResolver;
import android.content.Context;
import android.content.ContextWrapper;
import android.content.IContentProvider;
import android.os.Looper;

import java.io.BufferedReader;
import java.io.InputStreamReader;
import java.lang.reflect.Constructor;
import java.lang.reflect.Field;
import java.lang.reflect.InvocationHandler;
import java.lang.reflect.Method;
import java.lang.reflect.Proxy;

/**
 * MiTVCorner - transparent top-left hotspot for MiKVM.
 *
 * Runs via `app_process` (rootless com.android.shell with SYSTEM_ALERT_WINDOW appops,
 * or rooted `su 1000` fallback). Tapping the hotspot executes the Xiaomi external
 * source intent on the TV itself, so it can switch back to Windows even when the
 * PC control channel is not active.
 *
 * argv: <corner_size_px> <input_id> <debounce_ms>
 * stdout: READY <w> <h> | ERR <reason> | CLICK input=<id>
 * stdin : Q  -> remove overlay and exit
 *
 * Only public Android SDK APIs are referenced at compile time; hidden framework
 * APIs (ActivityThread.systemMain, WindowManager$LayoutParams, View.OnTouchListener)
 * are accessed reflectively so the class can be built with a standard android.jar.
 */
public class MiTVCorner {
    private static final int TYPE_APPLICATION_OVERLAY = 2038;
    private static final int FLAG_NOT_FOCUSABLE = 0x00000008;
    private static final int FLAG_NOT_TOUCH_MODAL = 0x00000020;
    private static final int FLAG_NOT_TOUCHABLE = 0x00000010;
    private static final int FLAG_LAYOUT_IN_SCREEN = 0x00000100;
    private static final int FLAG_LAYOUT_NO_LIMITS = 0x00000200;
    private static final int PIXEL_FORMAT_TRANSLUCENT = -3;
    private static final int GRAVITY_TOP = 0x30;
    private static final int GRAVITY_LEFT = 0x03;
    private static final int ACTION_DOWN = 0;

    private static Object windowManager;
    private static Object cornerView;
    private static Object hintView;
    private static Object layoutParams;
    private static Method removeView;
    private static Method postToMain;
    private static long lastClickMs = 0L;
    private static long startedMs = 0L;
    private static int inputId = 23;
    private static int debounceMs = 1500;
    /** Ignore touches right after the overlay appears: absorbs pointer events already in
     *  flight while the takeover is starting, so a fresh switch can never bounce straight
     *  back to HDMI1 through this hotspot. */
    private static final long WARMUP_MS = 600L;

    /**
     * Minimal no-op ContentResolver backed by a dynamic IContentProvider proxy so ViewRootImpl /
     * Settings.System / Settings.Global queries inside `app_process` cleanly fall back to defaults
     * instead of throwing SecurityException or NullPointerException. Mirrors MiTVEdge so both
     * helper processes boot identically on HyperOS TV (Android 14).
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
                                if ("toString".equals(name)) return "MiTVCornerDummyProvider";
                                if ("hashCode".equals(name)) return 0;
                                if ("equals".equals(name)) return proxy == (args != null && args.length > 0 ? args[0] : null);
                                Class<?> rt = method.getReturnType();
                                if (rt == bundleCls) return bundleCtor.newInstance();
                                if (rt == boolean.class) return Boolean.FALSE;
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
     * Self-contained ContextWrapper for `com.android.shell` / system `app_process` sessions.
     * Without this, `getSystemService("window")` and `new View(ctx)` abort with
     * "Given calling package android does not match caller's uid 2000".
     */
    private static final class ShellContext extends ContextWrapper {
        private final int uid;
        private final String pkgName;
        private final ContentResolver safeCr;
        private Object cachedAttrSrc;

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

        @Override
        public AttributionSource getAttributionSource() {
            if (cachedAttrSrc != null) {
                return (AttributionSource) cachedAttrSrc;
            }
            try {
                Class<?> builderCls = Class.forName("android.content.AttributionSource$Builder");
                Object builder = builderCls.getConstructor(int.class).newInstance(uid);
                builderCls.getMethod("setPackageName", String.class).invoke(builder, pkgName);
                cachedAttrSrc = builderCls.getMethod("build").invoke(builder);
                return (AttributionSource) cachedAttrSrc;
            } catch (Throwable ignored) {
                return null;
            }
        }
    }

    /** Builds a usable system Context for an `app_process` session as uid 2000 or uid 1000. */
    private static Context buildContext(Object at, Class<?> atCls) throws Exception {
        int uid = -1;
        try {
            Class<?> procCls = Class.forName("android.os.Process");
            Object r = procCls.getMethod("myUid").invoke(null);
            if (r instanceof Integer) uid = (Integer) r;
        } catch (Throwable ignored) {
        }
        String pkgName = (uid == 2000) ? "com.android.shell" : "android";
        applyLocalWorkarounds(at, pkgName);

        Context sysCtx = (Context) atCls.getMethod("getSystemContext").invoke(at);
        if (uid == 2000) {
            patchShellContext(sysCtx, uid, pkgName);
        }
        ContentResolver safeCr = new SafeContentResolver(sysCtx);
        patchField(sysCtx, "mContentResolver", safeCr);
        Context ctx = (uid == 2000) ? new ShellContext(sysCtx, uid, pkgName, safeCr) : sysCtx;
        attachInitialApplication(at, ctx);
        return ctx;
    }

    private static void applyLocalWorkarounds(Object at, String pkgName) {
        // 1. Populate ActivityThread.mBoundApplication with a minimal ApplicationInfo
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

    private static Object readField(Object obj, String fieldName) {
        Class<?> c = obj.getClass();
        while (c != null) {
            try {
                Field f = c.getDeclaredField(fieldName);
                f.setAccessible(true);
                return f.get(obj);
            } catch (Throwable ignored) {
            }
            c = c.getSuperclass();
        }
        return null;
    }

    private static void patchField(Object obj, String fieldName, Object value) {
        Class<?> c = obj.getClass();
        while (c != null) {
            try {
                Field f = c.getDeclaredField(fieldName);
                f.setAccessible(true);
                f.set(obj, value);
                return;
            } catch (Throwable ignored) {
            }
            c = c.getSuperclass();
        }
    }

    private static void patchShellContext(Object ctx, int uid, String pkgName) {
        Class<?> c = ctx.getClass();
        while (c != null) {
            for (String fieldName : new String[]{"mBasePackageName", "mOpPackageName"}) {
                try {
                    Field f = c.getDeclaredField(fieldName);
                    f.setAccessible(true);
                    f.set(ctx, pkgName);
                } catch (Throwable ignored) {
                }
            }
            try {
                Field af = c.getDeclaredField("mAttributionSource");
                af.setAccessible(true);
                Class<?> builderCls = Class.forName("android.content.AttributionSource$Builder");
                Object builder = builderCls.getConstructor(int.class).newInstance(uid);
                builderCls.getMethod("setPackageName", String.class).invoke(builder, pkgName);
                Object attrSrc = builderCls.getMethod("build").invoke(builder);
                af.set(ctx, attrSrc);
            } catch (Throwable ignored) {
            }
            c = c.getSuperclass();
        }
    }

    public static void main(String[] args) {
        int size = args != null && args.length > 0 ? parseInt(args[0], 48) : 48;
        inputId = args != null && args.length > 1 ? parseInt(args[1], 23) : 23;
        debounceMs = args != null && args.length > 2 ? parseInt(args[2], 1500) : 1500;
        startedMs = System.currentTimeMillis();

        if (size <= 0) {
            System.out.println("READY 0 0");
            System.out.flush();
            return;
        }

        try {
            Class<?> looperCls = Class.forName("android.os.Looper");
            looperCls.getMethod("prepareMainLooper").invoke(null);
            Object mainLooper = looperCls.getMethod("getMainLooper").invoke(null);

            Class<?> atCls = Class.forName("android.app.ActivityThread");
            Object at = atCls.getMethod("systemMain").invoke(null);
            Context ctx = buildContext(at, atCls);
            windowManager = ctx.getSystemService(Context.WINDOW_SERVICE);
            if (windowManager == null) {
                fail("NO_WINDOW_MANAGER");
                return;
            }

            Class<?> viewCls = Class.forName("android.view.View");
            Constructor<?> viewCtor = viewCls.getConstructor(Context.class);
            cornerView = viewCtor.newInstance(ctx);
            viewCls.getMethod("setBackgroundColor", int.class).invoke(cornerView, 0x00000000);

            Class<?> touchIfc = Class.forName("android.view.View$OnTouchListener");
            Object listener = Proxy.newProxyInstance(
                    touchIfc.getClassLoader(),
                    new Class<?>[]{touchIfc},
                    new InvocationHandler() {
                        @Override
                        public Object invoke(Object proxy, Method method, Object[] mArgs) {
                            String name = method.getName();
                            if ("onTouch".equals(name) && mArgs != null && mArgs.length >= 2) {
                                Object ev = mArgs[1];
                                try {
                                    Method getAction = ev.getClass().getMethod("getActionMasked");
                                    int action = (Integer) getAction.invoke(ev);
                                    if (action == ACTION_DOWN) {
                                        handleClick();
                                    }
                                } catch (Throwable ignored) {
                                }
                                return Boolean.TRUE;
                            }
                            if ("toString".equals(name)) return "MiTVCornerTouch";
                            if ("hashCode".equals(name)) return 0;
                            return Boolean.FALSE;
                        }
                    });
            viewCls.getMethod("setOnTouchListener", touchIfc).invoke(cornerView, listener);

            Class<?> lpCls = Class.forName("android.view.WindowManager$LayoutParams");
            Constructor<?> lpCtor = lpCls.getConstructor();
            layoutParams = lpCtor.newInstance();
            setInt(lpCls, "type", TYPE_APPLICATION_OVERLAY);
            setInt(lpCls, "flags",
                    FLAG_NOT_FOCUSABLE | FLAG_NOT_TOUCH_MODAL
                            | FLAG_LAYOUT_IN_SCREEN | FLAG_LAYOUT_NO_LIMITS);
            setInt(lpCls, "format", PIXEL_FORMAT_TRANSLUCENT);
            setInt(lpCls, "width", size);
            setInt(lpCls, "height", size);
            setInt(lpCls, "gravity", GRAVITY_TOP | GRAVITY_LEFT);
            setInt(lpCls, "x", 0);
            setInt(lpCls, "y", 0);
            try {
                setObject(lpCls, "packageName", "com.android.shell");
            } catch (Throwable ignored) {
            }
            try {
                lpCls.getMethod("setTitle", CharSequence.class).invoke(layoutParams, "MiTVCorner");
            } catch (Throwable ignored) {
            }

            Class<?> vgLpCls = Class.forName("android.view.ViewGroup$LayoutParams");
            Method addView = windowManager.getClass().getMethod("addView", viewCls, vgLpCls);
            addView.invoke(windowManager, cornerView, layoutParams);

            // Cosmetic bubble beside the hotspot: tells the user the corner goes back to PC.
            // Kept non-touchable so it can never steal the hotspot click.
            try {
                Class<?> tvCls = Class.forName("android.widget.TextView");
                hintView = tvCls.getConstructor(Context.class).newInstance(ctx);
                tvCls.getMethod("setText", CharSequence.class).invoke(hintView, "点此回到电脑");
                tvCls.getMethod("setTextColor", int.class).invoke(hintView, 0xFFFFFFFF);
                tvCls.getMethod("setBackgroundColor", int.class).invoke(hintView, 0x99000000);
                tvCls.getMethod("setTextSize", float.class).invoke(hintView, 14.0f);
                tvCls.getMethod("setPadding", int.class, int.class, int.class, int.class)
                        .invoke(hintView, 12, 6, 12, 6);

                Object hintParams = lpCtor.newInstance();
                setFieldInt(lpCls, hintParams, "type", TYPE_APPLICATION_OVERLAY);
                setFieldInt(lpCls, hintParams, "flags",
                        FLAG_NOT_FOCUSABLE | FLAG_NOT_TOUCH_MODAL | FLAG_NOT_TOUCHABLE
                                | FLAG_LAYOUT_IN_SCREEN | FLAG_LAYOUT_NO_LIMITS);
                setFieldInt(lpCls, hintParams, "format", PIXEL_FORMAT_TRANSLUCENT);
                setFieldInt(lpCls, hintParams, "width", -2);
                setFieldInt(lpCls, hintParams, "height", -2);
                setFieldInt(lpCls, hintParams, "gravity", GRAVITY_TOP | GRAVITY_LEFT);
                setFieldInt(lpCls, hintParams, "x", size + 8);
                setFieldInt(lpCls, hintParams, "y", 6);
                try {
                    lpCls.getMethod("setTitle", CharSequence.class)
                            .invoke(hintParams, "MiTVCornerHint");
                } catch (Throwable ignoredTitle) {
                }
                addView.invoke(windowManager, hintView, hintParams);
            } catch (Throwable hintError) {
                hintView = null; // cosmetic only; hotspot must still function
            }

            try {
                removeView = windowManager.getClass().getMethod("removeViewImmediate", viewCls);
            } catch (Throwable ignored) {
                removeView = windowManager.getClass().getMethod("removeView", viewCls);
            }

            Class<?> handlerCls = Class.forName("android.os.Handler");
            Object handler = handlerCls.getConstructor(looperCls).newInstance(mainLooper);
            postToMain = handlerCls.getMethod("post", Runnable.class);

            synchronized (System.out) {
                System.out.println("READY " + size + " " + size);
                System.out.flush();
            }

            Thread stdinThread = new Thread(new Runnable() {
                @Override
                public void run() {
                    try {
                        BufferedReader br = new BufferedReader(new InputStreamReader(System.in));
                        String line;
                        while ((line = br.readLine()) != null) {
                            if ("Q".equals(line.trim())) {
                                break;
                            }
                        }
                    } catch (Throwable ignored) {
                    }
                    try {
                        postToMain.invoke(null == handler ? null : handler, new Runnable() {
                            @Override
                            public void run() {
                                cleanup();
                            }
                        });
                        Thread.sleep(200);
                    } catch (Throwable ignored) {
                    }
                    System.exit(0);
                }
            }, "MiTVCorner-Stdin");
            stdinThread.setDaemon(true);
            stdinThread.start();

            looperCls.getMethod("loop").invoke(null);
        } catch (Throwable t) {
            Throwable cause = t.getCause() != null ? t.getCause() : t;
            fail(cause.getClass().getSimpleName() + ": " + cause.getMessage());
        }
        System.exit(0);
    }

    private static void handleClick() {
        long now = System.currentTimeMillis();
        if (now - startedMs < WARMUP_MS) {
            return;
        }
        if (now - lastClickMs < debounceMs) {
            return;
        }
        lastClickMs = now;
        String cmd = "am start -a com.xiaomi.mitv.tvplayer.EXTSRC_PLAY"
                + " -n com.xiaomi.mitv.tvplayer/.ExternalSourceActivity"
                + " --ei input " + inputId
                + " -f 0x10000000 --user 0";
        try {
            Runtime.getRuntime().exec(new String[]{"/system/bin/sh", "-c", cmd});
            synchronized (System.out) {
                System.out.println("CLICK input=" + inputId);
                System.out.flush();
            }
        } catch (Throwable ignored) {
        }
    }

    private static void cleanup() {
        try {
            if (windowManager != null && cornerView != null && removeView != null) {
                removeView.invoke(windowManager, cornerView);
            }
            if (windowManager != null && hintView != null && removeView != null) {
                removeView.invoke(windowManager, hintView);
            }
        } catch (Throwable ignored) {
        }
    }

    private static void setFieldInt(Class<?> cls, Object params, String name, int value) throws Exception {
        Field f = cls.getField(name);
        f.setInt(params, value);
    }

    private static void setInt(Class<?> cls, String name, int value) throws Exception {
        Field f = cls.getField(name);
        f.setInt(layoutParams, value);
    }

    private static void setObject(Class<?> cls, String name, Object value) throws Exception {
        Field f = cls.getField(name);
        f.set(layoutParams, value);
    }

    private static int parseInt(String raw, int fallback) {
        try {
            return Integer.parseInt(raw.trim());
        } catch (Throwable ignored) {
            return fallback;
        }
    }

    private static void fail(String reason) {
        synchronized (System.out) {
            System.out.println("ERR " + reason);
            System.out.flush();
        }
    }
}
