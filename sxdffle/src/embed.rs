//! SXDffle 嵌入式 Flash 宿主（实验性分支 `experiment/embedded-loader`）
//!
//! # 为什么需要这一层
//!
//! 上游 `ruffle-android` 的宿主是 `GameActivity`：它独占一个 Android Activity、
//! 独占整个窗口，Flash 画面必然铺满全屏。要让 Flash **原位嵌在网页里**，
//! 就必须绕开 Activity 的窗口管理，自己接管渲染目标。
//!
//! 本模块因此**完全不复用** `run()` 里的 android-activity 事件循环，改为：
//!
//! ```text
//! Kotlin (SurfaceView)                  Rust (本模块)
//!   │                                     │
//!   ├─ surfaceCreated ──JNI──────────────► nativeEmbedStart
//!   │   传 Surface + 宽高 + SWF 参数       │  ① ANativeWindow_fromSurface 取窗口
//!   │                                     │  ② spawn 渲染线程, 立即返回 handle
//!   │                                     │  ③ 线程内建 wgpu Surface + Player
//!   │                                     │  ④ tick/render 自循环
//!   │                                     │
//!   ├─ onTouch ────────JNI──────────────► nativeEmbedTouch  → mpsc
//!   ├─ onSizeChanged ──JNI──────────────► nativeEmbedResize → recreate surface
//!   └─ surfaceDestroyed JNI─────────────► nativeEmbedStop   → 退出循环 + release
//! ```
//!
//! # 引擎无损
//!
//! 引擎侧（`ruffle_core` / `ruffle_render_wgpu` / navigator / 字体 / 音频）**一行未改**，
//! 仍走本地 path 依赖的同一份 Ruffle 源码。差别只在于「谁把 ANativeWindow 递给 wgpu、
//! 谁驱动 tick」。因此渲染能力、AS1/AS2/AS3 支持度、TCP socket 行为与全屏版完全一致。
//!
//! # 与全屏版的关键差异
//!
//! | | 全屏版 `run()` | 本模块 |
//! |---|---|---|
//! | 窗口来源 | `AndroidApp::native_window()` | Kotlin 传入的 `Surface` |
//! | 事件循环 | android-activity `PollEvent` | 自建 mpsc + `recv_timeout` |
//! | 输入 | `InputEvent::MotionEvent` | JNI 直传屏幕坐标 |
//! | 缩放 | 无 | `scale_factor × zoom` |
//! | 旋转 | 无 | Kotlin 侧 View 旋转 + 尺寸互换 |

use std::any::Any;

/// SXDffle 0.261185：**渲染耗时的累计微秒**。
///
/// `p.render()` 已有 Instant 计时，但只在「tick+render > 30ms」时打长帧日志，
/// 稳态帧完全看不到。而稳态帧恰恰是 56ms/18fps 的主体。
static RENDER_US_TOTAL: AtomicU64 = AtomicU64::new(0);

/// 0.261360：**帧时间直方图**（每 4ms 一档，最多 1.02s）。
///
/// 356 日志只有「长帧 >120ms」的记录，看不到 p50/p95/p99 ——
/// 而没有分位数就无法判断「是否几乎 60fps」这个目标。
/// 每帧只做一次原子自增，代价可忽略。
static FRAME_HIST: [AtomicU64; 256] = [const { AtomicU64::new(0) }; 256];

/// 0.261368：最近一次采样的 GPU 实测（/dev/kgsl-3d0，MB）。
///
/// 365 证明我们的账本（407MB）与 kgsl（1477MB）差一个数量级，
/// 所以淘汰策略不能再只看账本，必须用内核实测当信号。
static LAST_KGSL_MB: AtomicU64 = AtomicU64::new(0);

/// SXDffle 0.261186：**tick 的累计耗时与轮数**。
///
/// 主循环是 `try_recv` + 立即 tick（没有 sleep），而 `Player::tick()` 只对
/// `run_frame` 做 dt 门控，`update` 部分每轮都跑。所以一帧里可能 tick 了 6 轮，
/// 只有 1 轮真正推进时间轴 —— 其余 5 轮的固定开销就是那 29ms 缺口的嫌疑。
///
/// 三个数一起看才能定位：
///   tick 每帧 Xms  → 与帧阶段（run_frame）比，差值就是 update 的重复开销
///   轮数 N         → 每帧跑了几轮 tick
///   每轮 Yms       → 单轮固定开销
static TICK_US_TOTAL: AtomicU64 = AtomicU64::new(0);
static TICK_ROUNDS: AtomicU64 = AtomicU64::new(0);

/// SXDffle 0.261187：**帧分解** —— 每轮循环的时间去哪了。
///
/// 186 测出 `53ms = tick 23 + render 12 + 18ms 未知`。那 18ms 有两种可能，
/// 含义完全相反：
///
///   正常调度：`recv_timeout` 在等下一帧，时间是「让出去」的，不优化
///   隐藏工作：消息处理 / 采样 / GC 泵 / 锁等待，是「真实占用」，要优化
///
/// 只测总时间分不出来。所以把一轮拆成四段：
///
///   工作段 = tick + render + 其他（消息、采样、泵、锁）
///   睡眠段 = recv_timeout 实际等了多久
///   四段相加 = 帧间隔
///
/// 「其他」用减法得到：本轮工作耗时 − 本轮 tick − 本轮 render。
/// 这样不改任何逻辑，只在循环首尾各取一次快照。
static WORK_US_TOTAL: AtomicU64 = AtomicU64::new(0);
/// 0.261201：最近一个采样窗口的「每帧工作毫秒 × 10」（不含睡眠）。
///
/// 用途只有一个：给自动完整 GC 当「现在是轻场景吗」的判据。
/// 0.261200 只用 RSS 当判据，结果在仙界/战报加载期（帧 50~90ms、RSS 自然涨到 2.9GB）
/// 连跑四次，一次没释放出来，还把卡顿塞在最不该卡的时刻。
/// 轻场景（主城 59fps）每帧工作 ~16ms，战报 50~90ms，一眼分得开。
static LAST_WORK_MS_X10: AtomicU64 = AtomicU64::new(0);
static OTHER_US_TOTAL: AtomicU64 = AtomicU64::new(0);
static SLEEP_US_TOTAL: AtomicU64 = AtomicU64::new(0);

/// 每轮 `recv_timeout` **请求**的睡眠时长之和。
///
/// 和 `SLEEP_US_TOTAL` 对比能分出两种完全不同的情况：
///   请求 ≈ 实际 ≈ 15ms  → 正常让出 CPU，等下一帧
///   请求 ≈ 0、实际 ≈ 0   → `time_til_next_frame()` 返回 0（时间轴欠账），连续 tick
static TIMEOUT_US_TOTAL: AtomicU64 = AtomicU64::new(0);
use std::ffi::c_void;
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use ruffle_common::duration::FloatDuration;
use ruffle_core::backend::navigator::{OwnedFuture, SocketMode};
use ruffle_core::config::Letterbox;
use ruffle_core::context::UpdateContext;
use ruffle_core::external::{ExternalInterfaceProvider, Value as ExternalValue};
use ruffle_core::events::{MouseButton, MouseWheelDelta, PlayerEvent};
use ruffle_core::font::DefaultFont;
use ruffle_core::{Player, PlayerBuilder, ViewportDimensions};
use ruffle_frontend_utils::backends::navigator::{ExternalNavigatorBackend, FutureSpawner};
use ruffle_frontend_utils::backends::storage::DiskStorageBackend;
use ruffle_frontend_utils::content::{ContentDescriptor, PlayingContent};
use ruffle_render_wgpu::backend::WgpuRenderBackend;
use ruffle_render_wgpu::target::SwapChainTarget;
use url::Url;
use wgpu::rwh::{AndroidDisplayHandle, AndroidNdkWindowHandle, RawDisplayHandle, RawWindowHandle};

use crate::audio::AAudioAudioBackend;
use crate::navigator::AndroidNavigatorInterface;
use crate::trace::FileLogBackend;
use crate::ui::AndroidUiBackend;
use crate::{PlayerId, PlayerRunnable};

// ---------------------------------------------------------------------------
// 状态码（Kotlin 侧轮询，用于把「黑屏」和「初始化失败」区分开）
// ---------------------------------------------------------------------------

pub const STATUS_INIT: i32 = 0;
pub const STATUS_RUNNING: i32 = 1;
pub const STATUS_FAILED: i32 = 2;
pub const STATUS_STOPPED: i32 = 3;

// ---------------------------------------------------------------------------
// ANativeWindow 裸绑定
// ---------------------------------------------------------------------------
//
// 不用 `ndk::native_window::NativeWindow`，因为它依赖 jni-sys 0.3，
// 而本项目用的是 jni 0.22（jni-sys 0.4）—— 两个 `JNIEnv` 类型不兼容。
// 这里直接声明需要的三个 C 函数，用 `*mut c_void` 传 env，规避版本错配。

extern "C" {
    fn ANativeWindow_fromSurface(env: *mut c_void, surface: *mut c_void) -> *mut c_void;
    fn ANativeWindow_release(window: *mut c_void);
    fn ANativeWindow_getWidth(window: *mut c_void) -> i32;
    fn ANativeWindow_getHeight(window: *mut c_void) -> i32;
    /// 0.261232：**把窗口缓冲改成源分辨率**。
    ///
    /// 231 的渲染分段：`record 1.1 · submit 3.6 · present 3.0 = 7.8ms`。
    /// 其中 submit + present 6.6ms 是**按像素计费**的：我们现在按 1600×900（144 万像素）
    /// 提交，而 SWF 原生只有 1250×650（81 万像素）。
    /// 改成 1156×650（按源缩放 s=0.722）后填充量少 48%，且几何 UV 已归一化，
    /// 画面只是等比缩小到窗口 —— 这正是 09 号文档 A 方案的落地。
    /// CPU 渲染 fork：直接把 RGB 缓冲写进窗口。
    fn ANativeWindow_lock(
        window: *mut c_void,
        buffer: *mut ANativeWindowBuffer,
        dirty: *mut core::ffi::c_void,
    ) -> i32;
    fn ANativeWindow_unlockAndPost(window: *mut c_void) -> i32;
    fn ANativeWindow_setBuffersGeometry(
        window: *mut c_void,
        width: i32,
        height: i32,
        format: i32,
    ) -> i32;
}

/// `ANativeWindow_lock` 用的缓冲描述（与 NDK `ANativeWindow_Buffer` 同布局）。
#[repr(C)]
pub struct ANativeWindowBuffer {
    pub width: i32,
    pub height: i32,
    pub stride: i32,
    pub format: i32,
    pub bits: *mut core::ffi::c_void,
    pub reserved: [u32; 6],
}

/// 对 `ANativeWindow*` 的 RAII 包装。
///
/// `ANativeWindow_fromSurface` 会把引用计数 +1，必须配对 `ANativeWindow_release`，
/// 否则每次打开游戏都会泄漏一块图形缓冲（表现为反复进出后 OOM）。
/// 0.261240：战后 10 秒平滑回收窗口的状态。
///
/// `START_SECS` = 战报结束那一刻（用于判据）；`DEADLINE_MS` = 窗口结束时刻。
static RECLAIM_START_SECS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static RECLAIM_DEADLINE_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static RECLAIM_LAST_TICK_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static RECLAIM_LIBS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static RECLAIM_RSS0: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static RECLAIM_GCS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static RECLAIM_UNLOAD0: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
/// 0.261242：摘库是否被「角色缺失」自动刹车。
static PURGE_PAUSED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 每帧调用一次：维护「战报结束 → 10 秒内回收完」这条时间线。
/// 返回 `(本轮摘掉的库数, 本轮 GC 收回的对象数)`。
fn reclaim_window_tick(p: &mut ruffle_core::Player) -> Option<(usize, usize)> {
    let t = now_ms();
    let deadline = RECLAIM_DEADLINE_MS.load(Ordering::Relaxed);

    // 1) 没在窗口里：每 1 秒看一眼「已 unload 的库」涨了多少，涨得多说明一场打完了。
    if deadline == 0 {
        static LAST_CHECK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let last = LAST_CHECK.load(Ordering::Relaxed);
        if t.saturating_sub(last) < 1000 {
            return None;
        }
        LAST_CHECK.store(t, Ordering::Relaxed);
        let n = p.unloaded_movie_count_now();
        let prev = RECLAIM_UNLOAD0.swap(n, Ordering::Relaxed);
        // 战报结束：这一秒里新增 ≥30 部 unload，且 RSS 还高。
        if n > prev && n - prev >= 30 && anon_mb_cached() > 1500 {
            RECLAIM_START_SECS.store(
                ruffle_core::tag_utils::SwfMovieData::now_secs().max(1),
                Ordering::Relaxed,
            );
            RECLAIM_DEADLINE_MS.store(t + 10_000, Ordering::Relaxed);
            RECLAIM_LAST_TICK_MS.store(0, Ordering::Relaxed);
            RECLAIM_LIBS.store(0, Ordering::Relaxed);
            RECLAIM_GCS.store(0, Ordering::Relaxed);
            RECLAIM_RSS0.store(rss_mb(), Ordering::Relaxed);
            log::info!(
                "SXDffle embed: **战后回收窗口开始** RSS {}MB · 已 unload {} 部 · 目标 10 秒",
                rss_mb(), n
            );
        }
        return None;
    }

    // 2) 窗口内：每 200ms 摘一批；第 3/7 秒补整堆 GC。
    let last_tick = RECLAIM_LAST_TICK_MS.load(Ordering::Relaxed);
    if t.saturating_sub(last_tick) >= 200 {
        RECLAIM_LAST_TICK_MS.store(t, Ordering::Relaxed);
        let marker = RECLAIM_START_SECS.load(Ordering::Relaxed);
        let (n, _b) = if PURGE_PAUSED.load(Ordering::Relaxed) {
            (0, 0)
        } else {
            p.purge_untouched_since(marker, 25)
        };
        RECLAIM_LIBS.fetch_add(n, Ordering::Relaxed);

        let elapsed = 10_000u64.saturating_sub(deadline.saturating_sub(t));
        let mut freed = 0usize;
        // 第 3 秒和第 7 秒各补一次整堆（回收被摘库后变成垃圾的对象）。
        let want_gc = (elapsed >= 3000 && RECLAIM_GCS.load(Ordering::Relaxed) == 0)
            || (elapsed >= 7000 && RECLAIM_GCS.load(Ordering::Relaxed) == 1);
        if want_gc {
            let (b, a) = p.force_full_gc();
            freed = b.saturating_sub(a);
            RECLAIM_GCS.fetch_add(1, Ordering::Relaxed);
        }

        // 窗口结束：归还内存并总结。
        if t >= deadline {
            trim_memory("战后10秒回收");
            let rss0 = RECLAIM_RSS0.load(Ordering::Relaxed);
            let rss1 = rss_mb();
            log::info!(
                "SXDffle embed: **战后 10 秒回收完成** 摘库 {} 部 · 整堆 {} 次 · RSS {}MB → {}MB（回来 {}MB）",
                RECLAIM_LIBS.load(Ordering::Relaxed),
                RECLAIM_GCS.load(Ordering::Relaxed),
                rss0, rss1,
                rss0.saturating_sub(rss1)
            );
            RECLAIM_DEADLINE_MS.store(0, Ordering::Relaxed);
        }
        return Some((n, freed));
    }
    None
}

/// 当前进程 RSS（MB）。`/proc/self/statm` 第二列是常驻页数（页 4KB）。
/// 0.261410：**区分「热淘汰」与「冷淘汰」**。
///
/// 409（全部淘汰关闭）战斗实测：RSS 冲到 4,861MB 仍在涨，GPU 账本 位图 1,425MB + 静态 1,212MB
/// = 2.6GB —— 完全不淘汰会让「活纹理」无限膨胀，比 churn 更糟。
///
/// 而 407（全部淘汰开启）的 churn 是存活量的 15 倍：累计建 2,960MB、删 2,767MB、活 193MB，
/// kgsl 跟着累计建走（1.3~1.6GB）。
///
/// 结论：**按「最近有没有被画」淘汰热纹理（预算/kgsl 两条）才是 churn 元凶**；
/// 按「整部电影冷了 / 从没画过」淘汰冷纹理不会立刻被重建，应该保留。
///
/// 这个开关先关掉两条热淘汰做 A/B。
const TEX_EVICT_HOT: bool = false;

/// 0.261408：现读 `/proc/self/maps` 里 `/dev/kgsl-3d0` 的映射总字节（MB）。
///
/// 与 `LAST_KGSL_MB` 的区别：后者每 150 秒才更新一次，做「poll 前后」对比必须现读。
fn kgsl_mb_now() -> u64 {
    let Ok(maps) = std::fs::read_to_string("/proc/self/maps") else {
        return 0;
    };
    let mut bytes = 0u64;
    for line in maps.lines() {
        if !line.contains("/dev/kgsl-3d0") {
            continue;
        }
        let Some(range) = line.split_whitespace().next() else {
            continue;
        };
        let Some((a, b)) = range.split_once('-') else {
            continue;
        };
        if let (Ok(s), Ok(e)) = (usize::from_str_radix(a, 16), usize::from_str_radix(b, 16)) {
            bytes += (e.saturating_sub(s)) as u64;
        }
    }
    bytes / (1024 * 1024)
}

fn rss_mb() -> u64 {
    if let Ok(s) = std::fs::read_to_string("/proc/self/statm") {
        if let Some(pages) = s.split_whitespace().nth(1) {
            if let Ok(p) = pages.parse::<u64>() {
                return p * 4 / 1024;
            }
        }
    }
    0
}

/// 0.261245：**把 RSS 拆成「匿名（真占用）」和「文件（可丢弃）」**。
///
/// 起因：任务管理器里雷电只占 835MB 工作集，而我们报 1438MB。查下来是三个口径
/// （工作集 / 提交 / RSS）不同，不是谁错了。但它暴露了一个真问题：
/// 我们的 RSS 里含**SWF 窗口的 mmap 文件页**，内核可以随时丢弃、需要时重读，
/// 这部分不该算作内存压力。
///
/// 取法：
///   1. `/proc/self/smaps_rollup`（内核 ≥4.14）直接给 RssAnon/RssFile；
///   2. 老内核没有这个文件，就自己扫 `/proc/self/smaps`：
///      映射头 `addr perms offset dev inode [path]`，**没有 path 的就是匿名页**。
///      1.6GB 进程大约 5~20ms，只在 15 秒采样时调用，可以接受。
/// 返回 `(匿名 MB, 文件 MB)`；取不到就返回 `None`。
fn rss_anon_file_mb() -> Option<(u64, u64)> {
    // 0.261384：**改用逐映射分类**。
    //
    // 383 实测：idle 日志写「匿名 137MB · 文件 1,521MB」，
    // 而同一时刻的 `内存映射 TOP` 显示 `[anon:mimalloc]=1,102MB` —— 两者矛盾。
    // 原因：`smaps_rollup` 的 `RssAnon` **不含** MAP_SHARED|MAP_ANONYMOUS 的段
    // （那部分在 RssShmem 里），而 mimalloc 的 arena 正是这种映射。
    // 于是 1.1GB 被错记成「文件页（可丢弃）」，把优化方向带偏了一整轮。
    //
    // 现在按映射逐个判：
    //   · 真磁盘文件（以 '/' 开头，且不是 /dev/ 与 /memfd:）→ 文件页
    //   · 其余（空名、[anon:...]、[heap]、/dev/kgsl-3d0、/memfd:）→ 匿名/不可丢弃
    let text = std::fs::read_to_string("/proc/self/smaps").ok()?;
    let mut anon_kb = 0u64;
    let mut file_kb = 0u64;
    let mut cur_is_file = false;
    for line in text.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let is_header = fields.len() >= 3 && {
            let range = fields[0];
            let perms = fields[1];
            range.contains('-')
                && range.split('-').next().map(|a| a.len() >= 8 && a.chars().all(|c| c.is_ascii_hexdigit())).unwrap_or(false)
                && perms.len() == 4
                && perms.chars().all(|c| "rwxps-".contains(c))
        };
        if is_header {
            let path = fields.get(5).copied().unwrap_or("");
            cur_is_file = path.starts_with('/') && !path.starts_with("/dev/") && !path.starts_with("/memfd:");
        } else if let Some(rest) = line.strip_prefix("Rss:") {
            let kb: u64 = rest.split_whitespace().next().and_then(|v| v.parse().ok()).unwrap_or(0);
            if cur_is_file { file_kb += kb } else { anon_kb += kb }
        }
    }
    if anon_kb == 0 && file_kb == 0 { return None; }
    return Some((anon_kb / 1024, file_kb / 1024));

    #[allow(unreachable_code)]
    if let Ok(s) = std::fs::read_to_string("/proc/self/smaps_rollup") {
        let mut anon = None;
        let mut file = None;
        for line in s.lines() {
            let (k, v) = match line.split_once(':') {
                Some(x) => x,
                None => continue,
            };
            let kb = v.trim().split_whitespace().next()?.parse::<u64>().ok()?;
            match k {
                "RssAnon" => anon = Some(kb),
                "RssFile" => file = Some(kb),
                _ => {}
            }
        }
        if let (Some(a), Some(f)) = (anon, file) {
            return Some((a / 1024, f / 1024));
        }
    }
    // 老内核：自己扫。
    let s = std::fs::read_to_string("/proc/self/smaps").ok()?;
    let mut anon_kb = 0u64;
    let mut file_kb = 0u64;
    let mut cur_is_file = false;
    for line in s.lines() {
        // 映射头：以十六进制地址开头，最后一列（若有）是路径。
        let is_header = line.as_bytes().first().is_some_and(|c| c.is_ascii_hexdigit())
            && line.contains("--");
        if is_header {
            let mut it = line.split_whitespace();
            let _addr = it.next();
            let _perms = it.next();
            let _off = it.next();
            let _dev = it.next();
            let _ino = it.next();
            // 0.261245：只有**真正的磁盘文件**才算 file-backed（可丢弃）。
            //
            // 与 `dumpsys meminfo` 对照后发现：`[anon:mimalloc]`（方括号伪映射）、
            // `/dev/kgsl-3d0`（GPU）、`/memfd:`（匿名共享）在 dumpsys 里都被算进
            // `Unknown Private Dirty` —— 也就是**不可丢弃**。
            // 一开始我只看「有没有路径列」，把这 1.1GB 全错判成「文件页」，
            // 真去优化就会南辕北辙。所以这里按前缀白名单判。
            cur_is_file = match it.next() {
                Some(p) => {
                    !p.starts_with('[')
                        && !p.starts_with("/dev/")
                        && !p.starts_with("/memfd:")
                        && !p.starts_with("/dmabuf")
                        && (p.starts_with('/') || p.contains(".swf"))
                }
                None => false,
            };
            continue;
        }
        if let Some(rest) = line.strip_prefix("Rss:") {
            if let Some(kb) = rest.split_whitespace().next().and_then(|x| x.parse::<u64>().ok()) {
                if cur_is_file {
                    file_kb += kb;
                } else {
                    anon_kb += kb;
                }
            }
        }
    }
    if anon_kb + file_kb > 0 {
        Some((anon_kb / 1024, file_kb / 1024))
    } else {
        None
    }
}

/// 0.261246：**带缓存的匿名 RSS**（供各种阈值判断用）。
///
/// `smaps` 全扫一次 5~20ms，不能每帧调用；但阈值判断需要「真占用」而不是
/// 「总 RSS（含可丢弃文件页）」。这里 2 秒缓存一次。
fn anon_mb_cached() -> u64 {
    use std::sync::Mutex;
    use std::sync::OnceLock;
    static CACHE: OnceLock<Mutex<(u64, u64)>> = OnceLock::new();
    let m = CACHE.get_or_init(|| Mutex::new((0, 0)));
    let now = now_ms();
    if let Ok(mut g) = m.lock() {
        if g.0 != 0 && now.saturating_sub(g.0) < 2000 {
            return g.1;
        }
        let a = rss_anon_file_mb().map(|(a, _)| a).unwrap_or_else(rss_mb);
        *g = (now, a);
        return a;
    }
    rss_mb()
}

extern "C" {
    /// 运行时查符号：`malloc_trim` 在老系统上不一定有，
    /// 直接 extern 会让整个 .so 加载失败，所以走 dlsym。
    fn dlsym(handle: *mut std::ffi::c_void, symbol: *const u8) -> *mut std::ffi::c_void;
}

/// 独立内存监控线程。
///
/// 关键：之前的采样全都挂在渲染循环上，而战报解析期间渲染完全停摆
/// （25 秒只渲染 64 帧），所以日志里从来没有战报期间的真实曲线——
/// 这正是我们反复误判峰值来源的原因。
/// 这个线程只读 `/proc/self/*`，不打锁、不碰引擎，脚本跑多久都能采样。
fn ensure_mem_monitor() {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let _ = std::thread::Builder::new()
            .name("sxdffle-mem".into())
            .spawn(|| {
                let mut last_mb = 0u64;
                let mut tick = 0u64;
                const TICK_MS: u64 = 500;
                loop {
                    std::thread::sleep(Duration::from_millis(TICK_MS));
                    let mb = rss_mb();

                    // ---- 慢帧看门狗 ----
                    //
                    // 0.261120 的致命帧：主线程卡 8 秒、分配 2000 万对象、
                    // RSS 2.2GB → 7.1GB 被杀。而所有采样都挂在渲染循环里，
                    // 那一刻全部停摆，日志里只剩两条「独立采样」。
                    // 这里从独立线程读「本帧跑了多久」，一超阈值就把现场摊开。
                    // preload 阶段单独一支（见下面），这里跳过，避免同一现场打两遍。
                    let sxd_in_preload = ruffle_core::sxd_watch::preload_tag() != 0;
                    if let Some(ms) = ruffle_core::sxd_watch::frame_elapsed_ms() {
                        if !sxd_in_preload && ms >= 1500 && tick % 2 == 0 {
                            let (alloc, freed, objs) = ruffle_core::heap_byte_stats_global();
                            let _ = (alloc, freed);
                            let stats = crate::alloc_bucket_stats();
                            let total: usize = stats.iter().map(|(b, _)| *b).sum();
                            let mut big = 0usize;
                            let mut big_n = 0usize;
                            let mut rest = 0usize;
                            let mut rest_n = 0usize;
                            for (i, (bytes, count)) in stats.iter().enumerate() {
                                if i >= 6 {
                                    big += *bytes;
                                    big_n += *count;
                                } else {
                                    rest += *bytes;
                                    rest_n += *count;
                                }
                            }
                            let (swf_n, _swf_c, swf_raw) = ruffle_core::swf_load_stats();
                            let (tags, _tag_total) = crate::alloc_tag_stats();
                            let mut tparts: Vec<String> = Vec::new();
                            for (i, b) in tags.iter().enumerate() {
                                let lb = crate::tag_bytes(i, *b);
                                if lb >= 32 * 1024 * 1024 {
                                    tparts.push(format!(
                                        "{} {}MB",
                                        crate::TAG_LABELS[i],
                                        lb / (1024 * 1024)
                                    ));
                                }
                            }
                            let mut msg = format!(
                                "SXDffle 慢帧 {}ms · RSS {}MB · 档位合计 {}MB（≥64K {}块/{}MB · <64K {}块/{}MB）· slab {}MB · GC {}万对象 · SWF {}部/{}MB",
                                ms,
                                mb,
                                total.saturating_sub(ruffle_core::Player::gc_slab_bytes())
                                    / (1024 * 1024),
                                big_n,
                                big / (1024 * 1024),
                                rest_n,
                                rest / (1024 * 1024),
                                ruffle_core::Player::gc_slab_bytes() / (1024 * 1024),
                                objs / 10000,
                                swf_n,
                                swf_raw / (1024 * 1024)
                            );
                            if !tparts.is_empty() {
                                msg.push_str(&format!(" · 归属 {}", tparts.join(" ")));
                            }
                            log::warn!("{msg}");

                            if let Some(snap) = ruffle_core::sxd_watch::peek_slow() {
                                let top: Vec<String> = snap
                                    .top_ops
                                    .iter()
                                    .map(|(n, c, us)| {
                                        format!("{}({}次/{}ms)", n, c, us / 1000)
                                    })
                                    .collect();
                                log::warn!(
                                    "SXDffle 慢帧现场 · 阶段 {} · 方法 {} · 指令 {} · 耗时TOP {}",
                                    snap.stage,
                                    snap.method,
                                    snap.opcode,
                                    top.join(" · ")
                                );
                                ruffle_core::sxd_watch::clear_slow();
                            }
                        }
                    }

                    // ---- preload 阶段归因（0.261135）----
                    //
                    // 这一支**故意不放在 frame_elapsed_ms 里面**，原因有两条：
                    // 1) preload 不进 AVM2 解释器，tick() 一次都打不到，peek_slow() 永远空；
                    // 2) 若主线程卡在加载器/网络、run_frame 压根没跑，frame_elapsed_ms()
                    //    返回 None，上面整段直接被跳过 —— RSS 照样能涨到 6.7GB，日志却一条没有。
                    //
                    // 而且要报的是**这一轮加载累计了多少毫秒**：ExecutionLimit 把 preload
                    // 切成 2000 ops / 16ms 一片，单次调用永远不慢，慢的是连续跑了几百片。
                    if let Some((tag, done, total_ms, depth)) =
                        ruffle_core::sxd_watch::peek_preload()
                    {
                        // SXDffle 0.261162：慢帧阈值改成旋钮。
                        let slow_ms = 800u32
                            .clamp(50, 5000) as u64;
                        if tick % 2 == 0 && total_ms >= slow_ms {
                            let (_, _, objs) = ruffle_core::heap_byte_stats_global();
                            let (swf_n, _swf_c, swf_raw) = ruffle_core::swf_load_stats();
                            // tag == 0 表示采样落在两次 preload 分片之间，
                            // 这时「正在解析哪个 tag」没有意义，别报成 End(0) 误导。
                            let tag_desc = if tag == 0 {
                                "间隙".to_string()
                            } else {
                                format!("{}({})", ruffle_core::sxd_watch::preload_tag_name(tag), tag)
                            };
                            log::warn!(
                                "SXDffle 慢帧 {}ms · 阶段=preload · tag={} · 本片已解析 {} 个 · 嵌套 {} · RSS {}MB · GC {}万对象 · SWF {}部/{}MB",
                                total_ms,
                                tag_desc,
                                done,
                                depth,
                                mb,
                                objs / 10000,
                                swf_n,
                                swf_raw / (1024 * 1024)
                            );
                        }
                    }

                    // SXDffle 0.261162：采样间隔与触发变化量都改成旋钮（500ms/tick）。
                    // 0.261322：固定 15 秒采样间隔（删旋钮）。
                    let mem_ticks = 30u64;
                    let mem_delta = 30u32
                        .clamp(1, 500) as u64;
                    if tick % mem_ticks == 0 && mb.abs_diff(last_mb) >= mem_delta {
                        // GC 堆字节是 atomic 累加，不需要 Player 锁 ——
                        // 战报解析期间渲染线程被占死时，这里依然读得到。
                        let (alloc, freed, objs) = ruffle_core::heap_byte_stats_global();
                        let live = alloc.saturating_sub(freed) / (1024 * 1024);
                        log::warn!(
                            "SXDffle mem: RSS {}MB · GC堆 {}MB / {} 个对象（独立采样）",
                            mb,
                            live,
                            objs
                        );
                        last_mb = mb;
                    }
                    // 每 20 秒（40 个 500ms）打一次映射排行：战报期间也能看到"谁在涨"
                    tick += 1;
                    // SXDffle 0.261161：间隔从写死的 40 tick 改成旋钮（500ms/tick）。
                    // 0.261322：固定 madvise 复检节奏（删 io.repurge 旋钮）。
                    // 0.261421：**每 3 秒回收一次 raw 文件页**（原来 150 秒）。
                    //
                    // 420 战斗日志：raw 映射峰值 541~621MB，全是读回后重新驻留的文件页。
                    // 这些页可丢弃（DONTNEED 后下次访问从闪存重读），实测重放 361 次共 48ms；
                    // 改成 3 秒一次、文件页 >120MB 触发，把战斗期文件页压在低位。
                    if tick % 6 == 0 {
                        let (_a, file_mb) = rss_anon_file_mb().unwrap_or((0, 0));
                        if file_mb > 120 {
                            let (rn, rb) = ruffle_common::swf_store::repurge_raw();
                            if rn > 0 {
                                log::info!(
                                    "SXDffle embed: raw 页回收 {} 份/{}MB（文件页 {}MB）",
                                    rn,
                                    rb / (1024 * 1024),
                                    file_mb
                                );
                            }
                        }
                    }
                    let repurge_ticks = 300u64;
                    if tick % repurge_ticks == 0 && mb > 800 {
                        // SXDffle 0.261153：落盘 raw 的页会在重放时被读回 RSS，
                        // 而 `persist_raw` 只在写入时丢过一次。0.261152 实测：
                        // 逐出收紧后重放 651 次，单个 swfraw 文件整份驻留 33MB，
                        // 把 purge 省下的 216MB 又吃了回去。
                        //
                        // 每 20 秒再丢一次；代价只有缺页（651 次重放共 155ms）。
                        let (rn, _rb) = ruffle_common::swf_store::repurge_raw();
                        let (f_n, f_b) = ruffle_common::swf_store::raw_file_stats();
                        let top_n = 8usize
                            .clamp(3, 20) as usize;
                        let top = mem_top_mappings(top_n);
                        // 0.261368：把内核实测的 GPU 占用存下来，淘汰策略用它当信号。
                        if let Some((_, k)) = top.iter().find(|(n, _)| n.contains("kgsl")) {
                            LAST_KGSL_MB.store(*k, Ordering::Relaxed);
                        }
                        let line: Vec<String> = top
                            .iter()
                            .map(|(name, m)| format!("{}={}MB", name, m))
                            .collect();
                        log::warn!(
                            "SXDffle mem: RSS {}MB · raw 落盘 {} 份/{}MB映射（本轮再丢 {} 份）· GPU 账本 位图 {}MB / 静态 {}MB / 网格 {}MB · 纹理累计删除 {} 张 · 纹理池 命中{} 归还{} / {}MB · 辅助 GPU 离屏建{}MB/{}张 · 映射 TOP {}",
                            mb,
                            f_n,
                            f_b / (1024 * 1024),
                            rn,
                            {
                                // 0.261367：**三个 GPU 计数器与 kgsl 差一个数量级**（365：92 / 407 / 1477MB），
                                // 先把它们并排打出来，下一份日志才能判断 1GB 缺口在哪一类。
                                let (gpu_bm, _gpu_n) = ruffle_render_wgpu::texture_gpu_stats();
                                gpu_bm / (1024 * 1024)
                            },
                            {
                                let (_n, bytes, _saved) =
                                    ruffle_core::bitmap::bitmap_data::art_texture_stats();
                                bytes / (1024 * 1024)
                            },
                            {
                                let (mb_bytes, _n) = ruffle_render_wgpu::mesh_gpu_stats();
                                mb_bytes / (1024 * 1024)
                            },
                            // 0.261369：纹理累计建/删（判断 kgsl 高是不是驱动滞留）。
                            {
                                let (_an, _ab, fn_, _fb) = ruffle_render_wgpu::texture_churn_stats();
                                fn_
                            },
                            // 0.261372：复用池 命中 / 归还 / 占用MB。
                            {
                                let (hits, _returns, _bytes) =
                                    ruffle_render_wgpu::bitmap_pool_stats();
                                hits
                            },
                            {
                                let (_hits, returns, _bytes) =
                                    ruffle_render_wgpu::bitmap_pool_stats();
                                returns
                            },
                            {
                                let (_hits, _returns, bytes) =
                                    ruffle_render_wgpu::bitmap_pool_stats();
                                bytes / (1024 * 1024)
                            },
                            // 0.261378：位图之外的 GPU 创建量（判断那 1GB 缺口是持有还是 churn）。
                            {
                                let (bytes, _n, _bb, _bn) =
                                    ruffle_render_wgpu::gpu_aux_alloc_stats();
                                bytes / (1024 * 1024)
                            },
                            {
                                let (_b, n, _bb, _bn) = ruffle_render_wgpu::gpu_aux_alloc_stats();
                                n
                            },
                            line.join(" · ")
                        );
                        // 0.261382：离屏纹理尺寸 TOP5（判断 12GB churn 是「尺寸各异」还是「同尺寸反复建」）。
                        {
                            let (distinct, top) = ruffle_render_wgpu::offscreen_size_hist();
                            if !top.is_empty() {
                                let list = top
                                    .iter()
                                    .map(|(w, h, n, mb)| format!("{w}x{h}×{n}张/{mb}MB"))
                                    .collect::<Vec<_>>()
                                    .join(" · ");
                                log::info!(
                                    "SXDffle embed: 离屏尺寸 去重{distinct} 种 · TOP5 {list}"
                                );
                            }
                        }
                    }
                }
            });
    });
}

/// 按映射名聚合 `/proc/self/smaps` 的 Rss，返回占用最大的前 N 项（MB）。
///
/// 这是定位"1.8GB 到底是谁"最直接的证据：
/// 能区分 dalvik 堆、gralloc/kgsl 图形缓冲、匿名 malloc 堆、
/// 以及各个 .so 的文件映射。
/// 0.261472: 按「单个映射段」列出最大的匿名 rw-p 段。
/// mem_top_mappings 会把这些段统一聚合成 "[anon rw-p]=553MB"，看不出是谁；
/// 这里保留每个段的地址与大小，配合 /proc/self/maps 的 [anon:xxx] 名字定位。
fn mem_top_segments(n: usize) -> Vec<(String, u64)> {
    let text = match std::fs::read_to_string("/proc/self/smaps") {
        Ok(t) => t,
        Err(_) => return Vec::new(),
    };
    let mut cur: Option<(String, u64)> = None;
    let mut out: Vec<(String, u64)> = Vec::new();
    for line in text.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let is_header = fields.len() >= 3
            && fields[0].contains('-')
            && fields[0]
                .split('-')
                .next()
                .map(|a| a.len() >= 8 && a.chars().all(|c| c.is_ascii_hexdigit()))
                .unwrap_or(false)
            && fields[1].len() == 4;
        if is_header {
            if let Some((name, kb)) = cur.take() {
                out.push((name, kb / 1024));
            }
            let name = if fields.len() > 5 {
                fields[5..].join(" ")
            } else {
                format!("{} {}", fields[1], fields[0])
            };
            cur = Some((name, 0));
        } else if let Some(rest) = line.strip_prefix("Rss:") {
            if let Some((_, kb)) = cur.as_mut() {
                let v: u64 = rest
                    .split_whitespace()
                    .next()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
                *kb += v;
            }
        }
    }
    if let Some((name, kb)) = cur {
        out.push((name, kb / 1024));
    }
    out.retain(|(_, mb)| *mb >= 8);
    out.sort_by(|a, b| b.1.cmp(&a.1));
    out.truncate(n);
    out
}

fn mem_top_mappings(n: usize) -> Vec<(String, u64)> {
    use std::collections::HashMap;
    let mut map: HashMap<String, u64> = HashMap::new();
    let text = match std::fs::read_to_string("/proc/self/smaps") {
        Ok(t) => t,
        Err(_) => return Vec::new(),
    };
    let mut cur: String = String::from("(anon ----)");
    for line in text.lines() {
        // 映射头判定：第一个字段是 "起-止" 的十六进制地址，第二个字段是 4 位权限。
        //
        // 上一版用「第 9 个字节是不是 '-'」判断，而 arm64 的地址是 12 位十六进制
        // （7f1234560000-...），第 9 个字节是 '0' 而不是 '-'，条件几乎永不成立——
        // 结果所有 Rss 被累加到同一个 key 上，得出的 "dalvik-Sentinel=5.4GB"
        // 比进程总 RSS 还大。这里改成结构化判断。
        let fields: Vec<&str> = line.split_whitespace().collect();
        let is_header = fields.len() >= 3 && {
            let range = fields[0];
            let perms = fields[1];
            range.contains('-')
                && range
                    .split('-')
                    .next()
                    .map(|a| a.len() >= 8 && a.chars().all(|c| c.is_ascii_hexdigit()))
                    .unwrap_or(false)
                && perms.len() == 4
                && perms.chars().all(|c| "rwxps-".contains(c))
        };
        if is_header {
            let name = if fields.len() > 5 {
                fields[5..].join(" ")
            } else {
                format!("[anon {}]", fields[1])
            };
            cur = name;
        } else if let Some(rest) = line.strip_prefix("Rss:") {
            let kb: u64 = rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            *map.entry(cur.clone()).or_insert(0) += kb;
        }
    }
    let mut v: Vec<(String, u64)> = map
        .into_iter()
        .map(|(k, kb)| (k, kb / 1024))
        .filter(|(_, mb)| *mb >= 8)
        .collect();
    v.sort_by(|a, b| b.1.cmp(&a.1));
    v.truncate(n);
    v
}

/// mimalloc 自己的账：(当前 rss, 峰值 rss, 当前 commit, 缺页数)，单位 MB。
///
/// commit 是 mimalloc 认为是"自己已保留、可读写"的内存；RSS 是实际驻留。
/// **commit ≈ RSS ⇒ 没有空闲页可归还**（mi_collect 自然无效）；
/// commit 远小于 RSS ⇒ 大头不在 mimalloc 的账上，得另找来源。
fn mi_proc_info() -> (u64, u64, u64, u64) {
    let mut elapsed = 0usize;
    let mut user = 0usize;
    let mut sys = 0usize;
    let mut cur_rss = 0usize;
    let mut peak_rss = 0usize;
    let mut cur_commit = 0usize;
    let mut peak_commit = 0usize;
    let mut faults = 0usize;
    unsafe {
        libmimalloc_sys::mi_process_info(
            &mut elapsed,
            &mut user,
            &mut sys,
            &mut cur_rss,
            &mut peak_rss,
            &mut cur_commit,
            &mut peak_commit,
            &mut faults,
        );
    }
    (
        cur_rss as u64 / (1024 * 1024),
        peak_rss as u64 / (1024 * 1024),
        cur_commit as u64 / (1024 * 1024),
        faults as u64,
    )
}

// ---- mimalloc 堆块遍历 ----
//
// `mi_heap_visit_blocks` 能枚举本线程堆里**每一个已分配块**。
// 按块大小分桶统计，就能一次性回答"这 1.3GB 是海量小对象还是少数巨块"，
// 不需要再逐个猜测是数组、字符串还是字节码。
static BLK_BYTES: [std::sync::atomic::AtomicU64; 8] = [
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
];
static BLK_COUNT: [std::sync::atomic::AtomicU64; 8] = [
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
];
const BLK_LABELS: [&str; 8] = [
    "≤64B", "65-256B", "257-1K", "1K-4K", "4K-16K", "16K-64K", "64K-1M", ">1M",
];

unsafe extern "C" {
    fn mi_heap_get_default() -> *mut core::ffi::c_void;
    fn mi_heap_visit_blocks(
        heap: *mut core::ffi::c_void,
        visit_all_blocks: bool,
        visitor: Option<
            unsafe extern "C" fn(
                *const core::ffi::c_void,
                *const core::ffi::c_void,
                *mut core::ffi::c_void,
                usize,
                *mut core::ffi::c_void,
            ) -> bool,
        >,
        arg: *mut core::ffi::c_void,
    ) -> bool;
}

unsafe extern "C" fn blk_visitor(
    _heap: *const core::ffi::c_void,
    _area: *const core::ffi::c_void,
    block: *mut core::ffi::c_void,
    size: usize,
    _arg: *mut core::ffi::c_void,
) -> bool {
    if block.is_null() {
        return true;
    }
    let b = match size {
        0..=64 => 0,
        65..=256 => 1,
        257..=1024 => 2,
        1025..=4096 => 3,
        4097..=16384 => 4,
        16385..=65536 => 5,
        65537..=1048576 => 6,
        _ => 7,
    };
    BLK_BYTES[b].fetch_add(size as u64, std::sync::atomic::Ordering::Relaxed);
    BLK_COUNT[b].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    true
}

/// 0.261384：**mimalloc 自己的统计（JSON）**。
///
/// 383 的 idle 数据：RSS 1.5GB，其中 `[anon:mimalloc]=1,102MB`（映射 TOP 实测），
/// 而引擎自报「匿名 137MB」是错的（已在本版修正分类）。
/// 那么这 1.1GB 里有多少是活块、多少是分配器保留的空页？
/// `mi_stats_get_json` 直接给出：normal/large/huge 的 allocated/free/reserved，
/// 以及 pages（空闲页）、segments 计数 —— 这是后面能不能压到 600MB 的判据。
#[cfg(not(feature = "mimalloc_v2"))]
fn log_mi_stats_json() {
    let mut buf = vec![0u8; 8192];
    let ptr = unsafe {
        libmimalloc_sys::mi_stats_get_json(
            buf.len(),
            buf.as_mut_ptr() as *mut core::ffi::c_char,
        )
    };
    if ptr.is_null() {
        log::warn!("SXDffle embed: mi_stats_get_json 返回空");
        return;
    }
    let s = unsafe { std::ffi::CStr::from_ptr(ptr) }.to_string_lossy().into_owned();
    // 0.261385：**整段输出**。
    //
    // 384 只截了 normal/large/huge/pages/segments 五段，结果日志里只有
    // pages/reserved/committed 出现过 —— 说明 v3 的 JSON 键名与 v2 不同，
    // 而「活块占多少」恰恰在没截到的那一段里。
    // 这里改成把前 2600 字节原样打出（JSON 是单行的，logcat 一行够放），
    // 一次就能看清全部字段。
    let flat = s.replace('\n', " ");
    let end = flat.len().min(2600);
    log::info!("SXDffle embed: mimalloc JSON {}", &flat[..end]);
}

/// 0.261387：**按名字统计本进程线程**。
///
/// 385 的 mimalloc 统计：`theaps total=285 / peak=10 / current=6` —— 96 秒里创建了 285 个线程堆，
/// 也就是有 285 个短命线程在分配内存。每个线程堆退出时留下的页会进「废弃链表」，
/// 实测 `mi_collect(true)` 收不回来（386 探针：6,114 → 6,114），这正是 idle 里那 ~390MB。
///
/// 要减少它，先得知道是谁在创建线程。`/proc/self/task/*/comm` 给出线程名，
/// 采样一次就能看到常驻线程都是谁；短命线程若恰好被采到也会露出名字。
fn log_thread_names() {
    use std::collections::HashMap;
    let mut names: HashMap<String, usize> = HashMap::new();
    let mut total = 0usize;
    if let Ok(rd) = std::fs::read_dir("/proc/self/task") {
        for ent in rd.flatten() {
            total += 1;
            let comm = ent.path().join("comm");
            let name = std::fs::read_to_string(comm)
                .map(|s| s.trim().to_string())
                .unwrap_or_else(|_| "?".into());
            *names.entry(name).or_insert(0) += 1;
        }
    }
    let mut v: Vec<(String, usize)> = names.into_iter().collect();
    v.sort_by(|a, b| b.1.cmp(&a.1));
    let list = v
        .iter()
        .take(12)
        .map(|(n, c)| format!("{n}×{c}"))
        .collect::<Vec<_>>()
        .join(" · ");
    log::info!("SXDffle embed: 线程 {} 个 · {}", total, list);
}

/// 0.261386：从 mimalloc 统计 JSON 里取出 `pages_abandoned.current`（64KiB 页数）。
///
/// 385 实测 idle：pages_abandoned.current = 6,584 → **411MB 属于「已废弃但没归还」的页**；
/// 而每次 `mi_collect(true)` 都「削 0MB」——说明这些页在全局废弃链表里，
/// 需要显式触发回收/或根本不参与 collect。先把这个数字打出来，再看回收前后变化。
/// 0.261401：mimalloc v2 没有 `mi_stats_get_json`，这两项统计在 v2 构建下不可用。
#[cfg(feature = "mimalloc_v2")]
fn mi_abandoned_pages() -> Option<u64> {
    None
}

#[cfg(feature = "mimalloc_v2")]
fn log_mi_stats_json() {}
/// 0.261401：v2 没有 `mi_subproc_visit_heaps`（v3 专有），v2 构建下空实现。
#[cfg(feature = "mimalloc_v2")]
pub fn collect_all_heaps() -> usize {
    0
}
/// 0.261400：**遍历 subprocess 的每一个 heap，逐个 `mi_heap_collect(heap, true)`**。
///
/// 399 的结论：废弃页不是线程退出造成的（线程堆 240→10，废弃页 6,114 不动），
/// 而是**跨线程 free**：A 线程分配的内存被 B 线程释放时，页归 A 的堆，B 无法归还，
/// mimalloc 就把它标成 abandoned；A 之后不再碰那页，它便永远卡住。
///
/// 而 `mi_collect(true)` 只收集**当前线程**的默认堆，所以一直「削 0MB」。
/// mimalloc v3 提供了 `mi_subproc_visit_heaps`，可以枚举本 subprocess 的所有堆，
/// 再对每个堆单独 `mi_heap_collect(force=true)` —— 这才是「别的线程留下的废弃页」
/// 唯一的归还路径。
///
/// 返回遍历到的堆数量。
#[cfg(not(feature = "mimalloc_v2"))]
pub fn collect_all_heaps() -> usize {
    #[repr(C)]
    struct SubprocId {
        _p: *mut core::ffi::c_void,
    }
    type VisitFn = extern "C" fn(*mut libmimalloc_sys::mi_heap_t, *mut core::ffi::c_void) -> bool;
    extern "C" {
        fn mi_subproc_main() -> SubprocId;
        fn mi_subproc_visit_heaps(
            sub: SubprocId,
            visitor: VisitFn,
            arg: *mut core::ffi::c_void,
        ) -> bool;
    }
    extern "C" fn visit(heap: *mut libmimalloc_sys::mi_heap_t, arg: *mut core::ffi::c_void) -> bool {
        unsafe {
            libmimalloc_sys::mi_heap_collect(heap, true);
            *(arg as *mut usize) += 1;
        }
        true
    }
    let mut n: usize = 0;
    unsafe {
        let sub = mi_subproc_main();
        mi_subproc_visit_heaps(sub, visit, &mut n as *mut usize as *mut core::ffi::c_void);
    }
    n
}

#[cfg(not(feature = "mimalloc_v2"))]
fn mi_abandoned_pages() -> Option<u64> {
    let mut buf = vec![0u8; 8192];
    let ptr = unsafe {
        libmimalloc_sys::mi_stats_get_json(buf.len(), buf.as_mut_ptr() as *mut core::ffi::c_char)
    };
    if ptr.is_null() { return None; }
    let s = unsafe { std::ffi::CStr::from_ptr(ptr) }.to_string_lossy().into_owned();
    let key = "\"pages_abandoned\"";
    let pos = s.find(key)?;
    let rest = &s[pos + key.len()..];
    let cur = rest.find("\"current\"")?;
    let after = &rest[cur + 9..];
    let colon = after.find(':')?;
    let tail = after[colon + 1..].trim_start();
    let num: String = tail.chars().take_while(|c| c.is_ascii_digit()).collect();
    num.parse().ok()
}

/// 遍历渲染线程的 mimalloc 堆，按块大小分桶打印。
fn log_heap_blocks() {
    for i in 0..8 {
        BLK_BYTES[i].store(0, std::sync::atomic::Ordering::Relaxed);
        BLK_COUNT[i].store(0, std::sync::atomic::Ordering::Relaxed);
    }
    unsafe {
        let heap = mi_heap_get_default();
        if !heap.is_null() {
            mi_heap_visit_blocks(heap, true, Some(blk_visitor), core::ptr::null_mut());
        }
    }
    let mut parts: Vec<String> = Vec::new();
    for i in 0..8 {
        let mb = BLK_BYTES[i].load(std::sync::atomic::Ordering::Relaxed) / (1024 * 1024);
        let n = BLK_COUNT[i].load(std::sync::atomic::Ordering::Relaxed);
        if n > 0 {
            parts.push(format!("{}:{}个/{}MB", BLK_LABELS[i], n, mb));
        }
    }
    log::info!("SXDffle heap 块分布 {}", parts.join(" · "));
}

static MI_STATS_BUF: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

unsafe extern "C" fn mi_stats_out(
    msg: *const std::os::raw::c_char,
    _arg: *mut std::os::raw::c_void,
) {
    if msg.is_null() {
        return;
    }
    // SAFETY: mimalloc 传入的是以 NUL 结尾的 C 字符串
    let text = unsafe { std::ffi::CStr::from_ptr(msg) }.to_string_lossy();
    if let Ok(mut buf) = MI_STATS_BUF.lock() {
        buf.push_str(&text);
    }
}

/// 让 mimalloc 把自己的分配分布打进日志。
///
/// 这是"1.4GB 到底由什么构成"的兜底手段：它会按 size class 列出
/// heap / normal / large / huge 各段的 current 字节数，
/// 一次就能看出是"海量小对象"还是"少数巨块"。
fn log_mi_stats() {
    if let Ok(mut buf) = MI_STATS_BUF.lock() {
        buf.clear();
    }
    unsafe {
        libmimalloc_sys::mi_stats_print_out(Some(mi_stats_out), std::ptr::null_mut());
    }
    if let Ok(buf) = MI_STATS_BUF.lock() {
        for line in buf.lines() {
            let t = line.trim();
            if !t.is_empty() {
                log::info!("SXDffle mimalloc: {}", t);
            }
        }
    }
}

/// 从 `/proc/self/smaps_rollup` 读内存分类（单位 MB）。
///
/// 返回 (Rss, Anonymous, Swap)。这三者能把 RSS 拆成
/// 「匿名内存（堆/栈/图形缓冲）」与「文件映射（so/资源）」，
/// 从而回答"167MB 的 GC 堆之外，那 1.8GB 到底是什么"。
fn mem_smaps_mb() -> (u64, u64, u64) {
    let mut rss = 0u64;
    let mut anon = 0u64;
    let mut swap = 0u64;
    if let Ok(s) = std::fs::read_to_string("/proc/self/smaps_rollup") {
        for line in s.lines() {
            let mut it = line.split_whitespace();
            let key = match it.next() {
                Some(k) => k,
                None => continue,
            };
            let val = it.next().and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
            match key {
                "Rss:" => rss = val,
                "Anonymous:" => anon = val,
                "Swap:" => swap = val,
                _ => {}
            }
        }
    }
    (rss / 1024, anon / 1024, swap / 1024)
}

/// SXDffle 0.261176：进程**真实峰值**（内核记账的 high-water mark）。
///
/// `运行中 RSS` 是 15 秒采一次的快照，短时间的解码/上传爆发会被漏掉 ——
/// 用户看到的 5G 就是这种爆发，而日志里只有 4.5G。`VmHWM` 由内核维护，
/// 记录的是进程启动以来的最高 RSS，采样频率再低也不会漏。
fn peak_rss_mb() -> u64 {
    if let Ok(s) = std::fs::read_to_string("/proc/self/status") {
        for line in s.lines() {
            if let Some(v) = line.strip_prefix("VmHWM:") {
                return v
                    .trim()
                    .split_whitespace()
                    .next()
                    .and_then(|x| x.parse::<u64>().ok())
                    .map(|kb| kb / 1024)
                    .unwrap_or(0);
            }
        }
    }
    0
}

/// 2 秒内复用上一次 smaps 结果。
///
/// 一次解析 30~120ms，而同一轮详细日志里「档位」「进程内存」两处都要用。
/// 缓存 2 秒既不会读到陈旧数据，也不会把 15 秒一次的采样拖成双倍开销。
fn mem_smaps_mb_cached() -> (u64, u64, u64) {
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};
    static CACHE: OnceLock<Mutex<(Instant, (u64, u64, u64))>> = OnceLock::new();
    let slot = CACHE.get_or_init(|| {
        Mutex::new((
            Instant::now() - Duration::from_secs(60),
            (0u64, 0u64, 0u64),
        ))
    });
    let Ok(mut g) = slot.lock() else {
        return mem_smaps_mb();
    };
    if g.0.elapsed() >= Duration::from_secs(2) {
        g.1 = mem_smaps_mb();
        g.0 = Instant::now();
    }
    g.1
}

/// SXDffle 0.261171：本进程的 TCP 套接字占用。
///
/// 返回 `(套接字总数, ESTABLISHED 数, 发送队列字节, 接收队列字节)`。
///
/// 两件事必须说清楚：
/// 1. **内核收发队列不在 RSS 里。** 它们是 sk_buff（内核 slab），
///    `smaps` 看不到，`dumpsys meminfo` 的 Java/Native 也看不到；
///    只有当系统整体内存紧张时才会被统计到「内核」那一栏。
/// 2. 用户态这边，Ruffle 的 socket 读循环每次只开一个 4KB 栈缓冲，
///    收完就转成 `Vec<u8>` 交给 AS3 —— 所以游戏 socket 的**用户态**占用
///    是「4KB × 连接数」的量级，完全可以忽略。
///
/// 用 `/proc/self/fd` 里的 socket inode 去配 `/proc/net/tcp`，
/// 比按 uid 过滤准（同一进程还有 WebView 的连接，也能区分开）。
fn tcp_socket_stats() -> (usize, usize, u64, u64) {
    use std::collections::HashSet;

    let mut inodes: HashSet<u64> = HashSet::new();
    if let Ok(rd) = std::fs::read_dir("/proc/self/fd") {
        for e in rd.flatten() {
            let Ok(p) = std::fs::read_link(e.path()) else {
                continue;
            };
            let Some(s) = p.to_str() else { continue };
            let Some(rest) = s.strip_prefix("socket:[") else {
                continue;
            };
            let Some(num) = rest.strip_suffix(']') else {
                continue;
            };
            if let Ok(n) = num.parse::<u64>() {
                inodes.insert(n);
            }
        }
    }

    // Android 10 起 `/proc/net/tcp` 对普通应用是受限的（读出来是空的），
    // 但 `/proc/self/fd` 一直可读 —— 所以「连接数」永远按 fd 算，
    // 内核队列拿不到就把 tx/rx 留 0 并在日志里说明。
    let mut total = 0usize;
    let mut est = 0usize;
    let (mut tx, mut rx) = (0u64, 0u64);
    for path in ["/proc/net/tcp", "/proc/net/tcp6"] {
        let Ok(s) = std::fs::read_to_string(path) else {
            continue;
        };
        for line in s.lines().skip(1) {
            let f: Vec<&str> = line.split_whitespace().collect();
            if f.len() < 10 {
                continue;
            }
            let Ok(inode) = f[9].parse::<u64>() else {
                continue;
            };
            if !inodes.contains(&inode) {
                continue;
            }
            total += 1;
            if f[3] == "01" {
                est += 1;
            }
            let mut q = f[4].split(':');
            tx += u64::from_str_radix(q.next().unwrap_or("0"), 16).unwrap_or(0);
            rx += u64::from_str_radix(q.next().unwrap_or("0"), 16).unwrap_or(0);
        }
    }
    if total == 0 && !inodes.is_empty() {
        // /proc/net 被限制：至少把 fd 里的 socket 数报出来。
        total = inodes.len();
    }
    (total, est, tx, rx)
}

type TrimFn = unsafe extern "C" fn(usize) -> i32;
type MalloptFn = unsafe extern "C" fn(i32, i32) -> i32;

fn sym<T: Copy>(name: &[u8]) -> Option<T> {
    unsafe {
        let p = dlsym(std::ptr::null_mut(), name.as_ptr());
        if p.is_null() {
            None
        } else {
            Some(std::mem::transmute_copy::<*mut std::ffi::c_void, T>(&p))
        }
    }
}

fn trim_fn() -> Option<TrimFn> {
    static TRIM: std::sync::OnceLock<Option<TrimFn>> = std::sync::OnceLock::new();
    *TRIM.get_or_init(|| sym::<TrimFn>(b"malloc_trim\0"))
}

fn mallopt_fn() -> Option<MalloptFn> {
    static OPT: std::sync::OnceLock<Option<MalloptFn>> = std::sync::OnceLock::new();
    *OPT.get_or_init(|| sym::<MalloptFn>(b"mallopt\0"))
}

/// 会话结束后主动归还内存。
///
/// 一局页游能吃掉近 1GB（纹理、位图、音频），释放后 allocator 往往只是
/// 把它们留在自己的空闲链表里，RSS 不降。连续压测几十个平台就会一路涨到
/// 1.5GB，最后 C++ 侧 bad_alloc → SIGABRT（日志里那两次 Thread-39/21 就是这样）。
/// 每关一局就 trim 一次，把水位压回去。
/// SXDffle：把匿名页显式「压」进 zram（`madvise(MADV_PAGEOUT)`）。
///
/// 背景：RSS 里绝大部分是**匿名页**（GC 堆、mimalloc segment、wgpu 缓冲）。
/// 这些页内核只有在内存紧张时才回收，而且优先杀掉我们这种大进程。
/// `MADV_PAGEOUT` 是主动告诉内核「这些页现在不用，先压走」——
/// 语义完全安全（再访问会缺页换回），但 RSS 会立刻下降，
/// 从而避开 LMK（0.261111 战斗那次就是被 LMK 杀掉的：
/// 日志里 `系统内存紧张(level=20)` + `swap_buffers failed`，RSS 3.7GB 而系统已无余量）。
///
/// 只处理**匿名且可写**的映射；`/dev/kgsl-3d0` 这类设备映射、so 文件页、
/// `[stack]` 都跳过 —— 前者压不动，后两者丢了代价大。
fn pageout_anon_pages(min_len: usize) -> (usize, usize, usize) {
    extern "C" {
        fn madvise(addr: *mut core::ffi::c_void, len: usize, advice: i32) -> i32;
    }
    // Linux 5.4+ / Android 11+：把页换出到 swap（Android 是 zram）
    const MADV_PAGEOUT: i32 = 21;

    // 一旦确认内核不支持（全部失败且成功 0 字节），就永久关闭，
    // 免得每 20 秒白跑一遍 maps 解析。本机（4.19）就是这种情况。
    static AVAILABLE: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(true);
    if !AVAILABLE.load(std::sync::atomic::Ordering::Relaxed) {
        return (0, 0, 0);
    }

    let Ok(maps) = std::fs::read_to_string("/proc/self/maps") else {
        return (0, 0, 0);
    };
    let mut regions = 0usize;
    let mut ok_bytes = 0usize;
    let mut failed = 0usize;
    let mut last_err = 0i32;
    for line in maps.lines() {
        let mut it = line.split_whitespace();
        let Some(range) = it.next() else { continue };
        let Some(perms) = it.next() else { continue };
        // 只要匿名可写（path 为空）
        if !perms.starts_with("rw") {
            continue;
        }
        let mut parts = line.splitn(6, ' ');
        let _ = parts.next();
        let _ = parts.next();
        let _ = parts.next();
        let _ = parts.next();
        let _ = parts.next();
        let path = parts.next().unwrap_or("").trim();
        // Android 的匿名映射**不是**空名字，而是 `[anon:mimalloc]`、`[anon:libc_malloc]`、
        // `[anon:dalvik-main space]` 这种形式。0.261113 里我按「path 为空」筛选，
        // 结果一段都没匹配上（日志：`后台压页 0 段 / 0MB`），压页完全没有发生。
        // 正确判据：空路径 或 以 `[anon:` 开头；`[stack]`/`[vdso]`/`[anon:.bss]` 之外的
        // 具名区一律跳过。
        let is_anon = path.is_empty() || path.starts_with("[anon:");
        if !is_anon || path.starts_with("[anon:.bss") || path.starts_with("[anon:dalvik-zygote") {
            continue;
        }
        let Some((a, b)) = range.split_once('-') else { continue };
        let (Ok(start), Ok(end)) = (usize::from_str_radix(a, 16), usize::from_str_radix(b, 16))
        else {
            continue;
        };
        if end <= start || end - start < min_len {
            continue;
        }
        regions += 1;
        let r = unsafe {
            madvise(
                start as *mut core::ffi::c_void,
                end - start,
                MADV_PAGEOUT,
            )
        };
        if r == 0 {
            ok_bytes += end - start;
        } else {
            failed += 1;
            if last_err == 0 {
                // 记下第一个错误码：EINVAL(22) = 内核不支持这个 advice，
                // ENOMEM/EAGAIN = 页被锁住或暂时不可换出。
                last_err = std::io::Error::last_os_error().raw_os_error().unwrap_or(-1);
            }
        }
    }
    if failed > 0 && ok_bytes == 0 {
        AVAILABLE.store(false, std::sync::atomic::Ordering::Relaxed);
        log::warn!(
            "SXDffle embed: madvise(PAGEOUT) 全部失败 errno={}（22=EINVAL 内核不支持）→ 永久关闭压页",
            last_err
        );
    } else if failed > 0 {
        log::warn!(
            "SXDffle embed: madvise(PAGEOUT) 部分失败 errno={}（12=ENOMEM，11=EAGAIN）",
            last_err
        );
    }
    (regions, ok_bytes, failed)
}

/// 递归统计目录占用：(字节数, 文件数)。用于回答「用户数据几百 MB 到底是什么」。
fn dir_usage(path: &std::path::Path) -> (u64, u64) {
    let mut total = 0u64;
    let mut count = 0u64;
    let Ok(rd) = std::fs::read_dir(path) else {
        return (0, 0);
    };
    for e in rd.flatten() {
        let p = e.path();
        // symlink 不跟（App 私有目录一般没有，但防环）
        let Ok(md) = e.metadata() else { continue };
        if md.is_dir() {
            let (b, c) = dir_usage(&p);
            total += b;
            count += c;
        } else {
            total += md.len();
            count += 1;
        }
    }
    (total, count)
}

fn trim_memory(tag: &str) {
    let before = rss_mb();
    let trim_ret = trim_fn().map(|f| unsafe { f(0) });
    // bionic 的 scudo 还认 mallopt(M_PURGE)：把空闲页立刻还内核。
    // M_PURGE = -101（android/bionic malloc.h）
    let purge_ret = mallopt_fn().map(|f| unsafe { f(-101, 0) });
    // 注意：不要在这里调 mi_collect(true)。
    //
    // 0.261068 真机验证：它会在「所有线程的堆」上加锁并遍历，单次可能耗时数百毫秒
    // 到数秒；而这段代码每 5 秒在渲染线程跑一次，网络线程被反复阻塞，
    // 游戏加载就卡在等资源上（日志表现为 unloadAndStop 之后脚本再无进展）。
    // mimalloc 自身有延迟归还策略，足够用；真要强制归还，只应放在
    // 「内存已接近上限、且不在加载期」的时刻，而不是周期性调用。
    log::info!(
        "SXDffle embed: 内存归还({}) RSS {}MB → {}MB · trim={:?} purge={:?}",
        tag,
        before,
        rss_mb(),
        trim_ret,
        purge_ret
    );
}

pub(crate) struct AndroidSurfaceWindow(NonNull<c_void>);

// SAFETY: ANativeWindow 的文档保证它可以在不同线程间传递（内部引用计数是原子的）。
unsafe impl Send for AndroidSurfaceWindow {}

impl AndroidSurfaceWindow {
    /// # Safety
    /// `env` 必须是当前线程有效的 JNIEnv，`surface` 必须是有效的 `android.view.Surface`。
    pub(crate) unsafe fn from_surface(env: *mut c_void, surface: *mut c_void) -> Option<Self> {
        let ptr = ANativeWindow_fromSurface(env, surface);
        NonNull::new(ptr).map(Self)
    }

    fn handle(&self) -> RawWindowHandle {
        RawWindowHandle::AndroidNdk(AndroidNdkWindowHandle::new(self.0))
    }

    fn width(&self) -> i32 {
        unsafe { ANativeWindow_getWidth(self.0.as_ptr()) }
    }

    fn height(&self) -> i32 {
        unsafe { ANativeWindow_getHeight(self.0.as_ptr()) }
    }

    /// 0.261232：把窗口缓冲几何改成**指定尺寸**（0 = 恢复默认/跟随 Surface）。
    ///
    /// 返回值是 NDK 的 `int32_t`：0 成功；负数失败（此时保持原样，不影响启动）。
    /// 0.261432：指定像素格式（1 = RGBA_8888）。CPU 呈现必须显式要 RGBA_8888，
    /// 否则系统可能给 RGB_888（3 字节/像素），按 4 字节写会越界（实测 SIGSEGV）。
    fn set_buffer_geometry_fmt(&self, w: i32, h: i32, format: i32) -> i32 {
        unsafe { ANativeWindow_setBuffersGeometry(self.0.as_ptr(), w, h, format) }
    }

    fn set_buffer_geometry(&self, w: i32, h: i32) -> i32 {
        // format 0 = 由系统按 Surface 决定（RGBA_8888 通常即 1，但 0 更安全）。
        unsafe { ANativeWindow_setBuffersGeometry(self.0.as_ptr(), w, h, 0) }
    }
}

impl AndroidSurfaceWindow {
    /// 原始 `ANativeWindow*`（CPU 呈现路径用）。
    pub(crate) fn raw(&self) -> *mut core::ffi::c_void {
        self.0.as_ptr()
    }
}
impl Drop for AndroidSurfaceWindow {
    fn drop(&mut self) {
        unsafe { ANativeWindow_release(self.0.as_ptr()) }
    }
}

// ---------------------------------------------------------------------------
// 网络运行时
// ---------------------------------------------------------------------------

/// reqwest/hyper 依赖 tokio reactor；没有 runtime context 时，
/// 任何 `tokio::spawn` / IO 注册都会 panic：
/// `there is no reactor running, must be called from the context of a Tokio 1.x runtime`
///
/// 全屏版靠 `#[tokio::main]` 天然拥有 runtime，而本宿主是自建线程，
/// 因此必须自己准备一个。这里用后台 multi-thread runtime 驱动网络 IO，
/// 渲染线程只 `enter()` 拿 context —— 这样 poll future 时也能找到 reactor。
/// 模块级运行时指针：会话结束时可以整体关掉，重建一个新的。
static NET_RT: std::sync::atomic::AtomicPtr<tokio::runtime::Runtime> =
    std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());

fn net_runtime() -> &'static tokio::runtime::Runtime {
    use std::sync::atomic::Ordering;

    let cur = NET_RT.load(Ordering::Acquire);
    if !cur.is_null() {
        return unsafe { &*cur };
    }

    let rt = Box::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("sxdffle-net")
            // SXDffle 0.261172：给网络线程一个长期标签。
            //
            // HTTP body（一场战报能到 600MB）是在 tokio worker 线程上分配/释放的，
            // 不打标签就全记在「其他/未标注」名下 —— 归因表里那一大块问号就是它。
            .on_thread_start(|| {
                ruffle_core::alloc_tag::set_thread_tag(6); // 6 = 网络
            })
            .build()
            .expect("创建 tokio runtime 失败"),
    );
    // 0.261403：**让网络线程回收自己的 theap**。
    //
    // 废弃页来自「跨线程 free」：A 线程分配的页被 B 线程释放后归 A 的堆，
    // B 还不了，只能标 abandoned；A 若不再碰那页就永远卡住。
    // 而 `mi_collect(true)` 只回收**调用线程自己**的 theap —— 之前只有 embed 线程在调，
    // 网络线程（reqwest 缓冲）从来没回收过。
    //
    // 这里在 runtime 里挂两个周期任务（worker_threads=2，能覆盖两个 worker），
    // 每 20s 在各自线程上调一次 `mi_collect(true)`。
    {
        let h = rt.handle().clone();
        for _ in 0..2 {
            h.spawn(async {
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(20)).await;
                    unsafe { libmimalloc_sys::mi_collect(true) };
                }
            });
        }
    }
    let ptr = Box::into_raw(rt);
    match NET_RT.compare_exchange(std::ptr::null_mut(), ptr, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => unsafe { &*ptr },
        Err(existing) => {
            drop(unsafe { Box::from_raw(ptr) });
            unsafe { &*existing }
        }
    }
}

// ---------------------------------------------------------------------------
// 消息与执行器
// ---------------------------------------------------------------------------

/// 触摸阶段（与 Kotlin 侧 `EmbedFlashController.PHASE_*` 对应）
pub const PHASE_DOWN: u8 = 0;
pub const PHASE_MOVE: u8 = 1;
pub const PHASE_UP: u8 = 2;

enum EmbedMsg {
    /// 引擎内部 future 就绪，需要在渲染线程上轮询
    Task(PlayerRunnable),
    Touch {
        phase: u8,
        x: f64,
        y: f64,
    },
    Scroll {
        dy: f64,
    },
    Key {
        down: bool,
        tag: String,
    },
    Resize {
        width: u32,
        height: u32,
    },
    SetZoom(f64),
    /// 运行时修改舞台尺寸（0 表示恢复 SWF 自带值）
    SetStageSize(u32, u32),
    /// 暂停/恢复渲染（切后台时暂停 present，但保留 player 与网络连接）
    SetRenderPaused(bool),
    /// 挂上新的 Surface（切回前台，Surface 已被系统重建）
    AttachSurface(AndroidSurfaceWindow),
    /// 网页 JS 调用 SWF 通过 ExternalInterface.addCallback 注册的方法
    ExternalCall { name: String, args: String },
    /// 系统内存紧张（Activity.onTrimMemory）：跑一次 GC + 归还空闲页
    TrimMemory,
    /// 同上，但要等返回值（页面用它轮询 swf_is_load 这类状态）
    ExternalCallSync {
        name: String,
        args: String,
        reply: Sender<String>,
    },
    Stop,
}

/// ExternalInterface 调用日志限流：同一方法名 5 秒内只记一次。
fn should_log_external(name: &str) -> bool {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};

    static LAST: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    let map = LAST.get_or_init(|| Mutex::new(HashMap::new()));
    let Ok(mut guard) = map.lock() else {
        return true;
    };
    let now = Instant::now();
    match guard.get(name) {
        Some(t) if now.duration_since(*t) < Duration::from_secs(5) => false,
        _ => {
            guard.insert(name.to_string(), now);
            true
        }
    }
}

/// 宿主的 ExternalInterface 实现。
///
/// 页游经常用 `ExternalInterface.addCallback('function_xxx', ...)` 把方法暴露给
/// 网页，网页再通过 `<embed>` 元素调用。我们的引擎跑在网页之外，DOM 上的
/// `<embed>` 是个死元素 —— 于是页面会打印「function_xxx is not exist」。
///
/// 这里提供 provider 让 `ExternalInterface.available` 为 true（游戏才会走这条路），
/// 反向调用由 [EmbedMsg::ExternalCall] 送进引擎线程执行；
/// SWF → JS 的 call_method 没有同步回传通道，返回 undefined（目前够用）。
/// 从 `catch_unwind` 的 payload 里取出可读信息。
fn panic_text(e: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = e.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = e.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic payload".to_string()
    }
}

/// 安装全局 panic hook：把位置与消息写进应用日志。
///
/// 之前只打印"渲染线程 panic，已隔离"，payload 被吞掉，无法定位。
/// 这个 hook 只记录一次（多个会话共用）。
fn install_panic_logger() {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        std::panic::set_hook(Box::new(|info| {
            let loc = info
                .location()
                .map(|l| format!("{}:{}", l.file(), l.line()))
                .unwrap_or_else(|| "?".into());
            let msg = if let Some(s) = info.payload().downcast_ref::<&str>() {
                (*s).to_string()
            } else if let Some(s) = info.payload().downcast_ref::<String>() {
                s.clone()
            } else {
                "unknown".to_string()
            };
            log::error!("SXDffle PANIC at {}: {}", loc, msg);
        }));
    });
}

struct HostExternalInterface;

/// 构建标记：确认当前 .so 里确实包含这次改动（LLVM 会把短字符串
/// 比较内联成立即数，从 .rodata 里搜不到，所以单独留一个 `#[used]` 常量）。
#[used]
static SXDFFLE_BUILD_TAG: &[u8] = b"SXDFFLE_BUILD_20261019_WARLOAD";

impl ExternalInterfaceProvider for HostExternalInterface {
    fn call_method(
        &self,
        _context: &mut UpdateContext<'_>,
        name: &str,
        args: &[ExternalValue],
    ) -> ExternalValue {
        // ---- 神仙道的宿主能力探测 ----
        //
        // 曾经尝试对 SxdAssetCache/SxdWarLoadOpt 返回 true（模拟真实联运容器），
        // 想让它走"资源缓存 + 战报分帧"路径。实测结果相反：
        //   帧 342 时 GC 对象 3121 万、RSS 7.85GB，战报卡住不出来。
        // 说明游戏只是"问一句宿主有没有这个能力"，真正干活要配套的预加载/喂数据
        // 接口（SxdAssetCache.setFeedFlash）。只回 true 不做事，会让它反复重试。
        //
        // 因此这里恢复 undefined（= 不支持），维持 0.261046 的行为。
        // 其它未知方法也保持 undefined。
        // 页游会把这类探测当轮询用（实测单局 2 万多次），
        // 逐条写日志会把日志文件撑到几 MB。每个方法名 5 秒最多记一条。
        if should_log_external(name) {
            log::info!(
                "SXDffle embed: ExternalInterface.call({}, {} 个参数) -> undefined",
                name,
                args.len()
            );
        } else {
            log::debug!("ExternalInterface.call({}) 已限流", name);
        }
        ExternalValue::Undefined
    }

    fn on_callback_available(&self, name: &str) {
        log::info!("SXDffle embed: 已注册回调 {}", name);
    }

    fn get_id(&self) -> Option<String> {
        Some("sxdffle".to_string())
    }
}

/// 把 JS 传来的 JSON 数组转成引擎的参数类型
fn parse_external_args(json: &str) -> Vec<ExternalValue> {
    fn conv(v: serde_json::Value) -> ExternalValue {
        match v {
            serde_json::Value::Null => ExternalValue::Null,
            serde_json::Value::Bool(b) => ExternalValue::Bool(b),
            serde_json::Value::Number(n) => ExternalValue::Number(n.as_f64().unwrap_or(0.0)),
            serde_json::Value::String(s) => ExternalValue::String(s),
            serde_json::Value::Array(a) => {
                ExternalValue::List(a.into_iter().map(conv).collect())
            }
            serde_json::Value::Object(o) => {
                ExternalValue::Object(o.into_iter().map(|(k, v)| (k, conv(v))).collect())
            }
        }
    }
    match serde_json::from_str::<serde_json::Value>(json) {
        Ok(serde_json::Value::Array(items)) => items.into_iter().map(conv).collect(),
        _ => Vec::new(),
    }
}

/// 引擎返回值 → JSON 字符串（回传给网页 JS）
fn external_to_json(v: &ExternalValue) -> serde_json::Value {
    match v {
        ExternalValue::Undefined | ExternalValue::Null => serde_json::Value::Null,
        ExternalValue::Bool(b) => serde_json::Value::Bool(*b),
        ExternalValue::Number(n) => serde_json::Number::from_f64(*n)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        ExternalValue::String(s) => serde_json::Value::String(s.clone()),
        ExternalValue::List(l) => {
            serde_json::Value::Array(l.iter().map(external_to_json).collect())
        }
        ExternalValue::Object(o) => serde_json::Value::Object(
            o.iter().map(|(k, v)| (k.clone(), external_to_json(v))).collect(),
        ),
    }
}

/// 把 Ruffle 的 future 调度到渲染线程。
///
/// 与全屏版的 `AndroidExecutor` 同构，区别是「唤醒」方式：
/// 那边靠 `AndroidAppWaker` 打断 android-activity 的 poll，
/// 这边靠 `mpsc::Sender` 打断 `recv_timeout` —— 更简单，也更适合独立线程。
struct EmbedExecutor {
    tx: Sender<EmbedMsg>,
    player_id: PlayerId,
}

impl<E: std::error::Error + 'static> FutureSpawner<E> for EmbedExecutor {
    fn spawn(&self, future: OwnedFuture<(), E>) {
        let future = async {
            if let Err(e) = future.await {
                log::error!("SXDffle embed 异步错误: {}", e);
            }
        };

        let tx = self.tx.clone();
        let scheduler = move |task: async_task::Runnable<PlayerId>| {
            let _ = tx.send(EmbedMsg::Task(PlayerRunnable::from_runnable(task)));
        };

        let (runnable, task) = async_task::Builder::new()
            .metadata(self.player_id)
            .spawn_local(|_| future, scheduler);

        task.detach();
        runnable.schedule();
    }
}

// ---------------------------------------------------------------------------
// 启动参数
// ---------------------------------------------------------------------------

/// 由 Kotlin 侧一次性传入的全部启动上下文。
///
/// 之所以全部用值传递而不是后续回调 Java，是为了让渲染线程**不持有任何 JNI 引用**：
/// 一旦它持有了 `JObject`，就必须 attach/detach 到 JVM，退出时机稍有不慎就会崩。
pub struct EmbedConfig {
    pub swf_url: String,
    pub referer: String,
    pub cookie: String,
    pub flash_vars: String,
    pub storage_dir: String,
    pub trace_output: Option<String>,
    /// 视口缩放比 = 物理像素 / CSS 像素。
    ///
    /// **不能用屏幕 density**：WebView 开了 useWideViewPort 后页面按 980 CSS px
    /// 布局再整体缩放，CSS→物理的真实比例约 1.1，而 density 是 2.75。
    /// 传 density 会让引擎的逻辑视口只有 1080/2.75≈393，远小于网页实际的 980，
    /// 游戏就会按 393 布局再铺到 1080 上 —— 画面明显偏小。
    pub viewport_scale: f64,
    pub width: u32,
    pub height: u32,
    /// 覆盖 SWF 的舞台尺寸（None = 用 SWF 头里自带的值）。
    ///
    /// 有些页游的 UI 会按 `Stage.stageWidth/Height` 决定展示多少内容，
    /// SWF 头里的尺寸（《神仙道》是 1250x650）可能偏小，导致部分功能挤在一起。
    /// 这里允许用户手动放大舞台，游戏会按更大的画布重新布局。
    pub stage_size: Option<(u32, u32)>,
    /// 是否启用音频后端（调试开关：用来二分内存增长来源）
    pub enable_audio: bool,
    /// 是否挂载 ExternalInterface（调试开关：同上）
    pub enable_external_interface: bool,
}

impl EmbedConfig {
    /// 与 Flash Player 一致的 flashvars 解析：按 `&` 切分并对 name/value 做 URL 解码。
    ///
    /// 注意不能直接把原始串塞给引擎：《神仙道》的 flashVars 里 `server_url` 含 `%3A%2F%2F`，
    /// 不解码的话游戏会在 `JSON.parse` 处抛 `Unexpected %`，画面停在黑屏。
    fn parameters(&self) -> Vec<(String, String)> {
        url::form_urlencoded::parse(self.flash_vars.as_bytes())
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect()
    }
}

// ---------------------------------------------------------------------------
// 会话句柄（Kotlin 侧持有）
// ---------------------------------------------------------------------------

/// 一个嵌入式播放会话。`nativeEmbedStart` 返回它的裸指针给 Kotlin，
/// 后续所有操作都用这个指针找回自己。
pub struct EmbedSession {
    tx: Sender<EmbedMsg>,
    status: Arc<AtomicI32>,
    /// 已渲染帧数。用来区分「引擎没起来」和「起来了但没出图」——
    /// 这两种情况在用户眼里都是黑屏，但根因完全不同。
    frames: Arc<AtomicU64>,
    /// 渲染线程是否已真正退出（用于带超时的 join）
    finished: Arc<AtomicBool>,
    join: Mutex<Option<thread::JoinHandle<()>>>,
}

impl EmbedSession {
    pub fn status(&self) -> i32 {
        self.status.load(Ordering::Relaxed)
    }

    pub fn frame_count(&self) -> u64 {
        self.frames.load(Ordering::Relaxed)
    }

    fn send(&self, msg: EmbedMsg) {
        let _ = self.tx.send(msg);
    }

    /// 停止并等待渲染线程退出。
    ///
    /// 必须等：调用方通常是 `surfaceDestroyed`，若不等线程退出就返回，
    /// 线程会拿着已销毁的 ANativeWindow 继续 present → SIGSEGV。
    ///
    /// 但不能无限等：`surfaceDestroyed` 跑在主线程，join 卡太久就是 ANR。
    /// 正常情况线程在收到 Stop 后下一次 `recv_timeout` 就会醒（≤ 一帧），
    /// 所以 2 秒超时只是兜底 —— 真触发时说明 GPU 侧卡死了。
    fn stop(&self) {
        self.send(EmbedMsg::Stop);

        let deadline = Instant::now() + Duration::from_millis(2000);
        while !self.finished.load(Ordering::Relaxed) {
            if Instant::now() >= deadline {
                log::error!(
                    "SXDffle embed: 渲染线程 2s 内未退出，放弃 join 以免 ANR（可能泄漏一个 Surface）"
                );
                if let Ok(mut g) = self.join.lock() {
                    let _ = g.take();
                }
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }

        if let Ok(mut g) = self.join.lock() {
            if let Some(h) = g.take() {
                let _ = h.join();
            }
        }
    }
}

impl Drop for EmbedSession {
    fn drop(&mut self) {
        self.stop();
    }
}

// ---------------------------------------------------------------------------
// 启动入口
// ---------------------------------------------------------------------------

/// 创建会话并启动渲染线程，立即返回（不阻塞 UI）。
// ---- SXDffle 0.261152：把 mimalloc 的「延迟归还」关掉 ----
//
// 战报期 RSS 4.6GB，可「有归属」的只有 1.4GB —— 剩下 3.2GB 在 mimalloc 手里。
// 之前一直以为是「碎片无法回收」，但翻 v3 源码后发现是**三处延迟**：
//
//   1. `purge_delay = 1000`  内存 purge 延迟 **整整 1 秒**
//   2. `page_reclaim_on_free = 0`  只回收「当前 theap 起源」的页，
//      跨线程释放的 abandoned page 要等下一次 collect
//   3. `arena_purge_mult = 1` → arena 也是 1 秒
//
// 注意：`mimalloc.h` 的注释写的是 `(=10)`，但 v3 的 `src/options.c` 里
// 实际默认值是 `{ 1000, ... purge_delay }` —— **头文件注释过时了**。
// 这个数字很关键：1 秒的延迟窗口，在「每秒几十万次分配释放」的 preload 期间
// 足以让 RSS 冲到远超实际存活量的位置。
//
// 第 3 条是关键：战报 preload 在渲染线程分配、主线程释放，
// 跨线程释放占了绝大多数。这些页被记成 abandoned，只能等 `mi_collect(true)`
// —— 而 `mi_collect` 连续 13 次「削 0MB」，因为每个 segment 里都还有活块。
//
// 我们早在 0.261094 就引入了 mimalloc，但从没调过这三个参数，
// 等于一直在用「桌面默认」跑一个内存吃紧的移动端场景。
//
// 注意：编号是按 `libmimalloc-sys 0.1.49` 内置 v3 的 `mimalloc.h` 枚举顺序数的，
// crate 只给 v2 导出了常量（`mi_option_max_segment_reclaim` 在 v3 里已废弃）。
// 所以下面先**读默认值自检**：三个值必须分别是 10 / 10 / 1，
// 对不上就说明编号漂移了，此时一个都不设，只打一条警告。
mod mi_opt {
    /// 内存 purge 延迟（毫秒）；0 = 立即，-1 = 不 purge。v3 实际默认 **1000**。
    pub const PURGE_DELAY: i32 = 15;
    /// arena purge 延迟倍数（arena 延迟 = purge_delay × 本值）。v3 默认 1。
    pub const ARENA_PURGE_MULT: i32 = 24;
    /// purge 时是否 decommit（MADV_DONTNEED）。v3 默认 1。
    pub const PURGE_DECOMMITS: i32 = 5;
    /// 释放时回收 abandoned page：-1 从不 / 0 仅同 theap / 1 总是。v3 默认 0。
    pub const PAGE_RECLAIM_ON_FREE: i32 = 35;
}

/// 配置 mimalloc。幂等，只在第一次生效。
fn configure_mimalloc() {
    // 0.261401：mimalloc v2 的 option 枚举与 v3 完全不同（数量更少），
    // 用 v3 的编号去 get/set 会越界。v2 构建下直接跳过调参，只做对照实验。
    #[cfg(feature = "mimalloc_v2")]
    {
        log::info!("SXDffle mimalloc: v2 构建，跳过 v3 选项调参");
        return;
    }
    #[allow(unreachable_code)]
    use std::sync::atomic::{AtomicBool, Ordering};
    static DONE: AtomicBool = AtomicBool::new(false);
    if DONE.swap(true, Ordering::Relaxed) {
        return;
    }
    unsafe {
        let delay = libmimalloc_sys::mi_option_get(mi_opt::PURGE_DELAY);
        let mult = libmimalloc_sys::mi_option_get(mi_opt::ARENA_PURGE_MULT);
        let decommit = libmimalloc_sys::mi_option_get(mi_opt::PURGE_DECOMMITS);
        let reclaim = libmimalloc_sys::mi_option_get(mi_opt::PAGE_RECLAIM_ON_FREE);

        // 指纹校验：四个默认值同时对上，编号才可信。
        // 1000 这个值足够独特，误判概率极低（比 10 可靠得多）。
        if delay != 1000 || mult != 1 || decommit != 1 || reclaim != 0 {
            log::warn!(
                "SXDffle mimalloc: 选项编号校验失败（读到 purge_delay={} / arena_mult={} / decommit={} / reclaim={}，期望 1000/1/1/0），本轮不做任何设置",
                delay,
                mult,
                decommit,
                reclaim
            );
            return;
        }

        libmimalloc_sys::mi_option_set(mi_opt::PURGE_DELAY, 0);
        libmimalloc_sys::mi_option_set(mi_opt::ARENA_PURGE_MULT, 1);
        libmimalloc_sys::mi_option_set(mi_opt::PAGE_RECLAIM_ON_FREE, 1);

        log::info!(
            "SXDffle mimalloc: purge_delay {}→{}ms · arena_purge_mult {}→{} · page_reclaim_on_free {}→{}（设置后回读 {}/{}/{} · 期望 0/1/1）",
            delay,
            0,
            mult,
            1,
            reclaim,
            1,
            libmimalloc_sys::mi_option_get(mi_opt::PURGE_DELAY),
            libmimalloc_sys::mi_option_get(mi_opt::ARENA_PURGE_MULT),
            libmimalloc_sys::mi_option_get(mi_opt::PAGE_RECLAIM_ON_FREE)
        );
    }
}

/// CPU 渲染 fork：把 CPU 帧缓冲拷进 ANativeWindow。
///
/// 走 `ANativeWindow_lock` 而不是 EGL/Vulkan —— 这正是 Flash 的呈现路径。
#[cfg(feature = "cpu_renderer")]
/// 0.261475：呈现偏移（窗口缓冲内的居中位置），触摸坐标要减掉它。
static PRESENT_OFF_X: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
/// 0.261478：窗口尺寸（渲染线程与消息处理共享），用于把视口适配成内容尺寸。
static WIN_W: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static WIN_H: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static PRESENT_OFF_Y: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

/// 0.261478: 按电影(舞台)宽高比，把窗口适配成内容视口。
///
/// 之前视口 = 整个窗口（1080x2320），游戏按 16:9 在中间留出巨大黑边，
/// 但每帧仍要栅格化整块 1080x2320（约 2.5M 像素），其中 74% 是黑边。
/// 现在按 movie 宽高比做「等比铺满」，视口就是真正要显示的区域：
///   · 画面不再被裁切（用的是真实舞台比例，不是写死的 16:9）
///   · 栅格量随内容走（实测 16.8ms → 10.0ms）
/// 呈现侧负责把这块内容在窗口里居中，触摸坐标减去同一偏移。
fn fit_content(win_w: u32, win_h: u32, movie_w: u32, movie_h: u32) -> (u32, u32) {
    if movie_w == 0 || movie_h == 0 || win_w == 0 || win_h == 0 {
        return (win_w.max(1), win_h.max(1));
    }
    let sx = win_w as f64 / movie_w as f64;
    let sy = win_h as f64 / movie_h as f64;
    let s = sx.min(sy);
    let w = ((movie_w as f64 * s).round() as u32).max(1);
    let h = ((movie_h as f64 * s).round() as u32).max(1);
    (w, h)
}

fn present_cpu_frame(window: *mut core::ffi::c_void, backend: &ruffle_render_cpu::CpuRenderBackend) {
    // 0.261475：**居中呈现**。
    //
    // 视口按 16:9 收窄后，帧尺寸（1080x607）比窗口（1080x2320）小很多。
    // 之前从第 0 行开始拷，画面贴在顶部；现在按窗口缓冲居中，并把上下黑边涂黑。
    // 触摸坐标在 EmbedMsg::Touch 里减掉同一个偏移（PRESENT_OFF_Y）。
    static PRESENT_LOGGED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let (fw, fh) = backend.frame_size();
    if fw == 0 || fh == 0 {
        return;
    }
    let mut buf = ANativeWindowBuffer {
        width: 0,
        height: 0,
        stride: 0,
        format: 0,
        bits: core::ptr::null_mut(),
        reserved: [0; 6],
    };
    let rc = unsafe { ANativeWindow_lock(window, &mut buf, core::ptr::null_mut()) };
    if PRESENT_LOGGED.fetch_add(1, Ordering::Relaxed) < 3 {
        log::info!(
            "SXDffle embed: CPU 呈现 lock rc={} buf={}x{} stride={} fmt={} frame={}x{} off=({}, {})",
            rc, buf.width, buf.height, buf.stride, buf.format, fw, fh,
            ((buf.width - fw as i32) / 2).max(0),
            ((buf.height - fh as i32) / 2).max(0)
        );
    }
    if rc != 0 || buf.bits.is_null() {
        return;
    }
    if (buf.format != 1 && buf.format != 2) || buf.stride < buf.width || buf.width <= 0 || buf.height <= 0 {
        unsafe { ANativeWindow_unlockAndPost(window) };
        return;
    }
    let copy_w = (buf.width.min(fw as i32)).max(0) as usize;
    let copy_h = (buf.height.min(fh as i32)).max(0) as usize;
    let off_x = ((buf.width - fw as i32) / 2).max(0) as usize;
    let off_y = ((buf.height - fh as i32) / 2).max(0) as usize;
    PRESENT_OFF_Y.store(off_y as i32, Ordering::Relaxed);
    PRESENT_OFF_X.store(off_x as i32, Ordering::Relaxed);
    if copy_w > 0 && copy_h > 0 {
        let src = backend.frame_data();
        let stride = buf.stride.max(0) as usize;
        let dst_base = buf.bits as *mut u8;
        // 先把整块缓冲涂黑（letterbox 区域），只做一遍 u32 写。
        for y in 0..buf.height as usize {
            let row = unsafe { dst_base.add(y * stride * 4) } as *mut u32;
            for x in 0..buf.width as usize {
                unsafe { *row.add(x) = 0xFF00_0000 };
            }
        }
        for y in 0..copy_h {
            let src_row = &src[y * fw as usize..y * fw as usize + copy_w];
            let dst_row = unsafe { dst_base.add((y + off_y) * stride * 4 + off_x * 4) } as *mut u8;
            for (x, px) in src_row.iter().enumerate() {
                unsafe {
                    *dst_row.add(x * 4) = px.r;
                    *dst_row.add(x * 4 + 1) = px.g;
                    *dst_row.add(x * 4 + 2) = px.b;
                    *dst_row.add(x * 4 + 3) = px.a;
                }
            }
        }
    }
    unsafe { ANativeWindow_unlockAndPost(window) };
}
pub fn start(config: EmbedConfig, window: AndroidSurfaceWindow) -> Box<EmbedSession> {
    install_panic_logger();
    ensure_mem_monitor();
    // 越早越好：让之后所有分配都走「立即归还」的路径。
    configure_mimalloc();

    // SXDffle 0.261147：SWF 原始压缩字节落盘的目录。
    //
    // 窗口解压要能重放，就必须留住压缩字节；战报 400 多部约 500MB，
    // 全是匿名页，系统收不走、mimalloc 也不敢动。写到缓存目录再 mmap，
    // 内存里只剩页缓存，内核随时可以回收。
    {
        let dir = std::path::PathBuf::from(&config.storage_dir);
        if std::fs::create_dir_all(&dir).is_ok() {
            ruffle_common::swf_store::clear_cache_dir(&dir);
            ruffle_common::swf_store::set_cache_dir(dir);
        }
    }
    let (tx, rx) = channel();
    let status = Arc::new(AtomicI32::new(STATUS_INIT));
    let frames = Arc::new(AtomicU64::new(0));
    let finished = Arc::new(AtomicBool::new(false));
    let thread_status = status.clone();
    let thread_frames = frames.clone();
    let thread_finished = finished.clone();
    let thread_tx = tx.clone();

    let handle = thread::Builder::new()
        .name("sxdffle-embed".into())
        .spawn(move || {
            // SXDffle 0.261178：给渲染/宿主线程一个长期标签。
            //
            // 它俩跑了 tick、渲染、GC 泵、SWF 预加载之外的所有东西，
            // 过去这些分配全记在「其他/未标注」名下（177 里 344MB，占堆的 28%）。
            ruffle_core::alloc_tag::set_thread_tag(13); // 13 = 宿主线程
            // 捕获 panic：引擎内部任何一处 unwrap 失败都只应让「这块画面」黑掉，
            // 不能把整个 App 带走。配合 lib.rs 里 panic hook 的线程名过滤，
            // 内嵌崩溃既不会弹 PanicActivity，也不会影响全屏功能。
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                render_thread(config, window, rx, thread_tx, thread_status.clone(), thread_frames)
            }));

            match result {
                Ok(Ok(())) => {
                    thread_status.store(STATUS_STOPPED, Ordering::Relaxed);
                    log::info!("SXDffle embed: 渲染线程正常退出");
                }
                Ok(Err(e)) => {
                    thread_status.store(STATUS_FAILED, Ordering::Relaxed);
                    log::error!("SXDffle embed: 渲染线程失败: {}", e);
                }
                Err(e) => {
                    thread_status.store(STATUS_FAILED, Ordering::Relaxed);
                    log::error!("SXDffle embed: 渲染线程 panic，已隔离: {}", panic_text(&e));
                }
            }

            // 最后一步：通知 stop() 可以安全 join。
            // 必须放在 player / window 全部 drop 之后 —— 提前置位会让主线程
            // 在 EGLSurface 还没销毁时就往下走（removeView → Surface disconnect）。
            thread_finished.store(true, Ordering::Release);
        })
        .expect("无法创建 sxdffle-embed 线程");

    Box::new(EmbedSession {
        tx,
        status,
        frames,
        finished,
        join: Mutex::new(Some(handle)),
    })
}

// ---------------------------------------------------------------------------
// 渲染线程主体
// ---------------------------------------------------------------------------

fn render_thread(
    config: EmbedConfig,
    window: AndroidSurfaceWindow,
    rx: Receiver<EmbedMsg>,
    tx: Sender<EmbedMsg>,
    status: Arc<AtomicI32>,
    frames: Arc<AtomicU64>,
) -> Result<(), String> {
    // ---- 0. 运行时上下文（必须在任何网络对象之前建立）----
    // install_default 是进程级的且幂等：先跑过全屏版也不会冲突。
    let _ = rustls::crypto::ring::default_provider().install_default();
    let rt = net_runtime();
    let _rt_guard = rt.enter();

    let (width, height) = (config.width.max(1), config.height.max(1));

    log::info!(
        "SXDffle embed: 启动 {}x{} viewport_scale={:.3} swf={}",
        width,
        height,
        config.viewport_scale,
        config.swf_url
    );

    crate::crash::set_stage(3);

    // ---- 1. 渲染器：直接以 Kotlin 传入的 Surface 作为 swapchain 目标 ----
    //
    // 这一步是全屏版 `MainEvent::InitWindow` 里 `for_window_unsafe` 的等价物，
    // 唯一区别是窗口句柄来自参数而不是 `AndroidApp`。
    // 0.261232：**按源分辨率提交，而不是按窗口分辨率**。
    //
    // 依据：231 的渲染分段 `record 1.1 · submit 3.6 · present 3.0 = 7.8ms`，
    // submit+present 是按像素计费的；而 SWF 原生只有 1250×650，窗口是 1600×900。
    // 把窗口缓冲改成「源宽高按同一比例缩到窗口内」（s ≈ 0.72），
    // 填充量少 48%，画面等比缩放显示 —— 与 09 号文档的 A 方案一致。
    //
    // 只在「窗口比源大」时才生效；失败不影响启动。
    #[cfg(not(feature = "cpu_renderer"))]
    {
        let src_w = width as f64;
        let src_h = height as f64;
        let (win_w, win_h) = (window.width().max(1) as f64, window.height().max(1) as f64);
        let s = (win_w / src_w).min(win_h / src_h);
        if s > 1.02 {
            let bw = (src_w * s).round().max(1.0) as i32;
            let bh = (src_h * s).round().max(1.0) as i32;
            let rc = window.set_buffer_geometry(bw, bh);
            log::info!(
                "SXDffle embed: 窗口缓冲按源分辨率 {}x{}（缩放 {:.3} · 原窗口 {}x{} · rc={}）",
                bw, bh, s, win_w as i32, win_h as i32, rc
            );
        } else {
            log::info!(
                "SXDffle embed: 窗口缓冲保持原样（源 {}x{} · 窗口 {}x{}）",
                src_w as i32, src_h as i32, win_w as i32, win_h as i32
            );
        }
    }
    // CPU fork：窗口缓冲直接设成帧尺寸（不做源缩放），呈现时 1:1 拷贝。
    #[cfg(feature = "cpu_renderer")]
    {
        let bw = width.max(1) as i32;
        let bh = height.max(1) as i32;
        let rc = window.set_buffer_geometry_fmt(bw, bh, 1); // 1 = WINDOW_FORMAT_RGBA_8888
        log::info!("SXDffle embed: CPU 后端窗口缓冲 {}x{} RGBA8888（rc={}）", bw, bh, rc);
    }
    #[cfg(not(feature = "cpu_renderer"))]
    let mut renderer = unsafe {
        WgpuRenderBackend::<SwapChainTarget>::for_window_unsafe(
            wgpu::SurfaceTargetUnsafe::RawHandle {
                raw_display_handle: Some(RawDisplayHandle::Android(AndroidDisplayHandle::new())),
                raw_window_handle: window.handle(),
            },
            (width, height),
            wgpu::Backends::GL,
            wgpu::PowerPreference::HighPerformance,
            None,
        )
    }
    .map_err(|e| format!("创建 wgpu surface 失败: {e}"))?;
    #[cfg(feature = "cpu_renderer")]
    let mut renderer = ruffle_render_cpu::CpuRenderBackend::new(width, height);


    log::info!(
        "SXDffle embed: wgpu surface 就绪 (ANativeWindow {}x{})",
        window.width(),
        window.height()
    );

    crate::crash::set_stage(4);

    // ---- 2. Player ----
    let movie_url = Url::parse(&config.swf_url)
        .or_else(|_| Url::parse("file://movie.swf"))
        .map_err(|e| format!("SWF URL 非法: {e}"))?;

    let referer_url = if config.referer.is_empty() {
        None
    } else {
        Url::parse(&config.referer).ok()
    };
    let cookie = if config.cookie.is_empty() {
        None
    } else {
        Some(config.cookie.clone())
    };

    let player_id = PlayerId::new();
    let future_spawner = EmbedExecutor {
        tx: tx.clone(),
        player_id,
    };

    // 与全屏版保持完全一致的网络配置：SocketMode::Allow 放行任意 TCP
    // （《神仙道》需要连 9x050.sxdweb.xd.com:8200），Referer/Cookie 保证防盗链与登录态。
    let navigator = ExternalNavigatorBackend::new(
        movie_url.clone(),
        referer_url.clone(),
        cookie,
        future_spawner,
        None,
        // 0.261249：**跟随站点协议，不再无条件升级 HTTPS**。
        //
        // 蜘蛛游戏平台的 `start.swf` 在 http 页面里，我们把它升成 https 去抓，
        // 该站 https 不通 → `error sending request`，游戏按钮永远打不开。
        // 规则：入口是 https 才升级（相对链接继承 https），入口是 http 就保持 http。
        movie_url.scheme() == "https",
        Default::default(),
        SocketMode::Allow,
        Rc::new(PlayingContent::DirectFile(ContentDescriptor::new_remote(
            movie_url.clone(),
        ))),
        AndroidNavigatorInterface,
    );

    log::info!("SXDffle embed: navigator 就绪 referer={:?}", referer_url);

    // 静态资源磁盘缓存。
    //
    // 位置很关键：必须落在 **cacheDir**（`/data/data/<pkg>/cache`），
    // 而不是 storage_dir（`files`）。放在 files 下时，Android 的「存储占用」
    // 会把它算进「用户数据」——实测 716MB 用户数据 / 55MB 缓存，
    // 系统在空间紧张时也不会清它，用户只能手动「清除数据」连账号一起丢。
    // 放到 cache 下之后它是真正的可丢弃缓存：系统随时能回收，卸载也不留。
    // storage_dir 是 `files` 的绝对路径，所以用 `../cache/httpcache`。
    {
        let old_dir = std::path::Path::new(&config.storage_dir).join("httpcache");
        let cache_dir = std::path::Path::new(&config.storage_dir).join("../cache/httpcache");
        // 0.261095 之前缓存在 files/httpcache。第一次启动时搬过去，
        // 免得用户升级后要重新下载几百 MB（同一分区，rename 是原子的）。
        if old_dir.is_dir() && !cache_dir.exists() {
            if let Some(parent) = cache_dir.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            match std::fs::rename(&old_dir, &cache_dir) {
                Ok(()) => log::info!("SXDffle embed: HTTP 缓存已迁移到 cacheDir"),
                Err(e) => log::warn!("SXDffle embed: 缓存迁移失败 {}", e),
            }
        }
        // 建目录后先 canonicalize 再交给引擎：`files/../cache` 在内核里等价于
        // `cache`，但部分 ROM 的「存储占用」按路径字符串归类，留 `..` 会算回用户数据。
        let _ = std::fs::create_dir_all(&cache_dir);
        let cache_dir = std::fs::canonicalize(&cache_dir).unwrap_or(cache_dir);
        ruffle_frontend_utils::backends::navigator::set_http_cache_dir(cache_dir.clone());
        log::info!("SXDffle embed: HTTP 缓存目录 {}", cache_dir.display());

        // 内核版本：`madvise(MADV_PAGEOUT)` 需要 Linux 5.4+，
        // 4.x 内核上它会直接 EINVAL —— 压页日志配合这一行就能判定。
        if let Ok(v) = std::fs::read_to_string("/proc/version") {
            log::info!("SXDffle embed: 内核 {}", v.trim());
        }

        // 存储占用明细：Android 设置页只给三个数字（应用/用户数据/缓存），
        // 拆不出「用户数据几百 MB」是谁的。这里按目录摊开，一次就能对上。
        {
            let base = std::path::Path::new(&config.storage_dir);
            let pkg = base.parent().unwrap_or(base);
            let mut parts = Vec::new();
            for (label, dir) in [
                ("files", base.to_path_buf()),
                ("cache", pkg.join("cache")),
                ("app_webview", pkg.join("app_webview")),
                ("databases", pkg.join("databases")),
                ("shared_prefs", pkg.join("shared_prefs")),
            ] {
                let (b, n) = dir_usage(&dir);
                if b > 0 {
                    parts.push(format!("{}={}MB/{}个", label, b / (1024 * 1024), n));
                }
            }
            if !parts.is_empty() {
                log::info!("SXDffle embed: 存储占用 {}", parts.join(" · "));
            }
        }
    }

    let mut builder = PlayerBuilder::new()
        .with_ui(AndroidUiBackend::new())
        .with_renderer(renderer)
        .with_storage(Box::new(DiskStorageBackend::new(
            config.storage_dir.clone().into(),
        )))
        .with_navigator(navigator)
        .with_log(FileLogBackend::new(
            config.trace_output.as_deref().map(std::path::Path::new),
        ))
        .with_video(ruffle_video_software::backend::SoftwareVideoBackend::new())
        // 内测魔改版：脚本单帧超时从默认 15 秒降到 8 秒。
        // 15 秒内战报解析能造出 2000 万对象 / 8GB，按时间中断太晚；
        // 前面还有一道"单帧 300 万对象"的熔断，这里是第二道保险。
        .with_max_execution_duration(Duration::from_secs(15));

    if config.enable_audio {
        builder = builder
            .with_audio(AAudioAudioBackend::new().map_err(|e| format!("音频后端初始化失败: {e:?}"))?);
    } else {
        log::warn!("SXDffle embed: 音频已按调试开关禁用（静音运行）");
        builder = builder.with_audio(ruffle_core::backend::audio::NullAudioBackend::new());
    }

    if config.enable_external_interface {
        builder = builder.with_external_interface(Box::new(HostExternalInterface));
    } else {
        log::warn!("SXDffle embed: ExternalInterface 已按调试开关禁用");
    }

    let player = builder.build();

    // 尺寸状态：必须在锁块之外声明，否则作用域只覆盖初始化段
    let mut zoom: f64 = 1.0;
    let mut view_w = width;
    let mut view_h = height;
    WIN_W.store(view_w, Ordering::Relaxed);
    WIN_H.store(view_h, Ordering::Relaxed);
    // 引擎的 scale_factor 固定为 CSS→物理的比例，不再随 zoom 变化 ——
    // 缩放是显示层的事（SurfaceView.scaleX/scaleY），引擎必须保持原生布局，
    // 否则游戏会重排、文字变小、点击坐标错位。
    let scale_factor = |_z: f64| config.viewport_scale;

    log::info!("SXDffle embed: Player 构建完成");
    // 内测魔改版：对象布局瘦身 —— 动态属性表与绑定方法表改为惰性分配。
    // 这两个数字直接决定 800 万级对象堆的下限，日志里留一行便于回归对比。
    log::info!(
        "SXDffle embed: 对象布局 {}（属性表惰性分配）",
        ruffle_core::object_layout_report(),
    );

    // ---- 3. 字体链（与全屏版一致，缺了中文会变方块）----
    {
    let mut p = player.lock().unwrap();
    p.set_default_font(
        DefaultFont::Sans,
        vec![
            "Noto Sans CJK SC".into(),
            "Source Han Sans SC".into(),
            "Source Han Sans CN".into(),
            "Noto Sans SC".into(),
            "Droid Sans Fallback".into(),
            "Noto Sans".into(),
            "Roboto".into(),
        ],
    );
    p.set_default_font(
        DefaultFont::Serif,
        vec![
            "Noto Serif CJK SC".into(),
            "Source Han Serif SC".into(),
            "Noto Serif".into(),
        ],
    );
    p.set_default_font(
        DefaultFont::Typewriter,
        vec!["Droid Sans Mono".into(), "Noto Sans Mono".into()],
    );

    // ---- 4. 视口与画面适配 ----
    // 自定义分辨率必须用 NoScale：
    //
    // Ruffle 的 `build_matrices` 只在 `NoScale` 下才 fire RESIZE 事件，
    // 也只有这时 `stage_size` 才取自「视口逻辑尺寸」而不是 SWF 头。
    // 用默认 ShowAll 的话，`set_movie_size` 只是改了个数值，
    // 游戏既收不到 resize 通知、stageWidth 也不跟着视口变 —— 表现为「改了没反应」。
    if config.stage_size.is_some() {
        log::info!("SXDffle embed: 使用 NoScale 模式（视口即舞台）");
        p.set_scale_mode(ruffle_core::StageScaleMode::NoScale);
    }

    // 加载期背景改黑。
    //
    // 之前看到的"白块"并不是 Surface buffer 未初始化，而是 **Ruffle 的 stage 默认背景**：
    // `Player::render()` 里 `stage.background_color().unwrap_or(Color::WHITE)` —— 默认就是白。
    // 所以 SWF 还没渲染出来时，整块画面是白的。
    //
    // 这里在 fetch_root_movie 之前把它设成黑色，加载期就是黑底；
    // SWF 加载完后游戏画面会铺满 stage，黑底只留在 letterbox 区域（本来也是黑边）。
    //
    // 特别注意：**不能用 lockCanvas 去"预涂黑"** —— 它会把 Surface 切到 CPU 可写模式
    // 并重配 buffer 队列，紧接着 EGL 创建 window surface 会 BadAlloc（真机已复现）。
    p.set_background_color(Some(ruffle_core::Color::from_rgb(0x000000, 255)));
    log::info!("SXDffle embed: 加载期背景已设为黑色");

    p.set_letterbox(Letterbox::On);
    p.set_viewport_dimensions(ViewportDimensions {
        width: view_w,
        height: view_h,
        scale_factor: scale_factor(zoom),
    });

    // ---- 5. 载入 SWF ----
    let parameters = config.parameters();
    log::info!("SXDffle embed: flashVars 解析出 {} 项", parameters.len());
    crate::crash::set_stage(5);
    log::info!("SXDffle embed: 开始加载 SWF {}", movie_url);
    p.fetch_root_movie(movie_url.to_string(), parameters, Box::new(|_| {}));
    p.set_is_playing(true);
    } // 释放初始化锁：此后所有访问都是短锁，避免与 future 轮询互锁

    crate::crash::set_stage(6);
    status.store(STATUS_RUNNING, Ordering::Relaxed);
    log::info!(
        "SXDffle embed: player 就绪，进入渲染循环 viewport={}x{} scale_factor={:.2}",
        view_w,
        view_h,
        scale_factor(zoom)
    );

    // 舞台尺寸：自定义分辨率走 NoScale（视口即舞台），无需再 set_movie_size；
    // 这里只在「自动」模式下什么都不做。
    let mut pending_stage: Option<(u32, u32)> = None;

    // ---- 6. 主循环 ----
    let mut last_frame = Instant::now();
    let mut next_frame = Instant::now();
    let mut first_render = true;
    // window 可能被 AttachSurface 替换（切后台再回来时 Surface 是新的）
    let mut window: Option<AndroidSurfaceWindow> = Some(window);
    let mut render_paused = false;
    // 每 5 秒记录一次 RSS：页游加载资源时内存会阶跃上涨，
    // 有了时间线才能判断是哪一局把水位顶上去的。
    let mut last_rss_log = Instant::now();
    // 冲击检测单独用 1 秒采样：战报加载 5 秒能涨 6GB，5 秒一次根本来不及。
    let mut last_rss_check = Instant::now();
    // 主动内存管理：每分钟检查一次，对象数过高就强制完整 GC。
    // 页游会把大量临时对象（战报、特效帧）留在 GC 堆里，默认的增量 GC
    // 只按"分配债务"推进，债务为 0 时几乎不干活。
    let mut last_full_gc = Instant::now();
    // 加载期 GC 泵：每 250ms 给一小片预算，把回收摊到每帧。
    let mut last_gc_pump = Instant::now();
    let mut gc_pump_batches = 0u64;
    // 0.261203：泵的自适应状态（见下面泵那一段的注释）。
    let mut gc_pump_interval = Duration::from_millis(250);
    let mut gc_pump_dry = 0u32;
    let mut gc_pump_floor = 1_500_000usize;
    // GC 刚回收一大批 → 立刻归还空闲页（见下面的泵逻辑）
    let mut want_mi_sweep = false;
    // 增量回收剩余片数 / 连续无进展次数（0 表示当前没有紧急回收在进行）
    let mut gc_slice_budget = 0u32;
    let mut gc_slice_idle = 0u32;
    // 上一次采样的 RSS，用于识别"5 秒内涨几百 MB"的瞬时冲击
    let mut last_sample_mb = 0u64;
    // 爆发期快照的节流（崩溃往往在 5 秒内发生，等不到 15 秒的常规采样）
    let mut last_burst_log = Instant::now() - Duration::from_secs(10);
    // 渲染闸门（0.261196：改成运行时旋钮 `render.min.interval`，默认 0 = 不设闸门）。
    //
    // 原来硬编码 33ms，理由是「每渲染一帧多占 0.2~0.3MB，节流到 30fps 能按比例减缓增长」。
    // 0.261195 的日志否证了这条：
    //   23:15:33 -> 23:17:49，2,175 帧 / 136 秒，RSS 2900 -> 2896MB（净 -4MB）。
    // 而闸门的代价是可测的：逻辑在 24fps 准点跑（run_frame 1.4 次/帧 x 16.3fps = 22.8），
    // 渲染只有 16.3fps —— 每 1.4 个逻辑帧才拿到一次渲染机会。
    // 同一时刻每逻辑帧只用掉 79% 的 CPU、睡了 26% 的帧时间，所以瓶颈不是算力，是这个闸门。
    // 关掉之后：渲染频率 = 逻辑帧频率（24fps），理论上界 16.3 -> 24（+47%）。
    let mut last_present = Instant::now() - Duration::from_secs(1);
    // 0.261204：上一次渲染时的逻辑帧号（渲染策略 1 用）。
    let mut last_logic_frames = 0usize;
    // 0.261214：切片进度跟踪 —— 连续多少轮切片没能让堆变小。
    let mut gc_no_progress = 0u32;
    let mut gc_last_phase = 0u8;
    // 0.261230：ns/条 的分母基线（脚本累计忙时）。
    let mut ns_instr_busy0: u64 = 0;
    let mut gc_best = usize::MAX;
    // 0.261213：GC 速率控制器状态（净增长对象/秒 + 上次采样点）。
    let mut gc_rate_at = Instant::now();
    let mut gc_rate_objs = 0usize;
    let mut gc_rate_per_sec = 0.0f64;
    // 0.261206：**时间预算调度器**。所有维护性工作（GC 切片）都从这里领预算，
    // 不再各自拿一个固定的「每 250ms / 每次 20 万对象」。
    let mut sched = crate::sched::Sched::new();
    // 本帧渲染实耗（微秒），给调度器算预算用。
    let mut last_render_us = 0u64;
    // 切后台时定期把匿名页压进 zram。
    let mut last_pageout = Instant::now() - Duration::from_secs(60);

    // Stop 是从**内层**消息队列里读到的，`break` 只会跳出内层循环，
    // 外层循环还会继续跑下一帧 —— 表现就是线程永远不退出、每次关内嵌
    // 都超时泄漏一整个 player（内存持续上涨，最终被系统 kills）。
    // 用显式标记把退出信号传到外层。
    let mut quitting = false;
    // 收到 Stop 后不立刻退出：先"空转"一段时间，继续 poll 队列里的加载 future，
    // 让它们把在途请求跑完、自己松手（否则硬丢 future 会在 tokio/GC 的析构里崩）。
    let mut stop_at: Option<Instant> = None;

    loop {
        // SXDffle 0.261187：工作段起点。本轮从这一刻到 recv_timeout 之前的所有耗时，
        // 都要被拆成 tick / render / 其他三段。
        let iter_start = Instant::now();
        let iter_tick0 = TICK_US_TOTAL.load(Ordering::Relaxed);
        let iter_render0 = RENDER_US_TOTAL.load(Ordering::Relaxed);

        // 6a. 先排空消息队列
        loop {
            match rx.try_recv() {
                Ok(msg) => {
                    if !handle_msg(
                        msg,
                        &player,
                        &mut window,
                        &mut render_paused,
                        &mut zoom,
                        &mut view_w,
                        &mut view_h,
                        Some(&mut stop_at),
                        scale_factor,
                    ) {
                        quitting = true;
                        break;
                    }
                }
                Err(TryRecvError::Empty) => break,
                // 消息通道断开（会话已被丢弃）：同样走统一收尾
                Err(TryRecvError::Disconnected) => {
                    quitting = true;
                    break;
                }
            }
        }
        if quitting {
            break;
        }

        // 6a-1. 停止中：等所有加载 future 自己结束。
        // 引用计数回到 1（只剩我们这一份）就说明它们都松手了。
        if let Some(t) = stop_at {
            if std::sync::Arc::strong_count(&player) <= 1
                || t.elapsed() > Duration::from_secs(6)
            {
                log::info!(
                    "SXDffle embed: 收尾等待结束（{}ms），引用计数={}",
                    t.elapsed().as_millis(),
                    std::sync::Arc::strong_count(&player)
                );
                break;
            }
        }

        // 6a-2. 舞台尺寸覆盖（等 SWF 真正加载完）
        if let Some((tw, th)) = pending_stage {
            let ready = { player.lock().unwrap().movie_width() > 0 };
            if ready {
                apply_stage_size(&player, tw, th);
                pending_stage = None;
            }
        }

        // 6b. 切后台（Surface 已销毁）时保持低驻留。
        //
        // LMK 杀的是「RSS 大的进程」，不是「在干活的进程」。
        // 0.261111 那次战斗结束/切走时被系统杀掉，日志停在
        // `系统内存紧张(level=20)` + `swap_buffers failed`，RSS 仍有 3.7GB。
        // 所以只要不在前台，就每 20 秒把匿名页压走一次，让 RSS 落到几百 MB。
        if render_paused && last_pageout.elapsed() >= Duration::from_secs(20) {
            last_pageout = Instant::now();
            let before = rss_mb();
            let (n, bytes, failed) = pageout_anon_pages(256 * 1024);
            log::info!(
                "SXDffle embed: 后台压页 {} 段 / {}MB（失败 {}）· RSS {}MB → {}MB",
                n,
                bytes / (1024 * 1024),
                failed,
                before,
                rss_mb()
            );
        }

        // 6b. 推进一帧（停止中就不再 tick/render，只等 future 收尾）
        let now = Instant::now();
        let dt_ms = now.duration_since(last_frame).as_micros() as f64 / 1000.0;
        // 后台时限速到 ~8fps：压走的页一旦被全速 tick 摸一遍就全换回来了，
        // 那样 PAGEOUT 等于白做。8fps 足够维持动画/网络状态，代价只是后台时 CPU 略动。
        let paused_throttle =
            render_paused && now.duration_since(last_frame) < Duration::from_millis(120);
        if dt_ms > 0.0 && stop_at.is_none() && !paused_throttle {
            last_frame = now;
            // 锁只在这一小段里持有：一旦持有跨过 task.run()，
            // 而 future 内部又要 lock 同一个 Player，就会自死锁。
            let mut p = player.lock().unwrap();
            // 长帧归因：伙伴出手/伤害数字/换字体这些"瞬间卡"到底是卡在
            // 逻辑帧（tick）还是渲染帧（render）。超过 120ms 才记一条，
            // 正常 24fps 下不会刷屏。
            let t0 = Instant::now();
            // 0.261205：给 tick 单独打标签，把「宿主线程」那 412MB 拆开。
            let _sxd_tick_tag = ruffle_core::alloc_tag::Guard::new(
                ruffle_core::alloc_tag::TAG_HOST_TICK,
            );
            p.tick(FloatDuration::from_millis(dt_ms));
            drop(_sxd_tick_tag);
            let tick_us = t0.elapsed().as_micros() as u64;
            TICK_US_TOTAL.fetch_add(tick_us, Ordering::Relaxed);
            TICK_ROUNDS.fetch_add(1, Ordering::Relaxed);
            let tick_ms = (tick_us / 1000) as u128;
            next_frame = now + p.time_til_next_frame();

            if let Some(audio) = <dyn Any>::downcast_mut::<AAudioAudioBackend>(p.audio_mut()) {
                audio.recreate_stream_if_needed();
            }

            // 暂停渲染时仍继续 tick —— 游戏逻辑与 TCP 连接保持活着，
            // 只是不再 present（Surface 已销毁，present 会失败）。
            // 旋钮每轮重读：改完下一轮生效，真机上做 0 / 33 的 A/B 不用重新编译。
            let min_frame_interval = Duration::from_millis(
                ruffle_common::tune::get(ruffle_common::tune::RENDER_MIN_INTERVAL)
                    .clamp(0, 100) as u64,
            );
            // 0.261204：**渲染策略**（旋钮 render.policy）。
            //
            // 0 = 按 needs_render（到 0.261203 为止的行为）：主城里 59fps，
            //     但其中约 60% 是重复帧 —— Ruffle 在派发 timer / 鼠标 / 键盘事件时都会
            //     置 needs_render，而神仙道挂了 ~100Hz 的定时器，于是「逻辑 24fps」
            //     被渲染成了 59fps，多出来的 35 帧画面完全一样。
            // 1 = **只在新逻辑帧渲染**：每个逻辑帧渲一次（主城 24fps、战报 ~17fps）。
            //     主城渲染侧 CPU 直接砍到约 40%。另加 100ms 心跳，防止
            //     「影片停了 / 只有鼠标事件」时永远等不到重绘。
            // 0.261323：渲染策略固定为「有新逻辑帧就渲染」（删 render.policy 旋钮）。
            let render_policy = 1i32;
            let logic_frames_now = ruffle_core::run_frame_count();
            let new_logic_frame = logic_frames_now != last_logic_frames;
            let want_render = if render_policy == 1 {
                new_logic_frame
                    || (p.needs_render() && last_present.elapsed() >= Duration::from_millis(100))
            } else {
                p.needs_render()
            };
            if !render_paused
                && (want_render || first_render)
                && last_present.elapsed() >= min_frame_interval
            {
                last_logic_frames = logic_frames_now;
                // 0.261478: 电影尺寸就绪后，把视口切成「按比例铺满」的内容尺寸。
                // 加载前 movie_width=0，这里会自动跳过；尺寸变化时再切。
                #[cfg(feature = "cpu_renderer")]
                {
                    static FIT_TICK: std::sync::atomic::AtomicU32 =
                        std::sync::atomic::AtomicU32::new(0);
                    if FIT_TICK.fetch_add(1, Ordering::Relaxed) % 30 == 0 {
                        // 0.261482：用 stage 尺寸而不是 movie 尺寸 —— 游戏会把舞台拉高来放底部功能栏，
                // 之前按 movie 尺寸适配就把这一条裁掉了（功能栏消失）。
                let (mw, mh) = {
                    let (sw, sh) = p.stage_size();
                    if sw > 0 && sh > 0 {
                        (sw, sh)
                    } else {
                        (p.movie_width(), p.movie_height())
                    }
                };
                        if mw > 0 && mh > 0 {
                            let cur = p.viewport_dimensions();
                            // 用「窗口尺寸」而不是当前视口做适配，否则会一轮轮越缩越小。
                            let win_w = WIN_W.load(Ordering::Relaxed) as u32;
                            let win_h = WIN_H.load(Ordering::Relaxed) as u32;
                            let (cw, ch) = fit_content(win_w, win_h, mw, mh);
                            if cw != cur.width || ch != cur.height {
                                p.set_viewport_dimensions(ViewportDimensions {
                                    width: cw,
                                    height: ch,
                                    scale_factor: cur.scale_factor,
                                });
                                log::info!(
                                    "SXDffle embed: 视口按内容适配 {}x{} -> {}x{}（舞台 {}x{}）",
                                    cur.width, cur.height, cw, ch, mw, mh
                                );
                            }
                        }
                    }
                }
                let t1 = Instant::now();
                // SXDffle：渲染阶段的分配（wgpu 缓冲、命令、上传暂存）
                let _sxd_tag = ruffle_core::alloc_tag::Guard::new(4);
                p.render();
                drop(_sxd_tag);
                // CPU fork：渲染完成后把帧缓冲写进窗口（Flash 的呈现路径）。
                #[cfg(feature = "cpu_renderer")]
                {
                    if let Some(cpu) = <dyn Any>::downcast_mut::<ruffle_render_cpu::CpuRenderBackend>(
                        p.renderer_mut(),
                    ) {
                        if let Some(w) = window.as_ref() {
                            present_cpu_frame(w.raw(), cpu);
                        }
                    }
                }
                let render_us = t1.elapsed().as_micros() as u64;
                last_render_us = render_us;
                RENDER_US_TOTAL.fetch_add(render_us, Ordering::Relaxed);
                let render_ms = (render_us / 1000) as u128;
                // SXDffle 0.261162：长帧阈值改成旋钮。
                let long_ms = 120u32
                    .clamp(30, 1000) as u128;
                if tick_ms + render_ms > long_ms {
                    let (gc_n, _) = p.gc_stats();
                    log::warn!(
                        "SXDffle 长帧: tick {}ms + render {}ms · GC {} 个 · 帧 #{}",
                        tick_ms,
                        render_ms,
                        gc_n,
                        frames.load(Ordering::Relaxed)
                    );
                }
                last_present = Instant::now();
                frames.fetch_add(1, Ordering::Relaxed);
                // 0.261360: frame time histogram (4ms buckets, tick+render).
                {
                    let frame_us = (tick_us + render_us) as u64;
                    let bucket = ((frame_us / 4000) as usize).min(255);
                    FRAME_HIST[bucket].fetch_add(1, Ordering::Relaxed);
                }
                if first_render {
                    log::info!("SXDffle embed: 首帧已渲染");
                    // 0.261356：机制自检一行打全，避免装到旧包还以为在测新机制。
                    log::info!(
                        "SXDffle embed: 机制自检 · 参数旋钮 {} 项 · 降采样 {} · 纹理预算 {}MB · GC slab {}KB · 回收节拍 1s",
                        ruffle_common::tune::DEFS.len(),
                        if ruffle_core::bitmap_data::has_downsample_code() { "仍存在" } else { "已删除" },
                        384,
                        ruffle_core::Player::gc_slab_bytes() / 1024
                    );
                    crate::crash::set_stage(7);
                }
                first_render = false;
            }

            if want_mi_sweep {
                want_mi_sweep = false;
                let before = rss_mb();
                unsafe { libmimalloc_sys::mi_collect(true) };
                let after = rss_mb();
                if before.saturating_sub(after) >= 32 {
                    log::info!(
                        "SXDffle embed: GC 后归还 RSS {}MB → {}MB（削 {}MB）",
                        before,
                        after,
                        before - after
                    );
                }
            }

            // ---- 紧急回收的增量切片 ----
            //
            // 每帧只做一片（50 万对象），60 片封顶；连续 3 片没有可回收的东西
            // 就提前收工。这样即使面对 1400 万临时对象，单帧也只多几十毫秒，
            // 进度条和游戏逻辑都不会被按住。
            if gc_slice_budget > 0 {
                gc_slice_budget -= 1;
                let (b, a) = p.pump_gc(500_000.0);
                if a >= b {
                    gc_slice_idle += 1;
                } else {
                    gc_slice_idle = 0;
                }
                if gc_slice_idle >= 3 {
                    gc_slice_budget = 0;
                }
                log::info!(
                    "SXDffle embed: 增量回收 {} → {} 个对象（剩余 {} 片）",
                    b,
                    a,
                    gc_slice_budget
                );
                if gc_slice_budget == 0 {
                    drop(p);
                    trim_memory("增量回收结束");
                    continue;
                }
            }

            // ---- 加载期 GC 泵 ----
            //
            // 战报加载时每帧新增十几万对象，而 20 秒一次的常态回收只能"事后"扫尾：
            // 等它跑起来，RSS 早已从 2GB 冲到 8GB，渲染线程连进度条都画不出来。
            // 这里改成每 250ms 给一小片预算（20 万对象），把回收摊进每帧，
            // 让存活对象数在增长过程中就被压住，而不是攒到两千万再一次性扫。
            //
            // 0.261203：**泵改成「按结果」驱动，不再只看对象数**。
            //
            // 0.261202 的真机日志（战报 6.5 分钟）：泵跑了约 1,368 批 = 3.5 次/秒，
            // 每次标 20 万对象，而绝大多数批是 1796078 -> 1796078（一个都没释放）——
            // 战报稳态所有对象都可达，扫完等于白扫。代价是实打实的：
            // 战报期 15.2% 的时间（59.2s / 390s）耗在 >100ms 的长帧里，其中 10 次超过 1 秒。
            //
            // 现在：只有「正在加载」或「上一批真的回收了东西」才按 250ms 继续泵；
            // 空转一退到 2 秒、连续两次空转就停，等对象数又涨 20 万（或重新进入加载）再恢复。
            // 0.261206：**预算从这里开始算**。上一帧的 tick + render 决定这一轮能花多少。
            sched.begin_frame(tick_us + last_render_us);
            let pump_loading = ruffle_core::sxd_watch::preload_depth() > 0;
            if pump_loading {
                gc_pump_dry = 0;
                if gc_pump_floor > 1_500_000 {
                    gc_pump_floor = 1_500_000;
                }
            }
            // 0.261240：**战后 10 秒平滑回收窗口**。
            //
            // 需求：战报结束后 10 秒内把内存收回战前，而且不能卡。
            // 239 的做法是「每 15 秒摘 40 部 + 最近 60 秒用过就不摘」——
            // 60 秒的保护期直接让 10 秒目标不可能实现。
            //
            // 这里改成**相对时间点**的判据 + 每 200ms 一批：
            //   · 战报结束那一刻记下 marker（秒）
            //   · 之后只要某个库「自 marker 起一次都没被要过角色」，就摘掉
            //   · 每 200ms 摘一批（25 部），10 秒 ≈ 50 批 ≈ 1250 部容量
            //   · 第 3 秒、第 7 秒各跑一次整堆 GC，第 10 秒归还内存并打一行总结
            if let Some((nb, nf)) = reclaim_window_tick(&mut p) {
                if nb > 0 || nf > 0 {
                    log::debug!("reclaim tick 摘 {} 部 / GC 收 {} 对象", nb, nf);
                }
            }
            // 0.261241：**空闲时的整堆 GC —— 主城 1.6GB 里有一大半是「没人催就不收」的垃圾**。
            //
            // 实测主城（238，10:08）：`GC 548 万对象 / 债务 0`。
            // 我们的回收是**债务驱动**的：没有分配就不欠债，不欠债就不回收。
            // 而 Flash 的 GC 是按时间和堆压力触发的。
            // 于是「停下来看风景」的时候，我们手里攥着几百万个已经死掉的对象。
            //
            // 这里补上：**空闲超过 1.5 秒且 RSS > 1.1GB 时，每 6 秒做一次整堆**。
            // 空闲时做整堆不会影响观感（本来就没在渲染新帧）。
            {
                static LAST_IDLE_GC: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                static IDLE_GC_DONE: std::sync::atomic::AtomicUsize =
                    std::sync::atomic::AtomicUsize::new(0);
                let idle_for = last_present.elapsed();
                let t = now_ms();
                let last = LAST_IDLE_GC.load(Ordering::Relaxed);
                if idle_for >= Duration::from_millis(1500)
                    && t.saturating_sub(last) >= 6000
                    && anon_mb_cached() > 1100
                {
                    LAST_IDLE_GC.store(t, Ordering::Relaxed);
                    let (b, a) = p.force_full_gc();
                    let n = b.saturating_sub(a);
                    IDLE_GC_DONE.fetch_add(1, Ordering::Relaxed);
                    if n > 10_000 {
                        log::info!(
                            "SXDffle embed: **空闲整堆 GC** {} → {} 个对象（收 {} 万 · 第 {} 次 · RSS {}MB）",
                            b, a, n / 10_000,
                            IDLE_GC_DONE.load(Ordering::Relaxed),
                            rss_mb()
                        );
                    }
                }
            }
            {
                let (c, _) = p.gc_stats();
                // 0.261213：**按「净增长速率」给额度，不再按绝对堆大小分档**。
                //
                // 前面两版的教训：
                //   208 固定 3ms      → 追不上分配，堆涨到 1805 万；
                //   209 三档 3/8/16ms → 一旦超过 600 万就给 16ms，结果堆**稳定卡在 600 万上下**
                //                       （阈值本身变成了新的平衡点，实测末态 660 万 vs 207 的 183 万）。
                //
                // 根本原因：用「绝对水位」当误差项，控制器只会在阈值附近收敛。
                // 正确做法是让**收集速率跟着分配速率走**：
                //
                //   净增长 = (对象数增量) / 经过时间
                //   本帧至少要收掉 1.5 倍的净增长（留 50% 余量把存量也慢慢压下去）
                //   额度 = 每秒要收的对象数 ÷ 帧率 × 单价
                //
                // 于是「分配快 → 收得多」「分配停 → 收得少」，没有魔法阈值。
                // 每 500ms 更新一次速率（太频繁会被单帧噪声带偏）。
                let now_i = Instant::now();
                if now_i.duration_since(gc_rate_at) >= Duration::from_millis(500) {
                    let dt = now_i.duration_since(gc_rate_at).as_secs_f64().max(0.05);
                    let delta = c as f64 - gc_rate_objs as f64;
                    gc_rate_per_sec = delta / dt; // 正 = 在涨；负 = 在缩
                    gc_rate_objs = c;
                    gc_rate_at = now_i;
                }
                // 余量 1.5；净增长为负时只做维护。
                let need_per_sec = (gc_rate_per_sec * 1.5).max(0.0);
                let frame_secs = ((tick_us + last_render_us) as f64 / 1e6).clamp(0.004, 0.2);
                let need_objs = need_per_sec * frame_secs;
                let ns_per_obj = sched.gc_ns_per_obj().max(30) as f64;
                // 0.261215：**先看引擎的周期相位**，再决定额度。
                //
                // `gc_phase`：0=Sleeping（一轮已结束）1=Marking 2=Marked 3=Sweeping。
                // 只要不是 0，说明上一轮还没走完 —— 必须继续给切片，否则那半轮标记
                // 会被不断新增的分配稀释，最后只能靠整堆兜底（一停 1~5 秒）。
                let phase = p.gc_phase();
                let mid_cycle = phase != 0 && phase != 255;
                // 额度 = 需要处理的对象数 × 单价；夹在 [300µs, 16ms]。
                let rate_allowance = ((need_objs * ns_per_obj / 1000.0) as u64).clamp(300, 16_000);
                // 0.261217：**按「目标周期时长」反算额度**，而不是拍一个毫秒数。
                //
                // 216 的日志暴露了真正的问题：
                //   11:26:59 phase=1（开始标记）→ 11:34:34 phase=3（才开始清扫）
                //   **一轮标记花了 7 分 35 秒**
                // 原因不是额度太小，而是额度被 `sched.remaining_us()` 卡死了：
                // 调度器的维护预算 = 帧工作 × 15%，16ms 的帧只有 2.4ms，其它维护还要分。
                // 于是 GC 每帧实际只拿到 ~1ms，一轮自然要跑几分钟。
                //
                // 正确的约束不是「每帧不超过帧长的百分之几」，而是「一轮要在 T 秒内走完」：
                //   一轮纯工作 = 堆对象数 × 单价
                //   每帧需要 = 一轮纯工作 / (T × 帧率)
                // 堆越大，自动给得越多；堆小了自动回落。T 取 8 秒。
                // 0.261218：**GC 调参到此为止，回到 207 的策略**。
                //
                // 六轮实验的完整账（同账号、同舞台）：
                //   208 固定 3ms      长帧 468  对象峰 1805 万
                //   209 三档 3/8/16   长帧 477  对象峰 1,342 万
                //   213 净增长速率    长帧 484  对象峰 1,342 万
                //   215 相位+12ms     长帧 635  对象峰   714 万
                //   216 相位+3ms      长帧 519  对象峰   886 万
                //   217 周期时长定律  长帧 730  对象峰   858 万
                //   207 整堆兜底      长帧 486  对象峰   462 万   ← 仍然最好
                //
                // 217 的日志还说明了一件事：
                //   `额度 1000µs · 实花 206µs` —— 只用了 20% 的额度就返回了。
                // 即 `pump_gc(n)` 根本不做 n 个对象对应的活。所以上限不在我们给多少，
                // 而在引擎的债务模型本身；那是一次比分段 GC 更深的改造。
                //
                // 结论：GC 路线冻结在 207 的策略，把力气转到「减少内存」上。
                let _ = rate_allowance;
                let _ = mid_cycle;
                let allowance: u64 = 2_000;
                let frame_heavy = false;
                let want = (pump_loading || gc_pump_dry < 2) && c > gc_pump_floor;
                if mid_cycle && phase != gc_last_phase {
                    log::info!("SXDffle embed: GC 周期进行中 phase={} 堆 {} 万", phase, c / 10000);
                }
                gc_last_phase = phase;
                if want && c > gc_pump_floor {
                    let slice = sched.gc_slice_objs(allowance);
                    let t_pump = Instant::now();
                    let (b, a) = p.pump_gc(slice);
                    let pump_us = t_pump.elapsed().as_micros().max(1) as u64;
                    sched.report_gc(slice as usize, pump_us);
                    gc_pump_batches += 1;
                    let pump_freed = b.saturating_sub(a);
                    if pump_freed == 0 {
                        gc_pump_dry += 1;
                        if gc_pump_dry >= 2 {
                            gc_pump_floor = c + 200_000;
                        }
                    } else {
                        gc_pump_dry = 0;
                    }
                    // 0.261214：**切片永远凑不满一轮**。
                    //
                    // 213 的日志：战报期堆停在 1342 万整整 10 分钟，而切片明细是
                    // `1583320 → 1583320`（一个都没减）。这不是「GC 偷懒」，
                    // 是「已死但还没被 sweep 的对象」堆在堆里 ——
                    // 增量回收需要连续 N 次调用才能走完一轮标记-清除，
                    // 而我们的调用节奏永远走不完。
                    //
                    // 207 之所以能把堆压回 180 万，靠的是每 20 秒的整堆 force_full_gc。
                    // 这里补上「兜底」：连续 8 轮切片都没让堆变小、且堆确实偏大时，
                    // 补一次整堆 GC。代价是一次几百毫秒到 1.5 秒的停顿，
                    // 但只在「堆已经失控」时发生，而不是每个周期都发生。
                    if c < gc_best {
                        gc_best = c;
                        gc_no_progress = 0;
                    } else {
                        gc_no_progress = gc_no_progress.saturating_add(1);
                    }
                    if gc_no_progress >= 8 && c > 2_000_000 {
                        let (fb, fa) = p.force_full_gc();
                        log::info!(
                            "SXDffle embed: GC 补整堆 {} → {}（切片连续 {} 轮无进展 · 堆 {} 万）",
                            fb,
                            fa,
                            gc_no_progress,
                            c / 10000
                        );
                        gc_no_progress = 0;
                        gc_best = fa;
                    }
                    // SXDffle：一轮 GC 真回收掉大量对象，说明刚才刚发生过大批释放 ——
                    // 此刻 mimalloc 手里必然多出一堆空闲页，是归还的最佳时机。
                    // 比「按 RSS 阈值盲调」精准得多：不浪费在没碎片的时刻，
                    // 也不会像 0.261105 那样因为退避而错过碎片的产生。
                    if b > a + 150_000 {
                        want_mi_sweep = true;
                    }
                    // 每 8 批（约 2 秒）记一次，避免日志本身成为负担
                    if gc_pump_batches % 64 == 1 {
                        log::info!(
                            "SXDffle embed: GC 切片 #{} {} → {} 个对象（额度 {}µs · 实花 {}µs · {:.0}ns/对象 · phase {} · 一轮预估 {:.1}s）",
                            gc_pump_batches,
                            b,
                            a,
                            allowance,
                            pump_us,
                            sched.gc_ns_per_obj(),
                            phase,
                            ((c as f64) * sched.gc_ns_per_obj() as f64) / 1e9
                        );
                    }
                }
            }
        }

        // ---- 每秒一次：冲击检测 ----
        //
        // 之前的采样周期是 5 秒，而战报加载 5 秒能涨 6GB：
        // 等采样发现时已经在 7~8GB，回收只是亡羊补牢。
        // 现在 1 秒采样、涨 400MB 就立刻回收，把触发点提前到 2~3GB。
        // 500ms 一次（原来 1 秒）：战报加载时 RSS 一秒能涨 1.5GB，
        // 1 秒的采样间隔会让阈值形同虚设 —— 上一次看到 3.5GB，
        // 下一次直接就是 5.2GB，中间那段没人管。
        if last_rss_check.elapsed() >= Duration::from_millis(500) {
            last_rss_check = Instant::now();
            let mb = rss_mb();

            if last_sample_mb > 0 && mb > last_sample_mb + 400 {
                log::warn!(
                    "SXDffle embed: RSS 1 秒内 {}MB → {}MB，转入增量回收",
                    last_sample_mb,
                    mb
                );
                // ---- 爆发快照 ----
                //
                // 崩溃发生在爆发后 5 秒内，15 秒的常规采样永远看不到现场。
                // 这里在「1 秒涨 400MB」的瞬间就把账摊开（最多 2 秒一次）：
                // 分档合计 / 大块 TOP / 映射 TOP / slab，一次性回答
                // 「这 6GB 到底是 GC 对象、大块缓冲，还是分配器攥着的页」。
                if last_burst_log.elapsed() >= Duration::from_secs(2) {
                    last_burst_log = Instant::now();
                    let stats = crate::alloc_bucket_stats();
                    let mut total = 0usize;
                    let mut parts: Vec<String> = Vec::new();
                    for (i, (bytes, count)) in stats.iter().enumerate() {
                        total += *bytes;
                        if *bytes >= 32 * 1024 * 1024 {
                            parts.push(format!(
                                "{}:{:.0}万/{}MB",
                                crate::ALLOC_BUCKET_LABELS[i],
                                *count as f64 / 10000.0,
                                bytes / (1024 * 1024)
                            ));
                        }
                    }
                    let (objs, heap_mb, mv_n, mv_b) = {
                        let p = player.lock().unwrap();
                        let (n, _) = p.gc_stats();
                        let (mn, mb2) = p.movie_resident_stats();
                        (n, 0.0f64, mn, mb2)
                    };
                    // 位图 CPU 像素：GC 堆统计看不到它，但经常是最大的单项。
                    let (bm_n, bm_b) = ruffle_core::bitmap::bitmap_data::bitmap_stats();
                    log::warn!(
                        "SXDffle embed: 爆发快照 RSS {}MB · 档位合计 {}MB · slab {}MB · GC {}万对象 · 位图 {}个/{}MB · SWF {}部/{}MB · {}",
                        mb,
                        // 档位按分配器看到的尺寸统计，slab 每块多算了 1MB 对齐余量
                        total.saturating_sub(ruffle_core::Player::gc_slab_bytes()) / (1024 * 1024),
                        ruffle_core::Player::gc_slab_bytes() / (1024 * 1024),
                        objs / 10000,
                        bm_n,
                        bm_b / (1024 * 1024),
                        mv_n,
                        mv_b / (1024 * 1024),
                        parts.join(" ")
                    );
                    let _ = heap_mb;
                    let top = crate::big_alloc_top(6);
                    if !top.is_empty() {
                        let line: Vec<String> = top
                            .iter()
                            .map(|(sz, tag, n)| format!(
                                "{}KB×{}[{}]",
                                sz / 1024,
                                n,
                                crate::TAG_LABELS.get(*tag as usize).copied().unwrap_or("?")
                            ))
                            .collect();
                        log::warn!("SXDffle embed: 爆发大块 TOP {}", line.join(" · "));
                    }
                    // 精确的「阶段归属」：块头带标签，合计应与 ≥64K 档位近似相等。
                    // 之前这张表一直是盲区（只认出 800MB / 实际 2.8GB），
                    // 现在换成块头记账，这一行才能当证据用。
                    {
                        let (tags, tag_total) = crate::alloc_tag_stats();
                        let mut tparts: Vec<String> = Vec::new();
                        for (i, b) in tags.iter().enumerate() {
                            let lb = crate::tag_bytes(i, *b);
                            if lb >= 8 * 1024 * 1024 {
                                tparts.push(format!(
                                    "{} {}MB",
                                    crate::TAG_LABELS[i],
                                    lb / (1024 * 1024)
                                ));
                            }
                        }
                        log::warn!(
                            "SXDffle embed: 爆发归属(≥64K) 合计 {}MB · {}",
                            tag_total / (1024 * 1024),
                            tparts.join(" · ")
                        );
                    }
                    let maps = mem_top_mappings(5);
                    if !maps.is_empty() {
                        let line: Vec<String> = maps
                            .iter()
                            .map(|(name, mb)| format!("{}={}MB", name, mb))
                            .collect();
                        log::warn!("SXDffle embed: 爆发映射 {}", line.join(" · "));
                    }
                }
                // 0.261090：不再整轮阻塞。
                //
                // 0.261087/089 的 96% 卡死就是这里：战报加载瞬间产生 1200 万个
                // 临时对象（GC 堆 1400 万），`force_full_gc` 一轮要 4~5 秒，
                // 连跑 5 轮 = 9.4 秒完全停住，游戏的 War.init 超时失败，
                // 单位全留在原点 —— 就是截图里"空擂台 + 都挤在左上角"。
                //
                // 改成把同样的活切成 40 片、每帧一片（80 万对象），
                // 单帧最多几十毫秒；RSS 的峰值不变，但界面一直在动。
                gc_slice_budget = 60;
                gc_slice_idle = 0;
            }

            // ---- mimalloc 强制归还（止血） ----
            //
            // GC 只负责回收「没人引用的对象」，回收完之后那些页仍然攥在
            // mimalloc 手里：战报加载时对象数在几百万上下剧烈增减，
            // size-class 页被撑开之后不会自己缩回去，RSS 就一路顶到 6.9GB 被系统杀。
            //
            // `mi_collect(true)` 会把所有线程堆里完全空闲的页还给内核。
            // 它要锁所有线程堆，单次可能几百毫秒到数秒 —— 之前不敢在加载期用，
            // 但现在的前提是「不还就 OOM」，卡一下远好于闪退。
            // 实测一次归还削掉 1083MB（5944 → 4861），说明 mimalloc 手里
            // 确实攥着大量完全空闲的页。阈值降到 3.6GB、冷却 8 秒，
            // 让它更早介入，把峰值压在系统上限以下，而不是等冲高再救。
            // 指数退避：连续几次归还都削不掉东西时，说明 mimalloc 手里
            // 已经没有空闲页了，再调就是每次白卡几百毫秒。
            // 实测 0.261103：第一次 5235 → 3889（削 1346MB），
            // 之后连调 9 次全是 0~2MB 的空转 —— 那 9 次卡顿完全是浪费。
            static MI_STATE: std::sync::Mutex<(Option<Instant>, u32, u64)> =
                std::sync::Mutex::new((None, 0, 0));
            static PAUSE_LOGGED: std::sync::atomic::AtomicBool =
                std::sync::atomic::AtomicBool::new(false);
            let mi_floor = 2000u64; // 0.261323：删 mi.collect.rss 旋钮
            if mb >= mi_floor {
                let (last, idle, last_mb) = MI_STATE
                    .lock()
                    .map(|g| *g)
                    .unwrap_or((None, 0, 0));
                // 关键：如果 RSS 比上次调用时又涨了 300MB 以上，说明**新的碎片还在产生**，
                // 此时绝不能退避 —— 0.261105 就栽在这里：空转 4 次后退避到 128 秒，
                // 期间 RSS 从 4426MB 冲到 7117MB 才被救回，等于退避把安全阀关掉了。
                // SXDffle 0.261168：重试门槛 300 → 100。
                //
                // 0.261165 的「空转 5 次暂停」在 167 上表现过头了：
                // RSS 稳定在 2.8G 时永远不 growing，`mi_collect` 一停到底，
                // 碎片就堆在那里（167 的 2799MB vs 164 的 2467MB）。
                // 涨 100MB 就重试一次，既不会每 32 秒空转，也不会永远不还。
                let growing = mb > last_mb + 100;
                let cooldown = if growing {
                    Duration::ZERO
                } else {
                    // 没在涨才退避，且最多 32 秒（128 秒太长，错过一次增长就是几 GB）
                    Duration::from_secs(8u64 << idle.min(2)) // 0.261323：删 mi.cooldown 旋钮
                };
                // SXDffle 0.261165：空转 5 次就停，别再锁线程堆做无用功。
                //
                // 164 实测：连续空转 29 次、每次削 0MB，还在每 32 秒跑一次。
                // `mi_collect(true)` 会锁住所有线程的堆遍历，是长帧的直接来源
                // （573 次长帧 / 11580 帧 = 5%）。既然削不动，就别再削了 ——
                // 只有 RSS 比上次又涨 300MB（`growing`）才重新启用。
                let paused = idle >= 5 && !growing;
                let due = !paused && last.map(|t| t.elapsed() >= cooldown).unwrap_or(true);
                if paused && !PAUSE_LOGGED.swap(true, Ordering::Relaxed) {
                    log::warn!(
                        "SXDffle embed: mimalloc 归还已暂停（连续空转 {} 次 · 削不动说明页里都有活块）· RSS {}MB",
                        idle,
                        mb
                    );
                }
                if !paused {
                    PAUSE_LOGGED.store(false, Ordering::Relaxed);
                }
                if due {
                    let before = rss_mb();
                    unsafe { libmimalloc_sys::mi_collect(true) };
                    let after = rss_mb();
                    let freed = before.saturating_sub(after);
                    let next_idle = if freed >= 64 || growing { 0 } else { idle + 1 };
                    if let Ok(mut g) = MI_STATE.lock() {
                        *g = (Some(Instant::now()), next_idle, mb);
                    }
                    log::warn!(
                        "SXDffle embed: mimalloc 强制归还 RSS {}MB → {}MB（削 {}MB · 连续空转 {}）",
                        before,
                        after,
                        freed,
                        next_idle
                    );
                }
            }
            last_sample_mb = mb;

            // ---- 每 5 秒的详细日志 ----
            // 15 秒一次（原来 5 秒）。
            //
            // 这一整块要遍历 GC 对象做分类统计、读 /proc/self/smaps 解析
            // 三千行映射表 —— 单次 30~120ms。在 8fps（每帧 125ms）的情况下，
            // 5 秒一次等于每 40 帧就有一帧被诊断吃掉，**测量本身在拖慢被测量的东西**。
            // 内存曲线的时间分辨率降到 15 秒完全够用，帧率却能拿回来几个点。
            let log_secs = 15u64;
            if last_rss_log.elapsed() >= Duration::from_secs(log_secs) {
                last_rss_log = Instant::now();

                // 回收「已解析完 + 45 秒没被查表、也没推进时间轴」的电影解压字节。
                //
                // SXDffle 0.261112：**默认关闭**。
                // 0.261111 在第一次战斗时硬崩（原生崩溃，RSS 只有 3745MB，不是 OOM），
                // 而这条路径是唯一新增的“会移动数据生命周期”的改动。
                // 原理上它也有无法覆盖的情形：一个 `stop()` 停在某帧的 clip 不推进时间轴、
                // 也不查库表，45 秒后字节被丢；游戏再 `play()`/`gotoAndPlay()` 时
                // 要从字节里读 Place 标签 —— 读到空，轻则丢子对象，重则崩。
                // 要安全地回收，必须先有“字节丢了还能从 httpcache 同步取回”的路径，
                // 那是下一阶段的事。这里先留开关，默认 0 = 不回收。
                // 这是第一次真正让战报内存掉下来：900 多部电影的解压字节
                // 挂在 movie_libraries 的键上，GC 碰不到，只有这里能动手。
                // SXDffle 0.261160：全部阈值改成运行时旋钮（菜单 → 调试 → 底层调试）。
                // `tune::get` 是线性查表 + 一次原子读，15 秒一次的路径完全够用。
                use ruffle_common::tune as t;
                {
                    let mut pl = player.lock().unwrap();
                    // 静止检测：全场 20 秒没有推进时间轴，说明没有动画在播
                    // （战报播放期间帧一直在走，不会命中），此时把 idle 降到 45 秒，
                    // 让「退回宗门 → 回收」的等待从 180 秒缩到 65 秒左右。
                    let quiet = ruffle_core::sxd_watch::idle_secs();
                    // 退回宗门后主时间轴一直在动（宗门待机动画就够），
                    // 「全场静止 20 秒」几乎不会成立，180 秒的闸门于是变成固定的三分钟等待。
                    // 内存已经偏高时不再等全局静止，按单片 90 秒没被用过就摘。
                    let rss_now = rss_mb();
                    // 分档：越接近系统上限，越不等「冷却」。
                    // 4.2GB 以上按 45 秒摘 —— 手机上 4.6GB 已经离 LMK 不远了，
                    // 宁可让「预载了但这一场没上场的单位」早点丢字节，
                    // 也不能等它把进程顶死。真机上如果出现「后出场的单位缺帧」，
                    // 说明 45 秒太激进，往回调到 60/75 即可（这行就是旋钮）。
                    // SXDffle 0.261151：字节已可重放，摘库不再担心「丢了就画不出」，
                    // 45/90 两档各收紧一档；180 那档保留，它管的是「真的很久没动」。
                    // SXDffle 0.261158：再多一档 3000MB。
                    //
                    // 实测 3423MB 落在「3500 以下」走了 180 秒那档，等于在最需要
                    // 回收的区间用了最保守的闸门 —— 20:41:52 之后一部都没摘。
                    // 0.261320：**统一回收判据**（删掉 RSS 四档 idle 阶梯）。
                    //
                    // 目标：判断可回收 → 5 秒内全部回收。所以判据只有一条：
                    // 该电影超过 5 秒没被使用（且不在播放）即可回收。
                    // 与 RSS 高低、场景、帧率全部无关。
                    let idle: u32 = 5;
                    // SXDffle 0.261145：窗口解压上线后，「丢字节」变成可逆操作 ——
                    // 下次读 tag 会从压缩字节重放回来。所以内存一高就先把解压窗口丢掉，
                    // 不动库表（角色 / 纹理 / 时间轴都留着），比等 45 秒再摘库安全得多。
                    //
                    // 判据只看 `last_active`：正在播的部每帧都会推进时间轴，
                    // 不会被误伤；加载完但在后台待命的部 2~10 秒后就放掉。
                    // 0.261320：逐出同样只有一条判据（5 秒未使用），不再按 RSS 分档。
                    let ev_idle: u32 = 5;
                    let (en, eb, idle_ev) = {
                        let (n, b) = pl.evict_resident_data(ev_idle);
                        (n, b, ev_idle)
                    };
                    // SXDffle 0.261158：孤儿窗口 —— 库表项已经被 `sweep_idle_movies`
                    // 删掉、但 MovieClip 还挂在显示列表上的那批存储。
                    // 它们不在 `known_movies()` 里，上面的逐出路径永远够不着。
                    if true {
                        let (on, ob) = ruffle_common::swf_store::evict_orphan_stores();
                        if ob > 0 {
                            log::info!(
                                "SXDffle embed: 孤儿窗口逐出 {} 部 / {}MB（不在库表里的残留窗口 · RSS {}MB）",
                                on,
                                ob / (1024 * 1024),
                                rss_now
                            );
                        }
                    }
                    // SXDffle 0.261198：**手动清理一次**（旋钮 `cleanup.now`，置 1 触发，跑完自动归 0）。
                    //
                    // 目的：回答「战报打完后那 1.1GB 里有多少是真能回收的」。
                    // 四步各自打 RSS，谁有效一眼看出来：
                    //   ① 丢全部解压窗口（可逆，下次读 tag 会重放）
                    //   ② 摘掉空闲 10 秒以上的库（会丢角色/纹理，游戏再要就重载）
                    //   ③ 全量 GC（mark/sweep 190 万对象，可能卡几百毫秒）
                    //   ④ mimalloc purge（把空闲页还给内核）
                    // 0.261200：**战后自动催一次完整 GC**。
                    //
                    // 证据（0.261199 那份日志，16:07）：从战报回主城后 RSS 停在 2,725MB
                    // **四分半纹丝不动**，kgsl 736MB（战前 89MB）。
                    // 而 0.261198 那份日志里手动点四次 cleanup.now 之后 kgsl 一路掉到 420MB ——
                    // 起作用的就是里面那一步 force_full_gc()：战报的 BitmapData 回主城后已经不可达，
                    // 但普通 collect_debt 的债务额度到不了这个深度，那些 GPU 纹理就一直挂在 kgsl 里。
                    //
                    // 这里补上自动化：RSS 高 + 不在加载期 + 离上次 20 秒以上，
                    // 用**分次版**（每次约 1/4，卡顿 250ms 级而不是 1 秒）跑，最多 4 次 = 一轮。
                    // RSS 落回水位以下就把计数清零，下次高了再来。
                    // 0.261324：**GC 唯一策略（分配量驱动）**。
                    //
                    //   每帧预算(ms) = 本帧新分配对象数 × 2µs，上限 6ms；
                    //   信号来自 gc-arena 的**累计分配计数**（真实分配，不受「分配后立即释放」影响）。
                    //
                    // 删除项：RSS 水位、单帧工作 <25ms、最近 1.2s 无 SWF 载入、20 秒节奏、
                    //        8 片退避、120万/180万 分档 —— 全部场景判据与阈值。
                    {
                        use std::sync::atomic::{AtomicUsize, Ordering as AO};
                        static LAST_ALLOC: AtomicUsize = AtomicUsize::new(0);
                        let alloc_now = pl.gc_allocated();
                        let prev = LAST_ALLOC.swap(alloc_now, AO::Relaxed);
                        let newly = alloc_now.saturating_sub(prev);
                        let budget_ns = ((newly as f64) * 2_000.0) as u64;
                        let budget_ns = budget_ns.min(6_000_000).max(if pl.gc_phase() != 0 {
                            1_000_000
                        } else {
                            0
                        });
                        if budget_ns >= 200_000 {
                            let slice = sched.gc_slice_objects(budget_ns);
                            let t_gc = std::time::Instant::now();
                            let (b, a) = pl.pump_gc(slice);
                            let gc_us = t_gc.elapsed().as_micros().max(1) as u64;
                            sched.report_gc(slice as usize, gc_us);
                            let freed = b.saturating_sub(a);
                            if freed > 0 {
                                log::info!(
                                    "SXDffle embed: GC 切片（本帧新分配 {} · 预算 {:.2}ms · 实耗 {}µs）对象 {} → {}（-{}）",
                                    newly,
                                    budget_ns as f64 / 1_000_000.0,
                                    gc_us,
                                    b,
                                    a,
                                    freed
                                );
                            }
                        }
                    }
                    if eb > 0 {
                        let big = eb as i64
                            >= 64 * 1024 * 1024;
                        // 0.261208：原来这里是 pl.force_full_gc() —— **整堆 mark/sweep**。
                        // 逐出 328MB 解压窗口的那一轮正好撞上战报重场景，实测单帧 7985ms。
                        // 现在只出一片预算内的量，剩下的交给每帧的切片继续消化。
                        let (gb, ga) = if big && sched.remaining_us() > 100 {
                            let slice = sched.gc_slice_objects(3_000);
                            let t_gc = std::time::Instant::now();
                            let (b, a) = pl.pump_gc(slice);
                            let us = t_gc.elapsed().as_micros().max(1) as u64;
                            sched.report_gc(slice as usize, us);
                            (b, a)
                        } else {
                            (0, 0)
                        };
                        log::info!(
                            "SXDffle embed: 逐出解压窗口 {} 部 / {}MB（idle {}s · RSS {}MB{}{}）",
                            en,
                            eb / (1024 * 1024),
                            idle_ev,
                            rss_now,
                            if big {
                                " · 大额逐出，立即 GC"
                            } else {
                                ""
                            },
                            if big {
                                format!(" · 对象 {} → {}", gb, ga)
                            } else {
                                String::new()
                            }
                        );
                        if big {
                            unsafe { libmimalloc_sys::mi_collect(true) };
                        }
                    }
                    // 0.261426：**高压力下的主动回收**（战斗峰值实验）。
                    //
                    // 425 战斗峰值 4,164MB = kgsl 1,450 + rw-p 1,170 + mimalloc 983 + 文件 164。
                    // 其中 rw-p 里约 550MB 是 350 部电影的解压窗口 —— 战斗期它们都在 5 秒
                    // 内被用过（逐出判据不触发），但同一时刻真正在画的只有少数几部。
                    //
                    // 这里在 RSS > 3000MB 时每 10 秒做一次「全量丢窗口 + 全量 GC」，
                    // 用 try_lock 避免卡渲染线程；记录前后 RSS 与耗时，用数据判断
                    // 这刀能砍多少、代价多大。
                    {
                        static LAST_FORCE: std::sync::Mutex<Option<std::time::Instant>> =
                            std::sync::Mutex::new(None);
                        if rss_now > 3000 {
                            let due = match LAST_FORCE.lock() {
                                Ok(g) => match *g {
                                    Some(t) => t.elapsed() >= std::time::Duration::from_secs(10),
                                    None => true,
                                },
                                Err(_) => true,
                            };
                            if due {
                                if let Ok(mut g) = LAST_FORCE.lock() {
                                    *g = Some(std::time::Instant::now());
                                }
                                let before = rss_mb();
                                let t0 = std::time::Instant::now();
                                // 427：这里已经有 pl（本线程持有的 player 锁），不能用 try_lock ——
                                // 战斗中渲染线程频繁持锁，try_lock 基本拿不到（426 实战一条日志都没有）。
                                // 也不在这里做 force_full_gc：全量 mark/sweep 几百毫秒会造成可见卡顿，
                                // 窗口丢掉后普通 GC 会自然回收。
                                let evicted = pl.evict_all_windows();
                                let cost = t0.elapsed().as_millis();
                                let after = rss_mb();
                                if true {
                                    log::warn!(
                                        "SXDffle embed: 高压回收 丢窗口 {} 部/{}MB · RSS {}MB → {}MB（{}ms）",
                                        evicted.0,
                                        evicted.1 / (1024 * 1024),
                                        before,
                                        after,
                                        cost
                                    );
                                }
                            }
                        }
                    }
                    // SXDffle 0.261158：idle 判据失效时的兜底全量逐出。
                    //
                    // 实测 20:41:52 之后 `逐出解压窗口` 再没出现过，而 RSS 一直
                    // 3423MB、`[anon rw-p]` 380MB —— 正好是 349 部电影已解压的窗口。
                    // 说明「时间戳反映真实使用」这个前提不成立（游戏侧只要定期扫一遍
                    // 全部 ApplicationDomain，`last_store_use` 就会被整批刷新）。
                    //
                    // 连续 4 个周期（约 60 秒）都逐不出东西、RSS 还 ≥ 3200 时，
                    // 直接丢掉除根 SWF 外的全部解压窗口。虚拟地址不变，
                    // 下次读 tag 由 `SwfStore::ensure()` 自动重放补回来。
                    static EVICT_STALL: std::sync::atomic::AtomicU32 =
                        std::sync::atomic::AtomicU32::new(0);
                    let mut did_fallback = false;
                    let stall_target = 3u32;
                    if eb == 0 {
                        let stalled = EVICT_STALL.fetch_add(1, Ordering::Relaxed) + 1;
                        if stalled >= stall_target {
                            EVICT_STALL.store(0, Ordering::Relaxed);
                            let (an, ab) = pl.evict_all_windows();
                            if ab > 0 {
                                // 注意：这里不 drop(pl) —— 这段在一个每帧循环里，
                                // 用 `continue` 跳过后续逻辑会连带跳过渲染。
                                // mi_collect 全程持 player 锁约几十毫秒，15 秒一次可接受。
                                let (gb, ga) = pl.force_full_gc();
                                unsafe { libmimalloc_sys::mi_collect(true) };
                                log::warn!(
                                    "SXDffle embed: 兜底全量逐出 {} 部 / {}MB（idle 判据连续 {} 轮为 0 · RSS {}MB → {}MB · GC {} → {}）",
                                    an,
                                    ab / (1024 * 1024),
                                    stalled,
                                    rss_now,
                                    rss_mb(),
                                    gb,
                                    ga
                                );
                                did_fallback = true;
                            }
                        }
                    } else {
                        EVICT_STALL.store(0, Ordering::Relaxed);
                    }
                    // SXDffle 0.261159：每 15 秒跑一小口完整 GC（1/4 轮）。
                    //
                    // 0.261158 实测：每 30 秒一次 `force_full_gc` 能减 12~33 万个对象，
                    // 但一次要在 190 万对象上跑完整 mark/sweep，卡 1 秒。
                    // 改成每轮都调 `force_full_gc_budgeted`（1/4 债务），
                    // 四次凑成一轮，卡顿摊到 250ms 级，回收节奏反而快一倍。
                    // 0.261206：这里原来是每 15 秒一次 force_full_gc_budgeted()（1/4 轮）。
                    // 实测它在战报期就是那些 300~900ms 长帧的主要来源 ——
                    // 「分次」只把一次大停顿拆成四次，尺度仍然跟着堆走（190 万对象约 250ms/次）。
                    // 现在统一走时间预算切片：每帧最多 3ms，切到预算用完为止，
                    // 节奏由 Sched 的单价 EWMA 决定，堆再大也不会一次卡住。
                    let (gb, ga) = if did_fallback {
                        (0, 0)
                    } else if sched.remaining_us() > 100 {
                        let slice = sched.gc_slice_objects(3_000);
                        let t_gc = std::time::Instant::now();
                        let (b, a) = pl.pump_gc(slice);
                        let us = t_gc.elapsed().as_micros().max(1) as u64;
                        sched.report_gc(slice as usize, us);
                        (b, a)
                    } else {
                        (0, 0)
                    };
                    if gb > ga {
                        log::info!(
                            "SXDffle embed: 分次 GC {} → {}（-{} 个对象 · RSS {}MB）",
                            gb,
                            ga,
                            gb - ga,
                            rss_now
                        );
                    }
                    // SXDffle 0.261171：摘库总开关（默认关）。
                    //
                    // 168/169 连续两版「退出战报后演武场不弹」，唯一会改变游戏行为的
                    // 就是这一步：清空角色表之后，游戏再想从那个库 new 一个界面，
                    // `getDefinition` 返回 null —— 不报错、不崩溃、界面就是不出现。
                    // 先关掉换回功能，确认之后再设计安全的摘库（只摘 unload 过的 + 记 URL）。
                    let sweep_on = true;
                    {
                        static NOTED: std::sync::atomic::AtomicBool =
                            std::sync::atomic::AtomicBool::new(false);
                        if !sweep_on && !NOTED.swap(true, Ordering::Relaxed) {
                            log::warn!(
                                "SXDffle embed: 摘库已关闭（sweep.enable=0）—— 只逐出字节，不动角色表；要找回内存可在底层调试里打开"
                            );
                        }
                    }
                    let (sn, sb) = if did_fallback || !sweep_on {
                        (0, 0)
                    } else {
                        pl.sweep_idle_movies(idle)
                    };
                    // SXDffle 0.261158：一部都没摘时，把「卡在哪一步」打出来。
                    // 0.261171：摘库关掉时不打，免得每 15 秒刷一行误导人的「全部跳过」。
                    if sn == 0 && sweep_on && !did_fallback {
                        let (cand, skip_nl, skip_hot) =
                            ruffle_core::loader_stats::take_sweep_skip_stats();
                        if cand > 0 {
                            log::info!(
                                "SXDffle embed: 摘库候选 {} 部全部跳过（未 loaded {} / 仍热 {} · idle {}s · RSS {}MB）",
                                cand,
                                skip_nl,
                                skip_hot,
                                idle,
                                rss_now
                            );
                        }
                    }
                    // SXDffle 0.261149：摘完库立刻把 GC 跑完，别等泵。
                    //
                    // 库摘掉了只是「表项没了」，204 部电影的角色表 / Shape /
                    // BitmapHandle 还得等 GC 回收、再等 mimalloc 还页。
                    // 实测这段延迟有 5 分钟（11:03 摘 204 部 → 11:06 才降到 3.1GB），
                    // 而 PC 端退出战报 3 秒就回到常态 —— 差的就是这一下。
                    if sn > 0 {
                        // 一次完整 mark/sweep。摘库是低频事件（几十秒一次），
                        // 卡 1 秒换掉 5 分钟的迟缓，值。
                        let (gb, ga) = pl.force_full_gc();
                        drop(pl);
                        unsafe { libmimalloc_sys::mi_collect(true) };
                        log::info!(
                            "SXDffle embed: 摘除闲置电影库 {} 部 / {}（字节+角色+纹理）+ 立即回收（idle {}s · 静止 {}s · RSS {}MB → {}MB · GC 对象 {} → {}）· 例：{}",
                            sn,
                            if sb == 0 {
                                "字节已提前逐出".to_string()
                            } else {
                                format!("{}MB", sb / (1024 * 1024))
                            },
                            idle,
                            quiet,
                            rss_now,
                            rss_mb(),
                            gb,
                            ga,
                            ruffle_core::last_pruned_urls().join(", ")
                        );
                    } else {
                        drop(pl);
                    }
                }
                const RELEASE_COLD_SWF_IDLE_SECS: u32 = 20; // 只对「无时间轴角色」的电影生效
                if RELEASE_COLD_SWF_IDLE_SECS > 0 {
                    let pl = player.lock().unwrap();
                    let (rn, rb) = pl.release_cold_movie_data(RELEASE_COLD_SWF_IDLE_SECS);
                    drop(pl);
                    if rn > 0 {
                        log::info!(
                            "SXDffle embed: 回收冷电影字节 {} 部 / {}MB",
                            rn,
                            rb / (1024 * 1024)
                        );
                    }
                }
                // 分项统计：GC 存活对象数 + BitmapData 的 CPU 像素字节。
                // 两者合起来能回答"这 3.6GB 到底是对象泄漏还是位图数据"。
                let (gc_count, gc_debt, obj_top, (so_count, str_count), heap) = {
                    let p = player.lock().unwrap();
                    let (c, d) = p.gc_stats();
                    (c, d, p.object_stats_top(6), p.alloc_counters(), p.heap_bytes())
                };
                // GC 堆真实字节：live = 分配 - 释放。
                // 和 RSS 一比就能判断内存是在活对象上、还是在分配器碎片上。
                let (heap_alloc, heap_free, heap_live_objs) = heap;
                let heap_live = heap_alloc.saturating_sub(heap_free);
                let avg = if heap_live_objs > 0 {
                    heap_live / heap_live_objs
                } else {
                    0
                };
                log::info!(
                    "SXDffle embed: GC slab {}MB（存活；已归还 {}MB，峰值 {}MB）",
                    ruffle_core::Player::gc_slab_bytes() / (1024 * 1024),
                    ruffle_core::Player::gc_slab_reclaim_stats().1 / (1024 * 1024),
                    ruffle_core::Player::gc_slab_reclaim_stats().0 / (1024 * 1024)
                );
                log::info!(
                    "SXDffle embed: GC 堆 存活 {}MB（对象 {} 个 · 平均 {}B）· 累计分配 {}MB / 释放 {}MB",
                    heap_live / (1024 * 1024),
                    heap_live_objs,
                    avg,
                    heap_alloc / (1024 * 1024),
                    heap_free / (1024 * 1024)
                );
                // 存活对象按尺寸分桶。1800 万对象到底是什么，看这一行。
                {
                    let (hist, labels) = ruffle_core::Player::gc_size_histogram();
                    let top: Vec<(&str, usize)> = hist
                        .iter()
                        .zip(labels.iter())
                        .filter(|(n, _)| **n > 1000)
                        .map(|(n, l)| (*l, *n))
                        .collect();
                    if !top.is_empty() {
                        let line: Vec<String> =
                            top.iter().map(|(l, n)| format!("{}:{}万", l, n / 10000)).collect();
                        log::info!("SXDffle embed: GC 对象尺寸 {}", line.join(" · "));
                    }
                }
                // 存活字符串：字符缓冲是普通堆分配，GC 堆字节统计看不到它。
                // 这是「1681MB mimalloc 里只有 172MB 是 GcBox」的第一嫌疑。
                // 0.261235：**64K-256K 档的标签归属**。
                //
                // 222 的碎片账里 `64K-256K +237MB` 是最大一档，比 GC slab 的浪费还多。
                // 这一档的块是谁分配的？`alloc_bucket_tag_stats` 已经按 (档位, 标签) 记了，
                // 只是一直没人打印。
                {
                    let btag = crate::alloc_bucket_tag_stats();
                    let bucket = 6usize; // labels[6] = "64K-256K"
                    let mut tv: Vec<(usize, usize)> = (0..btag[bucket].len())
                        .map(|t| (t, btag[bucket][t]))
                        .filter(|(_, b)| *b >= 8 * 1024 * 1024)
                        .collect();
                    tv.sort_by(|a, b| b.1.cmp(&a.1));
                    if !tv.is_empty() {
                        let parts: Vec<String> = tv
                            .iter()
                            .take(5)
                            .map(|(t, b)| format!("{} {}MB", crate::TAG_LABELS[*t], b / (1024 * 1024)))
                            .collect();
                        log::info!("SXDffle embed: 64K-256K 归属 {}", parts.join(" · "));
                    }
                }
                // 按大小档位的存活字节：直接回答"1.2GB 是小对象还是巨块"。
                {
                    let stats = crate::alloc_bucket_stats();
                    let mut parts: Vec<String> = Vec::new();
                    let mut total = 0usize;
                    for (i, (bytes, count)) in stats.iter().enumerate() {
                        total += *bytes;
                        if *count > 0 {
                            parts.push(format!(
                                "{}:{}个/{}MB",
                                crate::ALLOC_BUCKET_LABELS[i],
                                count,
                                bytes / (1024 * 1024)
                            ));
                        }
                    }
                    // SXDffle 0.261155：账面 vs 物理。
                    //
                    // GC slab 为了 1MB 对齐按 2MB 向系统申请，档位按 layout.size
                    // 记账，所以 slab 那一档是账面值的两倍。`alloc_tag_stats`
                    // 已经做过换算，直接把它减掉就是物理近似值。
                    let (tag_bytes, _) = crate::alloc_tag_stats();
                    // 注意：tag_bytes[12] 是 **账面**（slab 按 2MB 记账）。
                    // 物理只有一半，所以虚增量 = 账面/2。
                    // 0.261155 直接减账面，把 446MB 多减了，导致「物理」偏小。
                    let slab_face = tag_bytes[12];
                    // SXDffle 0.261164：修正物理值。
                    //
                    // `tag_bytes[12]` 是**账面**：每个 slab 向系统要 2MB（1MB 对齐 +
                    // 1MB 数据），分配器只看到 layout.size = 2MB。
                    // 0.261155 起按「账面 / 2」当物理值，但那假设「2MB 申请只占 1MB 物理」——
                    // 实际 `SLAB_LIVE` 统计的是**真实申请到的 slab 字节**（每块 1MB），
                    // 而 1MB 数据段是会被写满的，物理也是 1MB。
                    //
                    // 实测 161：`GC slab 206MB（存活）` 而账面 824MB。
                    // 账面/2 = 412MB，比真实的 206MB 高估了整整一倍，
                    // 连带把「物理堆」也高估了 206MB —— 这是「碎片 287MB」算错的根源。
                    let (slab_live, _slab_reclaimed) = ruffle_core::Player::gc_slab_reclaim_stats();
                    let slab_physical = slab_live.min(slab_face);
                    // 0.261393：slab 改走 mmap 后，`tag_bytes[12]`（账面）恒为 0，
                    // 因为 slab 不再经过 mimalloc、也不会触发 `slab_hook` 记账。
                    // 这时要把 `slab_live` 加回物理堆，否则「分配器碎片」会凭空多出
                    // 一整个 slab 的量（约 200MB），把这一版的对比数据全部带偏。
                    let phys = if slab_face == 0 {
                        total.saturating_add(slab_physical)
                    } else {
                        total.saturating_sub(slab_face.saturating_sub(slab_physical))
                    };
                    // SXDffle 0.261163：历史最低水位 + 差值最大的三档。
                    //
                    // 这是回答「战斗资源到底回没回来」最直接的一行：
                    // 进游戏时物理堆约 1.1GB，打完一场变 2.3GB，中间那 1.2GB
                    // 就是战报留下的东西。只看总 RSS 看不出「哪一档在涨」，
                    // 所以这里把「相对历史最低」的增量按档位排出来。
                    static MIN_PHYS: std::sync::atomic::AtomicUsize =
                        std::sync::atomic::AtomicUsize::new(usize::MAX);
                    static MIN_BUCKETS: std::sync::Mutex<[(u64, u64); crate::ALLOC_BUCKETS]> =
                        std::sync::Mutex::new([(0, 0); crate::ALLOC_BUCKETS]);
                    let prev_min = MIN_PHYS.load(Ordering::Relaxed);
                    let mut delta_note = String::new();
                    if phys < prev_min {
                        MIN_PHYS.store(phys, Ordering::Relaxed);
                        if let Ok(mut g) = MIN_BUCKETS.lock() {
                            for (i, (b, c)) in stats.iter().enumerate() {
                                g[i] = (*b as u64, *c as u64);
                            }
                        }
                    } else if prev_min != usize::MAX {
                        let base_mb = prev_min / (1024 * 1024);
                        let mut diffs: Vec<(usize, i64)> = Vec::new();
                        if let Ok(g) = MIN_BUCKETS.lock() {
                            for (i, (b, _)) in stats.iter().enumerate() {
                                let d = (*b as i64 - g[i].0 as i64) / (1024 * 1024);
                                if d.abs() >= 8 {
                                    diffs.push((i, d));
                                }
                            }
                        }
                        diffs.sort_by_key(|(_, d)| -d.abs());
                        let top: Vec<String> = diffs
                            .iter()
                            .take(3)
                            .map(|(i, d)| {
                                format!("{} {:+#}MB", crate::ALLOC_BUCKET_LABELS[*i], d)
                            })
                            .collect();
                        if !top.is_empty() {
                            delta_note = format!(
                                "（历史最低 {}MB · 多 {}MB：{}）",
                                base_mb,
                                phys / (1024 * 1024) - base_mb,
                                top.join(" / ")
                            );
                        } else {
                            delta_note = format!(
                                "（历史最低 {}MB · 多 {}MB）",
                                base_mb,
                                phys / (1024 * 1024) - base_mb
                            );
                        }
                    }
                    // SXDffle 0.261169：把「分配器碎片」直接算出来。
                    //
                    // 这是这一版最重要的一行数字：
                    //   匿名内存 − 物理堆 = 已经向系统要了、但没有任何活对象在用的页。
                    //
                    // 168 实测：匿名 2225MB、物理堆 1569MB → **656MB 在分配器手里空转**。
                    // 它不是泄漏（对象确实都释放了），而是 mimalloc 按 4MB segment
                    // 管理，每个 segment 里只要还剩一个活对象就整段还不掉。
                    // 这个数字不降下来，调任何回收阈值都不会有本质变化。
                    let (_, anon_now, _) = mem_smaps_mb_cached();
                    let phys_mb = phys / (1024 * 1024);
                    let frag_mb = anon_now.saturating_sub(phys_mb as u64);
                    log::info!(
                        "SXDffle embed: 堆分配档位 合计 {}MB（账面）· {}MB（物理，扣除 slab 对齐虚增 {}MB · slab 实际 {}MB）· 分配器碎片≤{}MB（匿名 {} − 物理堆 {}）{}· {}",
                        total / (1024 * 1024),
                        phys_mb,
                        slab_face.saturating_sub(slab_physical) / (1024 * 1024),
                        slab_physical / (1024 * 1024),
                        frag_mb,
                        anon_now,
                        phys_mb,
                        delta_note,
                        parts.join(" · ")
                    );

                    // SXDffle 0.261155：中等块（1K~64K）按标签拆开。
                    // 常态这 250MB 一直是个黑洞：知道尺寸、不知道主人。
                    let cross = crate::alloc_bucket_tag_stats();
                    let mut detail: Vec<String> = Vec::new();
                    for b in 3..crate::ALLOC_BUCKETS {
                        let mut items: Vec<(usize, usize)> = (0..crate::TAG_COUNT)
                            .map(|t| (t, cross[b][t]))
                            .filter(|(_, v)| *v >= 1024 * 1024)
                            .collect();
                        if items.is_empty() {
                            continue;
                        }
                        items.sort_by(|a, c| c.1.cmp(&a.1));
                        items.truncate(3);
                        let seg: Vec<String> = items
                            .iter()
                            .map(|(t, v)| format!("{}{}MB", crate::TAG_LABELS[*t], v / (1024 * 1024)))
                            .collect();
                        detail.push(format!("{}: {}", crate::ALLOC_BUCKET_LABELS[b], seg.join("/")));
                    }
                    if !detail.is_empty() {
                        // SXDffle 0.261167：带上漂移计数。漂移多说明这张表只能看趋势。
                        log::info!(
                            "SXDffle embed: 中块明细 {}（标签漂移 {} 次）",
                            detail.join(" · "),
                            crate::tag_drift_count()
                        );
                        // SXDffle 0.261169：小对象（≤1KB）采样归因。
                        //
                        // 这一档有 300 万个 / 330MB，之前永远是「其他」——
                        // 没有块头、也看不出是谁。现在 1/64 抽样记住标签，
                        // 乘以 64 就是估算值（误差 ±5%，足够判断方向）。
                        let (hits, per) = crate::small_sample_stats();
                        let total: usize = per.iter().sum();
                        if hits > 0 && total > 0 {
                            let mut v: Vec<(usize, usize)> =
                                per.iter().enumerate().map(|(i, b)| (i, *b)).collect();
                            v.sort_by_key(|(_, b)| std::cmp::Reverse(*b));
                            let parts: Vec<String> = v
                                .iter()
                                .take(6)
                                .filter(|(_, b)| *b >= 256 * 1024)
                                .map(|(i, b)| {
                                    format!(
                                        "{} ~{}MB",
                                        ruffle_common::alloc_tag::NAMES[*i],
                                        b * 64 / (1024 * 1024)
                                    )
                                })
                                .collect();
                            log::info!(
                                "SXDffle embed: 小对象采样(1/64) ≤1K 估算 {}MB（样本 {} 个 · 平均 {}B）· {}",
                                total * 64 / (1024 * 1024),
                                hits,
                                total / hits.max(1),
                                parts.join(" · ")
                            );
                        }
                    }
                }
                // [SXDffle 0.261178 临时下线：内存动向块]
                // SXDffle 0.261179：内存动向（重写版）。
                //
                // 旧版用 `static LAST: Mutex<Option<[i64; N]>>` + 闭包，
                // 在 TAG_COUNT 从 13 改到 14 之后，**整段之后的代码被编译器
                // 从产物里整个丢掉**（不是警告，是静默消失：库盘点/帧阶段/
                // 纹理归属/离屏纹理池 全部不在 .so 里）。
                // 换成定长数组 + 简单循环，绕开那条路径。
                {
                    const N: usize = 14;
                    static LAST: std::sync::Mutex<[i64; N]> =
                        std::sync::Mutex::new([i64::MIN; N]);
                    static INIT: std::sync::atomic::AtomicBool =
                        std::sync::atomic::AtomicBool::new(false);
                    let (cur_t, _) = crate::alloc_tag_stats();
                    let mut out = String::new();
                    if let Ok(mut last) = LAST.lock() {
                        let first = !INIT.swap(true, std::sync::atomic::Ordering::Relaxed);
                        if !first {
                            let mut best: [(usize, i64); 5] = [(0, 0); 5];
                            for i in 0..N.min(cur_t.len()) {
                                let v = cur_t[i] as i64 - last[i];
                                if v.abs() < 8 * 1024 * 1024 {
                                    continue;
                                }
                                for k in 0..5 {
                                    if v.abs() > best[k].1.abs() {
                                        best[k] = (i, v);
                                        break;
                                    }
                                }
                            }
                            best.sort_by_key(|(_, v)| -v.abs());
                            let mut parts: Vec<String> = Vec::new();
                            for (i, v) in best.iter() {
                                if *v != 0 && parts.len() < 5 {
                                    parts.push(format!(
                                        "{:+#}MB {}",
                                        v / (1024 * 1024),
                                        ruffle_common::alloc_tag::NAMES[*i]
                                    ));
                                }
                            }
                            out = if parts.is_empty() {
                                "无显著变化".to_string()
                            } else {
                                parts.join(" · ")
                            };
                        }
                        for i in 0..N.min(cur_t.len()) {
                            last[i] = cur_t[i] as i64;
                        }
                    }
                    if !out.is_empty() {
                        log::info!("SXDffle embed: 内存动向（距上次详细采样）{}", out);
                    }
                }
                let (swf_n, swf_comp, swf_raw) = ruffle_core::swf_load_stats();
                log::info!(
                    "SXDffle embed: SWF 载入 {} 个 · 失败 {} 个 · 压缩 {}MB → 解压 {}MB（整块常驻）",
                    swf_n,
                    ruffle_core::loader::swf_load_fail_count(),
                    swf_comp / (1024 * 1024),
                    swf_raw / (1024 * 1024)
                );
                // 分配归属：按执行阶段拆分存活字节，用来盯住那 800MB 未归因。
                {
                    let (t, _total) = crate::alloc_tag_stats();
                    let mut parts = Vec::new();
                    for (i, b) in t.iter().enumerate() {
                        // GC slab 不走标签表：块被整块归还时标签扣不准
                        // （实测记成实际存活的两倍），统一改用 gc_slab_bytes()。
                        if i == 12 {
                            continue;
                        }
                        // 0.261392：阈值从 8MB 降到 1MB。
                        //
                        // 391 装机后发现：新加的 `帧Enter`/`帧脚本`/`帧Exit` 一个都没出现，
                        // 而老的 `构造帧` 也从来没出现过 —— 说明不是标签没生效，
                        // 而是这里的 8MB 阈值把它们全过滤了（这几段各只有几百 KB~几 MB）。
                        // 降到 1MB 后，四段帧内细分 + preload/回调 都能在日志里看到。
                        if *b >= 1024 * 1024 {
                            parts.push(format!(
                                "{} {}MB",
                                crate::TAG_LABELS[i],
                                b / (1024 * 1024)
                            ));
                        }
                    }
                    {
                        let live = ruffle_core::Player::gc_slab_bytes() / (1024 * 1024);
                        if live > 0 {
                            let (bk, _b, objs) = ruffle_core::Player::slab_occupancy();
                            parts.push(format!(
                                "GC slab {}MB（满 {} · 半满 {} · 稀疏 {} · 极稀疏 {} · 空 {} · 存活 {} 个）",
                                live, bk[0], bk[1], bk[2], bk[3], bk[4], objs
                            ));
                        }
                    }
                    // 0.261356: per-size-bucket tag breakdown (who owns each bucket).
                    {
                        let mut lines: Vec<String> = Vec::new();
                        for (b, label) in crate::ALLOC_BUCKET_LABELS.iter().enumerate().skip(4) {
                            let tags = crate::bucket_tag_bytes(b);
                            let total: usize = tags.iter().sum();
                            if total < 32 * 1024 * 1024 {
                                continue;
                            }
                            let mut idx: Vec<usize> = (0..tags.len()).collect();
                            idx.sort_by_key(|i| std::cmp::Reverse(tags[*i]));
                            let top: Vec<String> = idx
                                .iter()
                                .take(3)
                                .filter(|i| tags[**i] >= 1024 * 1024)
                                .map(|i| {
                                    format!("{} {}MB", crate::TAG_LABELS[*i], tags[*i] / (1024 * 1024))
                                })
                                .collect();
                            lines.push(format!("{} {}MB（{}）", label, total / (1024 * 1024), top.join(" / ")));
                        }
                        if !lines.is_empty() {
                            log::info!("SXDffle embed: 大块归属(按档) {}", lines.join(" · "));
                        }
                    }
                    if !parts.is_empty() {
                        log::info!(
                            "SXDffle embed: 大块归属(≥64K) {}",
                            parts.join(" · ")
                        );
                    }
                }
                // AVM2 指令热点：战报加载时 update 段单帧 1.4~2.2 秒，
                // 这行直接指出慢在属性访问、调用还是对象创建上。
                {
                    let ops = ruffle_core::Player::avm2_opstats();
                    let total: u64 = ops.iter().map(|(_, n, _)| *n).sum();
                    let total_us: u64 = ops.iter().map(|(_, _, t)| *t).sum();
                    if total > 0 && total_us > 0 {
                        // 同时给「次数占比」和「耗时占比」。
                        // 前者说明代码在干什么，后者说明时间花在哪 ——
                        // 两者差距越大，越说明那条指令背后挂着沉重的 native 工作。
                        let line: Vec<String> = ops
                            .iter()
                            .take(6)
                            .map(|(n, c, t)| {
                                format!(
                                    "{} {:.0}%/{:.0}%",
                                    n,
                                    *c as f64 * 100.0 / total as f64,
                                    *t as f64 * 100.0 / total_us as f64
                                )
                            })
                            .collect();
                        log::info!(
                            "SXDffle embed: AVM2 热点(次数/耗时) {} · 等待 {}s",
                            line.join(" · "),
                            ruffle_core::sxd_watch::avm_idle_us() / 1_000_000
                        );
                    }
                }
                // 上面是累计值；这一行才是此刻还活着的电影数据。
                // try_lock：这段代码在监控线程里跑，拿不到就跳过，不能阻塞渲染。
                if let Ok(mut p) = player.try_lock() {
                    let (mv_n, mv_b) = p.movie_resident_stats();
                    // SXDffle 0.261157：多少部是「游戏已经说不要了」的。
                    // 这是判断摘库判据够不够狠的直接指标。
                    let mv_unloaded = p.unloaded_movie_count();
                    // 窗口存储的账：映射了多少虚拟地址、实际驻留多少、逐出/重放各多少次。
                    // 重放次数是这套机制的代价指标 —— 每秒几十次说明窗口丢得太狠。
                    let (st_n, st_map, st_replay, st_us, st_evict, st_evict_b) =
                        ruffle_common::swf_store::swf_store_stats();
                    let (p_n, p_b) = ruffle_common::swf_store::persist_stats();
                    // SXDffle 0.261158：存储形态分解。Mapped 才是真占 RSS 的那部分。
                    let (rg_total, rg_mn, rg_mb, rg_hn, rg_hb, rg_bn, rg_bb, rg_max) =
                        ruffle_common::swf_store::region_stats();
                    let _ = rg_total;
                    // SXDffle 0.261177：**库内容盘点** + 音频账本。
                    //
                    // 「SWF解析」一直是个黑盒：176 里它占 511MB（中块明细），
                    // 第一大单项，但没人知道里面是位图字节、字体、还是帧数据。
                    // 位图字节这版改成切片引用（不再复制），所以「位图压缩字节」
                    // 这个数现在就是「有多少字节还挂在库里」。
                    //
                    // 音频那条更重要：`AudioMixer.sounds` 是个只进不出的 SlotMap，
                    // 每部 SWF 的每个 DefineSound 都复制一份进去，永不释放 ——
                    // 过去它们全躺在「其他/未标注」里。
                    {
                        let (cl, cc, cb, cbb, cf, cs, cm, cg) = p.library_census();
                        log::info!(
                            "SXDffle embed: 库盘点 {} 部 · 角色 {} 个（位图 {} 个/压缩 {}MB · 字体 {} · 声音 {} · 剪辑 {} · 图形 {}）",
                            cl,
                            cc,
                            cb,
                            cbb / (1024 * 1024),
                            cf,
                            cs,
                            cm,
                            cg
                        );
                        // 0.261251：**域盘点**（总纲 ④-1）。
                        //
                        // 每个 ApplicationDomain 挂了多少类定义 —— 这是 ④-2「域销毁」
                        // 的验收线：战报结束后这些数字应当塌下去，而不是一直挂着。
                        let ds = p.domain_stats(5);
                        if !ds.is_empty() {
                            let mut s = String::new();
                            for (name, classes, chars, released) in &ds {
                                s.push_str(&format!(
                                    "{}={}类/{}角色{} | ",
                                    name,
                                    classes,
                                    chars,
                                    if *released { "(已释放)" } else { "" }
                                ));
                            }
                            log::info!("SXDffle embed: 域盘点 TOP5 {}", s.trim_end_matches(" | "));
                        }
                        // 0.261252：总纲 ④-2。
                        //
                        // 旋钮关着时只做 dry_run（统计「如果摘，会摘掉几个域/几个类」），
                        // 让我们在**不冒任何风险**的前提下看到收益上限；
                        // 打开时才真的把 avm2_domain 置 None。
                        {
                            let on = false; // 0.261321：域销毁判据删除（实测收益近零）
                            let (dn, dc) = p.destroy_dead_domains(!on);
                            if dn > 0 {
                                log::info!(
                                    "SXDffle embed: 域销毁 候选 {} 个 / {} 类定义（{}）",
                                    dn,
                                    dc,
                                    if on { "已摘除" } else { "dry-run / 旋钮关闭" }
                                );
                            }
                        }
                        let (an, ab) = ruffle_core::audio_stats();
                        if an > 0 {
                            log::info!(
                                "SXDffle embed: 音频账本 已注册 {} 条 / {}MB（只进不出 · Loader unload 也不释放）",
                                an,
                                ab / (1024 * 1024)
                            );
                        }
                        // SXDffle 0.261181：BitmapData 的 CPU 像素有没有人读。
                        //
                        // 每张 `new BitmapData(w, h)` 占两份：CPU 像素 + GPU 纹理。
                        // 战报的 7 张 7774×1215 画布就是 264MB × 2。
                        // 如果这个计数是 0，说明游戏只画不读，CPU 那份可以砍。
                        {
                            let reads = ruffle_core::bitmap_pixel_reads();
                            let (bn, bb) = ruffle_core::bitmap::bitmap_data::bitmap_stats();
                            log::info!(
                                "SXDffle embed: 脚本位图 {} 张 / {}MB（CPU 像素）· AS3 读取 {} 次 —— 0 次说明 CPU 那份是纯冗余",
                                bn,
                                bb / (1024 * 1024),
                                reads
                            );
                        }
                        // SXDffle 0.261180：AS3 容器缩容回收的账。
                        //
                        // `calls` 是「容量 ≥256KB 的缩容尝试」，`count` 是其中
                        // 真正触发了 realloc 的（缩到 1/4 以下）。两者差得多是正常的。
                        // 如果 `calls` 涨到几十万而 `bytes` 不动，说明这个游戏的
                        // 缩容都是「缩一点又长回去」，下一版就该加冷却了。
                        let (sb, sc, scc) = ruffle_core::avm2_shrink_stats();
                        if scc > 0 {
                            log::info!(
                                "SXDffle embed: 容器缩容释放 {}MB / {} 次（尝试 {} 次 · 只处理 ≥256KB 且缩到 1/4 以下的）",
                                sb / (1024 * 1024),
                                sc,
                                scc
                            );
                        }
                    }
                    // SXDffle 0.261183：**对象周转率**。
                    //
                    // 176 万存活对象是「游戏真的需要」还是「垃圾没被扫掉」，
                    // 只有这个数字能回答：
                    //   每帧新建几千  → 对象池，是真实活数据
                    //   每帧新建十几万 → 高周转，Flash 靠 ZCT（引用计数归零即回收）
                    //                    处理这类，我们只有 mark-sweep，只能等下一轮
                    {
                        use std::sync::atomic::Ordering as O;
                        static PREV: std::sync::Mutex<Option<(u64, usize)>> =
                            std::sync::Mutex::new(None);
                        let frames_now = frames.load(O::Relaxed);
                        let alloc_now = ruffle_core::Player::gc_alloc_total();
                        if let Ok(mut g) = PREV.lock() {
                            if let Some((pf, pa)) = *g {
                                let df = frames_now.saturating_sub(pf).max(1);
                                let da = alloc_now.saturating_sub(pa);
                                log::info!(
                                    "SXDffle embed: 对象周转 每帧新建 {} 个（本周期 {} 个 / {} 帧）· 存活 {} 万 · 累计分配 {} 万",
                                    da / df as usize,
                                    da,
                                    df,
                                    gc_count / 10000,
                                    alloc_now / 10000
                                );
                            }
                            *g = Some((frames_now, alloc_now));
                        }
                    }
                    // SXDffle 0.261186：**tick 耗时 / 轮数**。
                    //
                    // ⚠️ 原注释写「主循环没有 sleep」是错的：末尾有 `recv_timeout`，
                    // 超时来自 `time_til_next_frame()`。真正该问的是「那个超时是不是 0」。
                    // 如果 `time_til_next_frame()` 返回 0（accumulator 欠账），
                    // `recv_timeout` 立即返回 → 连续 tick 不睡 → 才是真忙等。
                    // 0.261187 的「帧分解」用睡眠段直接回答这一点。
                    {
                        use std::sync::atomic::Ordering as O;
                        static PREV: std::sync::Mutex<Option<(u64, u64, u64)>> =
                            std::sync::Mutex::new(None);
                        let frames_now = frames.load(O::Relaxed);
                        let us_now = TICK_US_TOTAL.load(O::Relaxed);
                        let rounds_now = TICK_ROUNDS.load(O::Relaxed);
                        if let Ok(mut g) = PREV.lock() {
                            if let Some((pf, pu, pr)) = *g {
                                let df = frames_now.saturating_sub(pf).max(1);
                                let du = us_now.saturating_sub(pu);
                                let dr = rounds_now.saturating_sub(pr).max(1);
                                log::info!(
                                    "SXDffle embed: tick 每帧 {:.1}ms · 轮数 {:.1} · 每轮 {:.2}ms · 空转 {:.1} 轮/帧",
                                    du as f64 / 1000.0 / df as f64,
                                    dr as f64 / df as f64,
                                    du as f64 / 1000.0 / dr as f64,
                                    dr as f64 / df as f64 - 1.0
                                );
                            }
                            *g = Some((frames_now, us_now, rounds_now));
                        }
                    }
                    // SXDffle 0.261187：**帧分解** —— 四段相加 = 帧间隔。
                    //
                    // 上一版把 18ms 记成「未知」，但循环末尾其实有 `recv_timeout`。
                    // 如果那 18ms 是睡眠，它就是正常调度（让出 CPU 等下一帧），
                    // 一点都不能优化；如果是「其他工作」，那才是真开销。
                    // 这一行直接给出答案。
                    {
                        use std::sync::atomic::Ordering as O;
                        static PREV: std::sync::Mutex<Option<[u64; 8]>> =
                            std::sync::Mutex::new(None);
                        let now = [
                            frames.load(O::Relaxed),
                            WORK_US_TOTAL.load(O::Relaxed),
                            OTHER_US_TOTAL.load(O::Relaxed),
                            SLEEP_US_TOTAL.load(O::Relaxed),
                            TICK_US_TOTAL.load(O::Relaxed),
                            RENDER_US_TOTAL.load(O::Relaxed),
                            TICK_ROUNDS.load(O::Relaxed),
                            TIMEOUT_US_TOTAL.load(O::Relaxed),
                        ];
                        if let Ok(mut g) = PREV.lock() {
                            if let Some(p) = *g {
                                let df = now[0].saturating_sub(p[0]).max(1);
                                // 用「本窗口 tick/render 的增量」而不是累计值，
                                // 否则会被开服那一大段历史摊薄。
                                let d_tick = now[4].saturating_sub(p[4]);
                                let d_render = now[5].saturating_sub(p[5]);
                                let d_rounds = now[6].saturating_sub(p[6]);
                                let d_work = now[1].saturating_sub(p[1]);
                                let d_other = now[2].saturating_sub(p[2]);
                                let d_sleep = now[3].saturating_sub(p[3]);
                                let d_timeout = now[7].saturating_sub(p[7]);
                                let per = |x: u64| x as f64 / 1000.0 / df as f64;
                                // 0.261201：把「每帧工作（不含睡眠）」留给自动 GC 当轻重判据。
                                //
                                // 0.261202：**单位错了 100 倍**。d_work 是**微秒**，
                                // 原来写的 (d_work+d_other)*10/df 得到的是「毫秒 x 10000」，
                                // 主城 16ms 会被记成 160000，于是自动 GC 那个「小于 250」的门
                                // 永远不成立 —— 0.261201 的真机日志里一次都没触发，就是这个原因。
                                // 正确的换算：微秒到「毫秒 x 10」是除以 100。
                                LAST_WORK_MS_X10.store(
                                    ((d_work + d_other) / df / 100) as u64,
                                    O::Relaxed,
                                );
                                let (rb, rs) = ruffle_core::take_render_phases();
                                let rend_build_ms = rb as f64 / 1000.0;
                                let rend_submit_ms = rs as f64 / 1000.0;
                                log::info!(
                                    "SXDffle embed: 帧分解 每帧 {:.1}ms = tick {:.1} + render {:.1}（建命令 {:.1} / 提交 {:.1}）+ 其他 {:.1} + 睡眠 {:.1}（请求 {:.1}）· 轮数 {:.1}",
                                    per(d_work + d_sleep),
                                    per(d_tick),
                                    per(d_render),
                                    rend_build_ms,
                                    rend_submit_ms,
                                    per(d_other),
                                    per(d_sleep),
                                    per(d_timeout),
                                    d_rounds as f64 / df as f64
                                );
                            }
                            *g = Some(now);
                        }
                    }
                    // SXDffle 0.261188/189：**update 五段 + Timer 触发次数 + 流数量 + run_frame 次数**。
                    //
                    // 187 测出 update 每帧 10.6ms（每秒 198ms，占工作 20%）。
                    // 188 拆开后又发现两个问题，都在 189 修：
                    //   ① `timers 33ms · Timer 0 个` 自相矛盾 —— 数量是在处理**之后**读的，
                    //      `setTimeout` 跑完就摘掉自己。现在改读「处理前数量 + 累计触发次数」。
                    //   ② `stream 5.9ms` 不知道是「一个流解码」还是「几十个流各跑一遍」。
                    //   ③ 账差 2.9ms（tick − 帧阶段 − update 分段），需要 run_frame 次数来定位。
                    {
                        use std::sync::atomic::Ordering as O;
                        static PREV: std::sync::Mutex<Option<([u64; 6], u64, u64, u64, u64, u64)>> =
                            std::sync::Mutex::new(None);
                        let frames_now = frames.load(O::Relaxed);
                        let ph = ruffle_core::update_phase_us();
                        let (t_before, t_ticks) = ruffle_core::timer_tick_stats();
                        let rf = ruffle_core::run_frame_count() as u64;
                        let cd = ruffle_core::collect_debt_us();
                        let ms = ruffle_core::mouse_state_us();
                        if let Ok(mut g) = PREV.lock() {
                            if let Some((prev, pf, pt, prf, pcd, pms)) = *g {
                                let df = frames_now.saturating_sub(pf).max(1) as f64;
                                let per = |i: usize| {
                                    ph[i].saturating_sub(prev[i]) as f64 / 1000.0 / df
                                };
                                let d_ticks = t_ticks.saturating_sub(pt);
                                let d_rf = rf.saturating_sub(prf);
                                log::info!(
                                    "SXDffle embed: update 分段 每帧 {:.1}ms = skew {:.2} + sockets {:.2} + net {:.2} + timers {:.2}（触发 {:.1} 次/帧 · 存量 {} 个）+ stream {:.2}（{} 个流）+ audio {:.2} · run_frame {:.1} 次/帧 · 逻辑 {:.0} fps · collect_debt {:.2} / mouse {:.2}ms/帧",
                                    per(0) + per(1) + per(2) + per(3) + per(4) + per(5),
                                    per(0),
                                    per(1),
                                    per(2),
                                    per(3),
                                    d_ticks as f64 / df,
                                    t_before,
                                    per(4),
                                    ruffle_core::active_stream_count(),
                                    per(5),
                                    d_rf as f64 / df,
                                    ruffle_core::frame_rate_x100() as f64 / 100.0,
                                    cd.saturating_sub(pcd) as f64 / 1000.0 / df,
                                    ms.saturating_sub(pms) as f64 / 1000.0 / df
                                );
                            }
                            *g = Some((ph, frames_now, t_ticks, rf, cd, ms));
                        }
                    }
                    // SXDffle 0.261185：**render 总耗时 / 遍历数 / Command 数**。
                    //
                    // 四段只覆盖 submit_frame 内部（实测 8ms），
                    // 而 p.render() 在战报期能到 155~441ms —— 差额在 CommandList 生成。
                    // 这三个数把它拆开：耗时 / 分母 / 命令数。
                    {
                        use std::sync::atomic::Ordering as O;
                        static PREV: std::sync::Mutex<Option<(u64, u64, u64)>> =
                            std::sync::Mutex::new(None);
                        let frames_now = frames.load(O::Relaxed);
                        let us_now = RENDER_US_TOTAL.load(O::Relaxed);
                        let visits_now = ruffle_core::render_visit_count() as u64;
                        let cmds = ruffle_core::last_command_count();
                        if let Ok(mut g) = PREV.lock() {
                            if let Some((pf, pu, pv)) = *g {
                                let df = frames_now.saturating_sub(pf).max(1);
                                let us = us_now.saturating_sub(pu);
                                let dv = visits_now.saturating_sub(pv);
                                log::info!(
                                    "SXDffle embed: render 每帧 {:.1}ms · 遍历 {} 个/帧 · Command {} 个 · 单对象 {:.2}us",
                                    us as f64 / 1000.0 / df as f64,
                                    dv / df,
                                    cmds,
                                    if dv > 0 { us as f64 / dv as f64 } else { 0.0 }
                                );
                            }
                            *g = Some((frames_now, us_now, visits_now));
                        }
                    }
                    // SXDffle 0.261182：**渲染四段**。
                    //
                    // 之前只知道「帧阶段/帧 16ms」（CPU 侧，62fps），
                    // 但墙钟算出来只有 18fps（55ms/帧）。中间 39ms 在哪，
                    // 靠这四段回答：acquire（等 swapchain）/ record（录命令）/
                    // submit（CPU 提交）/ present（交合成器）。
                    {
                        use std::sync::atomic::Ordering as O;
                        static PREV: std::sync::Mutex<Option<(u64, [u64; 4])>> =
                            std::sync::Mutex::new(None);
                        let frames_now = frames.load(O::Relaxed);
                        let ph = ruffle_render_wgpu::render_phases_us();
                        if let Ok(mut g) = PREV.lock() {
                            if let Some((pf, pph)) = *g {
                                let df = frames_now.saturating_sub(pf).max(1) as f64;
                                let per = |i: usize| {
                                    ph[i].saturating_sub(pph[i]) as f64 / 1000.0 / df
                                };
                                let (acq, rec, sub, pre) =
                                    (per(0), per(1), per(2), per(3));
                                let total = acq + rec + sub + pre;
                                log::info!(
                                    "SXDffle embed: 渲染分段/帧 acquire {:.1}ms · record {:.1}ms · submit {:.1}ms · present {:.1}ms = 这四段合计 {:.1}ms（{} 帧）· 剩下的时间在主循环/vsync",
                                    acq,
                                    rec,
                                    sub,
                                    pre,
                                    total,
                                    df as u64
                                );
                                // SXDffle 0.261184：每帧 draw call 数。
                                // 每个 sprite 一次 draw，若这数是几百上千，就是 39ms 的主体。
                                static PREV_DC: std::sync::Mutex<Option<(u64, usize)>> =
                                    std::sync::Mutex::new(None);
                                let dc = ruffle_render_wgpu::draw_call_count();
                                if let Ok(mut g2) = PREV_DC.lock() {
                                    if let Some((pf2, pdc)) = *g2 {
                                        let df2 = frames_now.saturating_sub(pf2).max(1);
                                        let ddc = dc.saturating_sub(pdc);
                                        log::info!(
                                            "SXDffle embed: draw call 每帧 {} 个（本周期 {} 次 / {} 帧）",
                                            ddc / df2 as usize,
                                            ddc,
                                            df2
                                        );
                                    }
                                    *g2 = Some((frames_now, dc));
                                }
                                // SXDffle 0.261196：画布尺寸与 MSAA 采样数，只打一次（是常数）。
                                // 这是 03b「410MB = 4x MSAA 离屏 RT」与 06 台账 A4 唯一缺的输入。
                                {
                                    static LOGGED: std::sync::atomic::AtomicBool =
                                        std::sync::atomic::AtomicBool::new(false);
                                    if !LOGGED.swap(true, Ordering::Relaxed) {
                                        let (tw, th, sc) = ruffle_render_wgpu::target_info();
                                        if tw > 0 && th > 0 {
                                            log::info!(
                                                "SXDffle embed: 画布 {}x{} · sample_count {} · 1x 色附件 {}KB · MSAA 色+resolve {}KB（stencil 另计 {}KB）",
                                                tw,
                                                th,
                                                sc,
                                                (tw as u64 * th as u64 * 4) / 1024,
                                                (tw as u64 * th as u64 * sc as u64 * 4 * 2) / 1024,
                                                (tw as u64 * th as u64 * sc as u64) / 1024
                                            );
                                            // 0.261207：**源分辨率 vs 实际渲染分辨率**。
                                            //
                                            // 「按原生分辨率渲染」这个方案的决策依据就在这一行：
                                            //   源   = SWF 头里的舞台尺寸（美术按它做）
                                            //   实际 = 现在的 swapchain 尺寸（= 玩家选的舞台尺寸）
                                            //   s    = 让渲染不超过源分辨率、并保持当前长宽比的最大缩放
                                            //
                                            // s < 1 表示「正在渲染比美术更密的像素」，那部分填充率是白花的。
                                            let (mw, mh) = (p.movie_width(), p.movie_height());
                                            if mw > 0 && mh > 0 {
                                                let sx = mw as f64 / tw as f64;
                                                let sy = mh as f64 / th as f64;
                                                let s = sx.min(sy).min(1.0);
                                                log::info!(
                                                    "SXDffle embed: 分辨率账 源 {}x{}（{:.0} 万像素）· 实际渲染 {}x{}（{:.0} 万像素）· 按源渲染 s={:.3} -> {}x{}（省 {:.0}% 填充）",
                                                    mw,
                                                    mh,
                                                    (mw as f64 * mh as f64 / 10000.0).round(),
                                                    tw,
                                                    th,
                                                    (tw as f64 * th as f64 / 10000.0).round(),
                                                    s,
                                                    (tw as f64 * s).round(),
                                                    (th as f64 * s).round(),
                                                    (1.0 - s * s) * 100.0
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                            *g = Some((frames_now, ph));
                        }
                    }
                    // SXDffle 0.261178：**帧阶段 + 原生操作**差分。
                    //
                    // 177 的 `帧内` 行出现过 `enter 291ms` 但 `孤儿 2ms + 舞台 2ms` 的
                    // 自相矛盾（那张表是每帧覆盖写，读到的常常是不同帧拼出来的）。
                    // 现在改成累计值取差分，并按帧数均摊 —— 这才能回答
                    // 「战斗一帧 125ms，到底花在哪一段」。
                    {
                        use std::sync::atomic::Ordering as O;
                        static PREV: std::sync::Mutex<
                            Option<(u64, [u64; 9], u64, [(u64, u64); ruffle_core::native_prof::BUCKETS])>,
                        > = std::sync::Mutex::new(None);
                        let frames_now = frames.load(O::Relaxed);
                        let ph = ruffle_core::frame_phase_us();
                        let enters = ruffle_core::frame_enter_calls();
                        let nat = ruffle_core::native_prof::snapshot();
                        if let Ok(mut g) = PREV.lock() {
                            if let Some((pf, pph, pe, pnat)) = *g {
                                let df = frames_now.saturating_sub(pf).max(1) as f64;
                                let per = |i: usize| {
                                    ph[i].saturating_sub(pph[i]) as f64 / 1000.0 / df
                                };
                                let total = per(0) + per(1) + per(2) + per(3);
                                log::info!(
                                    "SXDffle embed: 帧阶段/帧 共 {:.0}ms = enter {:.0}（孤儿 {:.0} · 舞台 {:.0}）· construct {:.0} · scripts {:.0} · exit {:.0} · enter 调用 {:.0} 次/帧 · 孤儿 {} 个（playing {} · 空叶子 {} · 已跳过 {}）",
                                    total,
                                    per(0),
                                    per(7),
                                    per(8),
                                    per(1),
                                    per(2),
                                    per(3),
                                    (enters.saturating_sub(pe)) as f64 / df,
                                    ruffle_core::orphan_play_stats().0,
                                    ruffle_core::orphan_play_stats().1,
                                    ruffle_core::orphan_play_stats().2,
                                    ruffle_core::skipped_leaf_count()
                                );
                                let items: Vec<String> = (0..ruffle_core::native_prof::BUCKETS)
                                    .filter_map(|i| {
                                        let dn = nat[i].0.saturating_sub(pnat[i].0);
                                        let dus = nat[i].1.saturating_sub(pnat[i].1);
                                        if dn == 0 {
                                            return None;
                                        }
                                        Some(format!(
                                            "{} {}次/{}ms（{:.1}ms/次）",
                                            ruffle_core::native_prof::NAMES[i],
                                            dn,
                                            dus / 1000,
                                            dus as f64 / 1000.0 / dn as f64
                                        ))
                                    })
                                    .collect();
                                if !items.is_empty() {
                                    log::info!(
                                        "SXDffle embed: 原生操作（本采样周期）{}",
                                        items.join(" · ")
                                    );
                                }
                            }
                            *g = Some((frames_now, ph, enters, nat));
                        }
                    }
                    // SXDffle 0.261196：**AS3 广播事件派发耗时**（enterFrame / exitFrame /
                    // frameConstructed / render）。
                    //
                    // 这四个白名单事件的监听器，是在 enter / construct / exit 段里同步派发的，
                    // 所以它们的耗时被算进「舞台」「construct」，而不是 scripts。
                    // 不单独记，就永远不知道 AVM 到底占多少（02b §7.3 提过这个口径问题）。
                    {
                        use std::sync::atomic::Ordering as O;
                        static PREV: std::sync::Mutex<Option<(u64, u64)>> =
                            std::sync::Mutex::new(None);
                        let frames_now = frames.load(O::Relaxed);
                        let us = ruffle_core::avm_broadcast_us();
                        if let Ok(mut g) = PREV.lock() {
                            if let Some((pf, pu)) = *g {
                                let df = frames_now.saturating_sub(pf).max(1) as f64;
                                log::info!(
                                    "SXDffle embed: AS3 广播派发 每帧 {:.2}ms（enterFrame/frameConstructed/exitFrame/render 合计 · 累计 {:.1}s）",
                                    us.saturating_sub(pu) as f64 / 1000.0 / df,
                                    us as f64 / 1_000_000.0
                                );
                            }
                            *g = Some((frames_now, us));
                        }
                    }
                    // SXDffle 0.261198：**AVM 吞吐 + CPU 实时频率**。
                    //
                    // 两个数一起看才有意义：
                    //   · 条/帧 高、ns/条 正常  -> 游戏指令本来就多（只能减少调用）
                    //   · 条/帧 正常、ns/条 高  -> 解释器慢（超指令 / JIT 才有用）
                    //   · CPU 频率  -> 解释同场景两次测量为什么差 2 倍（见 14 号文档 §1.2）
                    {
                        use std::sync::atomic::Ordering as O;
                        static PREV: std::sync::Mutex<Option<(u64, u64)>> =
                            std::sync::Mutex::new(None);
                        let frames_now = frames.load(O::Relaxed);
                        let ops = ruffle_core::avm_ops_total();
                        // 0.261199：改成读 `time_in_state` 求**窗口内平均频率**。
                        //
                        // 0.261198 用的是瞬时 `scaling_cur_freq` —— 15 秒采一次，多半正好落在
                        // 「降频待命」的那一瞬，于是整份日志里大核一直显示 844MHz，
                        // 无法判断「战报慢是因为手机降频」还是「代码本身慢」。
                        //
                        // `cpufreq/stats/time_in_state` 是「每个频率档累计停留了多久」，
                        // 两次采样求差再按时间加权，就是这段时间的真实平均频率。
                        // 读不到时（部分机型需要 root）退回瞬时值。
                        fn avg_mhz(
                            path: &str,
                            slot: &std::sync::Mutex<Option<Vec<(u64, u64)>>>,
                            fallback: &str,
                        ) -> u32 {
                            let inst = || -> u32 {
                                std::fs::read_to_string(fallback)
                                    .ok()
                                    .and_then(|s| s.trim().parse::<u32>().ok())
                                    .map(|k| k / 1000)
                                    .unwrap_or(0)
                            };
                            let text = match std::fs::read_to_string(path) {
                                Ok(t) => t,
                                Err(_) => return inst(),
                            };
                            let now: Vec<(u64, u64)> = text
                                .lines()
                                .filter_map(|l| {
                                    let mut it = l.split_whitespace();
                                    let f: u64 = it.next()?.parse().ok()?;
                                    let t: u64 = it.next()?.parse().ok()?;
                                    Some((f, t))
                                })
                                .collect();
                            if now.is_empty() {
                                return inst();
                            }
                            let mut g = match slot.lock() {
                                Ok(g) => g,
                                Err(_) => return inst(),
                            };
                            let out = match g.as_ref() {
                                Some(prev) => {
                                    let (mut sf, mut st) = (0u64, 0u64);
                                    for (i, (f, t)) in now.iter().enumerate() {
                                        if let Some((_, pt)) = prev.get(i) {
                                            let d = t.saturating_sub(*pt);
                                            sf += f * d;
                                            st += d;
                                        }
                                    }
                                    if st > 0 { (sf / st / 1000) as u32 } else { inst() }
                                }
                                None => inst(),
                            };
                            *g = Some(now);
                            out
                        }
                        static FREQ_BIG: std::sync::Mutex<Option<Vec<(u64, u64)>>> =
                            std::sync::Mutex::new(None);
                        static FREQ_LTL: std::sync::Mutex<Option<Vec<(u64, u64)>>> =
                            std::sync::Mutex::new(None);
                        // 0.261200：只看 cpu7 是错的。
                        //
                        // 0.261199 的日志里它「战报期」和「主城期」都是 844MHz —— 那正是它的空闲档，
                        // 说明渲染线程根本不在它上面跑（被调度到了别的核）。拿这个数讨论降频毫无意义。
                        //
                        // 改成扫 8 个核，报「平均频率最高的那个核」和它的编号：真降频时它也会掉下来。
                        let (big, big_core) = {
                            let mut best = (0u32, 0usize);
                            for i in 0..8usize {
                                let p = format!(
                                    "/sys/devices/system/cpu/cpu{i}/cpufreq/stats/time_in_state"
                                );
                                let fb = format!(
                                    "/sys/devices/system/cpu/cpu{i}/cpufreq/scaling_cur_freq"
                                );
                                let v = avg_mhz(&p, &FREQ_BIG, &fb);
                                if v > best.0 {
                                    best = (v, i);
                                }
                            }
                            best
                        };
                        let ltl = avg_mhz(
                            "/sys/devices/system/cpu/cpu0/cpufreq/stats/time_in_state",
                            &FREQ_LTL,
                            "/sys/devices/system/cpu/cpu0/cpufreq/scaling_cur_freq",
                        );
                        if let Ok(mut g) = PREV.lock() {
                            if let Some((pf, po)) = *g {
                                let df = frames_now.saturating_sub(pf).max(1) as f64;
                                let dop = ops.saturating_sub(po) as f64;
                                if dop > 0.0 {
                                    log::info!(
                                        "SXDffle embed: AVM 长函数指令 每帧 {:.1} 万条（本周期 {:.0} 万）· CPU 最快核 cpu{} 平均 {}MHz · cpu0 {}MHz",
                                        dop / df / 10000.0,
                                        dop / 10000.0,
                                        big_core,
                                        big,
                                        ltl
                                    );
                                }
                            }
                            *g = Some((frames_now, ops));
                        }
                    }
                    log::info!(
                        "SXDffle embed: SWF 数据常驻 {} 部 / {}MB（其中已 unload {} 部）· 窗口 {} 部/映射 {}MB · 逐出 {} 次/{}MB · 重放 {} 次/{}ms · raw 落盘 {} 份/{}MB",
                        mv_n,
                        mv_b / (1024 * 1024),
                        mv_unloaded,
                        st_n,
                        st_map / (1024 * 1024),
                        st_evict,
                        st_evict_b / (1024 * 1024),
                        st_replay,
                        st_us / 1000,
                        p_n,
                        p_b / (1024 * 1024)
                    );
                    // SXDffle 0.261168：位图实例账本 —— 回答「最大那张图多大、什么来源」。
                    {
                        let snap = ruffle_core::bitmap::bitmap_data::ledger_snapshot();
                        if !snap.is_empty() {
                            let (mut swf_n, mut swf_b, mut as3_n, mut as3_b) = (0usize, 0usize, 0usize, 0usize);
                            for e in &snap {
                                if e.from_swf {
                                    swf_n += 1;
                                    swf_b += e.bytes;
                                } else {
                                    as3_n += 1;
                                    as3_b += e.bytes;
                                }
                            }
                            let mut top: Vec<_> = snap.clone();
                            top.sort_by(|a, b| b.bytes.cmp(&a.bytes));
                            let top_str: Vec<String> = top
                                .iter()
                                .take(8)
                                .map(|e| {
                                    format!(
                                        "{}×{}/{}KB{}",
                                        e.width,
                                        e.height,
                                        e.bytes / 1024,
                                        if e.from_swf { "[swf]" } else { "" }
                                    )
                                })
                                .collect();
                            log::info!(
                                "SXDffle embed: 位图账本(>64KB) {} 张 · SWF来源 {} 张/{}MB · 脚本创建 {} 张/{}MB",
                                snap.len(),
                                swf_n,
                                swf_b / (1024 * 1024),
                                as3_n,
                                as3_b / (1024 * 1024)
                            );
                            log::info!("SXDffle embed: 位图 TOP {}", top_str.join(" · "));
                        }
                    }
                    let (ls_total, ls_weak) = ruffle_core::avm2_listener_stats();
                    log::info!(
                        "SXDffle embed: 事件监听 注册 {} 次 · 其中弱引用 {} 次（{}%）· 弱引用会被 GC 回收，闭包捕获的 clip 随之可释放",
                        ls_total,
                        ls_weak,
                        if ls_total == 0 { 0 } else { ls_weak * 100 / ls_total }
                    );
                    log::info!(
                        "SXDffle embed: 存储形态 Mapped {} 部/{}MB（最大单部 {}KB）· Heap {} 部/{}MB · Borrowed {} 部/{}MB（借 raw，不额外占）",
                        rg_mn,
                        rg_mb / (1024 * 1024),
                        rg_max / 1024,
                        rg_hn,
                        rg_hb / (1024 * 1024),
                        rg_bn,
                        rg_bb / (1024 * 1024)
                    );
                }
                // 大块分配来源：64K 以上的 1900 次分配合计 688MB，
                // 尺寸重复度能直接指认「同一类结构被反复分配」。
                let big_n = 14usize
                    .clamp(3, 40) as usize;
                let big = crate::big_alloc_top(big_n);
                if !big.is_empty() {
                    let line: Vec<String> = big
                        .iter()
                        .map(|(sz, tag, n)| format!(
                                "{}KB×{}[{}]",
                                sz / 1024,
                                n,
                                crate::TAG_LABELS.get(*tag as usize).copied().unwrap_or("?")
                            ))
                        .collect();
                    log::info!("SXDffle embed: 大块 TOP {}", line.join(" · "));
                }
                let (ld, ldb, ul, ulc, _) = ruffle_core::loader_stats::stats();
                log::info!(
                    "SXDffle embed: 加载/卸载 调用 {} 次 / 卸载 {} 次（其中有内容 {} 次）· Library 回收 {} 个 · SWF 载入 {} 个",
                    ld,
                    ul,
                    ulc,
                    ruffle_core::loader_stats::libraries_pruned(),
                    ruffle_core::swf_load_stats().0
                );
                {
                    // 0.261227：**方法级采样画像** —— 这个游戏的时间到底花在哪些方法上。
                    let prof = ruffle_core::Player::take_method_profile(8);
                    if !prof.is_empty() {
                        let total: u64 = prof.iter().map(|(_, n)| *n).sum();
                        let parts: Vec<String> = prof
                            .iter()
                            .map(|(name, n)| {
                                format!("{} {:.0}%", name, (*n as f64) * 100.0 / total.max(1) as f64)
                            })
                            .collect();
                        log::info!("SXDffle embed: 方法画像(采样) {}", parts.join(" · "));
                    }
                    // 0.261234：定时器是否长期撞上限（撞了 = 有回调查推迟到下一帧）。
                    {
                        let hits = ruffle_core::Player::take_timer_cap_hits();
                        if hits > 0 {
                            log::info!(
                                "SXDffle embed: 定时器撞上限 {} 次（每帧最多 10 个 · 撞了就推迟到下一帧）",
                                hits
                            );
                        }
                    }
                    // 0.261230：**真实 ns/条 —— 只除以「脚本实际在跑的时间」**。
                    //
                    // 229 用 15 秒墙钟去除，得到 2035ns/条 —— 那个数没有意义，
                    // 因为游戏大部分时间在 sleep/等帧。真正的分母是 TICK_US_TOTAL 的增量。
                    {
                        let ops = ruffle_core::Player::take_real_ops();
                        let busy_us = TICK_US_TOTAL
                            .load(Ordering::Relaxed)
                            .saturating_sub(ns_instr_busy0);
                        ns_instr_busy0 = TICK_US_TOTAL.load(Ordering::Relaxed);
                        if ops > 0 && busy_us > 0 {
                            let ns = busy_us as f64 * 1000.0 / ops as f64;
                            let mops = ops as f64 / (busy_us as f64 / 1e6) / 1e6;
                            // 0.261231：把「脚本忙时」拆成「指令时间」和「原生/等待」。
                            //
                            // 230 已证明释义器是 6.6~16.8M 条/秒（≈60~90ns/条），
                            // 所以 75ns/条 可以当作**指令本身的成本**；超出部分就是
                            // 原生调用（Loader 事件、BitmapData、Array.sort…）、
                            // GC 和缓存抖动。这个差值是剩下唯一的主战场。
                            let instr_us = ops as f64 * 75.0 / 1000.0;
                            let native_us = (busy_us as f64 - instr_us).max(0.0);
                            log::info!(
                                "SXDffle embed: 真实指令 {} 万 · 脚本忙 {:.1}s · **{:.0}ns/条**（{:.2}M 条/秒）· 其中指令 {:.1}s / 原生+等待 {:.1}s",
                                ops / 10_000,
                                busy_us as f64 / 1e6,
                                ns,
                                mops,
                                instr_us / 1e6,
                                native_us / 1e6
                            );
                        }
                    }
                    // 0.261228：指令对 TOP —— 超指令融合的目标就从这里选。
                    let pairs = ruffle_core::Player::take_op_pairs(8);
                    if !pairs.is_empty() {
                        let parts: Vec<String> = pairs
                            .iter()
                            .map(|(p, n)| format!("{} {}", p, n))
                            .collect();
                        log::info!("SXDffle embed: 指令对TOP {}", parts.join(" · "));
                    }
                }
                {
                    let (ev, def, fired) = ruffle_core::Player::loader_throttle_stats();
                    if ev > 0 || fired > 0 {
                        log::info!(
                            "SXDffle embed: Loader 事件限流 {} 次 · 已 fire {} 个 · 推迟 {} 个（每帧 ≤2 个 / 8ms）",
                            ev, fired, def
                        );
                    }
                }
                let (cpu_free_b, cpu_free_n) = ruffle_core::Player::cpu_pixels_freed();
                let orphan_skip = ruffle_core::Player::orphan_skipped();
                if orphan_skip > 0 { log::info!("SXDffle embed: 孤儿跳过 {} 次（本区间）", orphan_skip); }
                let (rb_b, rb_n) = ruffle_core::Player::rebuildable_bitmaps();
                let (b_inst, b_calls, _, _) = ruffle_core::Player::rebuildable_bitmap_diag();
                if cpu_free_n > 0 { log::info!("SXDffle embed: CPU 像素释放 {} 张 / {}MB（保留 GPU 纹理）", cpu_free_n, cpu_free_b / (1024 * 1024)); }
                log::info!(
                    "SXDffle embed: 可重建位图 {} 个 / {}MB · 静态图实例化 {} 次 · set_source 调用 {} 次 · 脚本位图撤纹理 {} 次",
                    rb_n,
                    rb_b / (1024 * 1024),
                    b_inst,
                    b_calls,
                    ruffle_core::Player::gpu_copy_released()
                );
                let (slot_b, slot_n) = ruffle_core::Player::slot_bytes();
                log::info!(
                    "SXDffle embed: 对象 slots {}MB（{} 个对象带字段表）",
                    slot_b / (1024 * 1024),
                    slot_n
                );
                let arr_bytes = ruffle_core::Player::array_bytes();
                log::info!(
                    "SXDffle embed: 数组堆外存储 {}MB（dense 元素缓冲）",
                    arr_bytes / (1024 * 1024)
                );
                let (str_live, str_bytes) = ruffle_core::Player::live_strings();
                log::info!(
                    "SXDffle embed: 存活字符串 {} 个 · 字符缓冲 {}MB",
                    str_live,
                    str_bytes / (1024 * 1024)
                );
                // mimalloc 自己的账：commit ≈ rss 说明没有空闲页可还。
                let (m_rss, m_peak, m_commit, m_faults) = mi_proc_info();
                log::info!(
                    "SXDffle mimalloc 账目: rss {}MB · 峰值 {}MB · commit {}MB · 缺页 {}",
                    m_rss,
                    m_peak,
                    m_commit,
                    m_faults
                );
                // 每 4 次采样（约 20 秒）打一次分配分布，避免刷屏。
                static MI_TICK: std::sync::atomic::AtomicUsize =
                    std::sync::atomic::AtomicUsize::new(0);
                let mi_every = 4u32
                    .clamp(1, 40) as usize;
                if MI_TICK.fetch_add(1, Ordering::Relaxed) % mi_every == 0 {
                    log_mi_stats();
                    // 注意：log_heap_blocks() 已停用。
                    // mi_heap_visit_blocks 是真机启动即崩的元凶（外部 C 符号 ABI 不可靠），
                    // 在拿到可靠替代方案前不再调用。
                }
                // smaps 是全量文本解析（几千行），单独降到 60 秒一次。
                static LAST_SMAPS: std::sync::atomic::AtomicU64 =
                    std::sync::atomic::AtomicU64::new(0);
                let now_s = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                let prev = LAST_SMAPS.swap(now_s, Ordering::Relaxed);
                let top = if now_s.saturating_sub(prev) >= 60 {
                    // SXDffle 0.261150：8 项不够 —— 稳态 3.1GB 里映射 TOP 只覆盖
                    // 1.4GB，剩下 1.7GB 落在第 9~16 名里看不清。加到 16 项。
                    mem_top_mappings(16)
                } else {
                    Vec::new()
                };
                if !top.is_empty() {
                    let line: Vec<String> = top
                        .iter()
                        .map(|(name, mb)| format!("{}={}MB", name, mb))
                        .collect();
                    log::info!("SXDffle embed: 内存映射 TOP {}", line.join(" · "));
                }
                // GPU 侧归因：真机证明显存（/dev/kgsl-3d0）能到 3.5GB，
                // 这里把「位图纹理」和「Shape 网格」分开计量，看谁是大头。
                // SXDffle 0.261174：**撤掉闲置静态图的 GPU 纹理**（第一刀大改）。
                //
                // 上游 `BitmapCharacter.handle` 是 `OnceCell`，注释里就写着
                // 「do we ever want to release this handle?」—— 从来没人回答。
                // 173 的数据：6668 张静态图占 769MB 显存，绝大多数十几分钟没画过。
                // 现在改成可撤：撤下来后 `compressed` 还在，下次渲染重新解码上传。
                {
                    let (cur_tex, _) = ruffle_render_wgpu::texture_gpu_stats();
                    // 0.261325：**纹理按字节上限做 LRU**（Flash 的做法：显存有固定预算，超了撤最冷的）。
                    // 与场景无关，不分常态/压力位：超过 384MB 就撤 idle ≥5s 的纹理。
                    const TEXTURE_BUDGET_MB: usize = 384;
                    let floor = TEXTURE_BUDGET_MB * 1024 * 1024;
                    let tidle = 5u32; // 5 秒未使用即可撤（与「5 秒内回收」一致）
                    // 只在「有新帧」时才扫：渲染暂停时所有纹理都会被判成冷的，
                    // 一扫就会把整屏纹理全撤掉，恢复时要重新上传一大堆。
                    static LAST_SWEEP_FRAME: std::sync::atomic::AtomicU64 =
                        std::sync::atomic::AtomicU64::new(0);
                    let cur_frame = frames.load(Ordering::Relaxed);
                    let advancing = cur_frame != LAST_SWEEP_FRAME.load(Ordering::Relaxed);
                    if advancing {
                        LAST_SWEEP_FRAME.store(cur_frame, Ordering::Relaxed);
                    }
                    // 0.261222：**先按「整部电影冷不冷」撤一批**。
                    //
                    // 逐张判 idle 的问题：战报里 3,000+ 张图彼此交织，总有几张
                    // 「几分钟前画过一次」，于是整批永远撤不干净（实测仍持有 400~600 张）。
                    // 改成先看这部电影的时间轴/字节有没有停下来。
                    // 0.261265：加载风暴期同样不动纹理（撤纹理要析构 GPU 资源，会抢渲染时间）。
                    let load_bursting = ruffle_common::tag_utils::ms_since_last_swf_load() < 1500;
                    if advancing && !load_bursting {
                        let cold_idle = 30u32;
                        let r = player
                            .try_lock()
                            .ok()
                            .map(|mut p| p.release_cold_movie_textures(cold_idle));
                        if let Some((cn, cleft)) = r {
                            if cn > 0 {
                                let (after, _) = ruffle_render_wgpu::texture_gpu_stats();
                                log::info!(
                                    "SXDffle embed: 撤下冷片纹理 {} 张（片冷 {}s · 热片仍持有 {} 张）· GPU 纹理 {}MB → {}MB",
                                    cn,
                                    cold_idle,
                                    cleft,
                                    cur_tex / (1024 * 1024),
                                    after / (1024 * 1024)
                                );
                            }
                        }
                    }
                    // 0.261362：**按字节预算做 LRU 淘汰**（Flash 渲染器的做法）。
                    //
                    // 361 真机：删降采样后 kgsl 从 298MB 涨到 2198MB、RSS 4.8GB。
                    // 原来的淘汰只看「闲置 ≥5s」，战报里每张图都在被画 → 一张都不撤。
                    // 这里改成硬预算：超预算就按最后绘制时间从最冷的撤。
                    {
                        const TEX_BUDGET_BYTES: usize = 400 * 1024 * 1024;
                        if TEX_EVICT_HOT && advancing && !load_bursting && cur_tex >= TEX_BUDGET_BYTES {
                            let r = player
                                .try_lock()
                                .ok()
                                .map(|mut p| p.release_textures_over_budget(TEX_BUDGET_BYTES));
                            if let Some((bn, bleft)) = r {
                                if bn > 0 {
                                    let (after, _) = ruffle_render_wgpu::texture_gpu_stats();
                                    log::info!(
                                        "SXDffle embed: 预算淘汰纹理 {} 张（预算 {}MB · 仍持有 {} 张）· GPU 纹理 {}MB → {}MB",
                                        bn,
                                        TEX_BUDGET_BYTES / (1024 * 1024),
                                        bleft,
                                        cur_tex / (1024 * 1024),
                                        after / (1024 * 1024)
                                    );
                                }
                            }
                        }
                    }
                    // 0.261368：**kgsl 当信号的淘汰**。
                    //
                    // 365：账本 407MB、kgsl 1477MB —— 只看账本的预算淘汰压不动真正的显存。
                    // 这里用内核实测值：超过 900MB 就把位图账本砍到 1/4，等下一个采样周期看效果。
                    {
                        let kgsl_mb = LAST_KGSL_MB.load(Ordering::Relaxed);
                        if TEX_EVICT_HOT && advancing && !load_bursting && kgsl_mb > 900 {
                            let (_an, art_b, _) = ruffle_core::bitmap::bitmap_data::art_texture_stats();
                            let (_bn, bm_b) = ruffle_core::bitmap::bitmap_data::bitmap_stats();
                            let ledger = art_b.saturating_add(bm_b);
                            let budget = ledger / 4;
                            let r = player
                                .try_lock()
                                .ok()
                                .map(|mut p| p.release_textures_over_budget(budget));
                            if let Some((kn, kleft)) = r {
                                let (after, _) = ruffle_render_wgpu::texture_gpu_stats();
                                log::warn!(
                                    "SXDffle embed: kgsl 超预算淘汰 {} 张（kgsl {}MB · 账本 {}MB → 目标 {}MB · 仍持有 {} 张）· 账本后 {}MB",
                                    kn,
                                    kgsl_mb,
                                    ledger / (1024 * 1024),
                                    budget / (1024 * 1024),
                                    kleft,
                                    after / (1024 * 1024)
                                );
                            }
                        }
                    }
                    // 0.261377：**撤下从未被画过的静态图纹理**（376：存活 4,314 张里 2,981 张如此）。
                    if advancing && !load_bursting {
                        let r = player.try_lock().ok().map(|mut p| p.release_never_drawn_textures());
                        if let Some((nn, nleft)) = r {
                            if nn > 0 {
                                let (after, _) = ruffle_render_wgpu::texture_gpu_stats();
                                log::info!(
                                    "SXDffle embed: 撤下未绘制纹理 {} 张（仍持有 {} 张）· GPU 纹理 {}MB → {}MB",
                                    nn,
                                    nleft,
                                    cur_tex / (1024 * 1024),
                                    after / (1024 * 1024)
                                );
                            }
                        }
                    }
                    if floor > 0 && cur_tex >= floor && advancing {
                        // 这里在监控线程里：拿不到锁就跳过，不能阻塞渲染。
                        let released = player
                            .try_lock()
                            .ok()
                            .map(|mut p| p.release_stale_textures(tidle));
                        if let Some((tn, left)) = released {
                            if tn > 0 {
                                let (after, _) = ruffle_render_wgpu::texture_gpu_stats();
                                log::info!(
                                    "SXDffle embed: 撤下闲置纹理 {} 张（idle {}s · 仍持有 {} 张）· GPU 纹理 {}MB → {}MB",
                                    tn,
                                    tidle,
                                    left,
                                    cur_tex / (1024 * 1024),
                                    after / (1024 * 1024)
                                );
                            }
                        }
                    }
                }
                let (tex_bytes, tex_count) = ruffle_render_wgpu::texture_gpu_stats();
                // 0.261236：**战斗结束的回收窗口**。
                //
                // 实测一场战斗：RSS 1.55G → 3.58G（战斗中）→ 2.66G（战后），
                // 而战前是 1.55G —— **1.1GB 没有回来**。
                // 战后那一瞬：`AS3执行 380MB · 引擎帧 352MB · slab 388MB · kgsl 598MB`，
                // 对象数 169 万（战前 83 万），也就是**多出 86 万个对象没被回收**。
                //
                // 这里做一件事：一旦检测到「纹理总量骤降」（= 战斗中加载的美术被大批释放，
                // 说明这一场结束了），立刻做一次完整回收：丢掉解压窗口、跑两轮整堆 GC、归还内存。
                // 然后打印回收前/后 RSS —— 这个差值直接回答：
                //   那 1.1GB 里有多少是「GC 能收的垃圾」，有多少是「还活着的对象」。
                {
                    static PREV_TEX: std::sync::atomic::AtomicUsize =
                        std::sync::atomic::AtomicUsize::new(0);
                    let cur_mb = tex_bytes / (1024 * 1024);
                    let prev_mb = PREV_TEX.swap(cur_mb, Ordering::Relaxed);
                    // 骤降判据：从 >250MB 掉到不足六成（战斗中美术被释放）。
                    if prev_mb > 250 && cur_mb * 10 < prev_mb * 6 {
                        let rss_before = rss_mb();
                        let (wb, wc) = player
                            .try_lock()
                            .ok()
                            .map(|p| p.evict_all_windows())
                            .unwrap_or((0, 0));
                        // 0.261237：**按 Flash 语义回收「已 unload」的库**。
                        //
                        // 战前 1548MB → 战后 2661MB；其中 454MB 能被 GC 收掉，
                        // 剩下约 1.2GB 全是可达对象 —— 它们挂在永不释放的库/域上。
                        // 第一刀：游戏明确 unload 过的库，整条 release_contents()。
                        // 限流 40 部/轮，避免一次摘空导致 getDefinitionByName 拿到 null。
                        let mut purged = 0usize;
                        let mut purged_b = 0usize;
                        if let Ok(mut p) = player.try_lock() {
                            let (pn, pb) = if PURGE_PAUSED.load(Ordering::Relaxed) {
                                (0, 0)
                            } else {
                                p.purge_unloaded_movies(40)
                            };
                            purged = pn;
                            purged_b = pb;
                        }
                        let mut freed = 0usize;
                        if let Ok(mut p) = player.try_lock() {
                            for _ in 0..2 {
                                let (b, a) = p.force_full_gc();
                                freed += b.saturating_sub(a);
                            }
                        }
                        trim_memory("战后回收");
                        let rss_after = rss_mb();
                        log::info!(
                            "SXDffle embed: **战后回收** 纹理 {}MB→{}MB · 丢窗口 {} 部/{}MB · **摘库 {} 部/{}MB** · GC 收 {} 万对象 · RSS {}MB → {}MB（回来 {}MB）",
                            prev_mb, cur_mb, wc, wb / (1024 * 1024), purged, purged_b / (1024 * 1024), freed / 10_000,
                            rss_before, rss_after,
                            rss_before.saturating_sub(rss_after)
                        );
                    }
                    // 0.261239/0.261242：**角色缺失既是仪表盘，也是刹车**。
                    //
                    // 241 实测：10 秒回收拿回 1051MB（漂亮），但同一场里出现
                    // `角色缺失 42 次/15s` —— 摘掉的库里有游戏之后还要用的符号。
                    // 在「懒重建」做出来之前，先让它**自动退避**：
                    //   一旦出现缺失，暂停摘库 120 秒，并把这个状态打进日志。
                    // 这样内存收益只在「摘得干净」的场景下发生，不会持续伤游戏。
                    {
                        static PURGE_PAUSE_UNTIL: std::sync::atomic::AtomicU64 =
                            std::sync::atomic::AtomicU64::new(0);
                        let miss = ruffle_core::Player::take_missing_character();
                        if miss > 0 {
                            let until = now_ms() + 120_000;
                            PURGE_PAUSE_UNTIL.store(until, Ordering::Relaxed);
                            log::warn!(
                                "SXDffle embed: **角色缺失 {} 次/15s** → 暂停摘库 120 秒（等懒重建落地）",
                                miss
                            );
                        }
                        // 把「是否暂停」暴露给摘库逻辑用。
                        PURGE_PAUSED.store(
                            now_ms() < PURGE_PAUSE_UNTIL.load(Ordering::Relaxed),
                            Ordering::Relaxed,
                        );
                    }
                    // 0.261238：**摘库不能只挂在「纹理骤降」这个边上**。
                    //
                    // 237 实测：那一场里纹理从没骤降过，于是 `战后回收` 一次没触发，
                    // 整场日志里 `Library 回收 0 个` —— 代码是对的，但没被执行。
                    // 改成常态：只要「有已 unload 的库」且 RSS 高于 1.6GB，就每 15 秒消化 40 部。
                    {
                        static PURGED_LIB: std::sync::atomic::AtomicUsize =
                            std::sync::atomic::AtomicUsize::new(0);
                        static PURGED_BYTES: std::sync::atomic::AtomicUsize =
                            std::sync::atomic::AtomicUsize::new(0);
                        if anon_mb_cached() > 1600 {
                            let (n, b) = player
                                .try_lock()
                                .ok()
                                .map(|mut p| {
                                    if PURGE_PAUSED.load(Ordering::Relaxed) {
                                        (0, 0)
                                    } else {
                                        p.purge_unloaded_movies(40)
                                    }
                                })
                                .unwrap_or((0, 0));
                            if n > 0 {
                                let total = PURGED_LIB.fetch_add(n, Ordering::Relaxed) + n;
                                PURGED_BYTES.fetch_add(b, Ordering::Relaxed);
                                log::info!(
                                    "SXDffle embed: **摘库** 本轮 {} 部/{}MB · 累计 {} 部/{}MB",
                                    n, b / (1024 * 1024), total,
                                    PURGED_BYTES.load(Ordering::Relaxed) / (1024 * 1024)
                                );
                            }
                        }
                    }
                }
                let (mesh_bytes, mesh_count) = ruffle_render_wgpu::mesh_gpu_stats();
                let tex_used = ruffle_render_wgpu::texture_used_count();
                log::info!(
                    "SXDffle embed: GPU 纹理冷热：曾被绘制 {} 个 / 存活 {} 个（未绘制 {} 个）",
                    tex_used,
                    tex_count,
                    tex_count.saturating_sub(tex_used)
                );
                let hist = ruffle_render_wgpu::texture_size_histogram();
                let tex_refs = ruffle_render_wgpu::texture_ref_count();
                let fnum = frames.load(Ordering::Relaxed).max(1);
                log::info!(
                    "SXDffle embed: 纹理引用 累计 {} 次 · 每帧平均 {} 次（存活 {} 个）",
                    tex_refs,
                    tex_refs / fnum as usize,
                    tex_count
                );
                log::info!(
                    "SXDffle embed: GPU 纹理尺寸分布 ≤32:{} ≤64:{} ≤128:{} ≤256:{} ≤512:{} >512:{}",
                    hist[0],
                    hist[1],
                    hist[2],
                    hist[3],
                    hist[4],
                    hist[5]
                );
                log::info!(
                    "SXDffle embed: GPU 位图纹理 {} 个/{}MB · Shape 网格 {} 个/{}MB",
                    tex_count,
                    tex_bytes / (1024 * 1024),
                    mesh_count,
                    mesh_bytes / (1024 * 1024)
                );
                // 把纹理拆成两类：SWF 静态美术（BitmapCharacter）与脚本 BitmapData。
                // 前者是 1.2GB 的主要来源，也是本轮降采样的对象。
                {
                    let (bm_n, bm_b) = ruffle_core::bitmap::bitmap_data::bitmap_stats();
                    let (art_n, art_b, art_saved) =
                        ruffle_core::bitmap::bitmap_data::art_texture_stats();
                    // SXDffle 0.261179：离屏纹理池。
                    //
                    // 177 战后 kgsl 730MB，而位图纹理只有 217MB —— 差 500MB。
                    // 差额就是池子里那些「按尺寸分桶、永不删除」的渲染目标。
                    {
                        let (pl_n, pl_trimmed, pl_bytes) =
                            ruffle_render_wgpu::texture_pool_stats();
                        let live_b = ruffle_render_wgpu::texture_pool_live_bytes();
                        log::info!(
                            "SXDffle embed: 离屏纹理池 {} 个桶 · 当前估算 {}MB · 累计撤掉 {} 个（估算 {}MB）",
                            pl_n,
                            live_b / (1024 * 1024),
                            pl_trimmed,
                            pl_bytes / (1024 * 1024)
                        );
                    }
                    // 0.261407：**纹理流 vs kgsl 对齐**。
                    //
                    // 406 战斗峰值：RSS 4,241MB = mimalloc 1,811 + kgsl 1,651 + raw 573 + rw-p 432，
                    // 而同一刻 GPU 账本只有 328MB —— kgsl 是账本的 5 倍。
                    // 要判断这 1.3GB 是「驱动对已销毁纹理滞留」还是「我们没记账的分配」，
                    // 必须把「累计建/删张数与字节」和 kgsl 放在同一行里按时间对齐。
                    {
                        let (c_n, c_b, f_n, f_b) = ruffle_render_wgpu::texture_churn_stats();
                        let (live_b, live_n) = ruffle_render_wgpu::texture_gpu_stats();
                        let kg = LAST_KGSL_MB.load(Ordering::Relaxed);
                        log::info!(
                            "SXDffle embed: 纹理流 累计建 {} 张/{}MB · 删 {} 张/{}MB · 存活 {} 张/{}MB · kgsl {}MB",
                            c_n,
                            c_b / (1024 * 1024),
                            f_n,
                            f_b / (1024 * 1024),
                            live_n,
                            live_b / (1024 * 1024),
                            kg
                        );
                    }
                    // 0.261408：**周期让驱动回收**（与场景无关）。
                    //
                    // 407 证据：kgsl 跟随「累计建」而非「存活」→ 驱动对已销毁纹理滞留。
                    // `device.poll(Wait)` 会推进回收队列；这里每 15 秒做一次并记录前后 kgsl，
                    // 用数据判断它是否真的能把显存还给系统。
                    {
                        let before = kgsl_mb_now();
                        let t = Instant::now();
                        let ok = ruffle_render_wgpu::backend::poll_gpu_idle(20);
                        let cost = t.elapsed().as_millis();
                        let after = kgsl_mb_now();
                        if true {
                            log::info!(
                                "SXDffle embed: GPU 回收 kgsl {}MB → {}MB（{}ms · ok={}）",
                                before,
                                after,
                                cost,
                                ok
                            );
                        }
                    }
                    log::info!(
                        "SXDffle embed: 纹理归属 · SWF静态图 {} 个/{}MB（降采样省下 {}MB）· 脚本位图 {} 个/{}MB",
                        art_n,
                        art_b / (1024 * 1024),
                        art_saved / (1024 * 1024),
                        bm_n,
                        bm_b / (1024 * 1024)
                    );
                }
                let (sm_rss, sm_anon, sm_swap) = mem_smaps_mb();
                log::info!(
                    "SXDffle embed: 进程内存 RSS {}MB · 匿名 {}MB · Swap {}MB",
                    sm_rss,
                    sm_anon,
                    sm_swap
                );
                let (sk_packets, sk_bytes, sk_max) = ruffle_core::socket::socket_stats();
                let sk_idle = match ruffle_core::socket::socket_idle_ms() {
                    Some(ms) => format!("{:.1}s", ms as f64 / 1000.0),
                    None => "从未".to_string(),
                };
                log::info!(
                    "SXDffle embed: Socket 投递 {} 次 / 累计 {}KB / 单次最大 {}KB · 最近收包 {}前",
                    sk_packets,
                    sk_bytes / 1024,
                    sk_max / 1024,
                    sk_idle
                );
                // SXDffle 0.261171：TCP 到底占了多少 —— 答案会让很多人意外。
                {
                    let (t_total, t_est, t_tx, t_rx) = tcp_socket_stats();
                    log::info!(
                        "SXDffle embed: TCP 占用 · 本进程套接字 {} 条（ESTABLISHED {}）· 内核收发队列 发 {}KB / 收 {}KB（sk_buff，**不计入 RSS**）· 用户态缓冲 ≈ {}KB（4KB×连接数）",
                        t_total,
                        t_est,
                        t_tx / 1024,
                        t_rx / 1024,
                        t_total * 4
                    );
                    // SXDffle 0.261173：每条连接一本账。
                    //
                    // 神仙道登录会连 5~7 个 socket（主服 + 跨服/分线）。
                    // 这些连接的**用户态**成本只有 4KB 读缓冲，真正的问题是
                    // 「它们会不会让游戏在后台加载别的界的资源」——
                    // 那要看它们有没有持续收包、游戏收到后有没有发 Loader.load。
                    // 这张表就是回答前半句的。
                    let stats = ruffle_frontend_utils::backends::navigator::socket_stats();
                    if !stats.is_empty() {
                        let mut items: Vec<String> = stats
                            .iter()
                            .map(|s| {
                                format!(
                                    "{} 收{}KB/发{}KB/闲{}s",
                                    s.addr.split('.').next().unwrap_or(&s.addr),
                                    s.rx / 1024,
                                    s.tx / 1024,
                                    s.idle_secs
                                )
                            })
                            .collect();
                        items.sort();
                        log::info!(
                            "SXDffle embed: TCP 明细 {} 条 · {}",
                            stats.len(),
                            items.join(" · ")
                        );
                    }
                }
                // 最近 6 包的内容头：卡住时如果包还在来，这四个字节能看出是不是同一路数据。
                let rp = ruffle_core::socket::recent_packets();
                if !rp.is_empty() {
                    let items: Vec<String> = rp
                        .iter()
                        .rev()
                        .take(6)
                        .map(|(ms, n, h)| {
                            format!(
                                "{:.1}s/{}B/{:02x}{:02x}{:02x}{:02x}",
                                *ms as f64 / 1000.0,
                                n,
                                h[0],
                                h[1],
                                h[2],
                                h[3]
                            )
                        })
                        .collect();
                    log::info!("SXDffle embed: 最近收包 {}", items.join(" · "));
                }
                // 正则编译：命中率低说明缓存没起作用，编译耗时会直接反映到长帧上。
                {
                    let (rc, rh, rus) = ruffle_core::sxd_watch::regexp_stats();
                    if rc + rh > 0 {
                        log::info!(
                            "SXDffle embed: 正则编译 {} 次 / 缓存命中 {} 次 / 累计 {}ms",
                            rc,
                            rh,
                            rus / 1000
                        );
                    }
                }
                // Loader 生命周期：启动 vs init 完成，差值就是「还挂着没回来的加载」。
                let (ls, li, lidle, lurl) = ruffle_core::sxd_watch::loader_stats();
                if ls > 0 {
                    log::info!(
                        "SXDffle embed: Loader 启动 {} / init 完成 {} / 差 {} · 最近启动 {:.1}s 前 {}",
                        ls,
                        li,
                        ls.saturating_sub(li),
                        lidle as f64 / 1000.0,
                        lurl
                    );
                    let pend = ruffle_core::sxd_watch::loader_pending();
                    if !pend.is_empty() {
                        let items: Vec<String> = pend
                            .iter()
                            .map(|(u, ms)| {
                                format!(
                                    "{:.0}s {}",
                                    *ms as f64 / 1000.0,
                                    u.rsplit('/').next().unwrap_or(u)
                                )
                            })
                            .collect();
                        log::info!(
                            "SXDffle embed: 未完成加载 {} 个 · {}",
                            pend.len(),
                            items.join(" · ")
                        );
                    }
                }
                // 发送侧：卡住时「游戏到底有没有把请求发出去」。
                let (txn, txb, txidle) = ruffle_core::socket::socket_tx_stats();
                if txn > 0 {
                    let idle = match txidle {
                        Some(ms) => format!("{:.1}s", ms as f64 / 1000.0),
                        None => "从未".to_string(),
                    };
                    let rs = ruffle_core::socket::recent_sends();
                    let items: Vec<String> = rs
                        .iter()
                        .rev()
                        .take(4)
                        .map(|(ms, n, h)| {
                            format!(
                                "{:.1}s/{}B/{:02x}{:02x}{:02x}{:02x}",
                                *ms as f64 / 1000.0,
                                n,
                                h[0],
                                h[1],
                                h[2],
                                h[3]
                            )
                        })
                        .collect();
                    log::info!(
                        "SXDffle embed: Socket 发送 {} 次 / 累计 {}KB · 失败 {} 次 · 最近发送 {}前 {}",
                        txn,
                        txb / 1024,
                        ruffle_core::socket::socket_send_fail_count(),
                        idle,
                        items.join(" · ")
                    );
                }

                // CoerceS 归因（0.261136）：对象转字符串的总量、慢点、单次最坏。
                let (co_n, co_us, co_slow, co_worst) = ruffle_core::sxd_watch::coerce_stats();
                if co_n > 0 {
                    log::info!(
                        "SXDffle embed: CoerceS 对象 {} 次 / 累计 {}ms / 慢(≥1.5ms) {} 次 / 最坏 {}ms",
                        co_n,
                        co_us / 1000,
                        co_slow,
                        co_worst / 1000
                    );
                }
                let co_top = ruffle_core::sxd_watch::take_coerce_top();
                if !co_top.is_empty() {
                    let line: Vec<String> = co_top
                        .iter()
                        .take(5)
                        .map(|(name, n, us)| format!("{}({}次/{}ms)", name, n, us / 1000))
                        .collect();
                    log::info!("SXDffle embed: CoerceS 慢点 TOP {}", line.join(" · "));
                }
                log::info!(
                    "SXDffle embed: 累计分配 ScriptObject {} 个 · 字符串 {} 个",
                    so_count,
                    str_count
                );
                if !obj_top.is_empty() {
                    let line: Vec<String> = obj_top
                        .iter()
                        .map(|(name, n)| format!("{}={}万", name, n / 10_000))
                        .collect();
                    log::info!("SXDffle embed: 新建对象 TOP {}", line.join(" "));
                }
                let (bm_count, bm_bytes) = ruffle_core::bitmap::bitmap_data::bitmap_stats();
                let (ds_count, ds_saved) =
                    ruffle_core::bitmap::bitmap_data::bitmap_downscale_stats();
                log::info!(
                    "SXDffle embed: 位图降采样 {} 张 · 累计省下 {}MB",
                    ds_count,
                    ds_saved / (1024 * 1024)
                );
                // SXDffle 0.261175：**必须把 Swap 一起报**。
                //
                // 173 和 174 对比时踩过这个坑：173 终局 RSS 2836MB 看着比 174 的 3531MB 好，
                // 实际上 173 有 1890MB 被压进 zram —— 真实工作集是 4726MB，比 174 的 3560MB 更大。
                // 只看 RSS，换出越多的版本反而显得越省。
                let (_, _, sw_mb) = mem_smaps_mb_cached();
                // 0.261245：把 RSS 拆成匿名（真占用）与文件（可丢弃）。
                let (anon_mb, file_mb) = rss_anon_file_mb().unwrap_or((0, 0));
                log::info!(
                    "SXDffle embed: 运行中 RSS {}MB（峰值 {}MB）· 匿名 {}MB · 文件 {}MB（可丢弃）· Swap {}MB = 合计 {}MB · 已渲染 {} 帧 · GC {} 个/债务 {:.0} · 位图 {} 个/{}MB · 泵 {} 批",
                    mb,
                    peak_rss_mb(),
                    anon_mb,
                    file_mb,
                    sw_mb,
                    mb + sw_mb,
                    frames.load(Ordering::Relaxed),
                    gc_count,
                    gc_debt,
                    bm_count,
                    bm_bytes / (1024 * 1024),
                    gc_pump_batches
                );
                // 0.261464: CPU 线也要有映射 TOP —— 只有 mimalloc 账目看不出非堆的 370MB 是谁。
                #[cfg(feature = "cpu_renderer")]
                {
                    let top = mem_top_mappings(8);
                    let parts: Vec<String> = top
                        .iter()
                        .map(|(name, mb)| format!("{}={}MB", name, mb))
                        .collect();
                    log::info!("SXDffle mem[CPU]: 映射 TOP {}", parts.join(" · "));
                    // 0.261472: 单个最大的匿名段（定位那 ~490MB 的 [anon rw-p]）。
                    let segs = mem_top_segments(8);
                    let segline: Vec<String> = segs
                        .iter()
                        .map(|(name, mb)| format!("{}={}MB", name, mb))
                        .collect();
                    log::info!("SXDffle mem[CPU]: 单段 TOP {}", segline.join(" · "));                    log::info!("SXDffle 图片统计: 失败 {} 张（累计）", ruffle_core::loader::image_load_fail_count());                    let (lb, lc) = crate::large_mmap_stats();                    log::info!("SXDffle mem[CPU]: 大块 mmap {} 块 / {}MB（>=256KB 直通）", lc, lb / (1024 * 1024));
                    // 0.261469: 内存构成（GC slab / 位图 / SWF）。
                    let (bm_n2, bm_b2) = ruffle_core::bitmap::bitmap_data::bitmap_stats();
                    let (mv_n2, _mv_c2, mv_b2) = ruffle_core::swf_load_stats();
                    log::info!(
                        "SXDffle mem[CPU]: 构成 · GC slab {}MB · 位图 {}个/{}MB · SWF {}部/{}MB · 压缩→解压 {}→{}MB",
                        ruffle_core::Player::gc_slab_bytes() / (1024 * 1024),
                        bm_n2,
                        bm_b2 / (1024 * 1024),
                        mv_n2,
                        mv_b2 / (1024 * 1024),
                        ruffle_core::swf_load_stats().1 / (1024 * 1024),
                        ruffle_core::swf_load_stats().2 / (1024 * 1024),
                    );
                    let (swf_ok, swf_fail, swf_bytes) =
                        ruffle_frontend_utils::backends::navigator::swf_load_stats();
                    log::info!(
                        "SXDffle SWF 统计: 成功 {} · 失败 {} · 累计 {}MB",
                        swf_ok,
                        swf_fail,
                        swf_bytes / (1024 * 1024)
                    );
                }
                // 0.261360: dump frame-time percentiles every 15s (same cadence as RSS).
                // 0.261384：每 4 次（约 60 秒）打一次 mimalloc 统计 JSON，
                // 判定 idle 1.1GB 里「活块 / 保留空页」各占多少。
                {
                    static MI_TICK: std::sync::atomic::AtomicU64 =
                        std::sync::atomic::AtomicU64::new(0);
                    let n = MI_TICK.fetch_add(1, Ordering::Relaxed);
                    if n % 4 == 0 {
                        log_mi_stats_json();
                        // 0.261386：**验证废弃页能否被 collect 回收**。
                        //
                        // 385 的 idle 数据：pages_abandoned.current = 6,584（411MB），
                        // 而周期性「内存归还」走的是 malloc_trim/mallopt（scudo 的路径），
                        // 对 mimalloc 完全无效，日志里每次都是「削 0MB」。
                        // 这里在渲染线程上显式 mi_collect(true) 一次，前后对比废弃页数：
                        //   · 明显下降 → 之前只是没触发回收，加进闲置节拍即可
                        //   · 不变      → 这些页在 mimalloc 的全局废弃链表里不参与 collect，
                        //                 只能从「减少线程创建」入手
                        log_thread_names();
                        let ab_before = mi_abandoned_pages().unwrap_or(0);
                        let rss_before = rss_mb();
                        // 0.261400：先收集本线程默认堆，再遍历 subprocess 所有堆分别收集。
                        // 后者才是「别的线程 cross-thread free 留下的废弃页」的归还路径。
                        unsafe { libmimalloc_sys::mi_collect(true) };
                        let ab_mid = mi_abandoned_pages().unwrap_or(0);
                        let heaps = collect_all_heaps();
                        let ab_after = mi_abandoned_pages().unwrap_or(0);
                        log::info!(
                            "SXDffle embed: 全堆收集 {} 个 heap · 废弃页 {} → {} → {} · RSS {}MB → {}MB",
                            heaps,
                            ab_before,
                            ab_mid,
                            ab_after,
                            rss_before,
                            rss_mb()
                        );
                    }
                }
                {
                    let mut hist = [0u64; 256];
                    let mut total = 0u64;
                    for i in 0..256 {
                        hist[i] = FRAME_HIST[i].swap(0, Ordering::Relaxed);
                        total += hist[i];
                    }
                    if total >= 30 {
                        let pct = |p: f64| -> usize {
                            let target = (total as f64 * p).ceil() as u64;
                            let mut acc = 0u64;
                            for i in 0..256 {
                                acc += hist[i];
                                if acc >= target {
                                    return i * 4;
                                }
                            }
                            1020
                        };
                        log::info!(
                            "SXDffle embed: 帧时间分位 p50 {}ms · p90 {}ms · p95 {}ms · p99 {}ms · 真实max {}ms · 样本 {} 帧",
                            pct(0.50),
                            pct(0.90),
                            pct(0.95),
                            pct(0.99),
                            // 0.261366：**真实最大值**。以前这里打的是 p99.9，
                            // 名称却写 max —— 361 日志因此显示 max 168ms，
                            // 而长帧记录里真实最大是 15.9 秒。分位数不能代替最大值。
                            {
                                let mut hi = 0usize;
                                for i in 0..256 {
                                    if hist[i] > 0 {
                                        hi = i;
                                    }
                                }
                                hi * 4
                            },
                            total
                        );
                    }
                }
                // 运行期也要归还：一局页游每帧都会产生/丢弃整屏大小的纹理，
                // allocator 只把它们留在空闲链表里，RSS 会以 ~4MB/帧 的速度涨到 1.5GB，
                // 然后 C++ 侧分配失败 → SIGABRT。超过 800MB 就顺手 trim 一次。
                if mb > 800 {
                    trim_memory("运行中");
                }
            }

            // 常态化回收：每 20 秒、对象数超过 300 万时，连跑几轮完整 GC。
            //
            // 实测 gc-arena 的 sweep 是增量的：一次 1000 万债务只能扫掉一小部分
            // （945 万对象时只降 9%），而"紧急回收"连跑 6 轮能把 2136 万降到 169 万。
            // 也就是说，之前每分钟只跑一次的预算根本不够，垃圾一直堆在堆里。
            if last_full_gc.elapsed() >= Duration::from_secs(20) {
                last_full_gc = Instant::now();
                let count = {
                    let p = player.lock().unwrap();
                    p.gc_stats().0
                };
                if count > 3_000_000 {
                    // 0.261208：**这里是 8 秒冻结剩下的那一半**。
                    //
                    // 原来每 20 秒、只要对象数 >300 万，就**连跑最多 4 次整堆 force_full_gc**。
                    // 战报期堆就是 300 万~3100 万，于是这个闸门一直成立：
                    // 日志里 `常态回收 GC ...（耗时 4868ms / 1392ms / 1283ms / 1195ms）`
                    // 全是它。它绕过了所有预算，是 400 条长帧里最大的一股。
                    //
                    // 现在：一次只出一片预算内的量，节奏由 Sched 的单价 EWMA 决定。
                    let t0 = Instant::now();
                    let mut p = player.lock().unwrap();
                    let mut total_before = count;
                    let mut total_after = count;
                    // 0.261218：恢复 207 的做法 —— 一次跑满最多 4 轮整堆。
                    // 整堆一定能走完一轮标记-清除，这是切片做不到的；
                    // 代价就是那 1~5 秒的停顿，但实测总长帧数反而最少。
                    for _ in 0..4 {
                        let (b, a) = p.force_full_gc();
                        total_before = b;
                        total_after = a;
                        if b == a {
                            break;
                        }
                    }
                    drop(p);
                    log::info!(
                        "SXDffle embed: 常态回收 GC {} → {} 个对象（耗时 {}ms）",
                        total_before,
                        total_after,
                        t0.elapsed().as_millis()
                    );
                    trim_memory("常态回收后");
                }
            }
        }

        // 6c. 睡到下一帧，或被新消息唤醒
        let timeout = if stop_at.is_some() {
            Duration::from_millis(30)
        } else {
            next_frame
                .saturating_duration_since(Instant::now())
                .max(Duration::from_millis(1))
        };

        // 0.261187：本轮**请求**睡多久（`time_til_next_frame()` 的结果）。
        if !render_paused && stop_at.is_none() {
            TIMEOUT_US_TOTAL.fetch_add(timeout.as_micros() as u64, Ordering::Relaxed);
        }

        // SXDffle 0.261187：工作段到此为止 —— 先把「其他」算出来，再进睡眠。
        //
        // 只在正常运行时累计：暂停（Surface 已销毁）和收尾阶段不进 tick/render，
        // 那些轮次会把「其他」记成整个循环开销，污染平均。
        if !render_paused && stop_at.is_none() {
            let work_us = iter_start.elapsed().as_micros() as u64;
            let d_tick = TICK_US_TOTAL
                .load(Ordering::Relaxed)
                .saturating_sub(iter_tick0);
            let d_render = RENDER_US_TOTAL
                .load(Ordering::Relaxed)
                .saturating_sub(iter_render0);
            WORK_US_TOTAL.fetch_add(work_us, Ordering::Relaxed);
            OTHER_US_TOTAL.fetch_add(work_us.saturating_sub(d_tick + d_render), Ordering::Relaxed);
        }
        let sleep_t0 = Instant::now();

        match rx.recv_timeout(timeout) {
            Ok(msg) => {
                if !handle_msg(
                    msg,
                    &player,
                    &mut window,
                    &mut render_paused,
                    &mut zoom,
                    &mut view_w,
                    &mut view_h,
                    Some(&mut stop_at),
                    scale_factor,
                ) {
                    break;
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }

        // 0.261187：睡眠段结算（`recv_timeout` 真正等掉的时间）。
        if !render_paused && stop_at.is_none() {
            SLEEP_US_TOTAL.fetch_add(
                sleep_t0.elapsed().as_micros() as u64,
                Ordering::Relaxed,
            );
        }
    }

    // ---- 7. 收尾 ----
    //
    // 分阶段释放并各留一行日志：SIGABRT 常发生在 EGL/音频的析构里，
    // 只有知道"卡在 player 还是 Surface"，下次日志才能直接指认。
    let count_before = std::sync::Arc::strong_count(&player);
    log::info!(
        "SXDffle embed: 渲染循环结束，开始释放 player（引用计数={}）",
        count_before
    );

    // 收尾等待已在主循环里完成（Stop 后最多 6 秒，让在途请求自己结束）。
    // 这里只补一句日志：如果仍 >1，说明还有请求没返回，Player 会随它们一起
    // 延后释放 —— 这是可控的（不会崩），只是内存晚一点回收。
    if count_before > 1 {
        log::warn!(
            "SXDffle embed: 仍有 {} 个引用持有 player（加载未完成），将随请求结束释放",
            count_before - 1
        );
    }

    drop(player);
    log::info!("SXDffle embed: player 已释放，开始释放 Surface（RSS {}MB）", rss_mb());
    drop(window);
    log::info!("SXDffle embed: Surface 已释放");
    trim_memory("会话结束");
    Ok(())
}

/// 处理一条消息。返回 `false` 表示要退出循环。
fn handle_msg(
    msg: EmbedMsg,
    player: &Arc<Mutex<Player>>,
    window: &mut Option<AndroidSurfaceWindow>,
    render_paused: &mut bool,
    zoom: &mut f64,
    view_w: &mut u32,
    view_h: &mut u32,
    stop_at: Option<&mut Option<Instant>>,
    scale_factor: impl Fn(f64) -> f64,
) -> bool {
    match msg {
        EmbedMsg::Stop => {
            log::info!("SXDffle embed: 收到停止指令，进入收尾等待");
            crate::crash::set_stage(8);
            player.lock().unwrap().set_is_playing(false);
            if let Some(slot) = stop_at {
                *slot = Some(Instant::now());
            }
            return true;
        }
        EmbedMsg::Task(task) => {
            // 注意：这里**不能**持锁。future 内部会自行 lock Player，
            // 若外层已持有，同线程不可重入的 Mutex 会直接死锁。
            task.run();
        }
        EmbedMsg::Touch { phase, x, y } => {
            // 0.261475：呈现是居中的，触摸坐标要减掉 letterbox 偏移。
            let ox = PRESENT_OFF_X.load(Ordering::Relaxed) as f64;
            let oy = PRESENT_OFF_Y.load(Ordering::Relaxed) as f64;
            let x = x - ox;
            let y = y - oy;
            let event = match phase {
                PHASE_DOWN => PlayerEvent::MouseDown {
                    x,
                    y,
                    button: MouseButton::Left,
                    index: None,
                },
                PHASE_MOVE => PlayerEvent::MouseMove { x, y },
                _ => PlayerEvent::MouseUp {
                    x,
                    y,
                    button: MouseButton::Left,
                },
            };
            player.lock().unwrap().handle_event(event);
        }
        EmbedMsg::Scroll { dy } => {
            player
                .lock()
                .unwrap()
                .handle_event(PlayerEvent::MouseWheel {
                    delta: MouseWheelDelta::Pixels(dy),
                });
        }
        EmbedMsg::Key { down, tag } => {
            if let Some(desc) = crate::keycodes::key_tag_to_key_descriptor(&tag) {
                let event = if down {
                    PlayerEvent::KeyDown { key: desc }
                } else {
                    PlayerEvent::KeyUp { key: desc }
                };
                let mut p = player.lock().unwrap();
                p.handle_event(event);
                if down {
                    if let ruffle_core::events::LogicalKey::Character(c) = desc.logical_key {
                        p.handle_event(PlayerEvent::TextInput { codepoint: c });
                    }
                }
            }
        }
        EmbedMsg::Resize { width, height } => {
            let (w, h) = (width.max(1), height.max(1));
            if w == *view_w && h == *view_h {
                return true;
            }
            *view_w = w;
            *view_h = h;

            log::info!("SXDffle embed: 尺寸变更 {}x{}", w, h);
            let mut p = player.lock().unwrap();

            // 重建 swapchain：Android 的 Surface 在尺寸变化后，旧的 EGLSurface 已失效，
            // 必须重新创建，否则 present 会静默失败（画面冻结在旧帧）。
            #[cfg(not(feature = "cpu_renderer"))]
            if let Some(renderer) = <dyn Any>::downcast_mut::<WgpuRenderBackend<SwapChainTarget>>(
                p.renderer_mut(),
            ) {
                unsafe {
                    if let Err(e) = renderer.recreate_surface_unsafe(
                        wgpu::SurfaceTargetUnsafe::RawHandle {
                            raw_display_handle: Some(RawDisplayHandle::Android(
                                AndroidDisplayHandle::new(),
                            )),
                            raw_window_handle: match window.as_ref() {
                                Some(w) => w.handle(),
                                None => return true,
                            },
                        },
                        (w, h),
                    ) {
                        log::error!("SXDffle embed: 重建 surface 失败: {e}");
                    }
                }
            }

            p.set_viewport_dimensions(ViewportDimensions {
                width: w,
                height: h,
                scale_factor: scale_factor(*zoom),
            });
        }
        EmbedMsg::SetRenderPaused(paused) => {
            *render_paused = paused;
            log::info!(
                "SXDffle embed: 渲染{}（player 与网络连接保持）",
                if paused { "已暂停" } else { "已恢复" }
            );
        }
        EmbedMsg::AttachSurface(new_window) => {
            // 切回前台：Surface 是系统新建的，旧的 ANativeWindow 已经失效，
            // 必须用新的重建 swapchain，否则 present 会失败。
            let (w, h) = (new_window.width().max(1) as u32, new_window.height().max(1) as u32);
            log::info!("SXDffle embed: 挂载新 Surface {}x{}", w, h);
            *window = Some(new_window);

            let mut p = player.lock().unwrap();
            #[cfg(not(feature = "cpu_renderer"))]
            if let Some(renderer) =
                <dyn Any>::downcast_mut::<WgpuRenderBackend<SwapChainTarget>>(p.renderer_mut())
            {
                if let Some(wref) = window.as_ref() {
                    unsafe {
                        if let Err(e) = renderer.recreate_surface_unsafe(
                            wgpu::SurfaceTargetUnsafe::RawHandle {
                                raw_display_handle: Some(RawDisplayHandle::Android(
                                    AndroidDisplayHandle::new(),
                                )),
                                raw_window_handle: wref.handle(),
                            },
                            (w, h),
                        ) {
                            log::error!("SXDffle embed: 重建 surface 失败: {e}");
                        }
                    }
                }
            }
            *view_w = w;
            *view_h = h;
            p.set_viewport_dimensions(ViewportDimensions {
                width: w,
                height: h,
                scale_factor: scale_factor(*zoom),
            });
        }
        EmbedMsg::SetStageSize(w, h) => {
            let (tw, th) = if w == 0 || h == 0 {
                // 恢复 SWF 自带尺寸
                let mut p = player.lock().unwrap();
                (p.movie_width(), p.movie_height())
            } else {
                (w, h)
            };
            apply_stage_size(player, tw, th);
        }
        EmbedMsg::TrimMemory => {
            let mut p = player.lock().unwrap();
            let (before, _) = p.gc_stats();
            p.force_gc();
            let (after, _) = p.gc_stats();
            drop(p);
            log::info!(
                "SXDffle embed: 系统内存紧张，强制 GC {} → {} 个对象",
                before,
                after
            );
            trim_memory("系统内存紧张");
            // 再主动把匿名页压进 zram：mi_collect 只能还「完全空闲」的页，
            // 而系统要的是「RSS 变小」，PAGEOUT 能压走**还在用但暂时不需要**的页。
            {
                let before = rss_mb();
                let (n, bytes, failed) = pageout_anon_pages(256 * 1024);
                log::warn!(
                    "SXDffle embed: 压出匿名页 {} 段 / {}MB（失败 {} 段）· RSS {}MB → {}MB",
                    n,
                    bytes / (1024 * 1024),
                    failed,
                    before,
                    rss_mb()
                );
            }
            // 只有在「系统主动要求释放」时才做分配器的完整归还。
            //
            // 原因：mimalloc 会把已释放的页留在自己的 segment 里不还给内核
            // （真机实测：GC 堆 184MB + 位图 186MB，而 [anon:mimalloc] 高达 1760MB，
            // 其中约 1.4GB 是空闲页）。这正是「离开场景/断线后内存不掉、
            // 切后台才掉」的原因 —— 掉的那部分就是系统强制回收的。
            //
            // mi_collect(true) 会锁住所有线程的堆、耗时可达数秒，
            // 所以绝不能周期性调用（0.261068 就是这样把加载流程卡死的），
            // 只放在 onTrimMemory 这种「本来就在后台/内存紧张」的时刻。
            unsafe { libmimalloc_sys::mi_collect(true) };
            trim_memory("分配器归还后");
        }
        EmbedMsg::ExternalCallSync { name, args, reply } => {
            let values = parse_external_args(&args);
            let mut p = player.lock().unwrap();
            let result = p.call_internal_interface(&name, values);
            let json = serde_json::to_string(&external_to_json(&result))
                .unwrap_or_else(|_| "null".to_string());
            let _ = reply.send(json);
        }
        EmbedMsg::ExternalCall { name, args } => {
            let values = parse_external_args(&args);
            let mut p = player.lock().unwrap();
            let _ = p.call_internal_interface(&name, values);
            log::info!("SXDffle embed: JS 调用回调 {}", name);
        }
        EmbedMsg::SetZoom(z) => {
            let z = z.clamp(0.4, 4.0);
            if (z - *zoom).abs() < f64::EPSILON {
                return true;
            }
            *zoom = z;
            log::info!("SXDffle embed: 缩放 -> {:.2}x", z);
            player.lock().unwrap().set_viewport_dimensions(ViewportDimensions {
                width: *view_w,
                height: *view_h,
                scale_factor: scale_factor(z),
            });
        }
    }
    true
}

/// 覆盖舞台尺寸并重建矩阵。
///
/// `set_movie_size` 只写字段、不触发重排，必须紧跟 `build_matrices`，
/// 否则 `Stage.stageWidth` 变了但画面还是旧布局。
fn apply_stage_size(player: &Arc<Mutex<Player>>, w: u32, h: u32) {
    if w == 0 || h == 0 {
        return;
    }
    let mut p = match player.lock() {
        Ok(g) => g,
        Err(_) => return,
    };
    p.mutate_with_update_context(|ctx| {
        let stage = ctx.stage;
        stage.set_movie_size(w, h);
        stage.build_matrices(ctx);
    });
    log::info!("SXDffle embed: 舞台尺寸 -> {}x{}", w, h);
}

// ---------------------------------------------------------------------------
// 对外操作（供 JNI 层调用）
// ---------------------------------------------------------------------------

impl EmbedSession {
    pub fn resize(&self, width: u32, height: u32) {
        self.send(EmbedMsg::Resize { width, height });
    }

    pub fn touch(&self, phase: u8, x: f32, y: f32) {
        self.send(EmbedMsg::Touch {
            phase,
            x: x as f64,
            y: y as f64,
        });
    }

    pub fn scroll(&self, dy: f32) {
        self.send(EmbedMsg::Scroll { dy: dy as f64 });
    }

    pub fn key(&self, down: bool, tag: String) {
        self.send(EmbedMsg::Key { down, tag });
    }

    pub fn set_zoom(&self, zoom: f32) {
        self.send(EmbedMsg::SetZoom(zoom as f64));
    }

    /// 运行时修改舞台尺寸；传 0,0 恢复 SWF 自带值。
    pub fn set_stage_size(&self, w: u32, h: u32) {
        self.send(EmbedMsg::SetStageSize(w, h));
    }

    /// 暂停/恢复渲染。暂停期间 player 与网络连接保持活着。
    pub fn set_render_paused(&self, paused: bool) {
        self.send(EmbedMsg::SetRenderPaused(paused));
    }

    /// 切回前台后挂上新 Surface。
    pub fn attach_surface(&self, window: AndroidSurfaceWindow) {
        self.send(EmbedMsg::AttachSurface(window));
    }

    /// 系统内存紧张时调用：跑一次 GC 并把空闲页还给内核。
    pub fn trim_memory_now(&self) {
        self.send(EmbedMsg::TrimMemory);
    }

    /// 网页 JS 调用 SWF 注册的回调（ExternalInterface.addCallback）。
    pub fn external_call(&self, name: String, args: String) {
        self.send(EmbedMsg::ExternalCall { name, args });
    }

    /// 同步版本：等引擎把返回值算出来再返回（最长 300ms，超时返回 null）。
    ///
    /// 页面常用 `while (!swf_is_load())` 这种轮询，没有返回值就会一直判定未加载。
    pub fn external_call_sync(&self, name: String, args: String) -> String {
        let (tx, rx) = channel();
        self.send(EmbedMsg::ExternalCallSync {
            name,
            args,
            reply: tx,
        });
        rx.recv_timeout(Duration::from_millis(300))
            .unwrap_or_else(|_| "null".to_string())
    }
}

