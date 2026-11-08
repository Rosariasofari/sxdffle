//! Special handling for AVM2 orphan objects

use crate::context::UpdateContext;
use crate::display_object::{DisplayObject, DisplayObjectWeak, TDisplayObject};
use crate::display_object::TDisplayObjectContainer;
use gc_arena::{Collect, Mutation};

/// 父链上是否存在另一个孤儿（本轮会被递归走到）。
fn has_orphan_ancestor<'gc>(
    dobj: DisplayObject<'gc>,
    roots: &[*const crate::display_object::DisplayObjectPtr],
) -> bool {
    let mut cur = dobj.parent();
    // 防御：恶意/损坏的树可能有环，最多走 64 层。
    let mut guard = 0;
    while let Some(p) = cur {
        if roots.contains(&p.as_ptr()) {
            return true;
        }
        cur = p.parent();
        guard += 1;
        if guard > 64 {
            return false;
        }
    }
    false
}

/// The list of 'orphan' objects - these objects have no parent,
/// so we need to manually run their frames in `run_all_phases_avm2` to match
/// Flash's behavior. Clips are added to this list with `add_orphan_movie`.
/// and are removed automatically by `cleanup_dead_orphans`.
///
/// We store `DisplayObjectWeak`, since we don't want to keep these objects
/// alive if they would otherwise be garbage-collected. The movie will
/// stop ticking whenever garbage collection runs if there are no more
/// strong references around (this matches Flash's behavior).
#[derive(Collect)]
#[collect(no_drop)]
pub struct OrphanManager<'gc> {
    // SXDffle：从 `Rc<Vec<..>>` 改成裸 `Vec`。
    //
    // 原来是 `Rc<Vec>` + `Rc::make_mut`，为的是在遍历过程中允许增删。
    // 但 `each_orphan_obj` 会 clone 一份 Rc 来跨越借用检查，导致引用计数 ≥2；
    // 于是**遍历中每一次 add_orphan_obj 都触发 make_mut 深拷贝整个 Vec**。
    // 战报里孤儿能到十万级：一次深拷贝 800KB，每帧几百次 → 纯内存搬运就是几百毫秒。
    // 改成裸 Vec + 下标遍历（每次短暂借用，函数调用之间不持有借用），
    // 既没有拷贝，也不需要 Rc。
    orphans: Vec<DisplayObjectWeak<'gc>>,
}

/// 0.261357：**这棵子树本帧是否有事可做**（判定结果缓存 500ms）。
///
/// 356 真机日志：每帧 43.5ms > 原来 30ms 的 TTL → 缓存**每帧必然过期**，
/// 于是每帧都对 1900 个孤儿重做一次 DFS（enter 段 11ms、7040 次调用/帧）。
/// TTL 提到 500ms，并把「播放状态变化」作为精确失效条件（见 set_playing）。
///
/// 只看两件事：有 MovieClip 在播放、或有排队 tag。
/// 其余（静止 clip、无 tag）在 `enter_frame` 里什么都不做。
/// 保守：碰到非 MovieClip（Loader/Button/Text）一律认为有事可做。
fn subtree_needs_advance<'gc>(root: crate::display_object::DisplayObject<'gc>) -> bool {
    let mut stack = vec![root];
    let mut guard = 0usize;
    while let Some(dobj) = stack.pop() {
        guard += 1;
        if guard > 20_000 {
            return true;
        }
        let Some(mc) = dobj.as_movie_clip() else {
            return true;
        };
        if mc.playing() || mc.has_queued_tags() {
            return true;
        }
        for child in mc.iter_render_list() {
            stack.push(child);
        }
    }
    false
}

/// 0.261327：被跳过的孤儿次数（累计）。
static ORPHAN_SKIPPED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// 读取并清零。
pub fn take_orphan_skipped() -> usize {
    ORPHAN_SKIPPED.swap(0, std::sync::atomic::Ordering::Relaxed)
}

static NEEDS_CACHE: std::sync::Mutex<Option<std::collections::HashMap<usize, (u64, bool)>>> =
    std::sync::Mutex::new(None);

fn now_ms() -> u64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64
}

/// 0.261365：给 `MovieClip::enter_frame` 用的公开入口（子级跳过）。
#[inline]
pub fn needs_advance_cached_pub<'gc>(dobj: crate::display_object::DisplayObject<'gc>) -> bool {
    needs_advance_cached(dobj)
}

fn needs_advance_cached<'gc>(dobj: crate::display_object::DisplayObject<'gc>) -> bool {
    let key = dobj.as_ptr() as usize;
    let now = now_ms();
    if let Ok(mut g) = NEEDS_CACHE.lock() {
        let map = g.get_or_insert_with(std::collections::HashMap::new);
        if let Some((t0, v)) = map.get(&key) {
            if now.saturating_sub(*t0) < 500 {
                return *v;
            }
        }
        let v = subtree_needs_advance(dobj);
        map.insert(key, (now, v));
        if map.len() > 80_000 {
            map.clear();
            map.insert(key, (now, v));
        }
        v
    } else {
        subtree_needs_advance(dobj)
    }
}
/// 0.261357：播放状态变化时精确失效「是否需要推进」的判定缓存。
///
/// 缓存有效期拉到 500ms 后，唯一会让判定变错的真实事件就是
/// 「某个 clip 开始/停止播放」——它比按时间猜更准，而且是低频事件。
pub fn clear_needs_cache() {
    if let Ok(mut g) = NEEDS_CACHE.lock() {
        if let Some(m) = g.as_mut() {
            m.clear();
        }
    }
}

impl<'gc> OrphanManager<'gc> {
    /// 当前孤儿数（每帧都要全量遍历，数量直接决定帧成本）。
    pub fn len(&self) -> usize {
        self.orphans.len()
    }

    /// Adds a `MovieClip` to the orphan list. In AVM2, movies advance their
    /// frames even when they are not on a display list. Unfortunately,
    /// multiple SWFS rely on this behavior, so we need to match Flash's
    /// behavior. This should not be called manually - `movie_clip` will
    /// call it when necessary.
    pub fn add_orphan_obj(&mut self, dobj: DisplayObject<'gc>) {
        // Note: comparing pointers is correct because GcWeak keeps its allocation alive,
        // so the pointers can't overlap by accident.
        //
        // SXDffle：只比对尾部 256 项，不再全表查重。
        // 原来这里对**整个列表**做线性查找，列表到十万级时，
        // 「创建 N 个对象」的复杂度就是 O(N²) —— 十万个对象 = 100 亿次比较。
        // 重复添加在时间上总是相邻的（同一个 clip 被反复 add/remove），
        // 尾部比对足够覆盖；漏判的后果只是同一个 clip 多跑一次帧脚本。
        let n = self.orphans.len();
        let start = n.saturating_sub(256);
        if self.orphans[start..]
            .iter()
            .any(|d| std::ptr::eq(d.as_ptr(), dobj.as_ptr()))
        {
            return;
        }
        self.orphans.push(dobj.downgrade());
    }


pub fn each_orphan_obj(
        context: &mut UpdateContext<'gc>,
        mut f: impl FnMut(DisplayObject<'gc>, &mut UpdateContext<'gc>),
    ) {
        // SXDffle：按下标遍历，每次只在取元素时短暂借用。
        //
        // 长度先快照：`f` 里新增的孤儿（尾部追加）本轮不跑，下一帧补上；
        // 如果 `f` 删除了元素，索引会跳过一个 —— 那一个下一帧还会被跑到，
        // 只是晚一帧，不影响正确性。
        let len = context.orphan_manager.orphans.len();

        // SXDffle 0.261178：**祖先去重**。
        //
        // `orphan.enter_frame()` 会递归走完整棵子树（`MovieClip::enter_frame`
        // 先遍历 `iter_render_list()`，再跑自己的帧）。如果某个孤儿的祖先
        // 也在孤儿表里，它的子树会被**走两遍甚至更多遍** ——
        // 战报里孤儿能到 2116 个，深层嵌套时复杂度是 O(Σ子树大小)，
        // 而这条路径每帧要跑三次（enter / construct / frameScripts）。
        //
        // 父链上有孤儿的对象本轮不单独跑：祖先那次递归一定会走到它。
        // 这既省时间，也更贴近 Flash 的语义（每个对象每帧只推进一次）。
        let mut roots: Vec<*const crate::display_object::DisplayObjectPtr> = Vec::with_capacity(len);
        for i in 0..len {
            let Some(orphan) = context.orphan_manager.orphans.get(i).copied() else {
                break;
            };
            if let Some(dobj) = valid_orphan(orphan, context.gc()) {
                roots.push(dobj.as_ptr());
            }
        }

        // `add_orphan_obj` 只比对尾部 256 项（全表查重会退化成 O(N²)），
        // 所以同一个 clip 有可能在表里出现多次 —— 那会让它的**整棵子树**
        // 每帧多跑一遍。这里按指针去重，只跑第一次。
        let mut seen: std::collections::HashSet<*const crate::display_object::DisplayObjectPtr> =
            std::collections::HashSet::with_capacity(roots.len());
        for i in 0..len {
            let Some(orphan) = context.orphan_manager.orphans.get(i).copied() else {
                break;
            };
            let Some(dobj) = valid_orphan(orphan, context.gc()) else {
                continue;
            };
            if has_orphan_ancestor(dobj, &roots) {
                continue;
            }
            if !seen.insert(dobj.as_ptr()) {
                continue;
            }
            // 整棵静态子树跳过（判定结果缓存 500ms，避免每帧 DFS 把收益吃掉）。
            if !needs_advance_cached(dobj) {
                ORPHAN_SKIPPED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                continue;
            }
            f(dobj, context);
        }
    }

    /// SXDffle 0.261190：**孤儿统计** —— `(总数, 其中 playing 的个数)`。
    ///
    /// `enter 9ms（孤儿 6 · 舞台 3）` 是当前最大的单笔可动项（占总工作 15%）。
    /// 但要判断能不能跳过，必须先知道这些孤儿里有多少在播：
    ///   - 大量「不 playing 且无 playing 子孙」的孤儿 → 可以整棵跳过
    ///   - 大多数都在 playing → 说明是游戏真的在播，不能动
    pub fn playing_stats(&self, mc: &Mutation<'gc>) -> (usize, usize, usize) {
        let mut playing = 0usize;
        // 0.261192：**空叶子** = 不播放 + 没有子对象。这类 clip 进 enter_frame
        // 以后什么都不做（不跑时间轴、无子树可遍历），是「跳过」最安全的候选。
        let mut leaf = 0usize;
        for w in &self.orphans {
            if let Some(dobj) = valid_orphan(*w, mc) {
                if let Some(m) = dobj.as_movie_clip() {
                    if m.playing() {
                        playing += 1;
                    } else if m.iter_render_list().next().is_none() {
                        leaf += 1;
                    }
                }
            }
        }
        (self.orphans.len(), playing, leaf)
    }

    /// Called at the end of `run_all_phases_avm2` - removes any movies
    /// that have been garbage collected, or are no longer orphans
    /// (they've since acquired a parent).
    pub fn cleanup_dead_orphans(&mut self, mc: &Mutation<'gc>) {
        self.orphans.retain(|d| {
            if let Some(dobj) = valid_orphan(*d, mc) {
                // All clips that become orphaned (have their parent removed, or start out with no parent)
                // get added to the orphan list. However, there's a distinction between clips
                // that are removed from a RemoveObject tag, and clips that are removed from ActionScript.
                //
                // Clips removed from a RemoveObject tag only stay on the orphan list until the end
                // of the frame - this lets them run a framescript (with 'this.parent == null')
                // before they're removed. After that, they're removed from the orphan list,
                // and will not be run in any way.
                //
                // Clips removed from ActionScript stay on the orphan list, and will be run
                // indefinitely (if there are no remaining strong references, they will eventually
                // be garbage collected).
                //
                // To detect this, we check 'placed_by_avm2_script'. This flag get set to 'true'
                // for objects constructed from ActionScript, and for objects moved around
                // in the timeline (add/remove child, swap depths) by ActionScript. A
                // RemoveObject tag will only affect objects instantiated by the timeline,
                // which have not been moved in the displaylist by ActionScript. Therefore,
                // any orphan we see that has 'placed_by_avm2_script()' should stay on the orphan
                // list, because it was not removed by a RemoveObject tag.
                dobj.placed_by_avm2_script()
            } else {
                false
            }
        });
    }
}

impl<'gc> Default for OrphanManager<'gc> {
    fn default() -> Self {
        Self {
            orphans: Vec::new(),
        }
    }
}

/// If the provided `DisplayObjectWeak` should have frames run, returns
/// Some(clip) with an upgraded `MovieClip`.
/// If this returns `None`, the entry should be removed from the orphan list.
fn valid_orphan<'gc>(
    dobj: DisplayObjectWeak<'gc>,
    mc: &Mutation<'gc>,
) -> Option<DisplayObject<'gc>> {
    dobj.upgrade(mc).filter(|dobj| dobj.parent().is_none())
}
