use crate::config::{to_wide, AppConfig};
use crate::display::visible_work_area_for_cursor;
use crate::gdi::{
    apply_dark_control_theme, apply_dpi_relayout, apply_dwm_dark_titlebar, create_ui_font,
    DpiControl, ThemePalette, WM_DPICHANGED_MSG,
};
use crate::keymap::{
    is_modifier_vk, KeyAction, KeyChord, KeyMap, ACTION_COUNT, ALL_ACTIONS,
    MOD_ALT, MOD_CTRL, MOD_SHIFT, MOD_WIN,
};
use crate::takeover::current_mode;
use std::cell::RefCell;
use std::ptr;
use std::sync::atomic::{AtomicIsize, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    CreateSolidBrush, DeleteObject, FillRect, InvalidateRect, SetBkColor, SetTextColor, HBRUSH,
    HFONT,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::AdjustWindowRectExForDpi;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    EnableWindow, GetAsyncKeyState, VK_CONTROL, VK_MENU, VK_SHIFT, VK_LWIN, VK_RWIN,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const KEYMAP_CLASS: &str = "MiKVMKeymapWnd";
const KEYMAP_FONT_DIP: f32 = 14.0;
const ID_BTN_PRESET_1: i32 = 301;
const ID_BTN_PRESET_2: i32 = 302;
const ID_BTN_RESET: i32 = 303;
const ID_LBL_MSG: i32 = 304;
const ID_BTN_SAVE: i32 = 305;
const ID_BTN_CANCEL: i32 = 306;
const ID_BTN_KEY_BASE: i32 = 320;
const ID_BTN_CLEAR_BASE: i32 = 350;

const WM_KEY_RECORDED: u32 = WM_APP + 60;
const BS_DEFPUSHBUTTON: u32 = 0x0001;
const LLKHF_INJECTED_FLAG: u32 = 0x0000_0010;

static REC_HOOK: AtomicIsize = AtomicIsize::new(0);
static REC_HWND: AtomicUsize = AtomicUsize::new(0);

struct KeymapUiState {
    hwnd: HWND,
    font: HFONT,
    palette: ThemePalette,
    bg_brush: HBRUSH,
    controls: Vec<DpiControl>,
    cfg: Arc<Mutex<AppConfig>>,
    draft: KeyMap,
    recording: Option<usize>,
    on_saved: Option<Box<dyn Fn()>>,
}

thread_local! {
    static KEYMAP_STATE: RefCell<Option<KeymapUiState>> = const { RefCell::new(None) };
}

fn install_recorder_hook(hwnd: HWND) -> bool {
    uninstall_recorder_hook();
    REC_HWND.store(hwnd as usize, Ordering::Release);
    unsafe {
        let hmod = GetModuleHandleW(ptr::null());
        let hk = SetWindowsHookExW(WH_KEYBOARD_LL, Some(record_hook_proc), hmod, 0);
        if hk.is_null() {
            REC_HWND.store(0, Ordering::Release);
            return false;
        }
        REC_HOOK.store(hk as isize, Ordering::Release);
        true
    }
}

fn uninstall_recorder_hook() {
    REC_HWND.store(0, Ordering::Release);
    let hk = REC_HOOK.swap(0, Ordering::AcqRel) as HHOOK;
    if !hk.is_null() {
        unsafe {
            UnhookWindowsHookEx(hk);
        }
    }
}

unsafe fn current_mod_mask() -> u8 {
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
    if GetAsyncKeyState(VK_LWIN as i32) < 0 || GetAsyncKeyState(VK_RWIN as i32) < 0 {
        m |= MOD_WIN;
    }
    m
}

unsafe extern "system" fn record_hook_proc(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let target = REC_HWND.load(Ordering::Acquire);
    if code >= 0 && target != 0 && GetForegroundWindow() == target as HWND {
        let kb = &*(lp as *const KBDLLHOOKSTRUCT);
        if (kb.flags & LLKHF_INJECTED_FLAG) == 0 {
            let msg = wp as u32;
            let vk = kb.vkCode as u16;
            if msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN {
                if !is_modifier_vk(vk) {
                    let mods = current_mod_mask();
                    PostMessageW(target as HWND, WM_KEY_RECORDED, vk as WPARAM, mods as LPARAM);
                    return 1;
                }
            }
        }
    }
    CallNextHookEx(REC_HOOK.load(Ordering::Relaxed) as HHOOK, code, wp, lp)
}

pub fn active_dialog_hwnd_when_not_recording() -> HWND {
    KEYMAP_STATE.with(|c| {
        c.borrow()
            .as_ref()
            .filter(|s| s.recording.is_none())
            .map(|s| s.hwnd)
            .unwrap_or(ptr::null_mut())
    })
}

pub fn refresh_keymap_theme() {
    let pal = ThemePalette::current();
    let new_bg = unsafe { CreateSolidBrush(pal.win32_bg_bgr) };
    let swapped = KEYMAP_STATE.with(|c| {
        let mut b = c.borrow_mut();
        let st = b.as_mut()?;
        st.palette = pal;
        let old_bg = std::mem::replace(&mut st.bg_brush, new_bg);
        Some((st.hwnd, old_bg, st.controls.clone()))
    });
    unsafe {
        if let Some((hwnd, old_bg, controls)) = swapped {
            if !old_bg.is_null() {
                DeleteObject(old_bg as _);
            }
            if !hwnd.is_null() && IsWindow(hwnd) != 0 {
                apply_dwm_dark_titlebar(hwnd, pal.dark);
                for ctrl in &controls {
                    apply_dark_control_theme(ctrl.hwnd, pal.dark);
                    InvalidateRect(ctrl.hwnd, ptr::null(), 1);
                }
                InvalidateRect(hwnd, ptr::null(), 1);
            }
        } else if !new_bg.is_null() {
            DeleteObject(new_bg as _);
        }
    }
}

pub fn show_keymap_window<F>(cfg: Arc<Mutex<AppConfig>>, on_saved: F)
where
    F: Fn() + 'static,
{
    let mut on_saved_opt = Some(Box::new(on_saved) as Box<dyn Fn()>);
    let existing = KEYMAP_STATE.with(|c| {
        let mut b = c.borrow_mut();
        if let Some(st) = b.as_mut() {
            if unsafe { IsWindow(st.hwnd) != 0 } {
                st.on_saved = on_saved_opt.take();
                return Some(st.hwnd);
            }
        }
        None
    });
    if let Some(h) = existing {
        unsafe {
            ShowWindow(h, SW_RESTORE);
            SetForegroundWindow(h);
        }
        return;
    }

    unsafe {
        let pal = ThemePalette::current();
        let hinst = GetModuleHandleW(ptr::null());
        let cls_w = to_wide(KEYMAP_CLASS);
        let bg_brush = CreateSolidBrush(pal.win32_bg_bgr);
        static CLASS_REG: std::sync::Once = std::sync::Once::new();
        CLASS_REG.call_once(|| {
            let class_brush = CreateSolidBrush(pal.win32_bg_bgr);
            let wc = WNDCLASSW {
                lpfnWndProc: Some(keymap_wnd_proc),
                hInstance: hinst,
                hCursor: LoadCursorW(ptr::null_mut(), IDC_ARROW),
                hbrBackground: class_brush,
                lpszClassName: cls_w.as_ptr(),
                ..std::mem::zeroed()
            };
            RegisterClassW(&wc);
        });

        let tv_hint = cfg
            .lock()
            .map(|c| c.tv_monitor_hint.clone())
            .unwrap_or_else(|_| "Mi Monitor".to_string());
        let (wa, s) = visible_work_area_for_cursor(
            current_mode().is_session_active(),
            &tv_hint,
            crate::takeover::is_lid_open(),
        );
        let sc = |v: f32| (v * s).round() as i32;

        let cw_dip = 486.0f32;
        let ch_dip = 580.0f32;
        let cw = sc(cw_dip);
        let ch = sc(ch_dip);
        let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU;
        let dpi = (s * 96.0).round().max(96.0) as u32;
        let mut wr = RECT { left: 0, top: 0, right: cw, bottom: ch };
        if AdjustWindowRectExForDpi(&mut wr, style, 0, 0, dpi) == 0 {
            AdjustWindowRectEx(&mut wr, style, 0, 0);
        }
        let ww = wr.right - wr.left;
        let wh = wr.bottom - wr.top;
        let wx = wa.left + ((wa.right - wa.left) - ww) / 2;
        let wy = wa.top + ((wa.bottom - wa.top) - wh) / 2;

        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST,
            cls_w.as_ptr(),
            to_wide("自定义遥控快捷键 — MiKVM").as_ptr(),
            style,
            wx,
            wy,
            ww,
            wh,
            ptr::null_mut(),
            ptr::null_mut(),
            hinst,
            ptr::null(),
        );
        if hwnd.is_null() {
            DeleteObject(bg_brush as _);
            return;
        }
        apply_dwm_dark_titlebar(hwnd, pal.dark);

        let font = create_ui_font(KEYMAP_FONT_DIP, s);

        let draft = cfg
            .lock()
            .map(|c| c.keymap.clone())
            .unwrap_or_default();

        let mut controls: Vec<DpiControl> = Vec::with_capacity(48);
        let mut make_ctrl = |cls: &str, text: &str, ex: u32, st: u32, x: f32, y: f32, w: f32, h: f32, id: i32| -> HWND {
            let hw = CreateWindowExW(
                ex,
                to_wide(cls).as_ptr(),
                to_wide(text).as_ptr(),
                WS_CHILD | WS_VISIBLE | st,
                sc(x),
                sc(y),
                sc(w),
                sc(h),
                hwnd,
                id as isize as HMENU,
                hinst,
                ptr::null(),
            );
            SendMessageW(hw, WM_SETFONT, font as WPARAM, 1);
            if cls == "BUTTON" {
                apply_dark_control_theme(hw, pal.dark);
            }
            controls.push(DpiControl { hwnd: hw, x, y, w, h });
            hw
        };

        let pad = 18.0f32;
        let inner = cw_dip - pad * 2.0;

        // Top presets row
        make_ctrl("BUTTON", "预设 1", 0, WS_TABSTOP, pad, 14.0, 92.0, 28.0, ID_BTN_PRESET_1);
        make_ctrl("BUTTON", "预设 2", 0, WS_TABSTOP, pad + 100.0, 14.0, 92.0, 28.0, ID_BTN_PRESET_2);
        make_ctrl("BUTTON", "恢复默认", 0, WS_TABSTOP, cw_dip - pad - 86.0, 14.0, 86.0, 28.0, ID_BTN_RESET);

        make_ctrl(
            "STATIC",
            "点击按键框后直接按键盘即可录制；再次点击同一按钮可取消录制",
            0,
            0,
            pad,
            50.0,
            inner,
            20.0,
            0,
        );

        let label_w = 172.0f32;
        let clear_w = 56.0f32;
        let key_w = inner - label_w - clear_w - 16.0;
        let key_x = pad + label_w + 8.0;
        let clear_x = key_x + key_w + 8.0;

        for (i, act) in ALL_ACTIONS.iter().enumerate() {
            let y = 78.0 + (i as f32) * 33.0;
            make_ctrl("STATIC", act.label(), 0, 0, pad, y + 4.0, label_w, 22.0, 0);
            make_ctrl(
                "BUTTON",
                &draft.format_action(*act),
                0,
                WS_TABSTOP,
                key_x,
                y,
                key_w,
                27.0,
                ID_BTN_KEY_BASE + i as i32,
            );
            let clr = make_ctrl(
                "BUTTON",
                "清除",
                0,
                WS_TABSTOP,
                clear_x,
                y,
                clear_w,
                27.0,
                ID_BTN_CLEAR_BASE + i as i32,
            );
            if act.is_required() {
                EnableWindow(clr, 0);
            }
        }

        make_ctrl(
            "STATIC",
            "提示：遥控快捷键仅在控制电视时生效；切焦点/回电脑在多屏待命态同样可用",
            0,
            0,
            pad,
            480.0,
            inner,
            42.0,
            ID_LBL_MSG,
        );

        make_ctrl("BUTTON", "保存", 0, BS_DEFPUSHBUTTON | WS_TABSTOP, cw_dip - pad - 168.0, ch_dip - 46.0, 78.0, 32.0, ID_BTN_SAVE);
        make_ctrl("BUTTON", "取消", 0, WS_TABSTOP, cw_dip - pad - 82.0, ch_dip - 46.0, 82.0, 32.0, ID_BTN_CANCEL);

        KEYMAP_STATE.with(|c| {
            *c.borrow_mut() = Some(KeymapUiState {
                hwnd,
                font,
                palette: pal,
                bg_brush,
                controls,
                cfg,
                draft,
                recording: None,
                on_saved: on_saved_opt,
            });
        });

        ShowWindow(hwnd, SW_SHOW);
        SetForegroundWindow(hwnd);
    }
}

unsafe fn refresh_key_buttons(hwnd: HWND, draft: &KeyMap, recording: Option<usize>) {
    for (i, act) in ALL_ACTIONS.iter().enumerate() {
        let btn = GetDlgItem(hwnd, ID_BTN_KEY_BASE + i as i32);
        if !btn.is_null() {
            let txt = if recording == Some(i) {
                "[ 请按下快捷键... ]".to_string()
            } else {
                draft.format_action(*act)
            };
            SetWindowTextW(btn, to_wide(&txt).as_ptr());
        }
    }
}

unsafe fn set_msg(hwnd: HWND, text: &str) {
    let lbl = GetDlgItem(hwnd, ID_LBL_MSG);
    if !lbl.is_null() {
        SetWindowTextW(lbl, to_wide(text).as_ptr());
    }
}

unsafe extern "system" fn keymap_wnd_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_DPICHANGED_MSG => {
            let new_dpi = (wp & 0xFFFF) as u32;
            let new_scale = (new_dpi as f32 / 96.0).max(1.0);
            let new_font = create_ui_font(KEYMAP_FONT_DIP, new_scale);
            let info = KEYMAP_STATE.with(|c| {
                let mut b = c.borrow_mut();
                let st = b.as_mut()?;
                let old_font = std::mem::replace(&mut st.font, new_font);
                Some((old_font, st.controls.clone()))
            });
            if let Some((old_font, controls)) = info {
                apply_dpi_relayout(hwnd, lp as *const RECT, new_scale, new_font, old_font, &controls);
            } else if !new_font.is_null() {
                DeleteObject(new_font as _);
            }
            0
        }
        WM_ERASEBKGND => {
            let hdc = wp as windows_sys::Win32::Graphics::Gdi::HDC;
            let br = KEYMAP_STATE
                .with(|c| c.borrow().as_ref().map(|s| s.bg_brush).unwrap_or(ptr::null_mut()));
            if !br.is_null() {
                let mut rc: RECT = std::mem::zeroed();
                GetClientRect(hwnd, &mut rc);
                FillRect(hdc, &rc, br);
                return 1;
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
            let hdc = wp as windows_sys::Win32::Graphics::Gdi::HDC;
            let info = KEYMAP_STATE.with(|c| {
                c.borrow()
                    .as_ref()
                    .map(|s| (s.palette.win32_bg_bgr, s.palette.win32_text_bgr, s.bg_brush))
            });
            if let Some((bg, fg, br)) = info {
                SetBkColor(hdc, bg);
                SetTextColor(hdc, fg);
                return br as LRESULT;
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        WM_ACTIVATE => {
            if (wp & 0xFFFF) as u32 == WA_INACTIVE {
                let snapshot = KEYMAP_STATE.with(|c| {
                    let mut b = c.borrow_mut();
                    if let Some(st) = b.as_mut() {
                        if st.recording.is_some() {
                            st.recording = None;
                            return Some(st.draft.clone());
                        }
                    }
                    None
                });
                if let Some(draft) = snapshot {
                    uninstall_recorder_hook();
                    refresh_key_buttons(hwnd, &draft, None);
                    set_msg(
                        hwnd,
                        "提示：遥控快捷键仅在控制电视时生效；切焦点/回电脑在多屏待命态同样可用",
                    );
                }
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        WM_KEY_RECORDED => {
            let vk = wp as u16;
            let mods = (lp & 0xFF) as u8;
            let chord = KeyChord::new(mods, vk);
            let pending = KEYMAP_STATE.with(|c| {
                let mut b = c.borrow_mut();
                let st = b.as_mut()?;
                let idx = st.recording.take()?;
                Some((ALL_ACTIONS[idx], st.draft.clone()))
            });
            let Some((action, mut draft)) = pending else { return 0 };
            uninstall_recorder_hook();
            let status = draft.record(action, chord, |prompt| {
                MessageBoxW(
                    hwnd,
                    to_wide(prompt).as_ptr(),
                    to_wide("快捷键冲突提醒").as_ptr(),
                    MB_YESNO | MB_DEFBUTTON2 | MB_ICONWARNING,
                ) == IDYES
            });
            let updated = KEYMAP_STATE.with(|c| {
                let mut b = c.borrow_mut();
                let Some(st) = b.as_mut() else { return false };
                if st.hwnd != hwnd || st.recording.is_some() {
                    return false;
                }
                st.draft = draft.clone();
                true
            });
            if updated {
                refresh_key_buttons(hwnd, &draft, None);
                set_msg(hwnd, &status);
            }
            0
        }
        WM_COMMAND => {
            let id = (wp & 0xFFFF) as i32;
            let code = ((wp >> 16) & 0xFFFF) as u32;
            if code != 0 {
                return DefWindowProcW(hwnd, msg, wp, lp);
            }
            if (ID_BTN_KEY_BASE..ID_BTN_KEY_BASE + ACTION_COUNT as i32).contains(&id) {
                let idx = (id - ID_BTN_KEY_BASE) as usize;
                let (draft, mut new_rec, mut status) = KEYMAP_STATE.with(|c| {
                    let mut b = c.borrow_mut();
                    if let Some(st) = b.as_mut() {
                        if st.recording == Some(idx) {
                            st.recording = None;
                            return (Some(st.draft.clone()), None, "已取消录制".to_string());
                        } else {
                            st.recording = Some(idx);
                            let act = ALL_ACTIONS[idx];
                            return (
                                Some(st.draft.clone()),
                                Some(idx),
                                format!("正在为「{}」录制，请直接按键。\r\n不支持 Win 组合键和 Ctrl+Alt+Del。", act.label()),
                            );
                        }
                    }
                    (None, None, String::new())
                });
                if new_rec.is_some() {
                    if !install_recorder_hook(hwnd) {
                        new_rec = None;
                        status = "无法安装键盘录制钩子，请重试".to_string();
                        KEYMAP_STATE.with(|c| {
                            if let Some(st) = c.borrow_mut().as_mut() {
                                st.recording = None;
                            }
                        });
                    }
                } else {
                    uninstall_recorder_hook();
                }
                if let Some(d) = draft {
                    refresh_key_buttons(hwnd, &d, new_rec);
                    set_msg(hwnd, &status);
                }
                return 0;
            }
            if (ID_BTN_CLEAR_BASE..ID_BTN_CLEAR_BASE + ACTION_COUNT as i32).contains(&id) {
                let idx = (id - ID_BTN_CLEAR_BASE) as usize;
                let act = ALL_ACTIONS[idx];
                if !act.is_required() {
                    uninstall_recorder_hook();
                    let draft = KEYMAP_STATE.with(|c| {
                        let mut b = c.borrow_mut();
                        if let Some(st) = b.as_mut() {
                            st.recording = None;
                            st.draft.set(act, None);
                            return Some(st.draft.clone());
                        }
                        None
                    });
                    if let Some(d) = draft {
                        refresh_key_buttons(hwnd, &d, None);
                        set_msg(hwnd, &format!("已清除「{}」的快捷键", act.label()));
                    }
                }
                return 0;
            }
            match id {
                ID_BTN_PRESET_1 | ID_BTN_RESET => {
                    uninstall_recorder_hook();
                    let draft = KEYMAP_STATE.with(|c| {
                        let mut b = c.borrow_mut();
                        if let Some(st) = b.as_mut() {
                            st.recording = None;
                            st.draft = KeyMap::preset_1();
                            return Some(st.draft.clone());
                        }
                        None
                    });
                    if let Some(d) = draft {
                        refresh_key_buttons(hwnd, &d, None);
                        let msg = if id == ID_BTN_RESET {
                            "已恢复默认快捷键（点「保存」生效）"
                        } else {
                            "已切换为「预设 1」（点「保存」生效）"
                        };
                        set_msg(hwnd, msg);
                    }
                    0
                }
                ID_BTN_PRESET_2 => {
                    uninstall_recorder_hook();
                    let draft = KEYMAP_STATE.with(|c| {
                        let mut b = c.borrow_mut();
                        if let Some(st) = b.as_mut() {
                            st.recording = None;
                            st.draft = KeyMap::preset_2();
                            return Some(st.draft.clone());
                        }
                        None
                    });
                    if let Some(d) = draft {
                        refresh_key_buttons(hwnd, &d, None);
                        set_msg(hwnd, "已切换为「预设 2」（Alt 组合键，点「保存」生效）");
                    }
                    0
                }
                ID_BTN_SAVE | IDOK => {
                    uninstall_recorder_hook();
                    let save_res: Result<Option<Box<dyn Fn()>>, String> = KEYMAP_STATE.with(|c| {
                        let mut b = c.borrow_mut();
                        if let Some(st) = b.as_mut() {
                            st.recording = None;
                            if st.draft.get(KeyAction::ReturnDp).is_none() {
                                st.draft.set(
                                    KeyAction::ReturnDp,
                                    KeyMap::preset_1().get(KeyAction::ReturnDp),
                                );
                            }
                            if let Ok(mut cfg) = st.cfg.lock() {
                                let prev = cfg.keymap.clone();
                                cfg.keymap = st.draft.clone();
                                if let Err(e) = cfg.save_explicit() {
                                    cfg.keymap = prev;
                                    return Err(e);
                                }
                            }
                            return Ok(st.on_saved.take());
                        }
                        Ok(None)
                    });
                    match save_res {
                        Ok(cb) => {
                            DestroyWindow(hwnd);
                            if let Some(f) = cb {
                                f();
                            }
                        }
                        Err(err) => {
                            diag_log!("CFG", "keymap save failed: {}", err);
                            set_msg(hwnd, &format!("保存快捷键失败：{}", err));
                        }
                    }
                    0
                }
                ID_BTN_CANCEL | IDCANCEL => {
                    uninstall_recorder_hook();
                    DestroyWindow(hwnd);
                    0
                }
                _ => DefWindowProcW(hwnd, msg, wp, lp),
            }
        }
        WM_CLOSE => {
            uninstall_recorder_hook();
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            uninstall_recorder_hook();
            KEYMAP_STATE.with(|c| {
                if let Some(st) = c.borrow_mut().take() {
                    if !st.font.is_null() {
                        DeleteObject(st.font as _);
                    }
                    if !st.bg_brush.is_null() {
                        DeleteObject(st.bg_brush as _);
                    }
                }
            });
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}
