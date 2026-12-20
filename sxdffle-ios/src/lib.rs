//! SXDffle iOS 静态库入口（C ABI，供 Swift 调用）。
//!
//! 与 Android GPU 线（sxdffle/src/embed_jni.rs）对齐的最小接口集：
//!   start / stop / resize / touch / scroll / key / set_zoom / status / frame_count /
//!   set_stage_size / set_render_paused / trim_memory / external_call。

mod embed;
mod sched;
mod navigator;
mod trace;
mod ui;

use std::ffi::{c_char, c_void, CStr, CString};

use embed::{EmbedConfig, EmbedSession};

// ---- 0.1.9：按大小档位的分配器记账（从 Android 线移植的简化版）----
//
// 目的：回答“RSS 900MB，而我们只数出 400MB”的缺口是分配器未归还页，
// 还是确实有一批没分类的活对象。每次 alloc/dealloc 按 size class 累加，
// current = alloc - free 就是此刻真实存活的字节数。
const ALLOC_BUCKETS: usize = 10;

static BUCKET_BYTES: [std::sync::atomic::AtomicUsize; ALLOC_BUCKETS] =
    [const { std::sync::atomic::AtomicUsize::new(0) }; ALLOC_BUCKETS];
static BUCKET_COUNTS: [std::sync::atomic::AtomicUsize; ALLOC_BUCKETS] =
    [const { std::sync::atomic::AtomicUsize::new(0) }; ALLOC_BUCKETS];

pub const ALLOC_BUCKET_LABELS: [&str; ALLOC_BUCKETS] = [
    "≤64B", "65-256B", "257-1K", "1K-4K", "4K-16K", "16K-64K", "64K-256K", "256K-1M", "1M-8M", ">8M",
];

#[inline]
fn alloc_bucket(size: usize) -> usize {
    match size {
        0..=64 => 0,
        65..=256 => 1,
        257..=1024 => 2,
        1025..=4096 => 3,
        4097..=16384 => 4,
        16385..=65536 => 5,
        65537..=262144 => 6,
        262145..=1048576 => 7,
        1048577..=8388608 => 8,
        _ => 9,
    }
}

#[inline]
fn note_alloc(size: usize) {
    use std::sync::atomic::Ordering::Relaxed;
    let b = alloc_bucket(size);
    BUCKET_BYTES[b].fetch_add(size, Relaxed);
    BUCKET_COUNTS[b].fetch_add(1, Relaxed);
}

#[inline]
fn note_free(size: usize) {
    use std::sync::atomic::Ordering::Relaxed;
    let b = alloc_bucket(size);
    let _ = BUCKET_BYTES[b].fetch_update(Relaxed, Relaxed, |v| Some(v.saturating_sub(size)));
    let _ = BUCKET_COUNTS[b].fetch_update(Relaxed, Relaxed, |v| Some(v.saturating_sub(1)));
}

/// 返回每个档位的 (存活字节, 存活块数)。
pub fn alloc_bucket_stats() -> [(usize, usize); ALLOC_BUCKETS] {
    use std::sync::atomic::Ordering::Relaxed;
    let mut out = [(0usize, 0usize); ALLOC_BUCKETS];
    for i in 0..ALLOC_BUCKETS {
        out[i] = (BUCKET_BYTES[i].load(Relaxed), BUCKET_COUNTS[i].load(Relaxed));
    }
    out
}

// ---- 0.1.9：大块直接 mmap/munmap（Android 0.261412 同款）----
//
// 为什么：网络/加载线程分配的大 buffer（SWF 原始字节、字体 TTC 等）在渲染线程释放，
// 属于「跨线程 free」。mimalloc 会把这类页标记为 abandoned，无法再复用/归还，
// Android 线实测 ~6000 页 ≈ 380MB 收不回来。这里对 ≥256KB 且对齐 ≤16 的块
// 直接走 mmap，free 时 munmap，物理页立即还给内核。
const LARGE_MMAP_THRESHOLD: usize = 256 * 1024;
/// 0.1.12：块头扩到 32 字节，多存一个 alloc_tag，用于「大块归属」统计
/// （Android 线靠它指认 306MB 大块到底是谁分配的）。
const BIG_HEADER: usize = 32;
const LARGE_MAGIC: u64 = 0x5358_444C_4152_4745; // SXDLARGE

use ruffle_core::alloc_tag::TAG_COUNT as SXD_TAG_COUNT;
static LARGE_TAG_BYTES: [std::sync::atomic::AtomicUsize; SXD_TAG_COUNT] =
    [const { std::sync::atomic::AtomicUsize::new(0) }; SXD_TAG_COUNT];
static LARGE_TAG_COUNTS: [std::sync::atomic::AtomicUsize; SXD_TAG_COUNT] =
    [const { std::sync::atomic::AtomicUsize::new(0) }; SXD_TAG_COUNT];

/// 返回每个 alloc_tag 的大块（≥256KB mmap）存活 (字节, 块数)。
pub fn large_tag_stats() -> Vec<(usize, usize)> {
    use std::sync::atomic::Ordering::Relaxed;
    let mut out = Vec::with_capacity(SXD_TAG_COUNT);
    for i in 0..SXD_TAG_COUNT {
        out.push((LARGE_TAG_BYTES[i].load(Relaxed), LARGE_TAG_COUNTS[i].load(Relaxed)));
    }
    out
}

pub fn large_tag_names() -> &'static [&'static str] {
    &ruffle_core::alloc_tag::NAMES
}

// ---- 0.1.18：小对象采样标签账本（<256KB，移植自 Android 线 0.261169）----
//
// 背景：≥256KB 的块由 large_mmap 块头记账（上面 LARGE_TAG_*），但 <256KB 的
// 小对象没有块头 —— 给 64B 对象加 16B 头会膨胀 25%，不能直接套用。于是改成
// 统计采样：每 64 次小分配抽 1 个，用固定哈希表记住「这块内存是哪个标签要的」，
// 释放时按记录销账（释放时的当前标签与分配时不一致也不影响归因）。
//
// 比例：统一 1/64（Android 线实测 300 万活对象约占 131072 槽的 36%，
// 16 格线性探测足够；iOS 当前 GC 堆约 138 万对象、小对象约 570MB，预计样本
// 3~5 万个，负载 25%~40%）。不给 ≥1KB 单独开 1/32 是为了避免混合比例让日志
// 估算失真、也省一半槽位；调用方把样本字节 ×64 得到估算值。
//
// allocator 内不可分配：全部是静态定长数组 + 原子/CAS，无 HashMap / Vec / 锁。
const SAMPLE_SLOTS: usize = 1 << 17; // 131072 槽
const SAMPLE_MASK: usize = SAMPLE_SLOTS - 1;
const SAMPLE_SHIFT: u32 = 6; // 1/64
const SAMPLE_SCALE: usize = 1 << SAMPLE_SHIFT;

static SAMPLE_PTR: [std::sync::atomic::AtomicUsize; SAMPLE_SLOTS] =
    [const { std::sync::atomic::AtomicUsize::new(0) }; SAMPLE_SLOTS];
static SAMPLE_VAL: [std::sync::atomic::AtomicU64; SAMPLE_SLOTS] =
    [const { std::sync::atomic::AtomicU64::new(0) }; SAMPLE_SLOTS];
/// 每个 alloc_tag 的存活样本原始字节（需 ×SAMPLE_SCALE 换算为估算值）。
static SAMPLE_BYTES: [std::sync::atomic::AtomicUsize; SXD_TAG_COUNT] =
    [const { std::sync::atomic::AtomicUsize::new(0) }; SXD_TAG_COUNT];
/// 每个 alloc_tag 的存活样本数。
static SAMPLE_COUNTS: [std::sync::atomic::AtomicUsize; SXD_TAG_COUNT] =
    [const { std::sync::atomic::AtomicUsize::new(0) }; SXD_TAG_COUNT];
/// 采样表里当前存活样本总数（所有标签合计）。
static SAMPLE_HITS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

thread_local! {
    /// 线程局部采样计数器：比全局原子快，也不会因多线程抢同一 cache line 而抖。
    static SAMPLE_TICK: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

#[inline]
fn sample_slot(ptr: usize) -> usize {
    ((ptr >> 4) ^ (ptr >> 20)) & SAMPLE_MASK
}

/// 记录一次小分配。只有每 64 次命中时才读 alloc_tag，热路径只多一次 TLS 计数。
#[inline]
fn sample_alloc(ptr: *mut u8, size: usize) {
    use std::sync::atomic::Ordering::{AcqRel, Acquire, Relaxed, Release};
    if ptr.is_null() || size == 0 || size >= LARGE_MMAP_THRESHOLD {
        return;
    }
    let hit = SAMPLE_TICK.with(|c| {
        let v = c.get().wrapping_add(1);
        c.set(v);
        v & ((1 << SAMPLE_SHIFT) - 1) == 0
    });
    if !hit {
        return;
    }
    let tag = ruffle_core::alloc_tag::current();
    let key = ptr as usize;
    let packed = ((tag as u64 & 0xFF) << 32) | (size as u64 & 0xFFFF_FFFF);
    let mut idx = sample_slot(key);
    for _ in 0..16 {
        let cur = SAMPLE_PTR[idx].load(Acquire);
        if cur == 0 {
            if SAMPLE_PTR[idx]
                .compare_exchange(0, key, AcqRel, Relaxed)
                .is_ok()
            {
                SAMPLE_VAL[idx].store(packed, Release);
                let ti = tag as usize;
                if ti < SXD_TAG_COUNT {
                    SAMPLE_BYTES[ti].fetch_add(size, Relaxed);
                    SAMPLE_COUNTS[ti].fetch_add(1, Relaxed);
                }
                SAMPLE_HITS.fetch_add(1, Relaxed);
                return;
            }
        } else if cur == key {
            // 同一地址的旧样本还在（极少见）：不重复记账。
            return;
        }
        idx = (idx + 1) & SAMPLE_MASK;
    }
}

/// 释放时查表销账；查不到（未采样/已被挤掉）直接返回。
#[inline]
fn sample_free(ptr: *mut u8) {
    use std::sync::atomic::Ordering::{AcqRel, Acquire, Relaxed};
    let key = ptr as usize;
    if key == 0 {
        return;
    }
    let mut idx = sample_slot(key);
    for _ in 0..16 {
        let cur = SAMPLE_PTR[idx].load(Acquire);
        if cur == 0 {
            return;
        }
        if cur == key {
            let packed = SAMPLE_VAL[idx].load(Acquire);
            if SAMPLE_PTR[idx]
                .compare_exchange(key, 0, AcqRel, Acquire)
                .is_ok()
            {
                // 不清 SAMPLE_VAL：槽位可能已被并发的 alloc 复用并写入新值，
                // 留着旧值无害（只有 PTR 命中时才会读 VAL）。
                let tag = (packed >> 32) as usize;
                let size = (packed & 0xFFFF_FFFF) as usize;
                if tag < SXD_TAG_COUNT {
                    let _ = SAMPLE_BYTES[tag].fetch_update(Relaxed, Relaxed, |v| {
                        Some(v.saturating_sub(size))
                    });
                    let _ = SAMPLE_COUNTS[tag].fetch_update(Relaxed, Relaxed, |v| {
                        Some(v.saturating_sub(1))
                    });
                }
                let _ = SAMPLE_HITS.fetch_update(Relaxed, Relaxed, |v| Some(v.saturating_sub(1)));
            }
            return;
        }
        idx = (idx + 1) & SAMPLE_MASK;
    }
}

/// 小对象（<256KB）采样账本：返回每个 alloc_tag 的 `(估算存活字节, 存活样本数)`。
///
/// 字节已按 1/64 放大（样本字节 × `SAMPLE_SCALE`）；样本数是采样表里实际
/// 命中的槽位数，可用于判断采样量是否接近表容量（131072 槽）。
pub fn sampled_tag_stats() -> Vec<(usize, usize)> {
    use std::sync::atomic::Ordering::Relaxed;
    let mut out = Vec::with_capacity(SXD_TAG_COUNT);
    for i in 0..SXD_TAG_COUNT {
        let raw = SAMPLE_BYTES[i].load(Relaxed);
        out.push((
            raw.saturating_mul(SAMPLE_SCALE),
            SAMPLE_COUNTS[i].load(Relaxed),
        ));
    }
    out
}

/// 采样表当前存活的样本总数（所有标签合计）；对照 131072 槽看负载。
pub fn sampled_total_hits() -> usize {
    SAMPLE_HITS.load(std::sync::atomic::Ordering::Relaxed)
}

#[cfg(unix)]
#[inline]
fn large_mmap_ok(size: usize, align: usize) -> bool {
    size >= LARGE_MMAP_THRESHOLD && align <= 16
}

#[cfg(unix)]
#[inline]
unsafe fn large_mmap_alloc(size: usize, tag: u8) -> *mut u8 {
    use std::sync::atomic::Ordering::Relaxed;
    let total = (size + BIG_HEADER + 4095) & !4095;
    let p = unsafe {
        libc::mmap(
            core::ptr::null_mut(),
            total,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        )
    };
    if p == libc::MAP_FAILED {
        return core::ptr::null_mut();
    }
    unsafe {
        *(p as *mut u64) = LARGE_MAGIC;
        *((p as *mut u64).add(1)) = total as u64;
        *((p as *mut u64).add(2)) = tag as u64;
        *((p as *mut u64).add(3)) = size as u64;
    }
    let ti = tag as usize;
    if ti < SXD_TAG_COUNT {
        LARGE_TAG_BYTES[ti].fetch_add(size, Relaxed);
        LARGE_TAG_COUNTS[ti].fetch_add(1, Relaxed);
    }
    unsafe { (p as *mut u8).add(BIG_HEADER) }
}

#[cfg(unix)]
#[inline]
unsafe fn large_mmap_free(ptr: *mut u8) {
    use std::sync::atomic::Ordering::Relaxed;
    let base = unsafe { ptr.sub(BIG_HEADER) };
    let total = unsafe { *((base as *const u64).add(1)) } as usize;
    let tag = unsafe { *((base as *const u64).add(2)) } as usize;
    let size = unsafe { *((base as *const u64).add(3)) } as usize;
    if tag < SXD_TAG_COUNT {
        let _ = LARGE_TAG_BYTES[tag].fetch_update(Relaxed, Relaxed, |v| Some(v.saturating_sub(size)));
        let _ = LARGE_TAG_COUNTS[tag].fetch_update(Relaxed, Relaxed, |v| Some(v.saturating_sub(1)));
    }
    unsafe { libc::munmap(base as *mut libc::c_void, total) };
}

#[cfg(not(unix))]
#[inline]
fn large_mmap_ok(_size: usize, _align: usize) -> bool {
    false
}

#[cfg(not(unix))]
#[inline]
unsafe fn large_mmap_alloc(_size: usize, _tag: u8) -> *mut u8 {
    core::ptr::null_mut()
}

#[cfg(not(unix))]
#[inline]
unsafe fn large_mmap_free(_ptr: *mut u8) {}

struct TrackingAlloc {
    inner: mimalloc::MiMalloc,
}

unsafe impl std::alloc::GlobalAlloc for TrackingAlloc {
    unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
        if large_mmap_ok(layout.size(), layout.align()) {
            let p = unsafe { large_mmap_alloc(layout.size(), ruffle_core::alloc_tag::current()) };
            if !p.is_null() {
                note_alloc(layout.size());
            }
            return p;
        }
        let p = unsafe { self.inner.alloc(layout) };
        if !p.is_null() {
            note_alloc(layout.size());
            sample_alloc(p, layout.size());
        }
        p
    }
    unsafe fn alloc_zeroed(&self, layout: std::alloc::Layout) -> *mut u8 {
        if large_mmap_ok(layout.size(), layout.align()) {
            let p = unsafe { large_mmap_alloc(layout.size(), ruffle_core::alloc_tag::current()) };
            if !p.is_null() {
                note_alloc(layout.size());
            }
            return p;
        }
        let p = unsafe { self.inner.alloc_zeroed(layout) };
        if !p.is_null() {
            note_alloc(layout.size());
            sample_alloc(p, layout.size());
        }
        p
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: std::alloc::Layout) {
        note_free(layout.size());
        if large_mmap_ok(layout.size(), layout.align()) {
            unsafe { large_mmap_free(ptr) };
            return;
        }
        if layout.size() < LARGE_MMAP_THRESHOLD {
            sample_free(ptr);
        }
        unsafe { self.inner.dealloc(ptr, layout) };
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: std::alloc::Layout, new_size: usize) -> *mut u8 {
        let old_large = large_mmap_ok(layout.size(), layout.align());
        let new_large = large_mmap_ok(new_size, layout.align());
        if old_large || new_large {
            let new_layout = unsafe {
                std::alloc::Layout::from_size_align_unchecked(new_size, layout.align())
            };
            let np = unsafe { self.alloc(new_layout) };
            if !np.is_null() {
                let copy_len = layout.size().min(new_size);
                unsafe { std::ptr::copy_nonoverlapping(ptr, np, copy_len) };
                unsafe { self.dealloc(ptr, layout) };
            }
            return np;
        }
        let p = unsafe { self.inner.realloc(ptr, layout, new_size) };
        if !p.is_null() {
            note_free(layout.size());
            note_alloc(new_size);
            if layout.size() < LARGE_MMAP_THRESHOLD {
                sample_free(ptr);
            }
            sample_alloc(p, new_size);
        }
        p
    }
}
#[global_allocator]
static GLOBAL: TrackingAlloc = TrackingAlloc {
    inner: mimalloc::MiMalloc,
};

#[inline]
unsafe fn session<'a>(handle: *mut c_void) -> Option<&'a EmbedSession> {
    if handle.is_null() {
        None
    } else {
        Some(&*(handle as *const EmbedSession))
    }
}

/// 创建会话并启动渲染线程，立即返回句柄（0 = 失败）。
///
/// `layer` 是 Swift 侧传入的 `CAMetalLayer` 指针（Unmanaged.passUnretained(layer).toOpaque()）；
/// `width`/`height` 是物理像素。
#[no_mangle]
pub unsafe extern "C" fn sxd_embed_start(
    config_json: *const c_char,
    layer: *mut c_void,
    width: u32,
    height: u32,
) -> *mut c_void {
    if config_json.is_null() || layer.is_null() {
        return std::ptr::null_mut();
    }
    let Ok(text) = CStr::from_ptr(config_json).to_str() else {
        return std::ptr::null_mut();
    };
    let config: EmbedConfig = match serde_json::from_str(text) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("SXDffle iOS: 配置 JSON 解析失败: {e}");
            return std::ptr::null_mut();
        }
    };
    trace::install_once(&config.log_path);
    log::info!("SXDffle iOS: sxd_embed_start {}x{}", width, height);
    let session = embed::start(config, layer, width, height);
    Box::into_raw(session) as *mut c_void
}

/// 停止并销毁会话（等待渲染线程退出）。
#[no_mangle]
pub unsafe extern "C" fn sxd_embed_stop(handle: *mut c_void) {
    if !handle.is_null() {
        drop(Box::from_raw(handle as *mut EmbedSession));
    }
}

#[no_mangle]
pub unsafe extern "C" fn sxd_embed_resize(handle: *mut c_void, width: u32, height: u32) {
    if let Some(s) = session(handle) {
        s.resize(width, height);
    }
}

/// phase: 0=down 1=move 2=up；x/y 为视图物理像素坐标。
#[no_mangle]
pub unsafe extern "C" fn sxd_embed_touch(handle: *mut c_void, phase: u32, x: f32, y: f32) {
    if let Some(s) = session(handle) {
        s.touch(phase as u8, x, y);
    }
}

#[no_mangle]
pub unsafe extern "C" fn sxd_embed_scroll(handle: *mut c_void, dy: f32) {
    if let Some(s) = session(handle) {
        s.scroll(dy);
    }
}

#[no_mangle]
pub unsafe extern "C" fn sxd_embed_key(handle: *mut c_void, down: u32, tag: *const c_char) {
    if let (Some(s), false) = (session(handle), tag.is_null()) {
        if let Ok(tag) = CStr::from_ptr(tag).to_str() {
            s.key(down != 0, tag.to_string());
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn sxd_embed_set_zoom(handle: *mut c_void, zoom: f32) {
    if let Some(s) = session(handle) {
        s.set_zoom(zoom);
    }
}

#[no_mangle]
pub unsafe extern "C" fn sxd_embed_set_stage_size(handle: *mut c_void, width: u32, height: u32) {
    if let Some(s) = session(handle) {
        s.set_stage_size(width, height);
    }
}

#[no_mangle]
pub unsafe extern "C" fn sxd_embed_set_render_paused(handle: *mut c_void, paused: u32) {
    if let Some(s) = session(handle) {
        s.set_render_paused(paused != 0);
    }
}

#[no_mangle]
pub unsafe extern "C" fn sxd_embed_trim_memory(handle: *mut c_void) {
    if let Some(s) = session(handle) {
        s.trim_memory_now();
    }
}

#[no_mangle]
pub unsafe extern "C" fn sxd_embed_status(handle: *mut c_void) -> i32 {
    session(handle).map(|s| s.status()).unwrap_or(-1)
}

#[no_mangle]
pub unsafe extern "C" fn sxd_embed_frame_count(handle: *mut c_void) -> u64 {
    session(handle).map(|s| s.frame_count()).unwrap_or(0)
}

/// 0.1.5：当前内存（RSS 与系统可用），单位 MB；Swift 内存 HUD 每 2 秒调用。
#[no_mangle]
pub unsafe extern "C" fn sxd_embed_memory(rss_mb: *mut u32, avail_mb: *mut u32) -> i32 {
    if !rss_mb.is_null() {
        *rss_mb = embed::mem_rss_mb();
    }
    if !avail_mb.is_null() {
        *avail_mb = embed::mem_avail_mb();
    }
    0
}

/// 网页 JS → SWF ExternalInterface 回调，返回 JSON 字符串（需用 sxd_free_string 释放）。
#[no_mangle]
pub unsafe extern "C" fn sxd_embed_external_call(
    handle: *mut c_void,
    name: *const c_char,
    args_json: *const c_char,
) -> *mut c_char {
    let empty = CString::new("null").unwrap();
    let Some(s) = session(handle) else {
        return empty.into_raw();
    };
    if name.is_null() || args_json.is_null() {
        return empty.into_raw();
    }
    let Ok(name) = CStr::from_ptr(name).to_str() else {
        return empty.into_raw();
    };
    let Ok(args) = CStr::from_ptr(args_json).to_str() else {
        return empty.into_raw();
    };
    let result = s.external_call(name.to_string(), args.to_string());
    match CString::new(result) {
        Ok(c) => c.into_raw(),
        Err(_) => empty.into_raw(),
    }
}

#[no_mangle]
pub unsafe extern "C" fn sxd_free_string(ptr: *mut c_char) {
    if !ptr.is_null() {
        drop(CString::from_raw(ptr));
    }
}

#[no_mangle]
pub extern "C" fn sxd_build_tag() -> *const c_char {
    concat!(env!("CARGO_PKG_VERSION"), "\0").as_ptr() as *const c_char
}
