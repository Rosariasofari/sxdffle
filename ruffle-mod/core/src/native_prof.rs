//! SXDffle 0.261178：**原生操作耗时账本**。
//!
//! 176/177 的日志把「战斗卡」定位到了 tick 段：单帧 100~800ms，而 AVM2 只执行
//! 几万条指令（正常解释器 20~50ns/条，算下来不到 5ms）。也就是说**时间不在解释器里**，
//! 而是在少数几个「一条指令背后挂着几十毫秒 native 工作」的调用上。
//!
//! 之前的 `AVM2 热点(次数/耗时)` 是按采样间隔归因的：`Dup 36%/72%` 这种结果
//! 说明它把「两条指令之间的墙钟时间」算到了前一条指令头上（Dup 后面常跟着
//! 一次 native 调用）。那张表能看次数分布，**不能看耗时分布**。
//!
//! 这里换一种做法：直接在可疑的原生入口上掐表。桶是固定的（编译期常量数组），
//! 每次调用两次 `Instant::now()`（约 40ns），BitmapData 这类操作每帧调用次数是
//! 几十到几百，开销完全可忽略；而它给出的数字是**精确的**。
//!
//! 目的很单纯：回答「这 300ms 是谁花的」。

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

/// 桶数量。
pub const BUCKETS: usize = 6;

/// 桶名（日志直接用）。
pub const NAMES: [&str; BUCKETS] = [
    "BitmapData.draw",
    "copyPixels",
    "fillRect",
    "blend/transform",
    "new BitmapData",
    "applyFilter",
];

static US: [AtomicU64; BUCKETS] = [const { AtomicU64::new(0) }; BUCKETS];
static COUNT: [AtomicU64; BUCKETS] = [const { AtomicU64::new(0) }; BUCKETS];

/// 作用域计时器：构造时开始，析构时记账。
pub struct Timer(usize, Instant);

impl Timer {
    #[inline]
    pub fn new(bucket: usize) -> Self {
        Self(bucket.min(BUCKETS - 1), Instant::now())
    }
}

impl Drop for Timer {
    #[inline]
    fn drop(&mut self) {
        let us = self.1.elapsed().as_micros() as u64;
        US[self.0].fetch_add(us, Ordering::Relaxed);
        COUNT[self.0].fetch_add(1, Ordering::Relaxed);
    }
}

/// `(次数, 耗时微秒)` 快照。
pub fn snapshot() -> [(u64, u64); BUCKETS] {
    let mut out = [(0u64, 0u64); BUCKETS];
    for i in 0..BUCKETS {
        out[i] = (
            COUNT[i].load(Ordering::Relaxed),
            US[i].load(Ordering::Relaxed),
        );
    }
    out
}
