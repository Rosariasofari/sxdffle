use crate::DEFAULT_PLAYER_VERSION;
use crate::avm_rng::AvmRng;
use crate::avm1::Attribute;
use crate::avm1::Avm1;
use crate::avm1::Object;
use crate::avm1::Value;
use crate::avm1::VariableDumper;
use crate::avm1::{Activation, ActivationIdentifier};
use crate::avm2::object::EventObject as Avm2EventObject;
use crate::avm2::{Activation as Avm2Activation, Avm2, CallStack, SharedObjectObject};
use crate::backend::navigator::ErrorResponse;
use crate::backend::navigator::FetchReason;
use crate::backend::navigator::OwnedFuture;
use crate::backend::navigator::SuccessResponse;
use crate::backend::ui::FontDefinition;
use crate::backend::{
    audio::{AudioBackend, AudioManager},
    locale::LocaleBackend,
    log::LogBackend,
    navigator::{NavigatorBackend, Request},
    storage::StorageBackend,
    ui::{MouseCursor, UiBackend},
};
use crate::compatibility_rules::CompatibilityRules;
use crate::compatibility_rules::UrlRewriteStage;
use crate::config::Letterbox;
use crate::context::{ActionQueue, ActionType, RenderContext, UpdateContext};
use crate::context_menu::{
    BuiltInItemFlags, ContextMenuCallback, ContextMenuItem, ContextMenuState,
};
use crate::display_object::Avm2MousePick;
use crate::display_object::{
    EditText, GotoInfo, InteractiveObject, Stage, StageAlign, StageDisplayState, StageScaleMode,
    StopOrPlay, TInteractiveObject, WindowMode,
};
use crate::events::GamepadButton;
use crate::events::PlayerNotification;
use crate::events::{ButtonKeyCode, ClipEvent, ClipEventResult, KeyCode, MouseButton, PlayerEvent};
use crate::external::{ExternalInterface, ExternalInterfaceProvider, NullFsCommandProvider};
use crate::external::{FsCommandProvider, Value as ExternalValue};
use crate::focus_tracker::NavigationDirection;
use crate::font::DefaultFont;
use crate::frame_lifecycle::{FramePhase, run_all_phases_avm2};
use crate::input::InputEvent;
use crate::input::InputManager;
use crate::library::Library;
use crate::limits::ExecutionLimit;
use crate::loader::{LoadBehavior, LoadManager};
use crate::local_connection::LocalConnections;
use crate::net_connection::NetConnections;
use crate::orphan_manager::OrphanManager;
use crate::prelude::*;
use crate::socket::Sockets;
use crate::streams::StreamManager;
use crate::string::{AvmString, AvmStringInterner, StringContext};
use crate::stub::StubCollection;
use crate::system_properties::SystemProperties;
use crate::tag_utils::{SwfMovie, SwfMovieData};
use crate::timer::Timers;
use crate::vminterface::Instantiator;
use async_channel::Sender;
use enumset::EnumSet;
use fnv::FnvHashSet;
use gc_arena::lock::GcRefLock;
use gc_arena::{Collect, DynamicRootSet, Mutation, Rootable};
use ruffle_common::duration::FloatDuration;
use ruffle_macros::istr;
use ruffle_render::backend::{RenderBackend, ViewportDimensions, null::NullRenderer};
use ruffle_render::commands::CommandList;
use ruffle_render::quality::StageQuality;
use ruffle_render::transform::TransformStack;
use ruffle_video::backend::VideoBackend;
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::ops::{Deref, DerefMut};
use std::rc::{Rc, Weak as RcWeak};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering as AtomicOrdering};

/// SXDffle 0.261188：**`tick` 里 `update` 的五段耗时**（累计微秒）。
///
/// 187 测出 update 每帧 10.6ms（4 轮 × 2.65），每秒 198ms，占总工作 20%。
/// 但它内部有五个完全不同的东西：
///
/// ```text
///   [0] audio_skew     —— 进出 arena 算音画对齐
///   [1] sockets        —— TCP 轮询
///   [2] net_connections—— HTTP/加载器
///   [3] timers         —— AS3 Timer / setInterval（**游戏那个 3ms 的来源**）
///   [4] stream         —— 流式音频
///   [5] audio          —— AAudio tick
/// ```
///
/// 只有拆开才知道「能不能降频」：timers 贵说明是游戏逻辑，sockets 贵说明是网络轮询。
pub static UPDATE_PHASE_US: [AtomicUsize; 6] = [
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
];

/// SXDffle 0.261189：**累计 `run_frame` 调用次数**。
///
/// `帧阶段 17ms` 是「每渲染帧的 run_frame 总耗时」，但一直不知道它由几次组成。
/// 188 的账差了 2.9ms：`tick 27.3 − 帧阶段 17 − update 分段 7.4 = 2.9`。
/// 有了次数才能算「单次 run_frame 成本」，也才能判断帧阶段里有没有 preload 之类
/// 四段之外的东西。
pub static RUN_FRAME_COUNT: AtomicUsize = AtomicUsize::new(0);

/// 截自增的 `run_frame` 调用次数。
pub fn run_frame_count() -> usize {
    RUN_FRAME_COUNT.load(AtomicOrdering::Relaxed)
}

/// SXDffle 0.261191：**最近一次的 `frame_rate`**（×100 存整数，避免浮点原子）。
///
/// 190 用 `player.try_lock().map(|p| p.frame_rate())` 打出来是 `逻辑 0 fps` ——
/// 分不清是「锁拿不到」还是「字段真是 0」。改成在 `tick` 里（已持有锁）存一份快照，
/// 日志只读原子量，两种可能立刻分开。
pub static FRAME_RATE_X100: AtomicUsize = AtomicUsize::new(0);

/// 最近一次的帧率（fps）。0 表示还没跑过 tick。
pub fn frame_rate_x100() -> usize {
    FRAME_RATE_X100.load(AtomicOrdering::Relaxed)
}

/// SXDffle 0.261193：**`collect_debt` 的累计微秒**。
///
/// `Player::update` 每次结束都会调它，而 tick 每帧调 `update` 20 次
/// （4 轮 × 5 个子步骤：skew/sockets/net/timers/stream）。空 update 也要付这份钱。
pub static COLLECT_DEBT_US: AtomicUsize = AtomicUsize::new(0);

/// 累计的 `collect_debt` 微秒。
pub fn collect_debt_us() -> u64 {
    COLLECT_DEBT_US.load(AtomicOrdering::Relaxed) as u64
}

/// SXDffle 0.261194：**`update_mouse_state` 的累计微秒**（含 `run_mouse_pick` 的树遍历）。
pub static MOUSE_STATE_US: AtomicUsize = AtomicUsize::new(0);

/// 0.261423：**鼠标 hover 刷新的节流状态**。
///
/// `Player::update` 每次都会跑 `update_mouse_state`（含整棵显示树的 `run_mouse_pick`），
/// 而 tick 每帧调用 update 约 23 次（4.6 轮 × 5 个子步骤）。
/// 422 实测：`mouse 7.72ms/帧`，是 tick 14.6ms 里最大的一块 —— 鼠标根本没动，
/// 却在反复遍历显示树。
///
/// 这里加 100ms 节流：鼠标不动时每秒最多刷新 10 次 hover（人眼无感），
/// 需要渲染的帧则照常刷新，保证 hover 视觉即时。
static MOUSE_REFRESH_EPOCH: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
static MOUSE_REFRESH_LAST_MS: AtomicU64 = AtomicU64::new(0);

/// 累计的鼠标状态刷新微秒。
pub fn mouse_state_us() -> u64 {
    MOUSE_STATE_US.load(AtomicOrdering::Relaxed) as u64
}

/// 返回 update 五段的累计微秒。
pub fn update_phase_us() -> [u64; 6] {
    [
        UPDATE_PHASE_US[0].load(AtomicOrdering::Relaxed) as u64,
        UPDATE_PHASE_US[1].load(AtomicOrdering::Relaxed) as u64,
        UPDATE_PHASE_US[2].load(AtomicOrdering::Relaxed) as u64,
        UPDATE_PHASE_US[3].load(AtomicOrdering::Relaxed) as u64,
        UPDATE_PHASE_US[4].load(AtomicOrdering::Relaxed) as u64,
        UPDATE_PHASE_US[5].load(AtomicOrdering::Relaxed) as u64,
    ]
}
use std::sync::{Arc, Mutex, Weak};

/// SXDffle 0.261185：上一帧生成的 Command 数（见 `Player::render`）。
static LAST_COMMAND_COUNT: AtomicUsize = AtomicUsize::new(0);

/// 返回最近一帧 `CommandList` 的长度（mask/visible 过滤之后的命令数）。
pub fn last_command_count() -> usize {
    LAST_COMMAND_COUNT.load(AtomicOrdering::Relaxed)
}
use std::time::Duration;
use tracing::instrument;
use web_time::Instant;

#[cfg(feature = "default_font")]
pub const FALLBACK_DEVICE_FONT: &[u8] = include_bytes!("../assets/notosans.subset.ttf.gz");

#[derive(Collect)]
#[collect(no_drop)]
struct GcRoot<'gc> {
    avm2_callstack: GcRefLock<'gc, CallStack<'gc>>,
    data: GcRefLock<'gc, GcRootData<'gc>>,
}

#[derive(Clone)]
pub struct StaticCallstack {
    arena: RcWeak<RefCell<GcArena>>,
}

impl StaticCallstack {
    pub fn avm2(&self, f: impl for<'gc> FnOnce(&CallStack<'gc>)) {
        if let Some(arena) = self.arena.upgrade()
            && let Ok(arena) = arena.try_borrow()
        {
            arena.mutate(|_, root| {
                let callstack = root.avm2_callstack.borrow();
                if !callstack.is_empty() {
                    f(&callstack);
                }
            })
        }
    }
}

#[derive(Collect)]
#[collect(no_drop)]
pub struct MouseData<'gc> {
    /// A set of custom cursors registered via `flash.ui.Mouse.registerCursor()`.
    pub custom_cursors: FnvHashSet<AvmString<'gc>>,

    /// When setting `flash.ui.Mouse.cursor`, if the value exists
    /// in `custom_cursors`, then it will be stored here for the
    /// getter to return, but `forced_cursor` will still be `None`.
    pub current_custom_cursor: Option<AvmString<'gc>>,

    /// The object that the mouse is currently hovering over.
    pub hovered: Option<InteractiveObject<'gc>>,

    /// If the mouse is down, the object that the mouse is currently pressing.
    pub pressed: Option<InteractiveObject<'gc>>,
    pub right_pressed: Option<InteractiveObject<'gc>>,
    pub middle_pressed: Option<InteractiveObject<'gc>>,

    /// The cursor forced through `flash.ui.Mouse.cursor`. `None` corresponds to
    /// `MouseCursor.AUTO`: the cursor is chosen automatically from the object
    /// under the pointer. Any other value overrides that automatic choice.
    #[collect(require_static)]
    pub forced_cursor: Option<MouseCursor>,

    /// Whether `Player::update_drag` is currently inside its drop-target
    /// mouse pick.
    ///
    /// That pick resolves AVM1 `hitArea` properties, which can run a user
    /// getter that calls `stopDrag()` and thereby re-enter `update_drag`
    /// while the drag is still active; this flag makes the nested call a
    /// no-op instead of recursing until stack overflow.
    pub updating_drop_target: bool,
}

impl<'gc> MouseData<'gc> {
    pub fn pressed(&self, button: MouseButton) -> Option<InteractiveObject<'gc>> {
        match button {
            MouseButton::Unknown => None,
            MouseButton::Left => self.pressed,
            MouseButton::Right => self.right_pressed,
            MouseButton::Middle => self.middle_pressed,
        }
    }

    pub fn set_pressed(&mut self, button: MouseButton, value: Option<InteractiveObject<'gc>>) {
        match button {
            MouseButton::Unknown => {}
            MouseButton::Left => self.pressed = value,
            MouseButton::Right => self.right_pressed = value,
            MouseButton::Middle => self.middle_pressed = value,
        }
    }
}

#[derive(Collect)]
#[collect(no_drop)]
struct GcRootData<'gc> {
    root_swf: SwfMovie<'gc>,

    library: Library<'gc>,

    /// The root of the display object hierarchy.
    ///
    /// It's children are the `level`s of AVM1, it may also be directly
    /// accessed in AVM2.
    stage: Stage<'gc>,

    mouse_data: MouseData<'gc>,

    /// The object being dragged via a `startDrag` action.
    drag_object: Option<DragObject<'gc>>,

    /// Interpreter state for AVM1 code.
    avm1: Avm1<'gc>,

    /// Interpreter state for AVM2 code.
    avm2: Avm2<'gc>,

    action_queue: ActionQueue<'gc>,
    interner: AvmStringInterner<'gc>,

    /// Object which manages asynchronous processes that need to interact with
    /// data in the GC arena.
    load_manager: LoadManager<'gc>,

    avm1_shared_objects: HashMap<String, Object<'gc>>,

    avm2_shared_objects: HashMap<String, SharedObjectObject<'gc>>,

    /// Text fields with unbound variable bindings.
    unbound_text_fields: Vec<EditText<'gc>>,

    /// Timed callbacks created with `setInterval`/`setTimeout`.
    timers: Timers<'gc>,

    current_context_menu: Option<ContextMenuState<'gc>>,

    /// External interface for (for example) JavaScript <-> ActionScript interaction
    external_interface: ExternalInterface<'gc>,

    /// Manager of active sound instances.
    audio_manager: AudioManager<'gc>,

    /// List of actively playing streams to decode.
    stream_manager: StreamManager<'gc>,

    sockets: Sockets<'gc>,

    /// List of active NetConnection objects.
    net_connections: NetConnections<'gc>,

    local_connections: LocalConnections<'gc>,

    orphan_manager: OrphanManager<'gc>,

    /// Dynamic root for allowing handles to GC objects to exist outside of the GC.
    dynamic_root: DynamicRootSet<'gc>,

    post_frame_callbacks: Vec<PostFrameCallback<'gc>>,
}

#[derive(Collect)]
#[collect(no_drop)]
pub struct PostFrameCallback<'gc> {
    #[collect(require_static)]
    #[expect(clippy::type_complexity)]
    pub callback: Box<dyn for<'b> FnOnce(&mut UpdateContext<'b>, DisplayObject<'b>) + 'static>,
    pub data: DisplayObject<'gc>,
}

impl<'gc> GcRootData<'gc> {
    /// Splits out parameters for creating an `UpdateContext`
    /// (because we can borrow fields of `self` independently)
    #[expect(clippy::type_complexity)]
    fn update_context_params(
        &mut self,
    ) -> (
        Stage<'gc>,
        &mut SwfMovie<'gc>,
        &mut Library<'gc>,
        &mut ActionQueue<'gc>,
        &mut AvmStringInterner<'gc>,
        &mut Avm1<'gc>,
        &mut Avm2<'gc>,
        &mut Option<DragObject<'gc>>,
        &mut LoadManager<'gc>,
        &mut HashMap<String, Object<'gc>>,
        &mut HashMap<String, SharedObjectObject<'gc>>,
        &mut Vec<EditText<'gc>>,
        &mut Timers<'gc>,
        &mut Option<ContextMenuState<'gc>>,
        &mut ExternalInterface<'gc>,
        &mut AudioManager<'gc>,
        &mut StreamManager<'gc>,
        &mut Sockets<'gc>,
        &mut NetConnections<'gc>,
        &mut LocalConnections<'gc>,
        &mut OrphanManager<'gc>,
        &mut Vec<PostFrameCallback<'gc>>,
        &mut MouseData<'gc>,
        DynamicRootSet<'gc>,
    ) {
        (
            self.stage,
            &mut self.root_swf,
            &mut self.library,
            &mut self.action_queue,
            &mut self.interner,
            &mut self.avm1,
            &mut self.avm2,
            &mut self.drag_object,
            &mut self.load_manager,
            &mut self.avm1_shared_objects,
            &mut self.avm2_shared_objects,
            &mut self.unbound_text_fields,
            &mut self.timers,
            &mut self.current_context_menu,
            &mut self.external_interface,
            &mut self.audio_manager,
            &mut self.stream_manager,
            &mut self.sockets,
            &mut self.net_connections,
            &mut self.local_connections,
            &mut self.orphan_manager,
            &mut self.post_frame_callbacks,
            &mut self.mouse_data,
            self.dynamic_root,
        )
    }
}

type GcArena = gc_arena::Arena<Rootable![GcRoot<'_>]>;

/// ActionScript 侧调用 `System.gc()` 时置位，由下一次 `tick` 真正执行。
///
/// 不能在 native 方法里直接跑 GC：那一刻 Player 正被 tick 持有，
/// 再去 lock 会死锁。用标志延后到 tick 末尾最安全。
pub static GC_REQUESTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum RunState {
    Playing,
    Suspended,
    Stepping,
}

/// 0.261356: render phase timing (build commands vs submit/present).
static RENDER_BUILD_US: AtomicU64 = AtomicU64::new(0);
static RENDER_SUBMIT_US: AtomicU64 = AtomicU64::new(0);

/// Returns and resets `(build, submit)` microseconds.
pub fn take_render_phases() -> (u64, u64) {
    (
        RENDER_BUILD_US.swap(0, AtomicOrdering::Relaxed),
        RENDER_SUBMIT_US.swap(0, AtomicOrdering::Relaxed),
    )
}
pub struct Player {
    /// The version of the player we're emulating.
    ///
    /// This serves a few purposes, primarily for compatibility:
    ///
    /// * ActionScript can query the player version, ostensibly for graceful
    ///   degradation on older platforms. Certain SWF files broke with the
    ///   release of Flash Player 10 because the version string contains two
    ///   digits. This allows the user to play those old files.
    /// * Player-specific behavior that was not properly versioned in Flash
    ///   Player can be enabled by setting a particular player version.
    player_version: u8,

    /// The runtime we're emulating (Flash Player or Adobe AIR).
    /// In Adobe AIR mode, additional classes are available
    #[expect(unused)]
    player_runtime: PlayerRuntime,

    /// Whether we're emulating the release or the debug build.
    player_mode: PlayerMode,

    run_state: RunState,
    needs_render: bool,

    renderer: Box<dyn RenderBackend>,
    audio: Box<dyn AudioBackend>,
    navigator: Box<dyn NavigatorBackend>,
    storage: Box<dyn StorageBackend>,
    log: Box<dyn LogBackend>,
    ui: Box<dyn UiBackend>,
    video: Box<dyn VideoBackend>,
    locale: Box<dyn LocaleBackend>,

    transform_stack: TransformStack,

    rng: AvmRng,

    gc_arena: Rc<RefCell<GcArena>>,

    frame_rate: f64,
    forced_frame_rate: bool,
    actions_since_timeout_check: u32,

    frame_phase: FramePhase,

    stub_tracker: StubCollection,

    /// A time budget for executing frames.
    /// Gained by passage of time between host frames, spent by executing SWF frames.
    /// This is how we support custom SWF framerates
    /// and compensate for small lags by "catching up" (up to MAX_FRAMES_PER_TICK).
    frame_accumulator: FloatDuration,
    recent_run_frame_timings: VecDeque<f64>,

    /// Faked time passage for fooling hand-written busy-loop FPS limiters.
    time_offset: u32,

    input: InputManager,

    mouse_in_stage: bool,
    mouse_position: Point<Twips>,

    /// The current mouse cursor icon.
    mouse_cursor: MouseCursor,
    mouse_cursor_needs_check: bool,

    system: SystemProperties,

    page_url: Option<String>,

    /// The current instance ID. Used to generate default `instanceN` names.
    instance_counter: i32,

    /// Time remaining until the next timer will fire.
    time_til_next_timer: Option<f64>,

    /// SXDffle 0.261188：上一次 `update_timers` 时的活跃 AS3 Timer 数。
    ///
    /// `Timers` 在 `GcRootData` 里，日志路径不能安全地 `enter_arena`
    /// （借不到会 panic），所以在 tick 里顺手存一份。
    timer_count: usize,

    /// The instant at which the SWF was launched.
    start_time: Instant,

    /// The maximum amount of time that can be called before a `Error::ExecutionTimeout`
    /// is raised. This defaults to 15 seconds but can be changed.
    max_execution_duration: Duration,

    /// Self-reference to ourselves.
    ///
    /// This is a weak reference that is upgraded and handed out in various
    /// contexts to other parts of the player. It can be used to ensure the
    /// player lives across `await` calls in async code.
    self_reference: Weak<Mutex<Self>>,

    /// The current frame of the main timeline, if available.
    /// The first frame is frame 1.
    current_frame: Option<u16>,

    /// How Ruffle should load movies.
    load_behavior: LoadBehavior,

    /// The root SWF URL provided to ActionScript. If None,
    /// the actual loaded url will be used
    spoofed_url: Option<String>,

    /// Any compatibility rules to apply for this movie.
    compatibility_rules: CompatibilityRules,

    /// Sends notifications back from the core player to the frontend.
    notification_sender: Option<Sender<PlayerNotification>>,

    /// Debug UI windows
    #[cfg(feature = "egui")]
    debug_ui: Rc<RefCell<crate::debug_ui::DebugUi>>,
}

impl Player {
    // This method will panic if called inside an `enter_arena_mut` call.
    fn enter_arena<F, T>(&self, f: F) -> T
    where
        F: for<'gc> FnOnce(&'gc Mutation<'gc>, &'gc GcRootData<'gc>, &'gc Self) -> T,
    {
        let borrow = self.gc_arena.try_borrow().ok();
        let result = borrow.and_then(|arena| {
            arena.mutate(|mc, root| {
                let root = root.data.try_borrow().ok()?;

                // SAFETY: The 'gc lifetime is generative, and can be soundly conflated with
                // the lifetime of shorter borrows, as `&'gc T`s aren't `Collect` and cannot
                // outlive the closure.
                Some(unsafe {
                    let root = &*(root.deref() as *const _);
                    let this = &*(self as *const _);
                    f(mc, root, this)
                })
            })
        });
        result.expect("arena already mutably borrowed")
    }

    // This method will panic if called inside another `enter_arena_mut` call.
    fn enter_arena_mut<F, T>(&mut self, f: F) -> T
    where
        F: for<'gc> FnOnce(&'gc Mutation<'gc>, &'gc mut GcRootData<'gc>, &'gc mut Self) -> T,
    {
        // To allow passing a `&mut Self` to the user-provided function, we avoid borrowing directly from self.
        let arena = Rc::clone(&self.gc_arena);

        // Do not borrow the arena mutably, to keep it accessible while inside a panic handler.
        let borrow = arena.try_borrow().ok();

        let result = borrow.and_then(|arena| {
            arena.mutate(|mc, root| {
                let mut root = root.data.try_borrow_mut(mc).ok()?;

                // SAFETY: The 'gc lifetime is generative, and can be soundly conflated with
                // the lifetime of shorter borrows, as `&'gc T`s aren't `Collect` and cannot
                // outlive the closure.
                Some(unsafe {
                    let root = &mut *(root.deref_mut() as *mut _);
                    let this = &mut *(self as *mut _);
                    f(mc, root, this)
                })
            })
        });
        result.expect("arena already borrowed")
    }

    /// Fetch the root movie.
    ///
    /// This should not be called if a root movie fetch has already been kicked
    /// off.
    ///
    /// `parameters` are *extra* parameters to set on the LoaderInfo -
    /// parameters from `movie_url` query parameters will be automatically added.
    pub fn fetch_root_movie(
        &mut self,
        movie_url: String,
        parameters: Vec<(String, String)>,
        on_metadata: Box<dyn FnOnce(&swf::HeaderExt)>,
    ) {
        self.mutate_with_update_context(|context| {
            let future = crate::loader::load_root_movie(
                context,
                Request::get(movie_url),
                parameters,
                on_metadata,
            );
            context.navigator.spawn_future(future);
        });
    }

    /// Get rough estimate of the max # of times we can update the frame.
    ///
    /// In some cases, we might want to update several times in a row.
    /// For example, if the game runs at 60FPS, but the host runs at 30FPS
    /// Or if for some reason the we miss a couple of frames.
    /// However, if the code is simply slow, this is the opposite of what we want;
    /// If run_frame() consistently takes say 100ms, we don't want `tick` to try to "catch up",
    /// as this will only make it worse.
    ///
    /// This rough heuristic manages this job; for example if average run_frame()
    /// takes more than 1/3 of frame_time, we shouldn't run it more than twice in a row.
    /// This logic is far from perfect, as it doesn't take into account
    /// that things like rendering also take time. But for now it's good enough.
    fn max_frames_per_tick(&self) -> u32 {
        const MAX_FRAMES_PER_TICK: u32 = 5;

        if self.recent_run_frame_timings.is_empty() {
            5
        } else {
            let frame_time = self.frame_time(1000.0);
            let average_run_frame_time = self.recent_run_frame_timings.iter().sum::<f64>()
                / self.recent_run_frame_timings.len() as f64;
            ((frame_time / average_run_frame_time) as u32).clamp(1, MAX_FRAMES_PER_TICK)
        }
    }

    fn add_frame_timing(&mut self, elapsed: f64) {
        self.recent_run_frame_timings.push_back(elapsed);
        if self.recent_run_frame_timings.len() >= 10 {
            self.recent_run_frame_timings.pop_front();
        }
    }

    fn frame_time(&self, time_unit: f64) -> f64 {
        let frame_rate = self.frame_rate;
        if frame_rate == 0.0 || frame_rate.is_nan() {
            0.0
        } else {
            time_unit / frame_rate
        }
    }

    /// Returns the duration of a single frame.
    fn frame_duration(&self) -> FloatDuration {
        FloatDuration::from_millis(self.frame_time(1000.0))
    }

    pub fn tick(&mut self, dt: FloatDuration) {
        if !self.is_playing() {
            return;
        }

        // SXDffle 0.261191：把本帧的 frame_rate 存成快照（×100），供日志无锁读取。
        FRAME_RATE_X100.store((self.frame_rate * 100.0) as usize, AtomicOrdering::Relaxed);

        self.frame_accumulator += dt;
        let frame_duration = self.frame_duration();

        let max_frames_per_tick = self.max_frames_per_tick();
        let mut frame = 0;

        while frame < max_frames_per_tick && self.frame_accumulator >= frame_duration {
            let timer = Instant::now();
            RUN_FRAME_COUNT.fetch_add(1, AtomicOrdering::Relaxed);
            {
                // 0.261220：把 run_frame 的**引擎侧**分配单独记账。
                // `run_all_phases_avm2` 内部有更细的标签，会覆盖这一段。
                let _sxd_tag = crate::alloc_tag::Guard::new(crate::alloc_tag::TAG_ENGINE_FRAME);
                self.run_frame();
            }
            let elapsed = timer.elapsed().as_millis() as f64;

            self.add_frame_timing(elapsed);

            self.frame_accumulator -= frame_duration;
            frame += 1;
            // The script probably tried implementing an FPS limiter with a busy loop.
            // We fooled the busy loop by pretending that more time has passed that actually did.
            // Then we need to actually pass this time, by decreasing frame_accumulator
            // to delay the future frame.
            if self.time_offset > 0 {
                self.frame_accumulator -= FloatDuration::from_millis(self.time_offset as f64);
            }

            // If we are stepping a single frame, immediately suspend ourselves.
            if self.run_state == RunState::Stepping {
                self.set_run_state(RunState::Suspended);
                break;
            }
        }

        // Now that we're done running code,
        // we can stop pretending that more time passed than actually did.
        // Note: update_timers(dt) doesn't need to see this either.
        // Timers will run at correct times and see correct time.
        // Also note that in Flash, a blocking busy loop would delay setTimeout
        // and cancel some setInterval callbacks, but here busy loops don't block
        // so timer callbacks won't get cancelled/delayed.
        self.time_offset = 0;

        // Sanity: If we had too many frames to tick, just reset the accumulator
        // to prevent running at turbo speed.
        if self.frame_accumulator >= frame_duration {
            self.frame_accumulator = FloatDuration::ZERO;
        }

        // Adjust playback speed for next frame to stay in sync with timeline audio tracks ("stream" sounds).
        let cur_frame_offset = self.frame_accumulator.as_millis();
        // SXDffle 0.261188：update 五段计时（见 `UPDATE_PHASE_US`）。
        let t = Instant::now();
        let audio_skew = self.mutate_with_update_context(|context| {
            context
                .audio_manager
                .audio_skew_time(context.audio, cur_frame_offset)
        });
        self.frame_accumulator += FloatDuration::from_secs(audio_skew);
        UPDATE_PHASE_US[0].fetch_add(t.elapsed().as_micros() as usize, AtomicOrdering::Relaxed);

        let t = Instant::now();
        {
            // 0.261219：这两段单独记账 —— 它们过去都算在「宿主Tick」那 318MB 里。
            let _sxd_tag = crate::alloc_tag::Guard::new(crate::alloc_tag::TAG_HOST_NET);
            self.update_sockets();
            self.update_net_connections();
        }
        UPDATE_PHASE_US[1].fetch_add(t.elapsed().as_micros() as usize, AtomicOrdering::Relaxed);

        let t = Instant::now();
        self.update_timers(dt);
        UPDATE_PHASE_US[3].fetch_add(t.elapsed().as_micros() as usize, AtomicOrdering::Relaxed);

        let t = Instant::now();
        // SXDffle 0.261193：**没有活跃流就不进 arena**。
        //
        // 实测 0 个流时这一段仍要 1.5ms/轮（4 轮 6ms/帧），而 `StreamManager::tick`
        // 对空列表什么都不做 —— 那 1.5ms 全是 `Player::update` 自己的开销：
        // 两次进出 arena + `update_mouse_state` + `collect_debt`。
        // SXDffle 0.261195：**撤销 193 的「0 流跳过」**。
        //
        // 193 想在 0 个流时省掉这次 `update`（6ms），实测确实省下了，
        // 但代价是**每轮少跑一次 `run_actions`** —— 排队中的 PlaceObject/RemoveObject
        // 处理不及时，对象开始堆积：同样 13 分钟的会话，GC 对象从 174 万涨到 180 万，
        // 帧阶段从 17ms 涨到 22ms，整体反而更慢。
        //
        // 真正该省的是 `update` 内部的 `run_mouse_pick`（194 已在 `skip_pick`
        // 里解决），而不是整个 `update`。
        {
            // 0.261219：`update`（含 StreamManager）单独记账。
            let _sxd_tag = crate::alloc_tag::Guard::new(crate::alloc_tag::TAG_HOST_UPD);
            self.update(|context| {
                StreamManager::tick(context, dt);
            });
        }
        UPDATE_PHASE_US[4].fetch_add(t.elapsed().as_micros() as usize, AtomicOrdering::Relaxed);

        let t = Instant::now();
        self.audio.tick();
        UPDATE_PHASE_US[5].fetch_add(t.elapsed().as_micros() as usize, AtomicOrdering::Relaxed);
    }

    pub fn time_til_next_timer(&self) -> Option<f64> {
        self.time_til_next_timer
    }

    /// SXDffle 0.261188：**(活跃 Timer 数, 距下一次触发的毫秒数)**。
    ///
    /// `time_til_next_frame()` 取的是 `min(frame_duration − acc, time_til_next_timer)`。
    /// 主 SWF 是 24fps（41.7ms），187 实测每轮只请求 ~2.9ms —— 说明是 Timer 在压，
    /// 即**游戏自己挂了高频定时器**。这个数告诉我们是几个、多快。
    pub fn timer_stats(&self) -> (usize, Option<f64>) {
        (self.timer_count, self.time_til_next_timer)
    }

    /// Returns the approximate duration of time until the next frame is due to run.
    /// This is only an approximation to be used for sleep durations.
    pub fn time_til_next_frame(&self) -> Duration {
        let frame_duration = self.frame_duration();
        let mut time_til_next = if self.frame_accumulator.as_millis() <= 0.0 {
            frame_duration
        } else if self.frame_accumulator >= frame_duration {
            FloatDuration::ZERO
        } else {
            frame_duration - self.frame_accumulator
        };

        if let Some(time_til_next_timer) = self.time_til_next_timer {
            time_til_next = time_til_next.min(FloatDuration::from_millis(time_til_next_timer));
        }

        time_til_next.max(FloatDuration::ZERO).to_std()
    }

    pub fn is_playing(&self) -> bool {
        match self.run_state {
            RunState::Playing | RunState::Stepping => true,
            RunState::Suspended => false,
        }
    }

    pub fn mouse_in_stage(&self) -> bool {
        self.mouse_in_stage
    }

    pub fn set_mouse_in_stage(&mut self, is_in: bool) {
        self.mouse_in_stage = is_in;
    }

    pub fn mouse_cursor(&self) -> MouseCursor {
        self.mouse_cursor
    }

    /// Returns the master volume of the player. 1.0 is 100% volume.
    ///
    /// The volume is linear and not adapted for logarithmic hearing.
    pub fn volume(&self) -> f32 {
        self.audio.volume()
    }

    /// Sets the master volume of the player. 1.0 is 100% volume.
    ///
    /// The volume should be linear and not adapted for logarithmic hearing.
    pub fn set_volume(&mut self, volume: f32) {
        self.audio.set_volume(volume)
    }

    pub fn prepare_context_menu(&mut self) -> Vec<ContextMenuItem> {
        self.mutate_with_update_context(|context| {
            if !context.stage.show_menu() {
                return vec![];
            }

            let display_obj = Player::get_context_menu_display_object(context);

            let menu = if let Some(obj) = display_obj.and_then(|obj| obj.object1()) {
                let mut activation =
                    Activation::from_stub(context, ActivationIdentifier::root("[ContextMenu]"));
                let menu_object = if let Ok(Value::Object(menu)) =
                    obj.get(istr!("menu"), &mut activation)
                {
                    if let Ok(Value::Object(on_select)) =
                        menu.get(istr!("onSelect"), &mut activation)
                    {
                        Self::run_context_menu_custom_callback(menu, on_select, activation.context);
                    }
                    Some(menu)
                } else {
                    None
                };

                crate::avm1::make_context_menu_state(menu_object, display_obj, &mut activation)
            } else if let Some(hit_obj) = display_obj.and_then(|obj| obj.object2()) {
                let mut activation = Avm2Activation::from_nothing(context);

                let menu_object = display_obj
                    .expect("Root is confirmed to exist here")
                    .as_interactive()
                    .map(|iobj| iobj.context_menu())
                    .and_then(|v| v.as_object());

                if let Some(menu_object) = menu_object {
                    // TODO: contextMenuOwner and mouseTarget might not be the same
                    let context_menu_event_cls = activation.avm2().classes().contextmenuevent;
                    let menu_select_string = istr!("menuSelect");
                    let menu_evt = Avm2EventObject::from_class_and_args(
                        &mut activation,
                        context_menu_event_cls,
                        &[
                            menu_select_string.into(),
                            false.into(),
                            false.into(),
                            hit_obj.into(),
                            hit_obj.into(),
                        ],
                    );

                    Avm2::dispatch_event(activation.context, menu_evt, menu_object);
                }

                crate::avm2::make_context_menu_state(menu_object, display_obj, &mut activation)
            } else {
                // no AVM1 or AVM2 object - so just prepare the builtin items
                let mut menu = ContextMenuState::new();
                let builtin_items = BuiltInItemFlags::for_stage(context.stage);
                menu.build_builtin_items(builtin_items, context);
                menu
            };

            let ret = menu.info().clone();
            *context.current_context_menu = Some(menu);
            ret
        })
    }

    pub fn clear_custom_menu_items(&mut self) {
        self.enter_arena_mut(|_, gc_root, _| {
            gc_root.current_context_menu = None;
        });
    }

    pub fn run_context_menu_callback(&mut self, index: usize) {
        self.mutate_with_update_context(|context| {
            let menu = &context.current_context_menu;
            if let Some(menu) = menu {
                match menu.callback(index) {
                    ContextMenuCallback::Avm1 { item, callback } => {
                        Self::run_context_menu_custom_callback(*item, *callback, context)
                    }
                    ContextMenuCallback::Play => Self::toggle_play_root_movie(context),
                    ContextMenuCallback::Forward => Self::forward_root_movie(context),
                    ContextMenuCallback::Back => Self::back_root_movie(context),
                    ContextMenuCallback::Rewind => Self::rewind_root_movie(context),
                    ContextMenuCallback::Avm2 { item } => {
                        if let Some(display_obj) = menu.get_display_object() {
                            let menu_item = *item;
                            let mut activation = Avm2Activation::from_nothing(context);

                            let menu_obj = display_obj
                                .as_interactive()
                                .map(|iobj| iobj.context_menu())
                                .and_then(|v| v.as_object());

                            if menu_obj.is_some() {
                                // TODO: contextMenuOwner and mouseTarget might not be the same (see above comment)
                                let context_menu_event_cls =
                                    activation.avm2().classes().contextmenuevent;
                                let menu_item_select_string = istr!("menuItemSelect");
                                let menu_evt = Avm2EventObject::from_class_and_args(
                                    &mut activation,
                                    context_menu_event_cls,
                                    &[
                                        menu_item_select_string.into(),
                                        false.into(),
                                        false.into(),
                                        display_obj.object2_or_null(),
                                        display_obj.object2_or_null(),
                                    ],
                                );

                                Avm2::dispatch_event(context, menu_evt, menu_item);
                            }
                        }
                    }
                    ContextMenuCallback::QualityLow => {
                        context.stage.set_quality(context, StageQuality::Low)
                    }
                    ContextMenuCallback::QualityMedium => {
                        context.stage.set_quality(context, StageQuality::Medium)
                    }
                    ContextMenuCallback::QualityHigh => {
                        context.stage.set_quality(context, StageQuality::High)
                    }
                    ContextMenuCallback::TextControl { code, text } => {
                        text.text_control_input(*code, context)
                    }
                    _ => {}
                }
                Self::run_actions(context);
            }
        });
    }

    fn run_context_menu_custom_callback<'gc>(
        item: Object<'gc>,
        callback: Object<'gc>,
        context: &mut UpdateContext<'gc>,
    ) {
        if let Some(menu_state) = context.current_context_menu
            && let Some(display_object) = menu_state.get_display_object()
        {
            let mut activation = Activation::from_nothing(
                context,
                ActivationIdentifier::root("[Context Menu Callback]"),
                display_object,
            );

            let params = [display_object.object1_or_undef(), Value::Object(item)];

            let _ = callback.call(
                "[Context Menu Callback]",
                &mut activation,
                Value::Undefined,
                &params,
            );
        }
    }

    ///Returns the first display object that the mouse is hovering over that has a custom context menu. Returns root if none is found.
    fn get_context_menu_display_object<'gc>(
        context: &mut UpdateContext<'gc>,
    ) -> Option<DisplayObject<'gc>> {
        let mut picked_obj =
            run_mouse_pick(context, false).map(|picked_obj| picked_obj.as_displayobject());

        while let Some(display_obj) = picked_obj {
            if let Some(obj) = display_obj.object1() {
                let mut activation =
                    Activation::from_stub(context, ActivationIdentifier::root("[ContextMenu]"));

                if let Ok(Value::Object(_)) = obj.get(istr!("menu"), &mut activation) {
                    return Some(display_obj);
                }
            }

            picked_obj = display_obj.parent();
        }

        context.stage.root_clip()
    }

    pub fn is_fullscreen(&mut self) -> bool {
        self.mutate_with_update_context(|context| {
            context.stage.display_state() != StageDisplayState::Normal
        })
    }

    pub fn set_fullscreen(&mut self, is_fullscreen: bool) {
        self.mutate_with_update_context(|context| {
            let display_state = if is_fullscreen {
                StageDisplayState::FullScreen
            } else {
                StageDisplayState::Normal
            };
            context.stage.set_display_state(context, display_state);
        });
    }

    fn toggle_play_root_movie(context: &mut UpdateContext<'_>) {
        if let Some(mc) = context
            .stage
            .root_clip()
            .and_then(|root| root.as_movie_clip())
        {
            if mc.playing() {
                mc.stop(context);
            } else {
                mc.play();
            }
        }
    }
    fn rewind_root_movie(context: &mut UpdateContext<'_>) {
        if let Some(mc) = context
            .stage
            .root_clip()
            .and_then(|root| root.as_movie_clip())
        {
            let goto_info = GotoInfo {
                frame: 1,
                stop_or_play: StopOrPlay::Stop,
            };

            mc.goto_frame(context, goto_info);
        }
    }
    fn forward_root_movie(context: &mut UpdateContext<'_>) {
        if let Some(mc) = context
            .stage
            .root_clip()
            .and_then(|root| root.as_movie_clip())
        {
            mc.next_frame(context);
        }
    }
    fn back_root_movie(context: &mut UpdateContext<'_>) {
        if let Some(mc) = context
            .stage
            .root_clip()
            .and_then(|root| root.as_movie_clip())
        {
            mc.prev_frame(context);
        }
    }

    fn set_run_state(&mut self, state: RunState) {
        let play_audio = match state {
            RunState::Playing => true,
            RunState::Suspended => false,
            // Do not run audio when stepping frame-by-frame,
            // to avoid unpleasant short bursts of sound.
            RunState::Stepping => false,
        };

        if play_audio {
            // Allow auto-play after user gesture for web backends.
            self.audio.play();
        } else {
            self.audio.pause();
        }

        self.run_state = state;
    }

    pub fn set_is_playing(&mut self, v: bool) {
        self.set_run_state(if v {
            RunState::Playing
        } else {
            RunState::Suspended
        });
    }

    pub fn suspend_after_next_frame(&mut self) {
        self.set_run_state(RunState::Stepping);
    }

    pub fn needs_render(&self) -> bool {
        self.needs_render
    }

    pub fn background_color(&mut self) -> Option<Color> {
        self.mutate_with_update_context(|context| context.stage.background_color())
    }

    pub fn set_background_color(&mut self, color: Option<Color>) {
        self.mutate_with_update_context(|context| context.stage.set_background_color(color))
    }

    pub fn letterbox(&mut self) -> Letterbox {
        self.mutate_with_update_context(|context| context.stage.letterbox())
    }

    pub fn set_letterbox(&mut self, letterbox: Letterbox) {
        self.mutate_with_update_context(|context| context.stage.set_letterbox(letterbox))
    }

    /// 0.261482：当前 **舞台** 尺寸（游戏可用 stage.stageWidth/Height 改它，
    /// 通常比 SWF 的 movie 尺寸高，用来放底部功能栏）。
    pub fn stage_size(&mut self) -> (u32, u32) {
        self.mutate_with_update_context(|context| context.stage.stage_size())
    }

    pub fn movie_width(&mut self) -> u32 {
        self.mutate_with_update_context(|context| context.stage.movie_size().0)
    }

    pub fn movie_height(&mut self) -> u32 {
        self.mutate_with_update_context(|context| context.stage.movie_size().1)
    }

    pub fn viewport_dimensions(&mut self) -> ViewportDimensions {
        self.mutate_with_update_context(|context| context.renderer.viewport_dimensions())
    }

    pub fn set_viewport_dimensions(&mut self, dimensions: ViewportDimensions) {
        self.mutate_with_update_context(|context| {
            context.renderer.set_viewport_dimensions(dimensions);
            context.stage.build_matrices(context);
        });

        // Flash Player renders right away when the viewport is resized,
        // without waiting for the next frame.
        self.needs_render = true;
    }

    pub fn set_show_menu(&mut self, show_menu: bool) {
        self.mutate_with_update_context(|context| {
            let stage = context.stage;
            stage.set_show_menu(show_menu);
        })
    }

    /// Set whether the Stage's display state can be changed.
    pub fn set_allow_fullscreen(&mut self, allow_fullscreen: bool) {
        self.mutate_with_update_context(|context| {
            let stage = context.stage;
            stage.set_allow_fullscreen(allow_fullscreen);
        })
    }

    pub fn quality(&mut self) -> StageQuality {
        self.mutate_with_update_context(|context| context.stage.quality())
    }

    pub fn set_quality(&mut self, quality: StageQuality) {
        self.mutate_with_update_context(|context| {
            context.stage.set_quality(context, quality);
        })
    }

    pub fn set_window_mode(&mut self, window_mode: &str) {
        self.mutate_with_update_context(|context| {
            let stage = context.stage;
            if let Ok(window_mode) = WindowMode::from_str(window_mode) {
                stage.set_window_mode(window_mode);
            }
        })
    }

    pub fn scale_mode(&mut self) -> StageScaleMode {
        self.mutate_with_update_context(|context| context.stage.scale_mode())
    }

    pub fn set_scale_mode(&mut self, scale_mode: StageScaleMode) {
        self.mutate_with_update_context(|context| {
            context.stage.set_scale_mode(context, scale_mode, false);
        })
    }

    pub fn forced_scale_mode(&mut self) -> bool {
        self.mutate_with_update_context(|context| context.stage.forced_scale_mode())
    }

    pub fn set_forced_scale_mode(&mut self, force: bool) {
        self.mutate_with_update_context(|context| {
            context.stage.set_forced_scale_mode(force);
        })
    }

    /// Handle an event sent into the player from the external windowing system
    /// or an HTML element.
    pub fn handle_event(&mut self, event: PlayerEvent) -> bool {
        match event {
            PlayerEvent::FocusGained | PlayerEvent::FocusLost => self.handle_focus_event(event),
            PlayerEvent::KeyDown { .. }
            | PlayerEvent::KeyUp { .. }
            | PlayerEvent::MouseMove { .. }
            | PlayerEvent::MouseUp { .. }
            | PlayerEvent::MouseDown { .. }
            | PlayerEvent::MouseLeave
            | PlayerEvent::MouseWheel { .. }
            | PlayerEvent::GamepadButtonDown { .. }
            | PlayerEvent::GamepadButtonUp { .. }
            | PlayerEvent::Ime { .. }
            | PlayerEvent::TextInput { .. }
            | PlayerEvent::TextControl { .. } => self.handle_input_event(event),
        }
    }

    fn handle_focus_event(&mut self, event: PlayerEvent) -> bool {
        if let PlayerEvent::FocusLost = event {
            self.mutate_with_update_context(|context| {
                let focus_tracker = context.focus_tracker;
                focus_tracker.reset_focus(context);
            });
        }

        true
    }

    /// Input event handling is a complicated affair, involving several different
    /// concerns that need to resolve with specific priority.
    ///
    /// 0. Transform gamepad button events into key events.
    /// 1. (In `avm_debug` builds)
    ///    If Ctrl-Alt-V is pressed, dump all AVM1 variables in the player.
    ///    If Ctrl-Alt-D is pressed, toggle debug output for AVM1 and AVM2.
    ///    If Ctrl-Alt-F is pressed, dump the display object tree.
    /// 2. If the incoming event is text input or key input that could be
    ///    related to text input (e.g. pressing a letter key), we dispatch a
    ///    key press event onto the stage.
    /// 3. If the event from step 3 was not handled, we check if an `EditText`
    ///    object is in focus and dispatch a text-control event to said object.
    /// 4. If the incoming event is text input, and neither step 3 nor step 4
    ///    resulted in an event being handled, we dispatch a text input event
    ///    to the currently focused `EditText` (if present).
    /// 5. Regardless of all prior event handling, we dispatch the event
    ///    through the stage normally.
    /// 6. Then, we dispatch the event through AVM1 global listener objects.
    /// 7. The AVM1 action queue is drained.
    /// 8. Mouse state is updated. This triggers button rollovers, which are a
    ///    second wave of event processing.
    fn handle_input_event(&mut self, event: PlayerEvent) -> bool {
        let mut player_event_handled = false;
        let prev_mouse_buttons = self.input.get_mouse_down_buttons();
        let Some(event) = self.input.process_event(event) else {
            return false;
        };

        let changed_mouse_buttons = self
            .input
            .get_mouse_down_buttons()
            .symmetric_difference(prev_mouse_buttons);

        if cfg!(feature = "avm_debug") {
            match event {
                InputEvent::KeyDown {
                    key_code: KeyCode::V,
                    ..
                } if self.input.is_key_down(KeyCode::CONTROL)
                    && self.input.is_key_down(KeyCode::ALT) =>
                {
                    self.mutate_with_update_context(|context| {
                        let mut dumper = VariableDumper::new("  ");

                        let mut activation = Activation::from_stub(
                            context,
                            ActivationIdentifier::root("[Variable Dumper]"),
                        );

                        dumper.print_variables(
                            "Global Variables:",
                            "_global",
                            activation.global_object(),
                            &mut activation,
                        );

                        for display_object in activation.context.stage.iter_render_list() {
                            let level = display_object.depth();
                            if let Some(object) = display_object.object1() {
                                dumper.print_variables(
                                    &format!("Level #{level}:"),
                                    &format!("_level{level}"),
                                    object,
                                    &mut activation,
                                );
                            }
                        }
                        tracing::info!("Variable dump:\n{}", dumper.output());
                    });
                }
                InputEvent::KeyDown {
                    key_code: KeyCode::D,
                    ..
                } if self.input.is_key_down(KeyCode::CONTROL)
                    && self.input.is_key_down(KeyCode::ALT) =>
                {
                    self.mutate_with_update_context(|context| {
                        if context.avm1.show_debug_output() {
                            tracing::info!(
                                "AVM Debugging turned off! Press CTRL+ALT+D to turn on again."
                            );
                            context.avm1.set_show_debug_output(false);
                            context.avm2.set_show_debug_output(false);
                        } else {
                            tracing::info!(
                                "AVM Debugging turned on! Press CTRL+ALT+D to turn off."
                            );
                            context.avm1.set_show_debug_output(true);
                            context.avm2.set_show_debug_output(true);
                        }
                    });
                }
                InputEvent::KeyDown {
                    key_code: KeyCode::F,
                    ..
                } if self.input.is_key_down(KeyCode::CONTROL)
                    && self.input.is_key_down(KeyCode::ALT) =>
                {
                    self.mutate_with_update_context(|context| {
                        context.stage.display_render_tree(0);
                    });
                }
                _ => {}
            }
        }

        self.mutate_with_update_context(|context| {
            let button_event = ButtonKeyCode::from_input_event(&event)
                .map(|key_code| ClipEvent::KeyPress { key_code });

            if let InputEvent::KeyDown {
                key_code,
                key_char,
                key_location,
            }
            | InputEvent::KeyUp {
                key_code,
                key_char,
                key_location,
            } = &event
            {
                let ctrl_key = context.input.is_key_down(KeyCode::CONTROL);
                let alt_key = context.input.is_key_down(KeyCode::ALT);
                let shift_key = context.input.is_key_down(KeyCode::SHIFT);

                let mut activation = Avm2Activation::from_nothing(context);

                let event_name = match event {
                    InputEvent::KeyDown { .. } => istr!("keyDown"),
                    InputEvent::KeyUp { .. } => istr!("keyUp"),
                    _ => unreachable!(),
                };

                let keyboardevent_class = activation.avm2().classes().keyboardevent;

                // ctrlKey and controlKey can be different from each other on Mac.
                // commandKey should be supported.
                let keyboard_event = Avm2EventObject::from_class_and_args(
                    &mut activation,
                    keyboardevent_class,
                    &[
                        event_name.into(),                       /* type */
                        true.into(),                             /* bubbles */
                        false.into(),                            /* cancelable */
                        key_char.map_or(0, |c| c as u32).into(), /* charCode */
                        key_code.value().into(),                 /* keyCode */
                        (*key_location as u32).into(),           /* keyLocation */
                        ctrl_key.into(),                         /* ctrlKey */
                        alt_key.into(),                          /* altKey */
                        shift_key.into(),                        /* shiftKey */
                        ctrl_key.into(),                         /* controlKey */
                    ],
                );

                let target_object = activation
                    .context
                    .focus_tracker
                    .get()
                    .map(|o| o.as_displayobject())
                    .unwrap_or_else(|| activation.context.stage.into());

                if target_object.movie().is_action_script_3() {
                    let target = target_object
                        .object2()
                        .expect("DisplayObject was not constructed!");

                    Avm2::dispatch_event(activation.context, keyboard_event, target.into());
                }
            }

            // Propagate clip events.
            let (clip_event, listener) = match &event {
                InputEvent::KeyDown { .. } => (
                    Some(ClipEvent::KeyDown),
                    Some((istr!(context, "Key"), istr!(context, "onKeyDown"), vec![])),
                ),
                InputEvent::KeyUp { .. } => (
                    Some(ClipEvent::KeyUp),
                    Some((istr!(context, "Key"), istr!(context, "onKeyUp"), vec![])),
                ),
                InputEvent::MouseMove { .. } => (
                    Some(ClipEvent::MouseMove),
                    Some((
                        istr!(context, "Mouse"),
                        istr!(context, "onMouseMove"),
                        vec![],
                    )),
                ),
                InputEvent::MouseUp {
                    button: MouseButton::Left,
                    ..
                } => (
                    Some(ClipEvent::MouseUp),
                    Some((istr!(context, "Mouse"), istr!(context, "onMouseUp"), vec![])),
                ),
                InputEvent::MouseDown {
                    button: MouseButton::Left,
                    ..
                } => (
                    Some(ClipEvent::MouseDown),
                    Some((
                        istr!(context, "Mouse"),
                        istr!(context, "onMouseDown"),
                        vec![],
                    )),
                ),
                InputEvent::MouseWheel { delta } => {
                    let delta = Value::from(delta.lines());
                    (
                        None,
                        Some((
                            istr!(context, "Mouse"),
                            istr!(context, "onMouseWheel"),
                            vec![delta],
                        )),
                    )
                }
                InputEvent::MouseUp {
                    button: MouseButton::Right,
                    ..
                } => (Some(ClipEvent::RightMouseUp), None),
                InputEvent::MouseDown {
                    button: MouseButton::Right,
                    ..
                } => (Some(ClipEvent::RightMouseDown), None),
                InputEvent::MouseUp {
                    button: MouseButton::Middle,
                    ..
                } => (Some(ClipEvent::MiddleMouseUp), None),
                InputEvent::MouseDown {
                    button: MouseButton::Middle,
                    ..
                } => (Some(ClipEvent::MiddleMouseDown), None),
                _ => (None, None),
            };

            // Fire clip event on all clips.
            if let Some(clip_event) = clip_event
                && context.stage.handle_clip_event(context, clip_event) == ClipEventResult::Handled
            {
                player_event_handled = true;
            }

            // Fire event listener on appropriate object
            if let Some((listener_type, event_name, args)) = listener
                && let Some(root_clip) = context.stage.root_clip()
            {
                context.action_queue.queue_action(
                    root_clip,
                    ActionType::NotifyListeners {
                        listener: listener_type,
                        method: event_name,
                        args,
                    },
                    false,
                );
            }

            // Propagate button events.
            // It has to be done after propagating the clip event,
            // so that KeyPress is always fired after KeyDown.
            let key_press_handled = if let Some(button_event) = button_event {
                context.stage.handle_clip_event(context, button_event) == ClipEventResult::Handled
            } else {
                false
            };

            if key_press_handled {
                player_event_handled = true;
            }

            // KeyPress events take precedence over text input.
            if !key_press_handled && let Some(text) = context.focus_tracker.get_as_edit_text() {
                if let InputEvent::TextInput { codepoint } = &event {
                    text.text_input((*codepoint).to_string(), context);
                }
                if let InputEvent::TextControl { code } = &event {
                    text.text_control_input(*code, context);
                }
                if let InputEvent::Ime(ime) = &event {
                    text.ime(ime.clone(), context);
                }
            }

            // KeyPress events also take precedence over tabbing.
            if !key_press_handled
                && let InputEvent::KeyDown {
                    key_code: KeyCode::TAB,
                    ..
                } = &event
            {
                let reversed = context.input.is_key_down(KeyCode::SHIFT);
                let tracker = context.focus_tracker;
                tracker.cycle(context, reversed);
            }

            // KeyPress events also take precedence over keyboard navigation.
            // Note that keyboard navigation works only when the highlight is visible.
            if !key_press_handled
                && context.focus_tracker.highlight().is_visible()
                && let Some(focus) = context.focus_tracker.get()
            {
                if matches!(
                    &event,
                    InputEvent::KeyDown {
                        key_code: KeyCode::ENTER,
                        ..
                    } | InputEvent::TextInput { codepoint: ' ' }
                ) {
                    // The button/clip is pressed and then immediately released.
                    // We do not have to wait for KeyUp.
                    focus.handle_clip_event(context, ClipEvent::Press { index: 0 });
                    focus.handle_clip_event(context, ClipEvent::Release { index: 0 });
                }

                if let InputEvent::KeyDown { key_code, .. } = &event
                    && let Some(direction) = NavigationDirection::from_key_code(*key_code)
                {
                    let tracker = context.focus_tracker;
                    tracker.navigate(context, direction);
                }
            }

            Self::run_actions(context);
        });

        // Update mouse state.
        if let InputEvent::MouseMove { x, y }
        | InputEvent::MouseDown { x, y, .. }
        | InputEvent::MouseUp { x, y, .. } = event
        {
            let inverse_view_matrix =
                self.mutate_with_update_context(|context| context.stage.inverse_view_matrix());
            let prev_mouse_position = self.mouse_position;
            self.mouse_position = inverse_view_matrix * Point::from_pixels(x, y);

            // Update the dragged object here to keep it constantly in sync with the mouse position.
            self.mutate_with_update_context(|context| {
                Self::update_drag(context);
            });

            let is_mouse_moved = prev_mouse_position != self.mouse_position;

            // This fires button rollover/press events, which should run after the above mouseMove events.
            if self.update_mouse_state(
                changed_mouse_buttons,
                is_mouse_moved,
                &mut player_event_handled,
            ) {
                self.needs_render = true;
            }
        }

        if let InputEvent::MouseWheel { delta } = &event {
            self.mutate_with_update_context(|context| {
                let target = if let Some(over_object) = context.mouse_data.hovered {
                    if over_object.as_displayobject().movie().is_action_script_3()
                        || !over_object.as_displayobject().avm1_removed()
                    {
                        Some(over_object)
                    } else {
                        None
                    }
                } else {
                    Some(context.stage.into())
                };
                if let Some(target) = target {
                    let event = ClipEvent::MouseWheel { delta: *delta };
                    if target.event_dispatch_to_avm2(context, event) == ClipEventResult::Handled {
                        player_event_handled = true;
                    }
                    if target.handle_clip_event(context, event) == ClipEventResult::Handled {
                        player_event_handled = true;
                    }
                }
            });
        }

        if let InputEvent::MouseLeave = event
            && self.update_mouse_state(changed_mouse_buttons, true, &mut player_event_handled)
        {
            self.needs_render = true;
        }

        self.mutate_with_update_context(|context| {
            if Self::should_reset_highlight(context, event) {
                context.focus_tracker.reset_highlight();
            }
        });

        player_event_handled
    }

    fn should_reset_highlight(context: &mut UpdateContext<'_>, event: InputEvent) -> bool {
        if matches!(
            event,
            InputEvent::MouseDown {
                button: MouseButton::Left,
                ..
            }
        ) {
            // Left mouse button down always resets the highlight.
            return true;
        }

        if context.root_swf.version() < 9
            && matches!(
                event,
                InputEvent::MouseDown {
                    button: MouseButton::Left | MouseButton::Right,
                    ..
                } | InputEvent::MouseUp {
                    button: MouseButton::Left | MouseButton::Right,
                    ..
                } | InputEvent::MouseMove { .. }
            )
        {
            // For SWF8 and older, other mouse events also reset the highlight.
            return true;
        }

        false
    }

    /// Update dragged object, if any.
    pub fn update_drag(context: &mut UpdateContext<'_>) {
        if context.mouse_data.updating_drop_target {
            // Prevent stack overflow.
            return;
        }
        let mouse_position = *context.mouse_position;
        if let Some(drag_object) = context.drag_object {
            let display_object = drag_object.display_object;
            if !display_object.movie().is_action_script_3() && display_object.avm1_removed() {
                // Be sure to clear the drag if the object was removed.
                *context.drag_object = None;
                return;
            }

            let local_to_global_matrix = match display_object.parent() {
                Some(parent) => parent.local_to_global_matrix(),
                None => Matrix::IDENTITY,
            };
            let global_to_local_matrix = local_to_global_matrix.inverse().unwrap_or_default();

            let new_position = if drag_object.lock_center {
                let new_position = global_to_local_matrix * mouse_position;
                drag_object.constraint.clamp(new_position)
            } else {
                // TODO: Introduce `DisplayObject::position()`?
                let position = Point::new(display_object.x(), display_object.y());
                let mouse_delta = mouse_position - drag_object.last_mouse_position;
                let new_position = position + global_to_local_matrix * mouse_delta;
                let new_position = drag_object.constraint.clamp(new_position);

                let mouse_delta = local_to_global_matrix * (new_position - position);
                drag_object.last_mouse_position += mouse_delta;

                new_position
            };

            // TODO: Introduce `DisplayObject::set_position()`?
            display_object.set_x(new_position.x);
            display_object.set_y(new_position.y);

            // Update `_droptarget` property of dragged object.
            if let Some(movie_clip) = display_object.as_movie_clip() {
                // Turn the dragged object invisible so that we don't pick it.
                // TODO: This could be handled via adding a `HitTestOptions::SKIP_DRAGGED`.
                let was_visible = display_object.visible();
                display_object.set_visible(context, false);
                // Set `_droptarget` to the object the mouse is hovering over.
                context.mouse_data.updating_drop_target = true;
                let drop_target_object = run_mouse_pick(context, false);
                context.mouse_data.updating_drop_target = false;
                movie_clip.set_drop_target(
                    context.gc(),
                    drop_target_object.map(|d| d.as_displayobject()),
                );
                display_object.set_visible(context, was_visible);
            }
        }
    }

    /// Updates the hover state of buttons.
    /// SXDffle 0.261194：**单独刷新一次鼠标 hover 状态**。
    ///
    /// 193 在「0 个流」时跳过了 `StreamManager::tick`，但那是 tick 里**唯一**会调用
    /// `Player::update` 的路径 —— 而 `update` 内部才刷新鼠标 hover。
    /// 跳过它等于 hover 再也不更新（按钮不会亮）。这里补一条独立入口。
    pub fn refresh_mouse_state(&mut self) {
        let tm = Instant::now();
        self.update_mouse_state(EnumSet::empty(), false, &mut false);
        MOUSE_STATE_US.fetch_add(tm.elapsed().as_micros() as usize, AtomicOrdering::Relaxed);
    }

    fn update_mouse_state(
        &mut self,
        changed_mouse_buttons: EnumSet<MouseButton>,
        is_mouse_moved: bool,
        player_event_handled: &mut bool,
    ) -> bool {
        let mut new_cursor = self.mouse_cursor;
        let mut mouse_cursor_needs_check = self.mouse_cursor_needs_check;
        let mouse_in_stage = self.mouse_in_stage();

        // Determine the display object the mouse is hovering over.
        // Search through levels from top-to-bottom, returning the first display object that is under the mouse.
        let needs_render = self.mutate_with_update_context(|context| {
            // Objects may be hovered using Tab,
            // skip mouse hover when it's not necessary.
            let mut skip_mouse_hover = !is_mouse_moved
                && changed_mouse_buttons.is_empty()
                && context.mouse_data.hovered.is_some();

            // SXDffle 0.261194：**鼠标不动就不重新拾取**。
            //
            // `run_mouse_pick` 会遍历整棵显示树（5000+ 对象），实测 1.5ms/次；
            // 而 tick 每帧调 `update` 20 次（4 轮 × 5 个子步骤），等于每帧 30ms —— 
            // 193 里 `stream` 那 6ms 和 190 的 1~6ms 波动，全是它。
            //
            // 跳过条件很严格：鼠标没动 + 没按键 + 当前 hover 对象仍可见且还在树上。
            // 任一不满足就走原来的路径（包括「对象消失要取消 hover」那一条）。
            let skip_pick = !is_mouse_moved
                && changed_mouse_buttons.is_empty()
                && context
                    .mouse_data
                    .hovered
                    .map(|h| {
                        let d = h.as_displayobject();
                        d.visible() && d.parent().is_some()
                    })
                    .unwrap_or(false);
            let new_over_object = if mouse_in_stage {
                if skip_pick {
                    context.mouse_data.hovered
                } else {
                    run_mouse_pick(context, true)
                }
            } else {
                None
            };
            let mut events: smallvec::SmallVec<[(InteractiveObject<'_>, ClipEvent); 2]> =
                Default::default();

            if is_mouse_moved {
                events.push((
                    new_over_object.unwrap_or_else(|| context.stage.into()),
                    ClipEvent::MouseMoveInside,
                ));
            }

            let mut new_over_object_updated = false;
            if let Some(hovered) = context.mouse_data.hovered {
                // Cancel hover if an object is removed from the stage.
                if !hovered.as_displayobject().movie().is_action_script_3()
                    && hovered.as_displayobject().avm1_removed()
                {
                    context.mouse_data.hovered = None;
                    if let Some(new_object) = new_over_object
                        && Self::check_display_object_equality(
                            new_object.as_displayobject(),
                            hovered.as_displayobject(),
                        )
                    {
                        if let Some(state) = hovered.as_displayobject().state() {
                            new_object.as_displayobject().set_state(context, state);
                        }
                        context.mouse_data.hovered = Some(new_object);
                        new_over_object_updated = true;
                    }
                }

                // Ensure that hover is canceled when an object disappears,
                // even if the mouse was idle.
                if !hovered.as_displayobject().visible() {
                    skip_mouse_hover = false;
                }
            }

            if let Some(pressed) = context.mouse_data.pressed
                && !pressed.as_displayobject().movie().is_action_script_3()
                && pressed.as_displayobject().avm1_removed()
            {
                context.mouse_data.pressed = None;
                let mut display_object = None;
                if let Some(root_clip) = context.stage.root_clip() {
                    display_object =
                        Self::find_first_character_instance(root_clip, pressed.as_displayobject());
                }

                if let Some(new_down_object) = display_object {
                    if let Some(state) = pressed.as_displayobject().state() {
                        new_down_object.set_state(context, state);
                    }

                    context.mouse_data.pressed = new_down_object.as_interactive();
                }
            }

            // Update the cursor if the object was removed from the stage.
            if new_cursor != MouseCursor::Arrow {
                let object_removed =
                    context.mouse_data.hovered.is_none() && context.mouse_data.pressed.is_none();
                if !object_removed {
                    mouse_cursor_needs_check = false;
                    if changed_mouse_buttons.contains(MouseButton::Left) {
                        // The object is pressed/released and may be removed immediately, we need to check
                        // in the next frame if it still exists. If it doesn't, we'll update the cursor.
                        mouse_cursor_needs_check = true;
                    }
                } else if mouse_cursor_needs_check {
                    mouse_cursor_needs_check = false;
                    new_cursor = MouseCursor::Arrow;
                } else if !context.input.is_mouse_down(MouseButton::Left)
                    && (is_mouse_moved || changed_mouse_buttons.contains(MouseButton::Left))
                {
                    // In every other case, the cursor remains until the user interacts with the mouse again.
                    new_cursor = MouseCursor::Arrow;
                }
            } else {
                mouse_cursor_needs_check = false;
            }

            let cur_over_object = context.mouse_data.hovered;
            // Check if a new object has been hovered over.
            if !skip_mouse_hover
                && !InteractiveObject::option_ptr_eq(cur_over_object, new_over_object)
            {
                // If the mouse button is down, the object the user clicked on grabs the focus
                // and fires "drag" events.
                if context.input.is_mouse_down(MouseButton::Left) {
                    context.mouse_data.hovered = new_over_object;
                    if let Some(down_object) = context.mouse_data.pressed {
                        if InteractiveObject::option_ptr_eq(
                            context.mouse_data.pressed,
                            cur_over_object,
                        ) {
                            // Dragged from inside the clicked object to the outside.
                            events.push((
                                down_object,
                                ClipEvent::DragOut {
                                    to: new_over_object,
                                },
                            ));
                        } else if InteractiveObject::option_ptr_eq(
                            context.mouse_data.pressed,
                            new_over_object,
                        ) {
                            // Dragged from outside the clicked object to the inside.
                            events.push((
                                down_object,
                                ClipEvent::DragOver {
                                    from: cur_over_object,
                                },
                            ));
                        }
                    }

                    // While dragging, dispatch hover roll/drag events.
                    // Suppress RollOver/RollOut and DragOver/DragOut events to hovered objects while AVM1 startDrag is active
                    let suppress_hover_events = context.drag_object.is_some()
                        && !context.stage.movie().is_action_script_3();

                    if !suppress_hover_events {
                        // For AVM1, avoid roll events while dragging; only drag events should be emitted.
                        let allow_roll_while_dragging = context.stage.movie().is_action_script_3();

                        if let Some(cur_over_object) = cur_over_object {
                            if allow_roll_while_dragging {
                                events.push((
                                    cur_over_object,
                                    ClipEvent::RollOut {
                                        to: new_over_object,
                                    },
                                ));
                            }
                            if !InteractiveObject::option_ptr_eq(
                                context.mouse_data.pressed,
                                Some(cur_over_object),
                            ) && !cur_over_object
                                .as_displayobject()
                                .movie()
                                .is_action_script_3()
                            {
                                events.push((
                                    cur_over_object,
                                    ClipEvent::DragOut {
                                        to: new_over_object,
                                    },
                                ));
                            }
                        }
                        if let Some(new_over_object) = new_over_object {
                            if allow_roll_while_dragging {
                                events.push((
                                    new_over_object,
                                    ClipEvent::RollOver {
                                        from: cur_over_object,
                                    },
                                ));
                            }
                            if !InteractiveObject::option_ptr_eq(
                                context.mouse_data.pressed,
                                Some(new_over_object),
                            ) && !new_over_object
                                .as_displayobject()
                                .movie()
                                .is_action_script_3()
                            {
                                events.push((
                                    new_over_object,
                                    ClipEvent::DragOver {
                                        from: cur_over_object,
                                    },
                                ));
                            }
                        }
                    }
                } else {
                    // The mouse button is up, so fire rollover states for the object we are hovering over.
                    // Rolled out of the previous object.
                    if let Some(cur_over_object) = cur_over_object {
                        events.push((
                            cur_over_object,
                            ClipEvent::RollOut {
                                to: new_over_object,
                            },
                        ));
                    }
                    // Rolled over the new object.
                    if let Some(new_over_object) = new_over_object {
                        events.push((
                            new_over_object,
                            ClipEvent::RollOver {
                                from: cur_over_object,
                            },
                        ));
                    }
                }
            }
            if !skip_mouse_hover && !new_over_object_updated {
                context.mouse_data.hovered = new_over_object;
            }

            // This needs set even when the new_over_object hasn't changed,
            // so that the forced cursor, if previously set, can reset properly.
            if is_mouse_moved && context.mouse_data.forced_cursor.is_none() {
                new_cursor =
                    new_over_object.map_or(MouseCursor::Arrow, |o| o.mouse_cursor(context));
            }

            // Handle presses and releases.
            for button in [MouseButton::Left, MouseButton::Middle, MouseButton::Right] {
                if !changed_mouse_buttons.contains(button) {
                    continue;
                }

                if context.input.is_mouse_down(button) {
                    let event = match button {
                        MouseButton::Left => ClipEvent::Press {
                            index: context.input.last_click_index(),
                        },
                        MouseButton::Right => ClipEvent::RightPress,
                        MouseButton::Middle => ClipEvent::MiddlePress,
                        _ => unreachable!(),
                    };
                    // Pressed on a hovered object.
                    if let Some(over_object) = context.mouse_data.hovered {
                        events.push((over_object, event));
                        context
                            .mouse_data
                            .set_pressed(button, context.mouse_data.hovered);
                    } else {
                        events.push((context.stage.into(), event));
                    }
                } else {
                    let event = match button {
                        MouseButton::Left => ClipEvent::MouseUpInside,
                        MouseButton::Right => ClipEvent::RightMouseUpInside,
                        MouseButton::Middle => ClipEvent::MiddleMouseUpInside,
                        _ => unreachable!(),
                    };
                    if let Some(over_object) = context.mouse_data.hovered {
                        events.push((over_object, event));
                    } else {
                        events.push((context.stage.into(), event));
                    }

                    let mut released_inside = InteractiveObject::option_ptr_eq(
                        context.mouse_data.pressed(button),
                        context.mouse_data.hovered,
                    );
                    if let Some(down) = context.mouse_data.pressed(button)
                        && let Some(over) = context.mouse_data.hovered
                        && !released_inside
                    {
                        released_inside = Self::check_display_object_equality(
                            down.as_displayobject(),
                            over.as_displayobject(),
                        );
                    }
                    if released_inside {
                        let event = match button {
                            MouseButton::Left => ClipEvent::Release {
                                index: context.input.last_click_index(),
                            },
                            MouseButton::Right => ClipEvent::RightRelease,
                            MouseButton::Middle => ClipEvent::MiddleRelease,
                            _ => unreachable!(),
                        };
                        // Released inside the clicked object.
                        if let Some(down_object) = context.mouse_data.pressed(button) {
                            if button == MouseButton::Left {
                                new_cursor = down_object.mouse_cursor(context);
                            }
                            events.push((down_object, event));
                        } else {
                            events.push((context.stage.into(), event));
                        }
                    } else {
                        let event = match button {
                            MouseButton::Left => ClipEvent::ReleaseOutside,
                            MouseButton::Right => ClipEvent::RightReleaseOutside,
                            MouseButton::Middle => ClipEvent::MiddleReleaseOutside,
                            _ => unreachable!(),
                        };
                        // Released outside the clicked object.
                        if let Some(down_object) = context.mouse_data.pressed(button) {
                            events.push((down_object, event));
                        } else {
                            events.push((context.stage.into(), event));
                        }

                        if button == MouseButton::Left {
                            // The new object is rolled over immediately.
                            if let Some(over_object) = context.mouse_data.hovered {
                                new_cursor = over_object.mouse_cursor(context);
                                events.push((
                                    over_object,
                                    ClipEvent::RollOver {
                                        from: cur_over_object,
                                    },
                                ));
                            } else {
                                new_cursor = MouseCursor::Arrow;
                            }
                        }
                    }
                    context.mouse_data.set_pressed(button, None);
                }
            }

            // Fire any pending mouse events.
            let needs_render = if events.is_empty() {
                false
            } else {
                let mut refresh = false;
                for (object, event) in events {
                    let display_object = object.as_displayobject();
                    if !display_object.avm1_removed() {
                        if object.handle_clip_event(context, event) == ClipEventResult::Handled {
                            *player_event_handled = true;
                        }
                        if matches!(event, ClipEvent::Press { .. }) {
                            Self::update_focus_on_mouse_press(context, display_object);
                        }
                        if object.event_dispatch_to_avm2(context, event) == ClipEventResult::Handled
                        {
                            *player_event_handled = true;
                        }
                    }
                    if !refresh && event.is_button_event() {
                        let is_button_mode = display_object.as_avm1_button().is_some()
                            || display_object.as_avm2_button().is_some()
                            || display_object
                                .as_movie_clip()
                                .map(|mc| mc.is_button_mode(context))
                                .unwrap_or_default();
                        if is_button_mode {
                            refresh = true;
                        }
                    }
                }
                refresh
            };

            // A cursor forced through `flash.ui.Mouse.cursor`
            // overrides the automatic cursor.
            if let Some(forced) = context.mouse_data.forced_cursor {
                new_cursor = forced;
            }

            Self::run_actions(context);
            needs_render
        });

        // Update mouse cursor if it has changed.
        if new_cursor != self.mouse_cursor {
            self.mouse_cursor = new_cursor;
            self.ui.set_mouse_cursor(new_cursor)
        }
        self.mouse_cursor_needs_check = mouse_cursor_needs_check;

        needs_render
    }

    fn update_focus_on_mouse_press<'gc>(
        context: &mut UpdateContext<'gc>,
        pressed_object: DisplayObject<'gc>,
    ) {
        let tracker = context.focus_tracker;
        let mut pressed_object = pressed_object.as_interactive();
        if InteractiveObject::option_ptr_eq(pressed_object, Some(context.stage.into())) {
            pressed_object = None;
        }

        let should_focus = pressed_object.is_some_and(|int| {
            // AVM2 fires focus change events even if the related object is not focusable
            int.as_displayobject().movie().is_action_script_3()
                || int.is_focusable_by_mouse(context)
        });
        if should_focus {
            tracker.set_by_mouse(pressed_object, context);
        } else if tracker
            .get()
            .is_some_and(|int| int.is_focusable_by_mouse(context))
        {
            // Need to clear the focus if an object focusable by mouse was un-focused.
            tracker.set_by_mouse(None, context);
        }
    }

    //Checks if two displayObjects have the same depth and id and accur in the same movie.s
    fn check_display_object_equality<'gc>(
        object1: DisplayObject<'gc>,
        object2: DisplayObject<'gc>,
    ) -> bool {
        object1.depth() == object2.depth()
            && object1.id() == object2.id()
            && SwfMovie::ptr_eq(&object1.movie(), &object2.movie())
    }
    ///This searches for a display object by it's id.
    ///When a button is being held down but the mouse stops hovering over the object
    ///we need to know if th button is still there after goto.
    //TODO: is there a better place to place next two functions?
    fn find_first_character_instance<'gc>(
        obj: DisplayObject<'gc>,
        previous_object: DisplayObject<'gc>,
    ) -> Option<DisplayObject<'gc>> {
        if let Some(parent) = obj.as_container() {
            for child in parent.iter_render_list() {
                if Self::check_display_object_equality(child, previous_object) {
                    return Some(child);
                }

                let display_object = Self::find_first_character_instance(child, previous_object);
                if display_object.is_some() {
                    return display_object;
                }
            }
        }
        None
    }

    /// Preload all pending movies in the player, including the root movie.
    ///
    /// This should be called periodically with a reasonable execution limit.
    /// By default, the Player will do so after every `run_frame` using a limit
    /// derived from the current frame rate and execution time. Clients that
    /// want synchronous or 'lockstep' preloading may call this function with
    /// an unlimited execution limit.
    ///
    /// Returns true if all preloading work has completed. Clients that want to
    /// simulate a particular load condition or stress chunked loading may use
    /// this in lieu of an unlimited execution limit.
    pub fn preload(&mut self, limit: &mut ExecutionLimit) -> bool {
        self.mutate_with_update_context(|context| {
            let mut did_finish = true;

            if let Some(root) = context
                .stage
                .root_clip()
                .and_then(|root| root.as_movie_clip())
            {
                let was_root_movie_loaded = root.loaded_bytes() as i32 == root.total_bytes();
                did_finish = root.preload(context, limit);

                if let Some(loader_info) = root.loader_info().filter(|_| !was_root_movie_loaded) {
                    let mut activation = Avm2Activation::from_nothing(context);

                    let progress_evt = Avm2EventObject::progress_event(
                        &mut activation,
                        "progress",
                        root.compressed_loaded_bytes() as usize,
                        root.compressed_total_bytes() as usize,
                    );

                    Avm2::dispatch_event(context, progress_evt, loader_info.into());
                }
            }

            if did_finish {
                did_finish = LoadManager::preload_tick(context, limit);
            }

            Self::run_actions(context);

            did_finish
        })
    }

    #[instrument(level = "debug", skip_all)]
    pub fn run_frame(&mut self) {
        // SXDffle：帧计时（独立线程据此判断"主线程卡在这一帧多久了"）
        let _sxd_frame_timer = crate::sxd_watch::FrameTimer::new();
        let frame_time = self.frame_time(750_000_000.0);
        let frame_time = Duration::from_nanos(frame_time as u64);
        let (mut execution_limit, may_execute_while_streaming) = match self.load_behavior {
            // SXDffle：把预加载切成更细的片。
            //
            // 原来每 10000 个操作才检查一次时间、单次允许跑到 frame_time，
            // 实测一帧 preload 能跑 841ms —— 界面上就是「点了切磋，什么都不动，
            // 连加载进度条都画不出来」。切成 2000 ops / 16ms 之后，
            // 每帧最多解析 16ms，剩余时间还给渲染，进度条能走、按钮能响应。
            // 总加载时间不变（甚至略长），但用户看得见进展。
            LoadBehavior::Streaming => (
                ExecutionLimit::with_max_ops_and_time(
                    2_000usize,
                    Duration::from_millis(1),
                ),
                true,
            ),
            LoadBehavior::Delayed => (
                ExecutionLimit::with_max_ops_and_time(
                    2_000usize,
                    Duration::from_millis(1),
                ),
                false,
            ),
            LoadBehavior::Blocking => (ExecutionLimit::none(), false),
        };
        // SXDffle：把一帧拆成 preload / update 两段。
        // 96% 那次 tick 9418ms，必须分清是"解析"还是"跑脚本"。
        let t_preload = std::time::Instant::now();
        // 0.261392：preload 独立记账（233MB `引擎帧` 的两大嫌疑之一）。
        let _sxd_tag_preload =
            crate::alloc_tag::Guard::new(crate::alloc_tag::TAG_FRAME_PRELOAD);
        let preload_finished = self.preload(&mut execution_limit);
        let preload_ms = t_preload.elapsed().as_millis();

        if !preload_finished && !may_execute_while_streaming {
            return;
        }

        let t_update = std::time::Instant::now();
        let ops_before = crate::avm2::opstats::total_ops();
        let gc_before = (
            gc_arena::GC_TIME_US.load(std::sync::atomic::Ordering::Relaxed),
            gc_arena::GC_RUNS.load(std::sync::atomic::Ordering::Relaxed),
        );
        self.update(|context| {
            // TODO: Is this order correct?
            run_all_phases_avm2(context);
            Avm1::run_frame(context);
            AudioManager::update_sounds(context);
            LocalConnections::update_connections(context);

            // Only run the current list of callbacks - any callbacks added during callback execution
            // will be run at the end of the *next* frame.
            // 0.261392：帧回调独立记账（233MB 的另一嫌疑）。
            let _sxd_tag_cb =
                crate::alloc_tag::Guard::new(crate::alloc_tag::TAG_FRAME_CALLBACK);
            for cb in std::mem::take(context.post_frame_callbacks) {
                (cb.callback)(context, cb.data);
            }
        });

        let update_ms = t_update.elapsed().as_millis();
        if preload_ms + update_ms > 300 {
            // 指令数与 ns/条：区分「指令太多」和「单条太慢」。
            // 正常解释器 20~50ns/条；500ns 以上说明 dispatch 或某 API 有问题。
            let ops = crate::avm2::opstats::total_ops().saturating_sub(ops_before);
            let ns_per_op = if ops > 0 {
                (update_ms.max(1) as u64 * 1_000_000) / ops
            } else {
                0
            };
            // AVM2 生命周期四段（毫秒）：enter / construct / scripts / exit。
            // 有了它才知道 1.3 秒是「跑脚本」还是「推进时间轴」。
            let ph = &crate::frame_lifecycle::PHASE_MS;
            let ph: Vec<u64> = (0..9)
                .map(|i| ph[i].load(std::sync::atomic::Ordering::Relaxed))
                .collect();
            // GC 在这一帧里吃了多少：`scripts` 段里如果藏着 1 秒 GC，
            // 那瓶颈就不是解释器，而是回收策略。
            let gc_us = gc_arena::GC_TIME_US.load(std::sync::atomic::Ordering::Relaxed)
                .saturating_sub(gc_before.0);
            let gc_n = gc_arena::GC_RUNS.load(std::sync::atomic::Ordering::Relaxed)
                .saturating_sub(gc_before.1);
            let orphans = crate::frame_lifecycle::ORPHAN_COUNT
                .load(std::sync::atomic::Ordering::Relaxed);
            tracing::warn!(
                "SXDffle 帧内: preload {}ms + update {}ms（GC {}次/{}ms）· 指令 {}万 · {}ns/条 · 对象 {} · 孤儿 {} · 广播 {} · 段 {}/{}/{}/{}（enter 内：孤儿{} 舞台{} 其中推进{}ms；exit 内：广播{} ctx3d{} 孤儿{}）",
                preload_ms,
                update_ms,
                gc_n,
                gc_us / 1000,
                ops / 10_000,
                ns_per_op,
                self.gc_stats().0,
                orphans,
                crate::avm2::BROADCAST_COUNT.load(std::sync::atomic::Ordering::Relaxed),
                ph[0],
                ph[1],
                ph[2],
                ph[3],
                ph[7],
                ph[8],
                crate::frame_lifecycle::ADVANCE_US
                    .load(std::sync::atomic::Ordering::Relaxed)
                    / 1000,
                ph[4],
                ph[5],
                ph[6]
            );
        }

        self.needs_render = true;
    }

    #[instrument(level = "debug", skip_all)]
    pub fn render(&mut self) {
        let t_build0 = std::time::Instant::now();
        let invalidated = self.enter_arena(|_, gc_root, _| gc_root.stage.invalidated());

        if invalidated {
            self.update(|context| {
                let stage = context.stage;
                stage.broadcast_render(context);
            });
        }

        let mut background_color = Color::WHITE;

        let (cache_draws, commands) = self.enter_arena_mut(|gc_context, gc_root, this| {
            let stage = gc_root.stage;

            let mut cache_draws = vec![];
            let mut render_context = RenderContext {
                renderer: this.renderer.deref_mut(),
                commands: CommandList::new(),
                cache_draws: &mut cache_draws,
                gc_context,
                library: &mut gc_root.library,
                ui: this.ui.deref(),
                transform_stack: &mut this.transform_stack,
                is_offscreen: false,
                use_bitmap_cache: true,
                stage,
            };

            stage.render_viewport(&mut render_context);

            #[cfg(feature = "egui")]
            {
                this.debug_ui
                    .borrow_mut()
                    .draw_debug_rects(&mut render_context, gc_root.dynamic_root);
            }

            background_color =
                if stage.window_mode() != WindowMode::Transparent || stage.is_fullscreen() {
                    stage.background_color().unwrap_or(Color::WHITE)
                } else {
                    Color::from_rgba(0)
                };

            let commands = render_context.commands;

            gc_root.library.sweep_font_caches();

            (cache_draws, commands)
        });

        // SXDffle 0.261185：本帧生成的 Command 数。
        //
        // 447 个 draw 是「实际画出去的」，Command 数是「遍历后 push 进来的」。
        // 两者差多少，决定了 mask/visible 过滤掉了多少工作。
        LAST_COMMAND_COUNT.store(commands.commands.len(), AtomicOrdering::Relaxed);

        RENDER_BUILD_US.store(t_build0.elapsed().as_micros() as u64, AtomicOrdering::Relaxed);
        let t_submit0 = std::time::Instant::now();
        self.renderer
            .submit_frame(background_color, commands, cache_draws);
        RENDER_SUBMIT_US.store(t_submit0.elapsed().as_micros() as u64, AtomicOrdering::Relaxed);

        self.needs_render = false;
    }

    /// The current frame of the main timeline, if available.
    /// The first frame is frame 1.
    pub fn current_frame(&self) -> Option<u16> {
        self.current_frame
    }

    pub fn audio(&self) -> &dyn AudioBackend {
        &*self.audio
    }

    pub fn audio_mut(&mut self) -> &mut dyn AudioBackend {
        &mut *self.audio
    }

    pub fn navigator(&self) -> &dyn NavigatorBackend {
        &*self.navigator
    }

    pub fn navigator_mut(&mut self) -> &mut dyn NavigatorBackend {
        &mut *self.navigator
    }

    // The frame rate of the current movie in FPS.
    pub fn frame_rate(&self) -> f64 {
        self.frame_rate
    }

    pub fn renderer(&self) -> &dyn RenderBackend {
        &*self.renderer
    }

    pub fn renderer_mut(&mut self) -> &mut dyn RenderBackend {
        &mut *self.renderer
    }

    pub fn storage(&self) -> &dyn StorageBackend {
        &*self.storage
    }

    pub fn storage_mut(&mut self) -> &mut dyn StorageBackend {
        &mut *self.storage
    }

    /// Only used by tests.
    // TODO: consider removing this?
    pub fn swap_storage(&mut self, storage: &mut Box<dyn StorageBackend>) {
        std::mem::swap(&mut self.storage, storage);
    }

    pub fn ui(&self) -> &dyn UiBackend {
        &*self.ui
    }

    pub fn ui_mut(&mut self) -> &mut dyn UiBackend {
        &mut *self.ui
    }

    pub fn run_actions(context: &mut UpdateContext<'_>) {
        // Note that actions can queue further actions, so a while loop is necessary here.
        while let Some(action) = context.action_queue.pop_action() {
            // We don't run frame actions if the clip was removed (or scheduled to be removed) after it queued the action.
            if !action.is_unload
                && (!action.clip.movie().is_action_script_3()
                    && (action.clip.avm1_removed() || action.clip.avm1_pending_removal()))
            {
                continue;
            }

            match action.action_type {
                // DoAction/clip event code.
                ActionType::Normal { bytecode, name }
                | ActionType::Initialize { bytecode, name } => {
                    Avm1::run_stack_frame_for_action(action.clip, name, bytecode, context);
                }
                // Change the prototype of a MovieClip and run constructor events.
                ActionType::Construct {
                    constructor: Some(constructor),
                    events,
                } => {
                    let mut activation = Activation::from_nothing(
                        context,
                        ActivationIdentifier::root("[Construct]"),
                        action.clip,
                    );
                    // TODO(moulins): should this use `Object::prototype`?
                    if let Ok(prototype) = constructor.get(istr!("prototype"), &mut activation)
                        && let Some(object) = action.clip.object1()
                    {
                        object.define_value(
                            activation.gc(),
                            istr!("__proto__"),
                            prototype,
                            Attribute::DONT_ENUM | Attribute::DONT_DELETE,
                        );
                        for event in events {
                            let _ = activation.run_child_frame_for_action(
                                "[Actions]",
                                action.clip,
                                event,
                            );
                        }

                        let _ = constructor.construct_on_existing(&mut activation, object, &[]);
                    }
                }
                // Run constructor events without changing the prototype.
                ActionType::Construct {
                    constructor: None,
                    events,
                } => {
                    for event in events {
                        Avm1::run_stack_frame_for_action(
                            action.clip,
                            "[Construct]",
                            event,
                            context,
                        );
                    }
                }
                // Event handler method call (e.g. onEnterFrame).
                ActionType::Method { object, name, args } => {
                    Avm1::run_stack_frame_for_method(action.clip, object, name, &args, context);
                }

                // Event handler method call (e.g. onEnterFrame).
                ActionType::NotifyListeners {
                    listener,
                    method,
                    args,
                } => {
                    // A native function ends up resolving immediately,
                    // so this doesn't require any further execution.
                    Avm1::notify_system_listeners(action.clip, listener, method, &args, context);
                }
            }
        }
    }

    /// Runs the closure `f` with an `UpdateContext`.
    /// This takes cares of populating the `UpdateContext` struct, avoiding borrow issues.
    pub fn mutate_with_update_context<F, R>(&mut self, f: F) -> R
    where
        F: for<'gc> FnOnce(&mut UpdateContext<'gc>) -> R,
    {
        self.enter_arena_mut(|gc_context, gc_root, this| {
            #[allow(unused_variables)]
            let (
                stage,
                root_swf,
                library,
                action_queue,
                interner,
                avm1,
                avm2,
                drag_object,
                load_manager,
                avm1_shared_objects,
                avm2_shared_objects,
                unbound_text_fields,
                timers,
                current_context_menu,
                external_interface,
                audio_manager,
                stream_manager,
                sockets,
                net_connections,
                local_connections,
                orphan_manager,
                post_frame_callbacks,
                mouse_data,
                dynamic_root,
            ) = gc_root.update_context_params();

            let mut update_context = UpdateContext {
                player_version: this.player_version,
                player_mode: this.player_mode,
                root_swf,
                library,
                rng: &mut this.rng,
                renderer: this.renderer.deref_mut(),
                audio: this.audio.deref_mut(),
                navigator: this.navigator.deref_mut(),
                ui: this.ui.deref_mut(),
                action_queue,
                gc_context,
                strings: StringContext::from_parts(gc_context, interner),
                stage,
                mouse_data,
                input: &this.input,
                mouse_position: &this.mouse_position,
                drag_object,
                player: this.self_reference.clone(),
                load_manager,
                system: &mut this.system,
                page_url: &mut this.page_url,
                instance_counter: &mut this.instance_counter,
                storage: this.storage.deref_mut(),
                log: this.log.deref_mut(),
                video: this.video.deref_mut(),
                locale: this.locale.deref_mut(),
                avm1_shared_objects,
                avm2_shared_objects,
                unbound_text_fields,
                timers,
                current_context_menu,
                needs_render: &mut this.needs_render,
                avm1,
                avm2,
                external_interface,
                start_time: this.start_time,
                update_start: Instant::now(),
                gcs_at_update_start: gc_context.metrics().total_gc_count(),
                max_execution_duration: this.max_execution_duration,
                focus_tracker: stage.focus_tracker(),
                times_get_time_called: 0,
                time_offset: &mut this.time_offset,
                audio_manager,
                frame_rate: &mut this.frame_rate,
                forced_frame_rate: this.forced_frame_rate,
                actions_since_timeout_check: &mut this.actions_since_timeout_check,
                frame_phase: &mut this.frame_phase,
                stub_tracker: &mut this.stub_tracker,
                stream_manager,
                sockets,
                net_connections,
                local_connections,
                orphan_manager,
                dynamic_root,
                post_frame_callbacks,
                notification_sender: this.notification_sender.as_ref(),
                frame_script_cleanup_queue: VecDeque::new(),
            };

            let prev_frame_rate = *update_context.frame_rate;

            let ret = f(&mut update_context);

            // If we changed the framerate, let the audio handler now.
            if *update_context.frame_rate != prev_frame_rate {
                update_context
                    .audio
                    .set_frame_rate(*update_context.frame_rate);
            }

            this.current_frame = update_context
                .stage
                .root_clip()
                .and_then(|root| root.as_movie_clip())
                .map(|clip| clip.current_frame());
            ret
        })
    }

    #[cfg(feature = "egui")]
    pub fn show_debug_ui(&mut self, egui_ctx: &egui::Context, movie_offset: f64) {
        // To allow using `mutate_with_update_context` and passing the context inside the debug ui,
        // we avoid borrowing directly from self here.
        // This method should only be called once and it will panic if it tries to recursively render.
        let debug_ui = self.debug_ui.clone();
        let mut debug_ui = debug_ui.borrow_mut();
        self.mutate_with_update_context(|context| {
            debug_ui.show(egui_ctx, context, movie_offset);
        });
    }

    #[cfg(feature = "egui")]
    pub fn debug_ui(&mut self) -> core::cell::RefMut<'_, crate::debug_ui::DebugUi> {
        self.debug_ui.borrow_mut()
    }

    /// Update the current state of the player.
    ///
    /// The given function will be called with the current stage root, current
    /// mouse hover node, AVM, and an update context.
    ///
    /// This particular function runs necessary post-update bookkeeping, such
    /// as executing any actions queued on the update context, keeping the
    /// hover state up to date, and running garbage collection.
    pub fn update<F, R>(&mut self, func: F) -> R
    where
        F: for<'gc> FnOnce(&mut UpdateContext<'gc>) -> R,
    {
        let rval = self.mutate_with_update_context(|context| {
            let rval = func(context);

            Self::run_actions(context);

            rval
        });

        // Update mouse state (check for new hovered button, etc.)
        self.mutate_with_update_context(|context| {
            Self::update_drag(context);
        });
        // SXDffle 0.261194：单独计时 —— 这里面的 `run_mouse_pick` 会遍历整棵显示树。
        // 0.261423：而且**每次 update 都跑**，一帧 23 次，合起来 7.72ms。
        // 鼠标没动就没必要反复遍历，节流到 100ms 一次；要渲染的帧照常刷新。
        let now_ms = MOUSE_REFRESH_EPOCH
            .get_or_init(Instant::now)
            .elapsed()
            .as_millis() as u64;
        let last_ms = MOUSE_REFRESH_LAST_MS.load(AtomicOrdering::Relaxed);
        // 注意：不能用 `self.needs_render` 当强制条件 —— 游戏每秒置位几十次，
        // 那样等于没节流（423 实测 mouse 仍 9.36ms/帧）。
        // 鼠标移动/按键的即时刷新走输入事件路径，这里只管「静止时的 hover 心跳」。
        if now_ms.saturating_sub(last_ms) >= 100 {
            MOUSE_REFRESH_LAST_MS.store(now_ms, AtomicOrdering::Relaxed);
            let tm = Instant::now();
            self.update_mouse_state(EnumSet::empty(), false, &mut false);
            MOUSE_STATE_US.fetch_add(tm.elapsed().as_micros() as usize, AtomicOrdering::Relaxed);
        }

        // GC
        if GC_REQUESTED.swap(false, std::sync::atomic::Ordering::Relaxed) {
            // 游戏主动调用 System.gc()：制造债务跑一轮完整回收
            if let Ok(mut arena) = self.gc_arena.try_borrow_mut() {
                arena.metrics().adjust_debt(1_000_000.0);
                arena.collect_debt();
            }
        }
        // SXDffle 0.261193：`collect_debt` 每次 `update` 都跑，而 tick 每帧调 20 次
        // （4 轮 × 5 个子步骤）。单独计时，看它是不是那 6ms 的真凶。
        let t = Instant::now();
        self.gc_arena.borrow_mut().collect_debt();
        COLLECT_DEBT_US.fetch_add(t.elapsed().as_micros() as usize, AtomicOrdering::Relaxed);

        rval
    }

    /// 引擎侧内存分项：GC 存活对象数 / 分配债务。
    ///
    /// 页游常挂着跑几小时，光看进程 RSS 无法判断是"对象泄漏"还是
    /// "位图数据大"。把 GC 计数单独暴露出来，配合 `bitmap_stats()`
    /// 就能区分这两类。
    /// SXDffle：存活对象按分配尺寸分桶（16 档）。
    ///
    /// 用来回答「1800 万存活对象到底是什么」——单看总数只能猜，
    /// 按尺寸分桶能直接区分 Gc 小包装（48~64B）和时间轴/显示对象（200B+）。
    pub fn gc_size_histogram() -> ([usize; gc_arena::SIZE_CLASSES], [&'static str; gc_arena::SIZE_CLASSES]) {
        (gc_arena::live_size_histogram(), gc_arena::SIZE_CLASS_LABELS)
    }

    /// SXDffle：GcBox slab 实际从系统拿到的字节（对比「GC 堆存活」看碎片放大）。
    /// SXDffle 0.261177：库内容盘点（库数/角色数/位图数/位图字节/字体/声音/剪辑/图形）。
    pub fn library_census(&self) -> (usize, usize, usize, usize, usize, usize, usize, usize) {
        self.enter_arena(|_, gc_root, _| gc_root.library.census())
    }

    /// SXDffle 0.261174：撤掉闲置静态图的 GPU 纹理。返回 (撤下张数, 剩余持有纹理的张数)。
    /// 0.261377：撤下从未被绘制过的静态图纹理。返回 (撤下, 仍持有)。
    pub fn release_never_drawn_textures(&mut self) -> (usize, usize) {
        self.update(|uc| uc.library.release_never_drawn_textures())
    }

    /// 0.261362：按总字节预算做 LRU 淘汰（Flash 渲染器做法）。返回 (撤下张数, 仍持有张数)。
    pub fn release_textures_over_budget(&mut self, budget_bytes: usize) -> (usize, usize) {
        self.update(|uc| uc.library.release_textures_over_budget(budget_bytes))
    }

    pub fn release_stale_textures(&mut self, idle_secs: u32) -> (usize, usize) {
        let now = ruffle_common::tag_utils::SwfMovieData::now_secs();
        self.update(|uc| uc.library.release_stale_textures(now, idle_secs))
    }

    pub fn gc_slab_bytes() -> usize {
        gc_arena::slab_bytes()
    }

    /// SXDffle 0.261222：撤下「整部电影已冷」的静态图纹理，返回 `(撤下, 仍持有)`。
    pub fn release_cold_movie_textures(&mut self, movie_idle: u32) -> (usize, usize) {
        self.update(|uc| uc.library.release_cold_movie_textures(movie_idle))
    }

    /// SXDffle 0.261221：**slab 占用直方图** `(满/半满/稀疏/极稀疏/空, 字节, 存活对象数)`。
    ///
    /// 「极稀疏」（每块 ≤8 个活对象）的块数决定压缩能回收多少 —— 这就是
    /// 「大块占着零碎空间」到底有多严重的量化答案。
    pub fn slab_occupancy() -> ([usize; 5], usize, usize) {
        gc_arena::slab_occupancy()
    }

    /// SXDffle：(slab 峰值, 已归还系统)。
    /// SXDffle：闲置电影整条库回收（根电影白名单）。
    ///
    /// 走 `update()` 而不是 `enter_arena()`：后者只给 `&GcRootData`，
    /// 而摘库表项需要 `&mut Library`。`update()` 本来就是帧内的可变入口。
    pub fn sweep_idle_movies(&mut self, idle_secs: u32) -> (usize, usize) {
        self.update(|uc| {
            uc.library
                .sweep_idle_movies(idle_secs, Some(*uc.root_swf), true)
        })
    }

    /// SXDffle 0.261183：累计 GC 对象分配次数（算「每帧新建多少个」用）。
    pub fn gc_alloc_total() -> usize {
        gc_arena::alloc_total()
    }

    pub fn gc_slab_reclaim_stats() -> (usize, usize) {
        gc_arena::slab_reclaim_stats()
    }

    /// 0.261324：累计分配数（单调递增），用于「分配量驱动」的 GC 节奏。
    pub fn gc_allocated(&self) -> usize {
        match self.gc_arena.try_borrow() {
            Ok(arena) => arena.metrics().allocated_gcs(),
            Err(_) => 0,
        }
    }

    pub fn gc_stats(&self) -> (usize, f64) {
        match self.gc_arena.try_borrow() {
            Ok(arena) => {
                let m = arena.metrics();
                (m.total_gc_count(), m.allocation_debt())
            }
            Err(_) => (0, 0.0),
        }
    }

    /// 立即把 GC 债务跑到 0（页面切场景、系统内存紧张时调用）。
    pub fn force_gc(&mut self) {
        if let Ok(mut arena) = self.gc_arena.try_borrow_mut() {
            arena.collect_debt();
        }
    }

    /// 小步、可重复的 GC 泵。
    ///
    /// 战报加载时每帧新增十几万个对象，等到"攒够一次性扫"时 RSS 已经到 8GB。
    /// 把回收摊到每一帧：调用方按对象数阈值高频调用，每次只做一小片，
    /// 单帧卡顿可控，同时避免垃圾堆积。
    pub fn pump_gc(&mut self, budget_objects: f64) -> (usize, usize) {
        let before = self.gc_stats().0;
        if let Ok(mut arena) = self.gc_arena.try_borrow_mut() {
            arena.metrics().adjust_debt(budget_objects);
            arena.collect_debt();
        }
        let after = self.gc_stats().0;
        (before, after)
    }

    /// SXDffle：回收「电影已被 GC」的 Library。
    ///
    /// 判据只有一条：`SwfMovie` 是否还活着。只要还有 MovieClip / BitmapData /
    /// LoaderInfo 引用它，它就不会被回收；反过来它一被回收，就说明没人再用了，
    /// 这时整条库（角色表、Shape、BitmapHandle、SWF 字节）都可以安全释放。
    /// 返回 (回收库数, 回收 SWF 字节)。
    pub fn sweep_dead_movies(&mut self) -> (usize, usize) {
        self.mutate_with_update_context(|context| context.library.sweep_dead_movies())
    }

    /// 强制跑一轮完整 mark/sweep（会制造分配债务，绕过"债务为 0 就不干活"）。
    ///
    /// 返回回收前后的存活对象数。耗时与堆大小成正比，400 万对象大约
    /// 几十到几百毫秒 —— 只在内存偏高时按需调用，不要每帧跑。
    pub fn force_full_gc(&mut self) -> (usize, usize) {
        let before = self.gc_stats().0;
        if let Ok(mut arena) = self.gc_arena.try_borrow_mut() {
            // SXDffle 0.261160：债务额度可调（调试窗口里的「完整 GC 债务」）。
            arena.metrics().adjust_debt(
                50_000_000.0, // 0.261321：完整 GC 债务固定（删旋钮）
            );
            arena.collect_debt();
        }
        let after = self.gc_stats().0;
        (before, after)
    }

    /// 分次强制的版本：一次只做约 1/4 的活，避免在渲染线程上卡 1 秒。
    ///
    /// 实测 320 万对象一整轮要 1.0~1.2 秒，期间画面完全停住；
    /// 拆成四次、每帧跑一次，卡顿降到 250ms 级，用户几乎无感。
    /// SXDffle 0.261239：取并清零「角色缺失」次数（摘库是否伤到游戏的唯一客观指标）。
    pub fn take_missing_character() -> usize {
        crate::loader_stats::take_missing_character()
    }

    /// SXDffle 0.261240：回收「自 `marker` 起没被要过角色」的库，返回 `(库数, 字节)`。
    pub fn purge_untouched_since(&mut self, marker: u32, max_per_call: usize) -> (usize, usize) {
        self.enter_arena_mut(|_, gc_root, _| {
            gc_root.library.purge_untouched_since(marker, max_per_call)
        })
    }

    /// SXDffle 0.261252：摘掉已死域（总纲 ④-2）。`dry_run=true` 只统计不动手。
    pub fn destroy_dead_domains(&mut self, dry_run: bool) -> (usize, usize) {
        self.enter_arena_mut(|_, gc_root, _| gc_root.library.destroy_dead_domains(dry_run))
    }

    /// SXDffle 0.261251：域盘点（总纲 ④-1，只观测）。
    pub fn domain_stats(&self, top: usize) -> Vec<(String, usize, usize, bool)> {
        self.enter_arena(|_, gc_root, _| gc_root.library.domain_stats(top))
    }

    /// SXDffle 0.261240：已 unload 的库数（战报结束的判据之一）。
    pub fn unloaded_movie_count_now(&self) -> usize {
        self.enter_arena(|_, gc_root, _| gc_root.library.unloaded_movie_count())
    }

    /// SXDffle 0.261237：回收「游戏已 unload」的整条库，返回 `(库数, 字节)`。
    pub fn purge_unloaded_movies(&mut self, max_per_round: usize) -> (usize, usize) {
        self.enter_arena_mut(|_, gc_root, _| gc_root.library.purge_unloaded_movies(max_per_round))
    }

    /// SXDffle 0.261234：取并清零「定时器撞上限」次数。
    pub fn take_timer_cap_hits() -> u64 {
        crate::timer::take_timer_cap_hits()
    }

    /// SXDffle 0.261229：取并清零真实指令计数。
    pub fn take_real_ops() -> u64 {
        crate::avm2::opstats::take_real_ops()
    }

    /// SXDffle 0.261228：指令对统计（取并清零），按次数降序。
    pub fn take_op_pairs(n: usize) -> Vec<(String, u64)> {
        crate::avm2::opstats::take_pairs(n)
    }

    /// SXDffle 0.261227：方法级采样画像（取并清零），按采样次数降序。
    pub fn take_method_profile(n: usize) -> Vec<(String, u64)> {
        crate::sxd_watch::take_method_profile(n)
    }

    /// SXDffle 0.261224：Loader 事件限流统计 `(发生次数, 被推迟, 已 fire)`。
    pub fn loader_throttle_stats() -> (usize, usize, usize) {
        crate::loader::loader_throttle_stats()
    }

    pub fn force_full_gc_budgeted(&mut self) -> (usize, usize) {
        let before = self.gc_stats().0;
        if let Ok(mut arena) = self.gc_arena.try_borrow_mut() {
            arena.metrics().adjust_debt(
                12_500_000.0 // 0.261321：分次 GC 债务固定（删旋钮）,
            );
            arena.collect_debt();
        }
        let after = self.gc_stats().0;
        (before, after)
    }

    /// SXDffle：可重建位图的像素字节与个数。
    /// 0.261324：已释放的 CPU 像素 `(字节, 张数)`。
    /// 0.261327：上次读取以来被跳过的孤儿数。
    pub fn orphan_skipped() -> usize {
        crate::orphan_manager::take_orphan_skipped()
    }

    pub fn cpu_pixels_freed() -> (usize, usize) {
        crate::bitmap::bitmap_data::cpu_pixels_stats()
    }

    pub fn rebuildable_bitmaps() -> (usize, usize) {
        crate::bitmap::bitmap_data::rebuildable_stats()
    }

    /// SXDffle 0.261210：静态图登记诊断
    /// (静态图实例化次数, set_source 调用数, 已登记个数, 已登记字节)。
    pub fn rebuildable_bitmap_diag() -> (usize, usize, usize, usize) {
        crate::bitmap::bitmap_data::rebuildable_diag()
    }

    /// SXDffle 0.261211：脚本位图撤下 GPU 副本的累计次数。
    pub fn gpu_copy_released() -> usize {
        crate::bitmap::bitmap_data::gpu_copy_released()
    }

    /// SXDffle 0.261215：**当前 GC 周期走到哪了**。
    ///
    /// 0 = Sleeping（上一轮已结束）· 1 = Marking（还在标记）· 2 = Marked · 3 = Sweeping。
    ///
    /// 为什么需要它：增量回收要连续多次调用才能走完一轮，过去的宿主只能靠「切片几次都没进展」
    /// 猜，然后整堆兜底（一停 1~5 秒）。有了这个数，宿主只要看到 phase != 0 就继续给切片，
    /// **保证一轮一定走完**，而不是靠撞运气。
    pub fn gc_phase(&self) -> u8 {
        let Ok(arena) = self.gc_arena.try_borrow() else {
            return 255;
        };
        arena.cycle_phase_code()
    }

    /// SXDffle：取出并清零 AVM2 指令热点计数（每 64 条采样一次）。
    pub fn avm2_opstats() -> Vec<(String, u64, u64)> {
        crate::avm2::opstats::take()
    }

    /// SXDffle：常驻的 SWF 原始数据。
    ///
    /// `movie_libraries` 只增不减，每部电影的 `SwfMovieData.data`（解压后的
    /// 完整 SWF 字节）也跟着常驻。一场战报会加载几十个 4~10MB 的特效 SWF，
    /// 这项能直接量出它们占了多少。返回 (库数, 字节数)。
    pub fn movie_resident_stats(&self) -> (usize, usize) {
        self.enter_arena(|_, gc_root, _| gc_root.library.movie_resident_stats())
    }

    /// SXDffle：回收长时间没被访问的电影解压字节。返回 (电影数, 字节)。
    ///
    /// 根 SWF（游戏本体）永远跳过：它是唯一一部「只要有进程就一定在用」的电影，
    /// `loaderInfo.bytes`、某些 `getDefinition` 兜底路径都可能回头要它，
    /// 而它只有几 MB，留着换确定性。
    /// SXDffle 0.261157：库里已 unload 的部数。
    pub fn unloaded_movie_count(&self) -> usize {
        self.enter_arena(|_, gc_root, _| gc_root.library.unloaded_movie_count())
    }

    /// SXDffle 0.261145：只逐出解压窗口，不动库表。
    pub fn evict_resident_data(&self, idle_secs: u32) -> (usize, usize) {
        self.enter_arena(|_, gc_root, _| {
            let root = gc_root.root_swf;
            gc_root
                .library
                .evict_resident_data(idle_secs, Some(root))
        })
    }

    pub fn release_cold_movie_data(&self, idle_secs: u32) -> (usize, usize) {
        self.enter_arena(|_, gc_root, _| {
            let root = gc_root.root_swf;
            gc_root
                .library
                .release_cold_movie_data(idle_secs, Some(root))
        })
    }

    /// SXDffle 0.261158：兜底 —— 不看时间戳，除根 SWF 外全部逐出解压窗口。
    ///
    /// 判据失效时的最后一道闸：调用方确认「连续多轮 idle 逐出都是 0，
    /// 但 RSS 仍然很高」才会走到这里。重放成本由 `swf_store` 的统计兜底。
    pub fn evict_all_windows(&self) -> (usize, usize) {
        self.enter_arena(|_, gc_root, _| {
            let root = gc_root.root_swf;
            gc_root.library.evict_all_windows(Some(root))
        })
    }

    /// SXDffle：对象 slots 的堆外字节（按类字段数每实例分配）。
    pub fn slot_bytes() -> (usize, usize) {
        crate::avm2::object::script_object::slot_stats()
    }

    /// SXDffle：数组的堆外元素存储字节。
    ///
    /// `Vec<Option<Value>>` 的元素缓冲不在 GcBox 里，GC 堆字节统计看不到；
    /// 43 万个 Array 若平均 150 个元素，就是 1GB 量级。
    pub fn array_bytes() -> usize {
        crate::avm2::array::array_storage_bytes()
    }

    /// SXDffle：存活字符串的真实字节。
    ///
    /// 返回 (存活自有字符串数, 字符缓冲字节)。字符缓冲是普通堆分配，
    /// 不在 GcBox 里，所以 GC 堆字节统计看不到它。
    pub fn live_strings() -> (usize, usize) {
        crate::string::live_string_stats()
    }

    /// SXDffle：GC 堆真实字节统计。
    ///
    /// 返回 (累计分配字节, 累计释放字节, 当前存活对象数)。
    /// live = alloc - free 就是 GC 堆当前实际占用，可直接和 RSS 对比，
    /// 回答"内存到底在活对象上还是在分配器碎片上"。
    pub fn heap_bytes(&self) -> (usize, usize, usize) {
        gc_arena::heap_byte_stats()
    }

    /// ScriptObject 累计创建数与字符串累计分配数（精确）。
    pub fn alloc_counters(&self) -> (usize, usize) {
        (
            crate::avm2::object::object_stats::created_total(),
            crate::string::string_alloc_total(),
        )
    }

    /// 创建次数最多的对象类型（采样估算，用于定位内存暴涨源头）。
    pub fn object_stats_top(&self, n: usize) -> Vec<(String, u64)> {
        crate::avm2::object::object_stats::snapshot_top(n)
    }

    pub fn flush_shared_objects(&mut self) {
        self.update(|context| {
            if let Some(mut avm1_activation) =
                Activation::try_from_stub(context, ActivationIdentifier::root("[Flush]"))
            {
                for so in avm1_activation.context.avm1_shared_objects.clone().values() {
                    if let Err(e) =
                        crate::avm1::globals::shared_object::flush(&mut avm1_activation, *so, &[])
                    {
                        tracing::error!("Error flushing AVM1 shared object `{:?}`: {:?}", so, e);
                    }
                }
            }

            let mut avm2_activation = Avm2Activation::from_nothing(context);
            for so in avm2_activation.context.avm2_shared_objects.clone().values() {
                if crate::avm2::globals::flash::net::shared_object::flush_impl(
                    &mut avm2_activation,
                    *so,
                    0,
                )
                .is_err()
                {
                    tracing::error!("Error flushing AVM2 shared object");
                }
            }
        });
    }

    /// Update all AVM-based timers (such as created via setInterval).
    /// Returns the approximate amount of time until the next timer tick.
    pub fn update_timers(&mut self, dt: FloatDuration) {
        // SXDffle 0.261188：顺手记下 Timer 数量（日志要用，不能事后进 arena 取）。
        let (til, n) = self.mutate_with_update_context(|context| {
            let til = Timers::update_timers(context, dt);
            (til, context.timers.num_timers())
        });
        self.time_til_next_timer = til;
        self.timer_count = n;
    }

    /// Update connected Sockets.
    pub fn update_sockets(&mut self) {
        self.mutate_with_update_context(|context| {
            Sockets::update_sockets(context);
        })
    }

    /// Update connected NetConnections.
    pub fn update_net_connections(&mut self) {
        self.mutate_with_update_context(|context| {
            NetConnections::update_connections(context);
        })
    }

    /// Returns whether this player consumes mouse wheel events.
    /// Used by web to prevent scrolling.
    pub fn should_prevent_scrolling(&mut self) -> bool {
        self.mutate_with_update_context(|context| context.avm1.has_mouse_listener())
    }

    pub fn set_external_interface_provider(
        &mut self,
        provider: Option<Box<dyn ExternalInterfaceProvider>>,
    ) {
        self.mutate_with_update_context(|context| {
            context.external_interface.set_provider(provider)
        });
    }

    pub fn call_internal_interface(
        &mut self,
        name: &str,
        args: impl IntoIterator<Item = ExternalValue>,
    ) -> ExternalValue {
        self.mutate_with_update_context(|context| {
            if let Some(callback) = context.external_interface.get_callback(name) {
                callback.call(context, name, args)
            } else {
                tracing::warn!("Calling unknown internal interface: {}", name);
                ExternalValue::Null
            }
        })
    }

    pub fn spoofed_url(&self) -> Option<&str> {
        self.spoofed_url.as_deref()
    }

    pub fn compatibility_rules(&self) -> &CompatibilityRules {
        &self.compatibility_rules
    }

    pub fn log_backend(&self) -> &dyn LogBackend {
        &*self.log
    }

    pub fn max_execution_duration(&self) -> Duration {
        self.max_execution_duration
    }

    pub fn set_max_execution_duration(&mut self, max_execution_duration: Duration) {
        self.max_execution_duration = max_execution_duration
    }

    pub fn callstack(&self) -> StaticCallstack {
        StaticCallstack {
            arena: Rc::downgrade(&self.gc_arena),
        }
    }

    /// Eagerly load any device fonts.
    /// It's preferable to use [UiBackend::load_device_font] for lazy font loading,
    /// but this is for situations where you don't know the names of the fonts you're going to register.
    pub fn register_device_font(&mut self, definition: FontDefinition<'_>) {
        self.mutate_with_update_context(|context| {
            context
                .library
                .register_device_font(context.gc(), context.renderer, definition);
        });
    }

    pub fn set_default_font(&mut self, font: DefaultFont, names: Vec<String>) {
        self.mutate_with_update_context(|context| {
            context.library.set_default_font(font, names);
        });
    }

    pub fn fetch(
        &self,
        mut request: Request,
        fetch_reason: FetchReason,
    ) -> OwnedFuture<Box<dyn SuccessResponse>, ErrorResponse> {
        match self.compatibility_rules.block_or_rewrite_swf_url(
            request.url().into(),
            UrlRewriteStage::BeforeRequest,
            fetch_reason,
        ) {
            Ok(Some(new_url)) => request.set_url(new_url),
            Ok(None) => {}
            Err(error) => return Box::pin(async move { Err(error) }),
        }

        let self_reference = self.self_reference.clone();
        let fetch = self.navigator.fetch(request);
        Box::pin(async move {
            let response = fetch.await;

            let Ok(mut response) = response else {
                return response;
            };

            let Some(player) = self_reference.upgrade() else {
                return Ok(response);
            };

            let new_url = player
                .lock()
                .unwrap()
                .compatibility_rules
                .block_or_rewrite_swf_url(
                    response.url(),
                    UrlRewriteStage::AfterResponse,
                    fetch_reason,
                )?;
            if let Some(new_url) = new_url {
                response.set_url(new_url);
            }

            Ok(response)
        })
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.flush_shared_objects();
    }
}

/// Player factory, which can be used to configure the aspects of a Ruffle player.
pub struct PlayerBuilder {
    movie: Option<SwfMovieData>,

    // Backends
    audio: Option<Box<dyn AudioBackend>>,
    log: Option<Box<dyn LogBackend>>,
    navigator: Option<Box<dyn NavigatorBackend>>,
    renderer: Option<Box<dyn RenderBackend>>,
    storage: Option<Box<dyn StorageBackend>>,
    ui: Option<Box<dyn UiBackend>>,
    video: Option<Box<dyn VideoBackend>>,
    locale: Option<Box<dyn LocaleBackend>>,

    // Notifications
    notification_sender: Option<Sender<PlayerNotification>>,

    // Misc. player configuration
    autoplay: bool,
    align: StageAlign,
    forced_align: bool,
    scale_mode: StageScaleMode,
    forced_scale_mode: bool,
    allow_fullscreen: bool,
    fullscreen: bool,
    letterbox: Letterbox,
    max_execution_duration: Duration,
    viewport_width: u32,
    viewport_height: u32,
    viewport_scale_factor: f64,
    load_behavior: LoadBehavior,
    spoofed_url: Option<String>,
    compatibility_rules: CompatibilityRules,
    gamepad_button_mapping: HashMap<GamepadButton, KeyCode>,
    player_version: Option<u8>,
    player_runtime: PlayerRuntime,
    player_mode: PlayerMode,
    quality: StageQuality,
    page_url: Option<String>,
    frame_rate: Option<f64>,
    external_interface_provider: Option<Box<dyn ExternalInterfaceProvider>>,
    fs_command_provider: Box<dyn FsCommandProvider>,
    #[cfg(feature = "known_stubs")]
    stub_report_output: Option<std::path::PathBuf>,
    avm2_optimizer_enabled: bool,
    #[cfg(feature = "default_font")]
    default_font: bool,
}

impl PlayerBuilder {
    /// Generates the base configuration for creating a player.
    ///
    /// All settings will be at their defaults, and "null" backends will be used. The settings
    /// can be changed by chaining the configuration methods.
    #[inline]
    pub fn new() -> Self {
        // SXDffle：让 gc-arena 在申请 slab 时回调我们，把 1MB slab 单列成
        // 「GC slab」标签，而不是混进当前执行阶段（AS3执行）。
        crate::alloc_tag::install_slab_hook();
        Self {
            movie: None,

            audio: None,
            log: None,
            navigator: None,
            renderer: None,
            storage: None,
            ui: None,
            video: None,
            locale: None,

            notification_sender: None,

            autoplay: false,
            align: StageAlign::default(),
            forced_align: false,
            scale_mode: StageScaleMode::default(),
            forced_scale_mode: false,
            allow_fullscreen: true,
            fullscreen: false,
            // Disable script timeout in debug builds by default.
            letterbox: Letterbox::Fullscreen,
            max_execution_duration: Duration::from_secs(if cfg!(debug_assertions) {
                u64::MAX
            } else {
                15
            }),
            viewport_width: 550,
            viewport_height: 400,
            viewport_scale_factor: 1.0,
            load_behavior: LoadBehavior::Streaming,
            spoofed_url: None,
            compatibility_rules: CompatibilityRules::default(),
            gamepad_button_mapping: HashMap::new(),
            player_version: None,
            player_runtime: PlayerRuntime::default(),
            player_mode: PlayerMode::default(),
            quality: StageQuality::High,
            page_url: None,
            frame_rate: None,
            external_interface_provider: None,
            fs_command_provider: Box::new(NullFsCommandProvider),
            #[cfg(feature = "known_stubs")]
            stub_report_output: None,
            avm2_optimizer_enabled: true,
            #[cfg(feature = "default_font")]
            default_font: true,
        }
    }

    /// Configures the player to play an already-loaded movie.
    #[inline]
    pub fn with_movie(mut self, movie: SwfMovieData) -> Self {
        self.movie = Some(movie);
        self
    }

    /// Sets the audio backend of the player.
    #[inline]
    pub fn with_audio(mut self, audio: impl 'static + AudioBackend) -> Self {
        self.audio = Some(Box::new(audio));
        self
    }

    /// Sets the audio backend of the player.
    #[inline]
    pub fn with_boxed_audio(mut self, audio: Box<dyn AudioBackend>) -> Self {
        self.audio = Some(audio);
        self
    }

    /// Sets the logging backend of the player.
    #[inline]
    pub fn with_log(mut self, log: impl 'static + LogBackend) -> Self {
        self.log = Some(Box::new(log));
        self
    }

    /// Sets the navigator backend of the player.
    #[inline]
    pub fn with_navigator(mut self, navigator: impl 'static + NavigatorBackend) -> Self {
        self.navigator = Some(Box::new(navigator));
        self
    }

    /// Sets the rendering backend of the player.
    #[inline]
    pub fn with_renderer(mut self, renderer: impl 'static + RenderBackend) -> Self {
        self.renderer = Some(Box::new(renderer));
        self
    }

    /// Sets the rendering backend of the player.
    #[inline]
    pub fn with_boxed_renderer(mut self, renderer: Box<dyn RenderBackend>) -> Self {
        self.renderer = Some(renderer);
        self
    }

    /// Sets the storage backend of the player.
    #[inline]
    pub fn with_storage(mut self, storage: Box<dyn StorageBackend>) -> Self {
        self.storage = Some(storage);
        self
    }

    /// Sets the UI backend of the player.
    #[inline]
    pub fn with_ui(mut self, ui: impl 'static + UiBackend) -> Self {
        self.ui = Some(Box::new(ui));
        self
    }

    /// Sets the video backend of the player.
    #[inline]
    pub fn with_video(mut self, video: impl 'static + VideoBackend) -> Self {
        self.video = Some(Box::new(video));
        self
    }

    /// Sets the locale backend of the player.
    #[inline]
    pub fn with_locale(mut self, locale: impl 'static + LocaleBackend) -> Self {
        self.locale = Some(Box::new(locale));
        self
    }

    /// Sets the channel for player notifications.
    #[inline]
    pub fn with_notification_sender(mut self, sender: Sender<PlayerNotification>) -> Self {
        self.notification_sender = Some(sender);
        self
    }

    /// Sets the stage scale mode and optionally prevents movies from changing it.
    #[inline]
    pub fn with_align(mut self, align: StageAlign, force: bool) -> Self {
        self.align = align;
        self.forced_align = force;
        self
    }

    /// Sets whether the movie will start playing immediately upon load.
    #[inline]
    pub fn with_autoplay(mut self, autoplay: bool) -> Self {
        self.autoplay = autoplay;
        self
    }

    /// Sets the letterbox setting for the player.
    #[inline]
    pub fn with_letterbox(mut self, letterbox: Letterbox) -> Self {
        self.letterbox = letterbox;
        self
    }

    /// Sets the maximum execution time of ActionScript code.
    #[inline]
    pub fn with_max_execution_duration(mut self, duration: Duration) -> Self {
        self.max_execution_duration = duration;
        self
    }

    /// Sets the dimensions of the stage.
    #[inline]
    pub fn with_viewport_dimensions(
        mut self,
        width: u32,
        height: u32,
        dpi_scale_factor: f64,
    ) -> Self {
        self.viewport_width = width;
        self.viewport_height = height;
        self.viewport_scale_factor = dpi_scale_factor;
        self
    }

    /// Sets the stage scale mode and optionally prevents movies from changing it.
    #[inline]
    pub fn with_scale_mode(mut self, scale: StageScaleMode, force: bool) -> Self {
        self.scale_mode = scale;
        self.forced_scale_mode = force;
        self
    }

    /// Sets whether the stage is fullscreen.
    pub fn with_fullscreen(mut self, fullscreen: bool) -> Self {
        self.fullscreen = fullscreen;
        self
    }

    /// Sets the default stage quality
    pub fn with_quality(mut self, quality: StageQuality) -> Self {
        self.quality = quality;
        self
    }

    /// Configures how the root movie should be loaded.
    pub fn with_load_behavior(mut self, load_behavior: LoadBehavior) -> Self {
        self.load_behavior = load_behavior;
        self
    }

    /// Sets the root SWF URL provided to ActionScript.
    pub fn with_spoofed_url(mut self, url: Option<String>) -> Self {
        self.spoofed_url = url;
        self
    }

    /// Sets the compatibility rules to use with this movie.
    pub fn with_compatibility_rules(mut self, compatibility_rules: CompatibilityRules) -> Self {
        self.compatibility_rules = compatibility_rules;
        self
    }

    /// Configures the target player version.
    pub fn with_player_version(mut self, version: Option<u8>) -> Self {
        self.player_version = version;
        self
    }

    /// Configures the player runtime (default is `PlayerRuntime::FlashPlayer`)
    pub fn with_player_runtime(mut self, runtime: PlayerRuntime) -> Self {
        self.player_runtime = runtime;
        self
    }

    /// Configures the player mode (default is `PlayerMode::Release`)
    pub fn with_player_mode(mut self, mode: PlayerMode) -> Self {
        self.player_mode = mode;
        self
    }

    // Configure the embedding page's URL (if applicable)
    pub fn with_page_url(mut self, page_url: Option<String>) -> Self {
        self.page_url = page_url;
        self
    }

    /// Sets and locks the player's frame rate. If None is provided, this has no effect.
    pub fn with_frame_rate(mut self, frame_rate: Option<f64>) -> Self {
        self.frame_rate = frame_rate;
        self
    }

    /// Adds an External Interface provider for movies to communicate with
    pub fn with_external_interface(mut self, provider: Box<dyn ExternalInterfaceProvider>) -> Self {
        self.external_interface_provider = Some(provider);
        self
    }

    /// Adds an FSCommand implementation for movies to communicate with
    pub fn with_fs_commands(mut self, provider: Box<dyn FsCommandProvider>) -> Self {
        self.fs_command_provider = provider;
        self
    }

    pub fn with_gamepad_button_mapping(mut self, mapping: HashMap<GamepadButton, KeyCode>) -> Self {
        self.gamepad_button_mapping = mapping;
        self
    }

    #[cfg(feature = "known_stubs")]
    /// Sets the output path for the stub report. When set, the player
    /// will write the report to this path and exit the process.
    pub fn with_stub_report_output(mut self, output: std::path::PathBuf) -> Self {
        self.stub_report_output = Some(output);
        self
    }

    pub fn with_avm2_optimizer_enabled(mut self, value: bool) -> Self {
        self.avm2_optimizer_enabled = value;
        self
    }

    #[cfg(feature = "default_font")]
    pub fn with_default_font(mut self, value: bool) -> Self {
        self.default_font = value;
        self
    }

    fn create_gc_root<'gc>(
        gc_context: &'gc Mutation<'gc>,
        player_version: u8,
        player_runtime: PlayerRuntime,
        fullscreen: bool,
        external_interface_provider: Option<Box<dyn ExternalInterfaceProvider>>,
        fs_command_provider: Box<dyn FsCommandProvider>,
    ) -> GcRoot<'gc> {
        let mut interner = AvmStringInterner::new(gc_context);
        let (avm1, avm2) = {
            // SAFETY: Extending this borrow to `'gc` is sound, as the result of this
            // block implements `Collect`, preventing any `&'gc _` outliving it.
            let interner: &'gc mut _ = unsafe { &mut *(&mut interner as *mut _) };
            let mut init = StringContext::from_parts(gc_context, interner);
            (
                Avm1::new(&mut init, player_version),
                Avm2::new(&mut init, player_version, player_runtime),
            )
        };

        let fake_movie = SwfMovie::new(gc_context, SwfMovieData::empty(player_version, None));

        let data = GcRootData {
            audio_manager: AudioManager::new(),
            action_queue: ActionQueue::new(),
            avm1,
            avm2,
            interner,
            current_context_menu: None,
            drag_object: None,
            external_interface: ExternalInterface::new(
                external_interface_provider,
                fs_command_provider,
            ),
            library: Library::empty(),
            load_manager: LoadManager::new(),
            mouse_data: MouseData {
                custom_cursors: FnvHashSet::default(),
                current_custom_cursor: None,
                hovered: None,
                pressed: None,
                right_pressed: None,
                middle_pressed: None,
                forced_cursor: None,
                updating_drop_target: false,
            },
            avm1_shared_objects: HashMap::new(),
            avm2_shared_objects: HashMap::new(),
            stage: Stage::empty(gc_context, fullscreen, fake_movie),
            root_swf: fake_movie,
            timers: Timers::new(),
            unbound_text_fields: Vec::new(),
            stream_manager: StreamManager::new(),
            sockets: Sockets::empty(),
            net_connections: NetConnections::default(),
            local_connections: LocalConnections::empty(),
            orphan_manager: OrphanManager::default(),
            dynamic_root: DynamicRootSet::new(gc_context),
            post_frame_callbacks: Vec::new(),
        };

        GcRoot {
            avm2_callstack: data.avm2.call_stack(),
            data: GcRefLock::new(gc_context, data.into()),
        }
    }

    /// Builds the player, wiring up the backends and configuring the specified settings.
    pub fn build(self) -> Arc<Mutex<Player>> {
        use crate::backend::*;
        use ruffle_video::null;
        let audio = self
            .audio
            .unwrap_or_else(|| Box::new(audio::NullAudioBackend::new()));
        let log = self
            .log
            .unwrap_or_else(|| Box::new(log::NullLogBackend::new()));
        let navigator = self
            .navigator
            .unwrap_or_else(|| Box::new(navigator::NullNavigatorBackend::new()));
        let renderer = self.renderer.unwrap_or_else(|| {
            Box::new(NullRenderer::new(ViewportDimensions {
                width: self.viewport_width,
                height: self.viewport_height,
                scale_factor: self.viewport_scale_factor,
            }))
        });
        let storage = self
            .storage
            .unwrap_or_else(|| Box::new(storage::MemoryStorageBackend::new()));
        let ui = self
            .ui
            .unwrap_or_else(|| Box::new(ui::NullUiBackend::new()));
        let video = self
            .video
            .unwrap_or_else(|| Box::new(null::NullVideoBackend::new()));
        let locale = self
            .locale
            .unwrap_or_else(|| Box::new(locale::DefaultLocaleBackend::new()));

        let player_version = self.player_version.unwrap_or(DEFAULT_PLAYER_VERSION);
        let language = ui.language();

        // Instantiate the player.
        let frame_rate = self.frame_rate.unwrap_or(12.0);
        let forced_frame_rate = self.frame_rate.is_some();
        let player = Arc::new_cyclic(|self_ref| {
            Mutex::new(Player {
                // Backends
                audio,
                log,
                navigator,
                renderer,
                storage,
                ui,
                video,
                locale,

                // SWF info
                current_frame: None,

                // Timing
                frame_rate,
                forced_frame_rate,
                frame_phase: Default::default(),
                frame_accumulator: FloatDuration::ZERO,
                recent_run_frame_timings: VecDeque::with_capacity(10),
                start_time: Instant::now(),
                time_offset: 0,
                time_til_next_timer: None,
                timer_count: 0,
                max_execution_duration: self.max_execution_duration,
                actions_since_timeout_check: 0,

                // Input
                input: InputManager::new(self.gamepad_button_mapping),
                mouse_in_stage: true,
                mouse_position: Point::ZERO,
                mouse_cursor: MouseCursor::Arrow,
                mouse_cursor_needs_check: false,

                // Misc. state
                // TODO: AVM1 and AVM2 use separate RNGs (though algorithm is same), so this is technically incorrect.
                // See: https://github.com/ruffle-rs/ruffle/issues/20244
                rng: AvmRng::default(),
                system: SystemProperties::new(language),
                page_url: self.page_url.clone(),
                transform_stack: TransformStack::new(),
                instance_counter: 0,
                player_version,
                player_runtime: self.player_runtime,
                player_mode: self.player_mode,
                run_state: if self.autoplay {
                    RunState::Playing
                } else {
                    RunState::Suspended
                },
                needs_render: true,
                self_reference: self_ref.clone(),
                load_behavior: self.load_behavior,
                spoofed_url: self.spoofed_url.clone(),
                compatibility_rules: self.compatibility_rules.clone(),
                stub_tracker: StubCollection::new(),
                notification_sender: self.notification_sender,
                #[cfg(feature = "egui")]
                debug_ui: Default::default(),

                // GC data
                gc_arena: Rc::new(RefCell::new({
                    let arena = GcArena::new(|gc_context| {
                        Self::create_gc_root(
                            gc_context,
                            player_version,
                            self.player_runtime,
                            self.fullscreen,
                            self.external_interface_provider,
                            self.fs_command_provider,
                        )
                    });
                    // ---- GC 节奏调整（SXDffle）----
                    //
                    // gc-arena 默认是"低延迟"配置：mark_factor=0.1、
                    // keep_factor=0.05，即每分配一份内存只做 1/10 的标记工作。
                    // 页游每帧会 new 几千个临时对象（特效/战报/文本），
                    // 回收速度长期跟不上分配速度，已死对象就堆在堆里 ——
                    // 实测 300 万个 Gc 里很大一部分是"待 sweep"。
                    //
                    // 把工作因子提高 5~10 倍：一轮 GC 完成得更快，
                    // 内存峰值下降；代价是每帧多花一点 CPU（实测可接受）。
                    arena.metrics().set_pacing(gc_arena::metrics::Pacing {
                        // 实测看战报时每帧会 new 12 万个对象，0.6 的回收速率
                        // 仍然追不上（55 帧堆了 663 万个）。这里再提一档：
                        // 目标是"回收速度 ≥ 分配速度"，代价是每帧多花 CPU。
                        mark_factor: 2.0,
                        trace_factor: 2.5,
                        keep_factor: 1.5,
                        drop_factor: 1.5,
                        free_factor: 1.5,
                        ..gc_arena::metrics::Pacing::DEFAULT
                    });
                    arena
                })),
            })
        });

        // Finalize configuration and load the movie.
        let mut player_lock = player.lock().unwrap();

        #[cfg(feature = "default_font")]
        if self.default_font {
            use crate::font::FontFileData;
            use flate2::read::DeflateDecoder;
            use std::io::Read;

            let mut data = Vec::new();
            let mut decoder = DeflateDecoder::new(FALLBACK_DEVICE_FONT);
            decoder
                .read_to_end(&mut data)
                .expect("default font decompression must succeed");

            player_lock.register_device_font(FontDefinition::FontFile {
                name: "Noto Sans".into(),
                is_bold: false,
                is_italic: false,
                data: FontFileData::new(data),
                index: 0,
            });

            player_lock.set_default_font(DefaultFont::Sans, vec!["Noto Sans".to_string()]);
            player_lock.set_default_font(DefaultFont::Serif, vec!["Noto Sans".to_string()]);
            player_lock.set_default_font(DefaultFont::Typewriter, vec!["Noto Sans".to_string()]);
            player_lock.set_default_font(
                DefaultFont::JapaneseGothicMono,
                vec!["Noto Sans".to_string()],
            );
            player_lock
                .set_default_font(DefaultFont::JapaneseGothic, vec!["Noto Sans".to_string()]);
            player_lock
                .set_default_font(DefaultFont::JapaneseMincho, vec!["Noto Sans".to_string()]);
        }

        player_lock.mutate_with_update_context(|context| {
            if !self.avm2_optimizer_enabled {
                tracing::warn!(
                    "AVM2 optimizer disabled, some bytecode verification will be missing"
                );
            }

            context
                .avm2
                .set_optimizer_enabled(self.avm2_optimizer_enabled);
            Avm1::load_player_globals(context);
            Avm2::load_player_globals(context);

            let stage = context.stage;
            stage.set_align(context, self.align);
            stage.set_forced_align(self.forced_align);
            stage.set_scale_mode(context, self.scale_mode, false);
            stage.set_forced_scale_mode(self.forced_scale_mode);
            stage.set_allow_fullscreen(self.allow_fullscreen);
            stage.post_instantiation(context, None, Instantiator::Movie, false);
            stage.build_matrices(context);
            #[cfg(feature = "known_stubs")]
            if let Some(stub_path) = self.stub_report_output {
                crate::avm2::specification::capture_specification(context, &stub_path);
            }
        });
        player_lock.audio.set_frame_rate(frame_rate);
        player_lock.set_letterbox(self.letterbox);
        player_lock.set_quality(self.quality);
        player_lock.set_viewport_dimensions(ViewportDimensions {
            width: self.viewport_width,
            height: self.viewport_height,
            scale_factor: self.viewport_scale_factor,
        });
        if let Some(mut movie) = self.movie {
            if let Some(url) = self.spoofed_url.clone() {
                movie.set_url(url);
            }
            player_lock.mutate_with_update_context(|context| {
                context.set_root_movie(movie);
            });
        }
        drop(player_lock);
        player
    }
}

impl Default for PlayerBuilder {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Collect)]
#[collect(no_drop)]
pub struct DragObject<'gc> {
    /// The display object being dragged.
    pub display_object: DisplayObject<'gc>,

    /// The last seen mouse position.
    #[collect(require_static)]
    pub last_mouse_position: Point<Twips>,

    /// Whether the dragged object is locked to the center of the mouse position, or locked to the
    /// point where the user first clicked it.
    #[collect(require_static)]
    pub lock_center: bool,

    /// The bounding rectangle where the clip will be maintained.
    #[collect(require_static)]
    pub constraint: Rectangle<Twips>,
}

fn run_mouse_pick<'gc>(
    context: &mut UpdateContext<'gc>,
    require_button_mode: bool,
) -> Option<InteractiveObject<'gc>> {
    context.stage.iter_render_list().rev().find_map(|level| {
        level.as_interactive().and_then(|l| {
            if l.as_displayobject().movie().is_action_script_3() {
                let pick = l
                    .mouse_pick_avm2(context, *context.mouse_position, require_button_mode)
                    .combine_with_parent(context.stage.into());

                if let Avm2MousePick::Hit(target) = pick {
                    if target == context.stage.into() {
                        // The caller does not expect the stage to be the target, instead return
                        // None. We can end up here because the root objects of stages and
                        // loaders do not accept hit events. (handled by combine_with_parent)
                        return None;
                    }
                    Some(target)
                } else {
                    None
                }
            } else {
                l.mouse_pick_avm1(context, *context.mouse_position, require_button_mode)
            }
        })
    })
}

#[cfg_attr(feature = "clap", derive(clap::ValueEnum))]
#[derive(Default, Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Deserialize))]
pub enum PlayerRuntime {
    #[default]
    FlashPlayer,
    AIR,
}

impl fmt::Display for PlayerRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            PlayerRuntime::AIR => "air",
            PlayerRuntime::FlashPlayer => "flash_player",
        })
    }
}

pub struct ParseEnumError;

impl FromStr for PlayerRuntime {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let player_runtime = match s {
            "air" => PlayerRuntime::AIR,
            "flash_player" => PlayerRuntime::FlashPlayer,
            _ => return Err(ParseEnumError),
        };
        Ok(player_runtime)
    }
}

#[derive(Default, Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Deserialize))]
pub enum PlayerMode {
    /// Represents the release version of Flash Player, i.e. flashplayer.
    #[default]
    Release,

    /// Represents the debug version of Flash Player, i.e. flashplayerdebugger.
    Debug,
}

/// 内测魔改版：对象布局尺寸（诊断用）。
///
/// 动态属性表与绑定方法表改为惰性分配后，单个对象的固定开销直接决定
/// 百万级对象堆的下限；把尺寸打进启动日志，便于回归时对比。
pub fn object_layout_report() -> String {
    format!(
        "ScriptObjectData={}B ArrayObjectData={}B",
        std::mem::size_of::<crate::avm2::object::script_object::ScriptObjectData<'static>>(),
        std::mem::size_of::<crate::avm2::object::array_object::ArrayObjectData<'static>>(),
    )
}
