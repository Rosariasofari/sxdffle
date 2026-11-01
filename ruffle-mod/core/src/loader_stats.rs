//! SXDffle：资源加载/卸载行为统计。
//!
//! 目的只有一个：回答「游戏自己会不会卸载资源」。
//! 如果 `load` 有几百次而 `unload` 只有个位数，那内存只增不减就是游戏侧行为，
//! 引擎必须兜底（LRU / 场景切换回收）；反之则要查引擎的释放路径。
use std::sync::atomic::{AtomicUsize, Ordering};

static LOADS: AtomicUsize = AtomicUsize::new(0);
static LOAD_BYTES: AtomicUsize = AtomicUsize::new(0);
static UNLOADS: AtomicUsize = AtomicUsize::new(0);
static UNLOADS_WITH_CONTENT: AtomicUsize = AtomicUsize::new(0);
static UNLOAD_BYTES: AtomicUsize = AtomicUsize::new(0);
/// 卸载后真正回收掉的 MovieLibrary 个数。
static LIBRARIES_PRUNED: AtomicUsize = AtomicUsize::new(0);

pub fn note_library_pruned() {
    LIBRARIES_PRUNED.fetch_add(1, Ordering::Relaxed);
}

pub fn libraries_pruned() -> usize {
    LIBRARIES_PRUNED.load(Ordering::Relaxed)
}

// SXDffle 0.261158：摘库判据的「跳过原因」。
//
// 0.261157 之后 `摘除闲置电影库` 只剩零星几次，而 `SWF 数据常驻` 稳在 349 部，
// 光看总数分不清是「真的都还在用」还是「判据永远不成立」。
// 这两个计数器直接给出答案：
//   - `SKIP_NOT_LOADED`：游戏加载了但没标记 loaded（`mark_loaded` 没走到）
//   - `SKIP_HOT`：loaded 了，但 `idle_for` 说还热
static SKIP_NOT_LOADED: AtomicUsize = AtomicUsize::new(0);
static SKIP_HOT: AtomicUsize = AtomicUsize::new(0);
static SWEEP_CANDIDATES: AtomicUsize = AtomicUsize::new(0);

pub fn note_sweep_skip(not_loaded: bool) {
    if not_loaded {
        SKIP_NOT_LOADED.fetch_add(1, Ordering::Relaxed);
    } else {
        SKIP_HOT.fetch_add(1, Ordering::Relaxed);
    }
}

pub fn note_sweep_candidate() {
    SWEEP_CANDIDATES.fetch_add(1, Ordering::Relaxed);
}

/// `(候选总数, 未 loaded 跳过, 仍热跳过)`；读取即清零（每轮独立）。
pub fn take_sweep_skip_stats() -> (usize, usize, usize) {
    (
        SWEEP_CANDIDATES.swap(0, Ordering::Relaxed),
        SKIP_NOT_LOADED.swap(0, Ordering::Relaxed),
        SKIP_HOT.swap(0, Ordering::Relaxed),
    )
}

pub fn note_load(bytes: usize) {
    LOADS.fetch_add(1, Ordering::Relaxed);
    LOAD_BYTES.fetch_add(bytes, Ordering::Relaxed);
}

pub fn note_unload() {
    UNLOADS.fetch_add(1, Ordering::Relaxed);
}

/// 0.261239：**「摘库摘过头」的计数器**。
///
/// 每出现一次 `Tried to instantiate a non-registered character ID` 就 +1。
/// 238 实测 5,042 次 —— 这是判断摘库是否伤到游戏的**唯一客观指标**。
static MISSING_CHARACTER: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

pub fn note_missing_character() {
    MISSING_CHARACTER.fetch_add(1, Ordering::Relaxed);
}

/// 取并清零「角色缺失」次数。
pub fn take_missing_character() -> usize {
    MISSING_CHARACTER.swap(0, Ordering::Relaxed)
}

/// 卸载时若确实有内容被移除。
pub fn note_unload_content(bytes: usize) {
    UNLOADS_WITH_CONTENT.fetch_add(1, Ordering::Relaxed);
    UNLOAD_BYTES.fetch_add(bytes, Ordering::Relaxed);
}

/// 返回 (加载次数, 加载字节, 卸载次数, 有内容的卸载次数, 释放字节)。
pub fn stats() -> (usize, usize, usize, usize, usize) {
    (
        LOADS.load(Ordering::Relaxed),
        LOAD_BYTES.load(Ordering::Relaxed),
        UNLOADS.load(Ordering::Relaxed),
        UNLOADS_WITH_CONTENT.load(Ordering::Relaxed),
        UNLOAD_BYTES.load(Ordering::Relaxed),
    )
}
