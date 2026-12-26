use crate::config::{from_wide, is_autostart_enabled, to_wide, AppConfig, PcSource};
use crate::gdi::{apply_dark_combobox_theme, apply_dark_control_theme, DpiControl};
use std::ptr;
use std::sync::{Arc, Mutex};
use windows_sys::Win32::Foundation::{HMODULE, HWND, LPARAM, WPARAM};
use windows_sys::Win32::Graphics::Gdi::HFONT;
use windows_sys::Win32::UI::Controls::{BST_CHECKED, BST_UNCHECKED};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

pub(super) const SETTINGS_FONT_DIP: f32 = 14.5;
pub(super) const DIALOG_WIDTH_DIP: f32 = 468.0;
pub(super) const DIALOG_HEIGHT_DIP: f32 = 576.0;

pub(super) const ID_EDIT_ADDR: i32 = 201;
pub(super) const ID_BTN_TEST: i32 = 202;
pub(super) const ID_LBL_STATUS: i32 = 203;
pub(super) const ID_CHK_TAKEOVER: i32 = 204;
pub(super) const ID_BTN_SCAN: i32 = 205;
pub(super) const ID_CHK_AUTOSTART: i32 = 206;
pub(super) const ID_BTN_SAVE: i32 = 207;
pub(super) const ID_BTN_CANCEL: i32 = 208;
pub(super) const ID_BTN_KEYMAP: i32 = 209;
pub(super) const ID_LBL_GUIDE: i32 = 210;
pub(super) const ID_BTN_OPEN_LOG: i32 = 211;
pub(super) const ID_BTN_UPDATE: i32 = 212;
pub(super) const ID_LBL_CHK_TAKEOVER: i32 = 214;
pub(super) const ID_LBL_CHK_AUTOSTART: i32 = 216;
pub(super) const ID_CHK_EDGE: i32 = 220;
pub(super) const ID_CHK_CLIP: i32 = 221;
pub(super) const ID_CHK_AUTO_INT: i32 = 222;
pub(super) const ID_CHK_DEBUG_LOG: i32 = 223;
pub(super) const ID_LBL_CHK_EDGE: i32 = 230;
pub(super) const ID_LBL_CHK_CLIP: i32 = 231;
pub(super) const ID_LBL_CHK_AUTO_INT: i32 = 232;
pub(super) const ID_LBL_CHK_DEBUG_LOG: i32 = 233;
pub(super) const ID_EDIT_RES_PC: i32 = 240;
pub(super) const ID_EDIT_RES_TV: i32 = 241;
pub(super) const ID_CMB_PC_SOURCE: i32 = 242;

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

pub(super) struct InitialFormValues {
    pub addr: String,
    pub auto_takeover: bool,
    pub edge_switch: bool,
    pub res_pc: i32,
    pub res_tv: i32,
    pub pc_source: PcSource,
    pub clipboard_sync: bool,
    pub auto_internal: bool,
    pub debug_log: bool,
    pub guide: String,
}

impl InitialFormValues {
    pub(super) fn from_config(cfg: &Arc<Mutex<AppConfig>>) -> Self {
        cfg.lock()
            .map(|c| Self {
                addr: c.tv_address.clone(),
                auto_takeover: c.auto_takeover_on_tv,
                edge_switch: c.edge_switch,
                res_pc: c.edge_resistance_pc,
                res_tv: c.edge_resistance_tv,
                pc_source: c.pc_source,
                clipboard_sync: c.clipboard_sync,
                auto_internal: c.auto_internal_on_tv,
                debug_log: c.debug_log,
                guide: c.keymap.summary_text(),
            })
            .unwrap_or_else(|_| Self {
                addr: "192.168.1.200:5555".to_string(),
                auto_takeover: true,
                edge_switch: true,
                res_pc: 120,
                res_tv: 180,
                pc_source: PcSource::Auto,
                clipboard_sync: true,
                auto_internal: false,
                debug_log: true,
                guide: crate::keymap::KeyMap::default().summary_text(),
            })
    }
}

pub(super) unsafe fn populate_controls(
    hwnd: HWND,
    hinst: HMODULE,
    font: HFONT,
    dark: bool,
    scale: f32,
    init: &InitialFormValues,
) -> Vec<DpiControl> {
    let sc = |v: f32| (v * scale).round() as i32;
    let cw_dip = DIALOG_WIDTH_DIP;
    let ch_dip = DIALOG_HEIGHT_DIP;
    let pad_dip = 20.0f32;
    let inner_dip = cw_dip - pad_dip * 2.0;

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
            apply_dark_control_theme(hw, dark);
        } else if cls == "COMBOBOX" {
            apply_dark_combobox_theme(hw, dark);
        }
        controls.push(DpiControl { hwnd: hw, x, y, w, h });
        hw
    };

    make_ctrl("STATIC", "电视无线 ADB 地址 (IP:端口)：", 0, 0, pad_dip, 16.0, inner_dip, 20.0, 0);
    make_ctrl("EDIT", &init.addr, WS_EX_CLIENTEDGE, ES_AUTOHSCROLL | WS_TABSTOP, pad_dip, 42.0, inner_dip - 174.0, 28.0, ID_EDIT_ADDR);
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
    make_ctrl("EDIT", &init.res_pc.to_string(), WS_EX_CLIENTEDGE, ES_AUTOHSCROLL | WS_TABSTOP, pad_dip + 100.0, res_y, 68.0, 25.0, ID_EDIT_RES_PC);
    make_ctrl("STATIC", "电视 → 电脑：", 0, 0, pad_dip + 196.0, res_y + 3.0, 98.0, 22.0, 0);
    make_ctrl("EDIT", &init.res_tv.to_string(), WS_EX_CLIENTEDGE, ES_AUTOHSCROLL | WS_TABSTOP, pad_dip + 296.0, res_y, 68.0, 25.0, ID_EDIT_RES_TV);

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
    for (_, label) in PcSource::ALL_COMBO {
        let item_w = to_wide(label);
        SendMessageW(cmb_src, CB_ADDSTRING, 0, item_w.as_ptr() as LPARAM);
    }
    SendMessageW(cmb_src, CB_SETCURSEL, init.pc_source.combo_index() as WPARAM, 0);

    for (chk, checked) in [
        (chk_to, init.auto_takeover),
        (chk_edge, init.edge_switch),
        (chk_clip, init.clipboard_sync),
        (chk_int, init.auto_internal),
        (chk_as, is_autostart_enabled()),
        (chk_dbg, init.debug_log),
    ] {
        SendMessageW(
            chk,
            BM_SETCHECK,
            if checked { BST_CHECKED } else { BST_UNCHECKED } as WPARAM,
            0,
        );
    }

    make_ctrl("STATIC", &init.guide, 0, WS_BORDER, pad_dip, 366.0, inner_dip, 146.0, ID_LBL_GUIDE);

    let btn_y = ch_dip - 46.0;
    make_ctrl("BUTTON", "自定义快捷键...", 0, WS_TABSTOP, pad_dip, btn_y, 114.0, 32.0, ID_BTN_KEYMAP);
    make_ctrl("BUTTON", "打开日志", 0, WS_TABSTOP, pad_dip + 120.0, btn_y, 70.0, 32.0, ID_BTN_OPEN_LOG);
    make_ctrl("BUTTON", "检查更新", 0, WS_TABSTOP, pad_dip + 196.0, btn_y, 70.0, 32.0, ID_BTN_UPDATE);
    make_ctrl("BUTTON", "保存", 0, BS_DEFPUSHBUTTON | WS_TABSTOP, cw_dip - pad_dip - 142.0, btn_y, 68.0, 32.0, ID_BTN_SAVE);
    make_ctrl("BUTTON", "取消", 0, WS_TABSTOP, cw_dip - pad_dip - 68.0, btn_y, 68.0, 32.0, ID_BTN_CANCEL);

    controls
}

pub(super) fn checkbox_id_for_label(label_id: i32) -> Option<i32> {
    match label_id {
        ID_LBL_CHK_TAKEOVER => Some(ID_CHK_TAKEOVER),
        ID_LBL_CHK_AUTOSTART => Some(ID_CHK_AUTOSTART),
        ID_LBL_CHK_EDGE => Some(ID_CHK_EDGE),
        ID_LBL_CHK_CLIP => Some(ID_CHK_CLIP),
        ID_LBL_CHK_AUTO_INT => Some(ID_CHK_AUTO_INT),
        ID_LBL_CHK_DEBUG_LOG => Some(ID_CHK_DEBUG_LOG),
        _ => None,
    }
}

pub(super) fn parse_save_inputs(
    raw_addr: &str,
    raw_res_pc: &str,
    raw_res_tv: &str,
) -> Result<(String, i32, i32), &'static str> {
    let addr = AppConfig::normalize_address(raw_addr);
    if addr.is_empty() {
        return Err("请输入有效的电视无线 ADB 地址");
    }
    let Some(res_pc) = raw_res_pc
        .trim()
        .parse::<i32>()
        .ok()
        .filter(|v| (0..=300).contains(v))
    else {
        return Err("电脑撞边推力需填写 0~300 的整数");
    };
    let Some(res_tv) = raw_res_tv
        .trim()
        .parse::<i32>()
        .ok()
        .filter(|v| (0..=300).contains(v))
    else {
        return Err("电视滑回推力需填写 0~300 的整数");
    };
    Ok((addr, res_pc, res_tv))
}

pub(super) fn format_scan_status(best: Option<(&str, &str)>, total: usize) -> String {
    let Some((addr, label)) = best else {
        return "未发现局域网 5555 无线 ADB 设备，请确认同网段".to_string();
    };
    if total == 1 {
        format!("已发现: {} ({})，点保存生效", addr, label)
    } else {
        format!("发现 {} 台，已填入 {} ({})", total, addr, label)
    }
}

pub(super) unsafe fn get_edit_text(hwnd: HWND, id: i32) -> String {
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

pub(super) unsafe fn set_status_text(hwnd: HWND, text: &str) {
    let lbl = GetDlgItem(hwnd, ID_LBL_STATUS);
    if !lbl.is_null() {
        SetWindowTextW(lbl, to_wide(text).as_ptr());
    }
}

pub(super) unsafe fn set_control_enabled(hwnd: HWND, id: i32, enabled: bool) {
    let ctrl = GetDlgItem(hwnd, id);
    if !ctrl.is_null() {
        EnableWindow(ctrl, if enabled { 1 } else { 0 });
    }
}

pub(super) unsafe fn is_checked(hwnd: HWND, id: i32) -> bool {
    let ctrl = GetDlgItem(hwnd, id);
    !ctrl.is_null() && SendMessageW(ctrl, BM_GETCHECK, 0, 0) == BST_CHECKED as isize
}

pub(super) unsafe fn toggle_checkbox(hwnd: HWND, chk_id: i32) {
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
}

pub(super) unsafe fn combo_cur_sel(hwnd: HWND, id: i32) -> i32 {
    SendMessageW(GetDlgItem(hwnd, id), CB_GETCURSEL, 0, 0) as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkbox_label_mapping_and_save_input_validation_work() {
        assert_eq!(checkbox_id_for_label(ID_LBL_CHK_TAKEOVER), Some(ID_CHK_TAKEOVER));
        assert_eq!(checkbox_id_for_label(ID_LBL_CHK_AUTOSTART), Some(ID_CHK_AUTOSTART));
        assert_eq!(checkbox_id_for_label(ID_LBL_CHK_EDGE), Some(ID_CHK_EDGE));
        assert_eq!(checkbox_id_for_label(ID_LBL_CHK_CLIP), Some(ID_CHK_CLIP));
        assert_eq!(checkbox_id_for_label(ID_LBL_CHK_AUTO_INT), Some(ID_CHK_AUTO_INT));
        assert_eq!(checkbox_id_for_label(ID_LBL_CHK_DEBUG_LOG), Some(ID_CHK_DEBUG_LOG));
        assert_eq!(checkbox_id_for_label(ID_BTN_SAVE), None);
        assert_eq!(checkbox_id_for_label(0), None);

        assert_eq!(
            parse_save_inputs(" 192.168.1.50 ", " 0 ", "300"),
            Ok(("192.168.1.50:5555".to_string(), 0, 300))
        );
        assert_eq!(
            parse_save_inputs("[fe80::1]:5556", "120", "180"),
            Ok(("[fe80::1]:5556".to_string(), 120, 180))
        );
        assert_eq!(
            parse_save_inputs("[2001:db8::1]", "120", "180"),
            Ok(("[2001:db8::1]:5555".to_string(), 120, 180))
        );
        assert_eq!(
            parse_save_inputs("   ", "120", "180"),
            Err("请输入有效的电视无线 ADB 地址")
        );
        assert_eq!(
            parse_save_inputs("192.168.1.50:70000", "120", "180"),
            Err("请输入有效的电视无线 ADB 地址")
        );
        assert_eq!(
            parse_save_inputs("192.168.1.50:0", "120", "180"),
            Err("请输入有效的电视无线 ADB 地址")
        );
        assert_eq!(
            parse_save_inputs("192.168.1.50:abc", "120", "180"),
            Err("请输入有效的电视无线 ADB 地址")
        );
        assert_eq!(
            parse_save_inputs("192.168.1.50:5555", "-1", "180"),
            Err("电脑撞边推力需填写 0~300 的整数")
        );
        assert_eq!(
            parse_save_inputs("192.168.1.50:5555", "301", "180"),
            Err("电脑撞边推力需填写 0~300 的整数")
        );
        assert_eq!(
            parse_save_inputs("192.168.1.50:5555", "120", "abc"),
            Err("电视滑回推力需填写 0~300 的整数")
        );
        assert_eq!(
            parse_save_inputs("192.168.1.50:5555", "120", "301"),
            Err("电视滑回推力需填写 0~300 的整数")
        );
    }

    #[test]
    fn format_scan_status_handles_empty_single_and_multiple_devices() {
        assert_eq!(
            format_scan_status(None, 0),
            "未发现局域网 5555 无线 ADB 设备，请确认同网段"
        );
        assert_eq!(
            format_scan_status(Some(("192.168.1.88:5555", "MiTV-MFFU1")), 1),
            "已发现: 192.168.1.88:5555 (MiTV-MFFU1)，点保存生效"
        );
        assert_eq!(
            format_scan_status(Some(("192.168.1.88:5555", "MiTV-MFFU1")), 2),
            "发现 2 台，已填入 192.168.1.88:5555 (MiTV-MFFU1)"
        );
    }
}
