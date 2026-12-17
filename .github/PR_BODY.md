## 概述

在 [MiKVM](https://github.com/Reeeabc/MiKVM) 基础上新增一套**左上角液态玻璃热角**与**完整遥控快捷键**能力，并修复了若干接管/焦点相关问题。在 Redmi G Pro 27U（内置 Android TV，已 Root，Magisk + LSPosed）通过 HDMI1 连接 Windows 11 的环境下实测通过。

所有改动向后兼容：新配置项均有默认值，未配置时行为与原版一致或按默认开启。

---

### 1. 左上角液态玻璃热角（PC 端）

- **无缝贴角 + 液态流入动画**：提示层锚定在主显示器原点 `(0,0)`，无间距。鼠标进入热区后，液体从左上角以带圆润前缘的方式**动态涌出**（约 1.0 s 铺满），前缘带指状行波；铺满后保持持续流动：焦散亮线漂移闪烁、斜向光泽往返摆动、注入高光呼吸；文字在液体覆盖后淡入。移出热区后约 0.3 s 回流隐藏。
- **5 种可切换形态**（托盘右键菜单或 `HotCornerHintStyle=1..5`，切换即时生效）：
  1. 融团流（smin metaball 融合 + 两叶瓣 + 前方水珠）
  2. 水舌拖尾（对角线拉长水舌 + 分离珠链）
  3. 波纹水洼（正弦域扭曲边界）
  4. 角落渗流（沿顶边/左边细流 + 中央水团 + 游离珠）
  5. 垂流水痕（左侧向下垂流 + 末端水珠，**默认**）
- **光学模型**：SDF + 多项式 smin 融合、域扭曲、1 px box-ramp 覆盖、透明主体 + 折射壁、锐利内缘高光、分层 RGB 色散、细长焦散光带、斜向光泽、左上注入高光、方向投影与冷色边缘辉光；预乘 alpha。
- **文字提示**：贴近左上角显示「回电视 / 点击切换」或「HDMI1 / 点击切换」，1-bpp 单色位图 mask + 阴影（规避 ClearType 子像素污染）；可在托盘勾选 `热角显示提示文字`（`HotCornerHintText=True/False`）隐藏文字而保留液体。
- **交互**：`WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST`，点击穿透、不抢焦点；软件光栅化 32-bpp DIB，16 ms 定时器驱动动画，`UpdateLayeredWindow(ULW_ALPHA)` 提交。
- **全屏保护**：前台为真实全屏窗口时同时屏蔽热角液体与点击；桌面壳（`Progman`、`WorkerW`、任务栏等）与自身窗口不视为全屏，避免点击热角后落到桌面导致热角失效。
- **点击行为**：`HotCornerMode=Home` 发送 `KEYCODE_HOME` 回到电视系统（优先）；`HotCornerMode=Hdmi1` 强制切 HDMI1。

### 2. 电视端透明角标（`MiTVCorner.jar`）

- 会话语义下通过 `app_process` 启动，在电视左上角绘制 48×48 透明角标（可调 `TvCornerSize`），旁边提示「点此回到电脑」；点击直接切回 Windows/HDMI1。
- 启动后 600 ms 预热期忽略触摸，吸收切换瞬间的在途指针事件；PC 进入接管态时会把虚拟 UHID 指针推离左上角，避免误触角标被立刻弹回 HDMI。

### 3. 全局快捷键 / 遥控快捷键

- `Key.SwitchToTv` / `Key.SwitchHdmi1` / `Key.SwitchHdmi2` 切源键**在 PC 桌面与电视接管态均生效**（中文输入法开启时亦可靠）。
- 其余遥控动作（Back/Home/Menu/语音/音量/亮度/待机、ReturnDp、ToggleFocus）全部由 40 ms 轮询看门狗分发，不依赖可能被 Windows 静默丢弃的 `WH_KEYBOARD_LL`。
- 按键录制时检测与 Windows 系统快捷键的冲突：硬冲突（`Ctrl+Alt+Del`、`Alt+Tab`、`Alt+F4`、`Ctrl+Shift+Esc`、`PrtSc` 等）拒绝并提示换键；软冲突（`Ctrl+W/T/N/P/R`、`Alt+F` 等）给出提示但允许保存。
- `Key.ReturnDp` 等绑定可正常清除。

### 4. 连接与输入可靠性

- 直连 `127.0.0.1:5037` ADB 协议（`host:transport:` / `shell:` / `forward:`），长驻进程不再反复拉起 `adb.exe`；`adb push` 3 次重试。
- scrcpy 控制通道启动预热并在返回 PC 后保留通道，电视端虚拟鼠标光标约 2 ms 出现（原为数秒）。
- 焦点查询统一为 `dumpsys window displays | grep -E 'mCurrentFocus|mFocusedApp'`，只取当前各显示器实时焦点，避免 `dumpsys window` 头部 `WINDOW MANAGER LAST ANR` 历史快照污染导致误判切回。
- 资源目录解析同时兼容根目录 `scrcpy` 与 `dist\scrcpy`。

### 5. 配置示例

```ini
; 热角模式：Home=回电视系统，Hdmi1=强制切 HDMI1
HotCornerMode=Home
; 电视端角标尺寸（像素，0=不显示）
TvCornerSize=48
; 前台全屏应用时屏蔽左上角热角
BlockEdgeOnFullscreen=True
; 热角液态形态：1=融团流 2=水舌拖尾 3=波纹水洼 4=角落渗流 5=垂流水痕
HotCornerHintStyle=5
; 热角悬停时是否显示提示文字（托盘右键菜单也可切换）
HotCornerHintText=True
```

---

### 改动文件

- 新增：`src/hotcorner_hint.rs`、`src/adb_proto.rs`、`src/scrcpy_proto.rs`、`src/keymap_ui.rs`、`src/takeover/dp_watcher.rs`、`assets/MiTVCorner.java` 等（详见 `PATCH_NOTES.md`）。
- 修改：`src/main.rs`、`src/config.rs`、`src/keymap.rs`、`src/takeover/{mod,hooks,state,edge}.rs`、`src/adb.rs`、`build.rs`、`assets/app.manifest`、`config.example.ini` 等。

### 验证

- `cargo build --release` 通过；`cargo test --release` 48/48 通过。
- 真机验证：热角悬停时 8 帧生长截图哈希互不相同、满态后 6 帧（每 120 ms）持续变化；移开自动隐藏；托盘即时切换 5 种形态与文字显隐；点击热角后电视焦点连续采样保持在 `com.aiotvlauncher/.MainActivity`（约 12 s 不被弹回）；切回后 `TvLocked -> Idle`，电视端无残留 `app_process`；`Win+D` 使桌面成为前台后热角仍正常显示。
- 未验证：电视系统顶栏遮挡角标（可增大 `TvCornerSize`）；Fcitx5 候选词上屏细节。
