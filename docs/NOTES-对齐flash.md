# 对齐 Flash 内存目标 —— 状态交接（更新于 2026-11-15 14:3x）

## 当前数字（388/391 真机实测，空闲主城）

| 指标 | 值 |
| --- | --- |
| 进程 RSS | 1,495 ~ 1,676MB |
| 匿名 | 1,452 ~ 1,475MB |
| 文件（可丢弃） | 170 ~ 251MB |
| 堆账面（物理） | 1,058 ~ 1,159MB |
| 分配器碎片（匿名 − 物理堆） | 240 ~ 326MB |

### 堆内归属（≥64K 大块，8MB 阈值时的可见项）

| 分类 | 字节 |
| --- | --- |
| AS3执行 | 289MB |
| 引擎帧 | 233MB |
| GC slab | 227MB（满 3,011 / 半满 116 / 稀疏 406 / 极稀疏 268 / 空 0，约 138 万存活对象） |
| AS3位图 | 31MB |
| SWF解析 | 11MB |
| 宿主线程 | 13MB |

## 参考值（Flash）

- CefFlashBrowser PPAPI 插件进程：约 624MB（早前 FrameScope 实测，游戏运行中）
- 整机 6 进程：1,153MB 工作集、133 线程、119MB 专用 VRAM、FPS p50 52
- 注意：这个 624MB 是在哪个场景、哪个时刻测的尚未复核，需要用同一场景重新测一次

## 已定位的问题

1. 391 装机后新增的 `帧Enter/帧脚本/帧Exit` 标签没出现在日志里 —— 原因不是没编译进去
   （`grep -ac 帧Enter libsxdffle.so` = 1），而是 `embed.rs` 里 `*b >= 8MB` 的打印阈值把它们滤掉了。
2. 392 已修：阈值 8MB → 1MB，并新增 `帧Preload`(24) / `帧回调`(25) 两个标签，
   用来定位 233MB `引擎帧` 到底落在 preload 还是 post_frame_callbacks。

## 392 产物

- `SXDffle-v0.261392-dev-phasetags2-arm64-v8a.apk`
- versionName 0.261392-dev / versionCode 2613922
- SHA256 `E525B34AB987CE3D3C35C800B6C76F06DFA5DD2EC54A9F0E9BB1069A86814358`
- 门禁：gc-arena 29/29、host-tests 4/4、Android 构建 EXIT=0

## 阻塞点（需要用户动作）

1. PC 在 192.168.7.x（以太网，WLAN 未连接），手机热点在 192.168.43.x → 无法 adb 连接。
   解决：电脑连手机热点，或插 USB。
2. 复核 Flash 参考值需要一个能跑 CefFlashBrowser 并进到主城的场景（本轮在磁盘上没找到它的安装路径，
   桌面只有快捷方式）。

## 下一步（设备恢复后）

1. 装 392 → 进主城 → 读 `大块归属(≥64K)`，看 233MB 落在 `帧Preload` / `帧回调` / 其它哪一段
2. 按结果决定：preload 常驻对象（查 SWF 构造路径）还是每帧回调堆积（查 post_frame_callbacks 来源）
3. 同时用同一场景重测 Flash 插件进程，校准 600~900MB 这个参照

## 2026-11-16 夜（v261412 → v261425）

### 已落地的有效改动

| 版本 | 改动 | 实测收益 |
| --- | --- | --- |
| 261407 | 纹理流 vs kgsl 对齐日志 | 发现 churn 是存活量 15 倍、kgsl 跟随「累计建」 |
| 261410 | 只保留冷淘汰（关掉预算/kgsl 热淘汰） | 减少热纹理反复重建 |
| 261411 | 池化纹理淘汰时显式 `Texture::destroy()` | 战后 kgsl 从卡 1.3~1.5GB → 545MB |
| 261412 | ≥256KB 大块走 mmap/munmap | 空闲 mimalloc rss 1070→706MB，可即时归还 |
| 261420 | SWF 下载 send+bytes 整体重试 | 修复战报大文件 body 中断导致的特效缺失 |
| 261421 | raw 文件页 3 秒回收（原 150 秒） | 战斗期文件页 541~621MB → 164MB，峰值 −553MB |
| 261424 | hover 刷新节流 100ms | mouse 9.36→1.44ms/帧，update 8.3→1.5ms |

### 已证否的方向

- scudo（系统分配器）：峰值 4.79GB，比 mimalloc 高 400~500MB
- jemalloc：Windows+NDK 交叉编译 configure 找不到 grep，无法构建
- 纹理淘汰全关：账本膨胀到 2.6GB，峰值 4.94GB
- 64KB mmap 阈值：废弃页只降 18MB，帧 p50 20→24ms

### 当前基线（425）

- 主城 idle：RSS 1,446MB（匿名 1,304 + 文件 198）
- 战斗峰值：4,164MB（kgsl 1,450 + rw-p 1,170 + mimalloc 983 + 文件 164）
- 战斗帧率：14fps，瓶颈是 AS3 定时器回调 22.5ms/帧 + 脚本 26.5ms/帧
- 主城帧率：24fps（SWF 自身帧率），帧分解 43.7ms = tick 17.8 + render 13.8 + 睡眠 10.3

### 待做

1. render 建命令 9.3ms/帧 → 合批/静态缓存
2. AS3 解释器性能（与 Flash JIT 的本质差距，短期无解）
3. CPU 光栅 fork：M0 已完成（tools/cpu-bench），30fps 预算下可行

## 2026-11-17 凌晨（CPU fork M1 起步）

- 新增 `ruffle-mod/render/cpu`（vello_cpu），sxdffle 以 `--features cpu_renderer` 切换
- 呈现：`ANativeWindow_lock` + 强制 `WINDOW_FORMAT_RGBA_8888`（fmt=4 是 RGB_888，按 4 字节写会 SIGSEGV）
- 真机首帧成功；`纹理流 累计建 0 张 · kgsl 0MB` —— GPU 路径彻底移除
- Shape：`ShapeTessellator` 三角化 + 按颜色合并 BezPath 填充；`DrawType::Bitmap` 已在注册时解析成 CPU 像素
- 当前画面上：位图正确、部分形状（进度条）出现；**文字仍缺**（下一步查 glyph 绘制路径）
- 未做：遮罩（PushMask/ActivateMask）、滤镜、GPU 专用日志的 cfg 清理
- 版本：`v261432-cpu-firstframe`、0.261434-cpu-dev
