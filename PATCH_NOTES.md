# MiKVM 定制补丁说明（左上角热角 + 全局 HDMI 切源）

本目录是基于 `Reeeabc/MiKVM` main 分支的本地补丁版，新增三项能力：

1. **Windows 端左上角热角**：鼠标移入主屏左上角 40×40 物理像素区域并单击一次，默认发送 `KEYCODE_HOME`（`cmd input keyevent 3`）回到电视系统；也可配置为强制切回 HDMI1。
2. **电视端左上角透明角标**：MiKVM 启动控制会话时，自动向电视推送并常驻 `MiTVCorner.jar`，在 Android TV 左上角挂 48×48 透明可点击 OVERLAY；点击后由电视端直接执行 `EXTSRC_PLAY --ei input 23`，切回 Windows（HDMI1）。不依赖 PC 控制通道存活。
3. **自定义全局快捷键切回电视 / 切换 HDMI1 / HDMI2**：新增 `Key.SwitchToTv`、`Key.SwitchHdmi1`、`Key.SwitchHdmi2`，在 Keymap 设置窗口可录制；默认 `Ctrl+Alt+T` / `Ctrl+Alt+1` / `Ctrl+Alt+2`（预设 2 为 `Alt+T` / `Alt+1` / `Alt+2`）。这三个热键在 Idle、TvStandby、TvFocused 下均生效；切回电视复用 `SignalSource::TvSystem`，即模拟遥控器 HOME 键。

---

## 一、改动文件清单

| 文件 | 改动 |
| :--- | :--- |
| `src/config.rs` | 新增 `HotCornerMode`；`AppConfig` 增加 6 个字段及读写/落盘；`BlockEdgeOnFullscreen` 默认改为 `True`；空快捷键值不再对 `ReturnDp` 强制回填 |
| `src/keymap.rs` | 新增 `SwitchHdmi1` / `SwitchHdmi2` 动作、默认绑定、标签、全局生效标记；移除 `is_required`，所有动作均可清除 |
| `src/keymap_ui.rs` | 设置窗口高度从 580 调到 646，容纳新增两行；清除按钮对所有动作启用，冲突不再保护必选项，保存时不再回填 `ReturnDp` |
| `src/takeover/state.rs` | 新增 3 个窗口消息、热角/电视角标/全局热键原子状态 |
| `src/takeover/hooks.rs` | 键盘钩子增加全局 HDMI 热键处理；鼠标钩子增加左上角点击检测；新增 `poll_remote_keys` 覆盖全部遥控快捷键；新增 `is_foreground_fullscreen` 全屏检测；新增 `hot_corner_hover_info` 供气泡定位 |
| `src/takeover/mod.rs` | 初始化/同步新增配置；Idle/TvStandby 保持钩子安装；透传电视角标参数；导出 `hot_corner_hover_info` |
| `src/takeover/edge.rs` | `TvEdgeSensor` 同时拉起 `MiTVEdge.jar` 与 `MiTVCorner.jar` 并统一回收 |
| `src/adb.rs` | 部署/校验/赋权 `MiTVCorner.jar` |
| `src/main.rs` | 处理热角与 HDMI 切源消息，复用 `handle_source_click`；40 ms 定时器驱动提示气泡显示/隐藏 |
| `src/hotcorner_hint.rs` | **新增**：PC 端左上角悬浮半透明气泡（分层窗口、点击穿透、跟随热角、全屏游戏自动隐藏） |
| `assets/MiTVCorner.java` | 新增自包含 `app_process` 透明角标源码；角标右侧增加「点此回到电脑」半透明提示 TextView（不可触摸，不抢点击） |
| `assets/MiTVCorner.jar` | **已用 javac + d8 编译生成**，内含 `classes.dex`（含提示 TextView 逻辑） |
| `config.example.ini` | 新增全部配置键与默认值；`BlockEdgeOnFullscreen=True` |

---

## 二、配置项

```ini
# PC 左上角热角
HotCornerClick=True          # 是否启用
HotCornerSize=40             # 物理像素，0..300
HotCornerMode=Home           # Home=回电视系统；Hdmi1=强制切 HDMI1

# 电视端左上角角标
TvCornerSize=48              # 物理像素，0=禁用
TvCornerInput=23             # 23=HDMI1，24=HDMI2，29=DP，30=USB-C
TvCornerDebounceMs=1500      # 防连点

# 全局切源热键
Key.SwitchToTv=Ctrl+Alt+T     # 模拟遥控器 HOME 键回电视系统
Key.SwitchHdmi1=Ctrl+Alt+1
Key.SwitchHdmi2=Ctrl+Alt+2
```

> 你的环境是 HDMI1 接 PC，请保持 `TvCornerInput=23`、`Hdmi1Input=23`。

---

## 三、工作原理

### 3.1 PC → 电视（左上角热角）

MiKVM 原本在 Idle/TvStandby 会卸载鼠标钩子。本补丁改为**所有模式常驻 `WH_MOUSE_LL` + `WH_KEYBOARD_LL`**，但只在命中新增动作时才拦截：

- 鼠标钩子在 `WM_LBUTTONDOWN` 时读取 `GetCursorPos`，若 `0 <= x <= HotCornerSize` 且 `0 <= y <= HotCornerSize`，则以 900 ms 防抖向宿主窗口 `PostMessage(WM_TRIGGER_HOT_CORNER)`。
- 宿主窗口复用 `handle_source_click(SignalSource::TvSystem)`，内部调用 `DeviceController::switch_to_tv_desktop()`，即 ADB `cmd input keyevent 3`，不切物理信号源，直接回到 Android TV Launcher。
- `HotCornerMode=Hdmi1` 时改为 `switch_to_external(hdmi1_input)`。

### 3.2 电视 → Windows（电视端透明角标）

- `MiTVCorner.jar` 与 `MiTVEdge.jar` 一样通过 `app_process` 在 `com.android.shell`（uid 2000）下运行；若失败则回退 `su 1000`。
- 用 `TYPE_APPLICATION_OVERLAY` 在左上角挂一个全透明 `View`，`OnTouchListener` 收到 `ACTION_DOWN` 后执行：

```sh
am start -a com.xiaomi.mitv.tvplayer.EXTSRC_PLAY \
  -n com.xiaomi.mitv.tvplayer/.ExternalSourceActivity \
  --ei input 23 -f 0x10000000 --user 0
```

- 该动作在电视本机执行，所以即使电脑关机、ADB 控制通道断开也能切回 HDMI1。
- `TvCornerSize=0` 时 JAR 输出 `READY 0 0` 并立即退出，不挂 OVERLAY。

### 3.3 全局切回电视 / HDMI1 / HDMI2 热键

- `KeyAction` 从 12 个扩展到 15 个，`ALL_ACTIONS` 自动驱动 Keymap 设置窗口新增三行，窗口高度调整为 700 DIP。
- 键盘钩子在最前面用 `GetAsyncKeyState` 计算修饰键并匹配新动作；命中后 `PostMessage(WM_TRIGGER_SWITCH_TV / WM_TRIGGER_SWITCH_HDMI1 / WM_TRIGGER_SWITCH_HDMI2)`。
- `WM_TRIGGER_SWITCH_TV` 调用 `handle_source_click(SignalSource::TvSystem)`，底层执行 ADB `cmd input keyevent 3`，等价于遥控器 HOME 键，不切物理信号源。
- `WM_TRIGGER_SWITCH_HDMI1/2` 调用 `handle_source_click(SignalSource::Hdmi1/Hdmi2)`，与托盘切源按钮完全一致。
- 按键抬起被显式吞掉，避免把 `T` / 数字键再注入电视；300 ms 时间防抖抑制自动重复。

### 3.4 控制通道（scrcpy-server）启动健壮性

原版 `ScrcpyControlClient::connect` 只尝试一种启动形式、且把服务端 stdout/stderr 直接丢进 NUL，任何失败都只剩一句“异常退出”。补丁改为：

1. **HOME 优先**：`handle_source_click(TvSystem)` 先发 `keyevent 3`，再尝试拉起控制通道，控制通道失败也不影响“回到电视系统”这个主功能。
2. **切换后静默窗口**：电视从 HDMI 切回 Android 时会重建显示管线，此时立刻启动 ART 虚拟机会被 abort。启动前默认等待 `700 ms`（环境变量 `MIKVM_SCRCPY_SETTLE_MS` 可覆盖，0 表示不等待）。
3. **三档启动策略**：`CLASSPATH=… app_process` → `export CLASSPATH…; /system/bin/app_process` → `su 1000 -c '…'`（与本项目 `MiTVDaemon`/`MiTVEdge` 一致），每档 3.5 s 握手窗口，每次尝试前重建 `adb forward`。
4. **可观测**：服务端 stdout/stderr 写入 `%TEMP%\mikvm-scrcpy-launch.log`，失败时把退出码与首 600 字符内容写进 `mikvm.log`，并额外抓取 `logcat -s scrcpy:* AndroidRuntime:E` 尾部；失败气泡也会带上真实原因（`scrcpy-server 启动失败（rc=… 原因）`）。
5. **版本自纠正**：全部策略失败后向设备内 jar 探测真实版本，若与本地 `scrcpy.exe --version` 不一致则用探测值整轮重试。

### 3.5 全局热键 / 热角的 40 ms 轮询看门狗（钩子失效兜底）

`WH_KEYBOARD_LL` / `WH_MOUSE_LL` 一旦被系统丢弃（超时、被其他钩子链走、所在线程不再泵消息），热键与左上角点击就会“完全没反应”，而 `PostMessage` 路径仍然正常——这正是最初 `Ctrl+Alt+T` 与桌面左上角双双失灵的现场特征。

- `main.rs`：宿主窗口 `MiKVMTrayHost` 新增 40 ms 定时器 `TIMER_GLOBAL_POLL`，回调直接 `takeover::poll_global_triggers()`。
- `hooks.rs::poll_global_triggers()`：
  - 热角：`GetCursorPos` + `GetAsyncKeyState(VK_LBUTTON)` 上升沿 → 复用 `maybe_hot_corner_click()`（按光标所在显示器的 `rcMonitor` 原点判断，`MonitorFromPoint` + `GetMonitorInfoW`）。
  - 热键：从 `ACTIVE_KEYMAP` 取 `SwitchToTv / SwitchHdmi1 / SwitchHdmi2` 的 `mods+vk`，与实时修饰键掩码精确比对，上升沿触发 `dispatch_key_action`。
  - 两条路径共用 `HOT_CORNER_LAST_MS` / `SOURCE_HOTKEY_LAST_MS` 防抖量，物理按键同时命中钩子与轮询也只会触发一次。
  - `TvLocked` 状态下轮询直接返回（此时键鼠已属于电视）。

### 3.6 全部设备端长驻进程改走本地 ADB Server 直连（去掉 adb.exe 子进程依赖）

排查中发现：同一份 `adb.exe` 用 `version` / `shell echo` 调用返回 `rc=0`，但用于拉起设备端 jar 时会在 ~30 ms 内以 **`rc=5`、stdout/stderr 全空** 退出（独立进程复现 100% 成功，说明是应用进程上下文里的子进程启动竞争问题）。这类失败会把电视端角标、边缘传感器、亮度守护一起静默干掉。

补丁把所有“需要长期存活”的设备端进程统一改为 `adb_proto::open_shell_stream()`：直连 `127.0.0.1:5037`，发 `host:transport:<serial>` + `shell:<cmd>`，**Socket 即进程生命周期**（写=远端 stdin，读=远端 stdout，关闭即结束进程）。

| 进程 | 原实现 | 现实现 |
| :--- | :--- | :--- |
| `scrcpy-server`（控制通道） | `adb.exe -s … shell …` 子进程 | 直连 `shell:` 长连接（`transport=direct`），adb.exe 仅兜底 |
| `MiTVEdge` / `MiTVCorner`（电视端角标/边缘） | 每次 `adb.exe` 子进程 + 读 `READY` 行 | `DevProc` 直连 socket，`Q\n` + shutdown 收尾，实测无残留 `app_process` |
| `MiTVDaemon`（亮度/音量后端） | `adb.exe` 子进程 + `DaemonProc{child,stdin,stdout}` | `DaemonProc{writer,probe,stdout}` 直连，`peek` 1 ms 判活 |

实测副作用：切换后不再出现 `MiTVEdge failed to start` / `MiTVDaemon unavailable`，且 HDMI1↔Android 反复切换后设备端 `ps -A | grep app_process` 为空（无孤儿进程）。

### 3.7 根目录 exe 缺少 scrcpy 依赖 / 切源瞬间 adb push 偶发失败

用户实际运行的是 `MiKVM-patched\MiKVM.exe`（根目录），其 `data_dir` 与资源目录都在根目录，而 scrcpy 运行库原先只放在 `dist\scrcpy`，导致：

```text
[ADB] adb.exe not found at ...\MiKVM-patched\scrcpy\adb.exe
[ERR] start control failed after HOME: 未找到 scrcpy-server：请确保同级 scrcpy/ 目录下存在 scrcpy-server 文件
```

HOME 仍能生效（走直连 5037），但直连键鼠永远起不来，电视上自然没有光标。

- 已把 `dist\scrcpy\` 完整复制到根目录 `MiKVM-patched\scrcpy\`（`adb.exe`、`scrcpy-server`、`SDL3.dll` 等齐全）。
- `config.rs::resolve_scrcpy_dir()` 新增 `base\dist\scrcpy` 回退：即使根目录没有 `scrcpy\`，也能直接使用便携包内的依赖。
- `scrcpy_proto.rs` 的 `adb push scrcpy-server` 增加 3 次尝试（350/700 ms 退避），并把 stdout+stderr 都写进错误。现场复现：首次切换时 push 以 `rc!=0`、stderr 为空失败；电视稳定后重试即成功。重试逻辑消除了切源瞬间的竞态。

### 3.8 启动预热：切电视秒出鼠标光标

旧流程在按下快捷键/热角后才创建 scrcpy 通道：HOME → 700 ms 静默 → forward → `app_process` → UHID，实测 HOME 到 `[MODE] TvLocked` 约 2.4 s，光标自然要等几秒。

- `main.rs`：宿主窗口启动时调用 `prewarm_control()`，并挂 3 s 重试定时器。通过直连 5037，在 PC 仍处 `Idle`、电视仍在 HDMI1 时就建立 scrcpy 控制通道并注册 UHID 鼠标；全程不改 Windows 显示/焦点。
- `takeover/mod.rs`：新增 `run_prewarm_control_blocking()`；`connect_and_install_client()` 增加 `notify_ready` 参数，预热时不发 `WM_CONTROL_READY`，故模式保持 `Idle`。`CONNECT_SERIAL` 互斥量序列化预热与用户切换，避免抢建两条通道。
- 切 HDMI1/DP 时用 `release_to_pc_keep_control()` 替代 `stop()`：只退出 TV 捕获、停边缘传感器，**保留控制客户端与 UHID**。回到电视时 `run_start_control_blocking()` 发现 `is_alive()` 直接发 `WM_CONTROL_READY`，不再重建通道。
- 实测：启动日志 `[SCRCPY] prewarm ready: UHID mouse registered while PC stays idle`；往返切换后第二次 `[ADB] switch_to_tv_desktop ok` 18:28:18.787 → `[MODE] Idle -> TvLocked` 18:28:18.789，**2 ms**；HDMI1→TV 往返后 `dumpsys input` 仍显示 `MiKVM Mouse`，无孤儿进程。

### 3.9 遥控快捷键全量轮询、可清除回 DP、热角提示气泡与全屏游戏屏蔽

**遥控快捷键失效根因**：3.5 的 40 ms 看门狗只轮询 `SwitchToTv / SwitchHdmi1 / SwitchHdmi2` 三个全局切源键；其余遥控键（切回 DP、切焦点、Back/Home/菜单/语音/音量/亮度/静音/待机）仅依赖 `WH_KEYBOARD_LL`。本机实测该钩子会被系统静默丢弃，故这批键“按了没反应”。

- `hooks.rs::poll_remote_keys()`：40 ms 定时器遍历 `ALL_ACTIONS`，用 `GetAsyncKeyState` 读物理键与修饰键；`Idle/TvStandby` 仅放行全局键、捕获态放行全部。修饰键同时接受 PC 异步状态与 TV 侧 `HELD_MODS`（并集），避免某个 KEYUP 被吞后组合键永久失配。非连发键 300 ms 去抖、音量/亮度连发键 160 ms 间隔；与钩子共享 `SWALLOWED_VKS` 位图去重，二者不会重复下发。日志 `[KEY] poll matched Back mods=0x00 vk=0x1B mode=TvLocked`。
- **切回电脑 DP 可清除**：移除 `KeyAction::is_required()` 及所有引用。`keymap_ui.rs` 中清除按钮对所有动作启用、录制冲突时直接顶掉旧绑定、保存时不再强制回填 `ReturnDp`；`config.rs` 中空的 `Key.ReturnDp=` 现在真正生效。托盘命令「切回电脑 DP」仍始终可用（不依赖快捷键，属菜单操作）。
- **PC 热角悬浮提示**：`src/hotcorner_hint.rs` 创建 `WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOPMOST` 分层窗口（196×34、alpha 170、圆角深底白字），仅在 `Idle/TvStandby` 且光标进入当前显示器左上角 `HotCornerSize` 区域时显示，`HotCornerMode=Home` 显示「点击回到电视系统」、`Hdmi1` 显示「点击切到 HDMI1」。点击穿透，不影响热角点击。`main.rs` 在 `TIMER_GLOBAL_POLL` 中调用更新，退出时销毁。
- **TV 端回 PC 提示**：`MiTVCorner.java` 在透明角标右侧新增半透明 TextView「点此回到电脑」（`FLAG_NOT_TOUCHABLE`，尺寸 `WRAP_CONTENT`、位于 `x=size+8, y=6`），随角标一起被 `addView`/`removeViewImmediate` 管理；已 javac + d8 重新编译整目录，dex 内内部类齐全。
- **全屏游戏屏蔽热角**：`BLOCK_EDGE_ON_FULLSCREEN` 默认值改为 `True`（`config.rs` 与三份 ini 同步）。`hooks.rs::is_foreground_fullscreen()` 用前台窗口矩形与所在显示器矩形比对（8 px 容差），命中时 `maybe_hot_corner_click()` 直接返回：全屏游戏里在左上角点击不会切回电视系统；提示气泡同时隐藏。托盘气泡的「阻止全屏时滑边」开关仍可关闭该行为。

---


## 四、构建与安装

### 4.1 构建 Windows 程序

已在本机完成编译，交付文件：

```text
MiKVM-patched\MiKVM.exe
MiKVM-patched\dist\MiKVM.exe
MiKVM-patched\dist\config.ini
MiKVM-patched\dist\assets\*
```

本次实际构建命令（使用 GNU 工具链，绕过本机缺少 MSVC linker 的问题）：

```powershell
$src = "E:\workbuddy工作目录\2026-12-14-21-53-16\MiKVM-patched"
$dst = Join-Path $env:LOCALAPPDATA "Temp\mikvm-build-ascii"
robocopy $src $dst /E /XD "$src\.git" "$src\target"
Set-Location $dst
cargo +stable-x86_64-pc-windows-gnu build --release
```

> MinGW `ld` 无法处理中文路径下的输出文件，因此构建目录必须是纯 ASCII 路径。由于本机没有 `windres`，`app.manifest` 已通过 PE 资源写入工具嵌入最终 exe，保留 PerMonitorV2 DPI 感知。

运行时请把以下文件与 `MiKVM.exe` 放在同一目录（`dist` 目录已经整理好）：

```text
MiKVM.exe
config.ini            （可复制 config.example.ini 修改）
assets\MiTVEdge.jar
assets\MiTVCorner.jar
assets\MiTVDaemon.jar
assets\MtkDirectTool.jar
assets\VolDirectTool.jar
scrcpy\adb.exe
scrcpy\scrcpy-server
```

### 4.2 如需重新编译 MiTVCorner.jar

`SafeContentResolver` 覆盖的 `acquireProvider` 等方法、以及 `IContentProvider` 都是 `@hide` API，`android.jar` 里没有，必须先准备两个**只参与编译、绝不进 dex** 的桩类，并让它们在 `-classpath` 里排在 `android.jar` 之前：

```text
stubs/android/content/IContentProvider.java   -> public interface IContentProvider {}
stubs/android/content/ContentResolver.java    -> 只声明 SafeContentResolver 覆盖到的那 5 个方法
```

本机已实测通过的完整命令（Android SDK 36 + JDK 21，路径为 Windows 写法）：

```powershell
$plat  = "E:\DevTools\Android\Sdk\platforms\android-36\android.jar"
$d8    = "E:\DevTools\Android\Sdk\build-tools\36.0.0\d8.bat"
$stub  = "$PWD\stubs\classes"
$out   = "$PWD\build\mitvcorner_classes"
New-Item -ItemType Directory -Force -Path $stub, $out | Out-Null

# 1) 先编译桩类
& javac -encoding UTF-8 -source 8 -target 8 -cp $plat -d $stub `
        stubs\android\content\IContentProvider.java stubs\android\content\ContentResolver.java

# 2) 桩类排在 android.jar 前面，隐藏 API 才能被解析
& javac -encoding UTF-8 -source 8 -target 8 -cp "$stub;$plat" -d $out assets\MiTVCorner.java

# 3) d8（桩类目录不参与，避免把 android.* 打进 dex）
Set-Location $out
& jar cf input.jar .
& $d8 --min-api 26 --output ..\dex input.jar
Set-Location ..\dex
& jar cf MiTVCorner.jar classes.dex
```

> 踩过的坑：① 只把 `MiTVCorner.class` 递给 `d8`，匿名内部类（`MiTVCorner$1` 等，被 Git Bash 的 `$1` 变量展开吃掉）不会进 dex，运行时就是 `ClassNotFoundException: MiTVCorner$1`；必须整目录打包。② 用 `-bootclasspath android.jar` 时桩类会被 bootclasspath 压过去，`acquireProvider` 全部报“方法不会覆盖”，只能用 classpath 顺序覆盖。


### 4.3 使用

1. 修改 `config.ini` 中 `TvAddress` 为显示器无线 ADB 地址，例如 `192.168.1.200:5555`。
2. 启动 MiKVM，托盘浮窗点“扫描设备”或手动设置 ADB。
3. PC 上把鼠标移到主屏左上角单击 → 回到电视系统。
4. 电视系统里把鼠标/触摸移到左上角单击 → 切回 HDMI1 / Windows。
5. 任意时刻按 `Ctrl+Alt+T` → 模拟遥控器 HOME 键回到电视系统；按 `Ctrl+Alt+1` / `Ctrl+Alt+2` → 强制切 HDMI1 / HDMI2；也可在 Keymap 设置窗口改成任意组合键。

---

## 五、已验证 / 未验证

实测环境：Redmi G Pro 27U（HyperOS TV / Android 14 / Magisk + LSPosed），`192.168.16.110:5555`，scrcpy 5.0.1，adb 37.0.1。

- 已验证：`Ctrl+Alt+T` 全链路 —— `[KEY] poll matched SwitchToTv mods=0x03 vk=0x54` → `[SRC] request TvSystem` → `[ADB] switch_to_tv_desktop ok` → `[SCRCPY] server up via strategy 0/0 transport=direct (700ms settle)` → `[MODE] Idle -> TvLocked`，电视前台由 `ExternalSourceActivity` 变为 `com.aiotvlauncher/.MainActivity`。
- 已验证：PC 左上角热角全链路 —— 光标置于主屏 (3,3) 单击后 `[HOT] hot corner hit at 5,5 size=40` → `[HOT] top-left hot corner click received` → `[SRC] request TvSystem` → `[MODE] Idle -> TvLocked`（走 40 ms 轮询看门狗，与物理点击同一执行路径）。
- 已验证：`MiTVEdge started (rootless) side=HIDE tv=1920x1080` 与 `MiTVCorner started (rootless) size=48 input=23` 同时常驻（直连 socket 拉起）；切回 HDMI1 后 `pkill` 无残留、`ps -A | grep app_process` 为空，无孤儿进程。
- 已验证：`adb shell input tap 24 24` 命中小角标后前台变为 `com.xiaomi.mitv.tvplayer/.ExternalSourceActivity`，即成功切回 HDMI1。
- 已验证：`MiTVCorner.jar` 重新编译后 `MiTVCorner$1 / $2 / $2$1 / $SafeContentResolver / $SafeContentResolver$1 / $ShellContext` 全部在 dex 内，`app_process` 直跑输出 `READY 48 48`。
- 已验证：应用内自检 `selfcheck adb.exe shell rc=0 out='mikvm-probe'`、`selfcheck piped-stdin rc=Some(0)`（启动期 adb.exe 可用）；切换瞬间拉起 jar 的子进程路径会返回 `rc=5` 无输出，故已整体改为直连 socket（见 3.6）。
- 已在本机完成 `cargo +stable-x86_64-pc-windows-gnu build --release`，编译无错误，仅有未使用 import / 已弃用 uninstall 函数等警告。
- 已把 `app.manifest` 作为 `RT_MANIFEST` 资源嵌入最终 exe（资源 RVA `0xA8000`，size 981）。
- 已验证：根目录 `MiKVM.exe`（用户当前运行方式）在补齐 `scrcpy\` 后自检 `selfcheck adb.exe shell rc=0`、`selfcheck piped-stdin rc=Some(0)`；`Ctrl+Alt+Z`（根配置）→ `[SRC] TvSystem` → `[SCRCPY] server up via strategy 0/0 transport=direct` → `[MODE] Idle -> TvLocked` → `[EDGE] MiTVEdge/MiTVCorner started`。
- 已验证：电视端 `dumpsys input` 出现 `Device 27: MiKVM Mouse`，`Sources: MOUSE`，X/Y 范围 `0..1919 / 0..1079`，`PointerController Presentation: POINTER`；即虚拟鼠标已注册，移动 PC 鼠标即可在电视上看到光标。
- 已验证：首轮 `adb push scrcpy-server` 偶发失败（`rc!=0`、stderr 空）已由 3 次退避重试覆盖；连续切换实测一次成功，push 失败不再中断控制通道。
- 已验证：启动预热后切电视不再重建通道 —— `[SCRCPY] prewarm ready` 在 `Idle` 状态完成；第二次切换 HOME→`TvLocked` 仅 2 ms，光标立即可用；切回 HDMI1 后 UHID 仍注册，往返无孤儿进程。
- 已验证：Fcitx5 中文输入法排障 —— 电视原默认 IME 为 `com.sohu.inputmethod.sogou.tv/.SogouIME`，已用 `ime set` 切到 `org.fcitx.fcitx5.android/.input.FcitxInputMethodService`；Fcitx5 配置确认 `pinyin` 已在输入法列表、`ActiveByDefault=True`，并把 `ShareInputState=All`、`PreeditEnabledByDefault=True` 打开。`Fcitx5TvFix` 只修焦点/方向键拦截，不负责中文模式。
- 最终 exe SHA-256：`2FBD1B45CD119507D5898F90036A1D5C9E35E8289886C8170B91DAECE5048B42`（`dist\MiKVM.exe` 与 `MiKVM-patched\MiKVM.exe` 一致）。
- 已验证（3.9）：`cargo +stable-x86_64-pc-windows-gnu test --release` 全部单元测试通过；启动日志 `[APP] start ... block_fs=true` 确认全屏屏蔽默认开启、`[KEY] global poll timer started (40 ms)` 确认看门狗运行。
- 已验证（3.9）：PC 端悬浮气泡窗口 `MiKVMHotCornerHint` 随光标进出左上角显示/隐藏（`FindWindowW` 找到 hwnd，`SetCursorPos(3,3)` 后 `IsWindowVisible=1`，窗口矩形 `[33,4,164,27]`；移开后 `=0`）。
- 已验证（3.9）：重新编译的 `MiTVCorner.jar` 在电视 `app_process` 直跑输出 `READY 48 48`，无崩溃；dex 含全部内部类与提示 TextView 逻辑。
- 最终 exe SHA-256（3.9）：`3B31419DA023DF26FDAF9EA3E2D254978F326E58E5E87B50F905B10286A97BA5`（`dist\MiKVM.exe` 与 `MiKVM-patched\MiKVM.exe` 一致，已嵌 RT_MANIFEST）。
- 未验证：电视端角标在电视 UI 顶栏被系统窗口遮挡时的表现（必要时调大 `TvCornerSize`）；`TvFocused`（PC 焦点/电视锁定）下的热角行为；Fcitx5 候选词在真实输入框中的上屏效果（需在电视搜索框/浏览器输入框人工确认）；全屏游戏屏蔽仅在合成前台窗口几何条件下验证，未用真实全屏游戏实测。

---

## 六、排错

- **左上角点击无反应**：确认 `HotCornerClick=True`、`HotCornerSize>0`；`mikvm.log` 应出现 `[HOT] hot corner hit at x,y size=…`。若没有，说明点击点不在**光标所在显示器**的左上角（补丁已按 `MonitorFromPoint` 取该屏 `rcMonitor` 原点，而非虚拟屏 0,0）。全屏独占游戏会吞掉钩子事件。
- **快捷键无反应**：确认 Keymap 窗口已保存；快捷键不能与其他动作冲突。日志应有 `[KEY] hook matched`（钩子命中）或 `[KEY] poll matched`（40 ms 轮询兜底命中，覆盖全部动作）；两者都没有说明按键未被系统送达该进程（例如全屏独占游戏、或以管理员权限运行的前台程序）。注意：`Idle` 态仅全局切源键（切回电视/HDMI1/HDMI2/回 DP/切焦点）生效，遥控键（Back/Home/音量等）需先进入电视控制态。
- **切回电脑 DP 无法清除**：3.9 起已允许清除所有动作（含 `ReturnDp`）；清空 `Key.ReturnDp=` 后保存即生效。托盘菜单的「切回电脑 DP」始终可用，与快捷键是否绑定无关。
- **左上角提示气泡不显示**：仅在 `Idle/TvStandby` 且 `BlockEdgeOnFullscreen=True` 且前台非全屏窗口时出现；全屏游戏/独占应用会自动隐藏以防误触。若需关闭屏蔽，在托盘气泡取消「阻止全屏时滑边」。
- **电视端角标 / 边缘传感器不再启动**：补丁已把 jar 启动改为直连 `127.0.0.1:5037`，日志应出现 `direct shell stream open` / `MiTVEdge started (rootless)`；若出现 `direct shell open failed`，说明本地 ADB Server 未监听 5037（`adb start-server` 后重试）。
- **`scrcpy-server 启动失败（rc=… 原因）`**：直接看气泡里的原因和 `mikvm.log` 里的 `attempt x/y failed`，以及 `%TEMP%\mikvm-scrcpy-launch.log`（服务端原始输出）与 `logcat tail:` 行。常见原因：电视刚切源时 ART 尚未就绪（把 `MIKVM_SCRCPY_SETTLE_MS` 设为 1200 再试）、`appops set com.android.shell SYSTEM_ALERT_WINDOW allow` 被清、或 `scrcpy-server` 与 `scrcpy.exe` 版本不一致（补丁会自动探测纠正一次）。
- **电视端角标无反应**：确认 `TvCornerSize>0`，日志有 `MiTVCorner started (rootless)` 或 `(uid 1000 fallback)`；若两条都失败，说明电视侧 `app_process` 被系统限制，可先用 `adb shell "CLASSPATH=/data/local/tmp/MiTVCorner.jar /system/bin/app_process /data/local/tmp MiTVCorner 48 23 1500"` 手动跑一次看 `ERR` 原因。
- **切到电视后看不到鼠标光标 / 直连键鼠无效**：先看 `mikvm.log` 是否有 `[ERR] start control failed after HOME`。若报 `未找到 scrcpy-server` 或 `adb.exe not found`，说明运行的 exe 同级（或 `dist`）缺少 `scrcpy\` 目录；把 `dist\scrcpy` 复制到 exe 同级即可（补丁也已加 `dist\scrcpy` 回退）。若报 `推送 scrcpy-server 失败`，现版本会自动重试 3 次；仍失败时把错误里的 `out/err` 发回。
- **确认虚拟鼠标是否注册**：电视端执行 `adb shell "dumpsys input | grep -A 8 'MiKVM Mouse'"`，应看到 `Sources: MOUSE` 与 1920×1080 坐标范围；没有则说明 scrcpy 控制通道未建立。
- **切到电视后光标要等几秒**：补丁已加启动预热，日志应有 `[SCRCPY] prewarm ready`。若没有，说明启动时电视 ADB 未连通（检查 `adb devices` / 5037 端口），或预热被后续切换打断；可打开托盘「开启直连控制」手动预热一次。
- **Fcitx5 只能输入英文**：`Fcitx5TvFix` 只修非输入框抢焦点/方向键拦截，不负责中文模式。先确认 `adb shell settings get secure default_input_method` 返回 `org.fcitx.fcitx5.android/.input.FcitxInputMethodService`；在输入框按 `Ctrl+Space` 或点击候选栏的语言切换键切到 `pinyin`。若仍为英文，在 Fcitx5「配置 → 全局选项 → 输入法」确认 `pinyin` 已启用，并把「共享输入状态」设为「所有」。
- **控制通道建立后 PC 键盘鼠标仍不动**：检查是否 `[MODE] Idle -> TvLocked`（`visible_pc=0`）。这是 MiKVM 原有拓扑逻辑，不是补丁引入的；若电视上已有 `MiKVM Mouse` 设备但仍无响应，请确认电视前台不是系统栏/设置页抢占了指针。


---

## 3.10 液态玻璃圆形气泡 / 快捷键 PC 端分发 / 系统冲突提示

### 改动内容
1. **无缝液态玻璃热角**：`src/hotcorner_hint.rs` 完全重写。旧版是 `RoundRect` 画的 196×34 黑色圆角条，中间改为独立圆形玻璃球；最终版按 `shayann07/liquidglass` 的实测光学模型重做：窗口锚定显示器原点 `(0,0)` 无间距，SDF 是圆心在屏幕外 `(-28,-28)` 的单个大圆（半径 172），可见部分是一条从顶边扫到左边的平滑弧线，读起来像玻璃从屏幕角落外流入。光学包含一像素 box-ramp 覆盖 `clamp(0.5-d,0,1)`、内侧亮 rim + 短尾、RGB 色散峰按深度错开、冷色半透明体、透镜高光、柔和方向阴影。32-bpp DIB + `UpdateLayeredWindow(ULW_ALPHA)` 逐像素 alpha；文字用 1-bpp 单色 mask（`CreateBitmap`+`GetBitmapBits`）叠白，规避 ClearType 污染；DIB 自下而上，合成时翻转 Y。文案双行「回电视 / 点击切换」。保持点击穿透、置顶、不激活、全屏屏蔽、移入显示移出隐藏。
2. **快捷键 PC 端生效**：`src/takeover/hooks.rs::poll_remote_keys()` 移除 `!allow_all && !act.is_standby_global()` 门槛，全部遥控动作在 Idle/TvStandby/TvFocused/TvLocked 下均经 40 ms 轮询分发；修饰键在 PC 态取 Windows `GetAsyncKeyState`，TV 捕获态再并集 TV 侧 `HELD_MODS`，避免残留修饰键误触发。日志 `[KEY] poll matched`。
3. **系统快捷键冲突提示**：`src/keymap.rs::KeyChord::windows_conflict()` 检测 Ctrl+Alt+Del、Ctrl+Shift+Esc、Alt+Tab、Alt+Esc、Alt+F4、PrtSc 等硬保留键及 Ctrl+W/T/N/P/R、Alt+F、单键等软冲突；`src/keymap_ui.rs` 录制时硬冲突拒绝绑定并提示换键，软冲突允许绑定但在状态栏给出提示。

### 验证（早期圆形版，已被下方最终版取代）
- `cargo +stable-x86_64-pc-windows-gnu build --release` 通过；`cargo test --release` 48/48 通过。
- 早期圆形版 SHA-256 `37f996ad18bdd908d4ef2f393a382971134c86c097f85afe1d4d757ce5e9e6f7`。
- 气泡窗口 `MiKVMHotCornerHint` 实测：光标 (3,3) 显示、移开隐藏，矩形约 77×77；离屏复刻渲染确认圆形玻璃 + 中文双行文字正常（无 ClearType 噪点、无镜像）。
- 启动日志：`global poll timer started (40 ms)`、`prewarm ready: UHID mouse registered while PC stays idle`。

### 最终版（无缝流入液态玻璃，参考 shayann07/liquidglass）
- 气泡窗口锚定 `(0,0)`，实测矩形 `[0,0,133,107]`（DPI 缩放后），随光标进角落显示、移开隐藏。
- 单大圆 SDF 圆心 `(-28,-28)` 半径 `172`，可见弧线无缝衔接左上角，rim + RGB 色散沿弧线分布。
- `cargo build --release` 通过；`cargo test --release` 48/48 通过。
- 最终 `MiKVM.exe` SHA-256 `76da34b98480fa66831612fd47dbbeae086345349123501d31c26a62c33e05ea`（root/dist 一致，RT_MANIFEST 已嵌入）。

---

## 3.11 不规则液态水流热角（5 种可选形态）

### 改动内容
- `src/hotcorner_hint.rs` 重写：不再用单个大圆。SDF 改为圆/锥形胶囊用多项式 `smin` 平滑融合（metaball 粘性融合）+ 域扭曲，并新增配置项 `HotCornerHintStyle=1..5`：
  1. **融团流**：粘稠融合大团 + 两个叶瓣 + 前方脱离水珠
  2. **水舌拖尾**：沿对角线拉长的水舌 + 一串分离珠链
  3. **波纹水洼**：正弦域扭曲边界，表面张力波纹池
  4. **角落渗流**：沿顶边和左边渗开的多条细流 + 中央水团 + 游离水珠
  5. **垂流水痕**：沿左侧向下淌的两道垂流 + 末端水珠
- 光学升级：透明主体（内深外亮）、紧贴轮廓的密实折射壁、1.45px 锐利内缘高光、错位 RGB 色散、细长正弦流动焦散光带、斜向镜面光泽、左上角注入高光、方向阴影 + 冷色外发光；输出改为正确的预乘 alpha。
- 文字：1-bpp 掩码 + 阴影，修正 `CreateBitmap` 的 WORD 对齐行跨距（`((W+15)/16)*2`）；导出模式 `MIKVM_HINT_EXPORT=<dir>` 可用运行时同一渲染路径输出 5 张预览 BMP。

### 验证
- `cargo build --release` 通过；`cargo test --release` 48/48 通过。
- `MiKVM.exe` SHA-256 `0fb3aad934476887b810f022038421d50f1e1671877a34831b27a6af070c36b3`（root/dist 一致，RT_MANIFEST 已嵌入）。
- 启动验证：气泡窗口随光标进左上角显示（rect `[0,0,160,133]` @DPI），移开隐藏；日志 `prewarm ready`。
- 预览图：`previews/hint-styles-sheet.png`、`previews/hint-style1..5.png`。

---

## 3.12 热角液态“流出”动画（悬停触发 / 持续流动 / 移开回流）

### 改动内容
- 问题：3.11 只在光标进入热角时一次性显示完整静态液体，缺少“从角落慢慢流出来”的动态过程。
- `src/hotcorner_hint.rs` 新增 `anim_d()`：在 `blob_d()` 基础上叠加
  1. **生长前缘**：以显示器原点 `(0,0)` 为圆心的径向前缘 `front = -26 + g·(MAX_R+26)`（`MAX_R=300`），用 `smax(d, r-front-wob, 18)` 与静态形态做平滑求交，得到表面张力圆润的推进边；
  2. **前缘指状波**：`wob` 含三组整数角频率行波（`sin(6θ-3.1t)` 的 finger 峰前探 20px + 两组细波），随生长完成衰减到 0，形成液体“伸指—铺开”的流动感；整数倍频率保证 `atan2` 分支处连续；
  3. **角点钉扎晃动**：`sw = smoothstep(0,46,r)` 权重下对采样坐标施加双频正弦域扭曲，角点位移为 0（不脱缝）、远处体液缓慢起伏；
  4. **流动光学**：焦散亮线位置/波形随时间漂移并叠加沿流向行进亮度脉冲 `0.72+0.28·sin(flow·0.045-2.6t)`；斜向光泽往返摆动；轮廓 glint 绕角点巡游（`0.80+0.20·sin(5θ-2.4t)`）；注入高光呼吸；文字随生长在 `smoothstep(0.42,0.88,eased)` 淡入。
- 动画状态机（UI 线程 `thread_local ANIM`）：`GROW_SECS=1.0s`（smoothstep 缓入缓出，前 0.3s 几乎贴着角落、后 0.7s 逐渐铺满）、`RETRACT_SECS=0.30s`（移开时液体回缩到角落再隐藏）；窗口内 `SetTimer(hwnd, TIMER_ANIM=1, 16ms)` 驱动 60 Hz 重绘，显隐结束后 `KillTimer`；40 ms 主轮询同时兜底推进一帧（即使定时器失败也以 25 fps 前进）。`destroy()` 清理定时器与状态。
- 性能：`rasterise_glass_into()` 复用 DIB 缓冲；`d>30` 直接置透明（跳过阴影 SDF 计算，阴影有效半径约 16px + 位移 11.4px）。
- 预览导出 `MIKVM_HINT_EXPORT=<dir>`：除最终态 `hint-style{1..5}.bmp` 外，新增 `hint-style{n}-f{1..4}.bmp` 四个生长阶段（grow 0.20/0.42/0.64/0.86+流动时间 0.18/0.36/0.55/0.74s）与最终流动帧 (1.0, 1.10s)。

### 验证
- `cargo +stable-x86_64-pc-windows-gnu build --release` 通过；`cargo test --release` 48/48 通过。
- 最终 `MiKVM.exe` SHA-256 `de5e69fd9408690108bd4abaffe1c5e9c72f34e7d072619317d5e7ecfba8d4d1`（root/dist 一致，RT_MANIFEST 已重新嵌入，rsrc 981 字节）。
- 真机实测（新 exe 运行中，光标置于 (2,2)）：`MiKVMHotCornerHint` 可见且 rect `[0,0,160,133]`；进入后连续 8 帧截图 SHA-1 全部不同（生长动画），满态后 6 帧（每 120 ms）截图 SHA-1 仍全部不同（持续流动），移开后 `visible=False`（0.3s 回流隐藏）。
- 预览图：`previews/hint-flow-sheet.png`（5 行 × 5 列：样式 1..5 × 生长到满态）、`previews/hint-style{n}-flow.png`（5 阶段条）、`previews/hint-style{1..5}.png`、`previews/hint-styles-sheet.png`。

---

## 3.13 五种液态热角自由切换 / 默认垂流水痕 / 文字贴近左上角且可隐藏

### 改动内容
- **默认形态改为 5（垂流水痕）**：`AppConfig::load` 默认 `hot_corner_hint_style: 5`；`config.ini`、`dist/config.ini`、`config.example.ini` 同步 `HotCornerHintStyle=5`。
- **托盘右键菜单自由切换 5 种形态**：`main.rs::show_right_click_menu` 新增「左上角液态热角形态」子菜单（`1 融团流 / 2 水舌拖尾 / 3 波纹水洼 / 4 角落渗流 / 5 垂流水痕`），`CheckMenuRadioItem` 标记当前项；`WM_COMMAND` 新 ID `IDM_HINT_STYLE_FIRST=1010..IDM_HINT_STYLE_LAST=1014`，点击后立即写入 `cfg.hot_corner_hint_style`、`cfg.save()` 并 `[HINT] hot corner liquid style -> n` 日志；40 ms 主轮询每帧读取配置，悬浮中切换即时形变，无需重启。
- **文字显示/隐藏开关**：`AppConfig` 新增 `hot_corner_hint_text: bool`（默认 `true`），读写 `HotCornerHintText=True/False`；托盘菜单新增复选项「热角显示提示文字」（`IDM_HINT_TEXT=1015`，`MF_CHECKED` 反映状态），切换后写盘并记录 `[HINT] hot corner hint text -> bool`。关闭时主循环传空标签（不构建位图、不绘制文字），液体动画照常；重新开启后文字淡入恢复。
- **文字贴近左上角**：`hotcorner_hint.rs::build_text_pixels` 文本框 `left=8, right=TEXT_RIGHT(122)`（中心 x≈65，原为全宽居中 x≈120）；两行框改为 `18px/700` 顶 14..44（中心 y≈29）、`11px/600` 顶 42..62（中心 y≈52）；单行 `18px` 顶 16..56。5 种形态下文字都压在角落液体主体内、带阴影仍清晰。
- 新增/更新的 ini 注释：`HotCornerHintText=True/False 热角悬浮时是否显示文字（托盘右键菜单可随时切换）`。

### 验证
- `cargo +stable-x86_64-pc-windows-gnu build --release` 通过；`cargo test --release` 48/48 通过。
- 最终 `MiKVM.exe` SHA-256 `bf27b7252e32c713562a979c1e55c0377a45a4bf1ebc63ba92c4c1f399e5d026`（root/dist 一致，RT_MANIFEST 已重新嵌入，rsrc 981 字节）。
- 真机向宿主窗口 `MiKVMTrayHost` 投递 `WM_COMMAND` 实测：1012 → `HotCornerHintStyle=3` 且窗口可见；1014 → 回到 `5` 可见；1015 → `HotCornerHintText=False` 且液体仍可见（截图无文字、形态不变），再投 1015 → `True` 文字恢复；日志 6 条 `[HINT] …` 齐全；钉住光标离屏截图确认 `notext` 与 `texton` 画面哈希不同。
- 预览图已重导出（新文字位置）：`previews/hint-styles-sheet.png`、`previews/hint-style{1..5}.png`、`previews/hint-flow-sheet.png`、`previews/hint-style{n}-flow.png`。

---

## 3.14 修复：点热角后电视被弹回 HDMI1 / 第二次悬停液体消失

### 根因
- **“点了液体没回电视”**：进入 `TvLocked` 后，PC 侧虚拟 UHID 鼠标指针仍停在电视左上角（或随后的转发点击落在该处）；而电视端 `MiTVCorner.jar` 的 48×48 透明角标（点此回到电脑）会在 1–2.5 s 后由 `app_process` 拉起并生效。下一次转发到电视的点击一旦命中该角标，就会执行 `EXTSRC_PLAY` 切回 HDMI1，PC 端 DP watcher 随即 `stop()` 回 Idle —— 表现为“没切过去 / 闪一下又回 PC”。
- **“第二次移动到左上角液体没了”**：热角提示窗口是点击穿透的，点击后焦点落到桌面 `Progman`/`WorkerW`（窗口矩形覆盖整块显示器），旧 `is_foreground_fullscreen()` 把桌面壳误判为全屏游戏 → `blocked=true`，液体提示和热角点击一起被禁用，直到重新聚焦普通窗口。
- **焦点检测混入 LAST ANR 历史**：`dumpsys window` 输出头部带 `WINDOW MANAGER LAST ANR` 历史快照，`grep mCurrentFocus|mFocusedApp` 会把历史行一起匹配；`dp_watcher` 可能读到过期的 `ExternalSourceActivity` 立即误判“已回 PC”，`query_status` 的 `head -n 2` 也会取到 ANR 行而非当前焦点。

### 改动内容
- `src/takeover/hooks.rs`：新增 `is_shell_overlay_window()`；`is_foreground_fullscreen()` 排除 `Progman`、`WorkerW`、`Shell_TrayWnd`、`Shell_SecondaryTrayWnd`、`MultitaskingViewFrame`、`ForegroundStaging`、`MiKVM*`、`ApplicationManager_DesktopShellWindow*` 等桌壳与自身窗口，真实全屏应用仍照常屏蔽热角。
- `src/takeover/mod.rs::on_control_ready_ui`：进入 `TvLocked` 后立即 `send_mouse_move(3000, 2000)` 将电视虚拟指针推至右下角（相对位移被屏幕边界钳制，与初始位置无关），远离电视左上角角标热区；之后 PC 端鼠标移动从右下角开始相对控制。
- `assets/MiTVCorner.java`：新增 `WARMUP_MS=600`，角标 overlay 出现后 600 ms 内的触摸直接忽略（吸收切换瞬间的在途指针事件）；javac + d8 整目录重编 `MiTVCorner.jar`（8360 字节），同步 `assets/` 与 `dist/assets/`，字节数变化使首次连接自动重新推送。
- `src/adb.rs`（`is_tv_on_tv_system`、`query_status` 两处）与 `src/takeover/dp_watcher.rs`（常驻探针 + 回退）：焦点命令统一改为 `dumpsys window displays | grep -E 'mCurrentFocus|mFocusedApp'`，只取当前各显示器实时焦点，不受 LAST ANR 历史污染。

### 验证
- `cargo +stable-x86_64-pc-windows-gnu build --release` 通过；`cargo test --release` 48/48 通过；`MiKVM.exe` SHA-256 `ae23b49eeab6d699b7065801955d0479fe1f9fd28429cbf5972d5bf881d9fa27`（root/dist 一致，RT_MANIFEST 已嵌入）。
- 真机点击 (6,6) 热角：`[HOT] hot corner hit at 9,9` → `[ADB] switch_to_tv_desktop ok` → `Idle -> TvLocked` → `MiTVEdge started` → `MiTVCorner started (8360 字节新 jar)`；随后 5 次采样电视焦点持续为 `com.aiotvlauncher/.MainActivity`（约 12 s 不被弹回），直到主动触发返回。
- 切回后 `TvLocked -> Idle`，电视焦点恢复 `ExternalSourceActivity`，电视端无残留 `app_process`。
- `Win+D` 让 `Progman` 成为前台后：悬停 (5,5) 液体 `visible=True`、移开 `visible=False`（旧版恒为 False）；Chrome 前台时连续两次悬停均 `visible=True`。
