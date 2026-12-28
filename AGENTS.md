# AGENTS.md — MiKVM Maintenance & Engineering Guide

> This file is the canonical context handoff for AI coding agents and maintainers working on **MiKVM** across sessions. Read this before modifying Win32 hooks, direct `scrcpy-server` protocol, `MiTVEdge` / `MiTVDaemon`, GDI+ UI, or release workflows.

---

## 1. Project Identity & Design Invariants

- **Project**: `MiKVM` (`https://github.com/Reeeabc/MiKVM`, MIT License, owner `Reeeabc`)
- **Target Device**: Redmi Display G Pro 27U (`MiTV-MFFU1`, codename `beekeeper`, MT9655 SoC, HyperOS TV / Android 14). Also compatible with other Xiaomi/Redmi HyperOS / MIUI TV displays via configurable `DpInput / Hdmi1Input / Hdmi2Input`.
- **Tech Stack**: Pure **Rust** + native **Win32 / GDI+ / DWM / Raw Input / QueryDisplayConfig** with a single crate dependency (`windows-sys = "0.59"`). Direct TCP client to `scrcpy-server` (no `scrcpy.exe`, SDL3, or FFmpeg process!).
- **Non-Negotiable Quality Targets**:
  - **Zero external runtime dependencies** (only built-in Windows system DLLs — never link MinGW runtime DLLs, VC++ redist, `.NET`, or WebView2).
  - **Ultra-small binary**: ~600 KB stripped LTO release `.exe` (`opt-level = "z"`, `lto = true`, `codegen-units = 1`, `panic = "abort"`, `strip = true`).
  - **Ultra-low memory**: ~3–6 MB steady-state Private Working Set, **0% idle CPU**, **0 extra idle child processes** on both PC and TV.

---

## 2. Build, Test & Release Commands

> If a gitignored `AGENTS.local.md` exists in the repository root, read it first for local machine toolchain paths and environment overrides.

### Build & Test `MiKVM.exe` (Windows — MSVC or MinGW/GNU)
```powershell
cargo test --locked
cargo test --locked --test win32_integration -- --ignored --test-threads=1
cargo build --release --locked
Copy-Item "target\release\MiKVM.exe" ".\MiKVM.exe" -Force
# Verify zero non-system DLL dependencies (MinGW objdump or MSVC dumpbin /dependents):
objdump -p ".\MiKVM.exe" | Select-String "DLL Name"
```
Expected DLL list ONLY (Windows system DLLs): `advapi32`, `api-ms-win-core-synch-l1-2-0`, `api-ms-win-shcore-scaling-l1-1-1`, `dwmapi`, `gdi32`, `gdiplus`, `KERNEL32`, `msvcrt`, `ntdll`, `ole32`, `shell32`, `user32`, `ws2_32`.
MSVC builds use `+crt-static` in `.cargo/config.toml`. CI checks the actual MSVC binary with `dumpbin /dependents` before packaging. A clean GNU build alone cannot confirm the release DLL list.

### Rebuild `assets/MiTVDaemon.jar` or `assets/MiTVEdge.jar`
Compile with Java 8 bytecode (`javac --release 8 -d target\dex_tmp\out assets\<Name>.java`; for `MiTVEdge.java`, pass `-sourcepath target\dex_tmp\stubs` with compile-only `android.content.{Context,ContextWrapper,ContentResolver,IContentProvider,AttributionSource}` stubs), then `Set-Location target\dex_tmp\out` and run `java -cp ..\dalvik-dx.jar com.android.dx.command.Main --dex --no-strict --output=...\assets\<Name>.jar <Name>*.class` (excluding `android/` stub classes; keep temporary `dalvik-dx-9.0.0_r3.jar` inside `target/dex_tmp/` and delete `target/dex_tmp/` immediately afterward). Note that `ensure_jars_deployed()` compares file size (`wc -c`) so changed jar sizes auto-push to the TV on connect.

### Release Process (GitHub Actions)
- Pushing any `v*` tag (create with `git tag -a vX.Y.Z --cleanup=verbatim -F <notes.txt> && git push origin vX.Y.Z`) triggers `.github/workflows/release.yml` on `windows-latest` (MSVC).
- **Release Title & Notes Style Convention**:
  - Keep the GitHub Release title strictly as pure **`vX.Y.Z`** (enforced automatically by `name: ${{ github.ref_name }}`); any tag summary line is automatically placed as `## <summary>` at the top of Release Notes.
  - Keep Release Notes **clean, concise, and user-facing** (crisp highlights + download guide; avoid verbose low-level implementation details — they are also fetched directly into the in-app update dialog via `releases.atom`, which truncates at 12 lines / 520 chars).
- Automatically produces and attaches to GitHub Releases:
  - `MiKVM-windows-x64-full.zip` (bundles pinned & SHA-256 verified official `adb` + `scrcpy-server` under `scrcpy/`)
  - `MiKVM-windows-x64-lite.zip` (~200 KB compressed archive containing ~600 KB `MiKVM.exe` + 3 active `assets/*.jar` + docs)
  - `Fcitx5TvFix-v1.0.1.apk` (optional HyperOS TV Xposed/Vector module for Fcitx5 Android)
  - `SHA256SUMS.txt`
- `build.rs` embeds `assets/app.manifest` (ComCtl32 v6 + PerMonitorV2 DPI) via `windres` (GNU) or `rc` (MSVC).

---

## 3. Repository & Module Map

```text
MiKVM/
├── Cargo.toml / Cargo.lock        # Package & locked dependency manifest; windows-sys scoped under [target.'cfg(windows)'.dependencies]
├── build.rs                       # Embeds assets/app.manifest (ComCtl32 v6 + PerMonitorV2)
├── .agents/skills/                # Project-level engineering skills (19: tdd, codebase-design, diagnosing-bugs, code-review, domain-modeling, grilling, improve-codebase-architecture, architect, arena, blast-radius, how, why, interrogate, unslop, and 5 principle-* skills)
├── assets/
│   ├── app.manifest               # Win11 visual styles + PerMonitorV2 DPI manifest
│   ├── MiTVDaemon.java / .jar     # ~3.4 KB on-demand stdin/stdout TV daemon (6–9ms backlight/volume)
│   ├── MiTVEdge.java / .jar       # ~10.0 KB self-contained rootless 3px TV edge hover sensor (Phase 2, Android 10–15+, trailing flush)
│   ├── MtkDirectTool.jar          # Fallback MTK hardware backlight tool (MIT, Mimonitor_Toolbox)
│   └── VolDirectTool.jar          # Legacy archived volume tool (MIT; no longer deployed or packaged, replaced by `cmd media_session volume`)
├── docs/
│   ├── ARCHITECTURE.md            # Detailed human-facing architecture & macOS porting guide
│   └── screenshots/               # README showcase media (demo.gif, flyout.jpg, settings-v2.3.jpg, keymap.jpg)
├── extras/
│   ├── Fcitx5TvFix/               # Optional Xposed/Vector module source (API 101 metadata + build.ps1 + verify.ps1) + signed Fcitx5TvFix-v1.0.1.apk (16.6 KB)
│   └── scoop/mikvm.json           # Scoop package manifest template with autoupdate & SHA256SUMS support
├── .github/
│   ├── ISSUE_TEMPLATE/bug_report.yml  # User-facing GitHub Bug Report form (guides attaching mikvm.log)
│   └── workflows/release.yml      # Least-privilege SHA-pinned CI: Windows unit tests (159) + serial Win32 desktop integration tests (3), version/manifest/DLL/scrcpy SHA-256 & Fcitx5TvFix APK cert/source-parity gates, tag-only release + SLSA provenance attestations
├── tests/
│   └── win32_integration.rs       # Independent serial opt-in (#[ignore]) Win32 desktop integration suite (--ignored --test-threads=1): real clipboard privacy filtering (with non-plain clipboard clobber guard), real MiKVM.exe apply_update.ps1 ready-handshake E2E (25s bounded timeout), and WH_KEYBOARD_LL + SendInput smoke test
└── src/
    ├── main.rs                    # Single-instance (+ Local\MiKVM_Test_* test-only isolation & auto-exit hook), TaskbarCreated tray recovery, IsDialogMessageW, WM_INPUT/DISPLAY/TIMER/POWER/SETTING hub
    ├── diag.rs                    # Default-on rotating diagnostic logger (DebugLog=True / --debug-log -> mikvm.log) + OnceLock lock-free panic hook
    ├── config.rs                  # config.ini atomic/hardlink-safe loader/saver, portable or %LOCALAPPDATA%\MiKVM fallback, theme query, autostart
    ├── sys_dll.rs                 # Shared System32-only dynamic DLL loader (`LoadLibraryExW(LOAD_LIBRARY_SEARCH_SYSTEM32)` + RAII `FreeLibrary`)
    ├── ddc.rs                     # Optional DDC/CI VCP 0x10 fallback via dynamic dxva2.dll (DDC-capable monitors only; 27U MT9655 lacks DDC/CI)
    ├── lan_scan.rs                # Concurrent /24 LAN port-5555 ADB scanner via dynamic iphlpapi.dll + 24-byte ADB CNXN check + single-flight CAS rediscovery
    ├── adb_proto.rs               # Direct TCP client for local ADB server (127.0.0.1:5037: get-state, connect, disconnect, shell,v2 with total cap)
    ├── adb.rs                     # Deep DeviceController facade (8 cohesive fields, centralized adb_path() accessor, handshake/status/MIN_BACKLIGHT=1)
    ├── adb/                       # Private ADB ownership hubs & adapters
    │   ├── transport.rs           # Internal AdbTransport seam (LiveAdbTransport: 5037 direct + Stdio::null start-server + bounded adb.exe; FakeAdbTransport)
    │   ├── shell.rs               # FastShellHub: persistent adb shell, TrackedChild shadow kill handle, 1.2s Condvar stdin write watchdog
    │   ├── daemon.rs              # DaemonSliderHub: on-demand MiTVDaemon (stderr capture on failure), shadow daemon_child kill handle, address-scoped backoff, coalescing slider worker
    │   ├── deploy.rs              # JarDeployer: bounded, size-checked staging for the 3 active helper JARs and scrcpy-server
    │   ├── source.rs              # One-shot input switch and bounded live focus verification (`parse_focus`)
    │   └── su.rs                  # Read-only SU syntax detector (`Legacy` `su 1000 -c` vs `Aosp` `su 1000 sh -c` vs `Unavailable`) cached per `(addr, epoch)`
    ├── update/                    # On-demand manual update checker & verified atomic self-updater
    │   ├── mod.rs                 # Public update entrypoints & check_latest_release orchestration
    │   ├── http.rs                # Dynamically loaded System32 winhttp.dll client with strict trusted-GitHub redirect validation
    │   ├── release.rs             # Pure in-memory SemVer, JSON, Atom feed, and release-notes parsing
    │   ├── install.rs             # Pure Rust SHA-256, staging reparse-point validation, ready-handshake marker & updater launch
    │   └── script.rs              # Standalone APPLY_UPDATE_SCRIPT (`MIKVM_UPDATE_READY_FILE`, zero crate::* deps, shared with win32_integration)
    ├── scrcpy_proto.rs            # Non-blocking async TCP client (WriteQueue + 1.2s write timeout + DisconnectNotifier + close_sync/Drop), UHID mouse
    ├── scrcpy_proto/server_log.rs # Bounded PID-correlated scrcpy-server & Android exception log analyzer (max 4 lines / 200 chars)
    ├── display.rs                 # QueryDisplayConfig topology (cross-GPU RECT dedup), overlap seam_span, Xiaomi EDID 0xA961, private DisplayBackend seam, lid/sleep/resume & deferred Extend restore
    ├── clipboard.rs / clipboard/win32.rs # Win32 CF_UNICODETEXT sync (owner HWND + retry), pure ClipboardPrivacyFlags filtering & ClipboardSyncGuard PC<->TV loopback debounce
    ├── takeover/                  # Modular 4-state multi-screen KVM subsystem
    │   ├── mod.rs                 # UI-thread TakeoverSession (`TAKEOVER_UI` + re-entrant queue), `enter_mode`, cursor/focus/clipboard orchestration
    │   ├── display_lifecycle.rs   # DisplayLifecycle state machine (DisplayBackend seam), DisplayTimerAction, TvEdgeSide auto-persistence
    │   ├── connect.rs             # Background ControlStarter, StartControlParams, run_start_control_blocking, recovery worker, publish_client & claim_disconnect
    │   ├── state.rs               # Shared lock-free atomics, TakeoverMode, TvStripSide, HELD_MODS (incl. MOD_WIN), SWALLOWED_VKS bitset
    │   ├── hooks.rs               # Thin WH_KEYBOARD_LL / WH_MOUSE_LL shells over pure keyboard/mouse hook state machines (zero-I/O dead-channel bailout), Win32 VK->Android mapping, WM_INPUT, SendInput flush, StickyKeysGuard
    │   ├── edge.rs                # PC elastic edge trigger (with ghost overlap guard), async TvEdgeSensor (MiTVEdge), 3.0x primed alignment
    │   └── dp_watcher.rs          # Killable persistent adb shell watcher (3s per-probe timeout) for DP / HDMI input changes
    ├── keymap.rs                  # KeyChord, KeyAction (12 actions incl. ToggleFocus), parser/formatter, presets 1/2
    ├── keymap_ui.rs               # Native Win32 click-to-record shortcut editor (multi-monitor & WM_DPICHANGED aware)
    ├── flyout.rs                  # Double-buffered GDI+ Win11 rounded flyout (Light/Dark theme auto-sync, MIN_BACKLIGHT=1 floor)
    ├── gdi.rs                     # GDI+ lifecycle guard, ThemePalette, custom vector icons, DWM dark titlebar, WM_DPICHANGED relayout helper
    └── settings_ui/               # Native Win32 ADB, PC return source, edge resistance, logs, updates & WM_DPICHANGED dialog
        ├── mod.rs                 # UI-thread SETTINGS_STATE, window class lifecycle & per-event settings_wnd_proc handlers
        ├── layout.rs              # Control IDs, styles, populate_controls, pure form validation & scan summary formatting
        └── workers.rs             # Cross-thread Dekker-paired ACTIVE_SETTINGS_HWND, generation/busy guards, unified async completion dispatch
```

---

## 4. Critical Engineering Invariants & Pitfalls (DO NOT BREAK)

1. **Zero `RefCell` Re-entrancy & Zero Cross-Thread UI Mutex Deadlocks (`panic = "abort"` crashes immediately!)**
   - `FLYOUT_STATE`, `SETTINGS_STATE`, `KEYMAP_STATE`, `APP_HOST`, and `TAKEOVER_UI` are `thread_local! { RefCell<Option<...>> }`.
   - **Rule**: NEVER call any Win32 API that synchronously dispatches window messages (`ShowWindow`, `SetWindowPos`, `SetForegroundWindow`, `DestroyWindow`, `ReleaseCapture`, `SetCapture`, `SetWindowTextW`, `Shell_NotifyIconW`, `SetDisplayConfig`, `emit_action`) while holding `.borrow()`, `.borrow_mut()`, or a non-reentrant `Mutex` shared with `host_wnd_proc`. Extract needed fields/handles, drop the borrow, THEN invoke Win32. Re-entrant `TAKEOVER_UI` events are queued into `DEFERRED_TAKEOVER_EVENTS` and drained cleanly on the UI thread.
   - Store UI callbacks (`FlyoutState::on_action`, `SettingsState::on_saved`) as `Arc<dyn Fn(...)>` and clone the `Arc` before dropping the `RefCell` borrow — never extract raw `*const dyn Fn` pointers out of a `RefCell`.

2. **Win32 Window Class Brush Lifetime**
   - Register each window class (`MiKVMSettingsWnd`, `MiKVMKeymapWnd`, `MiKVMEdgeTriggerWnd`, etc.) once via `std::sync::Once` with a permanent class `hbrBackground`. Never delete that class brush in `WM_DESTROY` (only delete per-instance `HFONT` / `WM_CTLCOLOR*` brushes), otherwise reopening a dialog renders with a freed brush.

3. **Direct `scrcpy-server` Control Engine, Zero-Block Async Writer & Modifier Isolation**
   - **NEVER perform blocking TCP I/O, blocking subprocess waits, or long mutex locks on the UI thread or inside low-level hooks!** `ScrcpyControlClient` uses a bounded non-blocking `WriteQueue` (capacity 256, coalescing consecutive `MouseMove` deltas, and retaining critical release events when full) drained by a dedicated writer thread over `Arc<TcpStream>` with a **`1200ms` write timeout** — this prevents `127.0.0.1` `adb forward` TCP Zero-Window Probing from stalling hooks and triggering Windows' 300ms `LowLevelHooksTimeout` eviction.
   - **Exact-once `DisconnectNotifier`**: Both writer errors/timeouts and reader EOF MUST funnel through `DisconnectNotifier::notify_unexpected_disconnect()` + `socket.shutdown(Shutdown::Both)`. Never flip `alive = false` on a write error without invoking `on_disconnect()`, or the reader thread's `alive.swap(false)` will silently swallow `WM_CONTROL_EXITED`!
   - **Lock-free connect & async teardown**: Extract `StartControlParams` via the lock-free cloneable `ControlStarter` and run `TakeoverSession::run_start_control_blocking` off the UI thread. Keep `ScrcpyControlClient::close()` (waits up to 180ms via `Condvar` for writer flush, plus 2s bounded `adb forward --remove`; `stop_for_exit()` uses `close_sync()` + `Drop` safety net), `stop_edge_sensor()`, and `start/stop_persistent_shell_async()` strictly off the UI thread.
   - Swallowing physical `Ctrl`/`Shift`/`Alt` keys in `WH_KEYBOARD_LL` prevents Windows from updating `GetAsyncKeyState`. Therefore `TvFocused`/`TvLocked` MUST track modifiers exclusively via lock-free `HELD_MODS` (`tv_held_mod_mask()` / `android_metastate_from_held()`, including `MOD_WIN`), NEVER reading `GetAsyncKeyState` during TV capture!
   - Conversely, when switching PC → TV via a combo hotkey (e.g., `Ctrl+Alt+S` / `Ctrl+Shift+S`), call `release_pc_modifiers_and_swallow()` (`SendInput(KEYEVENTF_KEYUP)` + `0xFF` Alt/Win menu mask) *before* flipping `MODE_ATOMIC`, otherwise Windows gets stuck with `Ctrl`/`Shift` held down when the user releases the keys while in `TvFocused`!
   - Suppress Windows 5x-Shift StickyKeys popup via `StickyKeysGuard` (`SPI_SETSTICKYKEYS` without registry write) strictly while capturing TV, and restore on standby/exit.
   - Because there is no focus-stealing `scrcpy.exe` window, Windows IMEs are never disturbed (`src/ime.rs` is retired).

4. **Unified `WH_KEYBOARD_LL` / `WH_MOUSE_LL`, `Idle` Bidirectional `RegisterHotKey` & Dead-Channel Bailout**
   - Windows reserves bare `VK_F12` for debuggers and blocks `RegisterHotKey` on it, so active TV capture and `TvStandby` continue using `WH_KEYBOARD_LL` exclusively (never replace TV-session hooks with `RegisterHotKey`).
   - `TvStandby` keeps `WH_KEYBOARD_LL` active *only* for `KeyAction::is_standby_global()` (`ReturnDp` and `ToggleFocus`, also swallowing auto-repeats of held non-modifier trigger keys), passing all other keys straight to Windows; `Idle` uninstalls low-level hooks completely (after briefly draining any still-held exit-hotkey keys via `WM_IDLE_DRAIN_DONE` + `TIMER_IDLE_DRAIN_CLEANUP` safety timeout so long-held `ReturnDp` never leaks bare key repeats into Windows) and registers ONLY the single bidirectional `Key.ReturnDp` chord via Win32 `RegisterHotKey` (`MOD_NOREPEAT`, 0% idle CPU, conflict-checked in `keymap_ui` and skipped in `IS_TEST_INSTANCE`). Pressing it in `Idle` probes live focus + `mitv.tvplayer.hdmi.last.source` (`probe_focus_and_remember_at`): if TV is already active (e.g. via physical remote) and `AutoTakeoverOnTv=True`, it attaches control directly without sending `HOME`; if `AutoTakeoverOnTv=False`, it returns to `PcSource`; otherwise it switches to TV (+ takeover). A 700ms post-return cooldown prevents held-key bounce across `TvFocused -> Idle`, and `swallow_if_physically_down(return_dp_vk)` prevents held-key leak across `Idle -> TvFocused`.
   - **Dead-channel bailout guard**: Before swallowing any PC keystroke or mouse event in `TvFocused`/`TvLocked`, hooks check `is_tv_channel_live_or_bail()` — if `GLOBAL_CLIENT` is missing or `!is_alive()`, they immediately post `WM_CONTROL_EXITED` (once, with `wParam=1` so the UI thread logs the bailout with zero disk I/O inside the hook) and pass the input straight through via `CallNextHookEx` so PC input can never be swallowed into a dead channel!
   - Use lock-free 256-bit `SWALLOWED_VKS` (`[AtomicU64; 4]`) and `try_lock()` inside hook callbacks; NEVER block or call `diag_log!` inside a low-level hook. Include `MOD_WIN` in both `standby_mod_mask()` and `tv_held_mod_mask()` so Windows shortcuts (`Win+Shift+S`, `Win+D`) are never hijacked.
   - **Keydown routing order (`decide_tv_keydown`)**: In `TvFocused`/`TvLocked`, skip repeated modifiers already in `SWALLOWED_VKS`, then match hotkeys FIRST so `action.is_repeatable()` (`VolUp`/`VolDown`/`BrightnessUp`/`BrightnessDown`) auto-repeats cleanly while held; only swallow unmatched already-swallowed keys right before forwarding `ACTION_DOWN` to Android TV (preventing stuck keys when a switch hotkey is held across `TvStandby -> TvFocused`).

5. **Single-Frame Primed Burst PC → TV `y`-Alignment (`3.000x` VelocityControl)**
   - Measured live on Redmi G Pro 27U (Android 14): `XScale = YScale = 1.000`, `PointerVelocityControlParameters(scale=1.0, lowThreshold=500, highThreshold=3000, acceleration=3.0)`, `STOP_TIME = 200ms`.
   - Packet 1 after `>200ms` idle always runs at `1.0x`, while back-to-back packets run at exact linear `3.0x`. Always use `send_primed_mouse_burst(pin_dx, 0, 0, counts)` (Packet 1 pins to edge with `0` vertical delta & primes `VelocityControl`, Packets 2..N move vertically at exact `3.0x` -> `±1px` error across 1080p in 1 VSync frame!).
   - Wi-Fi ADB hover confirmation latency can spike to `62–125ms` — keep `wait_edge_seq` timeout at `160ms` (never shrink below `140ms`).

6. **`MiTVEdge.jar` Self-Contained Rootless Overlay & Anti-Drop Hover Protocol**
   - Under both rootless `uid 2000` (`adb shell` + `appops set com.android.shell SYSTEM_ALERT_WINDOW allow`) and system/root sessions, `MiTVEdge.jar` runs **100% standalone** via `CLASSPATH=/data/local/tmp/MiTVEdge.jar /system/bin/app_process /data/local/tmp MiTVEdge <side>` with zero dependency on `scrcpy-server.jar` internal classes (it ships its own `SafeContentResolver` with a dynamic `IContentProvider` proxy, `ShellContext` with API 31+ `ShellContextApi31` loaded reflectively only when `AttributionSource` exists for Android 10–15+ compatibility, and `ActivityThread` `mBoundApplication` / `mConfigurationController` bootstrap).
   - NEVER throttle away large hover jumps in `MiTVEdge.java`: always emit immediately on `ACTION_HOVER_ENTER` or `|r10k - lastEmittedR10k| >= 60` (using monotonic `System.nanoTime()` for the 16ms sub-threshold throttle, plus a cancellable `Handler.postDelayed` trailing flush so final `< 0.6%` nudges are still delivered and cancelled cleanly on `HOVER_EXIT` / side change / `HIDE`).
   - Cache `last_side` in both Rust `TvEdgeSensor` (using an async non-blocking writer thread and bounded 3.5s `READY` timeout) and Java `updateSideOnMain` (updating `currentSide` only after `wmUpdateView` succeeds) so PC ↔ TV switches never trigger redundant `wmUpdateView` relayouts.

7. **Multi-Monitor Ghost-Screen Handling, Overlap Seam Mapping & `TvEdgeSide` Persistence (`QueryDisplayConfig`)**
   - Redmi G Pro 27U keeps DP HPD continuously active even when switched to Android TV. Use `QueryDisplayConfig(QDC_ONLY_ACTIVE_PATHS)` + explicit `TvMonitorHint` (prioritized over Xiaomi EDID `0xA961` / `"Mi Monitor"`, excluding internal panels `!is_internal`) to separate `visible_pc_monitors` from `tv_ghost_monitor`, deduplicating Clone/Duplicate mode by both `source_key` and desktop `RECT` (cross-GPU iGPU+dGPU safe).
   - `DisplayTopology::seam_span` computes the actual shared overlap interval between the TV ghost screen and all adjacent PC monitors on that seam (handling staggered dual-screen, top/bottom, and 3-screen layouts); both `compute_pc_entry_ratio_10k` and `DisplayTopology::point_on_pc_edge` map strictly against `seam_span`.
   - `persist_detected_edge_side()` auto-saves Extend-mode `TvEdgeSide` to `config.ini` whenever it changes (at startup, on `WM_DISPLAYCHANGE`, and BEFORE `AutoInternalOnTv` collapses to single-screen).
   - **Deferred lid-open Extend restore**: When `AutoInternalOnTv=True` and the user returns to DP or HDMI while the laptop lid is closed, `SavedDisplayConfig::restore_or_defer(false)` preserves the Extend snapshot instead of discarding it, and `TakeoverSession` restores Extend via a debounced `TIMER_DEFERRED_DISPLAY_RESTORE` (650ms initial / 250ms post-`WM_DISPLAYCHANGE` / 1000ms fallback retry) after `LidChanged(true)`. Register `register_lid_notification()` only after `APP_HOST` is populated so closed-lid startup receives initial lid state.
   - **Ghost trigger overlap guard**: `show_edge_trigger_window()` checks `rects_overlap()` and suppresses the invisible topmost ghost window (`LWA_ALPHA = 1`, non-click-through) if it ever intersects a visible PC monitor (prevents eating PC clicks during transient `SetDisplayConfig` races in `AutoInternalOnTv=True` mode).
   - Always position flyout / Settings / Keymap dialogs via `visible_work_area_for_cursor(...)` so UI never pops onto the invisible 27U primary ghost screen.

8. **PC Return Source, External Input Watcher, Device Rediscovery & `MiTVDaemon.jar` Lifecycle**
   - `Key.ReturnDp` and the tray's return action both use `PcSource` (`Auto`, `Dp`, `Hdmi1`, `Hdmi2`). In `Auto`, the UI uses the last known external input or DP. If the cache is empty, the worker calls `resolve_pc_source_or_query()` to check the TV's last input before falling back to DP. Explicit flyout input buttons bypass this choice.
   - On a single panel, prepare control before HOME when auto-takeover is enabled. With a visible PC screen, switch first and allow a tray retry. Wait for live source confirmation before publishing a new capture session. Never replay shell commands on a lost acknowledgement or missing exit packet.
   - `start_dp_return_watcher()` reuses a killable persistent `adb shell` stream (`DpWatchHandle`, auto-respawning after pipe drops with a 3s per-probe timeout) to detect `ExternalSourceActivity` for any DP or HDMI input, tagging `WM_DP_RETURNED` with a dedicated `watch_gen` (decoupled from `recovery_gen` so failed retry attempts never disable the active watcher). `WM_DP_RETURNED` ends control and refreshes status without issuing another source switch.
   - A failed first status refresh can trigger one automatic LAN scan per launch (`STARTUP_AUTO_SCAN_DONE`). `REDISCOVER_IN_PROGRESS` (owned via RAII guard inside `lan_scan::rediscover_xiaomi_tv()`) prevents overlapping scans across refresh, source-switch, and recovery threads, and `apply_rediscovered_address` uses `expected_old_addr` CAS so manual Settings edits are never overwritten. `lan_scan` verifies the full 24-byte ADB `CNXN` header (`CNXN`/`AUTH` + `magic == !cmd`) on every open port 5555 so Clash/TUN transparent proxies synthesizing TCP SYN-ACKs cannot flood ADB server with `offline` zombies; failed/non-TV probes are disconnected immediately, and `select_rediscovered_tv` strictly requires verified Xiaomi/Redmi TV models (`is_tv_model && adb_ready`). `DeviceController::test_connect` and `reconnect_force` poll `get-state` up to 800ms after `adb connect` (preserving typed `DeviceState::Unauthorized`) and retry once after `disconnect` on stale `offline` sockets.
   - On `PBT_APMSUSPEND`, release active TV hooks and sockets immediately (`suspended_was_active |= was_active` so duplicate suspend broadcasts never clear it) and clear `last_resume_tick = 0`. On resume (`PBT_APMRESUMEAUTOMATIC` / `PBT_APMRESUMESUSPEND`, debounced for 3 seconds) or unexpected `WM_CONTROL_EXITED`, active sessions retry `DeviceController::reconnect_force()` (`adb disconnect` + `connect`) with bounded backoff (reloading live `TvAddress` on each run). If all retries fail, `lan_scan::rediscover_xiaomi_tv()` runs once, accepts only verified Xiaomi/Redmi TV models and saves a changed address to `config.ini` via CAS. Manual source clicks and explicit red-dot reconnect also invoke LAN rediscovery on failure.
   - A recovered TV session enters `TvStandby` when a PC screen is visible and `TvLocked` otherwise. If the TV is already on DP or HDMI, recovery exits via `WM_DP_RETURNED`.
   - `ActivityThread.systemMain()` spawns non-daemon binder threads inside `app_process`. Both `MiTVDaemon.java` (`finally` guard) and `MiTVEdge.java` MUST call `System.exit(0)` after `Q`/EOF!
   - `DeviceController` keeps `MiTVDaemon` warm ONLY while flyout is open or a TV session is active, and auto-shuts it down after 25s idle (`DAEMON_IDLE_SECS = 25`), reading replies through a reader thread + `mpsc::recv_timeout` with an independently killable child handle (`stop_daemon_now()`) and `clear_daemon_locked` unconditionally resetting `daemon_alive: AtomicBool` (eliminating 1000 Hz idle spin and hung-pipe stalls). Cold-starting the local ADB server uses `Stdio::null()` so `adb fork-server` never inherits `run_adb` pipes.
   - Keep `dxva2.dll` (`src/ddc.rs`), `iphlpapi.dll` (`src/lan_scan.rs`), `winhttp.dll` (`src/update/http.rs`), and `uxtheme.dll` (`src/gdi.rs`) dynamically loaded through `src/sys_dll.rs` (`LoadLibraryExW` with `LOAD_LIBRARY_SEARCH_SYSTEM32` + RAII `FreeLibrary`) so MinGW GNU and MSVC builds stay 100% warning-free with zero DLL sideloading risk or extra static link libraries. Note Redmi G Pro 27U MT9655 HyperOS firmware returns `ERROR_GEN_FAILURE` on DDC/CI, and hardware backlight control enforces `MIN_BACKLIGHT = 1` so the panel never blacks out at 0%.

9. **Agent Hidden-Desktop Constraint (Windows)**
   - Automated shell commands run on an isolated Windows desktop where `Shell_TrayWnd = 0`.
   - NEVER leave `MiKVM.exe` running from an automated shell command — it would hold `Local\MiKVM_SingleInstance` invisibly and prevent the user from launching their real tray icon!

10. **Repository Security & Hygiene**
    - NEVER commit: `AGENTS.local.md` (local toolchain paths), `config.ini` (personal LAN IP), `*.log` / `*.log.old` (`mikvm.log`), `HANDOFF.md` / `.handoffs/`, `scrcpy/`, `*.exe`, `target/`, `*.jks`, `*.keystore`.

---

## 5. Verified TV Hardware & Protocol Reference (Redmi G Pro 27U)

| Feature | Verified Command / API | Root Required? |
| :--- | :--- | :---: |
| **Switch to TV System** | `cmd input keyevent 3` (`KEYCODE_HOME`) | No |
| **Switch to DP / HDMI 1 / HDMI 2** | `am start -a com.xiaomi.mitv.tvplayer.EXTSRC_PLAY -n com.xiaomi.mitv.tvplayer/.ExternalSourceActivity --ei input <29\|23\|24> -f 0x10000000` | No |
| **Query Active Source** | `settings get global mitv.tvplayer.hdmi.last.source` + `dumpsys window displays`. Use `adb::parse_focus` on display 0 to exclude historical ANR data. Missing focus means unknown. | No |
| **Direct Control Channel (`scrcpy-server 3.0+`)** | `CLASSPATH=/data/local/tmp/scrcpy-server.jar app_process / com.genymobile.scrcpy.Server <auto-ver> scid=<hex> log_level=warn video=false audio=false control=true tunnel_forward=true send_device_meta=false send_dummy_byte=true cleanup=false clipboard_autosync=true` (`TYPE_INJECT_KEYCODE=0`, `TYPE_SET_CLIPBOARD=9`, `TYPE_UHID_CREATE=12`, `TYPE_UHID_INPUT=13`, `TYPE_UHID_DESTROY=14`; version auto-detected from sibling `scrcpy.exe --version` or on-device probe) | **No** |
| **TV Edge Hover Sensor (`MiTVEdge.jar`)** | `appops set com.android.shell SYSTEM_ALERT_WINDOW allow` + `CLASSPATH=/data/local/tmp/MiTVEdge.jar /system/bin/app_process /data/local/tmp MiTVEdge RIGHT` (`1920x1080` logical overlay, 100% self-contained, `READY`/`H`/`L`/`S`/`Q`) | **No** |
| **XiaoAi Far-Field Voice (Onboard Mic)** | `am start-service -n com.xiaomi.voicecontrol/.VoiceControlService -a com.xiaomi.mitv.voice.ONBOARD_MIC_START` (stop: `ONBOARD_MIC_STOP`) | **No** |
| **Volume Read / Write (Rootless)** | `cmd media_session volume --stream 3 --get` / `--set <0..100>` (~68ms) | **No** |
| **Volume & Backlight (6–9ms Daemon)** | `su 1000 -c 'CLASSPATH=/data/local/tmp/MiTVDaemon.jar /system/bin/app_process /data/local/tmp MiTVDaemon'` (stdin: `B <v>`, `V <v>`, `G`, `Q`) | Yes (`uid 1000`) |
| **Backlight Direct Reflection Signature** | `com.mediatek.twoworlds.tv.TVNative`: `getConfigValue_native(int, String)` & `setConfigValue_native(int, String, int, int)` with `(0, "g_disp__disp_back_light", val, 3)` | Yes (`uid 1000`) |
| **Backlight System Sync (on release)** | `am broadcast -a com.xiaomi.mitv.action.PIC_MODE_CHANGED --ei picmode 7` + `settings put global picture_backlight <v>` + `settings put global xiaomi_picture_backlight <v>` | No (broadcast/settings) |
| **TV Remote Key Notes** | `KEYCODE_MENU = 82` (≡ button); `KEYCODE_APP_SWITCH = 187` is stripped by HyperOS TV firmware. Physical BLE remote (`Vendor_2717_Product_32b8.kl`) uses BLE GATT audio stream for its own mic, whereas `ONBOARD_MIC_START` uses the monitor's far-field mic. | No |
| **TV Chinese IME Compatibility** | **Rootless**: Trime (`com.osfans.trime/.ime.core.TrimeInputMethodService`) works out of the box after initial deploy (optional `appops set com.osfans.trime MANAGE_EXTERNAL_STORAGE allow` for `/sdcard/rime`). **Rooted**: Fcitx5 Android requires `extras/Fcitx5TvFix` scoped only to `org.fcitx.fcitx5.android`. | Trime: No / Fcitx5 fix: Yes |
