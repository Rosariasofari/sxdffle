//! SXDffle：分配归属标签。
//!
//! 目的：把「分配器里那 800MB 到底是谁的」这件事量化。
//! 做法：在几个粗粒度的执行阶段设置线程局部标签，宿主的全局分配器在
//! `alloc/dealloc` 时读一下标签，就能得到「每个阶段的存活字节」。
//!
//! 为什么不用栈回溯：在 malloc 钩子里 unwind 有崩溃风险（真机验证成本高），
//! 而我们的可疑面只有几个（SWF 解析、位图解码、渲染、脚本、音频），
//! 打标签足够定位，且零风险。
//!
//! 用 `const` 初始化的 `Cell<u8>` 不会在 TLS 首次访问时分配，
//! 因此在分配器里调用是安全的。

use std::cell::Cell;

/// 标签数量（与宿主 `lib.rs` 的 TAG_BYTES 保持一致）。
///
/// 0.261121：从 8 扩到 13，新增 AS3 数组/位图/字节流/字串 四个细分标签
/// 和一个 **GC slab** 标签。后者是关键：slab 是在脚本执行中按需向系统
/// 要的 1MB 块，过去会被记成「AS3执行」，导致 0.261120 那 2GB 里
/// 有 700MB 其实是 GC 堆本身。
/// 0.261205：再加三个，专门拆开原来那个「宿主线程」黑洞。
///
/// 实测（19:16 稳态）「宿主线程」占 **412MB**（大块 306 + 小对象 106），
/// 是仅次于 GC slab 和 AS3执行 的第三大块，但它是个垃圾桶：
/// tick、采样、JNI 消息、tokio 网络线程全都落在里面，没法动手。
/// 拆成 tick / 采样 / 消息 三类之后，下次就能指到具体那一段。
pub const TAG_COUNT: usize = 26;

/// 0.261219：把 `宿主Tick` 那 318MB 再拆两刀。
///
/// 318MB 是我们自己代码分配的（不是 AS3、不是位图、不是 SWF），
/// 而 tick 里只有三个子阶段：sockets、net_connections、update(StreamManager)。
/// 拆开就知道该改哪一个。
pub const TAG_HOST_NET: u8 = 17;
pub const TAG_HOST_UPD: u8 = 18;
/// 0.261220：`run_frame()` 里**引擎侧**的分配（AS3 部分会被内层标签覆盖）。
///
/// 219 的结论是否定的：网络 <8MB、Update <8MB，那 337MB 不在那里。
/// 剩下唯一的可能就是每帧的 `run_frame`（显示列表、动作队列、clip 构造）。
pub const TAG_ENGINE_FRAME: u8 = 19;

/// 0.261363：`run_all_phases_avm2` 里 **construct 阶段** 的分配。
pub const TAG_CONSTRUCT_FRAME: u8 = 20;

/// 0.261391：把 `引擎帧` 剩下的 232MB 按阶段拆开。
///
/// 75 轮的空闲实测：大块归属里 `引擎帧 232MB`（其中 16K-64K 档 138MB），
/// 是全表最大的一项，而 Flash 没有对应物。construct 已经有独立标签，
/// 但 enter / frame_scripts / exit 三段仍然混在 19 里，看不出是谁。
/// 这三段加上后，`引擎帧` 只会剩下 run_frame 里真正的「其它」。
pub const TAG_FRAME_ENTER: u8 = 21;
pub const TAG_FRAME_SCRIPTS: u8 = 22;
pub const TAG_FRAME_EXIT: u8 = 23;

/// 0.261392：`引擎帧` 拆完 enter/construct/scripts/exit 后仍有 233MB 不在这四段里，
/// 只剩下 `run_frame` 的两块：**preload**（加载/解析/构造）和 **post_frame_callbacks**。
/// 这两个标签就是为了确认 233MB 到底挂在哪一边。
pub const TAG_FRAME_PRELOAD: u8 = 24;
pub const TAG_FRAME_CALLBACK: u8 = 25;

/// tick 阶段（`Player::tick`：update / timers / sockets / run_frame 之外的部分）。
pub const TAG_HOST_TICK: u8 = 14;
/// 宿主采样（日志、RSS/频率读取、GC 统计）。
pub const TAG_HOST_SAMPLE: u8 = 15;
/// 宿主消息处理（JNI 事件、锁等待前后的小分配）。
pub const TAG_HOST_MSG: u8 = 16;

/// GC slab 的专用标签。
pub const TAG_GC_SLAB: u8 = 12;

pub const NAMES: [&str; TAG_COUNT] = [
    "其他/未标注",
    "SWF解析",
    "位图解码",
    "AS3执行",
    "渲染",
    "音频",
    "网络",
    "字体",
    "AS3数组",
    "AS3位图",
    "AS3字节流",
    "AS3字串",
    "GC slab",
    "宿主线程",
    "宿主Tick",
    "宿主采样",
    "宿主消息",
    "宿主网络",
    "宿主Update",
    "引擎帧",
    // 0.261363：把「引擎帧」再拆一刀 —— 361 日志里 16K-64K 档的「引擎帧」占 182MB，
    // 需要知道它是「构造帧时创建对象」还是「帧内其它分配」。
    "构造帧",
    // 0.261391：再把 enter / frame_scripts / exit 三段拆出来。
    "帧Enter",
    "帧脚本",
    "帧Exit",
    // 0.261392：run_frame 剩下的两块。
    "帧Preload",
    "帧回调",
];

thread_local! {
    static TAG: Cell<u8> = const { Cell::new(0) };
    /// 本线程正在为 GC slab 向系统要内存。
    static IN_SLAB: Cell<bool> = const { Cell::new(false) };
}

fn slab_hook(enter: bool) {
    IN_SLAB.with(|c| c.set(enter));
}

/// 把「slab 分配中」的标记注入 gc-arena。
///
/// 必须是 gc-arena 在 `alloc` 前后回调我们，而不是我们自己去猜：
/// 全局开关会把**同一时刻别的线程**的分配也标成 slab（战报期间 SWF
/// 正在另一线程解压 36MB，被误标就毁了整张归因表）。
pub fn install_slab_hook() {
    // 0.261389：`gc_arena::SLAB_HOOK` 只存在于**工作区 patch 过的 gc-arena 分叉**里。
    // 单独在 host 上构建 `ruffle_common` 时会解析到上游 gc-arena（没有这个钩子），
    // 整个 crate 就编译失败 —— 这也是 host 单测一直跑不起来的原因之一。
    // 按 Android 门控：设备上的归因行为完全不变，host 上退化为不安装钩子。
    #[cfg(target_os = "android")]
    {
        use std::sync::atomic::Ordering;
        let _ = gc_arena::SLAB_HOOK.compare_exchange(
            0,
            slab_hook as usize,
            Ordering::Relaxed,
            Ordering::Relaxed,
        );
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = slab_hook as usize;
    }
}

#[inline]
pub fn current() -> u8 {
    // slab 自己的 1MB 块单独成类：它由 GC 在任意阶段按需申请，
    // 若按当前阶段记账，会把「GC 堆有多大」混进「脚本分配了多少」。
    if IN_SLAB.with(|c| c.get()) {
        return TAG_GC_SLAB;
    }
    TAG.with(|c| c.get())
}

#[inline]
fn set(t: u8) -> u8 {
    TAG.with(|c| {
        let old = c.get();
        c.set(t);
        old
    })
}

/// 给当前线程设一个长期标签（线程入口调用，不需要守卫）。
///
/// SXDffle 0.261172：tokio 的网络线程、音频线程过去没有任何标签，
/// 它们分配的东西全落到「其他/未标注」里 —— 171 里那是 366MB 大块 + 115MB 小块。
pub fn set_thread_tag(tag: u8) {
    let _ = set(tag);
}

/// 作用域守卫：构造时切换标签，析构时恢复。
pub struct Guard(u8);

impl Guard {
    #[inline]
    pub fn new(tag: u8) -> Self {
        Guard(set(tag))
    }
}

impl Drop for Guard {
    #[inline]
    fn drop(&mut self) {
        let old = self.0;
        TAG.with(|c| c.set(old));
    }
}
