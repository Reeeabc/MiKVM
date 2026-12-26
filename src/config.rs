use crate::display::EdgeSide;
use crate::keymap::{KeyChord, KeyMap, ACTION_COUNT, ALL_ACTIONS};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
    HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, REG_SZ,
};

const RUN_REG_PATH: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const RUN_REG_NAME: &str = "MiKVM";
const LEGACY_RUN_REG_NAME: &str = "MiTVSwitch";
const PERSONALIZE_REG_PATH: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize";

fn read_personalize_dword(name: &str, default_val: u32) -> u32 {
    unsafe {
        let path_w = to_wide(PERSONALIZE_REG_PATH);
        let name_w = to_wide(name);
        let mut hkey: HKEY = std::ptr::null_mut();
        if RegOpenKeyExW(HKEY_CURRENT_USER, path_w.as_ptr(), 0, KEY_READ, &mut hkey) != 0 {
            return default_val;
        }
        let mut val: u32 = default_val;
        let mut size: u32 = std::mem::size_of::<u32>() as u32;
        let rc = RegQueryValueExW(
            hkey,
            name_w.as_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut val as *mut u32 as *mut u8,
            &mut size,
        );
        RegCloseKey(hkey);
        if rc == 0 { val } else { default_val }
    }
}

pub fn is_apps_dark_mode() -> bool {
    read_personalize_dword("AppsUseLightTheme", 1) == 0
}

pub fn is_system_dark_mode() -> bool {
    read_personalize_dword("SystemUsesLightTheme", 1) == 0
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignalSource {
    Unknown,
    TvSystem,
    Dp,
    Hdmi1,
    Hdmi2,
}

impl SignalSource {
    pub fn label(self) -> &'static str {
        match self {
            SignalSource::TvSystem => "电视系统",
            SignalSource::Dp => "电脑 DP",
            SignalSource::Hdmi1 => "HDMI 1",
            SignalSource::Hdmi2 => "HDMI 2",
            SignalSource::Unknown => "未知",
        }
    }

    pub const fn short_label(self) -> &'static str {
        match self {
            SignalSource::TvSystem => "电视系统",
            SignalSource::Dp => "DP",
            SignalSource::Hdmi1 => "HDMI 1",
            SignalSource::Hdmi2 => "HDMI 2",
            SignalSource::Unknown => "电脑",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PcSource {
    Auto,
    Dp,
    Hdmi1,
    Hdmi2,
}

impl PcSource {
    pub const ALL_COMBO: [(Self, &'static str); 4] = [
        (Self::Auto, "自动识别（跟随电视最近外接输入）"),
        (Self::Dp, "DP"),
        (Self::Hdmi1, "HDMI 1"),
        (Self::Hdmi2, "HDMI 2"),
    ];

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "dp" => Some(Self::Dp),
            "hdmi1" | "hdmi_1" | "hdmi 1" => Some(Self::Hdmi1),
            "hdmi2" | "hdmi_2" | "hdmi 2" => Some(Self::Hdmi2),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::Dp => "Dp",
            Self::Hdmi1 => "Hdmi1",
            Self::Hdmi2 => "Hdmi2",
        }
    }

    pub fn combo_index(self) -> i32 {
        Self::ALL_COMBO
            .iter()
            .position(|(src, _)| *src == self)
            .unwrap_or(0) as i32
    }

    pub fn from_combo_index(idx: i32) -> Self {
        usize::try_from(idx)
            .ok()
            .and_then(|i| Self::ALL_COMBO.get(i))
            .map(|(src, _)| *src)
            .unwrap_or(Self::Auto)
    }

    pub const fn resolve(self, last_external: Option<SignalSource>) -> SignalSource {
        match self {
            Self::Dp => SignalSource::Dp,
            Self::Hdmi1 => SignalSource::Hdmi1,
            Self::Hdmi2 => SignalSource::Hdmi2,
            Self::Auto => match last_external {
                Some(SignalSource::Dp) => SignalSource::Dp,
                Some(SignalSource::Hdmi1) => SignalSource::Hdmi1,
                Some(SignalSource::Hdmi2) => SignalSource::Hdmi2,
                _ => SignalSource::Dp,
            },
        }
    }
}

#[derive(Clone, Debug)]
pub struct DeviceStatus {
    pub connected: bool,
    pub active_source: SignalSource,
    pub backlight: Option<i32>,
    pub volume: Option<i32>,
}

impl Default for DeviceStatus {
    fn default() -> Self {
        Self {
            connected: false,
            active_source: SignalSource::Unknown,
            backlight: None,
            volume: None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct AppConfig {
    pub path: PathBuf,
    /// Set when an existing `config.ini` could not be read (encoding/lock/permission error);
    /// suppresses background auto-saves so defaults never silently clobber the user's file.
    pub load_error: Option<String>,
    pub tv_address: String,
    pub auto_takeover_on_tv: bool,
    pub edge_switch: bool,
    pub block_edge_on_fullscreen: bool,
    pub edge_resistance_pc: i32,
    pub edge_resistance_tv: i32,
    pub clipboard_sync: bool,
    pub auto_internal_on_tv: bool,
    pub debug_log: bool,
    pub tv_monitor_hint: String,
    pub tv_edge_side: EdgeSide,
    pub pc_source: PcSource,
    pub dp_input: i32,
    pub hdmi1_input: i32,
    pub hdmi2_input: i32,
    pub keymap: KeyMap,
}

impl AppConfig {
    /// Creates an in-memory default configuration bound to `path` without touching disk.
    pub fn defaults_with_path(path: PathBuf) -> Self {
        Self {
            path,
            load_error: None,
            tv_address: "192.168.1.200:5555".to_string(),
            auto_takeover_on_tv: true,
            edge_switch: true,
            block_edge_on_fullscreen: false,
            edge_resistance_pc: 120,
            edge_resistance_tv: 180,
            clipboard_sync: true,
            auto_internal_on_tv: false,
            debug_log: true,
            tv_monitor_hint: "Mi Monitor".to_string(),
            tv_edge_side: EdgeSide::Left,
            pc_source: PcSource::Auto,
            dp_input: 29,
            hdmi1_input: 23,
            hdmi2_input: 24,
            keymap: KeyMap::default(),
        }
    }

    pub fn load(path: PathBuf) -> Self {
        let mut cfg = Self::defaults_with_path(path);
        let text = match fs::read_to_string(&cfg.path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let _ = cfg.save();
                return cfg;
            }
            Err(e) => {
                cfg.load_error = Some(e.to_string());
                return cfg;
            }
        };
        let mut explicit_keys = [false; ACTION_COUNT];
        for raw in text.lines() {
                let line = raw.trim_start_matches('\u{FEFF}').trim();
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                if let Some((k, v)) = line.split_once('=') {
                    let k = k.trim();
                    let v = v.trim();
                    if k.eq_ignore_ascii_case("TvAddress") && !v.is_empty() {
                        cfg.tv_address = v.to_string();
                    } else if k.eq_ignore_ascii_case("AutoTakeoverOnTv") {
                        if let Ok(b) = v.to_ascii_lowercase().parse::<bool>() {
                            cfg.auto_takeover_on_tv = b;
                        }
                    } else if k.eq_ignore_ascii_case("WheelAsDpad") {
                        // Legacy key kept for backward compatibility; wheel always maps to DPAD up/down
                    } else if k.eq_ignore_ascii_case("EdgeSwitch") {
                        if let Ok(b) = v.to_ascii_lowercase().parse::<bool>() {
                            cfg.edge_switch = b;
                        }
                    } else if k.eq_ignore_ascii_case("BlockEdgeOnFullscreen") {
                        if let Ok(b) = v.to_ascii_lowercase().parse::<bool>() {
                            cfg.block_edge_on_fullscreen = b;
                        }
                    } else if k.eq_ignore_ascii_case("EdgeResistancePc") {
                        if let Ok(n) = v.parse::<i32>() {
                            cfg.edge_resistance_pc = n.clamp(0, 300);
                        }
                    } else if k.eq_ignore_ascii_case("EdgeResistanceTv") {
                        if let Ok(n) = v.parse::<i32>() {
                            cfg.edge_resistance_tv = n.clamp(0, 300);
                        }
                    } else if k.eq_ignore_ascii_case("ClipboardSync") {
                        if let Ok(b) = v.to_ascii_lowercase().parse::<bool>() {
                            cfg.clipboard_sync = b;
                        }
                    } else if k.eq_ignore_ascii_case("AutoInternalOnTv") {
                        if let Ok(b) = v.to_ascii_lowercase().parse::<bool>() {
                            cfg.auto_internal_on_tv = b;
                        }
                    } else if k.eq_ignore_ascii_case("DebugLog") {
                        if let Ok(b) = v.to_ascii_lowercase().parse::<bool>() {
                            cfg.debug_log = b;
                        }
                    } else if k.eq_ignore_ascii_case("TvMonitorHint") {
                        cfg.tv_monitor_hint = v.to_string();
                    } else if k.eq_ignore_ascii_case("TvEdgeSide") {
                        if let Some(side) = EdgeSide::parse(v) {
                            cfg.tv_edge_side = side;
                        }
                    } else if k.eq_ignore_ascii_case("PcSource") {
                        if let Some(src) = PcSource::parse(v) {
                            cfg.pc_source = src;
                        }
                    } else if k.eq_ignore_ascii_case("DpInput") {
                        if let Ok(n) = v.parse::<i32>() {
                            cfg.dp_input = n;
                        }
                    } else if k.eq_ignore_ascii_case("Hdmi1Input") {
                        if let Ok(n) = v.parse::<i32>() {
                            cfg.hdmi1_input = n;
                        }
                    } else if k.eq_ignore_ascii_case("Hdmi2Input") {
                        if let Ok(n) = v.parse::<i32>() {
                            cfg.hdmi2_input = n;
                        }
                    } else {
                        for act in ALL_ACTIONS {
                            if k.eq_ignore_ascii_case(act.ini_key()) {
                                let parsed = KeyChord::parse(v);
                                if parsed.is_some() || !act.is_required() {
                                    cfg.keymap.set(act, parsed);
                                    explicit_keys[act.index()] = true;
                                }
                                break;
                            }
                        }
                    }
                }
        }
        cfg.keymap.deduplicate_loaded(&explicit_keys);
        cfg
    }

    fn format_ini_content(&self) -> String {
        let mut content = format!(
            "# MiKVM 配置文件 (Redmi G Pro 27U / MiTV 软件 KVM 与切源工具)\r\n\
             TvAddress={}\r\n\
             AutoTakeoverOnTv={}\r\n\
             EdgeSwitch={}\r\n\
             BlockEdgeOnFullscreen={}\r\n\
             EdgeResistancePc={}\r\n\
             EdgeResistanceTv={}\r\n\
             ClipboardSync={}\r\n\
             AutoInternalOnTv={}\r\n\
             DebugLog={}\r\n\
             TvMonitorHint={}\r\n\
             TvEdgeSide={}\r\n\
             PcSource={}\r\n\
             DpInput={}\r\n\
             Hdmi1Input={}\r\n\
             Hdmi2Input={}\r\n\
             # 自定义遥控快捷键（留空表示禁用）\r\n",
            self.tv_address,
            if self.auto_takeover_on_tv { "True" } else { "False" },
            if self.edge_switch { "True" } else { "False" },
            if self.block_edge_on_fullscreen { "True" } else { "False" },
            self.edge_resistance_pc.clamp(0, 300),
            self.edge_resistance_tv.clamp(0, 300),
            if self.clipboard_sync { "True" } else { "False" },
            if self.auto_internal_on_tv { "True" } else { "False" },
            if self.debug_log { "True" } else { "False" },
            self.tv_monitor_hint,
            self.tv_edge_side.as_str(),
            self.pc_source.as_str(),
            self.dp_input,
            self.hdmi1_input,
            self.hdmi2_input
        );
        for act in ALL_ACTIONS {
            let val = self.keymap.get(act).map(|c| c.format()).unwrap_or_default();
            content.push_str(&format!("{}={}\r\n", act.ini_key(), val));
        }
        content
    }

    fn write_content_to_disk(&self, content: &str) -> Result<(), String> {
        // Scoop/symlink/hardlink-persisted config.ini must be updated in place, because
        // MoveFileExW(MOVEFILE_REPLACE_EXISTING) unlinks the link and breaks persistence.
        if is_linked_file(&self.path) {
            return fs::write(&self.path, content)
                .map_err(|e| format!("写入配置文件失败：{}", e));
        }
        // Write atomically via unique temp file + MoveFileExW(MOVEFILE_REPLACE_EXISTING) so crashes
        // mid-write or write errors never truncate an existing config.ini.
        use std::sync::atomic::{AtomicU64, Ordering};
        static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
        let parent = self.path.parent().unwrap_or_else(|| Path::new("."));
        let base_name = self
            .path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("config.ini");
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = parent.join(format!("{}.{}.{}.tmp", base_name, std::process::id(), seq));
        fs::write(&tmp_path, content).map_err(|e| {
            let _ = fs::remove_file(&tmp_path);
            format!("写入配置临时文件失败：{}", e)
        })?;

        const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
        #[link(name = "kernel32")]
        extern "system" {
            fn MoveFileExW(src: *const u16, dst: *const u16, flags: u32) -> i32;
        }
        let src_w = to_wide(&tmp_path.to_string_lossy());
        let dst_w = to_wide(&self.path.to_string_lossy());
        for attempt in 0..2 {
            let moved = unsafe {
                MoveFileExW(src_w.as_ptr(), dst_w.as_ptr(), MOVEFILE_REPLACE_EXISTING) != 0
            };
            if moved {
                return Ok(());
            }
            if attempt == 0 {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
        let err = io::Error::last_os_error();
        let _ = fs::remove_file(&tmp_path);
        Err(format!("原子替换配置文件失败：{}", err))
    }

    /// Background/automatic save: refuses to overwrite when startup failed to read an existing
    /// `config.ini` so transient lock/encoding errors never silently destroy user settings.
    pub fn save(&self) -> Result<(), String> {
        if let Some(ref reason) = self.load_error {
            return Err(format!(
                "原配置读取失败（{}），已跳过自动保存以保护原文件",
                reason
            ));
        }
        let content = self.format_ini_content();
        self.write_content_to_disk(&content)
    }

    /// User-initiated explicit save (Settings / Keymap dialogs): backs up an unreadable prior
    /// `config.ini` to a non-overwriting timestamped `.bak` before saving. If backup fails,
    /// aborts save and keeps `load_error` set so the original file is never overwritten unbacked.
    pub fn save_explicit(&mut self) -> Result<(), String> {
        if self.load_error.is_some() {
            backup_unreadable_config(&self.path)?;
        }
        let content = self.format_ini_content();
        self.write_content_to_disk(&content)?;
        self.load_error = None;
        Ok(())
    }

    pub fn normalize_address(raw: &str) -> String {
        let s = raw.trim();
        if s.is_empty() {
            return String::new();
        }
        // Bracketed IPv6 syntax supported by ADB (`[fe80::1]:5555`, `[::1]`, `[fe80::1%eth0]:5555`).
        if s.starts_with('[') {
            let Some(close) = s.find(']') else {
                return String::new();
            };
            let inner = s[1..close].trim();
            if !is_valid_ipv6_inner(inner) {
                return String::new();
            }
            let rest = s[close + 1..].trim();
            let port_num = if rest.is_empty() {
                5555u16
            } else if let Some(p) = rest.strip_prefix(':') {
                match parse_valid_port(p.trim()) {
                    Some(n) => n,
                    None => return String::new(),
                }
            } else {
                return String::new();
            };
            return format!("[{}]:{}", inner, port_num);
        }

        let (h, port_num) = if let Some((host, port)) = s.rsplit_once(':') {
            let h = host.trim();
            let Some(port_num) = parse_valid_port(port.trim()) else {
                return String::new();
            };
            (h, port_num)
        } else {
            (s, 5555u16)
        };
        if !is_valid_tv_host(h) {
            return String::new();
        }
        format!("{}:{}", h, port_num)
    }
}

fn parse_valid_port(p: &str) -> Option<u16> {
    if p.is_empty() {
        return Some(5555);
    }
    if !p.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    p.parse::<u16>().ok().filter(|&n| n > 0)
}

fn is_valid_ipv6_inner(inner: &str) -> bool {
    let (ip_part, zone_opt) = match inner.split_once('%') {
        Some((ip, zone)) => (ip, Some(zone)),
        None => (inner, None),
    };
    if ip_part.parse::<std::net::Ipv6Addr>().is_err() {
        return false;
    }
    if let Some(zone) = zone_opt {
        if zone.is_empty()
            || zone.len() > 64
            || !zone
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        {
            return false;
        }
    }
    true
}

fn is_valid_tv_host(host: &str) -> bool {
    if host.is_empty()
        || host.len() > 253
        || host.starts_with('.')
        || host.ends_with('.')
        || host.starts_with('-')
        || host.contains("..")
    {
        return false;
    }
    host.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

fn classify_backup_source(meta_res: io::Result<()>) -> Result<bool, String> {
    match meta_res {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!(
            "无法访问待备份的原配置文件（{}），已中止保存以保护原文件",
            e
        )),
    }
}

fn backup_unreadable_config(path: &Path) -> Result<Option<PathBuf>, String> {
    if !classify_backup_source(fs::metadata(path).map(|_| ()))? {
        return Ok(None);
    }
    let mut src = fs::File::open(path).map_err(|e| {
        format!(
            "备份原配置文件失败（无法读取原文件：{}），已中止保存以保护原文件",
            e
        )
    })?;

    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let base_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("config.ini");
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);

    let (bak_path, mut dst) = {
        let mut chosen = None;
        for seq in 0u32..1000 {
            let name = if seq == 0 {
                format!("{}.corrupt-{}.bak", base_name, millis)
            } else {
                format!("{}.corrupt-{}-{}.bak", base_name, millis, seq)
            };
            let candidate = parent.join(name);
            match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&candidate)
            {
                Ok(f) => {
                    chosen = Some((candidate, f));
                    break;
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(format!(
                        "创建配置备份文件失败（{}），已中止保存以保护原文件",
                        e
                    ));
                }
            }
        }
        chosen.ok_or_else(|| {
            "创建配置备份文件失败（同名备份文件过多），已中止保存以保护原文件".to_string()
        })?
    };

    if let Err(e) = io::copy(&mut src, &mut dst).and_then(|_| dst.sync_all()) {
        drop(dst);
        let _ = fs::remove_file(&bak_path);
        return Err(format!(
            "写入配置备份文件失败（{}），已中止保存以保护原文件",
            e
        ));
    }
    Ok(Some(bak_path))
}

pub fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn from_wide(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

pub fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn is_dir_writable(dir: &Path) -> bool {
    use std::sync::atomic::{AtomicU64, Ordering};
    static PROBE_SEQ: AtomicU64 = AtomicU64::new(0);
    if !dir.is_dir() {
        return false;
    }
    let seq = PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
    let probe = dir.join(format!(".mikvm_write_probe_{}_{}", std::process::id(), seq));
    match fs::OpenOptions::new().write(true).create_new(true).open(&probe) {
        Ok(f) => {
            drop(f);
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

fn resolve_data_dir_with_fallback(portable_dir: &Path, fallback_dir: &Path) -> PathBuf {
    if is_dir_writable(portable_dir) {
        return portable_dir.to_path_buf();
    }
    let _ = fs::create_dir_all(fallback_dir);
    let target_ini = fallback_dir.join("config.ini");
    let src_ini = portable_dir.join("config.ini");
    if !target_ini.exists() && src_ini.exists() {
        let _ = fs::copy(&src_ini, &target_ini);
    }
    fallback_dir.to_path_buf()
}

/// Returns `true` when `path` is a symlink/reparse point or has multiple hard links
/// (such as Scoop's `persist/mikvm/config.ini` link), where replacing via rename would break the link.
fn is_linked_file(path: &Path) -> bool {
    const INVALID_FILE_ATTRIBUTES: u32 = u32::MAX;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    const FILE_READ_ATTRIBUTES: u32 = 0x0080;
    const FILE_SHARE_ALL: u32 = 0x7;
    const OPEN_EXISTING: u32 = 3;
    const INVALID_HANDLE_VALUE: isize = -1;

    #[repr(C)]
    struct FileTime {
        low: u32,
        high: u32,
    }
    #[repr(C)]
    struct ByHandleFileInformation {
        file_attributes: u32,
        creation_time: FileTime,
        last_access_time: FileTime,
        last_write_time: FileTime,
        volume_serial_number: u32,
        file_size_high: u32,
        file_size_low: u32,
        number_of_links: u32,
        file_index_high: u32,
        file_index_low: u32,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetFileAttributesW(name: *const u16) -> u32;
        fn CreateFileW(
            name: *const u16,
            access: u32,
            share: u32,
            sec: *const std::ffi::c_void,
            disp: u32,
            flags: u32,
            tmpl: isize,
        ) -> isize;
        fn GetFileInformationByHandle(
            handle: isize,
            info: *mut ByHandleFileInformation,
        ) -> i32;
        fn CloseHandle(handle: isize) -> i32;
    }

    let wide = to_wide(&path.to_string_lossy());
    unsafe {
        let attrs = GetFileAttributesW(wide.as_ptr());
        if attrs == INVALID_FILE_ATTRIBUTES {
            return false;
        }
        if (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
        let handle = CreateFileW(
            wide.as_ptr(),
            FILE_READ_ATTRIBUTES,
            FILE_SHARE_ALL,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            0,
        );
        if handle == INVALID_HANDLE_VALUE || handle == 0 {
            return false;
        }
        let mut info: ByHandleFileInformation = std::mem::zeroed();
        let ok = GetFileInformationByHandle(handle, &mut info) != 0;
        CloseHandle(handle);
        ok && info.number_of_links > 1
    }
}

fn is_cargo_target_output_dir(base: &Path) -> bool {
    let leaf = base.file_name().and_then(|s| s.to_str()).unwrap_or("");
    let parent = base
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .unwrap_or("");
    parent.eq_ignore_ascii_case("target")
        && (leaf.eq_ignore_ascii_case("debug") || leaf.eq_ignore_ascii_case("release"))
}

/// Resolves the writable directory for `config.ini` and `mikvm.log`.
/// Uses portable exe directory when writable; falls back to `%LOCALAPPDATA%\MiKVM` when
/// MiKVM is placed inside a read-only folder (such as `Program Files`).
pub fn resolve_data_dir(base: &Path) -> PathBuf {
    let portable_dir = if base.join("config.ini").exists() {
        base.to_path_buf()
    } else if is_cargo_target_output_dir(base) {
        base.parent()
            .and_then(|p| p.parent())
            .filter(|p2| p2.join("config.ini").exists())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| base.to_path_buf())
    } else {
        base.to_path_buf()
    };

    let fallback_dir = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("MiKVM");
    resolve_data_dir_with_fallback(&portable_dir, &fallback_dir)
}

pub fn resolve_asset_dir(base: &Path) -> PathBuf {
    let direct = base.join("assets");
    if direct.exists() {
        return direct;
    }
    // When running from target/release during dev
    if let Some(p2) = base.parent().and_then(|p| p.parent()) {
        let candidate = p2.join("assets");
        if candidate.exists() {
            return candidate;
        }
    }
    direct
}

fn is_complete_scrcpy_dir(dir: &Path) -> bool {
    dir.join("adb.exe").is_file() && dir.join("scrcpy-server").is_file()
}

fn resolve_scrcpy_dir_with_paths(base: &Path, path_dirs: &[PathBuf]) -> PathBuf {
    let direct = base.join("scrcpy");
    let dev_parent = base
        .parent()
        .and_then(|p| p.parent())
        .map(|p2| p2.join("scrcpy"));

    // 1. Prefer a complete directory containing BOTH `adb.exe` and `scrcpy-server` files
    //    (local -> dev parent -> system PATH), so a partial local `adb.exe`-only folder
    //    or same-named subdirectory never shadows a complete Scoop/Winget scrcpy suite in PATH.
    if is_complete_scrcpy_dir(&direct) {
        return direct;
    }
    if let Some(ref candidate) = dev_parent {
        if is_complete_scrcpy_dir(candidate) {
            return candidate.clone();
        }
    }
    for dir in path_dirs {
        if is_complete_scrcpy_dir(dir) {
            return dir.clone();
        }
    }

    // 2. Fallback for ADB-only installations (source switching without scrcpy-server)
    if direct.join("adb.exe").is_file() || direct.join("scrcpy.exe").is_file() {
        return direct;
    }
    if let Some(ref candidate) = dev_parent {
        if candidate.join("adb.exe").is_file() || candidate.join("scrcpy.exe").is_file() {
            return candidate.clone();
        }
    }
    for dir in path_dirs {
        if dir.join("adb.exe").is_file() {
            return dir.clone();
        }
    }
    direct
}

pub fn resolve_scrcpy_dir(base: &Path) -> PathBuf {
    let path_dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|v| std::env::split_paths(&v).collect())
        .unwrap_or_default();
    resolve_scrcpy_dir_with_paths(base, &path_dirs)
}

pub fn is_autostart_enabled() -> bool {
    unsafe {
        let path_w = to_wide(RUN_REG_PATH);
        let name_w = to_wide(RUN_REG_NAME);
        let mut hkey: HKEY = std::ptr::null_mut();
        if RegOpenKeyExW(HKEY_CURRENT_USER, path_w.as_ptr(), 0, KEY_READ, &mut hkey) != 0 {
            return false;
        }
        let mut size: u32 = 0;
        let rc = RegQueryValueExW(
            hkey,
            name_w.as_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut size,
        );
        RegCloseKey(hkey);
        rc == 0 && size > 2
    }
}

pub fn set_autostart(enable: bool) {
    unsafe {
        let path_w = to_wide(RUN_REG_PATH);
        let name_w = to_wide(RUN_REG_NAME);
        let mut hkey: HKEY = std::ptr::null_mut();
        if RegOpenKeyExW(HKEY_CURRENT_USER, path_w.as_ptr(), 0, KEY_SET_VALUE, &mut hkey) != 0 {
            return;
        }
        let _ = RegDeleteValueW(hkey, to_wide(LEGACY_RUN_REG_NAME).as_ptr());
        if enable {
            if let Ok(exe) = std::env::current_exe() {
                let val = format!("\"{}\"", exe.display());
                let val_w = to_wide(&val);
                let byte_len = (val_w.len() * 2) as u32;
                let _ = RegSetValueExW(
                    hkey,
                    name_w.as_ptr(),
                    0,
                    REG_SZ,
                    val_w.as_ptr() as *const u8,
                    byte_len,
                );
            }
        } else {
            let _ = RegDeleteValueW(hkey, name_w.as_ptr());
        }
        RegCloseKey(hkey);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keymap::KeyAction;
    use std::os::windows::fs::OpenOptionsExt;

    fn list_corrupt_backups(dir: &Path) -> Vec<PathBuf> {
        let mut out: Vec<PathBuf> = fs::read_dir(dir)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|n| n.starts_with("config.ini.corrupt-") && n.ends_with(".bak"))
            })
            .collect();
        out.sort();
        out
    }

    fn temp_ini(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!("mikvm_test_{}_{}_{}.ini", tag, std::process::id(), nanos))
    }

    #[test]
    fn wide_string_roundtrip() {
        let s = "MiKVM 电视待命 (焦点在电脑)";
        let w = to_wide(s);
        assert_eq!(w.last(), Some(&0));
        assert_eq!(from_wide(&w), s);
    }

    #[test]
    fn config_bom_clamp_and_roundtrip() {
        let path = temp_ini("bom");
        let content = "\u{FEFF}TvAddress=10.0.0.8:5555\r\n\
                       AutoTakeoverOnTv=False\r\n\
                       WheelAsDpad=False\r\n\
                       EdgeSwitch=True\r\n\
                       EdgeResistancePc=9999\r\n\
                       EdgeResistanceTv=-50\r\n\
                       ClipboardSync=False\r\n\
                       AutoInternalOnTv=True\r\n\
                       TvEdgeSide=Right\r\n\
                       Key.ReturnDp=\r\n\
                       Key.Voice=\r\n\
                       Key.ToggleFocus=Ctrl+Shift+S\r\n";
        fs::write(&path, content).expect("write temp ini");

        let cfg = AppConfig::load(path.clone());
        assert_eq!(cfg.tv_address, "10.0.0.8:5555");
        assert!(!cfg.auto_takeover_on_tv);
        assert!(cfg.edge_switch);
        assert!(!cfg.block_edge_on_fullscreen);
        assert_eq!(cfg.edge_resistance_pc, 300);
        assert_eq!(cfg.edge_resistance_tv, 0);
        assert!(!cfg.clipboard_sync);
        assert!(cfg.auto_internal_on_tv);
        assert!(cfg.debug_log);
        assert_eq!(cfg.tv_edge_side, EdgeSide::Right);
        // Required action ignores empty value; optional action clears cleanly
        assert!(cfg.keymap.get(KeyAction::ReturnDp).is_some());
        assert!(cfg.keymap.get(KeyAction::Voice).is_none());
        assert_eq!(
            cfg.keymap.get(KeyAction::ToggleFocus).map(|c| c.format()).as_deref(),
            Some("Ctrl+Shift+S")
        );

        let mut cfg = cfg;
        cfg.block_edge_on_fullscreen = true;
        cfg.save().expect("save updated config");
        let reloaded = AppConfig::load(path.clone());
        assert_eq!(reloaded.tv_address, cfg.tv_address);
        assert!(reloaded.block_edge_on_fullscreen);
        assert_eq!(reloaded.edge_resistance_pc, 300);
        assert_eq!(reloaded.edge_resistance_tv, 0);
        assert_eq!(reloaded.tv_edge_side, EdgeSide::Right);
        assert!(reloaded.keymap.get(KeyAction::Voice).is_none());
        assert_eq!(reloaded.pc_source, PcSource::Auto);

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn pc_source_parse_roundtrip_and_resolve() {
        assert_eq!(PcSource::parse("Auto"), Some(PcSource::Auto));
        assert_eq!(PcSource::parse("dp"), Some(PcSource::Dp));
        assert_eq!(PcSource::parse("HDMI 1"), Some(PcSource::Hdmi1));
        assert_eq!(PcSource::parse("hdmi_2"), Some(PcSource::Hdmi2));
        assert_eq!(PcSource::parse("invalid"), None);

        assert_eq!(PcSource::Auto.resolve(None), SignalSource::Dp);
        assert_eq!(PcSource::Auto.resolve(Some(SignalSource::TvSystem)), SignalSource::Dp);
        assert_eq!(PcSource::Auto.resolve(Some(SignalSource::Hdmi1)), SignalSource::Hdmi1);
        assert_eq!(PcSource::Auto.resolve(Some(SignalSource::Hdmi2)), SignalSource::Hdmi2);
        assert_eq!(PcSource::Hdmi2.resolve(Some(SignalSource::Dp)), SignalSource::Hdmi2);

        let path = temp_ini("pcsource");
        let mut cfg = AppConfig::load(path.clone());
        assert_eq!(cfg.pc_source, PcSource::Auto);
        cfg.pc_source = PcSource::Hdmi1;
        cfg.save().expect("save pc_source");
        let reloaded = AppConfig::load(path.clone());
        assert_eq!(reloaded.pc_source, PcSource::Hdmi1);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn data_dir_prefers_writable_portable_and_falls_back_when_unwritable() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!("mikvm_dir_test_{}_{}", std::process::id(), nanos));
        let portable = root.join("portable");
        let fallback = root.join("localappdata");
        fs::create_dir_all(&portable).unwrap();

        // Writable portable directory stays portable
        assert_eq!(resolve_data_dir_with_fallback(&portable, &fallback), portable);

        // Non-existent / unwritable portable directory falls back cleanly
        let missing = root.join("readonly_missing_dir");
        let resolved = resolve_data_dir_with_fallback(&missing, &fallback);
        assert_eq!(resolved, fallback);
        assert!(fallback.is_dir());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn normalize_address_appends_default_port_including_trailing_colon() {
        assert_eq!(AppConfig::normalize_address("192.168.1.200"), "192.168.1.200:5555");
        assert_eq!(AppConfig::normalize_address("192.168.1.200:"), "192.168.1.200:5555");
        assert_eq!(AppConfig::normalize_address("192.168.1.200:5556"), "192.168.1.200:5556");
        assert_eq!(AppConfig::normalize_address("my-tv.local"), "my-tv.local:5555");
        assert_eq!(AppConfig::normalize_address("[::1]:5555"), "[::1]:5555");
        assert_eq!(AppConfig::normalize_address("[fe80::1]:5556"), "[fe80::1]:5556");
        assert_eq!(AppConfig::normalize_address("[fe80::1%eth0]:5555"), "[fe80::1%eth0]:5555");
        assert_eq!(AppConfig::normalize_address("[2001:db8::1]"), "[2001:db8::1]:5555");
        assert_eq!(AppConfig::normalize_address("[2001:db8::1]:"), "[2001:db8::1]:5555");
        assert_eq!(AppConfig::normalize_address("[::1]:0"), "");
        assert_eq!(AppConfig::normalize_address("[::1]:70000"), "");
        assert_eq!(AppConfig::normalize_address("[::1]extra"), "");
        assert_eq!(AppConfig::normalize_address("[not-ipv6]:5555"), "");
        assert_eq!(AppConfig::normalize_address("  "), "");
        assert_eq!(AppConfig::normalize_address(":"), "");
        assert_eq!(AppConfig::normalize_address("192.168.1.200:0"), "");
        assert_eq!(AppConfig::normalize_address("192.168.1.200:70000"), "");
        assert_eq!(AppConfig::normalize_address("192.168.1.200:abc"), "");
        assert_eq!(AppConfig::normalize_address("192.168.1.200:5555:6666"), "");
        assert_eq!(AppConfig::normalize_address("bad host:5555"), "");
    }

    #[test]
    fn partial_local_scrcpy_dir_does_not_shadow_complete_path_suite() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!(
            "mikvm_scrcpy_dir_test_{}_{}",
            std::process::id(),
            nanos
        ));
        let base = root.join("app");
        let local_scrcpy = base.join("scrcpy");
        let path_suite = root.join("path_scrcpy");
        fs::create_dir_all(&local_scrcpy).unwrap();
        fs::create_dir_all(&path_suite).unwrap();

        // Same-named subdirectories (`adb.exe/`, `scrcpy-server/`) must NOT count as executable files
        fs::create_dir_all(local_scrcpy.join("adb.exe")).unwrap();
        fs::create_dir_all(local_scrcpy.join("scrcpy-server")).unwrap();
        fs::write(path_suite.join("adb.exe"), b"adb").unwrap();
        fs::write(path_suite.join("scrcpy-server"), b"srv").unwrap();
        assert_eq!(
            resolve_scrcpy_dir_with_paths(&base, std::slice::from_ref(&path_suite)),
            path_suite
        );
        fs::remove_dir_all(local_scrcpy.join("adb.exe")).unwrap();
        fs::remove_dir_all(local_scrcpy.join("scrcpy-server")).unwrap();

        // Local has only adb.exe file; PATH has complete adb.exe + scrcpy-server
        fs::write(local_scrcpy.join("adb.exe"), b"adb").unwrap();
        assert_eq!(
            resolve_scrcpy_dir_with_paths(&base, std::slice::from_ref(&path_suite)),
            path_suite
        );
        // Without a complete PATH suite, ADB-only local directory still works
        assert_eq!(resolve_scrcpy_dir_with_paths(&base, &[]), local_scrcpy);

        // Once local also has scrcpy-server, local takes precedence over PATH
        fs::write(local_scrcpy.join("scrcpy-server"), b"srv").unwrap();
        assert_eq!(
            resolve_scrcpy_dir_with_paths(&base, std::slice::from_ref(&path_suite)),
            local_scrcpy
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn partial_config_deduplicates_conflicting_default_hotkeys_and_protects_required() {
        let path = temp_ini("dedupe_keys");
        // User binds Back to F11 (default Voice), disables Home, and tries binding Menu to ReturnDp's default
        let content = "Key.Back=F11\r\nKey.Home=\r\nKey.Menu=Ctrl+Alt+D\r\n";
        fs::write(&path, content).unwrap();

        let cfg = AppConfig::load(path.clone());
        assert_eq!(cfg.keymap.get(KeyAction::Back).map(|c| c.format()).as_deref(), Some("F11"));
        // Default Voice=F11 must be cleared instead of silently shadowed
        assert_eq!(cfg.keymap.get(KeyAction::Voice), None);
        // User-disabled Home stays None
        assert_eq!(cfg.keymap.get(KeyAction::Home), None);
        // Required ReturnDp stays bound; conflicting Menu is cleared
        assert_eq!(
            cfg.keymap.get(KeyAction::ReturnDp).map(|c| c.format()).as_deref(),
            Some("Ctrl+Alt+D")
        );
        assert_eq!(cfg.keymap.get(KeyAction::Menu), None);

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn bom_with_leading_spaces_and_hardlink_save_preserve_scoop_persistence() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("mikvm_hl_test_{}_{}", std::process::id(), nanos));
        fs::create_dir_all(&dir).unwrap();
        let persist_ini = dir.join("persist_config.ini");
        let linked_ini = dir.join("config.ini");
        fs::write(&persist_ini, "\u{FEFF}   # leading comment after BOM\r\nTvAddress=10.1.2.3:5555\r\n").unwrap();
        fs::hard_link(&persist_ini, &linked_ini).unwrap();

        let mut cfg = AppConfig::load(linked_ini.clone());
        assert_eq!(cfg.tv_address, "10.1.2.3:5555");
        assert!(is_linked_file(&linked_ini));

        cfg.tv_address = "10.9.8.7:5555".to_string();
        cfg.save().expect("save hardlinked config");

        // Hardlink must remain intact so the Scoop persist target receives the update
        let persisted = fs::read_to_string(&persist_ini).unwrap();
        assert!(persisted.contains("TvAddress=10.9.8.7:5555"));
        assert!(!is_cargo_target_output_dir(&dir));
        assert!(is_cargo_target_output_dir(&dir.join("target").join("release")));
        assert!(is_cargo_target_output_dir(&dir.join("target").join("debug")));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unreadable_config_blocks_auto_save_and_explicit_save_creates_backup() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("mikvm_cfg_err_{}_{}", std::process::id(), nanos));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.ini");
        // Invalid UTF-8 bytes simulate a user saving config.ini in GBK / corrupted encoding
        let raw_bad = b"TvAddress=10.0.0.5:5555\r\n# \xC4\xE3\xBA\xC3\r\n";
        fs::write(&path, raw_bad).unwrap();

        let mut cfg = AppConfig::load(path.clone());
        assert!(cfg.load_error.is_some());
        // Background auto-save MUST fail and leave the original bytes untouched
        assert!(cfg.save().is_err());
        assert_eq!(fs::read(&path).unwrap(), raw_bad);

        // Explicit user save backs up original file to a timestamped .bak and clears load_error
        cfg.tv_address = "10.0.0.9:5555".to_string();
        cfg.save_explicit().expect("explicit save should succeed");
        assert!(cfg.load_error.is_none());
        let backups = list_corrupt_backups(&dir);
        assert_eq!(backups.len(), 1);
        assert_eq!(fs::read(&backups[0]).unwrap(), raw_bad);
        let reloaded = AppConfig::load(path.clone());
        assert!(reloaded.load_error.is_none());
        assert_eq!(reloaded.tv_address, "10.0.0.9:5555");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn explicit_save_creates_fresh_timestamped_backup_even_when_stale_bak_exists() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "mikvm_cfg_stale_bak_{}_{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.ini");
        let stale_bak = dir.join("config.ini.bak");
        fs::write(&stale_bak, b"STALE_OLD_BAK").unwrap();

        let bad1 = b"TvAddress=10.0.0.11:5555\r\n# \xFF\xFE\r\n";
        fs::write(&path, bad1).unwrap();
        let mut cfg1 = AppConfig::load(path.clone());
        assert!(cfg1.load_error.is_some());
        cfg1.tv_address = "10.0.0.12:5555".to_string();
        cfg1.save_explicit().expect("first explicit save succeeds");

        // Second corrupt occurrence even within the same millisecond must produce a second distinct backup
        let bad2 = b"TvAddress=10.0.0.13:5555\r\n# \x80\x81\r\n";
        fs::write(&path, bad2).unwrap();
        let mut cfg2 = AppConfig::load(path.clone());
        assert!(cfg2.load_error.is_some());
        cfg2.tv_address = "10.0.0.14:5555".to_string();
        cfg2.save_explicit().expect("second explicit save succeeds");

        // Legacy config.ini.bak remains untouched, and both corrupt payloads have distinct backups
        assert_eq!(fs::read(&stale_bak).unwrap(), b"STALE_OLD_BAK");
        let backups = list_corrupt_backups(&dir);
        assert_eq!(backups.len(), 2);
        let contents: Vec<Vec<u8>> = backups.iter().map(|p| fs::read(p).unwrap()).collect();
        assert!(contents.contains(&bad1.to_vec()));
        assert!(contents.contains(&bad2.to_vec()));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn explicit_save_aborts_and_preserves_load_error_when_backup_fails() {
        // PermissionDenied on metadata must NEVER be treated as NotFound
        assert!(classify_backup_source(Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "access denied"
        )))
        .is_err());
        assert_eq!(
            classify_backup_source(Err(io::Error::new(io::ErrorKind::NotFound, "missing")))
                .unwrap(),
            false
        );
        assert_eq!(classify_backup_source(Ok(())).unwrap(), true);

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "mikvm_cfg_bak_fail_{}_{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.ini");
        let raw_bad = b"TvAddress=10.0.0.20:5555\r\n# \xC4\xE3\r\n";
        fs::write(&path, raw_bad).unwrap();

        let mut cfg = AppConfig::load(path.clone());
        assert!(cfg.load_error.is_some());

        // Hold an exclusive Windows handle (share_mode = 0) so backup read fails reliably.
        let lock_handle = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&path)
            .expect("acquire exclusive lock on config.ini");

        cfg.tv_address = "10.0.0.21:5555".to_string();
        let err = cfg
            .save_explicit()
            .expect_err("save_explicit must abort when backup fails");
        assert!(err.contains("中止保存"));
        assert!(
            cfg.load_error.is_some(),
            "load_error must NOT be cleared when backup fails"
        );
        assert!(list_corrupt_backups(&dir).is_empty());

        drop(lock_handle);
        assert_eq!(fs::read(&path).unwrap(), raw_bad);

        // Once original file is removed (NotFound), explicit save succeeds without needing a backup.
        fs::remove_file(&path).unwrap();
        cfg.save_explicit()
            .expect("explicit save should succeed when original file is NotFound");
        assert!(cfg.load_error.is_none());
        assert!(list_corrupt_backups(&dir).is_empty());

        let _ = fs::remove_dir_all(&dir);
    }
}
