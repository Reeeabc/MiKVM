//! High-level ADB TV controller (`DeviceController`) coordinating connection handshakes,
//! status polling, input source switching, JAR staging, persistent fast-command shell,
//! and on-demand `MiTVDaemon` slider control.

mod daemon;
mod deploy;
mod shell;
mod source;
mod su;
mod transport;

pub(crate) use source::{parse_focus, Focus, FOCUS_PROBE};

use crate::config::{AppConfig, DeviceStatus, PcSource, SignalSource};
use daemon::DaemonSliderHub;
use deploy::JarDeployer;
use shell::FastShellHub;
use su::{SuCache, SuMode};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use transport::{connect_succeeded_text, AdbTransport, DeviceState, LiveAdbTransport};

/// Minimum backlight floor (1%) so dragging the slider or stepping down never blacks out the panel.
pub const MIN_BACKLIGHT: i32 = 1;

pub struct DeviceController {
    adb_path: PathBuf,
    cfg: Arc<Mutex<AppConfig>>,
    transport: Arc<dyn AdbTransport>,
    jars: JarDeployer,
    shell_hub: FastShellHub,
    daemon_hub: DaemonSliderHub,
    su: SuCache,
    last_ext_src: Mutex<Option<(String, SignalSource)>>,
}

fn is_external_source(src: SignalSource) -> bool {
    matches!(
        src,
        SignalSource::Dp | SignalSource::Hdmi1 | SignalSource::Hdmi2
    )
}

fn map_input_id_to_source(input_id: i32, dp: i32, h1: i32, h2: i32) -> Option<SignalSource> {
    if input_id == dp {
        Some(SignalSource::Dp)
    } else if input_id == h1 {
        Some(SignalSource::Hdmi1)
    } else if input_id == h2 {
        Some(SignalSource::Hdmi2)
    } else {
        None
    }
}

impl DeviceController {
    pub fn new(adb_path: PathBuf, assets_dir: PathBuf, cfg: Arc<Mutex<AppConfig>>) -> Self {
        let transport: Arc<dyn AdbTransport> = Arc::new(LiveAdbTransport::new(adb_path.clone()));
        Self::with_transport(adb_path, assets_dir, cfg, transport)
    }

    fn with_transport(
        adb_path: PathBuf,
        assets_dir: PathBuf,
        cfg: Arc<Mutex<AppConfig>>,
        transport: Arc<dyn AdbTransport>,
    ) -> Self {
        Self {
            adb_path,
            cfg,
            transport,
            jars: JarDeployer::new(assets_dir),
            shell_hub: FastShellHub::new(),
            daemon_hub: DaemonSliderHub::new(),
            su: SuCache::default(),
            last_ext_src: Mutex::new(None),
        }
    }

    pub fn device_epoch(&self) -> u64 {
        self.daemon_hub.device_epoch()
    }

    pub(crate) fn remember_external_source_for(&self, addr: &str, epoch: u64, src: SignalSource) {
        if !is_external_source(src) {
            return;
        }
        let target = addr.trim();
        if target.is_empty() {
            return;
        }
        // Check epoch + live address before locking `last_ext_src` (strict leaf lock) so late
        // probes from a previous TV never overwrite the new TV's cached external source.
        if self.device_epoch() != epoch || !self.tv_address().trim().eq_ignore_ascii_case(target) {
            return;
        }
        if let Ok(mut g) = self.last_ext_src.lock() {
            *g = Some((target.to_ascii_lowercase(), src));
        }
    }

    fn last_external_source(&self) -> Option<SignalSource> {
        let live = self.tv_address();
        let live_trim = live.trim();
        if live_trim.is_empty() {
            return None;
        }
        self.last_ext_src.lock().ok().and_then(|g| {
            g.as_ref()
                .filter(|(addr, _)| addr.eq_ignore_ascii_case(live_trim))
                .map(|(_, src)| *src)
        })
    }

    /// Clears per-device caches and bumps `device_epoch` synchronously when `TvAddress` changes
    /// (pure leaf locks, UI-safe). Unlike `reset_stale_connections()` (used on same-TV sleep/reconnect),
    /// this drops queued slider ops, cancels pending backlight syncs, resets `last_ext_src`,
    /// and invalidates in-flight probes/writes for the old TV.
    pub fn on_address_changed(&self) {
        if let Ok(mut g) = self.last_ext_src.lock() {
            *g = None;
        }
        self.daemon_hub.on_device_changed();
    }

    /// Resolves the target PC return source using `PcSource` (`Auto` follows the last observed
    /// external input from the TV or user click, falling back to DP if unknown).
    pub fn resolve_pc_source(&self) -> SignalSource {
        let pc_src = self
            .cfg
            .lock()
            .map(|c| c.pc_source)
            .unwrap_or(PcSource::Auto);
        pc_src.resolve(self.last_external_source())
    }

    /// Resolves the PC return source bound strictly to `(addr, epoch)`, probing
    /// `mitv.tvplayer.hdmi.last.source` once on `addr` if `PcSource::Auto` has no cached value.
    /// Fails cleanly if `TvAddress` or `device_epoch` changed before or during the probe.
    pub fn resolve_pc_source_or_query_at(
        &self,
        addr: &str,
        epoch: u64,
    ) -> Result<SignalSource, String> {
        let (live_addr, pc_src, dp, h1, h2) = self
            .cfg
            .lock()
            .map(|c| {
                (
                    c.tv_address.clone(),
                    c.pc_source,
                    c.dp_input,
                    c.hdmi1_input,
                    c.hdmi2_input,
                )
            })
            .map_err(|_| "无法读取信号源配置".to_string())?;
        if self.device_epoch() != epoch || !live_addr.trim().eq_ignore_ascii_case(addr.trim()) {
            return Err("电视地址已变更，请重新切换".to_string());
        }
        if pc_src != PcSource::Auto {
            return Ok(pc_src.resolve(None));
        }
        if let Some(known) = self.last_external_source() {
            return Ok(known);
        }
        let (_, out, _) =
            self.shell_at(addr, "settings get global mitv.tvplayer.hdmi.last.source", 1800);
        if self.device_epoch() != epoch || !self.tv_address().trim().eq_ignore_ascii_case(addr.trim())
        {
            return Err("电视地址已变更，请重新切换".to_string());
        }
        if let Ok(id) = out.trim().parse::<i32>() {
            if let Some(src) = map_input_id_to_source(id, dp, h1, h2) {
                self.remember_external_source_for(addr, epoch, src);
                return Ok(src);
            }
        }
        Ok(SignalSource::Dp)
    }

    pub fn set_keep_warm(self: &Arc<Self>, warm: bool) {
        DaemonSliderHub::set_keep_warm(self, warm);
    }

    pub fn stop_daemon_now(&self) {
        self.daemon_hub.stop_daemon_now();
    }

    pub fn queue_backlight(self: &Arc<Self>, val: i32, commit_sync: bool) {
        DaemonSliderHub::queue_backlight(self, val, commit_sync);
    }

    pub fn queue_volume(self: &Arc<Self>, val: i32) {
        DaemonSliderHub::queue_volume(self, val);
    }

    pub fn queue_step_backlight(self: &Arc<Self>, delta: i32) {
        DaemonSliderHub::queue_step_backlight(self, delta);
    }

    pub(crate) fn adb_path(&self) -> &Path {
        &self.adb_path
    }

    pub(crate) fn system_edge_cmd(&self, addr: &str, side: &str) -> Option<String> {
        let epoch = self.device_epoch();
        let inner = format!(
            "CLASSPATH=/data/local/tmp/MiTVEdge.jar /system/bin/app_process /data/local/tmp MiTVEdge {}",
            side
        );
        self.su_mode(addr, epoch).wrap_system_cmd(&inner)
    }

    pub(crate) fn tv_address(&self) -> String {
        self.cfg.lock().map(|c| c.tv_address.clone()).unwrap_or_default()
    }

    fn tv_monitor_hint(&self) -> String {
        self.cfg
            .lock()
            .map(|c| c.tv_monitor_hint.clone())
            .unwrap_or_else(|_| "Mi Monitor".to_string())
    }

    pub fn run_adb(&self, args: &[&str], timeout_ms: u64) -> (i32, String, String) {
        self.transport.run_adb(args, timeout_ms)
    }

    pub fn shell(&self, cmd: &str, timeout_ms: u64) -> (i32, String, String) {
        self.shell_at(&self.tv_address(), cmd, timeout_ms)
    }

    pub(crate) fn shell_at(&self, addr: &str, cmd: &str, timeout_ms: u64) -> (i32, String, String) {
        self.transport.shell_at(addr, cmd, timeout_ms)
    }

    pub(crate) fn disconnect_addr(&self, addr: &str) {
        self.transport.disconnect_raw(addr, 1000);
    }

    pub(crate) fn is_device_online(&self, addr: &str) -> bool {
        !addr.trim().is_empty() && self.transport.query_state(addr, 600) == DeviceState::Device
    }

    /// Polls `get-state` briefly after `adb connect` so wireless ADB has time to finish
    /// its asynchronous handshake from `offline` -> `device` instead of failing at 0ms.
    fn wait_until_device(&self, addr: &str, max_wait_ms: u64) -> DeviceState {
        let deadline = Instant::now() + Duration::from_millis(max_wait_ms);
        loop {
            let rem_ms = deadline.saturating_duration_since(Instant::now()).as_millis() as u64;
            let st = self.transport.query_state(addr, rem_ms.clamp(250, 1000));
            if matches!(st, DeviceState::Device | DeviceState::Unauthorized)
                || Instant::now() >= deadline
            {
                return st;
            }
            std::thread::sleep(Duration::from_millis(120));
        }
    }

    /// Lightweight one-shot ADB probe used by LAN scanning: disconnects failed/unauthorized
    /// candidates so unreachable or proxy-intercepted IPs never accumulate as zombies in ADB server.
    pub(crate) fn probe_adb_addr(&self, addr: &str) -> bool {
        if self.transport.query_state(addr, 800) == DeviceState::Device {
            return true;
        }
        let (out, err) = self.transport.connect_raw(addr, 2000);
        if connect_succeeded_text(&out, &err) {
            let st = self.wait_until_device(addr, 450);
            if st == DeviceState::Device {
                return true;
            }
            self.transport.disconnect_raw(addr, 800);
            diag_log!("ADB", "probe {} post-state={} (disconnected)", addr, st.as_str());
            return false;
        }
        let combined = format!("{} {}", out, err).to_ascii_lowercase();
        if combined.contains("authenticate") || combined.contains("timeout") {
            self.transport.disconnect_raw(addr, 800);
        }
        false
    }

    pub fn test_connect(&self, addr: &str) -> bool {
        if self.transport.query_state(addr, 1500) == DeviceState::Device {
            return true;
        }
        let (out, err) = self.transport.connect_raw(addr, 3500);
        if connect_succeeded_text(&out, &err) {
            let st2 = self.wait_until_device(addr, 800);
            if st2 == DeviceState::Device {
                return true;
            }
            // Stale half-open / `offline` socket in ADB server: disconnect and retry once cleanly.
            // Never disconnect-retry on `unauthorized`, which would dismiss/re-prompt the TV pairing dialog.
            if st2 != DeviceState::Unauthorized {
                diag_log!(
                    "ADB",
                    "connect {} post-state={}, retrying after disconnect",
                    addr,
                    st2.as_str()
                );
                self.transport.disconnect_raw(addr, 1200);
                let (out2, err2) = self.transport.connect_raw(addr, 3000);
                if connect_succeeded_text(&out2, &err2) {
                    let st3 = self.wait_until_device(addr, 800);
                    if st3 == DeviceState::Device {
                        return true;
                    }
                    diag_log!("ADB", "connect {} retry post-state={}", addr, st3.as_str());
                }
            } else {
                diag_log!("ADB", "connect {} post-state=unauthorized", addr);
            }
            return false;
        }
        diag_log!(
            "ADB",
            "connect {} failed: {} {}",
            addr,
            out.trim(),
            err.trim()
        );
        false
    }

    /// Drops zombie persistent ADB pipes (e.g. after PC sleep/resume or Wi-Fi drop)
    /// so subsequent commands reconnect cleanly without hanging on dead sockets.
    pub fn reset_stale_connections(&self) {
        self.shell_hub.stop_sync();
        self.jars.reset();
        self.daemon_hub.reset_and_stop();
        self.su.clear();
    }

    /// Forces a fresh wireless ADB session: if `get-state` is not `device`, runs `adb disconnect`
    /// first to clear Windows half-open/offline TCP sockets before reconnecting.
    pub fn reconnect_force(&self) -> bool {
        let addr = self.tv_address();
        if addr.is_empty() {
            return false;
        }
        if self.transport.query_state(&addr, 1500) == DeviceState::Device {
            let (rc, echo_out, _) = self.shell_at(&addr, "echo ok", 2000);
            if rc == 0 && echo_out.trim() == "ok" {
                return true;
            }
        }
        self.transport.disconnect_raw(&addr, 1500);
        let (out, err) = self.transport.connect_raw(&addr, 3500);
        if connect_succeeded_text(&out, &err) {
            return self.wait_until_device(&addr, 800) == DeviceState::Device;
        }
        diag_log!(
            "ADB",
            "reconnect_force {} failed: {} {}",
            addr,
            out.trim(),
            err.trim()
        );
        false
    }

    pub fn query_focus(&self) -> Option<Focus> {
        let (rc, out, _) = self.shell(FOCUS_PROBE, 2500);
        if rc == 0 { parse_focus(&out) } else { None }
    }

    /// Probes live TV focus AND `mitv.tvplayer.hdmi.last.source` in a single shell call bound to
    /// `(addr, epoch)`, caching any recognized DP/HDMI input so `PcSource::Auto` stays consistent
    /// even when the user switches via global hotkey before ever opening the flyout.
    pub(crate) fn probe_focus_and_remember_at(
        &self,
        addr: &str,
        epoch: u64,
    ) -> Result<Option<Focus>, String> {
        let (live_addr, dp, h1, h2) = self
            .cfg
            .lock()
            .map(|c| (c.tv_address.clone(), c.dp_input, c.hdmi1_input, c.hdmi2_input))
            .map_err(|_| "无法读取信号源配置".to_string())?;
        if self.device_epoch() != epoch || !live_addr.trim().eq_ignore_ascii_case(addr.trim()) {
            return Err("电视地址已变更，请重新切换".to_string());
        }
        let cmd = source::status_probe();
        let (rc, out, _) = self.shell_at(addr, &cmd, 2500);
        if self.device_epoch() != epoch
            || !self.tv_address().trim().eq_ignore_ascii_case(addr.trim())
        {
            return Err("电视地址已变更，请重新切换".to_string());
        }
        if rc != 0 {
            return Ok(None);
        }
        if let Some(ext) =
            source::last_input(&out).and_then(|id| map_input_id_to_source(id, dp, h1, h2))
        {
            self.remember_external_source_for(addr, epoch, ext);
        }
        Ok(parse_focus(&out))
    }

    fn build_status_query_cmd(need_bl: bool, need_vol: bool) -> String {
        let mut cmd = source::status_probe();
        if need_bl {
            cmd.push_str("; \
             echo BL=$(su 1000 -c 'CLASSPATH=/data/local/tmp/MtkDirectTool.jar /system/bin/app_process /data/local/tmp MtkDirectTool get g_disp__disp_back_light' 2>/dev/null | grep -oE '[0-9]+$' | tail -n 1)");
        }
        if need_vol {
            cmd.push_str("; \
             echo VOL=$(cmd media_session volume --stream 3 --get 2>/dev/null | grep -oE 'volume is [0-9]+' | grep -oE '[0-9]+')");
        }
        cmd
    }

    pub fn query_status(&self) -> DeviceStatus {
        let mut st = DeviceStatus::default();
        let epoch = self.device_epoch();
        let addr = self.tv_address();
        if addr.trim().is_empty() || !self.test_connect(&addr) {
            return st;
        }
        if self.device_epoch() != epoch || !self.tv_address().trim().eq_ignore_ascii_case(addr.trim())
        {
            return DeviceStatus::default();
        }
        st.connected = true;
        self.ensure_jars_deployed();

        // Snapshot backlight probe eligibility before querying the TV. A probe can only update
        // the cache if no backlight write was queued or in-flight at start and none arrived or
        // completed before commit.
        let bl_probe = self.daemon_hub.begin_backlight_probe();

        let mode = self.su_mode(&addr, epoch);
        let warm = self.daemon_hub.query_slider_status(self, &addr, epoch, bl_probe, mode);
        if let Some(bl) = warm.backlight {
            st.backlight = Some(bl);
        }
        if let Some(vol) = warm.volume {
            st.volume = Some(vol);
        }
        let mut got_raw_bl = warm.got_raw_bl;

        if self.device_epoch() != epoch || !self.tv_address().trim().eq_ignore_ascii_case(addr.trim())
        {
            return DeviceStatus::default();
        }

        // On userdebug the standalone MTK reader can hang indefinitely (issue #3).
        let use_mtk = !got_raw_bl && mode == SuMode::Legacy;
        let cmd = Self::build_status_query_cmd(use_mtk, st.volume.is_none());

        let (rc, out, err) = self.shell_at(&addr, &cmd, 4500);
        if rc != 0 {
            if rc < 0 {
                // Local ADB server had a stale `device` cache while the live transport failed.
                diag_log!("ADB", "query_status transport failure rc={} err={}", rc, err.trim());
                st.connected = false;
            }
            return st;
        }
        if self.device_epoch() != epoch || !self.tv_address().trim().eq_ignore_ascii_case(addr.trim())
        {
            return DeviceStatus::default();
        }

        for raw in out.lines() {
            let line = raw.trim();
            if let Some(v) = line.strip_prefix("BL=") {
                if let Ok(n) = v.trim().parse::<i32>() {
                    if (0..=100).contains(&n) {
                        got_raw_bl = true;
                        st.backlight = self.daemon_hub.cache_backlight_if_fresh(n, bl_probe);
                    }
                }
            } else if let Some(v) = line.strip_prefix("VOL=") {
                if let Ok(n) = v.trim().parse::<i32>() {
                    if (0..=100).contains(&n) {
                        st.volume = Some(n);
                    }
                }
            }
        }

        let (dp, h1, h2) = self
            .cfg
            .lock()
            .map(|c| (c.dp_input, c.hdmi1_input, c.hdmi2_input))
            .unwrap_or((29, 23, 24));

        let last_ext = source::last_input(&out).and_then(|id| map_input_id_to_source(id, dp, h1, h2));
        if let Some(ext) = last_ext {
            self.remember_external_source_for(&addr, epoch, ext);
        }

        st.active_source = match parse_focus(&out) {
            Some(Focus::TV) => SignalSource::TvSystem,
            Some(Focus::External) => last_ext.unwrap_or(SignalSource::Unknown),
            None => SignalSource::Unknown,
        };

        // Rootless DDC/CI backlight readout fallback when TV is unrooted and displaying PC input
        if !got_raw_bl
            && st.backlight.is_none()
            && st.active_source != SignalSource::TvSystem
            && self.device_epoch() == epoch
            && self.tv_address().trim().eq_ignore_ascii_case(addr.trim())
        {
            let hint = self.tv_monitor_hint();
            if let Some(bl) = crate::ddc::get_brightness(&hint) {
                st.backlight = self.daemon_hub.cache_backlight_if_fresh(bl, bl_probe);
            }
        }

        st
    }

    pub fn start_persistent_shell_async(self: &Arc<Self>) {
        FastShellHub::start_async(self);
    }

    pub fn stop_persistent_shell_async(self: &Arc<Self>) {
        FastShellHub::stop_async(self);
    }

    pub fn send_tv_key_fast(self: &Arc<Self>, keycode: i32) {
        self.shell_hub
            .send_fast(format!("cmd input keyevent {}", keycode));
    }

    pub fn trigger_voice_assistant(self: &Arc<Self>) {
        self.shell_hub.send_fast(
            "am start-service -n com.xiaomi.voicecontrol/.VoiceControlService -a com.xiaomi.mitv.voice.ONBOARD_MIC_START >/dev/null 2>&1"
                .to_string(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use transport::FakeAdbTransport;

    pub(super) fn make_test_controller(fake: Arc<FakeAdbTransport>) -> DeviceController {
        let mut cfg = AppConfig::defaults_with_path(PathBuf::new());
        cfg.tv_address = "192.168.1.200:5555".to_string();
        DeviceController::with_transport(
            PathBuf::from("nonexistent_adb.exe"),
            PathBuf::from("nonexistent_assets"),
            Arc::new(Mutex::new(cfg)),
            fake,
        )
    }

    #[test]
    fn test_connect_waits_for_wireless_handshake_and_preserves_unauthorized_prompt() {
        // 1. Transitions offline -> device during handshake without disconnecting
        let fake_ok = Arc::new(FakeAdbTransport::new(
            vec![DeviceState::Offline, DeviceState::Offline, DeviceState::Device],
            vec![("connected to 192.168.1.200:5555", "")],
            vec![],
        ));
        let dev_ok = make_test_controller(Arc::clone(&fake_ok));
        assert!(dev_ok.test_connect("192.168.1.200:5555"));
        assert!(fake_ok.disconnects.lock().unwrap().is_empty());

        // 2. Unauthorized stops immediately without disconnect-retrying (preserves TV dialog)
        let fake_unauth = Arc::new(FakeAdbTransport::new(
            vec![DeviceState::Unknown, DeviceState::Unauthorized],
            vec![("connected to 192.168.1.200:5555", "")],
            vec![],
        ));
        let dev_unauth = make_test_controller(Arc::clone(&fake_unauth));
        assert!(!dev_unauth.test_connect("192.168.1.200:5555"));
        assert!(fake_unauth.disconnects.lock().unwrap().is_empty());
    }

    #[test]
    fn reconnect_force_waits_for_wireless_handshake_instead_of_0ms_fail() {
        let fake = Arc::new(FakeAdbTransport::new(
            vec![DeviceState::Offline, DeviceState::Offline, DeviceState::Device],
            vec![("connected to 192.168.1.200:5555", "")],
            vec![],
        ));
        let dev = make_test_controller(Arc::clone(&fake));
        assert!(dev.reconnect_force());
        assert_eq!(fake.disconnects.lock().unwrap().len(), 1);
    }

    #[test]
    fn probe_adb_addr_disconnects_auth_failure_and_timeout_zombies() {
        let fake = Arc::new(FakeAdbTransport::new(
            vec![DeviceState::Unknown, DeviceState::Unknown],
            vec![
                ("failed to authenticate to 192.168.1.50:5555", ""),
                ("", "timeout"),
            ],
            vec![],
        ));
        let dev = make_test_controller(Arc::clone(&fake));
        assert!(!dev.probe_adb_addr("192.168.1.50:5555"));
        assert!(!dev.probe_adb_addr("192.168.1.51:5555"));
        assert_eq!(
            *fake.disconnects.lock().unwrap(),
            vec!["192.168.1.50:5555", "192.168.1.51:5555"]
        );
    }

    #[test]
    fn userdebug_status_skips_hanging_mtk_tool_and_keeps_volume() {
        let fake = Arc::new(FakeAdbTransport::new(
            vec![DeviceState::Device],
            vec![],
            vec![
                (0, "", ""), // JAR inventory
                (1, "", "su: failed to exec -c: Permission denied"),
                (0, "uid=1000(system) gid=1000(system)", ""),
                (0, "VOL=20\n", ""),
            ],
        ));
        let dev = make_test_controller(Arc::clone(&fake));
        let st = dev.query_status();
        let cmds = fake.shell_cmds.lock().unwrap();
        assert!(!cmds.iter().any(|cmd| cmd.contains("MtkDirectTool get")));
        assert_eq!(cmds[1], "su 1000 -c 'id'");
        assert_eq!(cmds[2], "su 1000 sh -c 'id'");
        assert_eq!(st.volume, Some(20));
        assert!(st.connected);
    }

    #[test]
    fn query_status_clears_connected_when_live_shell_fails_on_stale_cache() {
        let fake = Arc::new(FakeAdbTransport::new(
            vec![DeviceState::Device],
            vec![],
            vec![(0, "", ""), (127, "", "su: not found"), (-1, "", "timeout")],
        ));
        let dev = make_test_controller(fake);
        let st = dev.query_status();
        assert!(!st.connected);
    }

    #[test]
    fn switch_source_confirms_live_focus_and_updates_auto_pc_source() {
        let fake = Arc::new(FakeAdbTransport::new(
            vec![],
            vec![],
            vec![
                (0, "Starting: Intent", ""),
                (
                    0,
                    "SRC=23\nDisplay #0:\nmCurrentFocus=Window{u0 com.xiaomi.mitv.tvplayer/.ExternalSourceActivity}",
                    "",
                ),
            ],
        ));
        let dev = make_test_controller(fake);
        assert_eq!(dev.resolve_pc_source(), SignalSource::Dp);
        dev.switch_source("192.168.1.200:5555", SignalSource::Hdmi1)
            .expect("HDMI1 switch should confirm");
        assert_eq!(dev.resolve_pc_source(), SignalSource::Hdmi1);
    }

    #[test]
    fn external_source_cache_is_isolated_per_tv_address_and_rejects_stale_updates() {
        let fake = Arc::new(FakeAdbTransport::new(vec![], vec![], vec![]));
        let dev = make_test_controller(fake);
        let epoch_a = dev.device_epoch();

        dev.remember_external_source_for("192.168.1.200:5555", epoch_a, SignalSource::Hdmi2);
        assert_eq!(dev.resolve_pc_source(), SignalSource::Hdmi2);

        // Same-TV reconnect must keep the cached external source
        dev.reset_stale_connections();
        assert_eq!(dev.resolve_pc_source(), SignalSource::Hdmi2);

        // Switching TvAddress isolates the cache immediately and rejects stale writes for TV A
        {
            let mut cfg = dev.cfg.lock().unwrap();
            cfg.tv_address = "192.168.1.201:5555".to_string();
        }
        dev.on_address_changed();
        let epoch_b = dev.device_epoch();
        assert_ne!(epoch_a, epoch_b);
        assert_eq!(dev.resolve_pc_source(), SignalSource::Dp);

        // Stale epoch/address auto-return query must abort instead of cross-switching TV B
        assert!(dev
            .resolve_pc_source_or_query_at("192.168.1.200:5555", epoch_a)
            .is_err());

        dev.remember_external_source_for("192.168.1.200:5555", epoch_a, SignalSource::Hdmi1);
        assert_eq!(dev.resolve_pc_source(), SignalSource::Dp);

        dev.remember_external_source_for("192.168.1.201:5555", epoch_b, SignalSource::Hdmi1);
        assert_eq!(dev.resolve_pc_source(), SignalSource::Hdmi1);
    }

    #[test]
    fn probe_focus_and_remember_caches_external_input_for_auto_return() {
        let fake = Arc::new(FakeAdbTransport::new(
            vec![],
            vec![],
            vec![
                (
                    0,
                    "SRC=24\nDisplay #0:\nmCurrentFocus=Window{u0 com.xiaomi.mitv.tvplayer/.ExternalSourceActivity}",
                    "",
                ),
                (
                    0,
                    "SRC=24\nDisplay #0:\nmCurrentFocus=Window{u0 app.aerial.launcher/.MainActivity}",
                    "",
                ),
            ],
        ));
        let dev = make_test_controller(fake);
        let epoch = dev.device_epoch();
        assert_eq!(dev.resolve_pc_source(), SignalSource::Dp);

        assert_eq!(
            dev.probe_focus_and_remember_at("192.168.1.200:5555", epoch),
            Ok(Some(Focus::External))
        );
        // Remembered HDMI 2 from SRC=24 so subsequent Ctrl+Alt+D returns to HDMI 2 in Auto mode
        assert_eq!(dev.resolve_pc_source(), SignalSource::Hdmi2);

        assert_eq!(
            dev.probe_focus_and_remember_at("192.168.1.200:5555", epoch),
            Ok(Some(Focus::TV))
        );

        // Stale epoch is rejected cleanly
        assert!(dev
            .probe_focus_and_remember_at("192.168.1.200:5555", epoch.wrapping_add(1))
            .is_err());
    }

    #[test]
    fn status_query_cmd_only_appends_missing_fields() {
        let both = DeviceController::build_status_query_cmd(true, true);
        assert!(both.contains("MtkDirectTool get"));
        assert!(both.contains("cmd media_session volume"));

        let bl_only = DeviceController::build_status_query_cmd(true, false);
        assert!(bl_only.contains("MtkDirectTool get"));
        assert!(!bl_only.contains("cmd media_session volume"));

        let vol_only = DeviceController::build_status_query_cmd(false, true);
        assert!(!vol_only.contains("MtkDirectTool get"));
        assert!(vol_only.contains("cmd media_session volume"));

        let neither = DeviceController::build_status_query_cmd(false, false);
        assert!(!neither.contains("MtkDirectTool get"));
        assert!(!neither.contains("cmd media_session volume"));
    }
}
