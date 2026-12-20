//! SXDffle 0.261206：**按时间预算驱动的维护调度器**。
//!
//! # 为什么要有它
//!
//! 到 0.261205 为止，所有「维护性工作」都散落在四个互不知情的定时器里：
//!
//! ```text
//!   250ms  GC 泵（加载期加速器，稳态里空转）
//!     1s   冲击检测
//!    15s   采样 + 逐出 + 可能一次整堆 GC
//!    20s   常态回收
//! ```
//!
//! 每一处都可能在最坏的时刻同步跑几百毫秒到十秒。实测（0.261203 日志）：
//! 2511 万对象时那一次「分次」GC **卡了 10.8 秒**；战报 6.5 分钟里 15.2% 的时间
//! 耗在 >100ms 的长帧上。
//!
//! # 新规则只有一条
//!
//! **维护花的不是「次数」，是「时间」。**
//!
//! * 每帧给一个预算（帧工作的 15%，夹在 200µs ~ 4ms）；
//! * GC 的单价用 EWMA 跟踪（纳秒/对象）；
//! * 「这一轮处理多少个对象」= 剩余预算 ÷ 单价 —— **不再写死 20 万**；
//! * 预算用完就停，剩下的留到下一帧。
//!
//! 于是「卡 10 秒」在结构上不可能再发生：不是因为阈值调得好，
//! 而是因为单次工作量本身就是从预算反算出来的。

/// 每帧维护预算的下限（微秒）。低于它就别开工，省得每帧零碎唤醒。
const MIN_CAP_US: u64 = 200;
/// 每帧维护预算的上限（微秒）。再高就会明显吃掉帧时间。
const MAX_CAP_US: u64 = 4_000;
/// 预算占「帧工作」的比例（百分比）。
const CAP_PCT: u64 = 15;

pub struct Sched {
    cap_us: u64,
    used_us: u64,
    /// GC 单价 EWMA（纳秒/对象）。初值按实测 120ns 起，几轮就收敛。
    gc_ns_per_obj: u64,
    /// 本帧已经做过的维护动作数（日志用）。
    actions: u32,
}

impl Sched {
    pub const fn new() -> Self {
        Self {
            cap_us: MAX_CAP_US,
            used_us: 0,
            gc_ns_per_obj: 120,
            actions: 0,
        }
    }

    /// 每帧开头调用一次。`work_us` 是上一帧的「tick + render」耗时。
    ///
    /// 预算跟着帧走：轻场景（16ms）给 2.4ms，重场景（60ms）夹到 4ms 上限。
    /// 这样「本来就慢的帧」不会因为维护工作再被拖长。
    pub fn begin_frame(&mut self, work_us: u64) {
        self.cap_us = (work_us * CAP_PCT / 100).clamp(MIN_CAP_US, MAX_CAP_US);
        self.used_us = 0;
        self.actions = 0;
    }

    pub fn cap_us(&self) -> u64 {
        self.cap_us
    }

    pub fn remaining_us(&self) -> u64 {
        self.cap_us.saturating_sub(self.used_us)
    }

    pub fn actions(&self) -> u32 {
        self.actions
    }

    /// 按剩余预算反算「这一轮该处理多少个对象」。
    ///
    /// `max_us` 是这一类工作的单次上限（比如 GC 一次别超过 2ms，
    /// 免得一帧里除维护之外什么都干不了）。
    pub fn gc_slice_objects(&self, max_us: u64) -> f64 {
        let us = self.remaining_us().min(max_us).max(50);
        (us as f64 * 1000.0) / self.gc_ns_per_obj.max(30) as f64
    }

    /// 按**指定的时间额度**反算对象数（**不受剩余预算约束**）。
    ///
    /// 0.261209 的教训：预算是「上限」，不是「目标」。
    /// 0.261208 每帧只给 GC 3ms，结果战报里对象从 586 万一路涨到 **1805 万**，
    /// 而 0.261207 同样的账号只在 170~310 万之间震荡 —— 收集速度跟不上分配速度时，
    /// 唯一的结果就是堆越滚越大，然后**所有**操作一起变慢（RSS 5.0GB vs 3.8GB）。
    ///
    /// 所以「追账」时必须允许透支：由调用方按欠账程度给更大的额度（见 embed.rs 的 3ms/16ms 两档）。
    pub fn gc_slice_objs(&self, us: u64) -> f64 {
        (us.max(50) as f64 * 1000.0) / self.gc_ns_per_obj.max(30) as f64
    }

    /// 记账：当一次 GC 超出了本帧预算（追账模式），累计值可能超过 cap —— 这是允许的。
    pub fn charge_gc(&mut self, us: u64) {
        self.used_us = self.used_us.saturating_add(us.max(1));
        self.actions = self.actions.saturating_add(1);
    }

    /// 汇报一轮 GC：`objs` 是**处理**的对象数（不是回收数），`us` 是实耗。
    pub fn report_gc(&mut self, objs: usize, us: u64) {
        self.used_us = self.used_us.saturating_add(us.max(1));
        self.actions = self.actions.saturating_add(1);
        if objs > 0 && us > 0 {
            let ns = (us * 1000 / objs as u64).clamp(10, 100_000);
            // EWMA：0.7 旧 + 0.3 新，几轮就收敛，又不至于被单次抖动带偏。
            self.gc_ns_per_obj = (self.gc_ns_per_obj * 7 + ns * 3) / 10;
        }
    }

    pub fn gc_ns_per_obj(&self) -> u64 {
        self.gc_ns_per_obj
    }

    /// 估算「整堆扫一遍」要多久（微秒）。
    ///
    /// 用途：决定「该不该做整堆 GC」这件事本身也要有依据 ——
    /// 估算超过预算上限的，一律走切片，永远不在渲染线程上整堆扫。
    pub fn full_gc_estimate_us(&self, objs: usize) -> u64 {
        objs as u64 * self.gc_ns_per_obj / 1000
    }
}
