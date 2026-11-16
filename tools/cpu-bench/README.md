# CPU 光栅化基准（M0 可行性）

用 `vello_cpu` 在真机上测 1600x900 的软件光栅开销，判断 CPU 渲染 fork 是否可行。

## 真机结果（小米设备 8 核，vello_cpu 0.1 multithreading）

```
clear 全屏                     avg   3.48ms  p50   3.24ms  p95  12.14ms
400 个 AA 圆                   avg   6.49ms  p50   5.92ms  p95  13.37ms
400 个圆角矩形(带缩放)               avg   6.24ms  p50   6.06ms  p95  10.62ms
200 个图层(60% 不透明)             avg  16.92ms  p50  16.29ms  p95  22.00ms
100 个全屏渐变块                 avg  10.24ms  p50   9.95ms  p95  21.79ms
```

## 判读

- 单帧预算 16.6ms，引擎逻辑已占 8~10ms → 光栅必须 ≤6~8ms
- 普通图元（圆/圆角矩形）p50 约 6ms，**刚好在上限**
- **图层（opacity/blend）是杀手**：200 个图层 p50 16.3ms，已超预算
- 全屏填充 3.2ms 说明带宽受限：1600x900 RGBA = 5.76MB/帧

## 构建与运行

```bash
# 交叉编译（Windows + NDK）
./build.sh
# 推送到设备并运行
adb push target/aarch64-linux-android/release/cpu-bench /data/local/tmp/
adb shell chmod 755 /data/local/tmp/cpu-bench
adb shell /data/local/tmp/cpu-bench
```