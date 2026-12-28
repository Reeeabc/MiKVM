use super::state::*;
use crate::keymap::{query_win32_mod_mask, KeyAction, KeyMap, MOD_CTRL, MOD_SHIFT};
#[cfg(test)]
use crate::keymap::{MOD_ALT, MOD_WIN};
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

/// Marks a non-modifier trigger key (such as `Key.ReturnDp` held across `Idle -> TvFocused`)
/// as swallowed if it is still physically down when TV capture begins, preventing auto-repeat
/// characters from leaking into Android TV before the user releases the combo.
pub(super) fn swallow_if_physically_down(vk: u16) {
    unsafe {
        if (GetAsyncKeyState(vk as i32) as u16 & 0x8000) != 0 {
            swallowed_test_and_set(vk);
        }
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

fn is_tv_channel_live() -> bool {
    match GLOBAL_CLIENT.try_lock() {
        Ok(g) => matches!(*g, Some(ref c) if c.is_alive()),
        Err(_) => true,
    }
}

/// Posts `WM_CONTROL_EXITED` immediately (once) when a hook observes a dead control channel,
/// without doing any blocking lock or disk I/O inside the low-level hook.
fn notify_dead_channel_once() {
    if !DEAD_CLIENT_NOTIFIED.swap(true, Ordering::AcqRel) {
        let host = HOST_HWND_GLOBAL.load(Ordering::Acquire);
        if host != 0 {
            unsafe {
                // wParam = 1 signals hook-detected dead channel so UI thread logs it.
                PostMessageW(host as HWND, WM_CONTROL_EXITED, 1, 0);
            }
        }
    }
}

pub(super) fn is_keyboard_hook_installed() -> bool {
    KEY_HOOK.load(Ordering::Acquire) != 0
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
    query_win32_mod_mask()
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
/// plus explicit lock-key toggle states (isolated from Windows GetAsyncKeyState so a modifier
/// held during PC->TV switch never leaks!).
fn android_metastate_from_held(held: u16, caps_lock: bool, num_lock: bool) -> i32 {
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
    if caps_lock {
        m |= AMETA_CAPS_LOCK_ON;
    }
    if num_lock {
        m |= AMETA_NUM_LOCK_ON;
    }
    m
}

unsafe fn current_lock_key_states() -> (bool, bool) {
    let caps = (GetKeyState(VK_CAPITAL as i32) & 1) != 0;
    let num = (GetKeyState(VK_NUMLOCK as i32) & 1) != 0;
    (caps, num)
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HookDisposition {
    PassThrough,
    Swallow,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyHookEffect {
    None,
    BailDeadChannel,
    IdleDrainActivity,
    IdleDrainFinished,
    DispatchAction(KeyAction),
    SendAndroidKey {
        action: u8,
        keycode: i32,
        metastate: i32,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct KeyHookOutcome {
    disposition: HookDisposition,
    effect: KeyHookEffect,
    diag_snapshot: Option<usize>,
}

impl KeyHookOutcome {
    const fn pass(effect: KeyHookEffect) -> Self {
        Self {
            disposition: HookDisposition::PassThrough,
            effect,
            diag_snapshot: None,
        }
    }

    const fn swallow(effect: KeyHookEffect, diag_snapshot: Option<usize>) -> Self {
        Self {
            disposition: HookDisposition::Swallow,
            effect,
            diag_snapshot,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct KeyHookInput {
    code: i32,
    msg: u32,
    vk: u16,
    flags: u32,
    mode: TakeoverMode,
    channel_live: bool,
    standby_mods: u8,
    caps_lock: bool,
    num_lock: bool,
}

trait KeyHookState {
    fn held_mods(&self) -> u16;
    fn held_mods_or(&mut self, bits: u16);
    fn held_mods_and_not(&mut self, bits: u16);
    fn swallowed_is_set(&self, vk: u16) -> bool;
    fn swallowed_any_set(&self) -> bool;
    fn swallowed_test_and_set(&mut self, vk: u16) -> bool;
    fn swallowed_clear(&mut self, vk: u16) -> bool;
}

struct AtomicKeyHookState;

impl KeyHookState for AtomicKeyHookState {
    fn held_mods(&self) -> u16 {
        HELD_MODS.load(Ordering::Relaxed)
    }

    fn held_mods_or(&mut self, bits: u16) {
        HELD_MODS.fetch_or(bits, Ordering::Relaxed);
    }

    fn held_mods_and_not(&mut self, bits: u16) {
        HELD_MODS.fetch_and(!bits, Ordering::Relaxed);
    }

    fn swallowed_is_set(&self, vk: u16) -> bool {
        swallowed_is_set(vk)
    }

    fn swallowed_any_set(&self) -> bool {
        swallowed_any_set()
    }

    fn swallowed_test_and_set(&mut self, vk: u16) -> bool {
        swallowed_test_and_set(vk)
    }

    fn swallowed_clear(&mut self, vk: u16) -> bool {
        swallowed_clear(vk)
    }
}

/// Pure keyboard hook state machine driving both `WH_KEYBOARD_LL` in production and full
/// key-sequence replay unit tests.
fn process_keyboard_event<S: KeyHookState>(
    state: &mut S,
    ev: KeyHookInput,
    keymap: Option<&KeyMap>,
) -> KeyHookOutcome {
    if ev.code < 0 || (ev.flags & LLKHF_INJECTED_FLAG) != 0 {
        return KeyHookOutcome::pass(KeyHookEffect::None);
    }

    let is_down = ev.msg == WM_KEYDOWN || ev.msg == WM_SYSKEYDOWN;
    let is_up = ev.msg == WM_KEYUP || ev.msg == WM_SYSKEYUP;

    if ev.mode == TakeoverMode::Idle {
        // Post-exit drain mode: swallow auto-repeats & KEYUPs of keys still held from the
        // exit hotkey (e.g. holding Ctrl+Alt+Z across TvFocused -> Idle) without blocking
        // unrelated fresh PC keystrokes, then uninstall WH_KEYBOARD_LL once all keys release.
        if is_down && state.swallowed_is_set(ev.vk) {
            return KeyHookOutcome::swallow(KeyHookEffect::IdleDrainActivity, None);
        }
        if is_up && state.swallowed_clear(ev.vk) {
            let effect = if state.swallowed_any_set() {
                KeyHookEffect::IdleDrainActivity
            } else {
                KeyHookEffect::IdleDrainFinished
            };
            return KeyHookOutcome::swallow(effect, None);
        }
        return KeyHookOutcome::pass(KeyHookEffect::None);
    }

    if ev.mode == TakeoverMode::TvStandby {
        // Only intercept standby-global hotkeys (ReturnDp & ToggleFocus); pass all other keys to PC!
        if is_down {
            let mods = ev.standby_mods;
            let diag_snapshot = if ev.vk == VK_ESCAPE
                && (mods & (MOD_CTRL | MOD_SHIFT)) == (MOD_CTRL | MOD_SHIFT)
            {
                let held = state.held_mods() as usize;
                Some((ev.mode as usize) | ((mods as usize) << 8) | (held << 16))
            } else {
                None
            };
            let matched = keymap
                .and_then(|km| km.match_event(mods, ev.vk))
                .filter(|a| a.is_standby_global());
            if let Some(action) = matched {
                let was_down = state.swallowed_test_and_set(ev.vk);
                let effect = if !was_down {
                    KeyHookEffect::DispatchAction(action)
                } else {
                    KeyHookEffect::None
                };
                return KeyHookOutcome::swallow(effect, diag_snapshot);
            }
            // Swallow auto-repeats of a non-modifier trigger key still held across
            // TvFocused -> TvStandby (e.g. holding Ctrl+Alt+S) so it never leaks text to PC.
            if !crate::keymap::is_modifier_vk(ev.vk) && state.swallowed_is_set(ev.vk) {
                return KeyHookOutcome::swallow(KeyHookEffect::None, diag_snapshot);
            }
            // Invariant: if we let a KEYDOWN pass through to Windows, clear any stale
            // SWALLOWED_VKS bit for this VK so its matching KEYUP is NEVER swallowed
            // (prevents stuck Ctrl/Alt/Shift in Windows if a prior KEYUP was missed).
            state.swallowed_clear(ev.vk);
            return KeyHookOutcome {
                disposition: HookDisposition::PassThrough,
                effect: KeyHookEffect::None,
                diag_snapshot,
            };
        } else if is_up && state.swallowed_clear(ev.vk) {
            return KeyHookOutcome::swallow(KeyHookEffect::None, None);
        }
        return KeyHookOutcome::pass(KeyHookEffect::None);
    }

    if ev.mode.is_tv_capturing() {
        // Never swallow PC keyboard events into a dead control channel!
        if !ev.channel_live {
            if is_up {
                let hmod_bit = vk_to_hmod(ev.vk);
                if hmod_bit != 0 {
                    state.held_mods_and_not(hmod_bit);
                }
                state.swallowed_clear(ev.vk);
            }
            return KeyHookOutcome::pass(KeyHookEffect::BailDeadChannel);
        }

        // Capture EVERY physical key for TV -> zero Windows focus / IME disturbance!
        let hmod_bit = vk_to_hmod(ev.vk);
        if is_down {
            // Ignore auto-repeat of a modifier that was still held down from PC->TV switch
            if hmod_bit != 0 && state.swallowed_is_set(ev.vk) {
                return KeyHookOutcome::swallow(KeyHookEffect::None, None);
            }
            if hmod_bit != 0 {
                state.held_mods_or(hmod_bit);
            }
            let held = state.held_mods();
            let mods = mod_mask_from_held(held);
            let diag_snapshot = if ev.vk == VK_ESCAPE
                && (mods & (MOD_CTRL | MOD_SHIFT)) == (MOD_CTRL | MOD_SHIFT)
            {
                Some((ev.mode as usize) | ((mods as usize) << 8) | ((held as usize) << 16))
            } else {
                None
            };
            let matched = keymap.and_then(|km| km.match_event(mods, ev.vk));
            let was_swallowed = state.swallowed_is_set(ev.vk);
            match decide_tv_keydown(was_swallowed, matched) {
                TvKeydownDecision::DispatchHotkey(action) => {
                    state.swallowed_test_and_set(ev.vk);
                    return KeyHookOutcome::swallow(
                        KeyHookEffect::DispatchAction(action),
                        diag_snapshot,
                    );
                }
                TvKeydownDecision::SwallowOnly => {
                    return KeyHookOutcome::swallow(KeyHookEffect::None, diag_snapshot);
                }
                TvKeydownDecision::ForwardToTv => {}
            }
            let extended = (ev.flags & LLKHF_EXTENDED_FLAG) != 0;
            let effect = if let Some(kc) = vk_to_android_keycode(ev.vk, extended) {
                let metastate = android_metastate_from_held(held, ev.caps_lock, ev.num_lock);
                KeyHookEffect::SendAndroidKey {
                    action: ACTION_DOWN,
                    keycode: kc,
                    metastate,
                }
            } else {
                KeyHookEffect::None
            };
            return KeyHookOutcome::swallow(effect, diag_snapshot);
        } else if is_up {
            if hmod_bit != 0 {
                state.held_mods_and_not(hmod_bit);
            }
            if state.swallowed_clear(ev.vk) {
                return KeyHookOutcome::swallow(KeyHookEffect::None, None);
            }
            let extended = (ev.flags & LLKHF_EXTENDED_FLAG) != 0;
            let effect = if let Some(kc) = vk_to_android_keycode(ev.vk, extended) {
                let metastate =
                    android_metastate_from_held(state.held_mods(), ev.caps_lock, ev.num_lock);
                KeyHookEffect::SendAndroidKey {
                    action: ACTION_UP,
                    keycode: kc,
                    metastate,
                }
            } else {
                KeyHookEffect::None
            };
            return KeyHookOutcome::swallow(effect, None);
        }
    }

    KeyHookOutcome::pass(KeyHookEffect::None)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MouseHookEffect {
    None,
    BailDeadChannel,
    MouseButton { button: u8, down: bool },
    TapKeycode(i32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct MouseHookOutcome {
    disposition: HookDisposition,
    effect: MouseHookEffect,
}

#[derive(Clone, Copy, Debug)]
struct MouseHookInput {
    code: i32,
    msg: u32,
    flags: u32,
    mouse_data: u32,
    mode: TakeoverMode,
    channel_live: bool,
    now_ms: u32,
}

trait MouseHookState {
    fn set_lbutton_down(&mut self, down: bool);
    fn last_wheel_ms(&self) -> u32;
    fn set_last_wheel_ms(&mut self, ms: u32);
}

struct AtomicMouseHookState;

impl MouseHookState for AtomicMouseHookState {
    fn set_lbutton_down(&mut self, down: bool) {
        TV_LBUTTON_DOWN.store(down, Ordering::Relaxed);
    }

    fn last_wheel_ms(&self) -> u32 {
        LAST_WHEEL_MS.load(Ordering::Relaxed)
    }

    fn set_last_wheel_ms(&mut self, ms: u32) {
        LAST_WHEEL_MS.store(ms, Ordering::Relaxed);
    }
}

/// Pure mouse hook state machine driving both `WH_MOUSE_LL` in production and unit tests.
fn process_mouse_event<S: MouseHookState>(state: &mut S, ev: MouseHookInput) -> MouseHookOutcome {
    if ev.code < 0 || !ev.mode.is_tv_capturing() {
        return MouseHookOutcome {
            disposition: HookDisposition::PassThrough,
            effect: MouseHookEffect::None,
        };
    }
    if !ev.channel_live {
        state.set_lbutton_down(false);
        return MouseHookOutcome {
            disposition: HookDisposition::PassThrough,
            effect: MouseHookEffect::BailDeadChannel,
        };
    }
    if (ev.flags & LLMHF_INJECTED_FLAG) != 0 {
        return MouseHookOutcome {
            disposition: HookDisposition::PassThrough,
            effect: MouseHookEffect::None,
        };
    }
    let effect = match ev.msg {
        // Relative deltas are delivered at full fidelity via WM_INPUT; freeze Windows cursor.
        WM_MOUSEMOVE | WM_MBUTTONUP | WM_XBUTTONUP => MouseHookEffect::None,
        WM_LBUTTONDOWN => {
            state.set_lbutton_down(true);
            MouseHookEffect::MouseButton {
                button: MOUSE_BTN_LEFT,
                down: true,
            }
        }
        WM_LBUTTONUP => {
            state.set_lbutton_down(false);
            MouseHookEffect::MouseButton {
                button: MOUSE_BTN_LEFT,
                down: false,
            }
        }
        WM_RBUTTONDOWN => MouseHookEffect::MouseButton {
            button: MOUSE_BTN_RIGHT,
            down: true,
        },
        WM_RBUTTONUP => MouseHookEffect::MouseButton {
            button: MOUSE_BTN_RIGHT,
            down: false,
        },
        // Preserves MiKVM default +hbh mapping: Middle button -> HOME (3)
        WM_MBUTTONDOWN => MouseHookEffect::TapKeycode(3),
        WM_XBUTTONDOWN => {
            let xbtn = ((ev.mouse_data >> 16) & 0xFFFF) as u16;
            // XBUTTON1 (Back) -> BACK (4), XBUTTON2 (Forward) -> HOME (3)
            let kc = if xbtn == 1 { 4 } else { 3 };
            MouseHookEffect::TapKeycode(kc)
        }
        WM_MOUSEWHEEL => {
            let delta = ((ev.mouse_data >> 16) & 0xFFFF) as i16;
            if delta != 0 && ev.now_ms.wrapping_sub(state.last_wheel_ms()) >= 50 {
                state.set_last_wheel_ms(ev.now_ms);
                MouseHookEffect::TapKeycode(if delta > 0 { 19 } else { 20 })
            } else {
                MouseHookEffect::None
            }
        }
        WM_MOUSEHWHEEL => {
            let delta = ((ev.mouse_data >> 16) & 0xFFFF) as i16;
            if delta != 0 && ev.now_ms.wrapping_sub(state.last_wheel_ms()) >= 50 {
                state.set_last_wheel_ms(ev.now_ms);
                MouseHookEffect::TapKeycode(if delta > 0 { 22 } else { 21 })
            } else {
                MouseHookEffect::None
            }
        }
        _ => {
            return MouseHookOutcome {
                disposition: HookDisposition::PassThrough,
                effect: MouseHookEffect::None,
            };
        }
    };
    MouseHookOutcome {
        disposition: HookDisposition::Swallow,
        effect,
    }
}

unsafe extern "system" fn keyboard_hook_proc(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let mode = current_mode();
    if code >= 0 {
        let kb = &*(lp as *const KBDLLHOOKSTRUCT);
        let msg = wp as u32;
        let is_down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
        let injected = (kb.flags & LLKHF_INJECTED_FLAG) != 0;
        let standby_mods = if !injected && mode == TakeoverMode::TvStandby && is_down {
            standby_mod_mask()
        } else {
            0
        };
        let channel_live = if !injected && mode.is_tv_capturing() {
            is_tv_channel_live()
        } else {
            true
        };
        let (caps_lock, num_lock) = if !injected && mode.is_tv_capturing() && channel_live {
            current_lock_key_states()
        } else {
            (false, false)
        };
        let km_guard = if !injected && is_down && mode.is_session_active() {
            ACTIVE_KEYMAP.try_lock().ok()
        } else {
            None
        };
        let outcome = process_keyboard_event(
            &mut AtomicKeyHookState,
            KeyHookInput {
                code,
                msg,
                vk: kb.vkCode as u16,
                flags: kb.flags,
                mode,
                channel_live,
                standby_mods,
                caps_lock,
                num_lock,
            },
            km_guard.as_deref().and_then(|o| o.as_ref()),
        );
        drop(km_guard);

        if let Some(payload) = outcome.diag_snapshot {
            let host = HOST_HWND_GLOBAL.load(Ordering::Acquire);
            if host != 0 {
                PostMessageW(host as HWND, WM_DIAG_SNAPSHOT, payload, 0);
            }
        }
        match outcome.effect {
            KeyHookEffect::None => {}
            KeyHookEffect::BailDeadChannel => notify_dead_channel_once(),
            KeyHookEffect::IdleDrainActivity => {
                IDLE_DRAIN_LAST_MS.store(get_tick_count(), Ordering::Relaxed);
            }
            KeyHookEffect::IdleDrainFinished => {
                IDLE_DRAIN_LAST_MS.store(get_tick_count(), Ordering::Relaxed);
                let host = HOST_HWND_GLOBAL.load(Ordering::Acquire);
                if host != 0 {
                    PostMessageW(host as HWND, WM_IDLE_DRAIN_DONE, 0, 0);
                }
            }
            KeyHookEffect::DispatchAction(action) => dispatch_key_action(action),
            KeyHookEffect::SendAndroidKey {
                action,
                keycode,
                metastate,
            } => {
                if let Ok(g) = GLOBAL_CLIENT.try_lock() {
                    if let Some(ref client) = *g {
                        client.send_keycode(action, keycode, 0, metastate);
                    }
                }
            }
        }
        if outcome.disposition == HookDisposition::Swallow {
            return 1;
        }
    }
    CallNextHookEx(KEY_HOOK.load(Ordering::Relaxed) as HHOOK, code, wp, lp)
}

unsafe extern "system" fn mouse_hook_proc(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let mode = current_mode();
    if code >= 0 && mode.is_tv_capturing() {
        let ms = &*(lp as *const MSLLHOOKSTRUCT);
        let msg = wp as u32;
        let now_ms = if msg == WM_MOUSEWHEEL || msg == WM_MOUSEHWHEEL {
            get_tick_count()
        } else {
            0
        };
        let outcome = process_mouse_event(
            &mut AtomicMouseHookState,
            MouseHookInput {
                code,
                msg,
                flags: ms.flags,
                mouse_data: ms.mouseData,
                mode,
                channel_live: is_tv_channel_live(),
                now_ms,
            },
        );
        match outcome.effect {
            MouseHookEffect::None => {}
            MouseHookEffect::BailDeadChannel => notify_dead_channel_once(),
            MouseHookEffect::MouseButton { button, down } => {
                if let Ok(g) = GLOBAL_CLIENT.try_lock() {
                    if let Some(ref c) = *g {
                        c.send_mouse_button(button, down);
                    }
                }
            }
            MouseHookEffect::TapKeycode(kc) => {
                if let Ok(g) = GLOBAL_CLIENT.try_lock() {
                    if let Some(ref c) = *g {
                        c.tap_keycode(kc);
                    }
                }
            }
        }
        if outcome.disposition == HookDisposition::Swallow {
            return 1;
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

    #[derive(Default)]
    struct FakeKeyState {
        held_mods: u16,
        swallowed: [u64; 4],
    }

    impl FakeKeyState {
        fn is_swallowed_empty(&self) -> bool {
            self.swallowed == [0; 4]
        }

        /// Mirrors `release_pc_modifiers_and_swallow()` + `HELD_MODS = 0` when entering TV capture.
        fn simulate_enter_tv_from_pc(&mut self, pc_down_mod_vks: &[u16]) {
            for &vk in pc_down_mod_vks {
                self.swallowed_test_and_set(vk);
            }
            self.held_mods = 0;
        }

        /// Mirrors `swallow_currently_held_modifiers()` when leaving TV capture -> TvStandby.
        fn simulate_leave_tv_to_standby(&mut self) {
            let held = std::mem::take(&mut self.held_mods);
            let pairs = [
                (HMOD_LSHIFT, VK_LSHIFT),
                (HMOD_RSHIFT, VK_RSHIFT),
                (HMOD_LCTRL, VK_LCONTROL),
                (HMOD_RCTRL, VK_RCONTROL),
                (HMOD_LALT, VK_LMENU),
                (HMOD_RALT, VK_RMENU),
                (HMOD_LWIN, VK_LWIN),
                (HMOD_RWIN, VK_RWIN),
            ];
            for (bit, vk) in pairs {
                if (held & bit) != 0 {
                    self.swallowed_test_and_set(vk);
                }
            }
        }
    }

    impl KeyHookState for FakeKeyState {
        fn held_mods(&self) -> u16 {
            self.held_mods
        }

        fn held_mods_or(&mut self, bits: u16) {
            self.held_mods |= bits;
        }

        fn held_mods_and_not(&mut self, bits: u16) {
            self.held_mods &= !bits;
        }

        fn swallowed_is_set(&self, vk: u16) -> bool {
            if vk >= 256 {
                return false;
            }
            (self.swallowed[(vk as usize) >> 6] & (1u64 << (vk & 63))) != 0
        }

        fn swallowed_any_set(&self) -> bool {
            self.swallowed != [0; 4]
        }

        fn swallowed_test_and_set(&mut self, vk: u16) -> bool {
            if vk >= 256 {
                return false;
            }
            let slot = &mut self.swallowed[(vk as usize) >> 6];
            let mask = 1u64 << (vk & 63);
            let was = (*slot & mask) != 0;
            *slot |= mask;
            was
        }

        fn swallowed_clear(&mut self, vk: u16) -> bool {
            if vk >= 256 {
                return false;
            }
            let slot = &mut self.swallowed[(vk as usize) >> 6];
            let mask = 1u64 << (vk & 63);
            let was = (*slot & mask) != 0;
            *slot &= !mask;
            was
        }
    }

    #[derive(Default)]
    struct FakeMouseState {
        lbutton_down: bool,
        last_wheel_ms: u32,
    }

    impl MouseHookState for FakeMouseState {
        fn set_lbutton_down(&mut self, down: bool) {
            self.lbutton_down = down;
        }

        fn last_wheel_ms(&self) -> u32 {
            self.last_wheel_ms
        }

        fn set_last_wheel_ms(&mut self, ms: u32) {
            self.last_wheel_ms = ms;
        }
    }

    fn key_ev(
        mode: TakeoverMode,
        msg: u32,
        vk: u16,
        standby_mods: u8,
        channel_live: bool,
    ) -> KeyHookInput {
        KeyHookInput {
            code: 0,
            msg,
            vk,
            flags: 0,
            mode,
            channel_live,
            standby_mods,
            caps_lock: false,
            num_lock: false,
        }
    }

    #[test]
    fn combo_hotkey_focus_switch_pairs_swallowed_keyups_across_states() {
        let km = KeyMap::default();
        let mut st = FakeKeyState::default();

        // 1. In TvStandby, user presses Ctrl + Alt + S (ToggleFocus).
        assert_eq!(
            process_keyboard_event(
                &mut st,
                key_ev(TakeoverMode::TvStandby, WM_KEYDOWN, VK_LCONTROL, MOD_CTRL, true),
                Some(&km),
            ),
            KeyHookOutcome::pass(KeyHookEffect::None)
        );
        assert_eq!(
            process_keyboard_event(
                &mut st,
                key_ev(TakeoverMode::TvStandby, WM_SYSKEYDOWN, VK_LMENU, MOD_CTRL | MOD_ALT, true),
                Some(&km),
            ),
            KeyHookOutcome::pass(KeyHookEffect::None)
        );
        assert_eq!(
            process_keyboard_event(
                &mut st,
                key_ev(TakeoverMode::TvStandby, WM_SYSKEYDOWN, b'S' as u16, MOD_CTRL | MOD_ALT, true),
                Some(&km),
            ),
            KeyHookOutcome::swallow(KeyHookEffect::DispatchAction(KeyAction::ToggleFocus), None)
        );

        // 2. UI thread transitions TvStandby -> TvFocused and flushes held PC modifiers.
        st.simulate_enter_tv_from_pc(&[VK_LCONTROL, VK_LMENU]);

        // 3. Auto-repeats of Ctrl, Alt, S while still held after switching to TvFocused must be
        //    swallowed cleanly without setting HELD_MODS or leaking ACTION_DOWN to TV.
        for (msg, vk) in [
            (WM_KEYDOWN, VK_LCONTROL),
            (WM_SYSKEYDOWN, VK_LMENU),
            (WM_SYSKEYDOWN, b'S' as u16),
        ] {
            assert_eq!(
                process_keyboard_event(
                    &mut st,
                    key_ev(TakeoverMode::TvFocused, msg, vk, 0, true),
                    Some(&km),
                ),
                KeyHookOutcome::swallow(KeyHookEffect::None, None)
            );
        }
        assert_eq!(st.held_mods, 0);

        // 4. Releasing S, Alt, Ctrl in TvFocused clears every swallowed bit without sending ACTION_UP.
        for (msg, vk) in [
            (WM_SYSKEYUP, b'S' as u16),
            (WM_SYSKEYUP, VK_LMENU),
            (WM_KEYUP, VK_LCONTROL),
        ] {
            assert_eq!(
                process_keyboard_event(
                    &mut st,
                    key_ev(TakeoverMode::TvFocused, msg, vk, 0, true),
                    Some(&km),
                ),
                KeyHookOutcome::swallow(KeyHookEffect::None, None)
            );
        }
        assert!(st.is_swallowed_empty());
        assert_eq!(st.held_mods, 0);

        // 5. Now in TvFocused, user presses Ctrl + Alt + S to return focus to PC.
        let r_ctrl = process_keyboard_event(
            &mut st,
            key_ev(TakeoverMode::TvFocused, WM_KEYDOWN, VK_LCONTROL, 0, true),
            Some(&km),
        );
        assert_eq!(r_ctrl.disposition, HookDisposition::Swallow);
        assert!(matches!(r_ctrl.effect, KeyHookEffect::SendAndroidKey { action: ACTION_DOWN, keycode: 113, .. }));
        let r_alt = process_keyboard_event(
            &mut st,
            key_ev(TakeoverMode::TvFocused, WM_SYSKEYDOWN, VK_LMENU, 0, true),
            Some(&km),
        );
        assert_eq!(r_alt.disposition, HookDisposition::Swallow);
        assert!(matches!(r_alt.effect, KeyHookEffect::SendAndroidKey { action: ACTION_DOWN, keycode: 57, .. }));
        assert_eq!(
            process_keyboard_event(
                &mut st,
                key_ev(TakeoverMode::TvFocused, WM_SYSKEYDOWN, b'S' as u16, 0, true),
                Some(&km),
            ),
            KeyHookOutcome::swallow(KeyHookEffect::DispatchAction(KeyAction::ToggleFocus), None)
        );

        // 6. UI thread transitions TvFocused -> TvStandby, moving held Ctrl/Alt into swallowed.
        st.simulate_leave_tv_to_standby();
        assert_eq!(st.held_mods, 0);

        // 6b. Auto-repeat of held 'S' before release in TvStandby must be swallowed (no leaked 's'!).
        assert_eq!(
            process_keyboard_event(
                &mut st,
                key_ev(TakeoverMode::TvStandby, WM_KEYDOWN, b'S' as u16, 0, true),
                Some(&km),
            ),
            KeyHookOutcome::swallow(KeyHookEffect::None, None)
        );

        // 7. Releasing S, Alt, Ctrl in TvStandby swallows all 3 KEYUPs so nothing leaks to Windows.
        for (msg, vk) in [
            (WM_SYSKEYUP, b'S' as u16),
            (WM_SYSKEYUP, VK_LMENU),
            (WM_KEYUP, VK_LCONTROL),
        ] {
            assert_eq!(
                process_keyboard_event(
                    &mut st,
                    key_ev(TakeoverMode::TvStandby, msg, vk, 0, true),
                    Some(&km),
                ),
                KeyHookOutcome::swallow(KeyHookEffect::None, None)
            );
        }
        assert!(st.is_swallowed_empty());

        // 8. Next normal PC keystroke passes cleanly through in TvStandby.
        assert_eq!(
            process_keyboard_event(
                &mut st,
                key_ev(TakeoverMode::TvStandby, WM_KEYDOWN, b'A' as u16, 0, true),
                Some(&km),
            ),
            KeyHookOutcome::pass(KeyHookEffect::None)
        );
        assert_eq!(
            process_keyboard_event(
                &mut st,
                key_ev(TakeoverMode::TvStandby, WM_KEYUP, b'A' as u16, 0, true),
                Some(&km),
            ),
            KeyHookOutcome::pass(KeyHookEffect::None)
        );
    }

    #[test]
    fn held_repeat_and_stale_swallowed_bit_recovery_sequences() {
        let km = KeyMap::default();
        let mut st = FakeKeyState::default();

        // Repeatable VolUp (PgUp) fires repeatedly while held, then swallows its KEYUP cleanly.
        for _ in 0..3 {
            assert_eq!(
                process_keyboard_event(
                    &mut st,
                    key_ev(TakeoverMode::TvFocused, WM_KEYDOWN, VK_PRIOR, 0, true),
                    Some(&km),
                ),
                KeyHookOutcome::swallow(KeyHookEffect::DispatchAction(KeyAction::VolUp), None)
            );
        }
        assert_eq!(
            process_keyboard_event(
                &mut st,
                key_ev(TakeoverMode::TvFocused, WM_KEYUP, VK_PRIOR, 0, true),
                Some(&km),
            ),
            KeyHookOutcome::swallow(KeyHookEffect::None, None)
        );
        assert!(st.is_swallowed_empty());

        // Repeatable BrightnessUp (Ctrl+Alt+Up) repeats while Ctrl+Alt stay in held_mods.
        let _ = process_keyboard_event(
            &mut st,
            key_ev(TakeoverMode::TvFocused, WM_KEYDOWN, VK_LCONTROL, 0, true),
            Some(&km),
        );
        let _ = process_keyboard_event(
            &mut st,
            key_ev(TakeoverMode::TvFocused, WM_SYSKEYDOWN, VK_LMENU, 0, true),
            Some(&km),
        );
        for _ in 0..2 {
            assert_eq!(
                process_keyboard_event(
                    &mut st,
                    key_ev(TakeoverMode::TvFocused, WM_SYSKEYDOWN, VK_UP, 0, true),
                    Some(&km),
                ),
                KeyHookOutcome::swallow(KeyHookEffect::DispatchAction(KeyAction::BrightnessUp), None)
            );
        }
        assert_eq!(
            process_keyboard_event(
                &mut st,
                key_ev(TakeoverMode::TvFocused, WM_SYSKEYUP, VK_UP, 0, true),
                Some(&km),
            ),
            KeyHookOutcome::swallow(KeyHookEffect::None, None)
        );

        // Non-repeatable Menu (F12) fires once then swallows repeats until released.
        st = FakeKeyState::default();
        assert_eq!(
            process_keyboard_event(
                &mut st,
                key_ev(TakeoverMode::TvFocused, WM_KEYDOWN, VK_F12, 0, true),
                Some(&km),
            ),
            KeyHookOutcome::swallow(KeyHookEffect::DispatchAction(KeyAction::Menu), None)
        );
        assert_eq!(
            process_keyboard_event(
                &mut st,
                key_ev(TakeoverMode::TvFocused, WM_KEYDOWN, VK_F12, 0, true),
                Some(&km),
            ),
            KeyHookOutcome::swallow(KeyHookEffect::None, None)
        );
        assert_eq!(
            process_keyboard_event(
                &mut st,
                key_ev(TakeoverMode::TvFocused, WM_KEYUP, VK_F12, 0, true),
                Some(&km),
            ),
            KeyHookOutcome::swallow(KeyHookEffect::None, None)
        );
        assert!(st.is_swallowed_empty());

        // Stale swallowed bit recovery in TvStandby: if an unmatched KEYDOWN passes to Windows,
        // its stale swallowed bit MUST be cleared so the subsequent KEYUP also passes to Windows.
        st.swallowed_test_and_set(VK_LCONTROL);
        assert_eq!(
            process_keyboard_event(
                &mut st,
                key_ev(TakeoverMode::TvStandby, WM_KEYDOWN, VK_LCONTROL, MOD_CTRL, true),
                Some(&km),
            ),
            KeyHookOutcome::pass(KeyHookEffect::None)
        );
        assert!(!st.swallowed_is_set(VK_LCONTROL));
        assert_eq!(
            process_keyboard_event(
                &mut st,
                key_ev(TakeoverMode::TvStandby, WM_KEYUP, VK_LCONTROL, 0, true),
                Some(&km),
            ),
            KeyHookOutcome::pass(KeyHookEffect::None)
        );
    }

    #[test]
    fn dead_channel_bails_and_passes_input_through_for_keyboard_and_mouse() {
        let km = KeyMap::default();
        let mut ks = FakeKeyState::default();

        // Hold Shift while channel is live.
        let _ = process_keyboard_event(
            &mut ks,
            key_ev(TakeoverMode::TvFocused, WM_KEYDOWN, VK_LSHIFT, 0, true),
            Some(&km),
        );
        ks.swallowed_test_and_set(b'S' as u16);
        assert_eq!(ks.held_mods, HMOD_LSHIFT);

        // Channel drops: KEYDOWN must NOT be swallowed and triggers BailDeadChannel.
        assert_eq!(
            process_keyboard_event(
                &mut ks,
                key_ev(TakeoverMode::TvFocused, WM_KEYDOWN, b'A' as u16, 0, false),
                Some(&km),
            ),
            KeyHookOutcome::pass(KeyHookEffect::BailDeadChannel)
        );
        // Releasing Shift & S while dead clears held_mods & swallowed bits while passing through.
        assert_eq!(
            process_keyboard_event(
                &mut ks,
                key_ev(TakeoverMode::TvFocused, WM_KEYUP, VK_LSHIFT, 0, false),
                Some(&km),
            ),
            KeyHookOutcome::pass(KeyHookEffect::BailDeadChannel)
        );
        assert_eq!(
            process_keyboard_event(
                &mut ks,
                key_ev(TakeoverMode::TvFocused, WM_KEYUP, b'S' as u16, 0, false),
                Some(&km),
            ),
            KeyHookOutcome::pass(KeyHookEffect::BailDeadChannel)
        );
        assert_eq!(ks.held_mods, 0);
        assert!(ks.is_swallowed_empty());

        // Mouse hook: left button held while live, then channel dies -> clears lbutton_down & passes through.
        let mut ms = FakeMouseState::default();
        assert_eq!(
            process_mouse_event(
                &mut ms,
                MouseHookInput {
                    code: 0,
                    msg: WM_LBUTTONDOWN,
                    flags: 0,
                    mouse_data: 0,
                    mode: TakeoverMode::TvFocused,
                    channel_live: true,
                    now_ms: 100,
                }
            ),
            MouseHookOutcome {
                disposition: HookDisposition::Swallow,
                effect: MouseHookEffect::MouseButton {
                    button: MOUSE_BTN_LEFT,
                    down: true,
                },
            }
        );
        assert!(ms.lbutton_down);
        assert_eq!(
            process_mouse_event(
                &mut ms,
                MouseHookInput {
                    code: 0,
                    msg: WM_MOUSEMOVE,
                    flags: 0,
                    mouse_data: 0,
                    mode: TakeoverMode::TvFocused,
                    channel_live: false,
                    now_ms: 120,
                }
            ),
            MouseHookOutcome {
                disposition: HookDisposition::PassThrough,
                effect: MouseHookEffect::BailDeadChannel,
            }
        );
        assert!(!ms.lbutton_down);
    }

    #[test]
    fn mod_win_never_hijacks_hotkeys_and_mouse_events_map_cleanly() {
        let km = KeyMap::default();
        let mut ks = FakeKeyState::default();

        // In TvStandby, Win+Ctrl+Alt+D / Win+Ctrl+Alt+S / Win+Shift+S must NEVER hijack ReturnDp/ToggleFocus.
        for (vk, mods) in [
            (b'D' as u16, MOD_WIN | MOD_CTRL | MOD_ALT),
            (b'S' as u16, MOD_WIN | MOD_CTRL | MOD_ALT),
            (b'S' as u16, MOD_WIN | MOD_SHIFT),
            (b'D' as u16, MOD_WIN),
        ] {
            assert_eq!(
                process_keyboard_event(
                    &mut ks,
                    key_ev(TakeoverMode::TvStandby, WM_KEYDOWN, vk, mods, true),
                    Some(&km),
                ),
                KeyHookOutcome::pass(KeyHookEffect::None)
            );
        }

        // In TvFocused, holding LWIN sets MOD_WIN so Win+Ctrl+Alt+D does NOT trigger ReturnDp
        // and forwards Android KEYCODE_D with META_META_ON | META_CTRL_ON | META_ALT_ON.
        for vk in [VK_LWIN, VK_LCONTROL, VK_LMENU] {
            let _ = process_keyboard_event(
                &mut ks,
                key_ev(TakeoverMode::TvFocused, WM_KEYDOWN, vk, 0, true),
                Some(&km),
            );
        }
        let win_d = process_keyboard_event(
            &mut ks,
            key_ev(TakeoverMode::TvFocused, WM_KEYDOWN, b'D' as u16, 0, true),
            Some(&km),
        );
        assert_eq!(win_d.disposition, HookDisposition::Swallow);
        assert_eq!(
            win_d.effect,
            KeyHookEffect::SendAndroidKey {
                action: ACTION_DOWN,
                keycode: 32, // KEYCODE_D
                metastate: AMETA_META_ON
                    | AMETA_META_LEFT_ON
                    | AMETA_CTRL_ON
                    | AMETA_CTRL_LEFT_ON
                    | AMETA_ALT_ON
                    | AMETA_ALT_LEFT_ON,
            }
        );

        // Injected keyboard and mouse events always pass through untouched.
        assert_eq!(
            process_keyboard_event(
                &mut ks,
                KeyHookInput {
                    flags: LLKHF_INJECTED_FLAG,
                    ..key_ev(TakeoverMode::TvFocused, WM_KEYDOWN, b'A' as u16, 0, true)
                },
                Some(&km),
            ),
            KeyHookOutcome::pass(KeyHookEffect::None)
        );

        // Mouse wheel 50ms debounce & button mappings.
        let mut ms = FakeMouseState {
            lbutton_down: false,
            last_wheel_ms: 1000,
        };
        let wheel_up = (120i16 as u16 as u32) << 16;
        let wheel_down = (-120i16 as u16 as u32) << 16;
        // Too soon (< 50ms): swallowed with no tap
        assert_eq!(
            process_mouse_event(
                &mut ms,
                MouseHookInput {
                    code: 0,
                    msg: WM_MOUSEWHEEL,
                    flags: 0,
                    mouse_data: wheel_up,
                    mode: TakeoverMode::TvFocused,
                    channel_live: true,
                    now_ms: 1030,
                }
            ),
            MouseHookOutcome {
                disposition: HookDisposition::Swallow,
                effect: MouseHookEffect::None,
            }
        );
        // After 50ms: emits DPAD_UP (19), then 60ms later horizontal wheel left emits DPAD_LEFT (21).
        assert_eq!(
            process_mouse_event(
                &mut ms,
                MouseHookInput {
                    code: 0,
                    msg: WM_MOUSEWHEEL,
                    flags: 0,
                    mouse_data: wheel_up,
                    mode: TakeoverMode::TvFocused,
                    channel_live: true,
                    now_ms: 1050,
                }
            ),
            MouseHookOutcome {
                disposition: HookDisposition::Swallow,
                effect: MouseHookEffect::TapKeycode(19),
            }
        );
        assert_eq!(
            process_mouse_event(
                &mut ms,
                MouseHookInput {
                    code: 0,
                    msg: WM_MOUSEHWHEEL,
                    flags: 0,
                    mouse_data: wheel_down,
                    mode: TakeoverMode::TvFocused,
                    channel_live: true,
                    now_ms: 1110,
                }
            ),
            MouseHookOutcome {
                disposition: HookDisposition::Swallow,
                effect: MouseHookEffect::TapKeycode(21),
            }
        );
        // XBUTTON1 -> BACK (4), XBUTTON2 -> HOME (3), MBUTTON -> HOME (3)
        assert_eq!(
            process_mouse_event(
                &mut ms,
                MouseHookInput {
                    code: 0,
                    msg: WM_XBUTTONDOWN,
                    flags: 0,
                    mouse_data: 1u32 << 16,
                    mode: TakeoverMode::TvFocused,
                    channel_live: true,
                    now_ms: 1120,
                }
            )
            .effect,
            MouseHookEffect::TapKeycode(4)
        );
        assert_eq!(
            process_mouse_event(
                &mut ms,
                MouseHookInput {
                    code: 0,
                    msg: WM_MBUTTONDOWN,
                    flags: 0,
                    mouse_data: 0,
                    mode: TakeoverMode::TvFocused,
                    channel_live: true,
                    now_ms: 1130,
                }
            )
            .effect,
            MouseHookEffect::TapKeycode(3)
        );
    }

    #[test]
    fn holding_return_dp_across_tv_to_idle_drains_repeats_without_leaking_text() {
        let mut km = KeyMap::default();
        km.set(
            KeyAction::ReturnDp,
            Some(crate::keymap::KeyChord::new(MOD_CTRL | MOD_ALT, b'Z' as u16)),
        );
        let mut st = FakeKeyState::default();

        // 1. In TvFocused, user presses Ctrl + Alt + Z to return to PC.
        let _ = process_keyboard_event(
            &mut st,
            key_ev(TakeoverMode::TvFocused, WM_KEYDOWN, VK_LCONTROL, 0, true),
            Some(&km),
        );
        let _ = process_keyboard_event(
            &mut st,
            key_ev(TakeoverMode::TvFocused, WM_SYSKEYDOWN, VK_LMENU, 0, true),
            Some(&km),
        );
        assert_eq!(
            process_keyboard_event(
                &mut st,
                key_ev(TakeoverMode::TvFocused, WM_SYSKEYDOWN, b'Z' as u16, 0, true),
                Some(&km),
            ),
            KeyHookOutcome::swallow(KeyHookEffect::DispatchAction(KeyAction::ReturnDp), None)
        );

        // 2. UI thread enters Idle while keeping WH_KEYBOARD_LL in drain mode (moves held Ctrl/Alt -> swallowed).
        st.simulate_leave_tv_to_standby();
        assert!(st.swallowed_any_set());

        // 3. Hardware auto-repeats of bare 'Z' while still holding Ctrl+Alt+Z MUST be swallowed!
        for _ in 0..3 {
            assert_eq!(
                process_keyboard_event(
                    &mut st,
                    key_ev(TakeoverMode::Idle, WM_KEYDOWN, b'Z' as u16, 0, false),
                    Some(&km),
                ),
                KeyHookOutcome::swallow(KeyHookEffect::IdleDrainActivity, None)
            );
        }

        // 4. Unrelated fresh keystroke passes through normally even during drain.
        assert_eq!(
            process_keyboard_event(
                &mut st,
                key_ev(TakeoverMode::Idle, WM_KEYDOWN, b'A' as u16, 0, false),
                Some(&km),
            ),
            KeyHookOutcome::pass(KeyHookEffect::None)
        );

        // 5. Releasing Z, Alt, Ctrl drains each bit; the final release emits IdleDrainFinished.
        assert_eq!(
            process_keyboard_event(
                &mut st,
                key_ev(TakeoverMode::Idle, WM_KEYUP, b'Z' as u16, 0, false),
                Some(&km),
            ),
            KeyHookOutcome::swallow(KeyHookEffect::IdleDrainActivity, None)
        );
        assert_eq!(
            process_keyboard_event(
                &mut st,
                key_ev(TakeoverMode::Idle, WM_SYSKEYUP, VK_LMENU, 0, false),
                Some(&km),
            ),
            KeyHookOutcome::swallow(KeyHookEffect::IdleDrainActivity, None)
        );
        assert_eq!(
            process_keyboard_event(
                &mut st,
                key_ev(TakeoverMode::Idle, WM_KEYUP, VK_LCONTROL, 0, false),
                Some(&km),
            ),
            KeyHookOutcome::swallow(KeyHookEffect::IdleDrainFinished, None)
        );
        assert!(st.is_swallowed_empty());
    }
}
