//! Frame events management
//!
//! This module aids in keeping track of which frame execution phase we are in.
//!
//! For AVM2 code, display objects execute a series of discrete phases, and
//! each object is notified about the current frame phase in rendering order.
//! When objects are created, they are 'caught up' to the current frame phase
//! to ensure correct order of operations.
//!
//! AVM1 code (presumably, either on an AVM1 stage or within an `AVM1Movie`)
//! runs in one phase, with timeline operations executing with all phases
//! inline in the order that clips were originally created.

use crate::avm2::{Avm2, EventObject};
use crate::context::UpdateContext;
use crate::display_object::{DisplayObject, MovieClip, TDisplayObject};
use crate::loader::LoadManager;
use crate::orphan_manager::OrphanManager;
use tracing::instrument;

/// Which phase of the frame we're currently in.
///
/// AVM2 frames exist in one of four phases: `Enter`, `Construct`,
/// `FrameScripts`, or `Exit`. An additional `Idle` phase covers rendering and
/// event processing.
#[derive(Copy, Clone, PartialEq, Eq, Debug, Default)]
pub enum FramePhase {
    /// We're entering the next frame.
    ///
    /// When movie clips enter a new frame, they must do two things:
    ///
    ///  - Remove all children that should not exist on the next frame.
    ///  - Increment their current frame number.
    ///
    /// Once this phase ends, we fire `enterFrame` on the broadcast list.
    Enter,

    /// We're constructing children of existing display objects.
    ///
    /// All `PlaceObject` tags should execute at this time.
    ///
    /// Once we construct the frame, we fire `frameConstructed` on the
    /// broadcast list.
    Construct,

    /// We're running all queued frame scripts.
    ///
    /// Frame scripts are the AS3 equivalent of old-style `DoAction` tags. They
    /// are queued in the `Update` phase if the current timeline frame number
    /// differs from the prior frame's one.
    FrameScripts,

    /// We're finishing frame processing.
    ///
    /// When we exit a completed frame, we fire `exitFrame` on the broadcast
    /// list.
    Exit,

    /// We're not currently executing any frame code.
    ///
    /// At this point in time, event handlers are expected to run. No frame
    /// catch-up work should execute.
    #[default]
    Idle,
}

/// Run one frame according to AVM2 frame order.
/// NOTE: The `each_orphan_movie` calls are in really odd places,
/// but this is needed to match Flash Player's output. There may
/// still be lurking bugs, but the current code matches Flash's
/// output exactly for two complex test cases (see `avm2/orphan_movie*`)
/// SXDffle：把一帧的 AVM2 生命周期拆成四段计时（毫秒）。
///
/// `update` 里 1.3 秒的黑箱，必须分清是**跑脚本**、**建对象**还是**推进时间轴**——
/// 三者优化手段完全不同：脚本要解释器优化，建对象要减少 new，
/// 时间轴要减少遍历。只报一个总数，永远只能猜。
/// SXDffle：上一帧结束时的孤儿数。每帧要对每个孤儿跑三段生命周期，
/// 这个数字直接决定帧成本（十万级就是几百毫秒）。
/// SXDffle：本帧 `stage.enter_frame` 里「真正推进时间轴」（run_frame_internal）的累计微秒。
/// 剩下那部分才是纯粹的树遍历 —— 两者优化手段完全不同。
pub static ADVANCE_US: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub static ORPHAN_COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// SXDffle 0.261190：**上一帧的孤儿总数 / 其中 playing 的个数**。
///
/// `enter 9ms（孤儿 6 · 舞台 3）` 是当前最大单笔可动项。
/// 若绝大多数孤儿不 playing，就有整棵跳过的空间；若都在播，说明是游戏真在动。
pub static ORPHAN_TOTAL: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
pub static ORPHAN_PLAYING: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// 0.261192：**空叶子孤儿数**（不播放 + 无子对象）—— 跳过它们最安全。
pub static ORPHAN_LEAF: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// 0.261192：被 `perf.orphan.leaf` 跳过的空叶子孤儿次数（累计）。
pub static SKIPPED_LEAF: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// 累计被跳过的空叶子数。
pub fn skipped_leaf_count() -> usize {
    SKIPPED_LEAF.load(std::sync::atomic::Ordering::Relaxed)
}

/// `(上一帧孤儿总数, playing 个数, 空叶子个数)`。
pub fn orphan_play_stats() -> (usize, usize, usize) {
    (
        ORPHAN_TOTAL.load(std::sync::atomic::Ordering::Relaxed),
        ORPHAN_PLAYING.load(std::sync::atomic::Ordering::Relaxed),
        ORPHAN_LEAF.load(std::sync::atomic::Ordering::Relaxed),
    )
}

/// SXDffle 0.261178：**累计**微秒（不随帧清空）。
///
/// `PHASE_MS` 是「每帧覆盖写」，日志里读到的可能是**不同帧拼接**的结果 ——
/// 177 里出现过 `enter 291ms` 但 `孤儿 2ms + 舞台 2ms`、`推进 42ms` 的组合，
/// 三者对不上，说明这张表根本不能用来做决策。累计值只增不减，
/// 宿主按采样周期取差值，就不会串帧。
pub static PHASE_US: [std::sync::atomic::AtomicU64; 9] = [
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
];

/// 每帧 `MovieClip::enter_frame` 被调用的次数（含递归到子对象）。
///
/// 这是判断「enter 段 300ms」到底是**对象太多**还是**单个太慢**的唯一直接指标：
/// 2116 个孤儿 × 平均子树大小 = 这个数。除以帧数就是「每帧要走多少个 clip」。
pub static ENTER_CALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub static PHASE_MS: [std::sync::atomic::AtomicU64; 9] = [
    std::sync::atomic::AtomicU64::new(0), // enter_frame
    std::sync::atomic::AtomicU64::new(0), // construct_frame
    std::sync::atomic::AtomicU64::new(0), // run_frame_scripts
    std::sync::atomic::AtomicU64::new(0), // exit 合计
    std::sync::atomic::AtomicU64::new(0), //   └ broadcast_frame_exited
    std::sync::atomic::AtomicU64::new(0), //   └ check_requested_context3ds
    std::sync::atomic::AtomicU64::new(0), //   └ cleanup_dead_orphans
    std::sync::atomic::AtomicU64::new(0), // enter 内：孤儿遍历
    std::sync::atomic::AtomicU64::new(0), // enter 内：stage.enter_frame
];

#[inline]
fn mark_phase(i: usize, t: std::time::Instant) {
    let us = t.elapsed().as_micros() as u64;
    PHASE_MS[i].store(us / 1000, std::sync::atomic::Ordering::Relaxed);
    PHASE_US[i].fetch_add(us, std::sync::atomic::Ordering::Relaxed);
}

#[instrument(level = "debug", skip_all)]
pub fn run_all_phases_avm2<'gc>(context: &mut UpdateContext<'gc>) {
    let stage = context.stage;

    if !stage.movie().is_action_script_3() {
        return;
    }

    ADVANCE_US.store(0, std::sync::atomic::Ordering::Relaxed);
    let t0 = std::time::Instant::now();
    *context.frame_phase = FramePhase::Enter;
    // 0.261391：enter 阶段独立记账（原来混在 `引擎帧` 里）。
    let _sxd_tag_enter = crate::alloc_tag::Guard::new(crate::alloc_tag::TAG_FRAME_ENTER);
    OrphanManager::each_orphan_obj(context, |orphan, context| {
        orphan.enter_frame(context);
    });
    // SXDffle：孤儿遍历内部会对每个孤儿递归 enter_frame（会连它的子树一起走），
    // 而孤儿之间可能是父子关系 —— 子树被重复遍历，复杂度是 O(Σ子树大小)。
    // 战报里 enter 段 300~800ms、AVM2 指令只有几万条，就是花在这里。
    let t0a = std::time::Instant::now();
    stage.enter_frame(context);
    PHASE_US[8].fetch_add(t0a.elapsed().as_micros() as u64, std::sync::atomic::Ordering::Relaxed);
    PHASE_MS[8].store(
        t0a.elapsed().as_micros() as u64 / 1000,
        std::sync::atomic::Ordering::Relaxed,
    );
    let orphan_us = t0a.duration_since(t0).as_micros() as u64;
    PHASE_MS[7].store(orphan_us / 1000, std::sync::atomic::Ordering::Relaxed);
    PHASE_US[7].fetch_add(orphan_us, std::sync::atomic::Ordering::Relaxed);
    mark_phase(0, t0);

    let t1 = std::time::Instant::now();
    *context.frame_phase = FramePhase::Construct;
    // 0.261363：construct 阶段单独打分配标签（361：16K-64K 档「引擎帧」182MB，来源未知）。
    let _sxd_tag = crate::alloc_tag::Guard::new(crate::alloc_tag::TAG_CONSTRUCT_FRAME);
    OrphanManager::each_orphan_obj(context, |orphan, context| {
        orphan.construct_frame(context);
    });
    stage.construct_frame(context);
    broadcast_frame_constructed(context);
    mark_phase(1, t1);

    let t2 = std::time::Instant::now();
    *context.frame_phase = FramePhase::FrameScripts;
    // 0.261391：帧脚本阶段独立记账。
    let _sxd_tag_scripts = crate::alloc_tag::Guard::new(crate::alloc_tag::TAG_FRAME_SCRIPTS);
    OrphanManager::each_orphan_obj(context, |orphan, context| {
        orphan.run_frame_scripts(context);
    });
    stage.run_frame_scripts(context);
    run_frame_script_cleanup(context);
    mark_phase(2, t2);

    let t3 = std::time::Instant::now();
    *context.frame_phase = FramePhase::Exit;
    // 0.261391：exit 阶段独立记账。
    let _sxd_tag_exit = crate::alloc_tag::Guard::new(crate::alloc_tag::TAG_FRAME_EXIT);
    broadcast_frame_exited(context);
    let t3a = std::time::Instant::now();
    let p4_us = t3a.duration_since(t3).as_micros() as u64;
    PHASE_MS[4].store(p4_us / 1000, std::sync::atomic::Ordering::Relaxed);
    PHASE_US[4].fetch_add(p4_us, std::sync::atomic::Ordering::Relaxed);

    // The correct time to run context3DCreated events seems to be here
    stage.check_requested_context3ds(context);
    let t3b = std::time::Instant::now();
    let p5_us = t3b.duration_since(t3a).as_micros() as u64;
    PHASE_MS[5].store(p5_us / 1000, std::sync::atomic::Ordering::Relaxed);
    PHASE_US[5].fetch_add(p5_us, std::sync::atomic::Ordering::Relaxed);

    // We cannot easily remove dead `GcWeak` instances from the orphan list
    // inside `each_orphan_movie`, since the callback may modify the orphan list.
    // Instead, we do one cleanup at the end of the frame.
    // This performs special handling of clips which became orphaned as
    // a result of a RemoveObject tag - see `cleanup_dead_orphans` for details.
    ORPHAN_COUNT.store(context.orphan_manager.len(), std::sync::atomic::Ordering::Relaxed);
    // SXDffle 0.261190：同时记「其中有多少在 playing」——决定孤儿能不能停。
    {
        let (total, playing, leaf) = context.orphan_manager.playing_stats(context.gc());
        ORPHAN_TOTAL.store(total, std::sync::atomic::Ordering::Relaxed);
        ORPHAN_PLAYING.store(playing, std::sync::atomic::Ordering::Relaxed);
        ORPHAN_LEAF.store(leaf, std::sync::atomic::Ordering::Relaxed);
    }
    context.orphan_manager.cleanup_dead_orphans(context.gc());
    let p6_us = std::time::Instant::now().duration_since(t3b).as_micros() as u64;
    PHASE_MS[6].store(p6_us / 1000, std::sync::atomic::Ordering::Relaxed);
    PHASE_US[6].fetch_add(p6_us, std::sync::atomic::Ordering::Relaxed);
    mark_phase(3, t3);

    *context.frame_phase = FramePhase::Idle;
}

/// Like `run_all_phases_avm2`, but specialized for the "nested frame" triggered
/// by a goto. This is different enough to not be worth combining into a single
/// method with extra parameters.
///
/// During a goto, we run frame construction, framescripts, and frame exits for the *entire stage*.
/// This even extends to orphans - for example, calling `gotoAndStop` on an orphan will
/// cause frame construction to get run for the *current frame* of other objects on the timeline
/// (even if the goto was called from an enterFrame event handler).
pub fn run_inner_goto_frame<'gc>(
    context: &mut UpdateContext<'gc>,
    removed_frame_scripts: &[DisplayObject<'gc>],
    initial_clip: MovieClip<'gc>,
) {
    if initial_clip.swf_version() <= 9 && initial_clip.movie().is_action_script_3() {
        // We skip the next `enter_frame` call, so that we will still run the framescripts
        // queued for our target frame.
        initial_clip.base().set_skip_next_enter_frame(true);

        return;
    }

    let stage = context.stage;
    let old_phase = *context.frame_phase;

    // When performing goto, frame scripts behave the same as when entering a new frame
    // so no separate cleanup is performed on ones registered during frame script phase
    context.frame_script_cleanup_queue.clear();

    // Note - we do *not* call `enter_frame` or dispatch an `enterFrame` event

    *context.frame_phase = FramePhase::Construct;
    OrphanManager::each_orphan_obj(context, |orphan, context| {
        orphan.construct_frame(context);
    });
    stage.construct_frame(context);
    broadcast_frame_constructed(context);

    *context.frame_phase = FramePhase::FrameScripts;
    stage.run_frame_scripts(context);
    OrphanManager::each_orphan_obj(context, |orphan, context| {
        orphan.run_frame_scripts(context);
    });

    for child in removed_frame_scripts {
        child.run_frame_scripts(context);
    }

    *context.frame_phase = FramePhase::Exit;
    broadcast_frame_exited(context);

    // We cannot easily remove dead `GcWeak` instances from the orphan list
    // inside `each_orphan_movie`, since the callback may modify the orphan list.
    // Instead, we do one cleanup at the end of the frame.
    // This performs special handling of clips which became orphaned as
    // a result of a RemoveObject tag - see `cleanup_dead_orphans` for details.
    context.orphan_manager.cleanup_dead_orphans(context.gc());

    *context.frame_phase = old_phase;
}

/// Broadcast a `enterFrame` event to all `DisplayObject`s.
pub fn broadcast_frame_entered<'gc>(context: &mut UpdateContext<'gc>) {
    let enter_frame_evt = EventObject::bare_default_event(context, "enterFrame");
    let dobject_constr = context.avm2.classes().display_object;
    Avm2::broadcast_event(context, enter_frame_evt, dobject_constr);
}

/// Broadcast a `frameConstructed` event to all `DisplayObject`s.
pub fn broadcast_frame_constructed<'gc>(context: &mut UpdateContext<'gc>) {
    let frame_constructed_evt = EventObject::bare_default_event(context, "frameConstructed");
    let dobject_constr = context.avm2.classes().display_object;
    Avm2::broadcast_event(context, frame_constructed_evt, dobject_constr);
}

/// Broadcast a `exitFrame` event to all `DisplayObject`s.
pub fn broadcast_frame_exited<'gc>(context: &mut UpdateContext<'gc>) {
    let exit_frame_evt = EventObject::bare_default_event(context, "exitFrame");
    let dobject_constr = context.avm2.classes().display_object;
    Avm2::broadcast_event(context, exit_frame_evt, dobject_constr);

    LoadManager::run_exit_frame(context);
}

/// Empty the `context.frame_script_cleanup_queue` by running frame scripts for
/// each clip in the queue.
fn run_frame_script_cleanup<'gc>(context: &mut UpdateContext<'gc>) {
    while let Some(clip) = context.frame_script_cleanup_queue.pop_front() {
        clip.set_has_pending_script(true);
        clip.set_last_queued_script_frame(None);
        clip.run_local_frame_scripts(context);
    }
}

/// Run all previously-executed frame phases on a newly-constructed display
/// object.
///
/// This is a no-op on AVM1, which has it's own catch-up logic.
pub fn catchup_display_object_to_frame<'gc>(
    context: &mut UpdateContext<'gc>,
    dobj: DisplayObject<'gc>,
) {
    if !dobj.movie().is_action_script_3() {
        return;
    }

    match *context.frame_phase {
        FramePhase::Enter => {
            dobj.enter_frame(context);
        }
        FramePhase::Construct | FramePhase::FrameScripts | FramePhase::Exit | FramePhase::Idle => {
            dobj.enter_frame(context);
            dobj.construct_frame(context);
        }
    }
}
