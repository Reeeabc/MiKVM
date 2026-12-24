package com.mitv.fcitx5tvfix;

import android.inputmethodservice.InputMethodService;
import android.text.InputType;
import android.util.Log;
import android.view.KeyEvent;
import android.view.ViewGroup;
import android.view.Window;
import android.view.inputmethod.EditorInfo;
import android.view.inputmethod.InputMethodSubtype;
import io.github.libxposed.api.XposedModule;
import java.lang.reflect.Method;
import java.util.concurrent.atomic.AtomicBoolean;

/**
 * Fix Fcitx5 Android focus / ANR / D-pad key interception on Xiaomi TV (HyperOS).
 * Scope: org.fcitx.fcitx5.android ONLY (does not touch system_server).
 */
public final class HookEntry extends XposedModule {

    private static final String TAG = "Fcitx5TvFix";
    private static final String TARGET_PKG = "org.fcitx.fcitx5.android";
    private static final String IMS_CLASS = "org.fcitx.fcitx5.android.input.FcitxInputMethodService";

    private static final AtomicBoolean HOOKED = new AtomicBoolean(false);

    @Override
    public void onModuleLoaded(ModuleLoadedParam param) {
        log(Log.INFO, TAG, "Loaded in process: " + param.getProcessName());
    }

    @Override
    public void onPackageReady(PackageReadyParam param) {
        if (!TARGET_PKG.equals(param.getPackageName()) || !HOOKED.compareAndSet(false, true)) {
            return;
        }
        int installed = 0;
        try {
            ClassLoader cl = param.getClassLoader();
            Class<?> imsCls = cl.loadClass(IMS_CLASS);

            // 1. onEvaluateInputViewShown(): never force IME shown when no text field is focused
            if (installEvaluateHook(imsCls)) installed++;

            // 2. onStartInput(EditorInfo, boolean): hide IME immediately when entering non-text screens
            if (installStartInputHook(imsCls)) installed++;

            // 3. onKeyDown / onKeyUp: never intercept D-pad / Enter / Back / TV keys outside text inputs
            if (installKeyBypassHook(imsCls, "onKeyDown")) installed++;
            if (installKeyBypassHook(imsCls, "onKeyUp")) installed++;

            // 4. onComputeInsets: make touchable region empty when no text field is focused
            if (installComputeInsetsHook(imsCls)) installed++;

            // 5. onConfigureWindow: avoid fullscreen window when not in text input
            if (installConfigureWindowHook(imsCls)) installed++;

            // 6. Guard Android 14 switchInputMethod(id, subtype) pings when not in a text input
            if (installSwitchImeHook()) installed++;

            if (installed == 0) {
                HOOKED.set(false);
                log(Log.ERROR, TAG, "No Fcitx5 TV fix hooks could be installed");
            } else {
                log(Log.INFO, TAG, "Installed " + installed + " Fcitx5 TV fix hooks");
            }
        } catch (Throwable t) {
            if (installed == 0) {
                HOOKED.set(false);
            }
            log(Log.ERROR, TAG, "Failed to install Fcitx5 TV fix hooks", t);
        }
    }

    private boolean installEvaluateHook(Class<?> imsCls) {
        try {
            Method mEval = findMethod(imsCls, "onEvaluateInputViewShown");
            if (mEval == null) return false;
            hook(mEval).intercept(chain -> {
                try {
                    InputMethodService svc = asIms(chain.getThisObject());
                    if (isNoTextInput(svc)) {
                        return Boolean.FALSE;
                    }
                } catch (Throwable t) {
                    log(Log.WARN, TAG, "onEvaluateInputViewShown hook error", t);
                }
                return chain.proceed();
            });
            return true;
        } catch (Throwable t) {
            log(Log.WARN, TAG, "Failed to hook onEvaluateInputViewShown", t);
            return false;
        }
    }

    private boolean installStartInputHook(Class<?> imsCls) {
        try {
            Method mStartInput = findMethod(imsCls, "onStartInput", EditorInfo.class, boolean.class);
            if (mStartInput == null) return false;
            hook(mStartInput).intercept(chain -> {
                Object res = chain.proceed();
                try {
                    InputMethodService svc = asIms(chain.getThisObject());
                    Object arg0 = chain.getArg(0);
                    EditorInfo ei = (arg0 instanceof EditorInfo) ? (EditorInfo) arg0 : null;
                    if (svc != null && isNoTextInput(ei)) {
                        svc.requestHideSelf(0);
                    }
                } catch (Throwable t) {
                    log(Log.WARN, TAG, "onStartInput hook error", t);
                }
                return res;
            });
            return true;
        } catch (Throwable t) {
            log(Log.WARN, TAG, "Failed to hook onStartInput", t);
            return false;
        }
    }

    private boolean installKeyBypassHook(Class<?> imsCls, String methodName) {
        try {
            Method mKey = findMethod(imsCls, methodName, int.class, KeyEvent.class);
            if (mKey == null) return false;
            hook(mKey).intercept(chain -> {
                try {
                    InputMethodService svc = asIms(chain.getThisObject());
                    Object arg0 = chain.getArg(0);
                    if (arg0 instanceof Integer && shouldBypassKey(svc, (Integer) arg0)) {
                        return Boolean.FALSE;
                    }
                } catch (Throwable t) {
                    log(Log.WARN, TAG, methodName + " hook error", t);
                }
                return chain.proceed();
            });
            return true;
        } catch (Throwable t) {
            log(Log.WARN, TAG, "Failed to hook " + methodName, t);
            return false;
        }
    }

    private boolean installComputeInsetsHook(Class<?> imsCls) {
        try {
            Method mInsets = findMethod(imsCls, "onComputeInsets", InputMethodService.Insets.class);
            if (mInsets == null) return false;
            hook(mInsets).intercept(chain -> {
                Object res = chain.proceed();
                try {
                    InputMethodService svc = asIms(chain.getThisObject());
                    if (isNoTextInput(svc)) {
                        Object arg0 = chain.getArg(0);
                        if (arg0 instanceof InputMethodService.Insets) {
                            InputMethodService.Insets out = (InputMethodService.Insets) arg0;
                            out.touchableInsets = InputMethodService.Insets.TOUCHABLE_INSETS_REGION;
                            if (out.touchableRegion != null) {
                                out.touchableRegion.setEmpty();
                            }
                        }
                    }
                } catch (Throwable t) {
                    log(Log.WARN, TAG, "onComputeInsets hook error", t);
                }
                return res;
            });
            return true;
        } catch (Throwable t) {
            log(Log.WARN, TAG, "Failed to hook onComputeInsets", t);
            return false;
        }
    }

    private boolean installConfigureWindowHook(Class<?> imsCls) {
        try {
            Method mConfigWin = findMethod(
                    imsCls, "onConfigureWindow", Window.class, boolean.class, boolean.class);
            if (mConfigWin == null) return false;
            hook(mConfigWin).intercept(chain -> {
                Object res = chain.proceed();
                try {
                    InputMethodService svc = asIms(chain.getThisObject());
                    if (isNoTextInput(svc)) {
                        Object arg0 = chain.getArg(0);
                        if (arg0 instanceof Window) {
                            ((Window) arg0).setLayout(
                                    ViewGroup.LayoutParams.MATCH_PARENT,
                                    ViewGroup.LayoutParams.WRAP_CONTENT);
                        }
                    }
                } catch (Throwable t) {
                    log(Log.WARN, TAG, "onConfigureWindow hook error", t);
                }
                return res;
            });
            return true;
        } catch (Throwable t) {
            log(Log.WARN, TAG, "Failed to hook onConfigureWindow", t);
            return false;
        }
    }

    private boolean installSwitchImeHook() {
        try {
            Method mSwitchIme = findMethod(
                    InputMethodService.class, "switchInputMethod", String.class, InputMethodSubtype.class);
            if (mSwitchIme == null) return false;
            hook(mSwitchIme).intercept(chain -> {
                try {
                    InputMethodService svc = asIms(chain.getThisObject());
                    if (isNoTextInput(svc)) {
                        return null;
                    }
                } catch (Throwable t) {
                    log(Log.WARN, TAG, "switchInputMethod hook error", t);
                }
                return chain.proceed();
            });
            return true;
        } catch (Throwable t) {
            log(Log.WARN, TAG, "Failed to hook switchInputMethod", t);
            return false;
        }
    }

    private static Method findMethod(Class<?> start, String name, Class<?>... params) {
        for (Class<?> c = start; c != null; c = c.getSuperclass()) {
            try {
                return c.getDeclaredMethod(name, params);
            } catch (NoSuchMethodException ignored) {
            }
        }
        return null;
    }

    private static InputMethodService asIms(Object obj) {
        return (obj instanceof InputMethodService) ? (InputMethodService) obj : null;
    }

    private static boolean isNoTextInput(InputMethodService svc) {
        if (svc == null) return true;
        return isNoTextInput(svc.getCurrentInputEditorInfo());
    }

    private static boolean isNoTextInput(EditorInfo ei) {
        if (ei == null) return true;
        return (ei.inputType & InputType.TYPE_MASK_CLASS) == InputType.TYPE_NULL;
    }

    private static boolean shouldBypassKey(InputMethodService svc, int keyCode) {
        if (isSystemOrTvKey(keyCode)) {
            return true;
        }
        if (isNoTextInput(svc)) {
            return true;
        }
        if (keyCode == KeyEvent.KEYCODE_BACK && !svc.isInputViewShown()) {
            return true;
        }
        return false;
    }

    private static boolean isSystemOrTvKey(int keyCode) {
        switch (keyCode) {
            case KeyEvent.KEYCODE_HOME:
            case KeyEvent.KEYCODE_APP_SWITCH:
            case KeyEvent.KEYCODE_MENU:
            case KeyEvent.KEYCODE_SETTINGS:
            case KeyEvent.KEYCODE_POWER:
            case KeyEvent.KEYCODE_SLEEP:
            case KeyEvent.KEYCODE_WAKEUP:
            case KeyEvent.KEYCODE_VOLUME_UP:
            case KeyEvent.KEYCODE_VOLUME_DOWN:
            case KeyEvent.KEYCODE_VOLUME_MUTE:
            case KeyEvent.KEYCODE_TV_INPUT:
            case KeyEvent.KEYCODE_TV_POWER:
            case KeyEvent.KEYCODE_VOICE_ASSIST:
            case KeyEvent.KEYCODE_ASSIST:
            case KeyEvent.KEYCODE_UNKNOWN:
                return true;
            default:
                return false;
        }
    }
}
