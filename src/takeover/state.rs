use crate::adb::DeviceController;
use crate::display::{EdgeSide, SeamSegment};
use crate::keymap::{KeyMap, MOD_ALT, MOD_CTRL, MOD_SHIFT, MOD_WIN};
use crate::scrcpy_proto::ScrcpyControlClient;
use std::sync::atomic::{
    AtomicBool, AtomicI32, AtomicIsize, AtomicU16, AtomicU32, AtomicU64, AtomicU8, AtomicUsize,
    Ordering,
};
use std::sync::{Arc, Mutex};
use windows_sys::Win32::Foundation::RECT;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::WindowsAndMessaging::WM_APP;

pub const WM_CONTROL_READY: u32 = WM_APP + 10;
pub const WM_CONTROL_EXITED: u32 = WM_APP + 11;
pub const WM_DP_RETURNED: u32 = WM_APP + 12;
pub const WM_TRIGGER_RETURN_DP: u32 = WM_APP + 14;
pub const WM_TRIGGER_TOGGLE_FOCUS: u32 = WM_APP + 15;
pub const WM_EDGE_ENTER_TV: u32 = WM_APP + 16;
pub const WM_TV_CLIPBOARD: u32 = WM_APP + 17;
pub const WM_TV_EDGE_EXIT: u32 = WM_APP + 18;
pub const WM_RECOVERY_FAILED: u32 = WM_APP + 19;
pub const WM_TV_IP_UPDATED: u32 = WM_APP + 20;
pub const WM_DIAG_SNAPSHOT: u32 = WM_APP + 21;
pub const WM_EDGE_SENSOR_EXITED: u32 = WM_APP + 22;
pub const WM_IDLE_DRAIN_DONE: u32 = WM_APP + 23;

// Physical modifier bitmask tracked inside WH_KEYBOARD_LL (needed because swallowing
// modifier keys in a low-level hook prevents Windows from updating GetAsyncKeyState!)
pub(super) const HMOD_LSHIFT: u16 = 1 << 0;
pub(super) const HMOD_RSHIFT: u16 = 1 << 1;
pub(super) const HMOD_LCTRL: u16 = 1 << 2;
pub(super) const HMOD_RCTRL: u16 = 1 << 3;
pub(super) const HMOD_LALT: u16 = 1 << 4;
pub(super) const HMOD_RALT: u16 = 1 << 5;
pub(super) const HMOD_LWIN: u16 = 1 << 6;
pub(super) const HMOD_RWIN: u16 = 1 << 7;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum TakeoverMode {
    Idle = 0,
    TvLocked = 1,
    TvFocused = 2,
    TvStandby = 3,
}

impl TakeoverMode {
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => TakeoverMode::TvLocked,
            2 => TakeoverMode::TvFocused,
            3 => TakeoverMode::TvStandby,
            _ => TakeoverMode::Idle,
        }
    }

    pub fn is_tv_capturing(self) -> bool {
        matches!(self, TakeoverMode::TvLocked | TakeoverMode::TvFocused)
    }

    pub fn is_session_active(self) -> bool {
        self != TakeoverMode::Idle
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum TvStripSide {
    None = 0,
    Left = 1,
    Right = 2,
    Top = 3,
    Bottom = 4,
}

impl TvStripSide {
    pub(super) fn from_u8(v: u8) -> Self {
        match v {
            1 => TvStripSide::Left,
            2 => TvStripSide::Right,
            3 => TvStripSide::Top,
            4 => TvStripSide::Bottom,
            _ => TvStripSide::None,
        }
    }

    pub(super) fn as_cmd(self) -> &'static str {
        match self {
            TvStripSide::Left => "LEFT",
            TvStripSide::Right => "RIGHT",
            TvStripSide::Top => "TOP",
            TvStripSide::Bottom => "BOTTOM",
            TvStripSide::None => "HIDE",
        }
    }

    pub(super) fn outward_delta(self, dx: i32, dy: i32) -> i32 {
        match self {
            TvStripSide::Right => dx,
            TvStripSide::Left => -dx,
            TvStripSide::Bottom => dy,
            TvStripSide::Top => -dy,
            TvStripSide::None => 0,
        }
    }
}

pub(super) static MODE_ATOMIC: AtomicU8 = AtomicU8::new(TakeoverMode::Idle as u8);
pub(super) static LID_OPEN_ATOMIC: AtomicBool = AtomicBool::new(true);
// 0 = idle; non-zero = active recovery generation (prevents stale cancelled workers from clearing newer recovery state)
pub(super) static RECOVERING_GEN: AtomicU32 = AtomicU32::new(0);
pub(super) static EDGE_SWITCH_ATOMIC: AtomicBool = AtomicBool::new(true);
pub(super) static BLOCK_EDGE_ON_FULLSCREEN: AtomicBool = AtomicBool::new(false);
pub(super) static EDGE_RES_PC: AtomicI32 = AtomicI32::new(120);
pub(super) static EDGE_RES_TV: AtomicI32 = AtomicI32::new(180);
pub(super) static LAST_WHEEL_MS: AtomicU32 = AtomicU32::new(0);
pub(super) static KEY_HOOK: AtomicIsize = AtomicIsize::new(0);
pub(super) static MOUSE_HOOK: AtomicIsize = AtomicIsize::new(0);
pub(super) static IDLE_DRAIN_STARTED_MS: AtomicU32 = AtomicU32::new(0);
pub(super) static IDLE_DRAIN_LAST_MS: AtomicU32 = AtomicU32::new(0);
pub(super) static HOST_HWND_GLOBAL: AtomicUsize = AtomicUsize::new(0);
pub(super) static GLOBAL_DEV: Mutex<Option<Arc<DeviceController>>> = Mutex::new(None);
pub(super) static GLOBAL_CLIENT: Mutex<Option<Arc<ScrcpyControlClient>>> = Mutex::new(None);
pub(super) static ACTIVE_KEYMAP: Mutex<Option<KeyMap>> = Mutex::new(None);

// Phase 2 TV-side 3px hover sensor state (lock-free hot path in handle_raw_input!)
pub(super) const TV_ENTER_GRACE_MS: u32 = 300;
pub(super) const PUSH_DECAY_MS: u32 = 260;

pub(super) static TV_STRIP_SIDE: AtomicU8 = AtomicU8::new(TvStripSide::None as u8);
pub(super) static TV_EDGE_ACTIVE: AtomicBool = AtomicBool::new(false);
pub(super) static TV_EDGE_RATIO: AtomicU32 = AtomicU32::new(5000);
pub(super) static TV_EDGE_SEQ: AtomicU32 = AtomicU32::new(0);
pub(super) static TV_SCREEN_W: AtomicI32 = AtomicI32::new(1920);
pub(super) static TV_SCREEN_H: AtomicI32 = AtomicI32::new(1080);
pub(super) static TV_EDGE_PUSH_ACCUM: AtomicI32 = AtomicI32::new(0);
pub(super) static TV_EDGE_PUSH_LAST_MS: AtomicU32 = AtomicU32::new(0);
pub(super) static TV_ENTER_GRACE_UNTIL: AtomicU32 = AtomicU32::new(0);
pub(super) static TV_LBUTTON_DOWN: AtomicBool = AtomicBool::new(false);

// PC-side elastic pressure barrier state (resets after 260ms pause)
pub(super) static PC_EDGE_PUSH_ACCUM: AtomicI32 = AtomicI32::new(0);
pub(super) static PC_EDGE_PUSH_LAST_MS: AtomicU32 = AtomicU32::new(0);

// PC -> TV velocity-primed single-frame burst alignment (exact linear Android VelocityControl)
pub(super) static TV_ALIGNING: AtomicBool = AtomicBool::new(false);
pub(super) static TV_ALIGN_GEN: AtomicU32 = AtomicU32::new(0);
pub(super) static ALIGN_USER_DX: AtomicI32 = AtomicI32::new(0);
pub(super) static ALIGN_USER_DY: AtomicI32 = AtomicI32::new(0);
pub(super) static TV_LAST_EXITED_BY_EDGE: AtomicBool = AtomicBool::new(false);
// Primed pointer acceleration x100 (measured 300 = 3.000x on Redmi G Pro 27U Android 14; auto-calibrates on other TVs)
pub(super) static TV_PRIMED_ACCEL_X100: AtomicI32 = AtomicI32::new(300);

pub(super) const MAX_EDGE_SEAM_SEGMENTS: usize = 8;

#[derive(Clone, Copy)]
pub(super) struct EdgeRuntimeCfg {
    pub(super) side: EdgeSide,
    pub(super) seam: i32,
    pub(super) seam_span: (i32, i32),
    pub(super) seam_segments: [SeamSegment; MAX_EDGE_SEAM_SEGMENTS],
    pub(super) seam_seg_len: usize,
    pub(super) is_ghost: bool,
    pub(super) tv_ghost_rect: Option<RECT>,
}

impl EdgeRuntimeCfg {
    pub(super) fn segments(&self) -> &[SeamSegment] {
        &self.seam_segments[..self.seam_seg_len]
    }
}

pub(super) static EDGE_CFG: Mutex<Option<EdgeRuntimeCfg>> = Mutex::new(None);
pub(super) static EDGE_DWELL_ACTIVE: AtomicBool = AtomicBool::new(false);
// Tracks physical modifiers pressed while WH_KEYBOARD_LL swallows keys (prevents stuck/missed Ctrl+Alt/Shift!)
pub(super) static HELD_MODS: AtomicU16 = AtomicU16::new(0);

// 256-bit lock-free bitset tracking hotkey-swallowed VKs so KEYUP is cleanly swallowed
static SWALLOWED_VKS: [AtomicU64; 4] = [
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
];

pub fn current_mode() -> TakeoverMode {
    TakeoverMode::from_u8(MODE_ATOMIC.load(Ordering::Acquire))
}

pub fn is_lid_open() -> bool {
    LID_OPEN_ATOMIC.load(Ordering::Acquire)
}

pub fn is_recovering() -> bool {
    RECOVERING_GEN.load(Ordering::Acquire) != 0
}

pub(super) fn set_recovering_gen(gen: u32) {
    RECOVERING_GEN.store(gen, Ordering::Release);
}

pub(super) fn clear_recovering_all() {
    RECOVERING_GEN.store(0, Ordering::Release);
}

pub(super) fn clear_recovering_if_gen(gen: u32) -> bool {
    gen != 0
        && RECOVERING_GEN
            .compare_exchange(gen, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
}

pub fn is_channel_running() -> bool {
    GLOBAL_CLIENT
        .try_lock()
        .ok()
        .and_then(|g| g.as_ref().map(|c| c.is_alive()))
        .unwrap_or(false)
}

pub fn set_block_edge_on_fullscreen(enabled: bool) {
    BLOCK_EDGE_ON_FULLSCREEN.store(enabled, Ordering::Relaxed);
}

pub(super) fn tv_strip_for_pc_edge(pc_side: EdgeSide) -> TvStripSide {
    // TV strip lies on the OPPOSITE border of the TV screen facing back toward the PC monitor
    match pc_side {
        EdgeSide::Left => TvStripSide::Right,
        EdgeSide::Right => TvStripSide::Left,
        EdgeSide::Top => TvStripSide::Bottom,
        EdgeSide::Bottom => TvStripSide::Top,
    }
}

pub(super) fn vk_to_hmod(vk: u16) -> u16 {
    match vk {
        VK_LSHIFT | VK_SHIFT => HMOD_LSHIFT,
        VK_RSHIFT => HMOD_RSHIFT,
        VK_LCONTROL | VK_CONTROL => HMOD_LCTRL,
        VK_RCONTROL => HMOD_RCTRL,
        VK_LMENU | VK_MENU => HMOD_LALT,
        VK_RMENU => HMOD_RALT,
        VK_LWIN => HMOD_LWIN,
        VK_RWIN => HMOD_RWIN,
        _ => 0,
    }
}

pub(super) fn mod_mask_from_held(held: u16) -> u8 {
    let mut m = 0u8;
    if (held & (HMOD_LCTRL | HMOD_RCTRL)) != 0 {
        m |= MOD_CTRL;
    }
    if (held & (HMOD_LALT | HMOD_RALT)) != 0 {
        m |= MOD_ALT;
    }
    if (held & (HMOD_LSHIFT | HMOD_RSHIFT)) != 0 {
        m |= MOD_SHIFT;
    }
    if (held & (HMOD_LWIN | HMOD_RWIN)) != 0 {
        m |= MOD_WIN;
    }
    m
}

pub(super) fn swallowed_is_set(vk: u16) -> bool {
    if vk >= 256 {
        return false;
    }
    let idx = (vk as usize) >> 6;
    let mask = 1u64 << (vk & 63);
    (SWALLOWED_VKS[idx].load(Ordering::Relaxed) & mask) != 0
}

pub(super) fn swallowed_test_and_set(vk: u16) -> bool {
    if vk >= 256 {
        return false;
    }
    let idx = (vk as usize) >> 6;
    let mask = 1u64 << (vk & 63);
    (SWALLOWED_VKS[idx].fetch_or(mask, Ordering::Relaxed) & mask) != 0
}

pub(super) fn swallowed_clear(vk: u16) -> bool {
    if vk >= 256 {
        return false;
    }
    let idx = (vk as usize) >> 6;
    let mask = 1u64 << (vk & 63);
    (SWALLOWED_VKS[idx].fetch_and(!mask, Ordering::Relaxed) & mask) != 0
}

pub(super) fn swallowed_any_set() -> bool {
    SWALLOWED_VKS
        .iter()
        .any(|slot| slot.load(Ordering::Relaxed) != 0)
}

pub(super) fn swallowed_reset_all() {
    for slot in &SWALLOWED_VKS {
        slot.store(0, Ordering::Relaxed);
    }
}

pub(super) fn get_tick_count() -> u32 {
    unsafe { GetTickCount() }
}

#[link(name = "kernel32")]
extern "system" {
    fn GetTickCount() -> u32;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn takeover_mode_transitions_and_flags() {
        assert_eq!(TakeoverMode::from_u8(0), TakeoverMode::Idle);
        assert_eq!(TakeoverMode::from_u8(1), TakeoverMode::TvLocked);
        assert_eq!(TakeoverMode::from_u8(2), TakeoverMode::TvFocused);
        assert_eq!(TakeoverMode::from_u8(3), TakeoverMode::TvStandby);
        assert_eq!(TakeoverMode::from_u8(99), TakeoverMode::Idle);

        assert!(!TakeoverMode::Idle.is_session_active());
        assert!(!TakeoverMode::Idle.is_tv_capturing());
        assert!(TakeoverMode::TvLocked.is_tv_capturing());
        assert!(TakeoverMode::TvFocused.is_tv_capturing());
        assert!(TakeoverMode::TvStandby.is_session_active());
        assert!(!TakeoverMode::TvStandby.is_tv_capturing());
    }

    #[test]
    fn tv_strip_side_is_opposite_of_pc_edge() {
        assert_eq!(tv_strip_for_pc_edge(EdgeSide::Left), TvStripSide::Right);
        assert_eq!(tv_strip_for_pc_edge(EdgeSide::Right), TvStripSide::Left);
        assert_eq!(tv_strip_for_pc_edge(EdgeSide::Top), TvStripSide::Bottom);
        assert_eq!(tv_strip_for_pc_edge(EdgeSide::Bottom), TvStripSide::Top);
        assert_eq!(TvStripSide::Right.as_cmd(), "RIGHT");
        assert_eq!(TvStripSide::None.as_cmd(), "HIDE");
        assert_eq!(TvStripSide::Right.outward_delta(5, 10), 5);
        assert_eq!(TvStripSide::Left.outward_delta(-5, 10), 5);
        assert_eq!(TvStripSide::Top.outward_delta(10, -7), 7);
        assert_eq!(TvStripSide::Bottom.outward_delta(10, 7), 7);
    }

    #[test]
    fn held_mod_mask_includes_win_so_win_chords_never_hijack_bindings() {
        assert_eq!(mod_mask_from_held(HMOD_LCTRL | HMOD_LALT), MOD_CTRL | MOD_ALT);
        assert_eq!(
            mod_mask_from_held(HMOD_LWIN | HMOD_LSHIFT),
            MOD_WIN | MOD_SHIFT
        );
        assert_eq!(mod_mask_from_held(HMOD_RWIN), MOD_WIN);
    }

    #[test]
    fn swallowed_vk_bitset_operations() {
        swallowed_reset_all();
        assert!(!swallowed_is_set(0x53));
        assert!(!swallowed_test_and_set(0x53));
        assert!(swallowed_is_set(0x53));
        assert!(swallowed_any_set());
        assert!(swallowed_test_and_set(0x53));
        assert!(swallowed_clear(0x53));
        assert!(!swallowed_is_set(0x53));
        assert!(!swallowed_any_set());
        assert!(!swallowed_clear(0x53));
        assert!(!swallowed_is_set(300));
    }
}
