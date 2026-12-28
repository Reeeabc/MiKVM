use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;

pub const MOD_CTRL: u8 = 1 << 0;
pub const MOD_ALT: u8 = 1 << 1;
pub const MOD_SHIFT: u8 = 1 << 2;
// Recorder only. Do not silently turn Win+F11 into F11.
pub const MOD_WIN: u8 = 1 << 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyChord {
    pub mods: u8,
    pub vk: u16,
}

impl KeyChord {
    pub const fn new(mods: u8, vk: u16) -> Self {
        Self { mods, vk }
    }

    /// Converts MiKVM's internal modifier bits into Win32 `RegisterHotKey` flags
    /// (`MOD_CONTROL` / `MOD_ALT` differ in bit order from `MOD_CTRL` / `MOD_ALT`).
    pub const fn win32_hotkey_modifiers(self) -> u32 {
        let mut flags = MOD_NOREPEAT;
        if (self.mods & MOD_CTRL) != 0 {
            flags |= MOD_CONTROL;
        }
        if (self.mods & MOD_ALT) != 0 {
            flags |= windows_sys::Win32::UI::Input::KeyboardAndMouse::MOD_ALT;
        }
        if (self.mods & MOD_SHIFT) != 0 {
            flags |= windows_sys::Win32::UI::Input::KeyboardAndMouse::MOD_SHIFT;
        }
        if (self.mods & MOD_WIN) != 0 {
            flags |= windows_sys::Win32::UI::Input::KeyboardAndMouse::MOD_WIN;
        }
        flags
    }

    pub fn format(self) -> String {
        let mut parts: Vec<String> = Vec::with_capacity(4);
        if (self.mods & MOD_CTRL) != 0 {
            parts.push("Ctrl".to_string());
        }
        if (self.mods & MOD_ALT) != 0 {
            parts.push("Alt".to_string());
        }
        if (self.mods & MOD_SHIFT) != 0 {
            parts.push("Shift".to_string());
        }
        if self.mods & MOD_WIN != 0 {
            parts.push("Win".to_string());
        }
        parts.push(vk_to_name(self.vk));
        parts.join("+")
    }

    pub fn parse(raw: &str) -> Option<Self> {
        let s = raw.trim();
        if s.is_empty() || s.eq_ignore_ascii_case("none") || s == "-" {
            return None;
        }
        let mut mods: u8 = 0;
        let mut vk: Option<u16> = None;
        for token in s.split('+') {
            let t = token.trim();
            if t.is_empty() {
                continue;
            }
            if t.eq_ignore_ascii_case("ctrl") || t.eq_ignore_ascii_case("control") {
                mods |= MOD_CTRL;
            } else if t.eq_ignore_ascii_case("alt") || t.eq_ignore_ascii_case("menu") {
                mods |= MOD_ALT;
            } else if t.eq_ignore_ascii_case("shift") {
                mods |= MOD_SHIFT;
            } else if t.eq_ignore_ascii_case("win") {
                mods |= MOD_WIN;
            } else {
                if vk.is_some() {
                    return None;
                }
                vk = Some(name_to_vk(t)?);
            }
        }
        let vk = vk?;
        let chord = KeyChord { mods, vk };
        if validate_chord(chord).is_ok() {
            Some(chord)
        } else {
            None
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum KeyAction {
    ReturnDp = 0,
    ToggleFocus = 1,
    Back = 2,
    Home = 3,
    Menu = 4,
    Voice = 5,
    VolUp = 6,
    VolDown = 7,
    Mute = 8,
    BrightnessUp = 9,
    BrightnessDown = 10,
    Power = 11,
}

pub const ACTION_COUNT: usize = 12;

pub const ALL_ACTIONS: [KeyAction; ACTION_COUNT] = [
    KeyAction::ReturnDp,
    KeyAction::ToggleFocus,
    KeyAction::Back,
    KeyAction::Home,
    KeyAction::Menu,
    KeyAction::Voice,
    KeyAction::VolUp,
    KeyAction::VolDown,
    KeyAction::Mute,
    KeyAction::BrightnessUp,
    KeyAction::BrightnessDown,
    KeyAction::Power,
];

impl KeyAction {
    pub const fn index(self) -> usize {
        self as usize
    }

    pub const fn ini_key(self) -> &'static str {
        match self {
            KeyAction::ReturnDp => "Key.ReturnDp",
            KeyAction::ToggleFocus => "Key.ToggleFocus",
            KeyAction::Back => "Key.Back",
            KeyAction::Home => "Key.Home",
            KeyAction::Menu => "Key.Menu",
            KeyAction::Voice => "Key.Voice",
            KeyAction::VolUp => "Key.VolUp",
            KeyAction::VolDown => "Key.VolDown",
            KeyAction::Mute => "Key.Mute",
            KeyAction::BrightnessUp => "Key.BrightnessUp",
            KeyAction::BrightnessDown => "Key.BrightnessDown",
            KeyAction::Power => "Key.Power",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            KeyAction::ReturnDp => "切换信号源 (电脑↔电视)",
            KeyAction::ToggleFocus => "切换键鼠焦点 (PC↔电视)",
            KeyAction::Back => "返回 (Back)",
            KeyAction::Home => "主页 (Home)",
            KeyAction::Menu => "菜单 (≡)",
            KeyAction::Voice => "语音助手 (小爱)",
            KeyAction::VolUp => "音量 + (支持连发)",
            KeyAction::VolDown => "音量 - (支持连发)",
            KeyAction::Mute => "静音",
            KeyAction::BrightnessUp => "亮度 + (支持连发)",
            KeyAction::BrightnessDown => "亮度 - (支持连发)",
            KeyAction::Power => "待机息屏",
        }
    }

    pub const fn is_repeatable(self) -> bool {
        matches!(
            self,
            KeyAction::VolUp
                | KeyAction::VolDown
                | KeyAction::BrightnessUp
                | KeyAction::BrightnessDown
        )
    }

    pub const fn is_required(self) -> bool {
        matches!(self, KeyAction::ReturnDp)
    }

    pub const fn is_standby_global(self) -> bool {
        matches!(self, KeyAction::ReturnDp | KeyAction::ToggleFocus)
    }

    /// Active even in `Idle` on the PC desktop via Win32 `RegisterHotKey`.
    pub const fn is_idle_global(self) -> bool {
        matches!(self, KeyAction::ReturnDp)
    }

    pub const fn android_keycode(self) -> Option<i32> {
        match self {
            KeyAction::Back => Some(4),
            KeyAction::Home => Some(3),
            KeyAction::Menu => Some(82),
            KeyAction::VolUp => Some(24),
            KeyAction::VolDown => Some(25),
            KeyAction::Mute => Some(164),
            KeyAction::Power => Some(26),
            KeyAction::ReturnDp
            | KeyAction::ToggleFocus
            | KeyAction::Voice
            | KeyAction::BrightnessUp
            | KeyAction::BrightnessDown => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyMap {
    bindings: [Option<KeyChord>; ACTION_COUNT],
}

impl Default for KeyMap {
    fn default() -> Self {
        Self::preset_1()
    }
}

impl KeyMap {
    pub fn preset_1() -> Self {
        let mut b = [None; ACTION_COUNT];
        b[KeyAction::ReturnDp.index()] = Some(KeyChord::new(MOD_CTRL | MOD_ALT, b'D' as u16));
        b[KeyAction::ToggleFocus.index()] = Some(KeyChord::new(MOD_CTRL | MOD_ALT, b'S' as u16));
        b[KeyAction::Back.index()] = Some(KeyChord::new(0, VK_ESCAPE));
        b[KeyAction::Home.index()] = Some(KeyChord::new(0, VK_HOME));
        b[KeyAction::Menu.index()] = Some(KeyChord::new(0, VK_F12));
        b[KeyAction::Voice.index()] = Some(KeyChord::new(0, VK_F11));
        b[KeyAction::VolUp.index()] = Some(KeyChord::new(0, VK_PRIOR));
        b[KeyAction::VolDown.index()] = Some(KeyChord::new(0, VK_NEXT));
        b[KeyAction::Mute.index()] = Some(KeyChord::new(MOD_CTRL | MOD_ALT, b'M' as u16));
        b[KeyAction::BrightnessUp.index()] = Some(KeyChord::new(MOD_CTRL | MOD_ALT, VK_UP));
        b[KeyAction::BrightnessDown.index()] = Some(KeyChord::new(MOD_CTRL | MOD_ALT, VK_DOWN));
        b[KeyAction::Power.index()] = Some(KeyChord::new(MOD_CTRL | MOD_ALT, b'P' as u16));
        Self { bindings: b }
    }

    pub fn preset_2() -> Self {
        let mut b = [None; ACTION_COUNT];
        b[KeyAction::ReturnDp.index()] = Some(KeyChord::new(MOD_CTRL | MOD_ALT, b'D' as u16));
        b[KeyAction::ToggleFocus.index()] = Some(KeyChord::new(MOD_CTRL | MOD_ALT, b'S' as u16));
        b[KeyAction::Back.index()] = Some(KeyChord::new(0, VK_ESCAPE));
        b[KeyAction::Home.index()] = Some(KeyChord::new(MOD_ALT, b'H' as u16));
        b[KeyAction::Menu.index()] = Some(KeyChord::new(MOD_ALT, b'M' as u16));
        b[KeyAction::Voice.index()] = Some(KeyChord::new(MOD_ALT, b'V' as u16));
        b[KeyAction::VolUp.index()] = Some(KeyChord::new(MOD_ALT, VK_UP));
        b[KeyAction::VolDown.index()] = Some(KeyChord::new(MOD_ALT, VK_DOWN));
        b[KeyAction::Mute.index()] = Some(KeyChord::new(MOD_CTRL | MOD_ALT, b'M' as u16));
        b[KeyAction::BrightnessUp.index()] = Some(KeyChord::new(MOD_CTRL | MOD_ALT, VK_UP));
        b[KeyAction::BrightnessDown.index()] = Some(KeyChord::new(MOD_CTRL | MOD_ALT, VK_DOWN));
        b[KeyAction::Power.index()] = Some(KeyChord::new(MOD_CTRL | MOD_ALT, b'P' as u16));
        Self { bindings: b }
    }

    pub fn get(&self, action: KeyAction) -> Option<KeyChord> {
        self.bindings[action.index()]
    }

    pub fn set(&mut self, action: KeyAction, chord: Option<KeyChord>) {
        self.bindings[action.index()] = chord;
    }

    fn find_conflict(&self, exclude: KeyAction, chord: KeyChord) -> Option<KeyAction> {
        for act in ALL_ACTIONS {
            if act != exclude && self.bindings[act.index()] == Some(chord) {
                return Some(act);
            }
        }
        None
    }

    /// Operate on a detached draft. The confirmation dialog can re-enter Win32.
    pub fn record(
        &mut self, action: KeyAction, chord: KeyChord, confirm: impl FnOnce(&str) -> bool,
    ) -> String {
        let key = chord.format();
        if let Err(reason) = validate_chord(chord) {
            return format!("无法绑定 {key}，{reason}");
        }
        let conflict = self.find_conflict(action, chord);
        if conflict.is_some_and(KeyAction::is_required) {
            return format!("{key} 已用于切换信号源，请换一个键");
        }
        let mut hint = "";
        match shortcut_warning(action, chord) {
            Some(ShortcutWarning::Confirm(effect)) => {
                let scope = if action.is_idle_global() {
                    "电脑和电视下"
                } else if action.is_standby_global() {
                    "电视待命或接管时"
                } else {
                    "接管电视时"
                };
                let prompt = format!("{key} 通常用于{effect}。{scope}，MiKVM 可能拦截这个快捷键。\n\n仍要用于「{}」吗？", action.label());
                if !confirm(&prompt) {
                    return "已取消，原快捷键保持不变".into();
                }
            }
            Some(ShortcutWarning::Hint(text)) => hint = text,
            None => {}
        }
        let mut msg = format!("已绑定 {key}");
        if let Some(other) = conflict {
            self.set(other, None);
            msg.push_str(&format!("，已清除「{}」的原绑定", other.label()));
        }
        self.set(action, Some(chord));
        if !hint.is_empty() {
            msg.push_str("\r\n");
            msg.push_str(hint);
        }
        msg
    }

    pub fn deduplicate_loaded(&mut self, explicit: &[bool; ACTION_COUNT]) {
        let mut claimed: Vec<KeyChord> = Vec::with_capacity(ACTION_COUNT);
        // Priority 1: required action (`ReturnDp`) always keeps its binding.
        for act in ALL_ACTIONS {
            if act.is_required() {
                if let Some(chord) = self.bindings[act.index()] {
                    claimed.push(chord);
                }
            }
        }
        // Priority 2: user-explicitly configured non-required actions win over defaults.
        for act in ALL_ACTIONS {
            if act.is_required() || !explicit[act.index()] {
                continue;
            }
            if let Some(chord) = self.bindings[act.index()] {
                if claimed.contains(&chord) {
                    diag_log!(
                        "CFG",
                        "clearing duplicate explicit hotkey {}={} (already bound)",
                        act.ini_key(),
                        chord.format()
                    );
                    self.bindings[act.index()] = None;
                } else {
                    claimed.push(chord);
                }
            }
        }
        // Priority 3: default bindings yield to any explicit or required binding using the same chord.
        for act in ALL_ACTIONS {
            if act.is_required() || explicit[act.index()] {
                continue;
            }
            if let Some(chord) = self.bindings[act.index()] {
                if claimed.contains(&chord) {
                    diag_log!(
                        "CFG",
                        "clearing conflicting default hotkey {}={} (overridden by config)",
                        act.ini_key(),
                        chord.format()
                    );
                    self.bindings[act.index()] = None;
                } else {
                    claimed.push(chord);
                }
            }
        }
    }

    pub fn match_event(&self, mods: u8, vk: u16) -> Option<KeyAction> {
        let target = KeyChord { mods, vk };
        for act in ALL_ACTIONS {
            if self.bindings[act.index()] == Some(target) {
                return Some(act);
            }
        }
        None
    }

    pub fn format_action(&self, action: KeyAction) -> String {
        match self.get(action) {
            Some(c) => c.format(),
            None => "未绑定".to_string(),
        }
    }

    pub fn return_dp_label(&self) -> String {
        self.get(KeyAction::ReturnDp)
            .map(|c| c.format())
            .unwrap_or_else(|| "Ctrl+Alt+D".to_string())
    }

    pub fn toggle_focus_label(&self) -> Option<String> {
        self.get(KeyAction::ToggleFocus).map(|c| c.format())
    }

    pub fn summary_text(&self) -> String {
        let f = |a: KeyAction| self.format_action(a);
        format!(
            "当前快捷键（切源随时全局生效，切焦点多屏待命可用，其余仅控电视）：\r\n\
             • 切源 (电脑↔电视) / 切焦点：{} / {}\r\n\
             • 返回 / 主页 / 菜单 / 语音：{} / {} / {} / {}\r\n\
             • 音量 + / - / 静音：{} / {} / {}\r\n\
             • 亮度 + / - / 息屏：{} / {} / {}",
            f(KeyAction::ReturnDp),
            f(KeyAction::ToggleFocus),
            f(KeyAction::Back),
            f(KeyAction::Home),
            f(KeyAction::Menu),
            f(KeyAction::Voice),
            f(KeyAction::VolUp),
            f(KeyAction::VolDown),
            f(KeyAction::Mute),
            f(KeyAction::BrightnessUp),
            f(KeyAction::BrightnessDown),
            f(KeyAction::Power),
        )
    }
}

/// Reads live Win32 modifier key state via `GetAsyncKeyState`.
/// Used ONLY in hotkey recording (`keymap_ui`) and `TvStandby` (where Windows handles modifiers
/// natively); active TV capture (`TvFocused`/`TvLocked`) tracks modifiers strictly via `HELD_MODS`.
pub unsafe fn query_win32_mod_mask() -> u8 {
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

pub fn is_modifier_vk(vk: u16) -> bool {
    matches!(
        vk,
        VK_CONTROL
            | VK_LCONTROL
            | VK_RCONTROL
            | VK_MENU
            | VK_LMENU
            | VK_RMENU
            | VK_SHIFT
            | VK_LSHIFT
            | VK_RSHIFT
            | VK_LWIN
            | VK_RWIN
    )
}

#[derive(Debug, PartialEq, Eq)]
enum ShortcutWarning {
    Confirm(&'static str),
    Hint(&'static str),
}

fn shortcut_warning(action: KeyAction, chord: KeyChord) -> Option<ShortcutWarning> {
    use ShortcutWarning::*;
    let KeyChord { mods, vk } = chord;
    let system = match vk {
        VK_ESCAPE if mods == (MOD_CTRL | MOD_SHIFT) => "打开任务管理器并触发 MiKVM 诊断",
        VK_TAB if mods == MOD_ALT || mods == (MOD_ALT | MOD_SHIFT) || mods == (MOD_CTRL | MOD_ALT) => "切换窗口",
        VK_ESCAPE if mods == MOD_ALT => "切换窗口",
        VK_F4 if mods == MOD_ALT => "关闭活动窗口",
        VK_SNAPSHOT if mods == 0 || mods == MOD_ALT => "截屏",
        _ => "",
    };
    if !system.is_empty() {
        return Some(Confirm(system));
    }
    // Ordinary remote actions never intercept PC input in standby or idle.
    if !action.is_standby_global() {
        return None;
    }
    if mods == 0 {
        return if action.is_idle_global() {
            Some(Confirm("日常单键操作"))
        } else {
            Some(Hint("电视待命时会拦截此单键，建议加 Ctrl 或 Alt。"))
        };
    }
    if mods != MOD_CTRL {
        return None;
    }
    let common_effect = match u8::try_from(vk).ok()? {
        b'W' => "关闭标签页",
        b'T' => "新建标签页",
        b'N' => "新建窗口",
        b'P' => "打印",
        b'R' => "刷新页面",
        b'C' | b'V' | b'X' | b'A' | b'Z' | b'S' | b'F' => "常用编辑快捷键",
        _ => return None,
    };
    if action.is_idle_global() {
        Some(Confirm(common_effect))
    } else {
        Some(Hint(match u8::try_from(vk).ok()? {
            b'W' => "电视待命时可能影响关闭标签页。",
            b'T' => "电视待命时可能影响新建标签页。",
            b'N' => "电视待命时可能影响新建窗口。",
            b'P' => "电视待命时可能影响打印。",
            b'R' => "电视待命时可能影响刷新页面。",
            _ => "电视待命时可能影响常用编辑快捷键。",
        }))
    }
}

fn validate_chord(chord: KeyChord) -> Result<(), &'static str> {
    if chord.vk == 0 || chord.vk >= 0xFF || (0x01..=0x06).contains(&chord.vk) {
        return Err("无效或不可按出的按键代码");
    }
    if chord.mods & MOD_WIN != 0 {
        return Err("暂不支持 Win 组合键");
    }
    if chord.mods == (MOD_CTRL | MOD_ALT) && chord.vk == VK_DELETE {
        return Err("这是 Windows 保留的安全组合键");
    }
    if is_modifier_vk(chord.vk) {
        return Err("不能只绑定修饰键，请配合其他按键");
    }
    let has_ctrl_or_alt = (chord.mods & (MOD_CTRL | MOD_ALT)) != 0;
    if !has_ctrl_or_alt {
        let is_typing_or_nav = (b'A' as u16..=b'Z' as u16).contains(&chord.vk)
            || (b'0' as u16..=b'9' as u16).contains(&chord.vk)
            || matches!(
                chord.vk,
                VK_SPACE
                    | VK_RETURN
                    | VK_BACK
                    | VK_TAB
                    | VK_LEFT
                    | VK_UP
                    | VK_RIGHT
                    | VK_DOWN
                    | VK_CAPITAL
                    | VK_OEM_1
                    | VK_OEM_PLUS
                    | VK_OEM_COMMA
                    | VK_OEM_MINUS
                    | VK_OEM_PERIOD
                    | VK_OEM_2
                    | VK_OEM_3
                    | VK_OEM_4
                    | VK_OEM_5
                    | VK_OEM_6
                    | VK_OEM_7
                    | VK_OEM_8
                    | VK_OEM_102
            );
        if is_typing_or_nav {
            return Err("普通输入键/方向键需配合 Ctrl 或 Alt，以免影响电视打字与导航");
        }
    }
    Ok(())
}

fn vk_to_name(vk: u16) -> String {
    if (b'A' as u16..=b'Z' as u16).contains(&vk) || (b'0' as u16..=b'9' as u16).contains(&vk) {
        return ((vk as u8) as char).to_string();
    }
    if (VK_F1..=VK_F24).contains(&vk) {
        return format!("F{}", vk - VK_F1 + 1);
    }
    if (VK_NUMPAD0..=VK_NUMPAD9).contains(&vk) {
        return format!("Num{}", vk - VK_NUMPAD0);
    }
    let s = match vk {
        VK_ESCAPE => "Esc",
        VK_HOME => "Home",
        VK_END => "End",
        VK_INSERT => "Insert",
        VK_DELETE => "Delete",
        VK_PRIOR => "PgUp",
        VK_NEXT => "PgDn",
        VK_UP => "Up",
        VK_DOWN => "Down",
        VK_LEFT => "Left",
        VK_RIGHT => "Right",
        VK_TAB => "Tab",
        VK_SPACE => "Space",
        VK_RETURN => "Enter",
        VK_BACK => "Backspace",
        VK_PAUSE => "Pause",
        VK_SNAPSHOT => "PrtSc",
        VK_SCROLL => "ScrollLock",
        VK_APPS => "Apps",
        VK_VOLUME_UP => "MediaVolUp",
        VK_VOLUME_DOWN => "MediaVolDown",
        VK_VOLUME_MUTE => "MediaMute",
        VK_MEDIA_PLAY_PAUSE => "MediaPlay",
        VK_MEDIA_NEXT_TRACK => "MediaNext",
        VK_MEDIA_PREV_TRACK => "MediaPrev",
        VK_OEM_MINUS => "-",
        VK_OEM_PLUS => "=",
        VK_OEM_4 => "[",
        VK_OEM_6 => "]",
        VK_OEM_5 => "\\",
        VK_OEM_1 => ";",
        VK_OEM_7 => "'",
        VK_OEM_COMMA => ",",
        VK_OEM_PERIOD => ".",
        VK_OEM_2 => "/",
        VK_OEM_3 => "`",
        _ => return format!("VK_0x{:02X}", vk),
    };
    s.to_string()
}

fn name_to_vk(name: &str) -> Option<u16> {
    let t = name.trim();
    if t.len() == 1 {
        let ch = t.as_bytes()[0].to_ascii_uppercase();
        if ch.is_ascii_uppercase() || ch.is_ascii_digit() {
            return Some(ch as u16);
        }
        return match ch as char {
            '-' => Some(VK_OEM_MINUS),
            '=' => Some(VK_OEM_PLUS),
            '[' => Some(VK_OEM_4),
            ']' => Some(VK_OEM_6),
            '\\' => Some(VK_OEM_5),
            ';' => Some(VK_OEM_1),
            '\'' => Some(VK_OEM_7),
            ',' => Some(VK_OEM_COMMA),
            '.' => Some(VK_OEM_PERIOD),
            '/' => Some(VK_OEM_2),
            '`' => Some(VK_OEM_3),
            _ => None,
        };
    }
    let up = t.to_ascii_uppercase();
    if let Some(rest) = up.strip_prefix('F') {
        if let Ok(n) = rest.parse::<u16>() {
            if (1..=24).contains(&n) {
                return Some(VK_F1 + n - 1);
            }
        }
    }
    if let Some(rest) = up.strip_prefix("NUM") {
        if let Ok(n) = rest.parse::<u16>() {
            if n <= 9 {
                return Some(VK_NUMPAD0 + n);
            }
        }
    }
    if let Some(hex) = up.strip_prefix("VK_0X") {
        if let Ok(v) = u16::from_str_radix(hex, 16) {
            if (0x07..=0xFE).contains(&v) {
                return Some(v);
            }
        }
        return None;
    }
    match up.as_str() {
        "ESC" | "ESCAPE" => Some(VK_ESCAPE),
        "HOME" => Some(VK_HOME),
        "END" => Some(VK_END),
        "INS" | "INSERT" => Some(VK_INSERT),
        "DEL" | "DELETE" => Some(VK_DELETE),
        "PGUP" | "PAGEUP" | "PRIOR" => Some(VK_PRIOR),
        "PGDN" | "PAGEDOWN" | "NEXT" => Some(VK_NEXT),
        "UP" => Some(VK_UP),
        "DOWN" => Some(VK_DOWN),
        "LEFT" => Some(VK_LEFT),
        "RIGHT" => Some(VK_RIGHT),
        "TAB" => Some(VK_TAB),
        "SPACE" => Some(VK_SPACE),
        "ENTER" | "RETURN" => Some(VK_RETURN),
        "BACKSPACE" | "BACK" => Some(VK_BACK),
        "PAUSE" => Some(VK_PAUSE),
        "PRTSC" | "PRINTSCREEN" | "SNAPSHOT" => Some(VK_SNAPSHOT),
        "SCROLLLOCK" => Some(VK_SCROLL),
        "APPS" => Some(VK_APPS),
        "MEDIAVOLUP" => Some(VK_VOLUME_UP),
        "MEDIAVOLDOWN" => Some(VK_VOLUME_DOWN),
        "MEDIAMUTE" => Some(VK_VOLUME_MUTE),
        "MEDIAPLAY" => Some(VK_MEDIA_PLAY_PAUSE),
        "MEDIANEXT" => Some(VK_MEDIA_NEXT_TRACK),
        "MEDIAPREV" => Some(VK_MEDIA_PREV_TRACK),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_chord_parse_format_roundtrip() {
        for raw in ["Ctrl+Alt+D", "Ctrl+Shift+S", "Esc", "Home", "F12", "PgUp", "Alt+Up"] {
            let parsed = KeyChord::parse(raw).expect("should parse valid chord");
            assert_eq!(parsed.format(), raw);
        }
        assert!(KeyChord::parse("").is_none());
        assert!(KeyChord::parse("none").is_none());
        assert!(KeyChord::parse("-").is_none());
        // Bare typing key without Ctrl/Alt must be rejected by validate_chord
        assert!(KeyChord::parse("A").is_none());
        assert!(KeyChord::parse("Shift+A").is_none());
        assert!(KeyChord::parse("Up").is_none());
    }

    #[test]
    fn hard_conflicts_are_rejected_before_changing_any_binding() {
        for bad in [
            "Ctrl+Alt+Delete",
            "Win+F11",
            "Ctrl+Win+W",
            "Alt+Ctrl",
            "Ctrl+Bad+F4",
            "VK_0x00",
            "VK_0x01",
            "VK_0xFF",
            "VK_0x1234",
            "Ctrl+VK_0x00",
        ] {
            assert!(KeyChord::parse(bad).is_none(), "{bad}");
        }
        let mut km = KeyMap::default();
        let original = km.bindings;
        let required = km.get(KeyAction::ReturnDp).unwrap();
        for chord in [required, KeyChord::new(MOD_CTRL | MOD_ALT, VK_DELETE)] {
            km.record(KeyAction::ToggleFocus, chord, |_| panic!());
            assert_eq!(km.bindings, original);
        }
    }

    #[test]
    fn system_shortcuts_require_consent_and_exact_modifiers() {
        let mut km = KeyMap::default();
        for key in ["Alt+Tab", "Alt+Shift+Tab", "Alt+F4", "Ctrl+Shift+Esc", "PrtSc"] {
            let chord = KeyChord::parse(key).unwrap();
            let original = km.bindings;
            km.record(KeyAction::ReturnDp, chord, |_| false);
            assert_eq!(km.bindings, original, "{key}");
            km.record(KeyAction::ReturnDp, chord, |_| true);
            assert_eq!(km.get(KeyAction::ReturnDp), Some(chord));
        }
        for key in ["Ctrl+Alt+F4", "Ctrl+Shift+W", "Ctrl+Alt+P", "Ctrl+Alt+D"] {
            assert_eq!(shortcut_warning(KeyAction::ToggleFocus, KeyChord::parse(key).unwrap()), None);
        }
    }

    #[test]
    fn standby_warnings_do_not_flag_tv_only_presets() {
        for key in ["Esc", "F11", "F12", "Ctrl+W", "Ctrl+T", "Ctrl+N", "Ctrl+P", "Ctrl+R"] {
            let chord = KeyChord::parse(key).unwrap();
            assert_eq!(shortcut_warning(KeyAction::Back, chord), None);
            assert!(matches!(shortcut_warning(KeyAction::ToggleFocus, chord), Some(ShortcutWarning::Hint(_))));
            // Always-global source switch requires explicit confirmation on bare keys / common Ctrl shortcuts
            assert!(matches!(shortcut_warning(KeyAction::ReturnDp, chord), Some(ShortcutWarning::Confirm(_))));
        }
        let mut km = KeyMap::default();
        let shortcut = KeyChord::parse("Ctrl+W").unwrap();
        let message = km.record(KeyAction::ToggleFocus, shortcut, |_| panic!());
        assert!(message.contains("关闭标签页"));
        assert_eq!(km.get(KeyAction::ToggleFocus), Some(shortcut));

        // ReturnDp prompts confirmation for Ctrl+C and keeps old binding if user declines
        let ctrl_c = KeyChord::parse("Ctrl+C").unwrap();
        let prev_dp = km.get(KeyAction::ReturnDp);
        km.record(KeyAction::ReturnDp, ctrl_c, |_| false);
        assert_eq!(km.get(KeyAction::ReturnDp), prev_dp);
        km.record(KeyAction::ReturnDp, ctrl_c, |_| true);
        assert_eq!(km.get(KeyAction::ReturnDp), Some(ctrl_c));
    }

    #[test]
    fn win32_hotkey_modifiers_map_swapped_ctrl_alt_bits_with_norepeat() {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse as kb;

        let ctrl_alt = KeyChord::new(MOD_CTRL | MOD_ALT, b'D' as u16);
        assert_eq!(
            ctrl_alt.win32_hotkey_modifiers(),
            kb::MOD_CONTROL | kb::MOD_ALT | kb::MOD_NOREPEAT
        );
        let ctrl_only = KeyChord::new(MOD_CTRL, b'T' as u16);
        assert_eq!(
            ctrl_only.win32_hotkey_modifiers(),
            kb::MOD_CONTROL | kb::MOD_NOREPEAT
        );
        let alt_shift = KeyChord::new(MOD_ALT | MOD_SHIFT, VK_F9);
        assert_eq!(
            alt_shift.win32_hotkey_modifiers(),
            kb::MOD_ALT | kb::MOD_SHIFT | kb::MOD_NOREPEAT
        );
        let bare = KeyChord::new(0, VK_F11);
        assert_eq!(bare.win32_hotkey_modifiers(), kb::MOD_NOREPEAT);
    }

    #[test]
    fn presets_are_valid_and_conflict_free() {
        for km in [KeyMap::preset_1(), KeyMap::preset_2()] {
            for act in ALL_ACTIONS {
                let chord = km.get(act).expect("preset should bind every action");
                assert!(validate_chord(chord).is_ok());
                assert_eq!(km.find_conflict(act, chord), None);
                assert_eq!(km.match_event(chord.mods, chord.vk), Some(act));
            }
        }
    }

    #[test]
    fn conflict_detection_and_standby_global_flags() {
        let km = KeyMap::default();
        let dp_chord = km.get(KeyAction::ReturnDp).unwrap();
        assert_eq!(km.find_conflict(KeyAction::ToggleFocus, dp_chord), Some(KeyAction::ReturnDp));
        assert!(KeyAction::ReturnDp.is_standby_global());
        assert!(KeyAction::ReturnDp.is_idle_global());
        assert!(KeyAction::ToggleFocus.is_standby_global());
        assert!(!KeyAction::ToggleFocus.is_idle_global());
        assert!(!KeyAction::Back.is_standby_global());
        assert!(!KeyAction::Back.is_idle_global());
        assert!(KeyAction::ReturnDp.is_required());
        assert!(!KeyAction::ToggleFocus.is_required());
    }
}
