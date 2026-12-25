use crate::adb::DeviceController;
use crate::config::{from_wide, is_autostart_enabled, set_autostart, to_wide, AppConfig, PcSource};
use crate::display::visible_work_area_for_cursor;
use crate::gdi::{
    apply_dark_combobox_theme, apply_dark_control_theme, apply_dpi_relayout, apply_dwm_dark_titlebar,
    create_ui_font, DpiControl, ThemePalette, WM_DPICHANGED_MSG,
};
use crate::keymap_ui::show_keymap_window;
use crate::lan_scan::{scan_lan_adb_devices, DiscoveredDevice};
use crate::takeover::current_mode;
use crate::update::{
    can_self_update, check_latest_release, prepare_self_update, spawn_updater_helper,
    PreparedUpdate, UpdateCheckResult, CURRENT_VERSION,
};
use std::cell::RefCell;
use std::ptr;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    CreateSolidBrush, DeleteObject, FillRect, InvalidateRect, SetBkColor, SetTextColor, HBRUSH,
    HFONT,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::{BST_CHECKED, BST_UNCHECKED};
use windows_sys::Win32::UI::HiDpi::AdjustWindowRectExForDpi;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const SETTINGS_CLASS: &str = "MiKVMSettingsWnd";
const SETTINGS_FONT_DIP: f32 = 14.5;
const ID_EDIT_ADDR: i32 = 201;
const ID_BTN_TEST: i32 = 202;
const ID_LBL_STATUS: i32 = 203;
const ID_CHK_TAKEOVER: i32 = 204;
const ID_BTN_SCAN: i32 = 205;
const ID_CHK_AUTOSTART: i32 = 206;
const ID_BTN_SAVE: i32 = 207;
const ID_BTN_CANCEL: i32 = 208;
const ID_BTN_KEYMAP: i32 = 209;
const ID_LBL_GUIDE: i32 = 210;
const ID_BTN_OPEN_LOG: i32 = 211;
const ID_BTN_UPDATE: i32 = 212;
const ID_LBL_CHK_TAKEOVER: i32 = 214;
const ID_LBL_CHK_AUTOSTART: i32 = 216;
const ID_CHK_EDGE: i32 = 220;
const ID_CHK_CLIP: i32 = 221;
const ID_CHK_AUTO_INT: i32 = 222;
const ID_CHK_DEBUG_LOG: i32 = 223;
const ID_LBL_CHK_EDGE: i32 = 230;
const ID_LBL_CHK_CLIP: i32 = 231;
const ID_LBL_CHK_AUTO_INT: i32 = 232;
const ID_LBL_CHK_DEBUG_LOG: i32 = 233;
const ID_EDIT_RES_PC: i32 = 240;
const ID_EDIT_RES_TV: i32 = 241;
const ID_CMB_PC_SOURCE: i32 = 242;
const WM_TEST_DONE: u32 = WM_APP + 50;
const WM_SCAN_DONE: u32 = WM_APP + 51;
const WM_UPDATE_DONE: u32 = WM_APP + 52;
const WM_APPLY_UPDATE_DONE: u32 = WM_APP + 53;

const BUSY_CLAIMING: u64 = u64::MAX;
const STATUS_BOTH_BUSY: &str = "上一次扫描与更新任务仍在后台执行，请稍候...";
const STATUS_SCAN_BUSY: &str = "上一次局域网扫描仍在后台执行，请稍候...";
const STATUS_UPDATE_BUSY: &str = "上一次更新任务仍在后台执行，请稍候...";

static ACTIVE_SETTINGS_HWND: AtomicUsize = AtomicUsize::new(0);
static SCAN_BUSY_GEN: AtomicU64 = AtomicU64::new(0);
static UPDATE_BUSY_GEN: AtomicU64 = AtomicU64::new(0);
static SCAN_GEN: AtomicU64 = AtomicU64::new(0);
static UPDATE_GEN: AtomicU64 = AtomicU64::new(0);
static TEST_GEN: AtomicU64 = AtomicU64::new(0);

fn next_nonzero_gen(counter: &AtomicU64) -> u64 {
    loop {
        let next = counter.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        if next != 0 && next != BUSY_CLAIMING {
            return next;
        }
    }
}

fn is_busy(busy_gen: &AtomicU64) -> bool {
    busy_gen.load(Ordering::SeqCst) != 0
}

fn try_acquire_busy_gen(busy_gen: &AtomicU64, gen_counter: &AtomicU64) -> Option<u64> {
    if busy_gen
        .compare_exchange(0, BUSY_CLAIMING, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return None;
    }
    let gen = next_nonzero_gen(gen_counter);
    busy_gen.store(gen, Ordering::SeqCst);
    Some(gen)
}

fn release_busy_gen(busy_gen: &AtomicU64, owner_gen: u64) -> bool {
    if owner_gen == 0 || owner_gen == BUSY_CLAIMING {
        return false;
    }
    busy_gen
        .compare_exchange(owner_gen, 0, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok()
}

struct BusyGenGuard<'a> {
    slot: &'a AtomicU64,
    gen: u64,
    released: bool,
}

impl<'a> BusyGenGuard<'a> {
    fn new(slot: &'a AtomicU64, gen: u64) -> Self {
        Self {
            slot,
            gen,
            released: false,
        }
    }

    fn release_now(&mut self) {
        if !self.released {
            self.released = true;
            release_busy_gen(self.slot, self.gen);
        }
    }
}

impl Drop for BusyGenGuard<'_> {
    fn drop(&mut self) {
        self.release_now();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CompletionAction {
    ApplyCurrent,
    StaleRestoreButton,
    StaleKeepDisabled,
}

fn classify_completion(msg_gen: u64, current_gen: u64, busy_gen: u64) -> CompletionAction {
    if msg_gen == current_gen {
        CompletionAction::ApplyCurrent
    } else if busy_gen == 0 {
        CompletionAction::StaleRestoreButton
    } else {
        CompletionAction::StaleKeepDisabled
    }
}

fn busy_status_text(scan_busy: bool, update_busy: bool) -> &'static str {
    match (scan_busy, update_busy) {
        (true, true) => STATUS_BOTH_BUSY,
        (true, false) => STATUS_SCAN_BUSY,
        (false, true) => STATUS_UPDATE_BUSY,
        (false, false) => "",
    }
}

fn next_status_after_stale_completion(
    current_text: &str,
    scan_busy: bool,
    update_busy: bool,
) -> Option<&'static str> {
    if matches!(
        current_text,
        STATUS_BOTH_BUSY | STATUS_SCAN_BUSY | STATUS_UPDATE_BUSY
    ) {
        Some(busy_status_text(scan_busy, update_busy))
    } else {
        None
    }
}

unsafe fn refresh_busy_status_if_placeholder(hwnd: HWND) {
    let lbl = GetDlgItem(hwnd, ID_LBL_STATUS);
    if lbl.is_null() {
        return;
    }
    let current = get_edit_text(hwnd, ID_LBL_STATUS);
    if let Some(next) = next_status_after_stale_completion(
        &current,
        is_busy(&SCAN_BUSY_GEN),
        is_busy(&UPDATE_BUSY_GEN),
    ) {
        SetWindowTextW(lbl, to_wide(next).as_ptr());
    }
}

unsafe fn post_to_active_settings(msg: u32, wp: WPARAM, lp: LPARAM) -> bool {
    let raw = ACTIVE_SETTINGS_HWND.load(Ordering::SeqCst);
    if raw == 0 {
        return false;
    }
    PostMessageW(raw as HWND, msg, wp, lp) != 0
}

static SCAN_RESULT: Mutex<Option<(u64, Vec<DiscoveredDevice>)>> = Mutex::new(None);
static UPDATE_RESULT: Mutex<Option<(u64, UpdateCheckResult)>> = Mutex::new(None);
static APPLY_UPDATE_RESULT: Mutex<Option<(u64, Result<PreparedUpdate, String>, String)>> =
    Mutex::new(None);

const BM_GETCHECK: u32 = 0x00F0;
const BM_SETCHECK: u32 = 0x00F1;
const BS_AUTOCHECKBOX: u32 = 0x0003;
const BS_DEFPUSHBUTTON: u32 = 0x0001;
const ES_AUTOHSCROLL: u32 = 0x0080;
const SS_NOTIFY: u32 = 0x0100;
const CBS_DROPDOWNLIST: u32 = 0x0003;
const CB_ADDSTRING: u32 = 0x0143;
const CB_GETCURSEL: u32 = 0x0147;
const CB_SETCURSEL: u32 = 0x014E;

struct SettingsState {
    hwnd: HWND,
    font: HFONT,
    palette: ThemePalette,
    bg_brush: HBRUSH,
    edit_brush: HBRUSH,
    controls: Vec<DpiControl>,
    cfg: Arc<Mutex<AppConfig>>,
    dev: Arc<DeviceController>,
    on_saved: Option<Arc<dyn Fn()>>,
    on_exit_for_update: Option<Box<dyn Fn()>>,
}

thread_local! {
    static SETTINGS_STATE: RefCell<Option<SettingsState>> = const { RefCell::new(None) };
}

pub fn active_dialog_hwnd() -> HWND {
    SETTINGS_STATE.with(|c| {
        c.borrow()
            .as_ref()
            .map(|s| s.hwnd)
            .unwrap_or(ptr::null_mut())
    })
}

pub fn refresh_settings_theme() {
    let pal = ThemePalette::current();
    let (new_bg, new_edit) = unsafe {
        (
            CreateSolidBrush(pal.win32_bg_bgr),
            CreateSolidBrush(pal.win32_edit_bg_bgr),
        )
    };
    let swapped = SETTINGS_STATE.with(|c| {
        let mut b = c.borrow_mut();
        let st = b.as_mut()?;
        st.palette = pal;
        let old_bg = std::mem::replace(&mut st.bg_brush, new_bg);
        let old_edit = std::mem::replace(&mut st.edit_brush, new_edit);
        Some((st.hwnd, old_bg, old_edit, st.controls.clone()))
    });
    unsafe {
        if let Some((hwnd, old_bg, old_edit, controls)) = swapped {
            if !old_bg.is_null() {
                DeleteObject(old_bg as _);
            }
            if !old_edit.is_null() {
                DeleteObject(old_edit as _);
            }
            if !hwnd.is_null() && IsWindow(hwnd) != 0 {
                apply_dwm_dark_titlebar(hwnd, pal.dark);
                let cmb = GetDlgItem(hwnd, ID_CMB_PC_SOURCE);
                for ctrl in &controls {
                    if ctrl.hwnd == cmb {
                        apply_dark_combobox_theme(ctrl.hwnd, pal.dark);
                    } else {
                        apply_dark_control_theme(ctrl.hwnd, pal.dark);
                    }
                    InvalidateRect(ctrl.hwnd, ptr::null(), 1);
                }
                InvalidateRect(hwnd, ptr::null(), 1);
            }
        } else {
            if !new_bg.is_null() {
                DeleteObject(new_bg as _);
            }
            if !new_edit.is_null() {
                DeleteObject(new_edit as _);
            }
        }
    }
}

pub fn show_settings_window<F, E>(
    cfg: Arc<Mutex<AppConfig>>,
    dev: Arc<DeviceController>,
    on_saved: F,
    on_exit_for_update: E,
)
where
    F: Fn() + 'static,
    E: Fn() + 'static,
{
    let existing = SETTINGS_STATE.with(|c| c.borrow().as_ref().map(|s| s.hwnd));
    if let Some(h) = existing {
        unsafe {
            if IsWindow(h) != 0 {
                ShowWindow(h, SW_RESTORE);
                SetForegroundWindow(h);
                return;
            }
        }
    }

    unsafe {
        let pal = ThemePalette::current();
        let hinst = GetModuleHandleW(ptr::null());
        let cls_w = to_wide(SETTINGS_CLASS);
        let bg_brush = CreateSolidBrush(pal.win32_bg_bgr);
        let edit_brush = CreateSolidBrush(pal.win32_edit_bg_bgr);
        static CLASS_REG: std::sync::Once = std::sync::Once::new();
        CLASS_REG.call_once(|| {
            let class_brush = CreateSolidBrush(pal.win32_bg_bgr);
            let wc = WNDCLASSW {
                lpfnWndProc: Some(settings_wnd_proc),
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

        let cw_dip = 468.0f32;
        let ch_dip = 576.0f32;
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

        let title = format!("ADB 与多屏键鼠设置 — MiKVM v{}", CURRENT_VERSION);
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST,
            cls_w.as_ptr(),
            to_wide(&title).as_ptr(),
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
            DeleteObject(edit_brush as _);
            return;
        }
        apply_dwm_dark_titlebar(hwnd, pal.dark);

        let font = create_ui_font(SETTINGS_FONT_DIP, s);

        let pad_dip = 20.0f32;
        let inner_dip = cw_dip - pad_dip * 2.0;
        let (addr, auto_to, edge_sw, res_pc, res_tv, pc_src, clip_sync, auto_int, debug_log, guide) = cfg
            .lock()
            .map(|c| {
                (
                    c.tv_address.clone(),
                    c.auto_takeover_on_tv,
                    c.edge_switch,
                    c.edge_resistance_pc,
                    c.edge_resistance_tv,
                    c.pc_source,
                    c.clipboard_sync,
                    c.auto_internal_on_tv,
                    c.debug_log,
                    c.keymap.summary_text(),
                )
            })
            .unwrap_or_else(|_| {
                (
                    "192.168.1.200:5555".to_string(),
                    true,
                    true,
                    120,
                    180,
                    PcSource::Auto,
                    true,
                    false,
                    true,
                    crate::keymap::KeyMap::default().summary_text(),
                )
            });

        let mut controls: Vec<DpiControl> = Vec::with_capacity(32);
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
            if cls == "BUTTON" || cls == "EDIT" {
                apply_dark_control_theme(hw, pal.dark);
            } else if cls == "COMBOBOX" {
                apply_dark_combobox_theme(hw, pal.dark);
            }
            controls.push(DpiControl { hwnd: hw, x, y, w, h });
            hw
        };

        make_ctrl("STATIC", "电视无线 ADB 地址 (IP:端口)：", 0, 0, pad_dip, 16.0, inner_dip, 20.0, 0);
        make_ctrl("EDIT", &addr, WS_EX_CLIENTEDGE, ES_AUTOHSCROLL | WS_TABSTOP, pad_dip, 42.0, inner_dip - 174.0, 28.0, ID_EDIT_ADDR);
        make_ctrl("BUTTON", "扫描设备", 0, WS_TABSTOP, cw_dip - pad_dip - 166.0, 41.0, 78.0, 30.0, ID_BTN_SCAN);
        make_ctrl("BUTTON", "测试连接", 0, WS_TABSTOP, cw_dip - pad_dip - 82.0, 41.0, 82.0, 30.0, ID_BTN_TEST);
        make_ctrl("STATIC", "", 0, 0, pad_dip, 74.0, inner_dip, 18.0, ID_LBL_STATUS);

        let (chk_to, chk_edge, chk_clip, chk_int, chk_as, chk_dbg) = {
            let mut make_checkbox = |label: &str, y: f32, chk_id: i32, lbl_id: i32| -> HWND {
                let box_w = 20.0f32;
                let chk = make_ctrl("BUTTON", "", 0, BS_AUTOCHECKBOX | WS_TABSTOP, pad_dip, y, box_w, 24.0, chk_id);
                make_ctrl("STATIC", label, 0, SS_NOTIFY, pad_dip + box_w + 4.0, y + 2.0, inner_dip - box_w - 4.0, 22.0, lbl_id);
                chk
            };
            (
                make_checkbox("切换到「电视系统」时自动开启直连键鼠控制", 96.0, ID_CHK_TAKEOVER, ID_LBL_CHK_TAKEOVER),
                make_checkbox("多屏时鼠标滑过边界双向无缝跨屏（防误触阻尼）", 124.0, ID_CHK_EDGE, ID_LBL_CHK_EDGE),
                make_checkbox("电脑 ↔ 电视剪贴板按需同步（自动过滤密码隐私）", 152.0, ID_CHK_CLIP, ID_LBL_CHK_CLIP),
                make_checkbox("切电视时自动临时切为「仅电脑屏幕」（回电脑还原）", 180.0, ID_CHK_AUTO_INT, ID_LBL_CHK_AUTO_INT),
                make_checkbox("Windows 开机自动启动", 208.0, ID_CHK_AUTOSTART, ID_LBL_CHK_AUTOSTART),
                make_checkbox("记录诊断日志（mikvm.log，排查问题用）", 236.0, ID_CHK_DEBUG_LOG, ID_LBL_CHK_DEBUG_LOG),
            )
        };

        // Edge resistance section placed cleanly below all checkboxes with ample spacing
        make_ctrl("STATIC", "撞边推力（0~300，越大越防误触，0 为一碰即过）：", 0, 0, pad_dip, 268.0, inner_dip, 20.0, 0);
        let res_y = 292.0f32;
        make_ctrl("STATIC", "电脑 → 电视：", 0, 0, pad_dip, res_y + 3.0, 98.0, 22.0, 0);
        make_ctrl("EDIT", &res_pc.to_string(), WS_EX_CLIENTEDGE, ES_AUTOHSCROLL | WS_TABSTOP, pad_dip + 100.0, res_y, 68.0, 25.0, ID_EDIT_RES_PC);
        make_ctrl("STATIC", "电视 → 电脑：", 0, 0, pad_dip + 196.0, res_y + 3.0, 98.0, 22.0, 0);
        make_ctrl("EDIT", &res_tv.to_string(), WS_EX_CLIENTEDGE, ES_AUTOHSCROLL | WS_TABSTOP, pad_dip + 296.0, res_y, 68.0, 25.0, ID_EDIT_RES_TV);

        let src_y = 328.0f32;
        make_ctrl("STATIC", "电脑回切信号源：", 0, 0, pad_dip, src_y + 4.0, 132.0, 22.0, 0);
        let cmb_src = make_ctrl(
            "COMBOBOX",
            "",
            0,
            CBS_DROPDOWNLIST | WS_TABSTOP | WS_VSCROLL,
            pad_dip + 134.0,
            src_y,
            inner_dip - 134.0,
            150.0,
            ID_CMB_PC_SOURCE,
        );
        for item in [
            "自动识别（跟随当前电脑接口）",
            "DP",
            "HDMI 1",
            "HDMI 2",
        ] {
            let item_w = to_wide(item);
            SendMessageW(cmb_src, CB_ADDSTRING, 0, item_w.as_ptr() as LPARAM);
        }
        SendMessageW(cmb_src, CB_SETCURSEL, pc_src.combo_index() as WPARAM, 0);

        SendMessageW(chk_to, BM_SETCHECK, if auto_to { BST_CHECKED } else { BST_UNCHECKED } as WPARAM, 0);
        SendMessageW(chk_edge, BM_SETCHECK, if edge_sw { BST_CHECKED } else { BST_UNCHECKED } as WPARAM, 0);
        SendMessageW(chk_clip, BM_SETCHECK, if clip_sync { BST_CHECKED } else { BST_UNCHECKED } as WPARAM, 0);
        SendMessageW(chk_int, BM_SETCHECK, if auto_int { BST_CHECKED } else { BST_UNCHECKED } as WPARAM, 0);
        SendMessageW(chk_as, BM_SETCHECK, if is_autostart_enabled() { BST_CHECKED } else { BST_UNCHECKED } as WPARAM, 0);
        SendMessageW(chk_dbg, BM_SETCHECK, if debug_log { BST_CHECKED } else { BST_UNCHECKED } as WPARAM, 0);

        make_ctrl("STATIC", &guide, 0, WS_BORDER, pad_dip, 366.0, inner_dip, 146.0, ID_LBL_GUIDE);

        let btn_y = ch_dip - 46.0;
        make_ctrl("BUTTON", "自定义快捷键...", 0, WS_TABSTOP, pad_dip, btn_y, 114.0, 32.0, ID_BTN_KEYMAP);
        make_ctrl("BUTTON", "打开日志", 0, WS_TABSTOP, pad_dip + 120.0, btn_y, 70.0, 32.0, ID_BTN_OPEN_LOG);
        make_ctrl("BUTTON", "检查更新", 0, WS_TABSTOP, pad_dip + 196.0, btn_y, 70.0, 32.0, ID_BTN_UPDATE);
        make_ctrl("BUTTON", "保存", 0, BS_DEFPUSHBUTTON | WS_TABSTOP, cw_dip - pad_dip - 142.0, btn_y, 68.0, 32.0, ID_BTN_SAVE);
        make_ctrl("BUTTON", "取消", 0, WS_TABSTOP, cw_dip - pad_dip - 68.0, btn_y, 68.0, 32.0, ID_BTN_CANCEL);

        // Publish active HWND (SeqCst) AFTER all controls exist and BEFORE checking busy state,
        // pairing with worker SeqCst release-before-post so a reopened window never misses a wakeup.
        ACTIVE_SETTINGS_HWND.store(hwnd as usize, Ordering::SeqCst);
        let scan_busy = is_busy(&SCAN_BUSY_GEN);
        let update_busy = is_busy(&UPDATE_BUSY_GEN);
        if scan_busy {
            EnableWindow(GetDlgItem(hwnd, ID_BTN_SCAN), 0);
        }
        if update_busy {
            EnableWindow(GetDlgItem(hwnd, ID_BTN_UPDATE), 0);
        }
        let initial_status = busy_status_text(scan_busy, update_busy);
        if !initial_status.is_empty() {
            SetWindowTextW(
                GetDlgItem(hwnd, ID_LBL_STATUS),
                to_wide(initial_status).as_ptr(),
            );
        }

        SETTINGS_STATE.with(|c| {
            *c.borrow_mut() = Some(SettingsState {
                hwnd,
                font,
                palette: pal,
                bg_brush,
                edit_brush,
                controls,
                cfg,
                dev,
                on_saved: Some(Arc::new(on_saved)),
                on_exit_for_update: Some(Box::new(on_exit_for_update)),
            });
        });
        ShowWindow(hwnd, SW_SHOW);
        SetForegroundWindow(hwnd);
    }
}

unsafe fn open_release_url(hwnd: HWND, url: &str) {
    let op_w = to_wide("open");
    let url_w = to_wide(url);
    ShellExecuteW(
        hwnd,
        op_w.as_ptr(),
        url_w.as_ptr(),
        ptr::null(),
        ptr::null(),
        SW_SHOWNORMAL,
    );
}

unsafe fn get_edit_text(hwnd: HWND, id: i32) -> String {
    let ctrl = GetDlgItem(hwnd, id);
    if ctrl.is_null() {
        return String::new();
    }
    let mut buf = [0u16; 256];
    let len = GetWindowTextW(ctrl, buf.as_mut_ptr(), buf.len() as i32);
    if len <= 0 {
        return String::new();
    }
    from_wide(&buf[..len as usize])
}

unsafe extern "system" fn settings_wnd_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_DPICHANGED_MSG => {
            let new_dpi = (wp & 0xFFFF) as u32;
            let new_scale = (new_dpi as f32 / 96.0).max(1.0);
            let new_font = create_ui_font(SETTINGS_FONT_DIP, new_scale);
            let info = SETTINGS_STATE.with(|c| {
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
            let br = SETTINGS_STATE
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
            let info = SETTINGS_STATE.with(|c| {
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
        WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX => {
            let hdc = wp as windows_sys::Win32::Graphics::Gdi::HDC;
            let info = SETTINGS_STATE.with(|c| {
                c.borrow()
                    .as_ref()
                    .map(|s| (s.palette.win32_edit_bg_bgr, s.palette.win32_text_bgr, s.edit_brush))
            });
            if let Some((bg, fg, br)) = info {
                SetBkColor(hdc, bg);
                SetTextColor(hdc, fg);
                return br as LRESULT;
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        WM_COMMAND => {
            let id = (wp & 0xFFFF) as i32;
            let code = ((wp >> 16) & 0xFFFF) as u32;
            // Only handle click notifications (BN_CLICKED == STN_CLICKED == 0)
            if code != 0 {
                return DefWindowProcW(hwnd, msg, wp, lp);
            }
            match id {
                ID_LBL_CHK_TAKEOVER
                | ID_LBL_CHK_AUTOSTART
                | ID_LBL_CHK_EDGE
                | ID_LBL_CHK_CLIP
                | ID_LBL_CHK_AUTO_INT
                | ID_LBL_CHK_DEBUG_LOG => {
                    let chk_id = match id {
                        ID_LBL_CHK_TAKEOVER => ID_CHK_TAKEOVER,
                        ID_LBL_CHK_AUTOSTART => ID_CHK_AUTOSTART,
                        ID_LBL_CHK_EDGE => ID_CHK_EDGE,
                        ID_LBL_CHK_CLIP => ID_CHK_CLIP,
                        ID_LBL_CHK_AUTO_INT => ID_CHK_AUTO_INT,
                        ID_LBL_CHK_DEBUG_LOG => ID_CHK_DEBUG_LOG,
                        _ => unreachable!(),
                    };
                    let chk = GetDlgItem(hwnd, chk_id);
                    if !chk.is_null() {
                        let cur = SendMessageW(chk, BM_GETCHECK, 0, 0) == BST_CHECKED as isize;
                        SendMessageW(
                            chk,
                            BM_SETCHECK,
                            if cur { BST_UNCHECKED } else { BST_CHECKED } as WPARAM,
                            0,
                        );
                    }
                    0
                }
                ID_BTN_SCAN => {
                    let dev = SETTINGS_STATE.with(|c| c.borrow().as_ref().map(|s| Arc::clone(&s.dev)));
                    let Some(dev) = dev else {
                        return 0;
                    };
                    let Some(gen) = try_acquire_busy_gen(&SCAN_BUSY_GEN, &SCAN_GEN) else {
                        let lbl = GetDlgItem(hwnd, ID_LBL_STATUS);
                        if !lbl.is_null() {
                            SetWindowTextW(lbl, to_wide(STATUS_SCAN_BUSY).as_ptr());
                        }
                        return 0;
                    };
                    let hint = get_edit_text(hwnd, ID_EDIT_ADDR);
                    let lbl = GetDlgItem(hwnd, ID_LBL_STATUS);
                    let btn = GetDlgItem(hwnd, ID_BTN_SCAN);
                    if !btn.is_null() {
                        EnableWindow(btn, 0);
                    }
                    SetWindowTextW(lbl, to_wide("正在扫描局域网 5555 无线 ADB 设备...").as_ptr());
                    std::thread::spawn(move || {
                        let mut busy_guard = BusyGenGuard::new(&SCAN_BUSY_GEN, gen);
                        let found = scan_lan_adb_devices(&dev, &hint);
                        if SCAN_GEN.load(Ordering::Acquire) == gen {
                            if let Ok(mut slot) = SCAN_RESULT.lock() {
                                *slot = Some((gen, found));
                            }
                        }
                        // Release busy ownership BEFORE posting so the UI thread never sees a
                        // transient false-busy window immediately after handling WM_SCAN_DONE.
                        busy_guard.release_now();
                        if !post_to_active_settings(WM_SCAN_DONE, gen as WPARAM, 0) {
                            if let Ok(mut slot) = SCAN_RESULT.lock() {
                                if slot.as_ref().is_some_and(|(g, _)| *g == gen) {
                                    *slot = None;
                                }
                            }
                        }
                    });
                    0
                }
                ID_BTN_TEST => {
                    let raw = get_edit_text(hwnd, ID_EDIT_ADDR);
                    let addr = AppConfig::normalize_address(&raw);
                    let lbl = GetDlgItem(hwnd, ID_LBL_STATUS);
                    if addr.is_empty() {
                        SetWindowTextW(lbl, to_wide("请先输入电视无线 ADB 地址").as_ptr());
                        return 0;
                    }
                    SetWindowTextW(lbl, to_wide(&format!("正在测试连接 {}...", addr)).as_ptr());
                    let dev = SETTINGS_STATE.with(|c| c.borrow().as_ref().map(|s| Arc::clone(&s.dev)));
                    if let Some(dev) = dev {
                        let gen = TEST_GEN.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
                        std::thread::spawn(move || {
                            let ok = dev.test_connect(&addr);
                            let _ = post_to_active_settings(
                                WM_TEST_DONE,
                                if ok { 1 } else { 0 },
                                gen as LPARAM,
                            );
                        });
                    }
                    0
                }
                ID_BTN_KEYMAP => {
                    let state_opt = SETTINGS_STATE.with(|c| {
                        c.borrow()
                            .as_ref()
                            .map(|s| (Arc::clone(&s.cfg), s.on_saved.as_ref().map(Arc::clone)))
                    });
                    if let Some((cfg_arc, on_saved_cb)) = state_opt {
                        let hwnd_raw = hwnd as usize;
                        let cfg_for_cb = Arc::clone(&cfg_arc);
                        show_keymap_window(cfg_arc, move || {
                            let summary = cfg_for_cb.lock().ok().map(|c| c.keymap.summary_text());
                            if let Some(summary) = summary {
                                let h = hwnd_raw as HWND;
                                unsafe {
                                    if IsWindow(h) != 0 {
                                        let lbl = GetDlgItem(h, ID_LBL_GUIDE);
                                        if !lbl.is_null() {
                                            SetWindowTextW(lbl, to_wide(&summary).as_ptr());
                                        }
                                    }
                                }
                            }
                            if let Some(ref f) = on_saved_cb {
                                f();
                            }
                        });
                    }
                    0
                }
                ID_BTN_OPEN_LOG => {
                    let target = crate::diag::log_path().and_then(|p| {
                        if p.exists() {
                            Some(p)
                        } else {
                            p.parent().map(|d| d.to_path_buf())
                        }
                    });
                    if let Some(path) = target {
                        let op_w = to_wide("open");
                        let file_w = to_wide(&path.to_string_lossy());
                        ShellExecuteW(
                            hwnd,
                            op_w.as_ptr(),
                            file_w.as_ptr(),
                            ptr::null(),
                            ptr::null(),
                            SW_SHOWNORMAL,
                        );
                    }
                    0
                }
                ID_BTN_UPDATE => {
                    let Some(gen) = try_acquire_busy_gen(&UPDATE_BUSY_GEN, &UPDATE_GEN) else {
                        let lbl = GetDlgItem(hwnd, ID_LBL_STATUS);
                        if !lbl.is_null() {
                            SetWindowTextW(lbl, to_wide(STATUS_UPDATE_BUSY).as_ptr());
                        }
                        return 0;
                    };
                    let btn = GetDlgItem(hwnd, ID_BTN_UPDATE);
                    if !btn.is_null() {
                        EnableWindow(btn, 0);
                    }
                    let lbl = GetDlgItem(hwnd, ID_LBL_STATUS);
                    if !lbl.is_null() {
                        SetWindowTextW(lbl, to_wide("正在检查 GitHub 最新版本...").as_ptr());
                    }
                    std::thread::spawn(move || {
                        let mut busy_guard = BusyGenGuard::new(&UPDATE_BUSY_GEN, gen);
                        let res = check_latest_release();
                        if UPDATE_GEN.load(Ordering::Acquire) == gen {
                            if let Ok(mut slot) = UPDATE_RESULT.lock() {
                                *slot = Some((gen, res));
                            }
                        }
                        busy_guard.release_now();
                        if !post_to_active_settings(WM_UPDATE_DONE, gen as WPARAM, 0) {
                            if let Ok(mut slot) = UPDATE_RESULT.lock() {
                                if slot.as_ref().is_some_and(|(g, _)| *g == gen) {
                                    *slot = None;
                                }
                            }
                        }
                    });
                    0
                }
                ID_BTN_SAVE | IDOK => {
                    let lbl = GetDlgItem(hwnd, ID_LBL_STATUS);
                    let raw = get_edit_text(hwnd, ID_EDIT_ADDR);
                    let addr = AppConfig::normalize_address(&raw);
                    if addr.is_empty() {
                        if !lbl.is_null() {
                            SetWindowTextW(lbl, to_wide("请输入有效的电视无线 ADB 地址").as_ptr());
                        }
                        return 0;
                    }
                    let raw_res_pc = get_edit_text(hwnd, ID_EDIT_RES_PC);
                    let raw_res_tv = get_edit_text(hwnd, ID_EDIT_RES_TV);
                    let Some(res_pc) = raw_res_pc.trim().parse::<i32>().ok().filter(|v| (0..=300).contains(v)) else {
                        if !lbl.is_null() {
                            SetWindowTextW(lbl, to_wide("电脑撞边推力需填写 0~300 的整数").as_ptr());
                        }
                        return 0;
                    };
                    let Some(res_tv) = raw_res_tv.trim().parse::<i32>().ok().filter(|v| (0..=300).contains(v)) else {
                        if !lbl.is_null() {
                            SetWindowTextW(lbl, to_wide("电视滑回推力需填写 0~300 的整数").as_ptr());
                        }
                        return 0;
                    };
                    let auto_to = SendMessageW(GetDlgItem(hwnd, ID_CHK_TAKEOVER), BM_GETCHECK, 0, 0) == BST_CHECKED as isize;
                    let edge_sw = SendMessageW(GetDlgItem(hwnd, ID_CHK_EDGE), BM_GETCHECK, 0, 0) == BST_CHECKED as isize;
                    let pc_src_idx = SendMessageW(GetDlgItem(hwnd, ID_CMB_PC_SOURCE), CB_GETCURSEL, 0, 0) as i32;
                    let pc_src = PcSource::from_combo_index(pc_src_idx);
                    let clip_sync = SendMessageW(GetDlgItem(hwnd, ID_CHK_CLIP), BM_GETCHECK, 0, 0) == BST_CHECKED as isize;
                    let auto_int = SendMessageW(GetDlgItem(hwnd, ID_CHK_AUTO_INT), BM_GETCHECK, 0, 0) == BST_CHECKED as isize;
                    let auto_start = SendMessageW(GetDlgItem(hwnd, ID_CHK_AUTOSTART), BM_GETCHECK, 0, 0) == BST_CHECKED as isize;
                    let debug_log = SendMessageW(GetDlgItem(hwnd, ID_CHK_DEBUG_LOG), BM_GETCHECK, 0, 0) == BST_CHECKED as isize;

                    let save_res: Result<Option<Arc<dyn Fn()>>, String> = SETTINGS_STATE.with(|c| {
                        let mut b = c.borrow_mut();
                        if let Some(st) = b.as_mut() {
                            if let Ok(mut cfg) = st.cfg.lock() {
                                let prev = cfg.clone();
                                let addr_changed = !addr.eq_ignore_ascii_case(&cfg.tv_address);
                                cfg.tv_address = addr;
                                cfg.auto_takeover_on_tv = auto_to;
                                cfg.edge_switch = edge_sw;
                                cfg.edge_resistance_pc = res_pc;
                                cfg.edge_resistance_tv = res_tv;
                                cfg.pc_source = pc_src;
                                cfg.clipboard_sync = clip_sync;
                                cfg.auto_internal_on_tv = auto_int;
                                cfg.debug_log = debug_log;
                                if let Err(e) = cfg.save_explicit() {
                                    *cfg = prev;
                                    return Err(e);
                                }
                                if addr_changed {
                                    // A deployment worker may hold the daemon lock while reading
                                    // the configuration. Never wait on it here on the UI thread.
                                    let dev = Arc::clone(&st.dev);
                                    std::thread::spawn(move || dev.reset_stale_connections());
                                }
                            }
                            set_autostart(auto_start);
                            return Ok(st.on_saved.take());
                        }
                        Ok(None)
                    });
                    match save_res {
                        Ok(cb) => {
                            crate::diag::set_enabled(debug_log);
                            DestroyWindow(hwnd);
                            if let Some(f) = cb {
                                f();
                            }
                        }
                        Err(err) => {
                            diag_log!("CFG", "settings save failed: {}", err);
                            if !lbl.is_null() {
                                SetWindowTextW(lbl, to_wide(&format!("保存失败：{}", err)).as_ptr());
                            }
                        }
                    }
                    0
                }
                ID_BTN_CANCEL | IDCANCEL => {
                    DestroyWindow(hwnd);
                    0
                }
                _ => DefWindowProcW(hwnd, msg, wp, lp),
            }
        }
        WM_TEST_DONE => {
            if (lp as u64) != TEST_GEN.load(Ordering::Acquire) {
                return 0;
            }
            let lbl = GetDlgItem(hwnd, ID_LBL_STATUS);
            let txt = if wp != 0 {
                "连接成功！设备已就绪"
            } else {
                "连接失败，请检查电视 IP、同一局域网及 ADB 开关"
            };
            SetWindowTextW(lbl, to_wide(txt).as_ptr());
            0
        }
        WM_SCAN_DONE => {
            let gen = wp as u64;
            let found = SCAN_RESULT
                .lock()
                .ok()
                .and_then(|mut slot| {
                    if slot.as_ref().is_some_and(|(g, _)| *g == gen) {
                        slot.take().map(|(_, v)| v)
                    } else {
                        None
                    }
                });
            match classify_completion(
                gen,
                SCAN_GEN.load(Ordering::Acquire),
                SCAN_BUSY_GEN.load(Ordering::SeqCst),
            ) {
                CompletionAction::StaleKeepDisabled => return 0,
                CompletionAction::StaleRestoreButton => {
                    let btn = GetDlgItem(hwnd, ID_BTN_SCAN);
                    if !btn.is_null() {
                        EnableWindow(btn, 1);
                    }
                    refresh_busy_status_if_placeholder(hwnd);
                    return 0;
                }
                CompletionAction::ApplyCurrent => {}
            }
            let btn = GetDlgItem(hwnd, ID_BTN_SCAN);
            if !btn.is_null() {
                EnableWindow(btn, 1);
            }
            let lbl = GetDlgItem(hwnd, ID_LBL_STATUS);
            if let Some(found) = found {
                if let Some(best) = found.first() {
                    let edit = GetDlgItem(hwnd, ID_EDIT_ADDR);
                    if !edit.is_null() {
                        SetWindowTextW(edit, to_wide(&best.addr).as_ptr());
                    }
                    let msg = if found.len() == 1 {
                        format!("已发现: {} ({})，点保存生效", best.addr, best.label)
                    } else {
                        format!(
                            "发现 {} 台，已填入 {} ({})",
                            found.len(),
                            best.addr,
                            best.label
                        )
                    };
                    SetWindowTextW(lbl, to_wide(&msg).as_ptr());
                } else {
                    SetWindowTextW(
                        lbl,
                        to_wide("未发现局域网 5555 无线 ADB 设备，请确认同网段").as_ptr(),
                    );
                }
            }
            0
        }
        WM_UPDATE_DONE => {
            let gen = wp as u64;
            let res_opt = UPDATE_RESULT
                .lock()
                .ok()
                .and_then(|mut slot| {
                    if slot.as_ref().is_some_and(|(g, _)| *g == gen) {
                        slot.take().map(|(_, v)| v)
                    } else {
                        None
                    }
                });
            match classify_completion(
                gen,
                UPDATE_GEN.load(Ordering::Acquire),
                UPDATE_BUSY_GEN.load(Ordering::SeqCst),
            ) {
                CompletionAction::StaleKeepDisabled => return 0,
                CompletionAction::StaleRestoreButton => {
                    let btn = GetDlgItem(hwnd, ID_BTN_UPDATE);
                    if !btn.is_null() {
                        EnableWindow(btn, 1);
                    }
                    refresh_busy_status_if_placeholder(hwnd);
                    return 0;
                }
                CompletionAction::ApplyCurrent => {}
            }
            let btn = GetDlgItem(hwnd, ID_BTN_UPDATE);
            if !btn.is_null() {
                EnableWindow(btn, 1);
            }
            let lbl = GetDlgItem(hwnd, ID_LBL_STATUS);
            if let Some(res) = res_opt {
                match res {
                    UpdateCheckResult::UpToDate { latest } => {
                        let msg = format!("已是最新版本（当前 v{}，远端 {}）", CURRENT_VERSION, latest);
                        if !lbl.is_null() {
                            SetWindowTextW(lbl, to_wide(&msg).as_ptr());
                        }
                    }
                    UpdateCheckResult::UpdateAvailable { latest, url, notes } => {
                        let status = format!("发现新版本 {}（当前 v{}）", latest, CURRENT_VERSION);
                        if !lbl.is_null() {
                            SetWindowTextW(lbl, to_wide(&status).as_ptr());
                        }
                        let notes_block = match notes {
                            Some(summary) => format!("\r\n\r\n更新说明：\r\n{}\r\n\r\n", summary),
                            None => "\r\n\r\n".to_string(),
                        };
                        if can_self_update() {
                            let prompt = format!(
                                "发现新版本 {}（当前 v{}）{}点击「是」立即自动下载并重启更新（自动校验 SHA256 并保留 config.ini）；\r\n点击「否」打开 GitHub 发布页手动下载。",
                                latest, CURRENT_VERSION, notes_block
                            );
                            let ans = MessageBoxW(
                                hwnd,
                                to_wide(&prompt).as_ptr(),
                                to_wide("MiKVM 检查更新").as_ptr(),
                                MB_YESNOCANCEL | MB_ICONINFORMATION,
                            );
                            if ans == IDYES {
                                if IsWindow(hwnd) != 0 {
                                    if let Some(dl_gen) = try_acquire_busy_gen(&UPDATE_BUSY_GEN, &UPDATE_GEN) {
                                        if !btn.is_null() {
                                            EnableWindow(btn, 0);
                                        }
                                        if !lbl.is_null() {
                                            let dl_msg = format!("正在下载 {} 并校验 SHA256...", latest);
                                            SetWindowTextW(lbl, to_wide(&dl_msg).as_ptr());
                                        }
                                        let tag_dl = latest.clone();
                                        let url_fb = url.clone();
                                        std::thread::spawn(move || {
                                            let mut busy_guard = BusyGenGuard::new(&UPDATE_BUSY_GEN, dl_gen);
                                            let prep = prepare_self_update(&tag_dl);
                                            if UPDATE_GEN.load(Ordering::Acquire) == dl_gen {
                                                if let Ok(mut slot) = APPLY_UPDATE_RESULT.lock() {
                                                    if let Some((_, Ok(old_p), _)) = slot.replace((dl_gen, prep, url_fb)) {
                                                        old_p.cleanup();
                                                    }
                                                }
                                            } else if let Ok(p) = prep {
                                                p.cleanup();
                                            }
                                            busy_guard.release_now();
                                            if !post_to_active_settings(
                                                WM_APPLY_UPDATE_DONE,
                                                dl_gen as WPARAM,
                                                0,
                                            ) {
                                                if let Ok(mut slot) = APPLY_UPDATE_RESULT.lock() {
                                                    if slot.as_ref().is_some_and(|(g, _, _)| *g == dl_gen) {
                                                        if let Some((_, Ok(p), _)) = slot.take() {
                                                            p.cleanup();
                                                        }
                                                    }
                                                }
                                            }
                                        });
                                    } else if !lbl.is_null() {
                                        SetWindowTextW(lbl, to_wide(STATUS_UPDATE_BUSY).as_ptr());
                                    }
                                }
                            } else if ans == IDNO {
                                open_release_url(hwnd, &url);
                            }
                        } else {
                            let prompt = format!(
                                "发现新版本 {}（当前 v{}）{}当前安装目录为只读，无法自动覆盖更新。\r\n是否打开 GitHub 发布页手动下载？",
                                latest, CURRENT_VERSION, notes_block
                            );
                            let ans = MessageBoxW(
                                hwnd,
                                to_wide(&prompt).as_ptr(),
                                to_wide("MiKVM 检查更新").as_ptr(),
                                MB_YESNO | MB_ICONINFORMATION,
                            );
                            if ans == IDYES {
                                open_release_url(hwnd, &url);
                            }
                        }
                    }
                    UpdateCheckResult::Error(err) => {
                        let msg = format!("检查更新失败：{}", err);
                        if !lbl.is_null() {
                            SetWindowTextW(lbl, to_wide(&msg).as_ptr());
                        }
                    }
                }
            }
            0
        }
        WM_APPLY_UPDATE_DONE => {
            let gen = wp as u64;
            let payload = APPLY_UPDATE_RESULT
                .lock()
                .ok()
                .and_then(|mut slot| {
                    if slot.as_ref().is_some_and(|(g, _, _)| *g == gen) {
                        slot.take().map(|(_, res, url)| (res, url))
                    } else {
                        None
                    }
                });
            match classify_completion(
                gen,
                UPDATE_GEN.load(Ordering::Acquire),
                UPDATE_BUSY_GEN.load(Ordering::SeqCst),
            ) {
                CompletionAction::StaleKeepDisabled => {
                    if let Some((Ok(prep), _)) = payload {
                        prep.cleanup();
                    }
                    return 0;
                }
                CompletionAction::StaleRestoreButton => {
                    if let Some((Ok(prep), _)) = payload {
                        prep.cleanup();
                    }
                    let btn = GetDlgItem(hwnd, ID_BTN_UPDATE);
                    if !btn.is_null() {
                        EnableWindow(btn, 1);
                    }
                    refresh_busy_status_if_placeholder(hwnd);
                    return 0;
                }
                CompletionAction::ApplyCurrent => {}
            }
            let btn = GetDlgItem(hwnd, ID_BTN_UPDATE);
            if !btn.is_null() {
                EnableWindow(btn, 1);
            }
            let lbl = GetDlgItem(hwnd, ID_LBL_STATUS);
            if let Some((res, fallback_url)) = payload {
                match res {
                    Ok(prep) => {
                        if !lbl.is_null() {
                            SetWindowTextW(lbl, to_wide("校验通过，正在重启并应用更新...").as_ptr());
                        }
                        match spawn_updater_helper(&prep) {
                            Ok(()) => {
                                let exit_cb = SETTINGS_STATE.with(|c| {
                                    c.borrow_mut()
                                        .as_mut()
                                        .and_then(|s| s.on_exit_for_update.take())
                                });
                                DestroyWindow(hwnd);
                                if let Some(f) = exit_cb {
                                    f();
                                }
                            }
                            Err(err) => {
                                prep.cleanup();
                                if !lbl.is_null() {
                                    SetWindowTextW(
                                        lbl,
                                        to_wide(&format!("启动更新失败：{}", err)).as_ptr(),
                                    );
                                }
                                let prompt = format!(
                                    "自动更新失败：{}\r\n\r\n是否打开 GitHub 发布页手动下载？",
                                    err
                                );
                                let ans = MessageBoxW(
                                    hwnd,
                                    to_wide(&prompt).as_ptr(),
                                    to_wide("MiKVM 自动更新").as_ptr(),
                                    MB_YESNO | MB_ICONWARNING,
                                );
                                if ans == IDYES {
                                    open_release_url(hwnd, &fallback_url);
                                }
                            }
                        }
                    }
                    Err(err) => {
                        if !lbl.is_null() {
                            SetWindowTextW(
                                lbl,
                                to_wide(&format!("自动更新失败：{}", err)).as_ptr(),
                            );
                        }
                        let prompt = format!(
                            "自动更新失败：{}\r\n\r\n是否打开 GitHub 发布页手动下载？",
                            err
                        );
                        let ans = MessageBoxW(
                            hwnd,
                            to_wide(&prompt).as_ptr(),
                            to_wide("MiKVM 自动更新").as_ptr(),
                            MB_YESNO | MB_ICONWARNING,
                        );
                        if ans == IDYES {
                            open_release_url(hwnd, &fallback_url);
                        }
                    }
                }
            }
            0
        }
        WM_CLOSE => {
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            let _ = ACTIVE_SETTINGS_HWND.compare_exchange(
                hwnd as usize,
                0,
                Ordering::SeqCst,
                Ordering::SeqCst,
            );
            // Bump all async operation generations so in-flight workers started by this closed
            // window instance can NEVER inject stale results into a newly reopened Settings window.
            let _ = next_nonzero_gen(&SCAN_GEN);
            let _ = next_nonzero_gen(&UPDATE_GEN);
            let _ = next_nonzero_gen(&TEST_GEN);
            // Reclaim any posted-but-undispatched background results so closing Settings mid-flight
            // never leaks downloaded update staging dirs.
            if let Ok(mut slot) = SCAN_RESULT.lock() {
                *slot = None;
            }
            if let Ok(mut slot) = UPDATE_RESULT.lock() {
                *slot = None;
            }
            if let Ok(mut slot) = APPLY_UPDATE_RESULT.lock() {
                if let Some((_, Ok(p), _)) = slot.take() {
                    p.cleanup();
                }
            }
            SETTINGS_STATE.with(|c| {
                if let Some(st) = c.borrow_mut().take() {
                    if !st.font.is_null() {
                        DeleteObject(st.font as _);
                    }
                    if !st.bg_brush.is_null() {
                        DeleteObject(st.bg_brush as _);
                    }
                    if !st.edit_brush.is_null() {
                        DeleteObject(st.edit_brush as _);
                    }
                }
            });
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_reopen_restores_button_and_status_when_stale_worker_finishes() {
        let busy = AtomicU64::new(0);
        let gen_counter = AtomicU64::new(0);

        // Window A starts a scan task (gen = 1).
        let gen1 = try_acquire_busy_gen(&busy, &gen_counter).expect("first acquire succeeds");
        assert_eq!(gen1, 1);
        assert!(is_busy(&busy));

        // Duplicate attempt while running is rejected WITHOUT advancing gen_counter.
        assert_eq!(try_acquire_busy_gen(&busy, &gen_counter), None);
        assert_eq!(gen_counter.load(Ordering::Acquire), 1);

        // Window A closes -> generation bumps to 2, but worker gen1 is still running.
        let win_b_gen = next_nonzero_gen(&gen_counter);
        assert_eq!(win_b_gen, 2);
        assert!(is_busy(&busy));
        assert_eq!(busy_status_text(true, false), STATUS_SCAN_BUSY);

        // Old worker gen1 finishes: releases busy BEFORE posting stale completion message.
        assert!(release_busy_gen(&busy, gen1));
        assert!(!is_busy(&busy));

        // Window B receives WM_SCAN_DONE(gen1): must NOT apply stale result, MUST restore button!
        assert_eq!(
            classify_completion(gen1, win_b_gen, busy.load(Ordering::SeqCst)),
            CompletionAction::StaleRestoreButton
        );
        assert_eq!(
            next_status_after_stale_completion(STATUS_SCAN_BUSY, false, false),
            Some("")
        );
        // Dual-busy banner steps down cleanly when only one task finished, and user messages stay untouched.
        assert_eq!(
            next_status_after_stale_completion(STATUS_BOTH_BUSY, false, true),
            Some(STATUS_UPDATE_BUSY)
        );
        assert_eq!(
            next_status_after_stale_completion("连接成功！设备已就绪", false, false),
            None
        );
    }

    #[test]
    fn settings_busy_gen_cas_blocks_non_owner_and_release_before_post_allows_followup() {
        let busy = AtomicU64::new(0);
        let gen_counter = AtomicU64::new(0);

        // Task 1 (e.g. check_latest_release) acquires gen1 and releases BEFORE posting WM_UPDATE_DONE.
        let gen1 = try_acquire_busy_gen(&busy, &gen_counter).unwrap();
        {
            let mut guard = BusyGenGuard::new(&busy, gen1);
            guard.release_now();
            assert!(!is_busy(&busy));
            assert_eq!(
                classify_completion(gen1, gen_counter.load(Ordering::Acquire), busy.load(Ordering::SeqCst)),
                CompletionAction::ApplyCurrent
            );

            // Immediate follow-up (e.g. clicking IDYES to start prepare_self_update) succeeds with zero false-busy!
            let gen2 = try_acquire_busy_gen(&busy, &gen_counter)
                .expect("follow-up download after release-before-post must succeed");
            assert_eq!(gen2, 2);

            // Non-owner stale gen1 CANNOT release gen2's busy slot, and dropping guard1 is also a no-op!
            assert!(!release_busy_gen(&busy, gen1));
            assert_eq!(busy.load(Ordering::SeqCst), gen2);
            assert_eq!(
                classify_completion(gen1, gen2, busy.load(Ordering::SeqCst)),
                CompletionAction::StaleKeepDisabled
            );
            drop(guard);
            assert_eq!(busy.load(Ordering::SeqCst), gen2);

            // RAII drop of owner guard2 releases busy slot cleanly.
            let _guard2 = BusyGenGuard::new(&busy, gen2);
        }
        assert!(!is_busy(&busy));
    }
}
