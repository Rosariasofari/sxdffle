//! SXDffle 0.261180：AS3 容器缩容时的容量回收。
//!
//! # 问题
//!
//! `Array.length = 0`、`ByteArray.length = 0`、`ByteArray.clear()`、`Vector` 缩容 ——
//! 上游一律走 `Vec::resize` / `Vec::clear`，而 Rust 的 `Vec` **缩小时不释放容量**。
//!
//! 战报里这是最常见的模式：
//!
//! ```as3
//! var buf:ByteArray = new ByteArray();
//! socket.readBytes(buf, 0, 0);   // 一口气写 8MB
//! parse(buf);                    // 用完
//! buf.length = 0;                // ← 8MB 还挂在那里，永不释放
//! ```
//!
//! 177 的实测：`AS3执行` 大块 388MB、`1M-8M` 档 112MB（全是脚本侧的缓冲区）。
//! 这些数组逻辑上已经空了，物理上还占着。
//!
//! # 为什么不无脑 `shrink_to_fit`
//!
//! 它会触发 `realloc`（新分配 + 拷贝 + 释放）。一个 16MB 的数组拷贝要 1~2ms，
//! 如果游戏在对象池里反复 `length = 0` / `push`，就会变成抖动 ——
//! **省了内存，卡了帧**，正是 0.261174 在纹理上踩过的坑。
//!
//! 所以加三道闸门：
//!
//! 1. **绝对大小**：容量小于 256KB 一律不管（小数组的回收收益抵不上 realloc 成本）。
//! 2. **缩得够狠**：只有「新长度 < 容量 / 4」才动 —— 缩一点点说明马上还要长回去。
//! 3. **留余量**：收缩目标是 `长度 × 2`，不是精确长度。下次增长到 2 倍以内不用重新分配。
//!
//! 256KB 以上在 mimalloc 里走「大对象」路径，释放时直接 `munmap`，
//! 所以回收是**真的还给系统**，不是留在分配器里当碎片。

use std::sync::atomic::{AtomicUsize, Ordering};

/// 触发收缩的最小容量（字节）。低于这个值不动。
pub const SHRINK_MIN_BYTES: usize = 256 * 1024;

static SHRUNK_BYTES: AtomicUsize = AtomicUsize::new(0);
static SHRUNK_COUNT: AtomicUsize = AtomicUsize::new(0);
static SHRUNK_CALLS: AtomicUsize = AtomicUsize::new(0);

/// 尝试收缩一个 `Vec` 的容量，返回实际释放的字节数（0 = 没动）。
#[inline]
pub fn shrink_vec<T>(v: &mut Vec<T>) -> usize {
    let esize = std::mem::size_of::<T>().max(1);
    let cap = v.capacity();
    let cap_bytes = cap.saturating_mul(esize);
    if cap_bytes < SHRINK_MIN_BYTES {
        return 0;
    }
    SHRUNK_CALLS.fetch_add(1, Ordering::Relaxed);
    // 只用 1/4 以下才收缩：缩一点点说明马上还要长回去。
    if v.len().saturating_mul(4) > cap {
        return 0;
    }
    // 留 2 倍余量，下次增长到 2 倍以内不用重新分配。
    let target = v.len().saturating_mul(2).max(16);
    v.shrink_to(target);
    let after = v.capacity().saturating_mul(esize);
    let freed = cap_bytes.saturating_sub(after);
    if freed > 0 {
        SHRUNK_BYTES.fetch_add(freed, Ordering::Relaxed);
        SHRUNK_COUNT.fetch_add(1, Ordering::Relaxed);
    }
    freed
}

/// 清空并释放容量（用于 `ByteArray.clear()` 这类明确的「我不要了」）。
#[inline]
pub fn clear_vec<T>(v: &mut Vec<T>) -> usize {
    let esize = std::mem::size_of::<T>().max(1);
    let cap_bytes = v.capacity().saturating_mul(esize);
    v.clear();
    if cap_bytes < SHRINK_MIN_BYTES {
        return 0;
    }
    SHRUNK_CALLS.fetch_add(1, Ordering::Relaxed);
    v.shrink_to_fit();
    let after = v.capacity().saturating_mul(esize);
    let freed = cap_bytes.saturating_sub(after);
    if freed > 0 {
        SHRUNK_BYTES.fetch_add(freed, Ordering::Relaxed);
        SHRUNK_COUNT.fetch_add(1, Ordering::Relaxed);
    }
    freed
}

/// `(累计释放字节, 实际收缩次数, 调用次数)`。
///
/// 调用次数远大于收缩次数是正常的 —— 大部分缩容没到 1/4 阈值。
pub fn stats() -> (usize, usize, usize) {
    (
        SHRUNK_BYTES.load(Ordering::Relaxed),
        SHRUNK_COUNT.load(Ordering::Relaxed),
        SHRUNK_CALLS.load(Ordering::Relaxed),
    )
}
