# MiKVM 架构与维护文档

本文档面向 **MiKVM** 的维护者与开源贡献者，介绍整体模块设计、直连 `scrcpy-server` 跨系统多屏 KVM 状态机、`MiTVDaemon` / `MiTVEdge` 通信协议，以及未来 macOS 移植的接入点。

---

## 1. 模块总览

MiKVM 刻意保持**零重型框架**架构（无 Electron / Tauri / WebView2 / `.NET`，也无需启动 `scrcpy.exe` / SDL3 / FFmpeg），仅依赖 `windows-sys` 一个 Rust crate 直接调用系统原生 API：

| 模块 | 职责 | 平台相关性 |
| :--- | :--- | :---: |
| `src/config.rs` | `config.ini` 原子读写（兼容 UTF-8 BOM；检测到硬链接/Scoop `persist` 链接时自动原地覆写以保留链接；损坏配置显式保存前强制校验并生成不覆盖时间戳 `.bak` 备份，失败即中止保存）、可写便携目录优先 / 只读目录自动回退 `%LOCALAPPDATA%\MiKVM\`、`assets/` 与 `scrcpy/`（含系统 `PATH`）路径解析、系统浅色/深色主题查询、开机自启注册表 | 主体跨平台（自启/主题/硬链接检测与宽字符工具为 Win32） |
| `src/sys_dll.rs` | 统一的系统 DLL 安全动态加载封装（强制 `LOAD_LIBRARY_SEARCH_SYSTEM32` 防劫持，解析失败自动 `FreeLibrary` 防泄漏，运行时校验符号名 NUL 终止），供 `ddc` / `lan_scan` / `update` / `gdi` 复用 | 平台层（Windows） |
| `src/diag.rs` | 默认开启的自动轮转诊断日志（`DebugLog=True` / `--debug-log`，写数据目录 `mikvm.log`，512 KB 自动轮转），支持设置页动态开关与基于 `OnceLock` 的真正无锁 `panic` 崩溃强制落盘 | 平台层（Windows 时间戳） |
| `src/ddc.rs` | 动态加载内置 `dxva2.dll`（VCP `0x10`，懒查询真实最大 VCP 值），对支持 DDC/CI 的外接显示器免 Root 直调 DP/HDMI 背光（注：Redmi G Pro 27U MT9655 澎湃OS 固件不支持 DDC/CI） | 平台层（Windows） |
| `src/lan_scan.rs` | 动态调用 `iphlpapi.dll` 枚举在线私网 `/24` 网段、32 线程并发扫描 5555 端口并校验完整 24 字节 ADB `CNXN` 握手头过滤代理/TUN 假连通（失败/非目标主机自动断开），内置单飞 `REDISCOVER_IN_PROGRESS` 守卫与 `expected_old_addr` CAS 更新，再通过 `getprop` 优先识别小米/红米电视机型 | 平台层（Windows） |
| `src/adb_proto.rs` | 纯 Rust 直连本地 ADB Server（`127.0.0.1:5037`）TCP 协议客户端（`get-state` / `connect` / `disconnect` / `shell,v2`，带累积输出上限校验），免频繁拉起 `adb.exe` 子进程 | **100% 跨平台** |
| `src/adb.rs` / `src/adb/{transport,shell,daemon,deploy,source,su}.rs` | `DeviceController` 单一深度外部接口（8 个内聚字段，对外统一提供 `adb_path()`）与私有子模块：`transport.rs`（`AdbTransport` 接缝 + 5037 直连与 `Stdio::null()` 冷启动 + 有界 `adb.exe` 回退）、`shell.rs`（`FastShellHub` 按代次隔离常驻按键 shell、双影强杀句柄与 1.2s 写超时看门狗）、`daemon.rs`（`DaemonSliderHub` 按需 `MiTVDaemon` 含启动失败 stderr 采集、双影强杀句柄、按地址退避缓存与单队列合并滑块工作线程，背光下限 `1` 防黑屏）、`deploy.rs`（`JarDeployer` 3 活跃 JAR 与 `scrcpy-server` 原子部署）、`source.rs`（单次切源与实时焦点核验）、`su.rs`（`SuCache` 只读探测 Magisk `su 1000 -c` 与 AOSP `su 1000 sh -c`） | 主体跨平台（仅隐藏窗口标记与 DDC 回退为 Win32） |
| `src/update/{mod,http,release,install,script}.rs` | 按需检查更新与一键自更新模块：`mod.rs`（对外入口与检查编排）、`http.rs`（动态加载系统 `winhttp.dll` + 仅信任 GitHub 主机 HTTPS 重定向校验）、`release.rs`（纯内存 SemVer / JSON / `releases.atom` 与说明清洗）、`install.rs`（纯 Rust SHA-256 校验、暂存区防重解析点校验、严格 `GetSystemDirectoryW` System32 工具解析、就绪握手与回滚启动）；`script.rs` 零 `crate::*` 依赖，供生产与端到端集成测试共享同一份 `apply_update.ps1` | 平台层（Windows） |
| `src/scrcpy_proto.rs` / `src/scrcpy_proto/server_log.rs` | 纯 Rust 直连 `scrcpy-server` 异步非阻塞控制通道（独立写线程 + 鼠标增量合并队列 + `1.2s` TCP 写超时 + 单次精确 `DisconnectNotifier` + `close_sync()`/`Drop` 兜底）、UHID 67 字节虚拟相对鼠标、VelocityControl 预激发单帧突发、按键注入与双向剪贴板；附按 PID 关联的服务器日志解析器 | 核心协议跨平台（`server_log.rs` 100% 跨平台，仅 `adb` 隐藏窗口标记为 Win32） |
| `src/display.rs` | `QueryDisplayConfig` 多屏拓扑（按 `source_key` + 桌面 `RECT` 跨 GPU 复制去重，排除内屏并优先尊重显式 `TvMonitorHint`）与实际重叠接缝区间（`seam_span`）检测、小米/红米 EDID（`0xA961`）识别、内置私有 `DisplayBackend` 测试接缝、合盖与系统休眠/唤醒事件（`WM_POWERBROADCAST`）、多屏防幽灵弹窗定位、可选临时切「仅电脑屏幕」与合盖延迟开盖自动还原 | 平台层（Windows） |
| `src/clipboard.rs` / `src/clipboard/win32.rs` | Win32 `CF_UNICODETEXT` 读写（带归属窗口与 `OpenClipboard` 重试）、纯逻辑密码管理器隐私剪贴板格式判定（`ExcludeClipboardContentFromMonitorProcessing` / `CanIncludeInClipboardHistory`）及 `ClipboardSyncGuard` PC↔TV 回环防抖 | 逻辑跨平台（`win32.rs` 为 Win32 适配层） |
| `src/keymap.rs` | 12 个可映射动作、`KeyChord` 解析与格式化（严禁 `VK 0x00`/鼠标键/越界键码）、预设和录制冲突检查。按修饰键精确匹配，Windows 高风险快捷键需确认，常用软件冲突提示仅针对多屏待命可用的动作 | 逻辑跨平台（当前键码常量基于 Win32 `VK_*`） |
| `src/takeover/` | 模块化 4 态多屏 KVM 子系统：`mod.rs`（主线程 `TAKEOVER_UI` + 可重入事件队列、`enter_mode`、光标/焦点/剪贴板编排）、`display_lifecycle.rs`（基于 `DisplayBackend` 接缝的 `DisplayLifecycle` 多屏/合盖防抖还原状态机与 `TvEdgeSide` 自动持久化）、`connect.rs`（后台建连无锁 `ControlStarter`、`StartControlParams`、退避/换 IP 恢复工作线程与 `publish_client`/`claim_disconnect`）、`state.rs`（共享原子态、`TvStripSide`、修饰键含 `MOD_WIN` 与吞键位图）、`hooks.rs`（`WH_KEYBOARD_LL`/`WH_MOUSE_LL` 极薄回调壳 + 纯键鼠钩子状态机含零 I/O 死通道放行守卫、Win32 `VK`→Android 键码映射、`WM_INPUT`、粘滞键抑制）、`edge.rs`（电脑阻力墙含幽灵屏防重叠保护 + `MiTVEdge` 异步写线程与有界 `READY` 超时 + `3.0x` 预激发对齐）、`dp_watcher.rs`（可强杀常驻 shell 监听 DP / HDMI 切换，带 3s 单次探测超时） | 平台层（Windows） |
| `src/gdi.rs` / `src/flyout.rs` | 双缓冲 GDI+ Win11 圆角浮窗（自动跟随系统浅色/深色主题与任务栏配色）、矢量图标绘制、35ms 实时节流滑块（中断拖动/收起自动补交终值）、红点点击重连 | 平台层（Windows） |
| `src/settings_ui/{mod,layout,workers}.rs` / `src/keymap_ui.rs` | 原生 Win32 ComCtl32 v6 多屏设置窗口（`mod.rs` 独占 UI 线程状态与拆解后的事件分流、`layout.rs` 封装控件布局与表单校验、`workers.rs` 独占跨线程 Dekker 配对与统一扫描/更新异步完成流）与快捷键录制窗口，均支持 `WM_DPICHANGED` 动态缩放重排、实时合盖定位与 `IsDialogMessageW` 键盘导航（`Tab`/`Enter`/`Esc`） | 平台层（Windows） |
| `src/main.rs` | 单实例互斥锁（含仅测试隔离的 `Local\MiKVM_Test_*` 互斥锁与就绪后优雅退出钩子）与二次启动唤起、系统托盘消息循环（`TaskbarCreated` 图标自愈 / `IsDialogMessageW` / `WM_INPUT` / `WM_DISPLAYCHANGE` / `WM_POWERBROADCAST` / `WM_SETTINGCHANGE`）与主线程无死锁调度中枢 | 平台层（Windows） |
| `tests/win32_integration.rs` | 独立串行显式启用（`#[ignore]`，需 `--ignored --test-threads=1`）Win32 桌面集成测试目标：覆盖真实 Win32 剪贴板读写与隐私格式拦截（本地非纯文本/敏感剪贴板防误清保护）、真实 `MiKVM.exe` 走完 `apply_update.ps1` → `signal_update_ready()` → 清备份/碰撞回滚全链路（25s 外层超时防管道挂死），以及独立单线程 `WH_KEYBOARD_LL` + `SendInput` 吞键/放行冒烟 | 平台层（Windows 交互桌面） |
| `assets/MiTVDaemon.java` | 电视端 ~3.4 KB 极轻常驻桥接进程，消除 `app_process` ART 虚拟机反复冷启动开销（异常自动解包 `InvocationTargetException`，`finally` 保证退出） | Android / MT9655 电视端 |
| `assets/MiTVEdge.java` | 电视端 ~10.0 KB 完全自包含免 Root 3px 透明边沿悬浮传感器（内置 `SafeContentResolver` / `ShellContext` + 按需反射加载的 `ShellContextApi31`，零 `scrcpy-server` 类依赖，单调时钟节流 + 可取消延迟尾帧补发），实现电视 → 电脑双向滑边与精确 `y` 坐标回传 | Android TV（免 Root） |
| `extras/Fcitx5TvFix/` | 可选 Xposed / Vector 模块源码（Modern Xposed API 101 清单 + 逐 Hook 异常隔离 + `build.ps1` / `verify.ps1`）及预编译签名 `Fcitx5TvFix-v1.0.1.apk`（16.6 KB，CI 锁定 Eclipse Temurin `17.0.14+7` / `build-tools;34.0.0` / `android-34` 与官方 `libxposed:api:101.0.1` AAR 强制核验固定 SHA-256、v1/v2/v3 签名证书指纹及全部未签名载荷逐字节源码重建一致，打标签发布时附带 SLSA 溯源证明），修复 Fcitx5 在 HyperOS TV 非输入框界面的焦点与方向键拦截 | Android TV（仅 Root + Fcitx5） |

---

## 2. 核心工作流与时序

### 2.1 毫秒级背光与音量直调（按需常驻 + 自动回收）

```text
用户左键点开托盘浮窗（或切入电视控制）
   │
   ├─► DeviceController::set_keep_warm(true)
   │      └─ 后台工作线程拉起 1 条 adb shell -> su 1000 -> MiTVDaemon.jar
   │         （一次性加载 TVNative + AudioManager，输出 "READY" 后阻塞于 stdin，CPU 0%）
   │
   ├─► 拖动背光/音量滑块（或长按亮度 +/- 快捷键）
   │      ├─ flyout.rs 按 35ms 节流发最新值（按下立即发第一帧）
   │      ├─ adb/daemon.rs 单工作队列 coalescing（只保留最新目标值，杜绝并发堆积）
   │      └─ 经 stdin 写入 "B <v>\n" 或 "V <v>\n" -> 电视端内存反射直写（实测 6–9 ms）
   │
   ├─► 松开滑块（或亮度快捷键停止 450ms 后）
   │      └─ 补发一次 PIC_MODE_CHANGED 广播 + settings put global 同步系统记账
   │
   └─► 收起浮窗且未处于电视会话状态
          └─ DeviceController::set_keep_warm(false)
             └─ 空闲满 25 秒自动发送 "Q\n" -> MiTVDaemon 执行 System.exit(0) 退出（待机 0 额外内存）
```

**SU 兼容性**　[su.rs](../src/adb/su.rs) 在后台先用 `su 1000 -c 'id'` 检查原有语法，再按需尝试 `su 1000 sh -c 'id'`。仅接受返回系统 UID 1000 的调用方式。结果按电视地址和设备代次缓存，连接重置时清除。无可用权限时等待 60 秒再探测，传输失败不缓存。

**背光与音量回退**　优先使用 `MiTVDaemon`。AOSP SU 模式下，冷启动刷新也通过 Daemon 的 `G` 命令读取，按需发送 `Q` 退出。仅原有 SU 模式保留独立的 `MtkDirectTool` 回退，避免在 [Issue #3](https://github.com/Reeeabc/MiKVM/issues/3) 的 userdebug 固件上阻塞。音量可回退到 `cmd media_session volume --stream 3`，实际效果取决于固件。

**DDC/CI**　其他兼容显示器可通过 `dxva2.dll` 的 VCP `0x10` 读写背光。已识别的 Redmi G Pro 27U（XMI27B3、XMI3009 或对应名称）会跳过这条路径，包括共享同一桌面区域的复制屏。此机型曾返回 `ERROR_GEN_FAILURE`，也有接口报告写入成功但面板未变化的反馈。

### 2.2 `MiTVDaemon` 文本协议（stdin / stdout）

| 请求（stdin 一行） | 响应（stdout 一行） | 说明 |
| :--- | :--- | :--- |
| *(启动完成)* | `READY` | `TVNative` 与 `AudioManager` 反射初始化就绪 |
| `B <0..100>` | `OK B <v>` / `ERR ...` | 调用 `TVNative.setConfigValue_native(0, "g_disp__disp_back_light", v, 3)`（客户端限幅 `1..=100` 防 0% 黑屏） |
| `V <0..max>` | `OK V <v>` / `ERR ...` | 调用 `AudioManager.setStreamVolume(3, v, 1)`（上限动态读取 `getStreamMaxVolume(3)`，默认 100） |
| `G` | `G <bl> <vol>` | 一次读取当前硬件背光与媒体音量（失败项为 `-1`） |
| `Q` | *(进程立即退出)* | 调用 `System.exit(0)` 立即终止 Binder 线程与进程 |
| *(未知命令)* | `ERR UNKNOWN` | 始终回传单行响应，避免调用方 `read_line` 挂起 |

### 2.3 直连 `scrcpy-server` 多屏软 KVM 与 4 态机

MiKVM 放弃了外挂 `scrcpy.exe` 隐形窗口方案，改由 Rust 原生客户端（`src/scrcpy_proto.rs`）通过 `adb forward` 直连电视端 `scrcpy-server` 控制通道（`video=false audio=false control=true`）：

- **零焦点/输入法闪烁**：不再创建任何抢焦点的 Windows 捕获窗，电脑端中文输入法（小狼毫 / 微软拼音）完全不受打扰，也省去 `scrcpy.exe` + SDL3 + FFmpeg 约 30 MB 内存开销。
- **4 态拓扑自适应**：
  - `Idle` 表示没有接管键鼠，全部接管钩子与原始输入已卸载；仅通过 Win32 `RegisterHotKey`（`MOD_NOREPEAT`）注册唯一的 `Key.ReturnDp`（默认 `Ctrl+Alt+D`）双向切源热键，保持 0% 空闲 CPU 与 0 常驻低级钩子。关闭自动接管或多屏接管失败时，显示器仍可显示电视系统。
  - `TvLocked` 用于没有可见电脑屏幕的场景（如笔记本合盖或「仅第二屏幕」），由电视独占键鼠。切回 DP / HDMI 会结束控制，开盖后若出现可见电脑屏幕则转入 `TvFocused`。
  - `TvFocused`：多屏模式且当前键鼠焦点在电视；安装 `WH_KEYBOARD_LL` + `WH_MOUSE_LL` + `WM_INPUT` 原始鼠标增量（通过 `HELD_MODS` 独立追踪修饰键并临时禁用 5 连 Shift 粘滞键弹窗），同时将 Windows 光标隐身停泊至不可见区。
  - `TvStandby`：多屏模式且焦点切回电脑（显示器画面仍保持在电视系统）；卸载鼠标钩子与原始输入，仅保留 `ReturnDp` 与 `ToggleFocus` 两个待命全局热键，并在电脑接缝边启用可调阻力的跨屏触发墙。
- **PC ↔ TV 双向无缝跨屏与单帧高度对齐**：
  - **PC → TV**：扩展屏下按两屏**实际重叠接缝区间（`seam_span`）**换算入口比例（支持双屏错位、上下叠屏及三屏组合拼接），覆盖幽灵电视屏区域实现带 `260ms` 停顿衰减的弹性推力墙（`EdgeResistancePc`, `0~300`）；扩展模式自动识别的 `TvEdgeSide` 在启动、排列变化及 `AutoInternalOnTv` 切单屏前实时落盘至 `config.ini`；仅电脑屏下采用 2px 边缘驻留触发。切入电视瞬间，利用实测的 Android 14 `VelocityControl`（`3.000x`）特性发送 **预激发单帧突发（Primed Burst）**——同一 TCP 写入内先发 1 包 `(pin_dx, 0)` 预热加速曲线，紧接 `(0, sy)` 纵向位移包，首帧即以 **`±1px` 精度**直达对齐高度（消除可见跳跃），并配 `160ms` 闭环校验与在线自适应校准。
  - **TV → PC**：免 Root 电视端 [MiTVEdge.java](../assets/MiTVEdge.java) 监听 3px 透明边沿 `HOVER` 坐标，结合电脑端 `WM_INPUT` 外推位移累计超过 `EdgeResistanceTv`（`0~300`）即刻按实际重叠接缝区间精确映射滑回对应电脑屏。
- **对称位置记忆 & 按需剪贴板同步**：
  - 按 `ToggleFocus`（默认 `Ctrl+Alt+S`）在 PC 与电视间切换时，双方各自保留上次离开时的光标位置；进入电视前通过 `SendInput` 干净释放电脑端按住的组合修饰键，防止切屏卡键。
  - 每次切入电视按需将电脑新剪贴板推送至电视（跳过含密码管理器隐私标记的剪贴板），电视复制文本时通过 `DEV_TYPE_CLIPBOARD` 自动同步回电脑。
- **切源确认与接管顺序**
  - 开启自动接管时，若没有仍可使用的电脑屏幕，先准备控制通道再发 HOME。若另有可见电脑屏幕，先切到电视，确认后再检查能否复用连接。通道已断开时重新建立连接，失败时可从托盘重试。新会话在确认切源后才启用输入捕获和显示布局变更。关闭自动接管时直接切源。
  - [source.rs](../src/adb/source.rs) 只发一次切源命令，随后在限定时间内读回实际焦点。外接输入还要核对配置的输入编号。状态刷新、恢复和监听共用 [parse_focus](../src/adb/source.rs)，读取 `dumpsys window displays` 的默认屏幕，排除历史 ANR 和虚拟副屏。焦点为空或不明确时，当前信号源保持未知。状态查询成功读到的外接输入编号仍可更新自动回切缓存。
  - `shell,v2` 必须收到完整退出包。若命令发出后连接中断，避免通过 `adb.exe` 重放。切源结果由读回确认。
  - [接管连接模块](../src/takeover/connect.rs) 在同一把锁下处理控制通道的发布和断线判定。收到延迟的 `WM_CONTROL_EXITED` 时，若现有连接可用就忽略该消息。否则先取消尚未完成的接管任务，再释放输入并开始恢复。
- **文件部署与启动诊断**
  - [deploy.rs](../src/adb/deploy.rs) 按文件大小检查三个活跃辅助 JAR（`MiTVDaemon.jar`、`MtkDirectTool.jar`、`MiTVEdge.jar`）和 `scrcpy-server`。每次部署使用进程号和递增序号生成独立的临时文件，设置权限并核对字节数后替换目标。失败时只清理本次上传的临时文件。仅对临时故障退避重试，每个文件最多尝试三次。三个辅助 JAR 全部核验成功后，才为该设备缓存结果。
  - 启用诊断日志时，若 `scrcpy-server` 启动异常退出或控制通道握手超时，[日志解析器](../src/scrcpy_proto/server_log.rs) 按进程号关联近期的服务器日志与 Android 异常，优先保留异常类型、最深层原因和相关调用栈。每次最多记录 4 行，每行最多 200 个字符。
- **电脑 ↔ 电视单键双向切换与外接输入监听**
  - `Key.ReturnDp`（默认 `Ctrl+Alt+D`）支持单键双向切换：在电视会话（`TvFocused` / `TvLocked` / `TvStandby`）或断线恢复中按下，与托盘「切回电脑」共用 `handle_source_switch(None)`，结束控制并按 `PcSource` 切回电脑（记录 700ms 回切冷却避免长按反弹）；在电脑 `Idle` 态按下经 `WM_HOTKEY` 触发，先通过单次 `probe_focus_and_remember_at` 探测焦点并刷新外接输入缓存——若电视已在电视系统且开启自动接管，跳过 `HOME` 直接挂载键鼠控制；若已在电视系统且关闭自动接管，则切回 `PcSource`；否则切到电视系统并按配置自动接管。浮窗的 DP、HDMI 1、HDMI 2 按钮始终切换到所点的接口。
  - 使用遥控器切回任一外接输入时，`dp_watcher.rs` 通过常驻 `adb shell` 检测到 `ExternalSourceActivity`，发送 `WM_DP_RETURNED`。主线程结束控制并刷新状态，无需再次切源。若之前临时切成了「仅电脑屏幕」，程序会恢复扩展布局，合盖时则推迟到开盖后恢复。
- **首次刷新时自动发现设备**
  - 启动后首次刷新状态时，若连接失败，`main.rs` 中的 `trigger_refresh()` 会尝试一次局域网扫描。无论首次连接是否成功，`STARTUP_AUTO_SCAN_DONE` 都会阻止后续普通刷新重复扫描。点击浮窗红点重连时，若连接失败仍可再次扫描。
  - `REDISCOVER_IN_PROGRESS` 防止刷新和切源同时发起重复扫描。扫描沿用配置的 ADB 端口（默认 `5555`），对开放端口发送 31 字节原生 ADB `CNXN` 握手并校验 `CNXN`/`AUTH` 响应以穿透代理/TUN 假端口，失败或非目标主机即时断开；自动重发现仅采纳经验证的小米/红米电视机型（不误采小米手机）并更新保存 `TvAddress`。
- **休眠唤醒、Wi-Fi 瞬断与换 IP 自愈**：
  - 收到 `PBT_APMSUSPEND` 时，程序释放钩子和长连接。唤醒后，程序对 `PBT_APMRESUMEAUTOMATIC` / `PBT_APMRESUMESUSPEND` 做 3 秒防抖，清理失效的 ADB 连接并探测信号源。若电视仍在系统桌面或应用中，有可见电脑屏幕时恢复到 `TvStandby`，保留电脑焦点。没有可见电脑屏幕时进入 `TvLocked`。
  - Wi-Fi 瞬断导致控制通道意外断开（`WM_CONTROL_EXITED`）时，立刻归还电脑键鼠控制权，后台按 `1s → 2s → 4s` 退避执行 `adb disconnect` + `connect` 强制重连；若原 IP 连续失败（如路由器重启 DHCP 重分 IP），自动按网段执行一次 `lan_scan::rediscover_xiaomi_tv`（仅采纳已验证的小米/红米电视机型），找回新 IP 后自动更新落盘 `config.ini`、托盘提示并静默重连（点击切源或手动重连红点遇到失联时同样自动找回）。
- **全链路防卡死保护（零阻塞钩子、无死锁主线程 & 死通道兜底）**：
  - `ScrcpyControlClient` 通过有界无阻塞队列（自动合并连续鼠标位移，队满时保留松键/松鼠标与 `ReleaseAllInputs` 防卡键）+ 独立写线程发送 TCP 报文，并设置 **`1.2s` 写超时**，避免 `adb forward` 环回口进入 TCP 零窗口死等拖死 Windows 低级钩子；写超时与读 EOF 统一经 `DisconnectNotifier` 精确触发一次 `WM_CONTROL_EXITED`，杜绝漏报。
  - 低级键鼠钩子在吞键/吞点击前执行零 I/O 的 `is_tv_channel_live_or_bail()` 检查，通道异常时立即放行给 Windows 并由主线程记录日志和退出；主线程通过 `TAKEOVER_UI`（`RefCell` + `DEFERRED_TAKEOVER_EVENTS` 可重入排空队列）替代跨线程 `Mutex<TakeoverSession>`，彻底消除 Win32 同步消息重入死锁；后台连接经无锁 `ControlStarter` 运行，`close()`（通过 `Condvar` 等待写线程释放键鼠包，上限 180ms；退出时走 `close_sync()` + `Drop` 兜底） / 边沿传感器（异步写线程 + 3.5s `READY` 超时） / 可强杀 `dp_watcher`（3s 单次探测超时）全部异步化，`DeviceController` 通过 `clear_daemon_locked` 与超时读线程断开背光队列与守护进程锁链，透明幽灵触发窗内置 `rects_overlap()` 保护严禁覆盖可见电脑屏。

### 2.4 `MiTVEdge` 文本协议（stdin / stdout）

`MiTVEdge.jar` 完全自包含（仅需 `CLASSPATH=/data/local/tmp/MiTVEdge.jar`，不依赖 `scrcpy-server.jar` 内部类），在 `com.android.shell`（`uid 2000` + `appops set com.android.shell SYSTEM_ALERT_WINDOW allow`）及系统/Root 会话下均统一包装内置轻量 `SafeContentResolver`（动态 `IContentProvider` 代理）与 `ShellContext`（Android 12+ 按需反射加载 `ShellContextApi31` 提供 `AttributionSource`，避免 Android 10/11 字节码验证失败），兼容 Android 10–15+ `app_process` 挂载 `TYPE_APPLICATION_OVERLAY`：

| 方向 | 报文 | 说明 |
| :--- | :--- | :--- |
| stdout | `READY <w> <h>` | 3px 透明悬浮边条已挂接，回报逻辑屏幕宽高（如 `1920 1080`） |
| stdout | `H <0..10000>` | 指针悬停在边条上，附归一化位置万分比；`HOVER_ENTER` 或变化 `≥ 0.6%` 立即上报，16ms 节流窗内小位移延迟补发尾帧（`HOVER_EXIT`/换边/隐藏时取消） |
| stdout | `L` | 指针离开边条 |
| stdin | `S LEFT\|RIGHT\|TOP\|BOTTOM\|HIDE` | 动态调整边条位置或隐藏（相同方向幂等跳过，避免冗余重排） |
| stdin | `Q` | 立即移除悬浮窗并 `System.exit(0)` 退出 |

---

## 3. 配置项参考（`config.ini`）

优先位于可执行文件同级目录（只读安装目录如 `Program Files` 下自动回退至 `%LOCALAPPDATA%\MiKVM\`；首次运行自动生成，Git 忽略以防泄露个人 IP；完整示例见 [config.example.ini](../config.example.ini)）：

```ini
TvAddress=192.168.1.200:5555
AutoTakeoverOnTv=True
EdgeSwitch=True
BlockEdgeOnFullscreen=False
EdgeResistancePc=120
EdgeResistanceTv=180
ClipboardSync=True
AutoInternalOnTv=False
DebugLog=True
TvMonitorHint=Mi Monitor
TvEdgeSide=Left
PcSource=Auto
DpInput=29
Hdmi1Input=23
Hdmi2Input=24

Key.ReturnDp=Ctrl+Alt+D
Key.ToggleFocus=Ctrl+Alt+S
Key.Back=Esc
Key.Home=Home
Key.Menu=F12
Key.Voice=F11
Key.VolUp=PgUp
Key.VolDown=PgDn
Key.Mute=Ctrl+Alt+M
Key.BrightnessUp=Ctrl+Alt+Up
Key.BrightnessDown=Ctrl+Alt+Down
Key.Power=Ctrl+Alt+P
```

- `EdgeResistancePc` / `EdgeResistanceTv` 范围 `0~300`（`0` 表示一碰即过，越大越防误触，带 `260ms` 停顿清零）。
- 除 `Key.ReturnDp`（防止用户无快捷键退出控制）外，其余 `Key.*` 均可留空以禁用；鼠标滚轮默认永久映射为电视上下/左右方向键。

### 3.1 电脑回切信号源

在「ADB 设置...」中保存「电脑回切信号源」会写入 `PcSource`。旧版配置缺少该项时默认使用 `Auto`。

| `PcSource` | 「切回电脑」的目标 | G Pro 27U 默认接口编号 |
| :--- | :--- | :--- |
| `Auto` | 最近使用的外接输入，无法识别时回到 DP | 按下方对应接口映射 |
| `Dp` | 固定为 DP | `DpInput=29` |
| `Hdmi1` | 固定为 HDMI 1 | `Hdmi1Input=23` |
| `Hdmi2` | 固定为 HDMI 2 | `Hdmi2Input=24` |

`Auto` 优先使用 `DeviceController` 在本次运行中记住的外接输入。状态查询识别出接口或切换外接输入的命令成功时，程序会更新这条记录。

如果还没有记录，托盘菜单会先显示 DP。此时执行回切，后台线程会通过 `resolve_pc_source_or_query()` 查询电视的 `mitv.tvplayer.hdmi.last.source`。若读取失败或编号无法匹配，则默认使用 DP。

电视记录的上一个输入也可能来自游戏机等设备。若电脑固定接在 HDMI 2，设为 `PcSource=Hdmi2` 即可。仅当其他机型的接口编号不同，才需逐个切到对应输入，用 `adb shell settings get global mitv.tvplayer.hdmi.last.source` 查出编号并修改相应的 `*Input` 项。

---

## 4. macOS 移植接入指南（欢迎 PR）

`Cargo.toml` 已将 `windows-sys` 隔离在 `[target.'cfg(windows)'.dependencies]` 下。本地 ADB 协议客户端 `src/adb_proto.rs` 与日志解析器 `src/scrcpy_proto/server_log.rs` 已 100% 平台无关；直连控制协议层 `src/scrcpy_proto.rs` 与核心层 `adb.rs` / `config.rs` / `keymap.rs` 也已清理完跨模块 Win32 键码耦合（仅余少量 `#[cfg(windows)]` 进程/注册表/键码表隔离工作），移植 macOS 只需补齐 3 个原生适配模块：

1. **状态栏与浮窗**：使用 `NSStatusBar` + `NSPopover`（SwiftUI 或 `objc2-app-kit`）。
2. **多屏拓扑与键鼠捕获**：使用 `CGGetActiveDisplayList` + `CGEventTapCreate`（辅助功能授权）捕获相对鼠标增量与热键，直接喂给 `ScrcpyControlClient`（无需再切换输入法或维护隐形 `scrcpy` 窗口）。
3. **剪贴板桥接**：使用 `NSPasteboard` 并过滤 `org.nspasteboard.ConcealedType` / `TransientType`。

---

## 5. 发布检查清单

1. 在 Windows 上运行 `cargo test --locked`（默认执行 157 项单元与接缝状态机测试，跳过 3 项桌面集成测试以防静默改动本机剪贴板或注入按键），并在干净桌面环境运行 `cargo test --locked --test win32_integration -- --ignored --test-threads=1`（共 3 项串行 Win32 桌面集成测试），确认全部通过、零警告。运行 `cargo build --release --locked`，确认无错误和警告。GNU 构建用 `objdump -p` 检查 DLL。MSVC 构建通过 [Cargo 配置](../.cargo/config.toml) 静态链接运行库。CI 在打包前依次跑通单元测试与显式启用的串行 Win32 桌面集成测试，用 `dumpbin /dependents` 检查 MSVC 产物只依赖允许的 Windows 系统 DLL，验证 ComCtl32 v6 和 PerMonitorV2 清单，校验标签与 `Cargo.toml`/`assets/app.manifest`/`extras/scoop/mikvm.json` 版本一致，对锁定版本的 `scrcpy` 压缩包校验 SHA-256，并通过 `extras/Fcitx5TvFix/verify.ps1` 以锁定工具链（Eclipse Temurin `17.0.14+7` + `build-tools;34.0.0` + `android-34` + 官方 `io.github.libxposed:api:101.0.1` AAR）强制核验预编译 APK 的固定 SHA-256、v1/v2/v3 签名证书指纹、ZIP 条目白名单及全部未签名载荷（`AndroidManifest.xml`/`resources.arsc`/`classes.dex`/`META-INF/xposed/*`）逐字节源码重建一致性。
2. 确认没有把个人 `AGENTS.local.md`、`config.ini`、`*.log`、`*.log.old`、`HANDOFF.md`、`.handoffs/`、`scrcpy/`、`*.exe`、`*.jks` 提交进仓库（`git status` 干净）。
3. 更新版本号（`Cargo.toml`、`Cargo.lock`、`assets/app.manifest`、`extras/scoop/mikvm.json`），提交并推送 `main`。
4. 打附注标签推送：`git tag -a vX.Y.Z --cleanup=verbatim -F <notes.txt> && git push origin vX.Y.Z`。GitHub Actions 将在独立受控的 `release` job 中自动以纯净版本号 `vX.Y.Z` 作为 Release 标题、提取标签摘要与正文作为简洁 Release Notes，生成 SLSA 构建溯源证明（`actions/attest-build-provenance`），并自动编译附带 `MiKVM-windows-x64-full.zip`、`MiKVM-windows-x64-lite.zip`、`Fcitx5TvFix-v1.0.1.apk` 与 `SHA256SUMS.txt`。
