# MiKVM

[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Platform: Windows 10/11](https://img.shields.io/badge/Platform-Windows%2010%2F11-0078D6.svg)](#环境要求与兼容性)
[![Rust](https://img.shields.io/badge/Built%20with-Rust%20%2B%20Win32-orange.svg)](#从源码构建与开发者文档)

一款专为 **Redmi 显示器 G Pro 27U（MiTV-MFFU1 / beekeeper）** 及小米澎湃OS智能显示器打造的极轻量 **Windows 11 托盘切换器与多屏跨系统软件 KVM**。

无需遥控器、无需硬件 USB 切换器、不挑电脑键鼠——在电脑右下角即可一键切换 **电视系统 / 电脑 DP / HDMI 1 / HDMI 2**、**6–10 ms 毫秒级调节真实硬件背光与音量**，并通过纯 Rust **直连 `scrcpy-server` 控制通道**实现多屏无缝跨系统 KVM：显示器切到电视系统观影时，笔记本或副屏仍可自由办公，**鼠标滑过屏幕边缘或按快捷键即可在 Windows 与 Android TV 之间无缝穿梭**，对电脑端中文输入法零打扰。

## 界面与跨屏演示

<p align="center">
  <img src="docs/screenshots/demo.gif" alt="MiKVM 多屏无缝跨系统软件 KVM 功能示意" width="760" />
</p>

<table>
  <tr>
    <td align="center" width="33%">
      <img src="docs/screenshots/flyout.jpg" alt="Windows 11 原生托盘浮窗" /><br />
      <sub><b>Win11 原生圆角托盘浮窗</b></sub>
    </td>
    <td align="center" width="33%">
      <img src="docs/screenshots/settings-v2.3.jpg" alt="ADB 与多屏键鼠设置" /><br />
      <sub><b>ADB 与多屏键鼠设置</b></sub>
    </td>
    <td align="center" width="33%">
      <img src="docs/screenshots/keymap.jpg" alt="自定义遥控快捷键" /><br />
      <sub><b>点击录制自定义遥控快捷键</b></sub>
    </td>
  </tr>
</table>

---

## 核心特性

- **多屏无缝跨系统软件 KVM（零硬件、零输入法打扰）**：纯 Rust 直连 `scrcpy-server` 控制通道（免启动 `scrcpy.exe`），不抢占 Windows 焦点、电脑中文输入法零闪烁；鼠标滑过屏幕边界双向无缝跨屏并单帧等高对齐，支持独立调节双向撞边推力（`0~300`），拖拽窗口自动防误触，浮窗底栏支持一键开关「全屏防跨屏」。
- **灵活的多屏与合盖体验**：自动识别四方向扩展布局与合盖/开盖切换，支持按需剪贴板双向同步（自动过滤密码管理器隐私内容），以及可选的「切电视临时切为仅电脑屏幕、回电脑 / 开盖自动还原」。
- **极致轻量的 Windows 11 原生体验**：单文件约 **600 KB**、零外部运行库、待机 **0% CPU**；自动跟随浅色/深色主题与跨屏动态 DPI 缩放，任务栏重建自动找回托盘图标，设置页支持按需检查并一键自动更新（校验 SHA-256）。
- **毫秒级背光 & 音量直调**：免 Root 支持原生音量调节与 OSD 提示；已 Root 设备通过轻量桥接实现 **6–10 ms** 硬件背光与音量直写，内置最低亮度 `1` 防误拉黑屏。
- **省心自愈与零门槛配网**：首次打开浮窗未连接时自动扫描局域网 `5555` 发现小米/红米显示器（亦支持设置页手动扫描）；支持休眠唤醒、Wi-Fi 断连与路由器换 IP 自动重连找回。
- **自定义遥控快捷键 & 小爱远场语音**：支持点击录制按键、冲突检测与预设切换，切回电脑自动卸载钩子；支持免 Root 一键呼出显示器自带远场麦克风小爱语音（更多底层原理见 [架构文档](docs/ARCHITECTURE.md)）。

<details>
<summary><b>查看默认遥控快捷键（「切换信号源」可改键，需保留绑定）</b></summary>

| 快捷键 | 功能 |
| :--- | :--- |
| `Ctrl + Alt + S` | 多屏模式下在电脑与电视间切换键鼠焦点（保持电视画面） |
| `Ctrl + Alt + D` | **全局单键双向切换（电脑 ↔ 电视）**：在电脑画面按下切到电视并自动接管键鼠（若已用遥控器进电视，则跳过主页直接接管）；控制或待命电视时再按，结束控制并按「电脑回切信号源」切回电脑 |
| `↑ / ↓ / ← / →` / `Enter` / 滚轮 | 方向键与确认 |
| `Esc` / 鼠标后退侧键 | 返回 |
| `Home` / 鼠标中键或前进侧键 | 主页 |
| `F12` / `F11` | 小米菜单键 `≡` / 小爱机身远场语音（免 Root） |
| `PgUp` / `PgDn` / `Ctrl + Alt + M` | 电视音量 `+` / `-` / 静音 |
| `Ctrl + Alt + ↑ / ↓` | 显示器硬件亮度 `+` / `-` |
| `Ctrl + Alt + P` | 电源息屏待机 |

录制时会检查常见 Windows 快捷键与系统热键占用。遇到 `Alt + Tab`、`Alt + F4`、全局单键或常用 `Ctrl` 组合会先询问，取消后保留原绑定。`Ctrl + Alt + Del` 和 Win 组合键不可绑定。「切换信号源」在电脑和电视下均全局生效且必须保留绑定；若与其他软件冲突，可在快捷键设置中随时修改。多屏待命时只有「切换信号源」和「切换键鼠焦点」会拦截电脑按键。

</details>

---

## 环境要求与兼容性

### 1. 电视 / 智能显示器端
- **Redmi G Pro 27U**（其他小米澎湃OS / MIUI TV 显示器或电视也可在 `config.ini` 中调整 `DpInput / Hdmi1Input / Hdmi2Input` 适配）。
- 已开启无线 ADB（5555 端口），与电脑处于同一局域网（建议在路由器为显示器绑定静态 IP；若已 Root，推荐配合 `MiTV ADB Keeper` 保持开机常开 ADB）。

| 功能 | 免 Root | 已 Root |
| :--- | :---: | :---: |
| 信号源切换（电视 / DP / HDMI 1 / HDMI 2） | ✅ | ✅ |
| 直连 `scrcpy-server` 无线键鼠控制 + 自定义快捷键 | ✅ | ✅ |
| 多屏双向滑边跨屏（`MiTVEdge.jar`）+ 单帧等高对齐 | ✅ | ✅ |
| 电脑 ↔ 电视剪贴板按需同步（自动隐私过滤） | ✅ | ✅ |
| 小爱机身远场语音助手（`F11`） | ✅ | ✅ |
| 电视音量调节（`PgUp/PgDn` 及面板音量滑块） | ✅ | ✅（6–10 ms 桥接） |
| 真实硬件背光直写（面板背光滑块 + 亮度快捷键） | ⚠️（仅支持 DDC/CI 的机型；27U 不支持） | ✅（全模式 6–10 ms 桥接） |

### 2. 电脑端
- **Windows 10 / 11**（纯原生 Win32 可执行文件，零运行库；对电脑键鼠类型、连接方式与配列无任何限制）。
- [Releases](https://github.com/Reeeabc/MiKVM/releases) 提供 **完整开箱版（`full.zip`，已内置官方 `adb` 与 `scrcpy-server`）** 和 **精简版（`lite.zip`，适合已装过 `scrcpy` 的用户，支持自动识别同级 `scrcpy/` 目录或系统环境变量 `PATH`）**。

---

## 快速使用

1. **新手推荐（开箱即用）**：从 [Releases](https://github.com/Reeeabc/MiKVM/releases) 下载 **`MiKVM-windows-x64-full.zip`**，解压到任意文件夹。
   > 若下载精简版 `MiKVM-windows-x64-lite.zip` 或从源码编译，可将 [scrcpy Windows 64-bit](https://github.com/Genymobile/scrcpy/releases/latest) 解压到同级 `scrcpy/` 目录（需包含 `adb.exe` 与 `scrcpy-server`，或确保两者已在系统 `PATH` 中）。
2. 双击运行 **`MiKVM.exe`**，左键点击托盘图标打开浮窗。首次刷新时若连接失败，MiKVM 会自动扫描一次局域网，查找开启无线 ADB 的小米或红米显示器。也可以打开 **「ADB 设置...」**，点击「扫描设备」或手动填写地址。
3. **切回电脑**时，MiKVM 默认跟随最近使用的外接输入，无法识别时回到 DP。如果显示器还接了游戏机或另一台电脑，建议在「ADB 设置...」→「电脑回切信号源」中选定本机所接的 DP、HDMI 1 或 HDMI 2，点击「保存」。
4. **切换键鼠和画面**
   - 随时可按 `Ctrl + Alt + D`（可自定义）在电脑与电视间一键双向切换：在电脑画面按下切到电视并接管键鼠；若已先用物理遥控器进了电视系统或应用，按下可直接接管键鼠而不退回主页；在电视会话中再按则按「电脑回切信号源」切回电脑。
   - 使用**单屏**时，切到电视系统后默认由电视独占键鼠。按 `Ctrl + Alt + D` 结束控制并切回电脑画面。
   - 使用**多屏**时，在 Windows「设置 → 系统 → 显示」中按实际位置排列扩展屏。切到电视后，滑过屏幕边缘或按 `Ctrl + Alt + S` 只切换键鼠焦点，电视画面保持不变。按 `Ctrl + Alt + D` 可切回电脑画面。

   开启自动接管时，单屏会先准备好控制通道再切换画面。如果还有可见的电脑屏幕，MiKVM 会先切到电视，接管失败时可以从电脑托盘重试。若无法确认电视当前画面，面板会显示「未知」。

   MiKVM 会记住扩展屏方向。无线多屏未接视频线时，请在 `config.ini` 中手动设置 `TvEdgeSide`。双向撞边推力可在「ADB 设置...」中分别调节，范围为 `0~300`。

---

## 电视端中文输入法推荐（配合电脑实体键盘打字）

电视自带的搜狗 TV 输入法主要面向遥控器五向键，用电脑实体键盘输入中文体验较差。推荐按是否 Root 选择以下方案：

### 1. 免 Root 首选：同文输入法（[Trime](https://github.com/osfans/trime/releases) / Rime 引擎）
- **特点**：**完全不需要 Root，不需要任何 Xposed 模块**，实测开箱即可配合 `MiKVM` 正常使用电脑键盘打中文。
- **配置步骤**：
  1. 在电视上安装 `com.osfans.trime-*-arm64-v8a-release.apk`；
  2. 打开一次「同文输入法」App 点击 **「部署」**，等待词库编译完成（约 10–20 秒）；
  3. 在电视「系统设置 → 通用设置 → 输入法」切为 **同文输入法**，或免 Root 执行：
     ```powershell
     adb shell ime enable com.osfans.trime/.ime.core.TrimeInputMethodService
     adb shell ime set com.osfans.trime/.ime.core.TrimeInputMethodService
     ```
- **进阶词库**：可导入 [雾凇拼音（rime-ice）](https://github.com/iDvel/rime-ice)，与电脑端小狼毫（Weasel）共用同一套配置与词库。若需访问外部 `/sdcard/rime` 目录，免 Root 授权一次即可：
  ```powershell
  adb shell appops set com.osfans.trime MANAGE_EXTERNAL_STORAGE allow
  ```

### 2. 已 Root 进阶方案：小企鹅输入法（[Fcitx5 for Android](https://github.com/fcitx5-android/fcitx5-android/releases)）
- **特点**：启动快、自带现代简体拼音词库、实体键盘悬浮候选条精致小巧。
- **注意点**：在小米澎湃OS TV 上直接安装时，非输入框界面容易抢焦点/拦截方向键，需在 Root + Zygisk（LSPosed / Vector）环境下搭配本仓库附带的轻量修复模块 **[extras/Fcitx5TvFix](extras/Fcitx5TvFix/README.md)**（仅 Hook `org.fcitx.fcitx5.android`，不改系统框架）。

---

## 问题排查与反馈

如遇到连接失败、多屏跨边异常、休眠/合盖恢复异常等 Bug，欢迎提交 [GitHub Issue](https://github.com/Reeeabc/MiKVM/issues/new?template=bug_report.yml)：

1. 左键托盘浮窗 → **「ADB 设置...」** → 点击底部 **「打开日志」**，即可直接打开诊断日志 `mikvm.log`（满 512 KB 自动轮转为 `mikvm.log.old`；日志不含按键明文与剪贴板内容，可按需隐去内网 IP 后段）。
2. 在 Issue 模板中附上 `mikvm.log`、问题发生的大概时间点、复现步骤以及系统/多屏/是否 Root 等环境信息即可快速定位。

---

## 从源码构建与开发者文档

需要 Rust 工具链（Windows MSVC 或 MinGW/GNU 均可）：

```powershell
cargo build --release
copy target\release\MiKVM.exe .\MiKVM.exe
```

- 详细架构设计、`MiTVDaemon` / `MiTVEdge` 协议与二次开发指南见 [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)（AI 协作维护规范见 [AGENTS.md](AGENTS.md)）。
- 如需早期无外部依赖的 C# (.NET Framework 4) 原型版本源码，请切换至历史标签 `v1.0-csharp`。

---

## macOS 支持计划

目前正式发布版为经过真机充分验证的 **Windows 10 / 11 原生版**。项目已在 `Cargo.toml` 中隔离 Windows 依赖，其中本地 ADB 协议客户端（`src/adb_proto.rs`）与日志解析器（`src/scrcpy_proto/server_log.rs`）完全平台无关，直连控制通道（`src/scrcpy_proto.rs`）与核心配置/快捷键逻辑也仅余少量 Win32 进程和键码适配点，欢迎拥有 macOS 与 Redmi G Pro 27U 的开发者通过 PR 贡献 macOS 适配层。急用的 macOS 用户现阶段也可参考同生态的 [redmi-g-pro-27u-monitorswitch](https://github.com/HanHan666666/redmi-g-pro-27u-monitorswitch)。

---

## 致谢与许可

- 本项目采用 [MIT License](LICENSE) 开源。
- 信号源指令、面板交互灵感及历史归档的 `VolDirectTool.jar` 来自 [HanHan666666/redmi-g-pro-27u-monitorswitch](https://github.com/HanHan666666/redmi-g-pro-27u-monitorswitch)（MIT）。
- `MtkDirectTool.jar` 及 MTK 背光寄存器读写方案来自 [YiHoooong/Mimonitor_Toolbox](https://github.com/YiHoooong/Mimonitor_Toolbox)（MIT）。
- 电视端直连控制服务基于 [Genymobile/scrcpy](https://github.com/Genymobile/scrcpy)（Apache-2.0）。
- 详细第三方声明见 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)。
