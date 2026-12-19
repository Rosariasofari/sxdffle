// This lint is helpful, but right now we have too many instances of it.
// TODO: Remove this once all instances are fixed.
#![allow(clippy::needless_pass_by_ref_mut)]
// This lint is good in theory, but in AVMs we often need to do `let x = args.get(0); let y = args.get(1);` etc.
// It'd make those much less readable and consistent.
#![allow(clippy::get_first)]

#[macro_use]
mod display_object;
pub use display_object::{render_visit_count, StageAlign, StageDisplayState, StageScaleMode};

#[macro_use]
extern crate num_derive;

#[macro_use]
mod avm1;
mod avm2;

// SXDffle 0.261166：监听器统计（弱引用命中率）。
pub use avm2::events::listener_stats as avm2_listener_stats;

// SXDffle 0.261178：原生操作耗时账本（找「一条指令挂几十毫秒」的那几个）。
pub mod native_prof;

/// 帧阶段累计微秒（enter/construct/scripts/exit + 子阶段），共 9 项。
pub fn frame_phase_us() -> [u64; 9] {
    let mut out = [0u64; 9];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = frame_lifecycle::PHASE_US[i].load(std::sync::atomic::Ordering::Relaxed);
    }
    out
}

/// 每帧 `MovieClip::enter_frame` 的累计调用次数。
pub fn frame_enter_calls() -> u64 {
    frame_lifecycle::ENTER_CALLS.load(std::sync::atomic::Ordering::Relaxed)
}

/// SXDffle 0.261198：AVM2 累计执行指令数（用于算「条/帧」和 ns/条）。
///
/// 战报期 `scripts + timers` 占 34%，但那是「时间」不是「工作量」。
/// 有了这个数才能判断瓶颈是「解释器太慢（ns/条 高）」还是「游戏指令太多（条/帧 高）」，
/// 两者的药完全不同：前者要超指令/JIT，后者只能靠减少调用。
pub fn avm_ops_total() -> u64 {
    avm2::opstats::total_ops()
}

/// SXDffle 0.261196：AS3 广播事件派发（enterFrame / exitFrame / frameConstructed / render）
/// 的累计微秒。
///
/// 这段是纯 AS3 回调，但被计在 enter / construct 名下（见 avm2::broadcast_event 的注释），
/// 所以它是判断「AVM 到底占多少」的关键补丁 —— 不单独记，就只能看到 scripts 那 2ms。
pub fn avm_broadcast_us() -> u64 {
    avm2::BROADCAST_US.load(std::sync::atomic::Ordering::Relaxed)
}

// SXDffle 0.261177：音频账本（只进不出的 SlotMap）。
pub use backend::audio::mixer::audio_stats as audio_stats;

// SXDffle 0.261180：AS3 容器（Array/ByteArray/Vector）缩容回收的统计。
pub use avm2::shrink::stats as avm2_shrink_stats;

// SXDffle 0.261181：BitmapData 像素被 AS3 读了多少次（判断 CPU 那份能不能砍）。
pub use bitmap::bitmap_data::pixel_read_count as bitmap_pixel_reads;
/// SXDffle：分配归属标签（已下移到 ruffle_common，宿主与引擎共用同一份）。
pub use ruffle_common::alloc_tag;
pub mod sxd_watch;
pub mod loader_stats;
mod avm_rng;
mod binary_data;
pub mod bitmap;
mod character;
pub mod context;
pub mod context_menu;
mod drawing;
mod ecma_conversions;
pub mod events;
pub mod focus_tracker;
pub mod font;
mod frame_lifecycle;
pub mod fte;
mod html;
mod input;
mod library;

// SXDffle 0.261171：摘库时被清空的具体 SWF（判断「是不是摘到下一幕要用的」）。
pub use library::last_pruned_urls;
pub mod limits;
pub mod loader;
mod local_connection;
mod net_connection;
mod orphan_manager;
pub mod pixel_bender;
mod player;
mod prelude;
pub mod socket;
mod streams;
pub mod string;
mod system_properties;
pub mod tag_utils;
mod tessellation_cache;
pub mod timer;
mod types;
mod vminterface;

pub mod backend;
pub mod compatibility_rules;
pub mod config;
#[cfg(feature = "egui")]
pub mod debug_ui;
pub mod external;
pub mod i18n;
pub mod stub;

pub use context_menu::ContextMenuItem;
pub use events::PlayerEvent;
pub use indexmap;
pub use loader::LoadBehavior;
pub use player::{collect_debt_us, mouse_state_us, frame_rate_x100, last_command_count, run_frame_count, update_phase_us, Player, PlayerBuilder, PlayerMode, PlayerRuntime, StaticCallstack};
pub use frame_lifecycle::{orphan_play_stats, skipped_leaf_count};
pub use streams::{active_stream_count, has_active_streams};
pub use timer::timer_tick_stats;

/// 内测魔改版：对象布局尺寸（诊断用）。
pub use player::object_layout_report;
pub use player::take_render_phases;
pub use bitmap::bitmap_data;
pub use ruffle_common::duration::FloatDuration;
pub use ruffle_render::backend::ViewportDimensions;
pub use swf;
pub use swf::Color;
pub use ttf_parser;

/// The newest Flash Player version known to Ruffle.
pub const NEWEST_PLAYER_VERSION: u8 = 51;

/// The default Flash Player version that Ruffle will emulate.
pub const DEFAULT_PLAYER_VERSION: u8 = 32;

/// Path to the raw playerglobal ABC, for use as an `asc.jar` import library.
pub const PLAYERGLOBAL_ABC_PATH: &str = env!("RUFFLE_PLAYERGLOBAL_ABC_PATH");

/// SXDffle：GC 堆字节统计（无锁，可从任意线程调用）。
///
/// 返回 (累计分配字节, 累计释放字节, 当前存活对象数)。
/// 因为底层是 atomic 累加，**不需要持有 Player 锁** —— 这一点很关键：
/// 战报解析期间渲染线程被脚本占住，任何要拿锁的采样都会卡死，
/// 而独立监控线程必须能在这种时刻读到真实数据。
pub fn heap_byte_stats_global() -> (usize, usize, usize) {
    gc_arena::heap_byte_stats()
}

/// SXDffle：SWF 载入体量（个数, 压缩字节, 解压字节）。
///
/// 每个 SWF 解压后是整块常驻的 `Arc<Vec<u8>>`，不受 GC 管理；
/// 这是「GC 堆之外」最大的候选之一。
pub fn swf_load_stats() -> (usize, usize, usize) {
    ruffle_common::tag_utils::swf_load_stats()
}

/// 0.1.21 M4a：验证通过后释放的 ABC 原码字节累计（iOS 监控用）。
pub fn abc_code_freed_bytes() -> usize {
    crate::avm2::verify::freed_code_bytes()
}

/// 0.1.23：GC 分配按 Rust 类型 1/512 采样（累计创建次数/字节，估算）。
pub fn gc_type_stats_top(n: usize) -> Vec<(String, u64, u64)> {
    gc_arena::type_stats::snapshot_top(n)
}

/// 0.1.25：gc-arena 累计 GC 耗时（微秒）/次数（全局原子量），供监控算「每 5 秒 GC 占了多少时间」。
pub fn gc_time_us_total() -> u64 {
    gc_arena::GC_TIME_US.load(std::sync::atomic::Ordering::Relaxed)
}
pub fn gc_runs_total() -> u64 {
    gc_arena::GC_RUNS.load(std::sync::atomic::Ordering::Relaxed)
}
