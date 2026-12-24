use super::state::*;
use crate::keymap::{KeyAction, MOD_ALT, MOD_CTRL, MOD_SHIFT, MOD_WIN};
use crate::scrcpy_proto::{ACTION_DOWN, ACTION_UP, MOUSE_BTN_LEFT, MOUSE_BTN_RIGHT};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use windows_sys::Win32::Foundation::{GetLastError, HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::Input::{
    GetRawInputData, RegisterRawInputDevices, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER,
    RIDEV_INPUTSINK, RIDEV_REMOVE, RID_INPUT, RIM_TYPEMOUSE,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

// Android KeyEvent.META_* masks
const AMETA_SHIFT_ON: i32 = 0x0000_0001;
const AMETA_ALT_ON: i32 = 0x0000_0002;
const AMETA_ALT_LEFT_ON: i32 = 0x0000_0010;
const AMETA_ALT_RIGHT_ON: i32 = 0x0000_0020;
const AMETA_SHIFT_LEFT_ON: i32 = 0x0000_0040;
const AMETA_SHIFT_RIGHT_ON: i32 = 0x0000_0080;
const AMETA_CTRL_ON: i32 = 0x0000_1000;
const AMETA_CTRL_LEFT_ON: i32 = 0x0000_2000;
const AMETA_CTRL_RIGHT_ON: i32 = 0x0000_4000;
const AMETA_META_ON: i32 = 0x0001_0000;
const AMETA_META_LEFT_ON: i32 = 0x0002_0000;
const AMETA_META_RIGHT_ON: i32 = 0x0004_0000;
const AMETA_CAPS_LOCK_ON: i32 = 0x0010_0000;
const AMETA_NUM_LOCK_ON: i32 = 0x0020_0000;

const LLKHF_INJECTED_FLAG: u32 = 0x0000_0010;
const LLKHF_EXTENDED_FLAG: u32 = 0x0000_0001;
const LLMHF_INJECTED_FLAG: u32 = 0x0000_0001;
const MOUSE_MOVE_ABSOLUTE_FLAG: u16 = 0x0001;

// StickyKeys SPI constants (suppresses Windows 5x-Shift popup strictly while controlling TV)
const SPI_GETSTICKYKEYS_ID: u32 = 0x003A;
const SPI_SETSTICKYKEYS_ID: u32 = 0x003B;
const SKF_STICKYKEYSON_FLAG: u32 = 0x0000_0001;
const SKF_HOTKEYACTIVE_FLAG: u32 = 0x0000_0004;
const SKF_CONFIRMHOTKEY_FLAG: u32 = 0x0000_0008;

#[repr(C)]
#[derive(Clone, Copy)]
struct StickyKeysStruct {
    cb_size: u32,
    dw_flags: u32,
}

#[derive(Default)]
pub(super) struct StickyKeysGuard {
    saved: Option<StickyKeysStruct>,
}

impl StickyKeysGuard {
    pub(super) fn suppress(&mut self) {
        if self.saved.is_some() {
            return;
        }
        unsafe {
            let mut sk = StickyKeysStruct {
                cb_size: std::mem::size_of::<StickyKeysStruct>() as u32,
                dw_flags: 0,
            };
            if SystemParametersInfoW(
                SPI_GETSTICKYKEYS_ID,
                sk.cb_size,
                &mut sk as *mut _ as *mut _,
                0,
            ) != 0
            {
                let hotkey_bits = SKF_HOTKEYACTIVE_FLAG | SKF_CONFIRMHOTKEY_FLAG;
                if (sk.dw_flags & SKF_STICKYKEYSON_FLAG) == 0 && (sk.dw_flags & hotkey_bits) != 0 {
                    self.saved = Some(sk);
                    let mut muted = sk;
                    muted.dw_flags &= !hotkey_bits;
                    let _ = SystemParametersInfoW(
                        SPI_SETSTICKYKEYS_ID,
                        muted.cb_size,
                        &mut muted as *mut _ as *mut _,
                        0,
                    );
                }
            }
        }
    }

    pub(super) fn restore(&mut self) {
        if let Some(mut orig) = self.saved.take() {
            unsafe {
                let _ = SystemParametersInfoW(
                    SPI_SETSTICKYKEYS_ID,
                    orig.cb_size,
                    &mut orig as *mut _ as *mut _,
                    0,
                );
            }
        }
    }
}

impl Drop for StickyKeysGuard {
    fn drop(&mut self) {
        self.restore();
    }
}

/// Releases any modifier keys currently down in Windows before entering TV capture,
/// so switching PC -> TV via a combo hotkey (e.g. Ctrl+Shift+S / Ctrl+Alt+S) never leaves
/// Windows with stuck Ctrl/Shift/Alt when the user releases the keys seconds later!
pub(super) fn release_pc_modifiers_and_swallow() {
    const MOD_KEYS: [(u16, bool); 8] = [
        (VK_LCONTROL, false),
        (VK_RCONTROL, true),
        (VK_LSHIFT, false),
        (VK_RSHIFT, false),
        (VK_LMENU, false),
        (VK_RMENU, true),
        (VK_LWIN, true),
        (VK_RWIN, true),
    ];

    unsafe {
        let mut inputs: Vec<INPUT> = Vec::with_capacity(10);
        let mut need_menu_mask = false;

        for &(vk, extended) in &MOD_KEYS {
            if (GetAsyncKeyState(vk as i32) as u16 & 0x8000) != 0 {
                if matches!(vk, VK_LMENU | VK_RMENU | VK_LWIN | VK_RWIN) {
                    need_menu_mask = true;
                }
                swallowed_test_and_set(vk);
                let mut flags = KEYEVENTF_KEYUP;
                if extended {
                    flags |= KEYEVENTF_EXTENDEDKEY;
                }
                inputs.push(INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: vk,
                            wScan: 0,
                            dwFlags: flags,
                            time: 0,
                            dwExtraInfo: 0,
                        },
                    },
                });
            }
        }

        if inputs.is_empty() {
            return;
        }

        // Mask Alt/Win release with unassigned VK 0xFF so foreground window menus / Start Menu never pop
        if need_menu_mask {
            let mut masked = Vec::with_capacity(inputs.len() + 2);
            masked.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: 0xFF,
                        wScan: 0,
                        dwFlags: 0,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            });
            masked.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: 0xFF,
                        wScan: 0,
                        dwFlags: KEYEVENTF_KEYUP,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            });
            masked.extend(inputs);
            inputs = masked;
        }

        SendInput(
            inputs.len() as u32,
            inputs.as_ptr(),
            std::mem::size_of::<INPUT>() as i32,
        );
    }
}

/// Transfers any modifiers held during TvFocused into SWALLOWED_VKS before leaving capture,
/// so releasing Ctrl+Alt after pressing Ctrl+Alt+S doesn't leak stray KEYUPs to Windows.
pub(super) fn swallow_currently_held_modifiers() {
    let held = HELD_MODS.swap(0, Ordering::AcqRel);
    if (held & HMOD_LSHIFT) != 0 {
        swallowed_test_and_set(VK_LSHIFT);
    }
    if (held & HMOD_RSHIFT) != 0 {
        swallowed_test_and_set(VK_RSHIFT);
    }
    if (held & HMOD_LCTRL) != 0 {
        swallowed_test_and_set(VK_LCONTROL);
    }
    if (held & HMOD_RCTRL) != 0 {
        swallowed_test_and_set(VK_RCONTROL);
    }
    if (held & HMOD_LALT) != 0 {
        swallowed_test_and_set(VK_LMENU);
    }
    if (held & HMOD_RALT) != 0 {
        swallowed_test_and_set(VK_RMENU);
    }
    if (held & HMOD_LWIN) != 0 {
        swallowed_test_and_set(VK_LWIN);
    }
    if (held & HMOD_RWIN) != 0 {
        swallowed_test_and_set(VK_RWIN);
    }
}

pub(super) fn set_raw_input_device(host_hwnd: HWND, enable: bool) -> bool {
    unsafe {
        let rid = RAWINPUTDEVICE {
            usUsagePage: 0x01, // HID_USAGE_PAGE_GENERIC
            usUsage: 0x02,     // HID_USAGE_GENERIC_MOUSE
            dwFlags: if enable { RIDEV_INPUTSINK } else { RIDEV_REMOVE },
            hwndTarget: if enable { host_hwnd } else { ptr::null_mut() },
        };
        let ok = RegisterRawInputDevices(&rid, 1, std::mem::size_of::<RAWINPUTDEVICE>() as u32);
        if ok == 0 && enable {
            diag_log!(
                "HOOK",
                "RegisterRawInputDevices(enable=true) failed err={}",
                GetLastError()
            );
        }
        ok != 0 || !enable
    }
}

static DEAD_CLIENT_NOTIFIED: AtomicBool = AtomicBool::new(false);

pub(super) fn reset_dead_client_guard() {
    DEAD_CLIENT_NOTIFIED.store(false, Ordering::Release);
}

/// Verifies the TV control channel is still alive before low-level hooks swallow PC input.
/// If dead while still in a TV-capturing mode, posts `WM_CONTROL_EXITED` immediately (once)
/// without doing any blocking lock or disk I/O inside the low-level hook.
fn is_tv_channel_live_or_bail() -> bool {
    match GLOBAL_CLIENT.try_lock() {
        Ok(g) => match *g {
            Some(ref c) if c.is_alive() => true,
            _ => {
                if !DEAD_CLIENT_NOTIFIED.swap(true, Ordering::AcqRel) {
                    let host = HOST_HWND_GLOBAL.load(Ordering::Acquire);
                    if host != 0 {
                        unsafe {
                            // wParam = 1 signals hook-detected dead channel so UI thread logs it.
                            PostMessageW(host as HWND, WM_CONTROL_EXITED, 1, 0);
                        }
                    }
                }
                false
            }
        },
        Err(_) => true,
    }
}

pub(super) fn install_keyboard_hook() {
    if KEY_HOOK.load(Ordering::Relaxed) != 0 {
        return;
    }
    unsafe {
        let hmod = GetModuleHandleW(ptr::null());
        let hk = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook_proc), hmod, 0);
        KEY_HOOK.store(hk as isize, Ordering::Release);
        diag_log!("HOOK", "install WH_KEYBOARD_LL ok={}", !hk.is_null());
    }
}

pub(super) fn uninstall_keyboard_hook() {
    swallowed_reset_all();
    let hk = KEY_HOOK.swap(0, Ordering::AcqRel) as HHOOK;
    if !hk.is_null() {
        unsafe {
            UnhookWindowsHookEx(hk);
        }
        diag_log!("HOOK", "uninstall WH_KEYBOARD_LL");
    }
}

pub(super) fn install_mouse_hook() {
    if MOUSE_HOOK.load(Ordering::Relaxed) != 0 {
        return;
    }
    unsafe {
        let hmod = GetModuleHandleW(ptr::null());
        let hk = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook_proc), hmod, 0);
        MOUSE_HOOK.store(hk as isize, Ordering::Release);
        diag_log!("HOOK", "install WH_MOUSE_LL ok={}", !hk.is_null());
    }
}

pub(super) fn uninstall_mouse_hook() {
    let hk = MOUSE_HOOK.swap(0, Ordering::AcqRel) as HHOOK;
    if !hk.is_null() {
        unsafe {
            UnhookWindowsHookEx(hk);
        }
        diag_log!("HOOK", "uninstall WH_MOUSE_LL");
    }
}

/// Called from host_wnd_proc on WM_INPUT to forward high-precision relative mouse deltas to TV.
pub fn handle_raw_input(lp: LPARAM) {
    if !current_mode().is_tv_capturing() {
        return;
    }
    unsafe {
        let mut raw: RAWINPUT = std::mem::zeroed();
        let mut sz = std::mem::size_of::<RAWINPUT>() as u32;
        let hdr_sz = std::mem::size_of::<RAWINPUTHEADER>() as u32;
        let got = GetRawInputData(
            lp as HRAWINPUT,
            RID_INPUT,
            &mut raw as *mut _ as *mut _,
            &mut sz,
            hdr_sz,
        );
        if got == u32::MAX || raw.header.dwType != RIM_TYPEMOUSE {
            return;
        }
        let m = raw.data.mouse;
        if (m.usFlags & MOUSE_MOVE_ABSOLUTE_FLAG) != 0 {
            return;
        }
        let dx = m.lLastX;
        let dy = m.lLastY;
        if dx == 0 && dy == 0 {
            return;
        }
        // While closed-loop entry y-alignment is running (~50ms), buffer user swipe deltas
        // so leftward flick momentum is preserved cleanly without fighting alignment!
        if TV_ALIGNING.load(Ordering::Acquire) {
            ALIGN_USER_DX.fetch_add(dx, Ordering::Relaxed);
            ALIGN_USER_DY.fetch_add(dy, Ordering::Relaxed);
            return;
        }
        if let Ok(g) = GLOBAL_CLIENT.try_lock() {
            if let Some(ref client) = *g {
                client.send_mouse_move(dx, dy);
            }
        }

        // Phase 2: Bidirectional edge exit (TV -> PC) with customizable outward-push resistance
        if current_mode() == TakeoverMode::TvFocused
            && EDGE_SWITCH_ATOMIC.load(Ordering::Relaxed)
            && TV_EDGE_ACTIVE.load(Ordering::Acquire)
            && !TV_LBUTTON_DOWN.load(Ordering::Relaxed)
        {
            let now = get_tick_count();
            let grace = TV_ENTER_GRACE_UNTIL.load(Ordering::Relaxed);
            if now.wrapping_sub(grace) < 0x8000_0000 {
                let outward = TvStripSide::from_u8(TV_STRIP_SIDE.load(Ordering::Relaxed))
                    .outward_delta(dx, dy);
                if outward > 0 {
                    let prev_ms = TV_EDGE_PUSH_LAST_MS.swap(now, Ordering::Relaxed);
                    if now.wrapping_sub(prev_ms) > PUSH_DECAY_MS {
                        TV_EDGE_PUSH_ACCUM.store(0, Ordering::Relaxed);
                    }
                    let thresh = EDGE_RES_TV.load(Ordering::Relaxed).clamp(0, 300);
                    let accum = TV_EDGE_PUSH_ACCUM.fetch_add(outward, Ordering::Relaxed) + outward;
                    if accum >= thresh {
                        TV_EDGE_ACTIVE.store(false, Ordering::Release);
                        TV_EDGE_PUSH_ACCUM.store(0, Ordering::Relaxed);
                        let ratio = TV_EDGE_RATIO.load(Ordering::Relaxed) as usize;
                        let host = HOST_HWND_GLOBAL.load(Ordering::Acquire);
                        if host != 0 {
                            PostMessageW(host as HWND, WM_TV_EDGE_EXIT, ratio, 0);
                        }
                    }
                } else if outward < -4 {
                    TV_EDGE_PUSH_ACCUM.store(0, Ordering::Relaxed);
                }
            }
        }
    }
}

/// Used ONLY in TvStandby (where Windows handles modifiers natively).
/// Includes `MOD_WIN` so `Win+Shift+S`, `Win+D`, `Win+Ctrl+D` never falsely match non-Win hotkeys.
unsafe fn standby_mod_mask() -> u8 {
    let mut m = 0u8;
    if (GetAsyncKeyState(VK_CONTROL as i32) as u16 & 0x8000) != 0 {
        m |= MOD_CTRL;
    }
    if (GetAsyncKeyState(VK_MENU as i32) as u16 & 0x8000) != 0 {
        m |= MOD_ALT;
    }
    if (GetAsyncKeyState(VK_SHIFT as i32) as u16 & 0x8000) != 0 {
        m |= MOD_SHIFT;
    }
    if (GetAsyncKeyState(VK_LWIN as i32) as u16 & 0x8000) != 0
        || (GetAsyncKeyState(VK_RWIN as i32) as u16 & 0x8000) != 0
    {
        m |= MOD_WIN;
    }
    m
}

/// Converts a Win32 Virtual-Key code + extended flag to Android KeyEvent keycode.
fn vk_to_android_keycode(vk: u16, extended: bool) -> Option<i32> {
    if (b'A' as u16..=b'Z' as u16).contains(&vk) {
        return Some(29 + (vk - b'A' as u16) as i32); // KEYCODE_A = 29
    }
    if (b'0' as u16..=b'9' as u16).contains(&vk) {
        return Some(7 + (vk - b'0' as u16) as i32); // KEYCODE_0 = 7
    }
    if (VK_NUMPAD0..=VK_NUMPAD9).contains(&vk) {
        return Some(144 + (vk - VK_NUMPAD0) as i32); // KEYCODE_NUMPAD_0 = 144
    }
    if (VK_F1..=VK_F12).contains(&vk) {
        return Some(131 + (vk - VK_F1) as i32); // KEYCODE_F1 = 131
    }
    let kc = match vk {
        VK_RETURN => if extended { 160 } else { 66 }, // NUMPAD_ENTER : ENTER
        VK_ESCAPE => 111,
        VK_BACK => 67,      // KEYCODE_DEL
        VK_DELETE => 112,   // KEYCODE_FORWARD_DEL
        VK_TAB => 61,
        VK_SPACE => 62,
        VK_UP => 19,
        VK_DOWN => 20,
        VK_LEFT => 21,
        VK_RIGHT => 22,
        VK_HOME => 122,     // KEYCODE_MOVE_HOME
        VK_END => 123,      // KEYCODE_MOVE_END
        VK_PRIOR => 92,     // KEYCODE_PAGE_UP
        VK_NEXT => 93,      // KEYCODE_PAGE_DOWN
        VK_INSERT => 124,
        VK_CAPITAL => 115,
        VK_NUMLOCK => 143,
        VK_SCROLL => 116,
        VK_PAUSE => 121,
        VK_SNAPSHOT => 120,
        VK_APPS => 82,
        VK_LSHIFT | VK_SHIFT => 59,
        VK_RSHIFT => 60,
        VK_LCONTROL | VK_CONTROL => 113,
        VK_RCONTROL => 114,
        VK_LMENU | VK_MENU => 57,
        VK_RMENU => 58,
        VK_LWIN => 117,
        VK_RWIN => 118,
        VK_OEM_MINUS => 69,
        VK_OEM_PLUS => 70,
        VK_OEM_4 => 71,     // [
        VK_OEM_6 => 72,     // ]
        VK_OEM_5 => 73,     // \
        VK_OEM_1 => 74,     // ;
        VK_OEM_7 => 75,     // '
        VK_OEM_COMMA => 55, // ,
        VK_OEM_PERIOD => 56,// .
        VK_OEM_2 => 76,     // /
        VK_OEM_3 => 68,     // `
        VK_OEM_102 => 73,   // ISO keyboard backslash / angle-bracket key
        VK_MULTIPLY => 155,
        VK_ADD => 157,
        VK_SUBTRACT => 156,
        VK_DECIMAL => 158,
        VK_DIVIDE => 154,
        VK_VOLUME_UP => 24,
        VK_VOLUME_DOWN => 25,
        VK_VOLUME_MUTE => 164,
        VK_MEDIA_PLAY_PAUSE => 85,
        VK_MEDIA_STOP => 86,
        VK_MEDIA_NEXT_TRACK => 87,
        VK_MEDIA_PREV_TRACK => 88,
        VK_BROWSER_BACK => 4,       // KEYCODE_BACK
        VK_BROWSER_FORWARD => 125,  // KEYCODE_FORWARD
        VK_BROWSER_HOME => 3,       // KEYCODE_HOME
        VK_BROWSER_REFRESH => 285,  // KEYCODE_REFRESH
        VK_BROWSER_SEARCH => 84,    // KEYCODE_SEARCH
        VK_LAUNCH_MAIL => 65,       // KEYCODE_ENVELOPE
        VK_SLEEP => 223,            // KEYCODE_SLEEP
        VK_HELP => 259,             // KEYCODE_HELP
        _ => return None,
    };
    Some(kc)
}

/// Computes Android KeyEvent metastate bitmask strictly from our own tracked held-modifier bits
/// (isolated from Windows GetAsyncKeyState so a modifier held during PC->TV switch never leaks!).
fn android_metastate_from_held(held: u16) -> i32 {
    let mut m = 0i32;
    if (held & HMOD_LSHIFT) != 0 {
        m |= AMETA_SHIFT_ON | AMETA_SHIFT_LEFT_ON;
    }
    if (held & HMOD_RSHIFT) != 0 {
        m |= AMETA_SHIFT_ON | AMETA_SHIFT_RIGHT_ON;
    }
    if (held & HMOD_LCTRL) != 0 {
        m |= AMETA_CTRL_ON | AMETA_CTRL_LEFT_ON;
    }
    if (held & HMOD_RCTRL) != 0 {
        m |= AMETA_CTRL_ON | AMETA_CTRL_RIGHT_ON;
    }
    if (held & HMOD_LALT) != 0 {
        m |= AMETA_ALT_ON | AMETA_ALT_LEFT_ON;
    }
    if (held & HMOD_RALT) != 0 {
        m |= AMETA_ALT_ON | AMETA_ALT_RIGHT_ON;
    }
    if (held & HMOD_LWIN) != 0 {
        m |= AMETA_META_ON | AMETA_META_LEFT_ON;
    }
    if (held & HMOD_RWIN) != 0 {
        m |= AMETA_META_ON | AMETA_META_RIGHT_ON;
    }
    unsafe {
        if (GetKeyState(VK_CAPITAL as i32) & 1) != 0 {
            m |= AMETA_CAPS_LOCK_ON;
        }
        if (GetKeyState(VK_NUMLOCK as i32) & 1) != 0 {
            m |= AMETA_NUM_LOCK_ON;
        }
    }
    m
}

fn dispatch_key_action(action: KeyAction) {
    match action {
        KeyAction::ReturnDp => {
            let host = HOST_HWND_GLOBAL.load(Ordering::Acquire);
            if host != 0 {
                unsafe {
                    PostMessageW(host as HWND, WM_TRIGGER_RETURN_DP, 0, 0);
                }
            }
        }
        KeyAction::ToggleFocus => {
            let host = HOST_HWND_GLOBAL.load(Ordering::Acquire);
            if host != 0 {
                unsafe {
                    PostMessageW(host as HWND, WM_TRIGGER_TOGGLE_FOCUS, 0, 0);
                }
            }
        }
        KeyAction::Voice => {
            if let Ok(g) = GLOBAL_DEV.try_lock() {
                if let Some(ref dev) = *g {
                    dev.trigger_voice_assistant();
                }
            }
        }
        KeyAction::BrightnessUp => {
            if let Ok(g) = GLOBAL_DEV.try_lock() {
                if let Some(ref dev) = *g {
                    dev.queue_step_backlight(5);
                }
            }
        }
        KeyAction::BrightnessDown => {
            if let Ok(g) = GLOBAL_DEV.try_lock() {
                if let Some(ref dev) = *g {
                    dev.queue_step_backlight(-5);
                }
            }
        }
        other => {
            if let Some(kc) = other.android_keycode() {
                let mut sent_direct = false;
                if let Ok(g) = GLOBAL_CLIENT.try_lock() {
                    if let Some(ref client) = *g {
                        if client.is_alive() {
                            client.tap_keycode(kc);
                            sent_direct = true;
                        }
                    }
                }
                if !sent_direct {
                    if let Ok(g) = GLOBAL_DEV.try_lock() {
                        if let Some(ref dev) = *g {
                            dev.send_tv_key_fast(kc);
                        }
                    }
                }
            }
        }
    }
}

unsafe extern "system" fn keyboard_hook_proc(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let mode = current_mode();
    if code >= 0 && mode.is_session_active() {
        let kb = &*(lp as *const KBDLLHOOKSTRUCT);
        if (kb.flags & LLKHF_INJECTED_FLAG) == 0 {
            let vk = kb.vkCode as u16;
            let msg = wp as u32;
            let is_down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
            let is_up = msg == WM_KEYUP || msg == WM_SYSKEYUP;

            if mode == TakeoverMode::TvStandby {
                // Only intercept standby-global hotkeys (ReturnDp & ToggleFocus); pass all other keys to PC!
                if is_down {
                    let mods = standby_mod_mask();
                    if vk == VK_ESCAPE && (mods & (MOD_CTRL | MOD_SHIFT)) == (MOD_CTRL | MOD_SHIFT) {
                        let host = HOST_HWND_GLOBAL.load(Ordering::Acquire);
                        if host != 0 {
                            let held = HELD_MODS.load(Ordering::Relaxed) as usize;
                            let payload = (mode as usize) | ((mods as usize) << 8) | (held << 16);
                            PostMessageW(host as HWND, WM_DIAG_SNAPSHOT, payload, 0);
                        }
                    }
                    let matched = ACTIVE_KEYMAP
                        .try_lock()
                        .ok()
                        .and_then(|g| g.as_ref().and_then(|km| km.match_event(mods, vk)))
                        .filter(|a| a.is_standby_global());
                    if let Some(action) = matched {
                        let was_down = swallowed_test_and_set(vk);
                        if !was_down {
                            dispatch_key_action(action);
                        }
                        return 1;
                    }
                    // Invariant: if we let a KEYDOWN pass through to Windows, clear any stale
                    // SWALLOWED_VKS bit for this VK so its matching KEYUP is NEVER swallowed
                    // (prevents stuck Ctrl/Alt/Shift in Windows if a prior KEYUP was missed).
                    swallowed_clear(vk);
                } else if is_up && swallowed_clear(vk) {
                    return 1;
                }
            } else if mode.is_tv_capturing() {
                // Never swallow PC keyboard events into a dead control channel!
                if !is_tv_channel_live_or_bail() {
                    if is_up {
                        let hmod_bit = vk_to_hmod(vk);
                        if hmod_bit != 0 {
                            HELD_MODS.fetch_and(!hmod_bit, Ordering::Relaxed);
                        }
                        swallowed_clear(vk);
                    }
                    return CallNextHookEx(KEY_HOOK.load(Ordering::Relaxed) as HHOOK, code, wp, lp);
                }
                // Capture EVERY physical key for TV -> zero Windows focus / IME disturbance!
                let hmod_bit = vk_to_hmod(vk);
                if is_down {
                    // Ignore auto-repeat of a modifier that was still held down from PC->TV switch
                    if hmod_bit != 0 && swallowed_is_set(vk) {
                        return 1;
                    }
                    if hmod_bit != 0 {
                        HELD_MODS.fetch_or(hmod_bit, Ordering::Relaxed);
                    }
                    let mods = tv_held_mod_mask();
                    if vk == VK_ESCAPE && (mods & (MOD_CTRL | MOD_SHIFT)) == (MOD_CTRL | MOD_SHIFT) {
                        let host = HOST_HWND_GLOBAL.load(Ordering::Acquire);
                        if host != 0 {
                            let held = HELD_MODS.load(Ordering::Relaxed) as usize;
                            let payload = (mode as usize) | ((mods as usize) << 8) | (held << 16);
                            PostMessageW(host as HWND, WM_DIAG_SNAPSHOT, payload, 0);
                        }
                    }
                    let matched = ACTIVE_KEYMAP
                        .try_lock()
                        .ok()
                        .and_then(|g| g.as_ref().and_then(|km| km.match_event(mods, vk)));
                    let was_swallowed = swallowed_is_set(vk);
                    match decide_tv_keydown(was_swallowed, matched) {
                        TvKeydownDecision::DispatchHotkey(action) => {
                            swallowed_test_and_set(vk);
                            dispatch_key_action(action);
                            return 1;
                        }
                        TvKeydownDecision::SwallowOnly => {
                            return 1;
                        }
                        TvKeydownDecision::ForwardToTv => {}
                    }
                    let extended = (kb.flags & LLKHF_EXTENDED_FLAG) != 0;
                    if let Some(kc) = vk_to_android_keycode(vk, extended) {
                        let meta = android_metastate_from_held(HELD_MODS.load(Ordering::Relaxed));
                        if let Ok(g) = GLOBAL_CLIENT.try_lock() {
                            if let Some(ref client) = *g {
                                client.send_keycode(ACTION_DOWN, kc, 0, meta);
                            }
                        }
                    }
                    return 1;
                } else if is_up {
                    if hmod_bit != 0 {
                        HELD_MODS.fetch_and(!hmod_bit, Ordering::Relaxed);
                    }
                    if swallowed_clear(vk) {
                        return 1;
                    }
                    let extended = (kb.flags & LLKHF_EXTENDED_FLAG) != 0;
                    if let Some(kc) = vk_to_android_keycode(vk, extended) {
                        let meta = android_metastate_from_held(HELD_MODS.load(Ordering::Relaxed));
                        if let Ok(g) = GLOBAL_CLIENT.try_lock() {
                            if let Some(ref client) = *g {
                                client.send_keycode(ACTION_UP, kc, 0, meta);
                            }
                        }
                    }
                    return 1;
                }
            }
        }
    }
    CallNextHookEx(KEY_HOOK.load(Ordering::Relaxed) as HHOOK, code, wp, lp)
}

unsafe extern "system" fn mouse_hook_proc(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code >= 0 && current_mode().is_tv_capturing() {
        if !is_tv_channel_live_or_bail() {
            TV_LBUTTON_DOWN.store(false, Ordering::Relaxed);
            return CallNextHookEx(MOUSE_HOOK.load(Ordering::Relaxed) as HHOOK, code, wp, lp);
        }
        let ms = &*(lp as *const MSLLHOOKSTRUCT);
        if (ms.flags & LLMHF_INJECTED_FLAG) == 0 {
            let msg = wp as u32;
            match msg {
                WM_MOUSEMOVE => {
                    // Relative deltas are delivered at full fidelity via WM_INPUT; freeze Windows cursor.
                    return 1;
                }
                WM_LBUTTONDOWN => {
                    TV_LBUTTON_DOWN.store(true, Ordering::Relaxed);
                    if let Ok(g) = GLOBAL_CLIENT.try_lock() {
                        if let Some(ref c) = *g {
                            c.send_mouse_button(MOUSE_BTN_LEFT, true);
                        }
                    }
                    return 1;
                }
                WM_LBUTTONUP => {
                    TV_LBUTTON_DOWN.store(false, Ordering::Relaxed);
                    if let Ok(g) = GLOBAL_CLIENT.try_lock() {
                        if let Some(ref c) = *g {
                            c.send_mouse_button(MOUSE_BTN_LEFT, false);
                        }
                    }
                    return 1;
                }
                WM_RBUTTONDOWN => {
                    if let Ok(g) = GLOBAL_CLIENT.try_lock() {
                        if let Some(ref c) = *g {
                            c.send_mouse_button(MOUSE_BTN_RIGHT, true);
                        }
                    }
                    return 1;
                }
                WM_RBUTTONUP => {
                    if let Ok(g) = GLOBAL_CLIENT.try_lock() {
                        if let Some(ref c) = *g {
                            c.send_mouse_button(MOUSE_BTN_RIGHT, false);
                        }
                    }
                    return 1;
                }
                WM_MBUTTONDOWN => {
                    // Preserves MiKVM default +hbh mapping: Middle button -> HOME (3)
                    if let Ok(g) = GLOBAL_CLIENT.try_lock() {
                        if let Some(ref c) = *g {
                            c.tap_keycode(3);
                        }
                    }
                    return 1;
                }
                WM_MBUTTONUP => return 1,
                WM_XBUTTONDOWN => {
                    let xbtn = ((ms.mouseData >> 16) & 0xFFFF) as u16;
                    // XBUTTON1 (Back) -> BACK (4), XBUTTON2 (Forward) -> HOME (3)
                    let kc = if xbtn == 1 { 4 } else { 3 };
                    if let Ok(g) = GLOBAL_CLIENT.try_lock() {
                        if let Some(ref c) = *g {
                            c.tap_keycode(kc);
                        }
                    }
                    return 1;
                }
                WM_XBUTTONUP => return 1,
                WM_MOUSEWHEEL => {
                    let delta = ((ms.mouseData >> 16) & 0xFFFF) as i16;
                    if delta != 0 {
                        let now = get_tick_count();
                        let prev = LAST_WHEEL_MS.load(Ordering::Relaxed);
                        if now.wrapping_sub(prev) >= 50 {
                            LAST_WHEEL_MS.store(now, Ordering::Relaxed);
                            let kc = if delta > 0 { 19 } else { 20 };
                            if let Ok(g) = GLOBAL_CLIENT.try_lock() {
                                if let Some(ref c) = *g {
                                    c.tap_keycode(kc);
                                }
                            }
                        }
                    }
                    return 1;
                }
                WM_MOUSEHWHEEL => {
                    let delta = ((ms.mouseData >> 16) & 0xFFFF) as i16;
                    if delta != 0 {
                        let now = get_tick_count();
                        let prev = LAST_WHEEL_MS.load(Ordering::Relaxed);
                        if now.wrapping_sub(prev) >= 50 {
                            LAST_WHEEL_MS.store(now, Ordering::Relaxed);
                            let kc = if delta > 0 { 22 } else { 21 }; // DPAD_RIGHT / DPAD_LEFT
                            if let Ok(g) = GLOBAL_CLIENT.try_lock() {
                                if let Some(ref c) = *g {
                                    c.tap_keycode(kc);
                                }
                            }
                        }
                    }
                    return 1;
                }
                _ => {}
            }
        }
    }
    CallNextHookEx(MOUSE_HOOK.load(Ordering::Relaxed) as HHOOK, code, wp, lp)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TvKeydownDecision {
    DispatchHotkey(KeyAction),
    SwallowOnly,
    ForwardToTv,
}

/// Decides how a `WM_KEYDOWN` in `TvFocused`/`TvLocked` should be routed:
/// - Repeatable hotkeys (volume/brightness +/-) continue dispatching while held.
/// - Non-repeatable hotkeys fire once and swallow repeats.
/// - Unmatched keys that were already swallowed (e.g. a switch hotkey key held past transition)
///   are swallowed rather than forwarded as `ACTION_DOWN` (which would stick because `WM_KEYUP` is swallowed).
fn decide_tv_keydown(was_swallowed: bool, matched: Option<KeyAction>) -> TvKeydownDecision {
    match matched {
        Some(action) => {
            if !was_swallowed || action.is_repeatable() {
                TvKeydownDecision::DispatchHotkey(action)
            } else {
                TvKeydownDecision::SwallowOnly
            }
        }
        None => {
            if was_swallowed {
                TvKeydownDecision::SwallowOnly
            } else {
                TvKeydownDecision::ForwardToTv
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tv_keydown_allows_repeatable_hotkeys_and_blocks_swallowed_stuck_keys() {
        // Repeatable hotkeys (volume / brightness) fire on first press AND on held auto-repeat
        for act in [
            KeyAction::VolUp,
            KeyAction::VolDown,
            KeyAction::BrightnessUp,
            KeyAction::BrightnessDown,
        ] {
            assert_eq!(decide_tv_keydown(false, Some(act)), TvKeydownDecision::DispatchHotkey(act));
            assert_eq!(decide_tv_keydown(true, Some(act)), TvKeydownDecision::DispatchHotkey(act));
        }

        // Non-repeatable hotkeys fire once, then swallow repeats
        assert_eq!(
            decide_tv_keydown(false, Some(KeyAction::ToggleFocus)),
            TvKeydownDecision::DispatchHotkey(KeyAction::ToggleFocus)
        );
        assert_eq!(
            decide_tv_keydown(true, Some(KeyAction::ToggleFocus)),
            TvKeydownDecision::SwallowOnly
        );

        // Held hotkey key from PC->TV switch (now unmatched after modifiers released) must NOT forward ACTION_DOWN
        assert_eq!(decide_tv_keydown(true, None), TvKeydownDecision::SwallowOnly);
        // Normal TV typing forwards cleanly
        assert_eq!(decide_tv_keydown(false, None), TvKeydownDecision::ForwardToTv);
    }

    #[test]
    fn vk_to_android_mapping_essentials() {
        assert_eq!(vk_to_android_keycode(b'A' as u16, false), Some(29));
        assert_eq!(vk_to_android_keycode(b'Z' as u16, false), Some(54));
        assert_eq!(vk_to_android_keycode(b'0' as u16, false), Some(7));
        assert_eq!(vk_to_android_keycode(VK_F12, false), Some(142));
        assert_eq!(vk_to_android_keycode(VK_RETURN, false), Some(66));
        assert_eq!(vk_to_android_keycode(VK_RETURN, true), Some(160));
        assert_eq!(vk_to_android_keycode(VK_ESCAPE, false), Some(111));
        assert_eq!(vk_to_android_keycode(VK_BACK, false), Some(67));
        assert_eq!(vk_to_android_keycode(VK_OEM_102, false), Some(73));
        assert_eq!(vk_to_android_keycode(VK_BROWSER_BACK, false), Some(4));
        assert_eq!(vk_to_android_keycode(VK_BROWSER_HOME, false), Some(3));
        assert_eq!(vk_to_android_keycode(VK_BROWSER_SEARCH, false), Some(84));
        assert_eq!(vk_to_android_keycode(0xFFFF, false), None);
    }
}
