# Fcitx5TvFix（小米澎湃OS TV / HyperOS 小企鹅输入法焦点修复模块）

一个仅作用于 `org.fcitx.fcitx5.android`（**不 Hook `system_server`**）的极简 LSPosed / Vector 模块（基于 Modern Xposed API），用于修复 **Fcitx5 for Android（小企鹅输入法）** 在小米电视 / 红米 G Pro 27U（HyperOS TV）上的以下问题：

1. **非输入框强制弹出 / 抢焦点**：当当前界面没有聚焦文本输入框（`InputType.TYPE_NULL`）时，`onEvaluateInputViewShown()` 返回 `false`、`onStartInput()` 主动隐藏软键盘、`onComputeInsets()` 清空触摸区域。
2. **拦截遥控器方向键与系统按键**：在非输入框场景下放行方向键 / 确认 / 返回键，并对 `HOME / MENU / POWER / VOLUME / VOICE_ASSIST` 等电视系统键始终放行。
3. **Android 14 输入法切换空转**：在非输入框场景下屏蔽冗余的 `switchInputMethod` 调用。

## 安装与启用
1. 在电视上安装 [Fcitx5 for Android](https://github.com/fcitx5-android/fcitx5-android/releases) 与 `Fcitx5TvFix` APK（可从本仓库 Releases 下载，或使用同目录 [build.ps1](build.ps1) 配合 Android SDK `build-tools` 与 `libxposed-api` 101 自行编译并 v2/v3 签名）。
2. 在 **Vector / LSPosed 管理器** 中启用 **Fcitx5TvFix** 模块。
3. 作用域仅勾选 **`小企鹅输入法 (org.fcitx.fcitx5.android)`**，无需勾选系统框架。
4. 强行停止一次小企鹅输入法（或重启电视）即可生效。

## 签名校验与来源验证
- **官方签名证书 SHA-256 指纹**（`CN=Fcitx5TvFix, O=MiTV, C=CN`，RSA 2048，APK Signature Scheme v1/v2/v3）：
  ```text
  d822e2ff8f62fc7c71b16e019a746b71f81b8300f7bbdb275d6a08fa37291aad
  ```
- **当前版本文件 SHA-256**（`Fcitx5TvFix-v1.0.1.apk`）：
  ```text
  128a3105a2bea6a24e9d4268aa1ed34290cf4409c0593437b495b22d844517a7
  ```
- 安装前可用 Android SDK `apksigner` 或同目录 [verify.ps1](verify.ps1)（CI 每次构建均强制执行）独立核验签名证书、条目白名单与源码重建一致性：
  ```powershell
  apksigner verify --verbose --print-certs Fcitx5TvFix-v1.0.1.apk
  .\verify.ps1 -ExpectedApkSha256 "128a3105a2bea6a24e9d4268aa1ed34290cf4409c0593437b495b22d844517a7" -ExpectedCertSha256 "d822e2ff8f62fc7c71b16e019a746b71f81b8300f7bbdb275d6a08fa37291aad"
  ```
- 从 GitHub Releases 下载的产物还附带 SLSA 构建溯源证明，可通过 GitHub CLI 核验：
  ```powershell
  gh attestation verify Fcitx5TvFix-v1.0.1.apk --repo Reeeabc/MiKVM
  ```

## 自行编译（Windows PowerShell）
```powershell
.\build.ps1 `
  -AndroidSdk "D:\Android\Sdk" `
  -LibXposedApiJar "D:\libs\api-101.jar" `
  -Keystore "path\to\release.jks" `
  -KeyAlias "fcitx5tv" `
  -StorePass "<store-pass>"
```
> 提示：Android 14（HyperOS TV）要求启用 APK Signature Scheme v2/v3（`apksigner`），请勿仅用 `jarsigner`（v1）签名；若覆盖升级现有已安装版本，需使用同一签名密钥。

> 不想折腾 Root / Xposed 的用户，推荐直接使用免 Root 开箱可用的 **同文输入法（Trime / Rime）**，详见仓库根目录 [README.md](../../README.md)。
