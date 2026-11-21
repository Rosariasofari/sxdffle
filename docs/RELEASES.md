# 版本与产物约定（GPU / CPU 双线）

> 2026-11-21 起，GPU 线与 CPU fork 线在**包名与签名上彻底分开**，可并存安装。

## 混用区间（已结束）

| 版本 | 说明 |
| --- | --- |
| 0.261327 ~ 0.261427 | **纯 GPU** 线，包名 `com.sxd.sxdffle.dev` |
| 0.261429 ~ 0.261434 | **混用**：CPU 构建沿用 `com.sxd.sxdffle.dev` + GPU 签名，覆盖安装 |
| 0.261435 起 | CPU 独立：包名 `com.sxd.sxdffle.cpu` + 独立签名 `keystore/sxdffle-cpu.jks` |

## 固定基线

| 线 | 版本 | 包名 | 签名 | 产物 |
| --- | --- | --- | --- | --- |
| **GPU（稳定）** | `0.261427`（tag `v261427-gpu-stable`） | `com.sxd.sxdffle.dev` | `keystore/sxdffle-dev.jks` | `SXDffle-GPU-v0.261427-stable-arm64-v8a.apk` |
| **GPU（含返回键修复）** | `0.261438`（tag `v261438-gpu-backfix`） | `com.sxd.sxdffle.dev` | 同上 | `SXDffle-GPU-v0.261438-dev-arm64-v8a.apk` |
| **CPU（fork）** | `0.261435`（tag `v261435-cpu-separated`） | `com.sxd.sxdffle.cpu` | `keystore/sxdffle-cpu.jks` | `SXDffle-CPU-v0.261435-dev-arm64-v8a.apk` |

## 构建方式

```bash
# GPU 线（默认）
./run_build<ver>.sh

# CPU 线：加 cpu_renderer feature，并传独立包名与签名
gradle.bat :app:assembleRelease \
  -PsxdAppId=com.sxd.sxdffle.cpu \
  -PsxdKeystoreProps=keystore-cpu.properties
```

`app/build.gradle.kts` 里新增两个属性：`sxdAppId`、`sxdKeystoreProps`（默认回落到原 GPU 配置）。

## 返回键行为（0.261437 起，GPU/CPU 共用）

- 在游戏页/内嵌游戏里按返回：**直接退出应用**（`finishAndRemoveTask()`），不再走 WebView 历史后退。
- 原因：后退会回到入口页，页面 JS 的 `openEmbed` 与 3 秒一次的入口轮询会再次接管，表现为「退出后游戏又被自动加载回来」。
- 新增 `autoEmbedSuppressed` 闩：返回键退出、菜单「关闭内嵌」都会置位；用户主动点链接（`shouldOverrideUrlLoading`）或菜单「全屏/重新进入」时解除。
