//! SXDffle 0.261160：可运行时调节的底层旋钮。
//!
//! ## 为什么要有这个
//!
//! 内存回收这条链上现在有近三十个阈值 —— 摘库 idle 的四档、逐出触发水位、
//! 兜底失效轮数、mimalloc 强制归还水位、GC 债务、保留头部长度……
//! 它们全是硬编码常量，每调一次都要重新编译、打包、装机、打一场战报。
//! 一轮实验二十分钟，而内存问题恰好是「多因子」的：改一个数，另外三个的
//! 合理值也跟着变。
//!
//! 这里把全部旋钮收进一张表，值存在原子变量里，改完**下一轮采样就生效**，
//! 不用重启。配合菜单里的「底层调试」窗口，就能在现场做多因子扫描。
//!
//! ## 设计约束
//!
//! - **只放 i32**：这些参数都是秒 / MB / 次数 / 百分比，不需要浮点。
//! - **表在 `ruffle-common`**：`swf_store` 也要读 `KEEP_HEAD`，
//!   而它是引擎侧 crate，不能反过来依赖宿主。
//! - **读要便宜**：`get()` 是线性查表（28 项），调用点在 15 秒级 /
//!   每部电影一次的量级上，一次比较循环完全够用。

use std::sync::OnceLock;
use std::sync::atomic::{AtomicI32, Ordering};

/// 一个旋钮的静态描述。
pub struct TuneDef {
    /// 稳定标识（JNI / 日志里用，改动会破坏已保存的配置）。
    pub id: &'static str,
    /// 分组（调试窗口里用来分节）。
    pub group: &'static str,
    /// 显示名。
    pub label: &'static str,
    /// 单位后缀（"s" / "MB" / "次" / ""）。
    pub unit: &'static str,
    pub min: i32,
    pub max: i32,
    /// SeekBar 的最小步进。
    pub step: i32,
    pub default: i32,
    /// 点击名字时弹出的详细说明。**不能含 `\t` 和 `\n`**。
    pub desc: &'static str,
}

const G_SWEEP: &str = "摘库";
const G_EVICT: &str = "逐出";
const G_GC: &str = "GC / 分配器";
const G_LIMIT: &str = "执行预算";
const G_PERF: &str = "性能";
const G_IO: &str = "窗口 / 采样";

/// 全部旋钮。顺序即调试窗口里的显示顺序。
pub static DEFS: &[TuneDef] = &[
    // ------------------------------------------------------------------ 摘库
    TuneDef {
        id: "render.min.interval",
        group: G_PERF,
        label: "渲染最小间隔",
        unit: "ms",
        min: 0,
        max: 100,
        step: 1,
        default: 0,
        desc: "两次 render 之间至少隔多少毫秒。0 = 没有闸门，每个逻辑帧都渲染。\n\n原来硬编码 33ms，依据是「每渲染一帧多占 0.2~0.3MB」。0.261195 的日志否证了这条：连续 2,175 帧 / 136 秒，RSS 2900 -> 2896MB（净 -4MB）。而闸门的代价是可测的：逻辑在 24fps 准点跑（run_frame 1.4 次/帧 x 16.3fps = 22.8），渲染却只有 16.3fps —— 每 1.4 个逻辑帧才拿到一次渲染机会，剩下的时间在 sleep 里。\n\n默认 0。若发现「手指一直动时帧率反而掉」，说明输入事件在触发额外渲染，调成 16（上限 60fps）即可。调回 33 = 旧行为，用来做 A/B 对照。",
    },
    // ------------------------------------------------------------------ 域销毁
    // ------------------------------------------------------------------ 逐出
    // ------------------------------------------------------------------ GC
    // ------------------------------------------------------------------ 执行预算
    // ------------------------------------------------------------------ 窗口 / 采样
];

static VALUES: OnceLock<Vec<AtomicI32>> = OnceLock::new();

fn values() -> &'static Vec<AtomicI32> {
    VALUES.get_or_init(|| DEFS.iter().map(|d| AtomicI32::new(d.default)).collect())
}

fn index_of(id: &str) -> Option<usize> {
    DEFS.iter().position(|d| d.id == id)
}

/// 读一个旋钮。未知 id 返回 0（调用方都按"0 = 不做"解释）。
#[inline]
pub fn get(id: &str) -> i32 {
    match index_of(id) {
        Some(i) => values()[i].load(Ordering::Relaxed),
        None => 0,
    }
}

/// 不带默认值的读（未知 id 用 `fallback`）。
#[inline]
pub fn get_or(id: &str, fallback: i32) -> i32 {
    match index_of(id) {
        Some(i) => values()[i].load(Ordering::Relaxed),
        None => fallback,
    }
}

/// 写一个旋钮，自动夹到 `[min, max]`。返回写入后的值；未知 id 返回 `None`。
pub fn set(id: &str, value: i32) -> Option<i32> {
    let i = index_of(id)?;
    let d = &DEFS[i];
    let v = value.clamp(d.min, d.max);
    values()[i].store(v, Ordering::Relaxed);
    Some(v)
}

/// 恢复单个旋钮的默认值。
pub fn reset(id: &str) -> Option<i32> {
    set(id, DEFS.iter().find(|d| d.id == id)?.default)
}

/// 全部恢复默认。
pub fn reset_all() {
    for (i, d) in DEFS.iter().enumerate() {
        values()[i].store(d.default, Ordering::Relaxed);
    }
}

/// 导出成一行一条，字段用 `\t` 分隔：
/// `id \t group \t label \t value \t min \t max \t step \t unit \t desc`
///
/// 用文本而不是 JSON，是为了 Kotlin 侧不用引 JSON 库。
/// `desc` 里的换行已写成 `\n` 字面量（两个字符），解析方自行替换。
pub fn export() -> String {
    let v = values();
    let mut out = String::with_capacity(DEFS.len() * 320);
    for (i, d) in DEFS.iter().enumerate() {
        out.push_str(d.id);
        out.push('\t');
        out.push_str(d.group);
        out.push('\t');
        out.push_str(d.label);
        out.push('\t');
        out.push_str(&v[i].load(Ordering::Relaxed).to_string());
        out.push('\t');
        out.push_str(&d.min.to_string());
        out.push('\t');
        out.push_str(&d.max.to_string());
        out.push('\t');
        out.push_str(&d.step.to_string());
        out.push('\t');
        out.push_str(d.unit);
        out.push('\t');
        // desc 里可能含真实换行（源码里写的是 \n 转义），这里替换成分隔符
        for ch in d.desc.chars() {
            match ch {
                '\n' => out.push('\u{1}'),
                '\t' => out.push(' '),
                c => out.push(c),
            }
        }
        out.push('\n');
    }
    out
}

// ---- 命名常量：调用点用这些，避免手打字符串打错 ----

/// 0.261196：渲染闸门（两次 render 的最小间隔，毫秒）。**0 = 每个逻辑帧都渲染。**
pub const RENDER_MIN_INTERVAL: &str = "render.min.interval";
/// 0.261204：渲染策略（0=needs_render 驱动，1=只在新逻辑帧渲染）。
/// 0.261200：RSS 超过它就自动跑分次完整 GC（0 = 关）。

/// 0.261252：总纲 ④-2 —— 是否把「已 unload 且已释放」的电影的域摘掉。

/// 保留头部字节数（给 `swf_store` 用）。0.261322：固定 32KB，去掉旋钮。
#[inline]
pub fn keep_head() -> usize {
    32 * 1024
}
