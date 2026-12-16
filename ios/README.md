# SXDffle for iOS / iPadOS（GPU 线移植）

在 iPad 上用 Safari 之外的浏览器打开网页 Flash 页游：WKWebView 负责网页，Ruffle（wgpu / Metal）负责在原生视图里播放 SWF。

**状态：首个可构建版本（0.1.0）。** 需要 macOS + Xcode 编译（本仓库通过 GitHub Actions 的 macOS runner 构建未签名 IPA），然后由 AltStore / Sideloadly 用免费 Apple ID 签名安装到 iPad（7 天有效）。

## 目录

| 路径 | 内容 |
|---|---|
| `sxdffle-ios/` | Rust 静态库（`libsxdffle_ios.a`）：Ruffle 引擎 + wgpu Metal 渲染 + CoreAudio 音频 + iOS 字体链 + C ABI |
| `ios/SXDffle/` | Swift 宿主 App（WKWebView + 注入脚本 + CAMetalLayer 视图） |
| `ios/project.yml` | XcodeGen 工程描述（`xcodegen generate` 生成 `SXDffle.xcodeproj`） |
| `ios/scripts/build_ios.sh` | macOS 一键构建未签名 IPA |
| `.github/workflows/ios-build.yml` | GitHub Actions 自动构建（macOS runner），产出 artifact |

## 架构（与 Android GPU 线对齐）

```
Swift (UIKit)                       Rust (sxdffle-ios staticlib)
  WKWebView (网页 + JS 注入)          ruffle_core (AVM2/ActionScript)
    │ SxdffleBridge.* postMessage      ruffle_render_wgpu (Metal)  ──► CAMetalLayer
    ▼                                 ruffle_frontend_utils (reqwest/rustls, TCP sockets)
  BrowserViewController               cpal (CoreAudio) 音频后端
    │ openEmbed                       ruffle_video_software (H.263/VP6)
    ▼                                 IosUiBackend (系统字体: PingFang/Heiti/Songti)
  FlashEmbedView (CAMetalLayer) ────► EmbedSession 渲染线程 (tick/render/present)
```

- 触摸：`UIView` 触摸事件 → `sxd_embed_touch`（物理像素坐标）→ Ruffle Mouse 事件
- 尺寸/旋转：`layoutSubviews` 更新 `CAMetalLayer.drawableSize` 并 `sxd_embed_resize`
- 网络：与 Android 线相同的 `ExternalNavigatorBackend`（rustls + 平台证书校验，TCP Socket Allowed）
- ExternalInterface：`get_id() = "sxdffle"`；未知方法返回 `undefined`（与 Android 线行为一致，避免游戏误判宿主能力）

## 构建（GitHub Actions，推荐）

1. 把本仓库（含 `sxdffle-ios/` 和 `ios/`）推到一个 GitHub 仓库（public 即可，Actions 免费）。
2. `Actions` → `iOS Build (unsigned IPA)` → `Run workflow`（或直接 push 触发）。
3. 构建完成后下载 artifact `SXDffle-unsigned-ipa`，解压得到 `SXDffle-unsigned.ipa`。

## 签名安装（免费 Apple ID）

Windows 上用 [AltStore](https://altstore.io/)（AltServer）或 [Sideloadly](https://sideloadly.io/)：

1. 安装 AltServer / Sideloadly，用数据线连接 iPad 并信任电脑。
2. 用 Apple ID 登录（免费账号即可）。
3. 选择 `SXDffle-unsigned.ipa` 安装到 iPad。
4. 免费签名 7 天过期，需要在电脑上重新签名（AltStore 可自动续签）。

> 也可以：`xcodebuild` 在有 Apple ID 的 Mac 上直接 `-allowProvisioningUpdates` 安装到真机。

## 本地 macOS 构建

```bash
brew install xcodegen
bash ios/scripts/build_ios.sh
# 产物：ios/SXDffle-unsigned.ipa
```

## 已知限制（首版）

- 第一个版本以内嵌视图全屏显示（暂未按网页里 `<embed>` 元素的精确矩形摆放）；
- 网页 JS → SWF 的 `ExternalInterface` 同步调用（`SxdffleBridge.externalCall`）在 WKWebView 下暂无同步通道，返回空；SWF → 网页（`ExternalInterface.call`）由引擎侧正常处理；
- 暂未支持软键盘输入/文本域编辑（Flash 内输入框）；
- 未上架 App Store（免费分发采用 AltStore/Sideloadly 自签）。
