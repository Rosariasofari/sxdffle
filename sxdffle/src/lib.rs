
mod audio;
mod crash;
mod custom_event;
// 实验性：嵌入式宿主（网页原位播放 Flash），见 embed.rs 顶部说明
mod embed;
mod embed_jni;
mod java;
mod keycodes;
mod navigator;
mod sched;
mod trace;
mod ui;

/// 全局分配器：mimalloc。
///
/// 实测（0.261062 日志）：GC 堆存活 167MB，而进程 RSS 2043MB。
/// 也就是说 1.8GB 是「已释放但没还给系统」的空闲页 —— bionic 的
/// dlmalloc 在页游这种「几百万个 32~200B 小对象反复分配释放」的模式下
/// 会保留大量空洞。mimalloc 按 size-class 分配、整页归还，
/// 并且每个线程独立堆，避免多线程下的锁竞争与跨线程碎片。
// ---- 内测魔改版：全局分配器 + 按大小档位的精确记账 ----
//
// 之前所有"是谁吃了 1.2GB"的推断都失败了：
// GC 堆 190MB、SWF 解压 209MB、slots 3MB、数组 34MB、字符串 14MB ——
// 加起来不到 450MB，而 mimalloc 里躺着 2797MB。
//
// 与其继续猜结构，不如直接在分配入口记账：每次 alloc/dealloc 按 size class
// 累加，current = alloc - free 就是"此刻真实活着的字节"，再按档位一摊，
// 立刻能看出是"海量小对象"还是"少数巨块"。
//
// 这是纯 Rust 实现，不依赖任何外部符号（上一版调 mimalloc 的
// mi_heap_visit_blocks 在真机上启动即崩）。
const ALLOC_BUCKETS: usize = 10;

static BUCKET_BYTES: [std::sync::atomic::AtomicUsize; ALLOC_BUCKETS] = [
    std::sync::atomic::AtomicUsize::new(0),
    std::sync::atomic::AtomicUsize::new(0),
    std::sync::atomic::AtomicUsize::new(0),
    std::sync::atomic::AtomicUsize::new(0),
    std::sync::atomic::AtomicUsize::new(0),
    std::sync::atomic::AtomicUsize::new(0),
    std::sync::atomic::AtomicUsize::new(0),
    std::sync::atomic::AtomicUsize::new(0),
    std::sync::atomic::AtomicUsize::new(0),
    std::sync::atomic::AtomicUsize::new(0),
];
static BUCKET_COUNTS: [std::sync::atomic::AtomicUsize; ALLOC_BUCKETS] = [
    std::sync::atomic::AtomicUsize::new(0),
    std::sync::atomic::AtomicUsize::new(0),
    std::sync::atomic::AtomicUsize::new(0),
    std::sync::atomic::AtomicUsize::new(0),
    std::sync::atomic::AtomicUsize::new(0),
    std::sync::atomic::AtomicUsize::new(0),
    std::sync::atomic::AtomicUsize::new(0),
    std::sync::atomic::AtomicUsize::new(0),
    std::sync::atomic::AtomicUsize::new(0),
    std::sync::atomic::AtomicUsize::new(0),
];

// ---- 尺寸档 × 标签 交叉统计（0.261155）----
//
// 常态 1534MB 里，`1K-4K` 68MB + `4K-16K` 96MB + `16K-64K` 86MB 合计 250MB，
// 但一直不知道这些中等块属于谁 —— 现有档位只按尺寸、大块归属只按标签，
// 两个维度没有交叉，所以这 250MB 始终是个黑洞。
//
// 只在 size >= 1024 时更新：1K 以上的分配只有几万个，每帧多几十次原子操作
// 可以忽略；小对象那一档数量上百万，不参与。
static BUCKET_TAG: [std::sync::atomic::AtomicUsize; ALLOC_BUCKETS * TAG_COUNT] =
    [const { std::sync::atomic::AtomicUsize::new(0) }; ALLOC_BUCKETS * TAG_COUNT];

/// 取「尺寸档 × 标签」的存活字节。返回 `[bucket][tag]`。
pub fn alloc_bucket_tag_stats() -> [[usize; TAG_COUNT]; ALLOC_BUCKETS] {
    use std::sync::atomic::Ordering::Relaxed;
    let mut out = [[0usize; TAG_COUNT]; ALLOC_BUCKETS];
    for b in 0..ALLOC_BUCKETS {
        for t in 0..TAG_COUNT {
            out[b][t] = BUCKET_TAG[b * TAG_COUNT + t].load(Relaxed);
        }
    }
    out
}

// ---- 大块存活归因（≥64KB）----
//
// 按阶段的「累计分配」不能说明谁**占着**内存：AS3 里分配的对象是在 GC 阶段
// 释放的，减不回去。所以这里只对 ≥64KB 的块建一张定长表：
// 分配时登记 (ptr, size, tag)，释放时按 ptr 清除。查询时按 tag 求和，
// 得到的就是「此刻每个阶段还活着的大块字节」。
//
// 表操作是线性扫描（8192 项），但大块分配次数很少（一次运行几千次），
// 而且全程不分配、不加锁，放在 allocator 里是安全的。
// SXDffle 0.261181：**必须与 `ruffle_common::alloc_tag::TAG_COUNT` 一致**。
//
// 0.261178 给宿主线程加了标签 13，但宿主这边还停在 13 个 ——
// `current() < TAG_COUNT` 判断把 13 直接丢掉，于是 embed 线程的分配
// **完全不记账**：
//
//   177 中块明细「其他 290MB」→ 180 变成完全消失（不是变少，是丢账）
//   大块 TOP 出现 `4096KB×7[?]`（标签越界，TAG_LABELS[13] 不存在）
//
// 0.261206：**同样的坑又踩了一次** —— 0.261181 把这里对齐到 14，
// 但 0.261205 在 `alloc_tag` 里又加了 14/15/16 三个标签，宿主这边没跟，
// 于是新标签的分配被 `if tag < TAG_COUNT` 静默丢掉：上一份日志里
// 「宿主线程 306MB」整行消失，看上去像「内存变少了」，其实是丢账。
//
// 根治办法只有一个：**不再抄这份常量**。宿主直接引用 alloc_tag 的真源，
// 以后加标签只改一处，越界变成编译错误而不是静默丢数。
use ruffle_common::alloc_tag::TAG_COUNT;

/// 每个阶段「此刻存活的 ≥64KB 字节」。由块头里的 tag 精确增减（见 BigHeader）。
static TAG_BYTES: [std::sync::atomic::AtomicUsize; TAG_COUNT] =
    [const { std::sync::atomic::AtomicUsize::new(0) }; TAG_COUNT];
// SXDffle：8192 槽 / 16 次探测撑不住战报的规模。
//
// 实测 0.261110：分配器自己统计 ≥64KB 存活 1878MB，而这张表只认出 103MB
// —— 探测 16 次就放弃，剩下的块静默没登记，"大块归属"那行也就失去意义。
// 32768 槽（约 800KB 静态内存）+ 96 次探测，命中率足以覆盖几万个并发大块。
const BIG_SLOTS: usize = 32768;

struct BigSlot {
    ptr: std::sync::atomic::AtomicUsize,
    size: std::sync::atomic::AtomicUsize,
    tag: std::sync::atomic::AtomicU8,
}

impl BigSlot {
    const fn new() -> Self {
        Self {
            ptr: std::sync::atomic::AtomicUsize::new(0),
            size: std::sync::atomic::AtomicUsize::new(0),
            tag: std::sync::atomic::AtomicU8::new(0),
        }
    }
}

static BIG_TABLE: [BigSlot; BIG_SLOTS] = [const { BigSlot::new() }; BIG_SLOTS];

/// 开放寻址哈希：从 `ptr` 的地址位取初始槽，线性探测。
///
/// **0.261094–0.261097 这里是「从头线性扫描 8192 项」**，每次 ≥64KB 分配
/// 都要做最多 8192 次原子 load —— 战报期间一帧几十万次大块分配，
/// 单这一项就能吃掉上百毫秒，而且它被算进了「AVM2 脚本耗时」，
/// 直接导致了 235ns/条 和 1753ns/条 那个 7 倍差距。
/// 换成哈希探测后平均 1~2 次就能命中，开销降到可忽略。
#[inline(always)]
fn big_slot_of(ptr: usize) -> usize {
    // malloc 返回的指针至少 16 字节对齐，右移 4 位做散列，取低位当索引。
    (ptr >> 4) & (BIG_SLOTS - 1)
}

#[inline]
fn big_register(ptr: usize, size: usize, tag: u8) {
    use std::sync::atomic::Ordering::Relaxed;
    let mut i = big_slot_of(ptr);
    for _ in 0..96 {
        let cur = BIG_TABLE[i].ptr.load(Relaxed);
        if cur == 0 || cur == ptr {
            BIG_TABLE[i].size.store(size, Relaxed);
            BIG_TABLE[i].tag.store(tag, Relaxed);
            BIG_TABLE[i].ptr.store(ptr, Relaxed);
            return;
        }
        i = (i + 1) & (BIG_SLOTS - 1);
    }
}

#[inline]
fn big_unregister(ptr: usize) {
    use std::sync::atomic::Ordering::Relaxed;
    let mut i = big_slot_of(ptr);
    for _ in 0..96 {
        let cur = BIG_TABLE[i].ptr.load(Relaxed);
        if cur == ptr {
            BIG_TABLE[i].ptr.store(0, Relaxed);
            return;
        }
        if cur == 0 {
            return;
        }
        i = (i + 1) & (BIG_SLOTS - 1);
    }
}

/// 返回 (每个阶段的存活大块字节, 大块总字节)。
/// 0.261356: per-size-bucket tag bytes (answers "who owns the 16K-64K 556MB").
pub fn bucket_tag_bytes(bucket: usize) -> [usize; TAG_COUNT] {
    use std::sync::atomic::Ordering::Relaxed;
    let mut out = [0usize; TAG_COUNT];
    if bucket >= ALLOC_BUCKETS {
        return out;
    }
    let base = bucket * TAG_COUNT;
    for i in 0..TAG_COUNT {
        out[i] = BUCKET_TAG[base + i].load(Relaxed);
    }
    out
}

pub fn alloc_tag_stats() -> ([usize; TAG_COUNT], usize) {
    use std::sync::atomic::Ordering::Relaxed;
    let mut out = [0usize; TAG_COUNT];
    let mut total = 0usize;
    for (i, v) in TAG_BYTES.iter().enumerate() {
        let b = v.load(Relaxed);
        out[i] = b;
        total += b;
    }
    (out, total)
}

/// 0.261206：标签名也只留一份，直接从 `alloc_tag::NAMES` 取。
/// 抄一份的代价已经在 `TAG_COUNT` 那里吃过两次（0.261178、0.261205）。
pub const TAG_LABELS: [&str; TAG_COUNT] = ruffle_common::alloc_tag::NAMES;

/// 标签字节的「逻辑换算」。
///
/// GC slab 为了拿到 1MB 对齐按 2MB 向系统申请（多出来的那半段不写、不占物理页），
/// 分配器只知道 2MB，所以打出归属时要除回去，否则 slab 会被算成两倍，
/// 「档位合计」甚至会超过 RSS（0.261121 的 6204MB vs RSS 6348MB 就是这么来的）。
pub fn tag_bytes(i: usize, b: usize) -> usize {
    if i == 12 { b / 2 } else { b }
}

pub const ALLOC_BUCKET_LABELS: [&str; ALLOC_BUCKETS] = [
    "≤64B", "65-256B", "257-1K", "1K-4K", "4K-16K", "16K-64K", "64K-256K", "256K-1M", "1M-8M",
    ">8M",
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

/// 返回每个档位的 (存活字节, 存活块数)。
pub fn alloc_bucket_stats() -> [(usize, usize); ALLOC_BUCKETS] {
    use std::sync::atomic::Ordering::Relaxed;
    let mut out = [(0usize, 0usize); ALLOC_BUCKETS];
    for i in 0..ALLOC_BUCKETS {
        out[i] = (
            BUCKET_BYTES[i].load(Relaxed),
            BUCKET_COUNTS[i].load(Relaxed),
        );
    }
    out
}

struct TrackingAlloc {
    // SXDffle：回到 mimalloc。
    //
    // 0.261080 时代做过一次 A/B，结论是「换成系统分配器 RSS 没明显下降」，
    // 但那是在**稳态**（160 万对象）测的。战报加载是另一回事：
    // 一次 preload 会 malloc 出 1800 万个独立小块（gc-arena 每个 Gc 一次 alloc），
    // 期间 RSS 涨 4.1GB，而 GC 堆只涨 934MB —— 4.4 倍放大全在分配器里。
    // bionic 的 scudo 在这种「每秒几十万次小块分配」下会留下大量半空 region；
    // mimalloc 的 size-class 页（64KB 一块、每页只放同尺寸）碎片率低一个量级。
    //
    // 注意：绝不能在 preload 期间调 mi_collect(true)，它会锁住所有线程堆，
    // 0.261075 的「加载卡 96%」就是这么来的。只在 onTrimMemory 里用。
    inner: InnerAlloc,
}

// 0.261416：分配器后端可切换。
//
// 默认 mimalloc（低碎片、按 size-class 归还页），但在「跨线程 free」场景下会留下
// 收不回的 `pages_abandoned`（实测 ~6,000 页 ≈ 380MB）。
// `--features alloc_jemalloc` 时换成 jemalloc 做 A/B：它的线程缓存会把跨线程释放
// 交还给原线程的 arena，不存在 abandoned 页概念。
#[cfg(feature = "alloc_jemalloc")]
struct InnerAlloc;

#[cfg(feature = "alloc_jemalloc")]
unsafe impl std::alloc::GlobalAlloc for InnerAlloc {
    unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
        unsafe { tikv_jemallocator::Jemalloc.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: std::alloc::Layout) {
        unsafe { tikv_jemallocator::Jemalloc.dealloc(ptr, layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: std::alloc::Layout) -> *mut u8 {
        unsafe { tikv_jemallocator::Jemalloc.alloc_zeroed(layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: std::alloc::Layout, new_size: usize) -> *mut u8 {
        unsafe { tikv_jemallocator::Jemalloc.realloc(ptr, layout, new_size) }
    }
}

#[cfg(feature = "alloc_system")]
type InnerAlloc = std::alloc::System;

#[cfg(all(not(feature = "alloc_system"), not(feature = "alloc_jemalloc")))]
type InnerAlloc = mimalloc::MiMalloc;

// ---- 大块分配直方图 ----
//
// 64K 以上的分配只有约 1900 次，但合计 688MB。它们的「尺寸重复度」
// 能直接指认来源：若某个尺寸（如 2.6MB）出现几十次，那就是同一类结构。
static BIG_BLOCKS: std::sync::Mutex<Vec<(usize, u8, usize)>> = std::sync::Mutex::new(Vec::new());

#[inline]
fn note_big(size: usize, tag: u8) {
    // 必须 try_lock：加锁/扩容本身可能触发分配，递归进来要能安全跳过。
    //
    // SXDffle 0.261122：按 (尺寸, 标签) 计数。0.261121 的 TOP 只有尺寸，
    // 而 816 个 2MB 的块其实是 GC slab —— 和「脚本里的 2MB 缓冲」混在一起，
    // 无法分辨。加上标签后，「20480KB×40[AS3字串]」这种行才能当证据。
    if let Ok(mut v) = BIG_BLOCKS.try_lock() {
        if let Some(e) = v.iter_mut().find(|e| e.0 == size && e.1 == tag) {
            e.2 += 1;
        } else if v.len() < 512 {
            v.push((size, tag, 1));
        }
    }
}

/// 释放时扣减，保证 TOP 表是「此刻存活的大块」，而不是累计分配次数。
///
/// 0.261083 之前这里没有扣减，日志里的「64K+ 共 688MB」其实是累计值，
/// 会把人误导到「有 688MB 大块永不释放」的结论上。
#[inline]
fn note_big_free(size: usize, tag: u8) {
    if let Ok(mut v) = BIG_BLOCKS.try_lock() {
        // SXDffle 0.261131：tag 兜底。
        // 0.261126 的整块归还路径里，块头读出的 tag 与登记时不一致，
        // 导致 (size, tag) 精确匹配失败、计数永远扣不掉 ——
        // `2048KB×1130` 而 slab 实际只有 565 块，整张 TOP 偏大一倍。
        // 精确匹配失败时按「同尺寸任意 tag」扣，宁可少算也不错算。
        if !v.iter().any(|e| e.0 == size && e.1 == tag) {
            if let Some(e) = v.iter_mut().find(|e| e.0 == size) {
                e.2 = e.2.saturating_sub(1);
                if e.2 == 0 {
                    v.retain(|x| x.0 != size);
                }
                return;
            }
        }
        if let Some(e) = v.iter_mut().find(|e| e.0 == size && e.1 == tag) {
            e.2 = e.2.saturating_sub(1);
            if e.2 == 0 {
                v.retain(|e| !(e.0 == size && e.1 == tag));
            }
        }
    }
}

/// 返回按字节排序的大块尺寸 TOP N：(尺寸, 存活块数)。
pub fn big_alloc_top(n: usize) -> Vec<(usize, u8, usize)> {
    let mut v = match BIG_BLOCKS.try_lock() {
        Ok(g) => g.clone(),
        Err(_) => return Vec::new(),
    };
    // SXDffle 0.261128：把 GC slab 剔出去。
    // slab 是 2MB 一块、几百块，按「尺寸×块数」排序会把真正的脚本大块全挤掉，
    // 0.261126 的 TOP 前六条里有五条是 slab，750MB 的 1~8MB 块一条都没露脸。
    v.retain(|e| e.1 != 12);
    v.sort_by(|a, b| (b.0 * b.2).cmp(&(a.0 * a.2)));
    v.truncate(n);
    v
}

// ---- SXDffle：≥64KB 的块用 16 字节头部携带「阶段标签」 ----
//
// 之前用固定表 (ptr → tag) 记录，但开放寻址在删除后会把探测链打断：
// 后面本该被移除的条目变成永久垃圾，表被撑满后新块再也登记不进去。
// 结果是 `大块归属` 长期停在 ~800MB，而分配器里实际有 2.8GB 的 ≥64KB 块 ——
// 归因表本身成了盲区。
//
// 改成「分配时多要 16 字节、把 tag 写在块头」：
//   - 释放时读块头就能精确扣减，不再依赖任何表；
//   - 只对 size ≥ 64KB 且 align ≤ 16 的块生效（其余走原路径）；
//   - realloc 时若跨过 64KB 边界，改成 alloc+copy+free，语义等价。
const BIG_HEADER: usize = 16;

// 0.261415：阈值回到 256KB（413 的配置）。
//
// 414 把阈值降到 64KB 的实测：废弃页 6,278 → 5,957（只降 18MB，说明根因不在 ≥64KB 块），
// 而帧 p50 从 20ms 退化到 24ms（mmap 系统调用进了热路径）。
// 结论：大块 mmap 保留（对可回收性有实利），但阈值不再下探。
//
// 407/409 实测：战斗中 mimalloc 的 >8M 档 389MB、1M-8M 档 241MB，
// 而 `pages_abandoned` 稳定 ~6,000 页（≈380MB）收不回来，已证明是跨线程 free 造成的。
// 这些大块的典型来源就是 SWF 原始字节（单部 1~33MB）与战斗数据：
// 网络线程分配 → embed 线程解析后释放，正好构成「跨线程 free」。
//
// 让它们彻底不走 mimalloc：alloc 用 mmap，free 用 munmap ——
// 进程一 munmap，物理页立刻还给内核，不存在「废弃页」这回事。
const LARGE_MMAP_THRESHOLD: usize = 256 * 1024;
const LARGE_MAGIC: u64 = 0x5358_444C_4152_4745; // SXDLARGE

/// 0.261479：直接走 mmap 的大块账目（>=256KB）。
/// 别处看到的「[anon rw-p] 一堆 10~27MB 段」如果和这里对得上，
/// 说明那些段是我们的 GC slab / 大对象，而不是 WebView。
static LARGE_BYTES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static LARGE_COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// 返回 (当前存活字节, 存活块数)
pub fn large_mmap_stats() -> (usize, usize) {
    use std::sync::atomic::Ordering::Relaxed;
    (LARGE_BYTES.load(Relaxed), LARGE_COUNT.load(Relaxed))
}

#[inline]
fn large_mmap_ok(size: usize, align: usize) -> bool {
    size >= LARGE_MMAP_THRESHOLD && align <= 16
}

#[inline]
unsafe fn large_mmap_alloc(size: usize) -> *mut u8 {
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
    }
    unsafe { (p as *mut u8).add(BIG_HEADER) }
}

#[inline]
unsafe fn large_mmap_free(ptr: *mut u8) {
    let base = unsafe { ptr.sub(BIG_HEADER) } as *mut u8;
    let total = unsafe { *((base as *mut u64).add(1)) } as usize;
    unsafe { libc::munmap(base as *mut libc::c_void, total) };
}

// ---------------------------------------------------------------------------
// SXDffle 0.261169：**小对象采样账本**
//
// ≤1KB 的对象有 300 万个 / 330MB，但块头方案对 64B 的对象要加 16B 头（+25%），
// 不能直接套用。于是改成统计采样：每 64 次小分配抽 1 个，用固定哈希表记住
// 「这块内存是哪个标签要的」，释放时销账。
//
// 样本量：300 万活对象 → 约 4.7 万个样本，占表 13 万槽位的 36%，
// 线性探测 16 格足够，命中率 >99%。开销是每 64 次分配一次 CAS，
// 战报全程约 3 万次 —— 相对 300 万次分配可以忽略。
//
// 这是「那 330MB 到底是谁的」唯一的答案来源：分配器标签漂移已经修掉，
// 但小对象根本没有块头，不打样本就永远是「其他」。
// ---------------------------------------------------------------------------
const SAMPLE_SLOTS: usize = 1 << 17; // 131072 槽
const SAMPLE_MASK: usize = SAMPLE_SLOTS - 1;
const SAMPLE_SHIFT: u32 = 6; // 1/64

static SAMPLE_PTR: [std::sync::atomic::AtomicUsize; SAMPLE_SLOTS] =
    [const { std::sync::atomic::AtomicUsize::new(0) }; SAMPLE_SLOTS];
static SAMPLE_VAL: [std::sync::atomic::AtomicU64; SAMPLE_SLOTS] =
    [const { std::sync::atomic::AtomicU64::new(0) }; SAMPLE_SLOTS];
static SAMPLE_BYTES: [std::sync::atomic::AtomicUsize; TAG_COUNT] =
    [const { std::sync::atomic::AtomicUsize::new(0) }; TAG_COUNT];
static SAMPLE_HITS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

thread_local! {
    /// 线程局部计数器：比全局原子快，也不会因为多线程抢同一个 cache line 而抖。
    static SAMPLE_TICK: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

#[inline]
fn sample_slot(ptr: usize) -> usize {
    ((ptr >> 4) ^ (ptr >> 20)) & SAMPLE_MASK
}

#[inline]
fn sample_alloc(ptr: *mut u8, size: usize, tag: u8) {
    use std::sync::atomic::Ordering::Relaxed;
    if size == 0 || size >= 1024 {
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
    let key = ptr as usize;
    let packed = ((tag as u64 & 0xFF) << 32) | (size as u64 & 0xFFFF_FFFF);
    let mut idx = sample_slot(key);
    for _ in 0..16 {
        let cur = SAMPLE_PTR[idx].load(Relaxed);
        if cur == 0 {
            if SAMPLE_PTR[idx]
                .compare_exchange(0, key, Relaxed, Relaxed)
                .is_ok()
            {
                SAMPLE_VAL[idx].store(packed, Relaxed);
                if (tag as usize) < TAG_COUNT {
                    SAMPLE_BYTES[tag as usize].fetch_add(size, Relaxed);
                }
                SAMPLE_HITS.fetch_add(1, Relaxed);
                return;
            }
        } else if cur == key {
            return;
        }
        idx = (idx + 1) & SAMPLE_MASK;
    }
}

#[inline]
fn sample_free(ptr: *mut u8) {
    use std::sync::atomic::Ordering::Relaxed;
    let key = ptr as usize;
    if key == 0 {
        return;
    }
    let mut idx = sample_slot(key);
    for _ in 0..16 {
        let cur = SAMPLE_PTR[idx].load(Relaxed);
        if cur == 0 {
            return;
        }
        if cur == key {
            let packed = SAMPLE_VAL[idx].load(Relaxed);
            if SAMPLE_PTR[idx]
                .compare_exchange(key, 0, Relaxed, Relaxed)
                .is_ok()
            {
                SAMPLE_VAL[idx].store(0, Relaxed);
                let tag = (packed >> 32) as usize;
                let size = (packed & 0xFFFF_FFFF) as usize;
                if tag < TAG_COUNT {
                    let _ = SAMPLE_BYTES[tag].fetch_update(Relaxed, Relaxed, |v| {
                        Some(v.saturating_sub(size))
                    });
                }
                SAMPLE_HITS.fetch_sub(1, Relaxed);
            }
            return;
        }
        idx = (idx + 1) & SAMPLE_MASK;
    }
}

/// `(样本数, 每个标签的样本字节)`。调用方按 `1<<6` 放大得到估算值。
pub fn small_sample_stats() -> (usize, [usize; TAG_COUNT]) {
    use std::sync::atomic::Ordering::Relaxed;
    let mut out = [0usize; TAG_COUNT];
    for (i, slot) in SAMPLE_BYTES.iter().enumerate() {
        out[i] = slot.load(Relaxed);
    }
    (SAMPLE_HITS.load(Relaxed), out)
}

/// 标签漂移（释放时的标签与分配时不一致）的累计次数。
///
/// 这个数字越大，说明「按执行阶段打标签」这套归因越不可信。
/// 0.261167 之前它一直在悄悄把账堆到高频标签上。
static TAG_DRIFT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

pub fn tag_drift_count() -> usize {
    TAG_DRIFT.load(std::sync::atomic::Ordering::Relaxed)
}

#[inline]
fn big_header_ok(size: usize, align: usize) -> bool {
    // SXDffle 0.261168：阈值从 64KB 降到 1KB。
    //
    // 0.261167 那次「漂移修正」把中块明细修成了三个标签完全相等
    // （`1K-4K: AS3执行30MB/位图解码30MB/SWF解析30MB`）——
    // 因为「当前标签不够扣就从最大标签扣」等于把账平摊，总量对了、分布全错。
    //
    // 根因是「分配时的标签根本没被记录下来」。唯一可靠的办法是**写进块头**，
    // 而块头路径早就有（`big_header_ok` + `TAG_BYTES`），只是阈值卡在 64KB，
    // 正好把我们最想看的 1K~64KB（411MB）漏在外面。
    //
    // 降到 1KB 之后：
    // - 1K~64KB 的块每个多 16 字节（约 5 万个块 → 0.8MB 开销）；
    // - 释放时读块头，标签精确，不再漂移；
    // - `realloc` 跨阈值时走 alloc+copy+free（已有逻辑），语义不变。
    size >= 1024 && align <= BIG_HEADER
}

/// 0.261397：**线程首次分配探针**。
///
/// 79 轮的结论：闲置时那 ~383MB 废弃页，对应 `theaps.total` 约 240 个
/// 「创建又销毁」的线程堆（每个约 1.6MB）。要消掉它，必须先知道**是谁**在
/// 短命线程上碰了 Rust 分配器。
///
/// 这里在每次分配的入口做一次性判断：本线程第一次分配时，读
/// `/proc/self/task/<tid>/comm` 把线程名记下来，每个不同名字只打一条日志。
/// 名字来自 comm（15 字符），未命名线程会是空串 —— 空串本身也是信息：
/// 说明那是库/运行时自己 spawn 的线程。
#[inline]
fn probe_thread_first_alloc() {
    use std::cell::Cell;
    use std::sync::OnceLock;
    thread_local! {
        static PROBED: Cell<bool> = const { Cell::new(false) };
    }
    if PROBED.with(|c| c.replace(true)) {
        return;
    }
    let tid = unsafe { libc::syscall(libc::SYS_gettid) };
    let name = std::fs::read_to_string(format!("/proc/self/task/{tid}/comm"))
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    // 按 **tid** 去重（不是按名字）：同一个名字可能有几十个线程实例，
    // 只有逐实例记录才能看出「到底哪类线程在批量创建/销毁」。
    static SEEN: OnceLock<std::sync::Mutex<std::collections::BTreeSet<i64>>> = OnceLock::new();
    let set = SEEN.get_or_init(|| std::sync::Mutex::new(std::collections::BTreeSet::new()));
    let first = set
        .lock()
        .map(|mut g| g.len() < 400 && g.insert(tid))
        .unwrap_or(false);
    if first {
        log::info!("SXDffle 线程首次分配: [{}] tid={}", name, tid);
    }
}

fn note_alloc(ptr: *mut u8, size: usize) {
    use std::sync::atomic::Ordering::Relaxed;
    let b = alloc_bucket(size);
    BUCKET_BYTES[b].fetch_add(size, Relaxed);
    BUCKET_COUNTS[b].fetch_add(1, Relaxed);
    if size >= 1024 {
        let t = ruffle_core::alloc_tag::current() as usize;
        if t < TAG_COUNT {
            BUCKET_TAG[b * TAG_COUNT + t].fetch_add(size, Relaxed);
        }
    }
    if size < 1024 {
        sample_alloc(ptr, size, ruffle_core::alloc_tag::current());
    }
    if size >= 65536 {
        big_register(ptr as usize, size, ruffle_core::alloc_tag::current());
        // 直方图（Mutex + 512 项线性查找）只对 ≥1MB 的块维护。
        // 64KB~1MB 这一档一帧能有几万次，为了一张 TOP 表付这个代价不值。
        if size >= 1048576 {
            note_big(size, ruffle_core::alloc_tag::current());
        }
    }
}

#[inline]
fn note_free(ptr: *mut u8, size: usize, tag: u8) {
    use std::sync::atomic::Ordering::Relaxed;
    let b = alloc_bucket(size);
    if size >= 1024 {
        // SXDffle 0.261167：修「标签漂移」。
        //
        // 分配时读的是**当时**的 Guard 标签，释放时读的往往不是同一个
        // （GC 在 pump 里跑、渲染线程的 Guard 早就退出了）。
        // 原来的做法是把 `当前标签` 硬减，减到 0 就停 ——
        // 于是「AS3执行」这类高频标签只加不减，越滚越大。
        //
        // 0.261164 的 `16K-64K: 位图解码 367MB / AS3执行 278MB / SWF解析 161MB`
        // 加起来 806MB，而这一档总共只有 187MB —— **虚高 4.3 倍**，
        // 归因表彻底不可用，也就没法定位那 411MB 到底是谁。
        //
        // 现在：当前标签不够扣时，从同一尺寸档里**最大的那个标签**扣。
        // 总量不变（`BUCKET_BYTES` 仍按 size 精确扣），但分布不再虚高。
        let t = tag as usize;
        if t < TAG_COUNT {
            let idx = b * TAG_COUNT + t;
            let cur = BUCKET_TAG[idx].load(Relaxed);
            if cur >= size {
                let _ = BUCKET_TAG[idx].fetch_update(Relaxed, Relaxed, |v| {
                    Some(v.saturating_sub(size))
                });
            } else {
                let base = b * TAG_COUNT;
                let mut best_i = usize::MAX;
                let mut best_v = 0usize;
                for i in 0..TAG_COUNT {
                    let v = BUCKET_TAG[base + i].load(Relaxed);
                    if v > best_v {
                        best_v = v;
                        best_i = i;
                    }
                }
                if best_i != usize::MAX && best_v >= size {
                    let _ = BUCKET_TAG[base + best_i].fetch_update(Relaxed, Relaxed, |v| {
                        Some(v.saturating_sub(size))
                    });
                    TAG_DRIFT.fetch_add(1, Relaxed);
                }
            }
        }
    }
    if size < 1024 {
        sample_free(ptr);
    }
    if size >= 65536 {
        big_unregister(ptr as usize);
    }
    if size >= 1048576 {
        // 必须用「分配时写进块头的标签」而不是当前阶段标签：
        // 大块往往是在 GC 里释放的，那时当前标签是 0，会把 AS3 的账扣到「其他」头上。
        note_big_free(size, tag);
    }
    // saturating：dealloc 的 layout 理论上与 alloc 相同，但 realloc 边界情况
    // 可能让计数对不齐，这里宁可少算也不要下溢。
    let _ = BUCKET_BYTES[b].fetch_update(Relaxed, Relaxed, |v| Some(v.saturating_sub(size)));
    let _ = BUCKET_COUNTS[b].fetch_update(Relaxed, Relaxed, |v| Some(v.saturating_sub(1)));

}

unsafe impl std::alloc::GlobalAlloc for TrackingAlloc {
    unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
        probe_thread_first_alloc();
        // 0.261412：≥1MB 直接 mmap，不进 mimalloc。
        if large_mmap_ok(layout.size(), layout.align()) {
            let p = unsafe { large_mmap_alloc(layout.size()) };
            if !p.is_null() {
                note_alloc(p, layout.size());
            }
            return p;
        }
        if big_header_ok(layout.size(), layout.align()) {
            let with = unsafe {
                std::alloc::Layout::from_size_align_unchecked(
                    layout.size() + BIG_HEADER,
                    layout.align(),
                )
            };
            let base = unsafe { self.inner.alloc(with) };
            if base.is_null() {
                return base;
            }
            let tag = ruffle_core::alloc_tag::current() as usize;
            unsafe { *base = tag as u8 };
            if tag < TAG_COUNT {
                TAG_BYTES[tag].fetch_add(layout.size(), std::sync::atomic::Ordering::Relaxed);
            }
            let p = unsafe { base.add(BIG_HEADER) };
            note_alloc(p, layout.size());
            return p;
        }
        let p = unsafe { self.inner.alloc(layout) };
        if !p.is_null() {
            // 0.261356: aligned big blocks (GC slab) are NOT counted in TAG_BYTES.
            // This path has no block header, so dealloc can only use the *current* tag,
            // which differs from the allocation-time tag => counter only grows.
            // Real-device log: 2649MB attributed vs 1742MB physical heap.
            // Slab bytes are reported by gc_slab_bytes()/slab_occupancy() instead.
            note_alloc(p, layout.size());
        }
        p
    }

    unsafe fn alloc_zeroed(&self, layout: std::alloc::Layout) -> *mut u8 {
        probe_thread_first_alloc();
        // 0.261412：mmap 出来本来就是零页。
        if large_mmap_ok(layout.size(), layout.align()) {
            let p = unsafe { large_mmap_alloc(layout.size()) };
            if !p.is_null() {
                note_alloc(p, layout.size());
            }
            return p;
        }
        if big_header_ok(layout.size(), layout.align()) {
            // 注意：不能直接复用 alloc —— 它拿到的是未初始化内存，
            // alloc_zeroed 的契约要求用户区全零，这里必须自己清零。
            let p = unsafe { self.alloc(layout) };
            if !p.is_null() {
                unsafe { std::ptr::write_bytes(p, 0, layout.size()) };
            }
            return p;
        }
        let p = unsafe { self.inner.alloc_zeroed(layout) };
        if !p.is_null() {
            note_alloc(p, layout.size());
        }
        p
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: std::alloc::Layout) {
        // 0.261412：≥1MB 是我们自己 mmap 的，直接 munmap（物理页立即归还）。
        if large_mmap_ok(layout.size(), layout.align()) {
            note_free(ptr, layout.size(), ruffle_core::alloc_tag::current());
            unsafe { large_mmap_free(ptr) };
            return;
        }        let big = big_header_ok(layout.size(), layout.align());
        let hdr_tag = if big {
            unsafe { *(ptr.sub(BIG_HEADER)) }
        } else {
            ruffle_core::alloc_tag::current()
        };
        note_free(ptr, layout.size(), hdr_tag);
        if big {
            let base = unsafe { ptr.sub(BIG_HEADER) };
            let tag = hdr_tag as usize;
            if tag < TAG_COUNT {
                let _ = TAG_BYTES[tag].fetch_update(
                    std::sync::atomic::Ordering::Relaxed,
                    std::sync::atomic::Ordering::Relaxed,
                    |v| Some(v.saturating_sub(layout.size())),
                );
            }
            let with = unsafe {
                std::alloc::Layout::from_size_align_unchecked(
                    layout.size() + BIG_HEADER,
                    layout.align(),
                )
            };
            unsafe { self.inner.dealloc(base, with) };
            return;
        }
        // 0.261356: no symmetric TAG_BYTES debit here either (see alloc comment).
        unsafe { self.inner.dealloc(ptr, layout) }
    }

    unsafe fn realloc(
        &self,
        ptr: *mut u8,
        layout: std::alloc::Layout,
        new_size: usize,
    ) -> *mut u8 {
        probe_thread_first_alloc();
        let old_big = big_header_ok(layout.size(), layout.align());
        let new_big = big_header_ok(new_size, layout.align());
        if !old_big && !new_big {
            let p = unsafe { self.inner.realloc(ptr, layout, new_size) };
            if !p.is_null() {
                note_free(ptr, layout.size(), ruffle_core::alloc_tag::current());
                note_alloc(p, new_size);
            }
            return p;
        }
        // 跨过 64KB 边界（或一直在两侧）时，走 alloc+copy+free，保证头部语义一致。
        let new_layout = unsafe {
            std::alloc::Layout::from_size_align_unchecked(new_size, layout.align())
        };
        let np = unsafe { self.alloc(new_layout) };
        if np.is_null() {
            return np;
        }
        unsafe {
            std::ptr::copy_nonoverlapping(ptr, np, layout.size().min(new_size));
        }
        unsafe { self.dealloc(ptr, layout) };
        np
    }
}

#[cfg(feature = "alloc_jemalloc")]
#[global_allocator]
static GLOBAL_ALLOC: TrackingAlloc = TrackingAlloc { inner: InnerAlloc };

#[cfg(feature = "alloc_system")]
#[global_allocator]
static GLOBAL_ALLOC: TrackingAlloc = TrackingAlloc { inner: std::alloc::System };

#[cfg(all(not(feature = "alloc_system"), not(feature = "alloc_jemalloc")))]
#[global_allocator]
static GLOBAL_ALLOC: TrackingAlloc = TrackingAlloc { inner: mimalloc::MiMalloc };

use custom_event::RuffleEvent;

use jni::{
    errors::ThrowRuntimeExAndDefault,
    jni_sig, jni_str,
    objects::{JObject, JString},
    sys::{self, jint, jobject},
    Env, EnvUnowned, JavaVM,
};
use keycodes::{android_key_event_to_ruffle_key_descriptor, key_tag_to_key_descriptor};
use std::any::Any;
use std::rc::Rc;
use std::sync::mpsc::Sender;
use std::sync::{mpsc, MutexGuard};
use std::time::Duration;
use std::{
    panic,
    sync::{Arc, Mutex},
    thread,
    time::Instant,
};
use wgpu::rwh::{AndroidDisplayHandle, HasWindowHandle, RawDisplayHandle};

use android_activity::input::{InputEvent, KeyAction, MotionAction};
use android_activity::{AndroidApp, AndroidAppWaker, InputStatus, MainEvent, PollEvent};
use backtrace::Backtrace;
use jni::objects::JClass;

use audio::AAudioAudioBackend;
use url::Url;

use ruffle_common::duration::FloatDuration;
use ruffle_core::font::DefaultFont;
use ruffle_core::{
    backend::navigator::OwnedFuture,
    events::{LogicalKey, MouseButton, PlayerEvent},
    tag_utils::SwfMovieData,
    Player, PlayerBuilder, ViewportDimensions,
};
use ruffle_frontend_utils::backends::storage::DiskStorageBackend;
use ruffle_frontend_utils::content::PlayingContent;
use ruffle_frontend_utils::{
    backends::navigator::{ExternalNavigatorBackend, FutureSpawner},
    content::ContentDescriptor,
};

use crate::navigator::AndroidNavigatorInterface;
use crate::trace::FileLogBackend;
use crate::ui::AndroidUiBackend;
use java::JavaInterface;
use ruffle_render_wgpu::{backend::WgpuRenderBackend, target::SwapChainTarget};

/// A unique identifier for a given `Player` instance.
/// Used to track which player any currently executing future is bound to.
#[derive(Copy, Clone, Eq, PartialEq)]
pub(crate) struct PlayerId(pub(crate) i64);

impl PlayerId {
    pub(crate) fn new() -> Self {
        use std::sync::atomic::{AtomicI64, Ordering};

        static NEXT: AtomicI64 = AtomicI64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        assert!(id >= 0, "PlayerId overflowed!");
        Self(id)
    }
}

/// A `Player`-bound future that is currently running.
pub struct PlayerRunnable {
    runnable: Option<async_task::Runnable<PlayerId>>,
    spawn_thread: std::thread::ThreadId,
}

impl Drop for PlayerRunnable {
    fn drop(&mut self) {
        let Some(r) = self.runnable.take() else { return };
        if std::thread::current().id() == self.spawn_thread {
            drop(r);
        } else {
            std::mem::forget(r);
            log::warn!("SXDffle: 跨线程丢弃引擎任务，已泄漏以避免 panic");
        }
    }
}

impl PlayerRunnable {
    /// 把裸 `Runnable` 包成 `PlayerRunnable`（供嵌入式宿主自定义调度器使用）。
    pub(crate) fn from_runnable(runnable: async_task::Runnable<PlayerId>) -> Self {
        Self {
            runnable: Some(runnable),
            spawn_thread: std::thread::current().id(),
        }
    }

    /// 任务归属的 player id。
    pub(crate) fn metadata(&self) -> &PlayerId {
        self.runnable
            .as_ref()
            .map(|r| r.metadata())
            .expect("runnable 一定存在")
    }

    /// 在宿主线程上轮询这个 future。
    pub(crate) fn run(mut self) {
        if let Some(r) = self.runnable.take() {
            r.run();
        }
    }
}


/// Represents a current Player and any associated state with that player,
/// which may be lost when this Player is closed (dropped)
struct ActivePlayer {
    id: PlayerId,
    player: Arc<Mutex<Player>>,
}

#[derive(Clone)]
pub struct EventSender {
    sender: Sender<RuffleEvent>,
    waker: AndroidAppWaker,
}

impl EventSender {
    pub fn send(&self, event: RuffleEvent) {
        if self.sender.send(event).is_ok() {
            self.waker.wake();
        }
    }
}

/// A bare-bones executor that schedules tasks on the winit event loop.
struct AndroidExecutor {
    event_loop: EventSender,
    player_id: PlayerId,
}

impl<E: std::error::Error + 'static> FutureSpawner<E> for AndroidExecutor {
    fn spawn(&self, future: OwnedFuture<(), E>) {
        // Discard any errors.
        let future = async {
            if let Err(e) = future.await {
                tracing::error!("Async error: {}", e);
            }
        };

        let event_loop = self.event_loop.clone();
        let scheduler = move |task| {
            let event = RuffleEvent::TaskPoll(PlayerRunnable::from_runnable(task));
            event_loop.send(event)
        };

        let (runnable, task) = async_task::Builder::new()
            .metadata(self.player_id)
            .spawn_local(|_| future, scheduler);

        // The future should run in the background.
        task.detach();
        // Immediately schedule the future to be polled for the first time.
        runnable.schedule();
    }
}

#[tokio::main]
async fn run(app: AndroidApp) {
    let mut last_frame_time = Instant::now();
    let mut next_frame_time = Some(Instant::now());
    let mut quit = false;
    let (sender, receiver) = mpsc::channel::<RuffleEvent>();
    let mut native_window: Option<ndk::native_window::NativeWindow> = None;
    let mut playerbox: Option<ActivePlayer> = None;
    let sender = EventSender {
        sender,
        waker: app.create_waker(),
    };

    log::info!("Starting event loop...");
    let vm = unsafe { JavaVM::from_raw(app.vm_as_ptr() as *mut sys::JavaVM) };
    // This is a global reference, so it can only be borrowed, not wrapped as a local one.
    let activity_raw = app.activity_as_ptr() as jobject;

    let (trace_output, android_storage_dir) = vm
        .attach_current_thread(|env| -> jni::errors::Result<_> {
            let activity = unsafe { env.as_cast_raw::<JObject>(&activity_raw) }?;
            let trace_output = JavaInterface::get_trace_output(env, &activity);
            let android_storage_dir = JavaInterface::get_android_data_storage_dir(env, &activity);
            let _ = unsafe {
                env.set_rust_field(&*activity, jni_str!("eventLoopHandle"), sender.clone())
            };
            // Lets reqwest verify server certificates using Android's trust store.
            let context = env.new_local_ref(&*activity)?;
            rustls_platform_verifier::android::init_with_env(env, context)?;
            Ok((trace_output, android_storage_dir))
        })
        .expect("JNI calls on the main thread must succeed");

    while !quit {
        let mut needs_redraw = false;
        app.poll_events(
            Some(
                next_frame_time
                    .and_then(|next| next.checked_duration_since(last_frame_time))
                    .unwrap_or_else(|| Duration::from_millis(100)),
            ),
            |event| {
                match event {
                    PollEvent::Main(event) => match event {
                        MainEvent::Destroy => {
                            if let Some(player) = playerbox.as_ref() {
                                let mut player_lock = player.player.lock().unwrap();
                                player_lock.flush_shared_objects();
                            }
                            quit = true;
                        }
                        MainEvent::WindowResized { .. } => {
                            if let Some(player) = playerbox.as_ref() {
                                let mut player_lock = player.player.lock().unwrap();
                                let window = native_window
                                    .as_ref()
                                    .expect("native_window should be Some for a WindowResized");
                                log::info!(
                                    "WindowResized: {} x {}",
                                    window.width(),
                                    window.height()
                                );
                                let viewport_scale_factor = app
                                    .config()
                                    .density()
                                    .map(|dpi| dpi as f64 / 160.0)
                                    .unwrap_or(1.0);
                                let dimensions = ViewportDimensions {
                                    width: window.width() as u32,
                                    height: window.height() as u32,
                                    scale_factor: viewport_scale_factor,
                                };
                                player_lock.set_viewport_dimensions(dimensions);
                                needs_redraw = true;
                            }
                        }
                        MainEvent::Resume { .. } => {
                            if let Some(player) = playerbox.as_ref() {
                                if let Some(window) = native_window.as_ref() {
                                    // [NA] For some reason we can get negative sizes during a resume...
                                    if window.width() > 0 && window.height() > 0 {
                                        unsafe {
                                            let mut player = player
                                                .player
                                                .lock()
                                                .unwrap();

                                            let renderer = <dyn Any>::downcast_mut::<WgpuRenderBackend<SwapChainTarget>>(
                                                player.renderer_mut(),
                                            )
                                            .unwrap();

                                            renderer.recreate_surface_unsafe(
                                                wgpu::SurfaceTargetUnsafe::RawHandle {
                                                    raw_display_handle:
                                                        Some(RawDisplayHandle::Android(
                                                            AndroidDisplayHandle::new(),
                                                        )),
                                                    raw_window_handle: window
                                                        .window_handle()
                                                        .unwrap()
                                                        .into(),
                                                },
                                                (window.width() as u32, window.height() as u32),
                                            )
                                            .unwrap();
                                        }
                                    }
                                }
                            }
                        }
                        MainEvent::InitWindow { .. } => {
                            native_window = app.native_window();
                            let window = native_window
                                .as_ref()
                                .expect("native_window should be Some after InitWindow");
                            let viewport_scale_factor = app
                                .config()
                                .density()
                                .map(|dpi| dpi as f64 / 160.0)
                                .unwrap_or(1.0);
                            let dimensions = ViewportDimensions {
                                width: window.width() as u32,
                                height: window.height() as u32,
                                scale_factor: viewport_scale_factor,
                            };
                            log::info!(
                                "Init window: {} x {} (is existing: {})",
                                window.width(),
                                window.height(),
                                playerbox.is_some()
                            );

                            if let Some(activeplayer) = &playerbox {
                                let mut player_lock = activeplayer.player.lock().unwrap();
                                unsafe {
                                    let renderer = <dyn Any>::downcast_mut::<WgpuRenderBackend<SwapChainTarget>>(
                                        player_lock.renderer_mut(),
                                    )
                                    .unwrap();

                                    renderer.recreate_surface_unsafe(
                                        wgpu::SurfaceTargetUnsafe::RawHandle {
                                            raw_display_handle: Some(RawDisplayHandle::Android(
                                                AndroidDisplayHandle::new(),
                                            )),
                                            raw_window_handle: window
                                                .window_handle()
                                                .unwrap()
                                                .into(),
                                        },
                                        (window.width() as u32, window.height() as u32),
                                    )
                                    .unwrap();
                                }
                                player_lock.set_is_playing(true);
                            } else {
                                let renderer = unsafe {
                                    // TODO: make this take an Arc<Window> instead?
                                    WgpuRenderBackend::for_window_unsafe(
                                        wgpu::SurfaceTargetUnsafe::RawHandle {
                                            raw_display_handle: Some(RawDisplayHandle::Android(
                                                AndroidDisplayHandle::new(),
                                            )),
                                            raw_window_handle: window
                                                .window_handle()
                                                .unwrap()
                                                .into(),
                                        },
                                        (dimensions.width, dimensions.height),
                                        wgpu::Backends::GL,
                                        wgpu::PowerPreference::HighPerformance,
                                        None,
                                    )
                                    .unwrap()
                                };
                                let movie_url = Url::parse("file://movie.swf").unwrap();
                                let player_id = PlayerId::new();

                                let future_spawner = AndroidExecutor {
                                    event_loop: sender.clone(),
                                    player_id,
                                };

                                // ---- SXDffle 定制：把浏览器侧的登录态与防盗链信息注入 Flash 网络栈 ----
                                // referer：页游服务器普遍用它做防盗链校验，缺失会导致资源 403。
                                // cookie ：把 WebView 里"网页登录"得到的会话带入 Flash 的请求，
                                //          这是「先在网页登录、再进游戏」这条链路能打通的关键。
                                let (referer, cookie) = with_activity(&app, |env, activity| {
                                    (
                                        JavaInterface::get_referer(env, activity),
                                        JavaInterface::get_cookie(env, activity),
                                    )
                                })
                                .unwrap_or((None, None));
                                let referer_url =
                                    referer.as_deref().and_then(|r| Url::parse(r).ok());
                                log::info!(
                                    "SXDffle net: referer={:?}, cookie_len={}",
                                    referer_url,
                                    cookie.as_ref().map(|c| c.len()).unwrap_or(0)
                                );

                                let navigator = ExternalNavigatorBackend::new(
                                    movie_url.clone(),
                                    referer_url,
                                    cookie,
                                    future_spawner,
                                    None,
                                    // 0.261249：跟随入口协议（同 embed.rs 的理由）。
                                    movie_url.scheme() == "https",
                                    Default::default(),
                                    ruffle_core::backend::navigator::SocketMode::Allow,
                                    Rc::new(PlayingContent::DirectFile(ContentDescriptor::new_remote(movie_url))),
                                    AndroidNavigatorInterface,
                                );

                                playerbox = Some(ActivePlayer {
                                    id: player_id,
                                    player: PlayerBuilder::new()
                                            // SXDffle：接入 Android 设备字体后端，
                                            // 否则中文页游的设备字体无法加载，中文会变成方块
                                            .with_ui(AndroidUiBackend::new())
                                            .with_renderer(renderer)
                                            .with_audio(AAudioAudioBackend::new().unwrap())
                                            .with_storage(Box::new(DiskStorageBackend::new(android_storage_dir.clone())))
                                            .with_navigator(navigator)
                                            .with_log(FileLogBackend::new(trace_output.as_deref()))
                                            .with_video(
                                                ruffle_video_software::backend::SoftwareVideoBackend::new(),
                                            )
                                        .build(),
                                    }
                                );

                                let player = &playerbox.as_ref().unwrap().player;
                                let mut player_lock = player.lock().unwrap();

                                // ---- SXDffle 定制：配置默认字体链 ----
                                // SWF 里的 `_sans` / `_serif` / `_typewriter` 是通用字体别名，
                                // 引擎会用这里的列表去系统里找实际字体。
                                // 上游未配置，落回内置的拉丁字体，中文（CJK）没有字形 → 显示为方块。
                                // 这里优先指定 Android 上常见的中文字体族。
                                player_lock.set_default_font(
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
                                player_lock.set_default_font(
                                    DefaultFont::Serif,
                                    vec![
                                        "Noto Serif CJK SC".into(),
                                        "Source Han Serif SC".into(),
                                        "Noto Serif".into(),
                                    ],
                                );
                                player_lock.set_default_font(
                                    DefaultFont::Typewriter,
                                    vec!["Droid Sans Mono".into(), "Noto Sans Mono".into()],
                                );
                                let (url, bytes, flash_vars) = with_activity(&app, |env, activity| {
                                    (
                                        JavaInterface::get_swf_uri(env, activity),
                                        JavaInterface::get_swf_bytes(env, activity),
                                        JavaInterface::get_flash_vars(env, activity),
                                    )
                                })
                                .unwrap();

                                // ---- SXDffle 定制：把 flashVars 交给引擎 ----
                                // 页游的启动参数全部走 flashVars（《神仙道》有 170+ 项，
                                // 含 ip/port/hash_code 等），缺失会导致游戏初始化失败。
                                //
                                // 这里用 `form_urlencoded::parse` 解析：它按 '&' 切分并对
                                // name/value 做 URL 解码（'+' → 空格，'%XX' → 字符），
                                // 与 Flash Player 处理 flashvars 的语义一致。
                                // 若不解码，游戏会拿到含 '%' 的原始串并在 JSON.parse 处报错。
                                let parameters: Vec<(String, String)> = flash_vars
                                    .as_deref()
                                    .map(|s| {
                                        url::form_urlencoded::parse(s.as_bytes())
                                            .map(|(k, v)| (k.into_owned(), v.into_owned()))
                                            .collect()
                                    })
                                    .unwrap_or_default();
                                log::info!("SXDffle flashVars: 解析出 {} 项", parameters.len());

                                if let Some(bytes) = bytes {
                                    let movie = SwfMovieData::from_data(&bytes, url, None, None).unwrap();
                                    player_lock.mutate_with_update_context(|context| {
                                        context.set_root_movie(movie);
                                    });
                                } else {
                                    player_lock.fetch_root_movie(url, parameters, Box::new(|_| {}))
                                }
                                player_lock.set_is_playing(true); // Desktop player will auto-play.

                                player_lock.set_letterbox(ruffle_core::config::Letterbox::On);

                                player_lock.set_viewport_dimensions(dimensions);

                                last_frame_time = Instant::now();
                                next_frame_time = Some(Instant::now());

                                log::info!("MOVIE STARTED");
                            }
                        }
                        MainEvent::TerminateWindow { .. }  => {
                            let player = &playerbox.as_ref().unwrap().player;
                            let mut player_lock = player.lock().unwrap();
                            player_lock.set_is_playing(false);
                        }
                        MainEvent::InputAvailable => {
                            if let Ok(mut inputs) = app.input_events_iter() {
                                while inputs.next(|input| match input {
                                    InputEvent::MotionEvent(event) => {
                                        let window = native_window.as_ref().unwrap();
                                        let pointer = event.pointer_index();
                                        let pointer = event.pointer_at_index(pointer);
                                        let coords: (i32, i32) = get_loc_in_window(&app);
                                        let mut x = pointer.x() as f64 - coords.0 as f64;
                                        let mut y = pointer.y() as f64 - coords.1 as f64;
                                        let view_size = get_view_size(&app).unwrap();
                                        x = x * window.width() as f64 / view_size.0 as f64;
                                        y = y * window.height() as f64 / view_size.1 as f64;
                                        let ruffle_event = match event.action() {
                                            MotionAction::Down | MotionAction::PointerDown | MotionAction::ButtonPress => {
                                                PlayerEvent::MouseDown {
                                                    x,
                                                    y,
                                                    button: MouseButton::Left, // TODO
                                                    index: None, // TODO
                                                }
                                            }
                                            MotionAction::Up | MotionAction::PointerUp | MotionAction::ButtonRelease => {
                                                PlayerEvent::MouseUp {
                                                    x,
                                                    y,
                                                    button: MouseButton::Left, // TODO
                                                }
                                            }
                                            MotionAction::Move => PlayerEvent::MouseMove { x, y },
                                            _ => return InputStatus::Unhandled,
                                        };

                                        if let Some(player) = playerbox.as_ref() {
                                            player
                                                .player
                                                .lock()
                                                .unwrap()
                                                .handle_event(ruffle_event);
                                        }

                                        InputStatus::Handled
                                    }
                                    InputEvent::KeyEvent(event) => {
                                        if let Some(player) = playerbox.as_ref() {
                                            let Some(key_descriptor) =
                                                android_key_event_to_ruffle_key_descriptor(event)
                                            else {
                                                return InputStatus::Unhandled;
                                            };
                                            let down;
                                            let ruffle_event = match event.action() {
                                                KeyAction::Down => {
                                                    down = true;
                                                    PlayerEvent::KeyDown {
                                                        key: key_descriptor,
                                                    }
                                                }
                                                KeyAction::Up => {
                                                    down = false;
                                                    PlayerEvent::KeyUp { key: key_descriptor }
                                                }
                                                _ => return InputStatus::Unhandled,
                                            };
                                            player
                                                .player
                                                .lock()
                                                .unwrap()
                                                .handle_event(ruffle_event);

                                            // TODO: Use `KeyEvent.unicode_char` when it's available:
                                            // https://github.com/rust-mobile/android-activity/issues/183
                                            if down {
                                                if let LogicalKey::Character(c) = key_descriptor.logical_key {
                                                    let event = PlayerEvent::TextInput { codepoint: c };
                                                    player.player.lock().unwrap().handle_event(event);
                                                }
                                            };

                                            needs_redraw = true;
                                        }

                                        InputStatus::Handled
                                    }
                                    _ => InputStatus::Unhandled,
                                }) {}
                            }
                        }
                        _ => {} // Something else happened but it's probably not important for now.
                    },
                    PollEvent::Wake => {} // A task tried to wake us, we'll recv it below
                    PollEvent::Timeout => {} // No events happened, we'll tick as normal below
                    _ => {}               // Unknown future event
                }
            },
        );

        match receiver.try_recv() {
            Err(_) => {}
            Ok(RuffleEvent::TaskPoll(task)) => {
                // Only run the task if it matches our current player;
                // otherwise it is stale, and should be cancelled (which
                // happens implicitly on drop).
                if let Some(player) = playerbox.as_ref() {
                    if *task.metadata() == player.id {
                        task.run();
                    }
                }
            }
            Ok(RuffleEvent::VirtualKeyEvent {
                down,
                key_descriptor,
            }) => {
                if let Some(player) = playerbox.as_ref() {
                    let event = if down {
                        PlayerEvent::KeyDown {
                            key: key_descriptor,
                        }
                    } else {
                        PlayerEvent::KeyUp {
                            key: key_descriptor,
                        }
                    };
                    player.player.lock().unwrap().handle_event(event);

                    if down {
                        // TODO: Add shift/capslock and pass in uppercase characters accordingly
                        if let LogicalKey::Character(c) = key_descriptor.logical_key {
                            let event = PlayerEvent::TextInput { codepoint: c };
                            player.player.lock().unwrap().handle_event(event);
                        }
                    }
                }
            }
            Ok(RuffleEvent::RunContextMenuCallback(index)) => {
                if let Some(player) = playerbox.as_ref() {
                    player
                        .player
                        .lock()
                        .unwrap()
                        .run_context_menu_callback(index);
                }
            }
            Ok(RuffleEvent::ClearContextMenu) => {
                if let Some(player) = playerbox.as_ref() {
                    player.player.lock().unwrap().clear_custom_menu_items();
                }
            }
            Ok(RuffleEvent::RequestContextMenu) => {
                if let Some(player) = playerbox.as_ref() {
                    log::warn!("preparing context menu!");
                    let items = player.player.lock().unwrap().prepare_context_menu();
                    with_activity(&app, |env, activity| {
                        JavaInterface::show_context_menu(env, activity, &items)
                    })
                    .unwrap();
                }
            }
        }

        let new_time = Instant::now();
        let dt = new_time.duration_since(last_frame_time).as_micros();
        if dt > 0 {
            last_frame_time = new_time;
            if let Some(player) = playerbox.as_ref() {
                if let Ok(mut player) = player.player.lock() {
                    player.tick(FloatDuration::from_millis(dt as f64 / 1000.0));
                    next_frame_time = Some(new_time + player.time_til_next_frame());
                    needs_redraw = player.needs_render();
                    let audio =
                        <dyn Any>::downcast_mut::<AAudioAudioBackend>(player.audio_mut()).unwrap();
                    audio.recreate_stream_if_needed();
                }
            } else {
                next_frame_time = None;
            }
        }

        if needs_redraw {
            if let Some(player) = playerbox.as_ref() {
                if let Ok(mut player) = player.player.lock() {
                    player.render();
                }
            }
        }
    }

    let _ = vm.attach_current_thread(|env| -> jni::errors::Result<()> {
        let activity = unsafe { env.as_cast_raw::<JObject>(&activity_raw) }?;
        // Ensure that we take the EventSender back, or we'll leak it
        let _: jni::errors::Result<EventSender> =
            unsafe { env.take_rust_field(&*activity, jni_str!("eventLoopHandle")) };
        Ok(())
    });
}

#[no_mangle]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn Java_rs_ruffle_PlayerActivity_keydown<'local>(
    mut unowned_env: EnvUnowned<'local>,
    this: JObject<'local>,
    key_tag: JString<'local>,
) {
    unowned_env
        .with_env(|env| -> jni::errors::Result<()> {
            let tag = key_tag.try_to_string(env)?;

            let event_loop: MutexGuard<Sender<RuffleEvent>> =
                unsafe { env.get_rust_field(&this, jni_str!("eventLoopHandle")) }?;
            if let Some(desc) = key_tag_to_key_descriptor(&tag) {
                let _ = event_loop.send(RuffleEvent::VirtualKeyEvent {
                    down: true,
                    key_descriptor: desc,
                });
            }
            Ok(())
        })
        .resolve::<ThrowRuntimeExAndDefault>()
}

#[no_mangle]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn Java_rs_ruffle_PlayerActivity_keyup<'local>(
    mut unowned_env: EnvUnowned<'local>,
    this: JObject<'local>,
    key_tag: JString<'local>,
) {
    unowned_env
        .with_env(|env| -> jni::errors::Result<()> {
            let tag = key_tag.try_to_string(env)?;

            let event_loop: MutexGuard<Sender<RuffleEvent>> =
                unsafe { env.get_rust_field(&this, jni_str!("eventLoopHandle")) }?;
            if let Some(desc) = key_tag_to_key_descriptor(&tag) {
                let _ = event_loop.send(RuffleEvent::VirtualKeyEvent {
                    down: false,
                    key_descriptor: desc,
                });
            }
            Ok(())
        })
        .resolve::<ThrowRuntimeExAndDefault>()
}

/// Attaches the current thread to the JVM and runs `f` with the JNI environment and the activity.
///
/// Note: The activity can't be taken from `ndk_context`, because since android-activity 0.6.1,
/// that holds the `Application` instead.
pub fn with_activity<T>(
    app: &AndroidApp,
    f: impl FnOnce(&mut Env, &JObject) -> T,
) -> jni::errors::Result<T> {
    let vm = unsafe { JavaVM::from_raw(app.vm_as_ptr().cast()) };

    // This is a global reference, so it can only be borrowed, not wrapped as a local one.
    let activity_raw = app.activity_as_ptr() as jobject;

    vm.attach_current_thread(|env| {
        let activity = unsafe { env.as_cast_raw::<JObject>(&activity_raw) }?;
        Ok(f(env, &activity))
    })
}

#[no_mangle]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn Java_rs_ruffle_PlayerActivity_requestContextMenu<'local>(
    mut unowned_env: EnvUnowned<'local>,
    this: JObject<'local>,
) {
    unowned_env
        .with_env(|env| -> jni::errors::Result<()> {
            let event_loop: MutexGuard<Sender<RuffleEvent>> =
                unsafe { env.get_rust_field(&this, jni_str!("eventLoopHandle")) }?;
            let _ = event_loop.send(RuffleEvent::RequestContextMenu);
            Ok(())
        })
        .resolve::<ThrowRuntimeExAndDefault>()
}

#[no_mangle]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn Java_rs_ruffle_PlayerActivity_runContextMenuCallback<'local>(
    mut unowned_env: EnvUnowned<'local>,
    this: JObject<'local>,
    index: jint,
) {
    unowned_env
        .with_env(|env| -> jni::errors::Result<()> {
            let event_loop: MutexGuard<Sender<RuffleEvent>> =
                unsafe { env.get_rust_field(&this, jni_str!("eventLoopHandle")) }?;
            let _ = event_loop.send(RuffleEvent::RunContextMenuCallback(index as usize));
            Ok(())
        })
        .resolve::<ThrowRuntimeExAndDefault>()
}

#[no_mangle]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn Java_rs_ruffle_PlayerActivity_clearContextMenu<'local>(
    mut unowned_env: EnvUnowned<'local>,
    this: JObject<'local>,
) {
    unowned_env
        .with_env(|env| -> jni::errors::Result<()> {
            let event_loop: MutexGuard<Sender<RuffleEvent>> =
                unsafe { env.get_rust_field(&this, jni_str!("eventLoopHandle")) }?;
            let _ = event_loop.send(RuffleEvent::ClearContextMenu);
            Ok(())
        })
        .resolve::<ThrowRuntimeExAndDefault>()
}

#[no_mangle]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn Java_rs_ruffle_PlayerActivity_nativeInit<'local>(
    mut unowned_env: EnvUnowned<'local>,
    class: JClass<'local>,
    crash_callback: JObject<'local>,
    log_path: JString<'local>,
) {
    unowned_env
        .with_env(|env| -> jni::errors::Result<()> {
            native_init(env, &class, &crash_callback, &log_path)
        })
        .resolve::<ThrowRuntimeExAndDefault>()
}

fn native_init(
    env: &mut Env,
    class: &JClass,
    crash_callback: &JObject,
    log_path: &JString,
) -> jni::errors::Result<()> {
    let crash_callback = env.new_global_ref(crash_callback)?;
    let jvm = env.get_java_vm()?;

    // ---- SXDffle：初始化应用内日志文件（与 logcat 双写）----
    // 路径由 Kotlin 侧传入（getExternalFilesDir(null)/sxdffle.log），
    // 便于用户不接电脑也能导出日志。
    match log_path.try_to_string(env) {
        Ok(path) if !path.is_empty() => {
            if let Err(e) = crate::trace::init_app_log(std::path::Path::new(&path)) {
                // 失败不影响运行，只是退化为仅输出 logcat
                eprintln!("SXDffle: 无法创建日志文件 {path}: {e}");
            }
        }
        _ => {
            eprintln!("SXDffle: 未提供日志文件路径，仅输出 logcat");
        }
    }

    crate::trace::TeeLogger::install(
        android_logger::Config::default()
            .with_max_level(log::LevelFilter::Info)
            .with_tag("ruffle")
            .with_filter(
                // SXDffle：必须显式放行 `sxdffle` 模块的 info 日志。
                // 上游只写了 "warn,ruffle=info"，而本项目的关键埋点
                // （字体加载、Referer/Cookie/flashVars 传递、socket 目标）
                // 都在 sxdffle crate 下，默认会被 warn 级过滤掉，导致真机排查时
                // 抓不到任何有用信息。
                android_logger::FilterBuilder::new()
                    .parse("warn,ruffle=info,sxdffle=info")
                    .build(),
            ),
    );

    panic::set_hook(Box::new(move |info| {
        let backtrace = Backtrace::new();
        let thread = thread::current();
        let thread = thread.name().unwrap_or("<unnamed>");
        let message = match info.payload().downcast_ref::<&'static str>() {
            Some(s) => *s,
            None => match info.payload().downcast_ref::<String>() {
                Some(s) => &**s,
                None => "Box<Any>",
            },
        };

        let full = match info.location() {
            Some(location) => format!(
                "thread '{}' panicked at '{}': {}:{}\n{:?}",
                thread,
                message,
                location.file(),
                location.line(),
                backtrace
            ),
            None => format!(
                "thread '{}' panicked at '{}'\n{:?}",
                thread, message, backtrace
            ),
        };
        log::error!(target: "panic","{}", full);

        // SXDffle：内嵌宿主的 panic 不弹全屏崩溃页。
        //
        // 内嵌是实验特性，它自己失败只应让「网页里的那块画面」黑掉，
        // 而不该让整个 App 跳到 PanicActivity —— 用户会以为全屏功能也坏了。
        // 这里只记录日志，由 EmbedSession 的 status 反馈给 Kotlin 侧。
        if thread.starts_with("sxdffle-embed") || thread.starts_with("sxdffle-net") {
            log::error!(target: "panic", "SXDffle 非主线程 panic，已隔离（线程 {}）", thread);
            return;
        }

        // Any exception already pending on this thread is stashed by the attachment while the
        // callback runs, and re-thrown afterwards, so java will still discover it on their own.
        let result = jvm.attach_current_thread(|env| -> jni::errors::Result<()> {
            let java_message = env.new_string(full)?;
            env.call_method(
                &*crash_callback,
                jni_str!("onCrash"),
                jni_sig!("(Ljava/lang/String;)V"),
                &[(&java_message).into()],
            )?;
            Ok(())
        });
        if let Err(e) = result {
            log::error!(target: "panic", "Failed to report crash to java: {}", e);
        }
    }));

    JavaInterface::init(env, class);
    Ok(())
}

fn get_loc_in_window(app: &AndroidApp) -> (i32, i32) {
    // no worky :(
    //ndk_glue::native_activity().show_soft_input(true);

    with_activity(app, JavaInterface::get_loc_in_window).unwrap()
}

fn get_view_size(app: &AndroidApp) -> Result<(i32, i32), Box<dyn std::error::Error>> {
    let size = with_activity(app, |env, activity| {
        let width = JavaInterface::get_surface_width(env, activity);
        let height = JavaInterface::get_surface_height(env, activity);
        (width, height)
    })?;

    Ok(size)
}

#[no_mangle]
fn android_main(app: AndroidApp) {
    log::info!("Starting android_main...");
    // Must happen before any reqwest client is built (e.g. by the navigator backend).
    let _ = rustls::crypto::ring::default_provider().install_default();
    run(app);
}
