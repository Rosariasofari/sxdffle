# CPU 光栅化渲染器（fork 备选）可行性方案

> 记录时间：2026-11-16 · 对应版本 v0.261419 · 状态：**方案设计，未动工**

## 1. 动机（全部来自真机实测）

| 事实 | 数据 | 出处 |
| --- | --- | --- |
| Flash 走 CPU 光栅化 | CefFlashBrowser 插件进程 572MB、整机 1,058MB | FrameScope 实测 |
| 我们的 GPU 峰值占用 | `/dev/kgsl-3d0` 峰值 1,424~2,018MB | 407/409/411/412 战斗日志 |
| GPU 账本只占其中一小部分 | 峰值时位图+静态账本 328~376MB | 同上 |
| 驱动存在滞留 | kgsl 跟随「累计建」而非「存活」；`Texture::destroy()` 后战后可回落到 545MB | 407 vs 411 |
| 峰值构成 | mimalloc ~1.2-1.8GB + kgsl ~1.4-1.8GB + raw SWF 缓存 0.5-0.6GB | 412 战斗 RSS 4.26GB |

结论：**峰值里约 1.4~1.8GB 是 GPU 路径带来的**，而 Flash 用 CPU 光栅化没有这块。

## 2. 现状架构

- 渲染入口：`ruffle_render::backend::RenderBackend`（trait）
- 唯一原生实现：`ruffle-mod/render/wgpu`（wgpu 30 / Vulkan on Android）
- 绘制命令：`CommandList`（DrawShape / DrawBitmap / DrawRect / PushBlend / PushMask / Filters）
- 纹理来源：SWF 位图解码在 CPU（`ruffle_render::bitmap`），上传到 GPU 后由 wgpu 管理

## 3. 方案对比

### 方案 A（推荐先做）：vello_cpu + ANativeWindow CPU 缓冲

- 光栅器直接使用 `vello_cpu`（已在本地 cargo 缓存，0.1.0，支持路径填充、渐变、抗锯齿、混合）
- 输出到一块 RGBA8888 的 CPU 缓冲（1600x900 = 5.76MB/帧）
- 通过 `ANativeWindow_lock` 直接拷到 Surface（等价于 Flash 的 CPU 呈现路径）
- 纹理不再上传 GPU：位图解码结果直接留在 CPU 内存，绘制时采样

预计收益：
- kgsl 峰值 → 接近 0
- 纹理账本（位图/静态图）不再有 GPU 副本，省掉约 300~500MB 峰值
- 峰值预期从 4.26GB 降到 **2.3~2.8GB**（正好落在目标区间）

风险：
- 1600x900 @60fps 的 CPU 光栅预算极紧：单帧只有 16.6ms，且引擎逻辑已占 8~10ms
  → 必须多线程分块（按 y 切成 4~8 条带并行），Mali/CPU 4 大核可用
- 滤镜（模糊/发光/投影）在 CPU 上代价高，需要降级或缓存
- 文本渲染需要字形缓存（vello_cpu 有 glyphon 支持）

### 方案 B：自研软件光栅器

- 自己实现填充、AA、混合、渐变、遮罩
- 工作量数倍于方案 A，且效果（AA 质量）难对齐 Flash
- 只有在 vello_cpu 性能不达标时才有意义

## 4. 里程碑

| 阶段 | 内容 | 验收 |
| --- | --- | --- |
| M0 | 可行性原型：把 CommandList 里 DrawRect/DrawShape/DrawBitmap 画到 CPU 缓冲，静态画面 + 单帧耗时统计 | 1600x900 一帧 ≤8ms（4 线程） |
| M1 | 接入 ANativeWindow 呈现，主城跑通 60fps | 主城 p50 ≤20ms、kgsl <100MB |
| M2 | 遮罩/混合模式/渐变 | 主城与 wgpu 版逐帧对比差异 <2% |
| M3 | 滤镜与文本（字形缓存） | 战斗画面可用 |
| M4 | 战斗峰值与稳定度 | 峰值 ≤2.8GB、无崩溃 |

## 5. 工作量与风险

- 预估：M0 约 3~5 天，M1~M3 约 3~4 周（单人），M4 1 周
- 最大风险是 **CPU 性能**：若 M0 单帧超 8ms，需要在 M1 就上多线程分块，或降低到 30fps 可接受？——**不行**，目标要求对齐 Flash 60fps
- 建议：fork 独立分支 `feature/cpu-renderer`，M0 通过后再决定是否合并

## 6. 与当前主线的取舍

- 主线（wgpu）：常态 1,390~1,444MB、峰值 4.26GB、帧 p50 20ms
- CPU 版预期：常态可能 900MB~1.2GB、峰值 2.3~2.8GB、帧率取决于 M0 结果
- 两者可共存：用 feature/构建变体切换，用户可选

## 7. 下一步（若开工）

1. 建分支 `feature/cpu-renderer`
2. 写最小 `CpuRenderBackend`，先只支持 DrawRect（清屏 + 色块）
3. 在渲染线程测 1600x900 全屏填充耗时（单线程 / 4 线程分块）
4. 用真机数据决定是否继续 M1
