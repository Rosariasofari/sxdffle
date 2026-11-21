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
