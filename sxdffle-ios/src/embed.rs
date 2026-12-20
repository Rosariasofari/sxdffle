//! SXDffle iOS 内嵌 Flash 宿主（GPU 线 / wgpu Metal）
//!
//! 与 Android `sxdffle/src/embed.rs` 同构：
//!   · 独立渲染线程驱动 Player::tick / render / present；
//!   · 渲染目标为 Swift 传入的 `CAMetalLayer`（wgpu SurfaceTargetUnsafe::CoreAnimationLayer）；
//!   · 字体走 iOS 系统字体链，音频走 cpal（CoreAudio），网络走同一套 ruffle_frontend_utils；
//!   · 其余宿主能力（ExternalInterface / 存储 / 视频 / 日志）与 Android 线保持一致。

use std::ffi::c_void;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use ruffle_common::duration::FloatDuration;
use ruffle_core::backend::audio::NullAudioBackend;
use ruffle_core::backend::navigator::{OwnedFuture, SocketMode};
use ruffle_core::config::Letterbox;
use ruffle_core::context::UpdateContext;
use ruffle_core::events::{MouseButton, MouseWheelDelta, PlayerEvent};
use ruffle_core::external::{ExternalInterfaceProvider, Value as ExternalValue};
use ruffle_core::font::DefaultFont;
use ruffle_core::{Player, PlayerBuilder, ViewportDimensions};
use ruffle_frontend_utils::backends::audio::CpalAudioBackend;
use ruffle_frontend_utils::backends::navigator::{ExternalNavigatorBackend, FutureSpawner};
use ruffle_frontend_utils::backends::storage::DiskStorageBackend;
use ruffle_frontend_utils::content::{ContentDescriptor, PlayingContent};
use ruffle_render_wgpu::backend::WgpuRenderBackend;
use ruffle_render_wgpu::target::SwapChainTarget;
use url::Url;

use crate::navigator::IosNavigatorInterface;
use crate::trace::FileLogBackend;
use crate::ui::IosUiBackend;

/// 裸指针包装：CAMetalLayer 指针只在渲染线程上创建 wgpu surface 时使用一次。
#[derive(Copy, Clone)]
struct LayerPtr(*mut c_void);
unsafe impl Send for LayerPtr {}

// 状态码（Swift 侧轮询）
pub const STATUS_INIT: i32 = 0;
pub const STATUS_RUNNING: i32 = 1;
pub const STATUS_FAILED: i32 = 2;
pub const STATUS_STOPPED: i32 = 3;

// 触摸阶段（Swift 侧常量一致）
pub const PHASE_DOWN: u8 = 0;
pub const PHASE_MOVE: u8 = 1;
pub const PHASE_UP: u8 = 2;

// ---------------------------------------------------------------------------
// 0.1.2：内存管理（对齐 Android GPU 线）
// ---------------------------------------------------------------------------

/// 当前进程常驻内存（MB）。iOS 取 mach_task_basic_info.resident_size；其他平台返回 0。
fn rss_mb() -> u64 {
    #[cfg(target_os = "ios")]
    unsafe {
        let mut info: libc::mach_task_basic_info = std::mem::zeroed();
        let mut count: libc::mach_msg_type_number_t = libc::MACH_TASK_BASIC_INFO_COUNT;
        let kr = libc::task_info(
            libc::mach_task_self(),
            libc::MACH_TASK_BASIC_INFO as libc::task_flavor_t,
            &mut info as *mut _ as libc::task_info_t,
            &mut count,
        );
        if kr == 0 {
            (info.resident_size / (1024 * 1024)) as u64
        } else {
            0
        }
    }
    #[cfg(not(target_os = "ios"))]
    {
        0
    }
}

/// App 还能用的内存（MB），来自 os_proc_available_memory（iOS 13+）；其他平台 0。
fn avail_mb() -> u64 {
    #[cfg(target_os = "ios")]
    unsafe {
        extern "C" {
            fn os_proc_available_memory() -> usize;
        }
        (os_proc_available_memory() / (1024 * 1024)) as u64
    }
    #[cfg(not(target_os = "ios"))]
    {
        0
    }
}

/// 内核口径的 phys_footprint（MB）—— Jetsam 就是按这个数杀进程的。
/// 返回 (phys_footprint, internal, compressed)；非 iOS 全 0。
fn footprint_mb() -> (u64, u64, u64) {
    #[cfg(target_os = "ios")]
    unsafe {
        #[repr(C)]
        struct TaskVmInfoHead {
            virtual_size: u64,
            region_count: i32,
            page_size: i32,
            resident_size: u64,
            resident_size_peak: u64,
            device: u64,
            device_peak: u64,
            internal: u64,
            internal_peak: u64,
            external: u64,
            external_peak: u64,
            reusable: u64,
            reusable_peak: u64,
            purgeable_volatile_pmap: u64,
            purgeable_volatile_resident: u64,
            purgeable_volatile_virtual: u64,
            compressed: u64,
            compressed_peak: u64,
            compressed_lifetime: u64,
            phys_footprint: u64,
        }
        let mut info: TaskVmInfoHead = std::mem::zeroed();
        let mut count: libc::mach_msg_type_number_t =
            (std::mem::size_of::<TaskVmInfoHead>() / 4) as libc::mach_msg_type_number_t;
        let kr = libc::task_info(
            libc::mach_task_self(),
            22, // TASK_VM_INFO
            &mut info as *mut _ as libc::task_info_t,
            &mut count,
        );
        if kr == 0 {
            (
                info.phys_footprint / (1024 * 1024),
                info.internal / (1024 * 1024),
                info.compressed / (1024 * 1024),
            )
        } else {
            (0, 0, 0)
        }
    }
    #[cfg(not(target_os = "ios"))]
    {
        (0, 0, 0)
    }
}

/// mimalloc v3 选项编号（与 Android GPU 线一致；libmimalloc-sys 0.1.49 内置 v3）。
mod mi_opt {
    pub const PURGE_DELAY: i32 = 15;
    pub const ARENA_PURGE_MULT: i32 = 24;
    pub const PAGE_RECLAIM_ON_FREE: i32 = 35;
}

/// 关闭 mimalloc 的延迟归还（Android GPU 线同款，幂等）。
fn configure_mimalloc() {
    use std::sync::atomic::{AtomicBool, Ordering};
    static DONE: AtomicBool = AtomicBool::new(false);
    if DONE.swap(true, Ordering::Relaxed) {
        return;
    }
    unsafe {
        let delay = libmimalloc_sys::mi_option_get(mi_opt::PURGE_DELAY);
        let mult = libmimalloc_sys::mi_option_get(mi_opt::ARENA_PURGE_MULT);
        let reclaim = libmimalloc_sys::mi_option_get(mi_opt::PAGE_RECLAIM_ON_FREE);
        if delay != 1000 || mult != 1 || reclaim != 0 {
            log::warn!(
                "SXDffle iOS mimalloc: 选项编号校验失败（purge_delay={} / arena_mult={} / reclaim={}，期望 1000/1/0），跳过调参",
                delay,
                mult,
                reclaim
            );
            return;
        }
        libmimalloc_sys::mi_option_set(mi_opt::PURGE_DELAY, 0);
        libmimalloc_sys::mi_option_set(mi_opt::ARENA_PURGE_MULT, 1);
        libmimalloc_sys::mi_option_set(mi_opt::PAGE_RECLAIM_ON_FREE, 1);
        log::info!(
            "SXDffle iOS mimalloc: purge_delay {}→0ms · arena_purge_mult {}→1 · page_reclaim_on_free {}→1",
            delay,
            mult,
            reclaim
        );
    }
}

#[derive(Copy, Clone, Eq, PartialEq)]
pub(crate) struct PlayerId(pub(crate) i64);

impl PlayerId {
    pub(crate) fn new() -> Self {
        static NEXT: AtomicI64 = AtomicI64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        assert!(id >= 0, "PlayerId overflowed!");
        Self(id)
    }
}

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
            log::warn!("SXDffle iOS: 跨线程丢弃引擎任务，已泄漏以避免 panic");
        }
    }
}

impl PlayerRunnable {
    pub(crate) fn from_runnable(runnable: async_task::Runnable<PlayerId>) -> Self {
        Self {
            runnable: Some(runnable),
            spawn_thread: std::thread::current().id(),
        }
    }

    pub(crate) fn run(mut self) {
        if let Some(r) = self.runnable.take() {
            r.run();
        }
    }
}

// ---------------------------------------------------------------------------
// 启动参数
// ---------------------------------------------------------------------------

#[derive(Clone, serde::Deserialize)]
pub struct EmbedConfig {
    pub swf_url: String,
    #[serde(default)]
    pub referer: String,
    #[serde(default)]
    pub cookie: String,
    #[serde(default)]
    pub flash_vars: String,
    pub storage_dir: String,
    #[serde(default)]
    pub trace_output: Option<String>,
    #[serde(default)]
    pub log_path: String,
    #[serde(default)]
    pub viewport_scale: f64,
    #[serde(default)]
    pub stage_w: u32,
    #[serde(default)]
    pub stage_h: u32,
    #[serde(default = "default_true")]
    pub audio: bool,
    #[serde(default = "default_true")]
    pub external: bool,
}

fn default_true() -> bool {
    true
}

impl EmbedConfig {
    /// 与 Flash Player 一致的 flashvars 解析：按 `&` 切分并做 URL 解码。
    fn parameters(&self) -> Vec<(String, String)> {
        url::form_urlencoded::parse(self.flash_vars.as_bytes())
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect()
    }

    fn scale(&self) -> f64 {
        if self.viewport_scale > 0.0 {
            self.viewport_scale
        } else {
            1.0
        }
    }
}

// ---------------------------------------------------------------------------
// 会话句柄
// ---------------------------------------------------------------------------

pub struct EmbedSession {
    tx: Sender<EmbedMsg>,
    status: Arc<AtomicI32>,
    frames: Arc<AtomicU64>,
    finished: Arc<AtomicBool>,
    join: Mutex<Option<thread::JoinHandle<()>>>,
}

impl EmbedSession {
    pub fn status(&self) -> i32 {
        self.status.load(Ordering::Relaxed)
    }

    pub fn frame_count(&self) -> u64 {
        self.frames.load(Ordering::Relaxed)
    }

    fn send(&self, msg: EmbedMsg) {
        let _ = self.tx.send(msg);
    }

    /// 停止并等待渲染线程退出（最多等 8 秒；旧 player 实测要 3.5 秒才释放）。
    pub fn stop(&self) {
        self.send(EmbedMsg::Stop);
        let deadline = Instant::now() + Duration::from_millis(8000);
        while !self.finished.load(Ordering::Relaxed) {
            if Instant::now() >= deadline {
                log::error!("SXDffle iOS: 渲染线程 8s 内未退出，放弃 join");
                if let Ok(mut g) = self.join.lock() {
                    let _ = g.take();
                }
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        if let Ok(mut g) = self.join.lock() {
            if let Some(h) = g.take() {
                let _ = h.join();
            }
        }
    }

    pub fn resize(&self, width: u32, height: u32) {
        self.send(EmbedMsg::Resize { width, height });
    }

    pub fn touch(&self, phase: u8, x: f32, y: f32) {
        self.send(EmbedMsg::Touch {
            phase,
            x: x as f64,
            y: y as f64,
        });
    }

    pub fn scroll(&self, dy: f32) {
        self.send(EmbedMsg::Scroll { dy: dy as f64 });
    }

    pub fn key(&self, down: bool, tag: String) {
        self.send(EmbedMsg::Key { down, tag });
    }

    pub fn set_zoom(&self, zoom: f32) {
        self.send(EmbedMsg::SetZoom(zoom as f64));
    }

    pub fn set_stage_size(&self, w: u32, h: u32) {
        self.send(EmbedMsg::SetStageSize(w, h));
    }

    pub fn set_render_paused(&self, paused: bool) {
        self.send(EmbedMsg::SetRenderPaused(paused));
    }

    pub fn trim_memory_now(&self) {
        self.send(EmbedMsg::TrimMemory);
    }

    /// 网页 JS → SWF ExternalInterface 回调（同步等待最多 300ms）。
    pub fn external_call(&self, name: String, args: String) -> String {
        let (reply, rx) = channel();
        self.send(EmbedMsg::ExternalCallSync { name, args, reply });
        rx.recv_timeout(Duration::from_millis(300))
            .unwrap_or_else(|_| "null".to_string())
    }
}

impl Drop for EmbedSession {
    fn drop(&mut self) {
        self.stop();
    }
}

enum EmbedMsg {
    Task(PlayerRunnable),
    Touch { phase: u8, x: f64, y: f64 },
    Scroll { dy: f64 },
    Key { down: bool, tag: String },
    Resize { width: u32, height: u32 },
    SetZoom(f64),
    SetStageSize(u32, u32),
    SetRenderPaused(bool),
    ExternalCall { name: String, args: String },
    ExternalCallSync { name: String, args: String, reply: Sender<String> },
    TrimMemory,
    Stop,
}

// ---------------------------------------------------------------------------
// ExternalInterface
// ---------------------------------------------------------------------------

struct HostExternalInterface;

fn should_log_external(name: &str) -> bool {
    use std::collections::HashMap;
    use std::sync::OnceLock;

    static LAST: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    let map = LAST.get_or_init(|| Mutex::new(HashMap::new()));
    let Ok(mut guard) = map.lock() else {
        return true;
    };
    let now = Instant::now();
    match guard.get(name) {
        Some(t) if now.duration_since(*t) < Duration::from_secs(5) => false,
        _ => {
            guard.insert(name.to_string(), now);
            true
        }
    }
}

impl ExternalInterfaceProvider for HostExternalInterface {
    fn call_method(
        &self,
        _context: &mut UpdateContext<'_>,
        name: &str,
        args: &[ExternalValue],
    ) -> ExternalValue {
        if should_log_external(name) {
            log::info!(
                "SXDffle iOS: ExternalInterface.call({}, {} 个参数) -> undefined",
                name,
                args.len()
            );
        }
        ExternalValue::Undefined
    }

    fn on_callback_available(&self, name: &str) {
        log::info!("SXDffle iOS: 已注册回调 {}", name);
    }

    fn get_id(&self) -> Option<String> {
        Some("sxdffle".to_string())
    }
}

fn parse_external_args(json: &str) -> Vec<ExternalValue> {
    fn conv(v: serde_json::Value) -> ExternalValue {
        match v {
            serde_json::Value::Null => ExternalValue::Null,
            serde_json::Value::Bool(b) => ExternalValue::Bool(b),
            serde_json::Value::Number(n) => ExternalValue::Number(n.as_f64().unwrap_or(0.0)),
            serde_json::Value::String(s) => ExternalValue::String(s),
            serde_json::Value::Array(a) => {
                ExternalValue::List(a.into_iter().map(conv).collect())
            }
            serde_json::Value::Object(o) => {
                ExternalValue::Object(o.into_iter().map(|(k, v)| (k, conv(v))).collect())
            }
        }
    }
    match serde_json::from_str::<serde_json::Value>(json) {
        Ok(serde_json::Value::Array(items)) => items.into_iter().map(conv).collect(),
        _ => Vec::new(),
    }
}

fn external_to_json(v: &ExternalValue) -> serde_json::Value {
    match v {
        ExternalValue::Undefined | ExternalValue::Null => serde_json::Value::Null,
        ExternalValue::Bool(b) => serde_json::Value::Bool(*b),
        ExternalValue::Number(n) => serde_json::Number::from_f64(*n)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        ExternalValue::String(s) => serde_json::Value::String(s.clone()),
        ExternalValue::List(l) => {
            serde_json::Value::Array(l.iter().map(external_to_json).collect())
        }
        ExternalValue::Object(o) => serde_json::Value::Object(
            o.iter().map(|(k, v)| (k.clone(), external_to_json(v))).collect(),
        ),
    }
}

// ---------------------------------------------------------------------------
// 异步任务调度
// ---------------------------------------------------------------------------

struct EmbedExecutor {
    tx: Sender<EmbedMsg>,
    player_id: PlayerId,
}

impl<E: std::error::Error + 'static> FutureSpawner<E> for EmbedExecutor {
    fn spawn(&self, future: OwnedFuture<(), E>) {
        let future = async {
            if let Err(e) = future.await {
                log::error!("SXDffle iOS 异步错误: {}", e);
            }
        };

        let tx = self.tx.clone();
        let scheduler = move |task: async_task::Runnable<PlayerId>| {
            let _ = tx.send(EmbedMsg::Task(PlayerRunnable::from_runnable(task)));
        };

        let (runnable, task) = async_task::Builder::new()
            .metadata(self.player_id)
            .spawn_local(|_| future, scheduler);
        task.detach();
        runnable.schedule();
    }
}

// ---------------------------------------------------------------------------
// 启动入口
// ---------------------------------------------------------------------------

/// 0.1.5：给 Swift 内存 HUD 用（C ABI 经 lib.rs 导出）。
pub fn mem_rss_mb() -> u32 {
    rss_mb().min(u32::MAX as u64) as u32
}

pub fn mem_avail_mb() -> u32 {
    avail_mb().min(u32::MAX as u64) as u32
}

/// 0.1.18：同一时刻只允许一个引擎线程。
///
/// 0.1.17 日志：关闭内嵌时 sxd_embed_stop 等 2 秒就放弃 join，而旧 player 实际要
/// 3.5 秒才释放（17:11:12 停止 → 17:11:15 才 "player 已释放"）；期间再开新内嵌
/// 就会出现两个引擎同时存在（双份内存）。这里让新 start 最多等旧线程 8 秒。
static ENGINE_ACTIVE: AtomicBool = AtomicBool::new(false);

pub fn start(config: EmbedConfig, layer: *mut c_void, width: u32, height: u32) -> Box<EmbedSession> {
    configure_mimalloc();
    // 等上一个引擎线程完全退出（最多 8 秒）
    let wait_until = Instant::now() + Duration::from_secs(8);
    while ENGINE_ACTIVE.load(Ordering::Acquire) {
        if Instant::now() >= wait_until {
            log::error!("SXDffle iOS embed: 上一个引擎线程 8 秒内未退出，仍继续启动（可能短暂重叠）");
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    ENGINE_ACTIVE.store(true, Ordering::Release);
    let layer = LayerPtr(layer);
    let (tx, rx) = channel();
    let status = Arc::new(AtomicI32::new(STATUS_INIT));
    let frames = Arc::new(AtomicU64::new(0));
    let finished = Arc::new(AtomicBool::new(false));
    let thread_status = status.clone();
    let thread_frames = frames.clone();
    let thread_finished = finished.clone();
    let thread_tx = tx.clone();

    let handle = thread::Builder::new()
        .name("sxdffle-embed".into())
        .spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                render_thread(
                    config,
                    layer,
                    width,
                    height,
                    rx,
                    thread_tx,
                    thread_status.clone(),
                    thread_frames,
                )
            }));
            match result {
                Ok(Ok(())) => {
                    thread_status.store(STATUS_STOPPED, Ordering::Relaxed);
                    log::info!("SXDffle iOS embed: 渲染线程正常退出");
                }
                Ok(Err(e)) => {
                    thread_status.store(STATUS_FAILED, Ordering::Relaxed);
                    log::error!("SXDffle iOS embed: 渲染线程失败: {}", e);
                }
                Err(_) => {
                    thread_status.store(STATUS_FAILED, Ordering::Relaxed);
                    log::error!("SXDffle iOS embed: 渲染线程 panic，已隔离");
                }
            }
            ENGINE_ACTIVE.store(false, Ordering::Release);
            thread_finished.store(true, Ordering::Release);
        })
        .expect("无法创建 sxdffle-embed 线程");

    Box::new(EmbedSession {
        tx,
        status,
        frames,
        finished,
        join: Mutex::new(Some(handle)),
    })
}

// ---------------------------------------------------------------------------
// 渲染线程主体
// ---------------------------------------------------------------------------

static NET_RT: std::sync::atomic::AtomicPtr<tokio::runtime::Runtime> =
    std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());

fn net_runtime() -> &'static tokio::runtime::Runtime {
    let cur = NET_RT.load(Ordering::Acquire);
    if !cur.is_null() {
        return unsafe { &*cur };
    }
    let rt = Box::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("sxdffle-net")
            .build()
            .expect("创建 tokio runtime 失败"),
    );
    // 0.1.11：网络 worker 线程也会分配大 buffer（HTTP/SWF 原始字节、字体流）；
    // 每个 worker 线程自己周期 mi_collect(true)（Android 线同款思路）。
    for _ in 0..2 {
        rt.spawn(async {
            let mut interval = tokio::time::interval(Duration::from_secs(20));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                interval.tick().await;
                unsafe {
                    libmimalloc_sys::mi_collect(true);
                }
            }
        });
    }
    let ptr = Box::into_raw(rt);
    match NET_RT.compare_exchange(std::ptr::null_mut(), ptr, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => unsafe { &*ptr },
        Err(existing) => {
            drop(unsafe { Box::from_raw(ptr) });
            unsafe { &*existing }
        }
    }
}

#[cfg(target_os = "ios")]
fn make_renderer(
    layer: *mut c_void,
    width: u32,
    height: u32,
) -> Result<WgpuRenderBackend<SwapChainTarget>, String> {
    unsafe {
        WgpuRenderBackend::<SwapChainTarget>::for_window_unsafe(
            wgpu::SurfaceTargetUnsafe::CoreAnimationLayer(layer),
            (width.max(1), height.max(1)),
            wgpu::Backends::METAL,
            wgpu::PowerPreference::HighPerformance,
            None,
        )
    }
    .map_err(|e| format!("创建 wgpu(Metal) surface 失败: {e}"))
}

#[cfg(not(target_os = "ios"))]
fn make_renderer(
    _layer: *mut c_void,
    _width: u32,
    _height: u32,
) -> Result<WgpuRenderBackend<SwapChainTarget>, String> {
    Err("sxdffle-ios 只能在 iOS 上创建 Metal surface".into())
}

#[cfg(target_os = "ios")]
fn recreate_surface(
    renderer: &mut WgpuRenderBackend<SwapChainTarget>,
    layer: *mut c_void,
    width: u32,
    height: u32,
) -> Result<(), String> {
    unsafe {
        renderer
            .recreate_surface_unsafe(
                wgpu::SurfaceTargetUnsafe::CoreAnimationLayer(layer),
                (width.max(1), height.max(1)),
            )
            .map_err(|e| format!("重建 Metal surface 失败: {e}"))
    }
}

#[cfg(not(target_os = "ios"))]
fn recreate_surface(
    _renderer: &mut WgpuRenderBackend<SwapChainTarget>,
    _layer: *mut c_void,
    _width: u32,
    _height: u32,
) -> Result<(), String> {
    Err("sxdffle-ios 只能在 iOS 上重建 Metal surface".into())
}

fn render_thread(
    config: EmbedConfig,
    layer: LayerPtr,
    width: u32,
    height: u32,
    rx: Receiver<EmbedMsg>,
    tx: Sender<EmbedMsg>,
    status: Arc<AtomicI32>,
    frames: Arc<AtomicU64>,
) -> Result<(), String> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let rt = net_runtime();
    let _rt_guard = rt.enter();

    let (width, height) = (width.max(1), height.max(1));
    let vp_scale = config.scale();
    log::info!(
        "SXDffle iOS embed: 启动 {}x{} viewport_scale={:.3} swf={}",
        width,
        height,
        vp_scale,
        config.swf_url
    );

    // 0.1.2：SWF 原始压缩字节落盘（窗口化重放）—— 与 Android GPU 线一致。
    // 不设这个目录时，解压后的 SWF 字节全占匿名内存（上一版加载到 68MB+ 仍未止）。
    {
        let dir = std::path::PathBuf::from(&config.storage_dir);
        if std::fs::create_dir_all(&dir).is_ok() {
            ruffle_common::swf_store::clear_cache_dir(&dir);
            ruffle_common::swf_store::set_cache_dir(dir);
            log::info!("SXDffle iOS embed: SWF 落盘缓存目录 {}", config.storage_dir);
        }
    }

    // 1. 渲染器：直接以 Swift 传入的 CAMetalLayer 作为 swapchain 目标
    let renderer = make_renderer(layer.0, width, height)?;
    log::info!("SXDffle iOS embed: wgpu(Metal) surface 就绪 {}x{}", width, height);

    // 2. Player
    let movie_url = Url::parse(&config.swf_url)
        .or_else(|_| Url::parse("file://movie.swf"))
        .map_err(|e| format!("SWF URL 非法: {e}"))?;

    let referer_url = if config.referer.is_empty() {
        None
    } else {
        Url::parse(&config.referer).ok()
    };
    let cookie = if config.cookie.is_empty() {
        None
    } else {
        Some(config.cookie.clone())
    };

    let player_id = PlayerId::new();
    let future_spawner = EmbedExecutor {
        tx: tx.clone(),
        player_id,
    };

    let navigator = ExternalNavigatorBackend::new(
        movie_url.clone(),
        referer_url.clone(),
        cookie,
        future_spawner,
        None,
        movie_url.scheme() == "https",
        Default::default(),
        SocketMode::Allow,
        Rc::new(PlayingContent::DirectFile(ContentDescriptor::new_remote(
            movie_url.clone(),
        ))),
        IosNavigatorInterface,
    );

    // HTTP 静态资源磁盘缓存（放在 Caches 下）
    {
        let cache_dir = std::path::Path::new(&config.storage_dir).join("httpcache");
        let _ = std::fs::create_dir_all(&cache_dir);
        let cache_dir = std::fs::canonicalize(&cache_dir).unwrap_or(cache_dir);
        ruffle_frontend_utils::backends::navigator::set_http_cache_dir(cache_dir.clone());
        log::info!("SXDffle iOS embed: HTTP 缓存目录 {}", cache_dir.display());
    }

    let mut builder = PlayerBuilder::new()
        .with_ui(IosUiBackend::new(&config.storage_dir))
        .with_renderer(renderer)
        .with_storage(Box::new(DiskStorageBackend::new(
            config.storage_dir.clone().into(),
        )))
        .with_navigator(navigator)
        .with_log(FileLogBackend::new(
            config.trace_output.as_deref().map(std::path::Path::new),
        ))
        .with_video(ruffle_video_software::backend::SoftwareVideoBackend::new())
        .with_max_execution_duration(Duration::from_secs(15))
        // 0.1.11：默认 High 会让主画面用 4x MSAA（约 80MB 渲染目标 + 4x 填充率）。
        // iOS 3GB 机型上先降到 Low（sample_count=1），配合帧延迟 1 与更小的提交批次。
        .with_quality(ruffle_render::quality::StageQuality::Low);

    if config.audio {
        match CpalAudioBackend::new(None) {
            Ok(audio) => builder = builder.with_audio(audio),
            Err(e) => {
                log::warn!("SXDffle iOS embed: 音频后端初始化失败: {e:?}，静音运行");
                builder = builder.with_audio(NullAudioBackend::new());
            }
        }
    } else {
        log::warn!("SXDffle iOS embed: 音频已禁用（静音运行）");
        builder = builder.with_audio(NullAudioBackend::new());
    }

    if config.external {
        builder = builder.with_external_interface(Box::new(HostExternalInterface));
    } else {
        log::warn!("SXDffle iOS embed: ExternalInterface 已禁用");
    }

    let player = builder.build();

    let mut zoom: f64 = 1.0;
    let mut view_w = width;
    let mut view_h = height;
    let scale_factor = |_z: f64| vp_scale;
    log::info!("SXDffle iOS embed: Player 构建完成");

    // 0.1.8：独立内存监视线程 —— 渲染线程卡在长 tick 里时也能每 5 秒出一次采样。
    // 大部分统计是原子量（不拿 Player 锁）：slab/槽位/数组/字符串/mesh/纹理池/
    // SWF 窗口/落盘/位图/GPU 纹理；GC 对象数等用 try_lock，拿不到就记 0。
    let mon_stop = Arc::new(AtomicBool::new(false));
    let mon_stop_thread = mon_stop.clone();
    let mon_handle = thread::Builder::new()
        .name("sxdffle-mon".into())
        .spawn(move || {
            let mut n: u64 = 0;
            let mut prev_stats = (0u64, 0u64, 0u64, 0u64);
            let mut prev_gc_time: u64 = 0;
            let mut prev_gc_runs: u64 = 0;
            while !mon_stop_thread.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(500));
                if mon_stop_thread.load(Ordering::Relaxed) {
                    break;
                }
                n += 1;
                // 0.1.8：每 1 秒回收孤儿解压窗口（库表已删但显示列表还挂着的存储）；
                // 每 3 秒把 swfraw 落盘文件的页丢掉（读取重放会让它们驻留，Android 线实测 541MB）
                if n % 2 == 0 {
                    let (on, ob) = ruffle_common::swf_store::evict_orphan_stores();
                    if ob > 0 {
                        log::info!(
                            "SXDffle iOS embed: 孤儿窗口逐出 {} 部/{}MB · RSS {}MB 可用 {}MB",
                            on, ob / (1024 * 1024), rss_mb(), avail_mb()
                        );
                    }
                }
                if n % 6 == 0 {
                    let (rn, rb) = ruffle_common::swf_store::repurge_raw();
                    if rn > 0 {
                        log::info!(
                            "SXDffle iOS embed: raw 页回收 {} 份/{}MB · RSS {}MB 可用 {}MB",
                            rn, rb / (1024 * 1024), rss_mb(), avail_mb()
                        );
                    }
                }
                if n % 10 != 0 {
                    continue;
                }
                let (alloc_b, freed_b, heap_objs) = ruffle_core::heap_byte_stats_global();
                let heap_live_mb = alloc_b.saturating_sub(freed_b) / (1024 * 1024);
                let (pf, pb) = ruffle_common::swf_store::persist_stats();
                let (st_n, st_map, st_replay, st_us, st_evict, st_evict_b) =
                    ruffle_common::swf_store::swf_store_stats();
                let (bm_n, bm_b) = ruffle_core::bitmap::bitmap_data::bitmap_stats();
                let (tex_bytes, tex_count) = ruffle_render_wgpu::texture_gpu_stats();
                let (slot_b, slot_n) = ruffle_core::Player::slot_bytes();
                let arr_b = ruffle_core::Player::array_bytes();
                let (str_n, str_b) = ruffle_core::Player::live_strings();
                let (mesh_b, mesh_n) = ruffle_render_wgpu::mesh_gpu_stats();
                let (pool_n, _pool_trim, _pool_trim_b) =
                    ruffle_render_wgpu::texture_pool_stats();
                let pool_live = ruffle_render_wgpu::texture_pool_live_bytes();
                let (fp, fp_internal, fp_compressed) = footprint_mb();
                log::info!(
                    "SXDffle iOS embed: 内存采样(监控) RSS {}MB 可用 {}MB · footprint {}MB(内核内 {}MB/压缩 {}MB) · GC堆 {}MB/{}万对象 · slab {}MB · SWF窗口 存储{} 映射{}MB 重放{}次/{}ms 逐出{}次/{}MB · 压缩落盘 {}部/{}MB · 位图 {}个/{}MB · GPU纹理 {}个/{}MB · 槽位 {}个/{}MB · 数组 {}MB · 字符串 {}个/{}MB · mesh {}个/{}MB · 纹理池 {}个/{}MB",
                    rss_mb(), avail_mb(), fp, fp_internal, fp_compressed, heap_live_mb, heap_objs / 10_000, ruffle_core::Player::gc_slab_bytes() / (1024 * 1024),
                    st_n, st_map / (1024 * 1024), st_replay, st_us / 1000,
                    st_evict, st_evict_b / (1024 * 1024),
                    pf, pb / (1024 * 1024), bm_n, bm_b / (1024 * 1024), tex_count, tex_bytes / (1024 * 1024),
                    slot_n, slot_b / (1024 * 1024), arr_b / (1024 * 1024), str_n, str_b / (1024 * 1024),
                    mesh_n, mesh_b / (1024 * 1024), pool_n, pool_live / (1024 * 1024)
                );
                // 0.1.19：监控口径修正 —— 上面的「SWF窗口 存储/映射」「压缩落盘」都是本次会话**累计**
                // 构造/落盘数（只增不减），下面这行才是当前存活（region_stats / raw_file_stats）。
                let (rs_total, rs_mn, rs_mb, rs_hn, rs_hb, rs_bn, rs_bb, rs_max) =
                    ruffle_common::swf_store::region_stats();
                let (raw_n, raw_b) = ruffle_common::swf_store::raw_file_stats();
                let abc_freed_mb = ruffle_core::abc_code_freed_bytes() / (1024 * 1024);
                log::info!(
                    "SXDffle iOS embed: SWF窗口(活) {}部 · Mapped {}部/驻留{}MB(最大{}MB) · Heap {}部/{}MB · Borrowed {}部/{}MB · 落盘(活) {}份/{}MB · ABC原码已释放 {}MB",
                    rs_total,
                    rs_mn,
                    rs_mb / (1024 * 1024),
                    rs_max / (1024 * 1024),
                    rs_hn,
                    rs_hb / (1024 * 1024),
                    rs_bn,
                    rs_bb / (1024 * 1024),
                    raw_n,
                    raw_b / (1024 * 1024),
                    abc_freed_mb
                );
                let bs = crate::alloc_bucket_stats();                let total_b: usize = bs.iter().map(|(b, _)| *b).sum();
                let parts: Vec<String> = bs
                    .iter()
                    .zip(crate::ALLOC_BUCKET_LABELS)
                    .map(|((b, n), label)| format!("{} {}MB/{}", label, b / (1024 * 1024), n))
                    .collect();
                log::info!(
                    "SXDffle iOS embed: 分配器存活 {}MB · {}",
                    total_b / (1024 * 1024),
                    parts.join(" · ")
                );
                let tag_stats = crate::large_tag_stats();
                let tag_names = crate::large_tag_names();
                let mut tag_parts: Vec<String> = Vec::new();
                let mut tag_total: usize = 0;
                for (ti, (tb, tn)) in tag_stats.iter().enumerate() {
                    tag_total += *tb;
                    if *tb > 0 && *tn > 0 {
                        tag_parts.push(format!(
                            "{} {}MB/{}",
                            tag_names.get(ti).copied().unwrap_or("?"),
                            tb / (1024 * 1024),
                            tn
                        ));
                    }
                }
                log::info!(
                    "SXDffle iOS embed: 大块归属(≥256KB) {}MB · {}",
                    tag_total / (1024 * 1024),
                    if tag_parts.is_empty() { "无".to_string() } else { tag_parts.join(" · ") }
                );
                // 0.1.18：小对象（<256KB）采样归属，1/64 抽样、×64 估算；
                // 只列估算字节最多的前 8 个标签（样本数一并给出，便于对照 131072 槽负载）。
                let smp_stats = crate::sampled_tag_stats();
                let mut smp_items: Vec<(usize, usize, usize)> = smp_stats
                    .iter()
                    .enumerate()
                    .filter(|(_, (sb, sn))| *sb > 0 && *sn > 0)
                    .map(|(ti, (sb, sn))| (*sb, *sn, ti))
                    .collect();
                smp_items.sort_unstable_by(|a, b| b.0.cmp(&a.0));
                let smp_total: usize = smp_items.iter().map(|(sb, _, _)| *sb).sum();
                let smp_parts: Vec<String> = smp_items
                    .iter()
                    .take(8)
                    .map(|(sb, sn, ti)| {
                        format!(
                            "{} {}MB/{}样本",
                            tag_names.get(*ti).copied().unwrap_or("?"),
                            sb / (1024 * 1024),
                            sn
                        )
                    })
                    .collect();
                log::info!(
                    "SXDffle iOS embed: 采样归属(<256KB, 1/64 估算) {}MB · {}",
                    smp_total / (1024 * 1024),
                    if smp_parts.is_empty() { "无".to_string() } else { smp_parts.join(" · ") }
                );
                // 0.1.23：GC 分配按 Rust 类型 1/512 采样（累计创建，不是存活）。
                let tt = ruffle_core::gc_type_stats_top(10);
                if !tt.is_empty() {
                    let tparts: Vec<String> = tt.iter().map(|(n, c, b)| {
                        let short = n.rsplit("::").next().unwrap_or(n.as_str());
                        format!("{} {:.0}万/{:.1}MB", short, *c as f64 / 10000.0, *b as f64 / 1048576.0)
                    }).collect();
                    log::info!(
                        "SXDffle iOS embed: GC类型Top10(1/512采样·累计创建) {}",
                        tparts.join(" · ")
                    );
                }

                // 0.1.29：把 Android 早就有、iOS 从未打印的诊断接进 5 秒采样：
                // GC 对象尺寸直方图 / slab 占用 / 容器缩容 / 位图 CPU 释放 / 像素读取次数。
                {
                    let (hist, labels) = ruffle_core::Player::gc_size_histogram();
                    let hp: Vec<String> = labels.iter().zip(hist.iter())
                        .filter(|(_, n)| **n > 0)
                        .map(|(l, n)| format!("{} {}", l, n))
                        .collect();
                    log::info!("SXDffle iOS embed: GC对象尺寸 {}", hp.join(" · "));
                }
                {
                    let (occ, occ_bytes, occ_live) = ruffle_core::Player::slab_occupancy();
                    log::info!(
                        "SXDffle iOS embed: slab占用 [{} {} {} {} {}] · {}MB 活{}对象",
                        occ[0], occ[1], occ[2], occ[3], occ[4],
                        occ_bytes / (1024 * 1024), occ_live
                    );
                }
                {
                    let (sh_bytes, sh_cnt, sh_calls) = ruffle_core::avm2_shrink_stats();
                    let (cp_bytes, cp_cnt) = ruffle_core::Player::cpu_pixels_freed();
                    let (rb_bytes, rb_cnt) = ruffle_core::Player::rebuildable_bitmaps();
                    let pr = ruffle_core::bitmap_pixel_reads();
                    log::info!(
                        "SXDffle iOS embed: 容器缩容 {}MB/{}次/{}调用 · CPU像素已释放 {}MB/{}张 · 可重建 {}MB/{}张 · 像素被读 {}次",
                        sh_bytes / (1024 * 1024), sh_cnt, sh_calls,
                        cp_bytes / (1024 * 1024), cp_cnt,
                        rb_bytes / (1024 * 1024), rb_cnt, pr
                    );
                }
                // 0.1.30 M0：纹理池/账本口径（texture-budget 报告 M0）——99MB GPU 里各占多少。
                {
                    let (pool_hits, pool_returns, pool_bytes) = ruffle_render_wgpu::bitmap_pool_stats();
                    let (ch_n, ch_b, fr_n, fr_b) = ruffle_render_wgpu::texture_churn_stats();
                    let used = ruffle_render_wgpu::texture_used_count();
                    let (_art_n, art_b, _art_saved) = ruffle_core::bitmap::bitmap_data::art_texture_stats();
                    log::info!(
                        "SXDffle iOS embed: 纹理池 命中{} 归还{} 占{}MB · churn 建{}/{}MB 删{}/{}MB · 在用{}张 · art {}MB",
                        pool_hits, pool_returns, pool_bytes / (1024 * 1024),
                        ch_n, ch_b / (1024 * 1024), fr_n, fr_b / (1024 * 1024), used, art_b / (1024 * 1024)
                    );
                }
                let (s_chunks, s_cache, s_off, s_frames) = ruffle_render_wgpu::draw_stats();
                let d_frames = s_frames.saturating_sub(prev_stats.3);
                if d_frames > 0 {
                    let d_chunks = s_chunks.saturating_sub(prev_stats.0);
                    let d_cache = s_cache.saturating_sub(prev_stats.1);
                    let d_off = s_off.saturating_sub(prev_stats.2);
                    log::info!(
                        "SXDffle iOS embed: 渲染统计 帧 +{} → chunks/帧 {:.1} · cache条目/帧 {:.1} · offscreen/帧 {:.1}（累计帧 {}）",
                        d_frames,
                        d_chunks as f64 / d_frames as f64,
                        d_cache as f64 / d_frames as f64,
                        d_off as f64 / d_frames as f64,
                        s_frames
                    );
                }
                prev_stats = (s_chunks, s_cache, s_off, s_frames);
                // 0.1.25：每 5 秒的 GC 时间占比（gc-arena 的 GC_TIME_US 全局累计）
                {
                    let gct = ruffle_core::gc_time_us_total();
                    let gcr = ruffle_core::gc_runs_total();
                    log::info!(
                        "SXDffle iOS embed: GC时间(本5秒) {}ms/{}次 · 累计 {}ms/{}次",
                        gct.saturating_sub(prev_gc_time) / 1000,
                        gcr.saturating_sub(prev_gc_runs),
                        gct / 1000,
                        gcr
                    );
                    prev_gc_time = gct;
                    prev_gc_runs = gcr;
                }
            }
        })
        .ok();

    // 3. 字体链
    {
        let mut p = player.lock().unwrap();
        p.set_default_font(
            DefaultFont::Sans,
            vec![
                "PingFang SC".into(),
                "Hiragino Sans GB".into(),
                "Heiti SC".into(),
                "STHeiti".into(),
                "Songti SC".into(),
                "Arial Unicode MS".into(),
                "Helvetica".into(),
            ],
        );
        p.set_default_font(
            DefaultFont::Serif,
            vec!["Songti SC".into(), "STSong".into(), "PingFang SC".into()],
        );
        p.set_default_font(
            DefaultFont::Typewriter,
            vec!["Menlo".into(), "Courier".into(), "Courier New".into()],
        );

        // 4. 视口与画面适配
        if config.stage_w > 0 && config.stage_h > 0 {
            log::info!("SXDffle iOS embed: 使用 NoScale 模式（视口即舞台）");
            p.set_scale_mode(ruffle_core::StageScaleMode::NoScale);
        }
        p.set_background_color(Some(ruffle_core::Color::from_rgb(0x000000, 255)));
        p.set_letterbox(Letterbox::On);
        p.set_viewport_dimensions(ViewportDimensions {
            width: view_w,
            height: view_h,
            scale_factor: scale_factor(zoom),
        });

        // 5. 载入 SWF
        let parameters = config.parameters();
        log::info!("SXDffle iOS embed: flashVars 解析出 {} 项", parameters.len());
        log::info!("SXDffle iOS embed: 开始加载 SWF {}", movie_url);
        p.fetch_root_movie(movie_url.to_string(), parameters, Box::new(|_| {}));
        p.set_is_playing(true);
    }

    status.store(STATUS_RUNNING, Ordering::Relaxed);
    log::info!(
        "SXDffle iOS embed: player 就绪，进入渲染循环 viewport={}x{} scale_factor={:.2}",
        view_w,
        view_h,
        scale_factor(zoom)
    );

    let mut render_paused = false;
    let mut last_frame = Instant::now() - Duration::from_millis(100);
    let mut next_frame = Instant::now();
    let mut last_present = Instant::now() - Duration::from_secs(1);
    let mut last_logic_frames = 0usize;
    let mut first_render = true;
    let mut pending_stage: Option<(u32, u32)> = if config.stage_w > 0 && config.stage_h > 0 {
        Some((config.stage_w, config.stage_h))
    } else {
        None
    };
    let mut stop_at: Option<Instant> = None;
    // 0.1.2：加载期 GC 泵 / 整堆兜底 / 内存采样（对齐 Android GPU 线）
    let mut last_full_gc = Instant::now();
    let mut last_mem_log = Instant::now();
    let mut last_maint = Instant::now() - Duration::from_secs(1);
    let mut last_diag = Instant::now() - Duration::from_secs(30);
    let mut last_low_fallback = Instant::now() - Duration::from_secs(8);
    let mut last_low_warn = Instant::now() - Duration::from_secs(30);
    let mut last_mi_collect = Instant::now() - Duration::from_secs(15);
    let mut last_cold_tex = Instant::now() - Duration::from_secs(10);
    // 0.1.31：移植 Android 207 最终形态 —— sched 时间预算 + 结果驱动 GC 泵
    let mut sched = crate::sched::Sched::new();
    let mut gc_pump_dry: u32 = 0;
    let mut gc_pump_floor: usize = 1_500_000;
    let mut gc_no_progress: u32 = 0;
    let mut gc_pump_batches: u64 = 0;
    let mut last_tick_us: u64 = 0;
    let mut last_render_us: u64 = 0;

    loop {
        // 6a. 排空消息队列
        let mut quit = false;
        loop {
            match rx.try_recv() {
                Ok(msg) => {
                    if !handle_msg(
                        msg,
                        &player,
                        &mut render_paused,
                        &mut zoom,
                        &mut view_w,
                        &mut view_h,
                        &mut pending_stage,
                        &mut stop_at,
                        scale_factor,
                    ) {
                        quit = true;
                        break;
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    quit = true;
                    break;
                }
            }
        }
        if quit {
            break;
        }

        // 收尾等待：Stop 之后最多 6 秒，让在途请求自己结束
        if let Some(t) = stop_at {
            if Arc::strong_count(&player) <= 1 || t.elapsed() >= Duration::from_secs(6) {
                log::info!(
                    "SXDffle iOS embed: 收尾等待结束（{}ms）",
                    t.elapsed().as_millis()
                );
                break;
            }
        }

        // 6a-2. 舞台尺寸覆盖（等 SWF 真正加载完）
        if let Some((tw, th)) = pending_stage {
            let ready = player.lock().unwrap().movie_width() > 0;
            if ready {
                apply_stage_size(&player, tw, th);
                pending_stage = None;
            }
        }

        // 6b. tick / render
        let now = Instant::now();
        let dt_ms = now.duration_since(last_frame).as_micros() as f64 / 1000.0;
        if dt_ms > 0.0
            && stop_at.is_none()
            && !(render_paused && now.duration_since(last_frame) < Duration::from_millis(120))
        {
            last_frame = now;
            let mut p = player.lock().unwrap();
            let t_tick = Instant::now();
            p.tick(FloatDuration::from_millis(dt_ms));
            last_tick_us = t_tick.elapsed().as_micros() as u64;
            next_frame = now + p.time_til_next_frame();

            // 0.1.13：**回退 0.1.12 的错误 GC 改造**（0.1.12 卡死根因）——
            //   · pump_gc 在这套引擎里本来就常常「零进展」（Android 日志同款），
            //     0.1.12 用 gc_phase 驱动切片后，一轮 GC 迟迟走不完；
            //   · 同时把 >300 万对象的整堆兜底删了 → 对象从 160 万暴涨到 510 万，
            //     footprint 冲到 1.35GB、触发系统内存告警，Metal 的 CAMetalLayer
            //     nextDrawable 开始返回 nil → 「Couldn't acquire surface texture: Timeout」
            //     1738 次、画面冻结（用户看到卡加载页）。
            //   · 恢复 0.1.11 已验证有效的策略：250ms 泵 + >300 万/8s 整堆兜底。
            // 0.1.31：移植 Android 0.261218 「207 策略」的最终形态（见 Android继承审计.md）：
            //   · sched.rs 时间预算（帧工作×15%，200µs–4ms）+ GC 单价 EWMA → 每帧按预算反算切片
            //   · 结果驱动泵：loading 或 上一批有回收(dry<2) 才泵；空转2次 → floor=c+20万；loading 回 150 万
            //   · 连续 8 轮无进展且 c>200万 → 补一次整堆
            //   · 20s / >300 万 → 整堆兜底（只在 GC 睡着时做，免得 Stop::Full 连跑两轮）
            // 0.1.30 删泵后 GC 时间 6.8% 但对象 136万→274万；Android 0.261208 的同一笔账。
            sched.begin_frame(last_tick_us + last_render_us);
            let pump_loading = ruffle_core::sxd_watch::preload_depth() > 0;
            if pump_loading {
                gc_pump_dry = 0;
                if gc_pump_floor > 1_500_000 {
                    gc_pump_floor = 1_500_000;
                }
            }
            {
                let (c, _) = p.gc_stats();
                let want = (pump_loading || gc_pump_dry < 2) && c > gc_pump_floor;
                if want {
                    let slice = sched.gc_slice_objs(2_000);
                    let tp = Instant::now();
                    let (b, a) = p.pump_gc(slice);
                    let us = tp.elapsed().as_micros().max(1) as u64;
                    sched.report_gc(slice as usize, us);
                    gc_pump_batches += 1;
                    if a < b {
                        gc_pump_dry = 0;
                        gc_no_progress = 0;
                    } else {
                        gc_pump_dry += 1;
                        gc_no_progress += 1;
                        if gc_pump_dry >= 2 {
                            gc_pump_floor = c + 200_000;
                        }
                    }
                    if gc_pump_batches % 8 == 1 {
                        log::info!(
                            "SXDffle iOS embed: GC 泵 {} → {} 个对象（切片 {:.0} 对象 · {}µs · 单价 {}ns/对象 · dry {} · floor {} · RSS {}MB 可用 {}MB）",
                            b, a, slice, us, sched.gc_ns_per_obj(), gc_pump_dry, gc_pump_floor, rss_mb(), avail_mb()
                        );
                    }
                    if gc_no_progress >= 8 && c > 2_000_000 {
                        gc_no_progress = 0;
                        last_full_gc = now;
                        let t1 = Instant::now();
                        let (b2, a2) = p.force_full_gc();
                        log::info!(
                            "SXDffle iOS embed: 整堆 GC·8轮无进展 {} → {} 个对象（{}ms）",
                            b2, a2, t1.elapsed().as_millis()
                        );
                    }
                }
            }
            // 20s / >300 万（Android 207 的常态整堆兜底）
            {
                let (c, _) = p.gc_stats();
                let since_full = now.duration_since(last_full_gc);
                if c > 3_000_000 && since_full >= Duration::from_secs(20) && p.gc_phase() == 0 {
                    last_full_gc = now;
                    let t1 = Instant::now();
                    let (b, a) = p.force_full_gc();
                    log::info!(
                        "SXDffle iOS embed: 整堆 GC(20s/>3M) {} → {} 个对象（{}ms · RSS {}MB 可用 {}MB）",
                        b, a, t1.elapsed().as_millis(), rss_mb(), avail_mb()
                    );
                }
            }
            let logic_frames_now = ruffle_core::run_frame_count();
            let new_logic_frame = logic_frames_now != last_logic_frames;
            // 渲染策略：有新逻辑帧就渲染，另加 100ms 心跳
            let want_render =
                new_logic_frame || (p.needs_render() && last_present.elapsed() >= Duration::from_millis(100));
            if !render_paused && (want_render || first_render) {
                last_logic_frames = logic_frames_now;
                let t0 = Instant::now();
                p.render();
                last_render_us = t0.elapsed().as_micros() as u64;
                frames.fetch_add(1, Ordering::Relaxed);
                last_present = Instant::now();
                if first_render {
                    log::info!("SXDffle iOS embed: 首帧已渲染（{}ms）", t0.elapsed().as_millis());
                    first_render = false;
                }
            }
        }

        // 0.1.3：每秒内存维护 —— 对齐 Android GPU 线的「逐出解压窗口 / 摘库 / 纹理预算」三件套
        if now.duration_since(last_maint) >= Duration::from_secs(1) && stop_at.is_none() {
            last_maint = now;
            let avail = avail_mb();
            let mut p = player.lock().unwrap();
            // 1) 逐出闲置电影解压窗口（读时按需重放，虚拟地址不变）；
            //    0.1.14：可用 <350MB 时把闲置门槛从 3s 降到 1s，提前腾地方。
            let (en, eb) = if avail < 350 {
                p.evict_resident_data(1)
            } else {
                p.evict_resident_data(3)
            };
            // 2) 游戏已 unload 的库整条回收（限流 40 部/轮）
            let unloaded = p.unloaded_movie_count();
            let (pn, pb) = if unloaded > 0 {
                p.purge_unloaded_movies(40)
            } else {
                (0, 0)
            };
            // 3) GPU 纹理硬预算（按最近绘制时间 LRU 淘汰，返回 (淘汰数, 仍持有数)）
            //    0.1.14：300MB → 128MB（iPad 9 常驻纹理峰值已到 123-129MB；
            //    300MB 预算等于完全不设防。注意 Android 线后来发现热预算会 churn，
            //    这里同时加了下面的冷淘汰，128MB 先观察）。
            // 0.1.20 M5：纹理预算按可用内存门控 —— 常态 128MB，avail<300MB 时收紧到 64MB，
            // 只在压力态多撤，避免常态下无谓 churn（Android 0.2613xx 教训：热预算 churn 是存活量 15 倍）。
            let tex_budget: usize = if avail < 300 { 64 * 1024 * 1024 } else { 128 * 1024 * 1024 };
            let (tex_bytes, tex_count) = ruffle_render_wgpu::texture_gpu_stats();
            let (tn, tleft) = if tex_bytes > tex_budget {
                p.release_textures_over_budget(tex_budget)
            } else {
                (0, tex_count)
            };
            // 3b) 0.1.14：冷淘汰组合（对齐 Android 线 0.2613xx 收敛：冷片 / 从未绘制 / 闲置纹理）。
            //     Android 实测「存活 4314 张里 2981 张从未被画过」；iOS 之前只按 300MB 预算，
            //     这些从未画过的纹理永远不淘汰。
            let (mut cold_n, mut cold_left, mut cold_kind) = (0usize, 0usize, "");
            let load_bursting = ruffle_common::tag_utils::ms_since_last_swf_load() < 1500;
            if !load_bursting && now.duration_since(last_cold_tex) >= Duration::from_secs(4) {
                last_cold_tex = now;
                let (nn, nleft) = p.release_never_drawn_textures();
                let (cn, cleft) = p.release_cold_movie_textures(30);
                if nn > 0 {
                    cold_n += nn;
                    cold_left = nleft;
                    cold_kind = "未绘制";
                }
                if cn > 0 {
                    cold_n += cn;
                    cold_left = cleft;
                    cold_kind = "冷片";
                }
                if avail < 350 {
                    let (sn, sleft) = p.release_stale_textures(5);
                    if sn > 0 {
                        cold_n += sn;
                        cold_left = sleft;
                        cold_kind = "闲置5s";
                    }
                }
            }
            // 4) 系统可用内存告急（<200MB）：兜底全量逐出窗口 + 狠砍纹理 + 整堆 GC
            //    0.1.7：**必须限频**。0.1.4-0.1.6 每秒都跑一次全量逐出+整堆 GC，
            //    实测 23:02:34→23:03:22 每秒一次，重放 371→521 次/秒、渲染线程 2s
            //    都退不出来（用户看到“黑屏但没断线”）。改为 8 秒冷却、整堆 GC 单独
            //    限频 20 秒，并在日志里显式打出“低可用兜底”。
            let (mut wn, mut wb, mut xn, mut xl) = (0usize, 0usize, 0usize, 0usize);
            let mut did_fallback = false;
            if avail < 250 && now.duration_since(last_low_fallback) >= Duration::from_secs(8) {
                last_low_fallback = now;
                did_fallback = true;
                let (a, b) = p.evict_all_windows();
                wn = a;
                wb = b;
                let (a2, b2) = p.release_textures_over_budget(64 * 1024 * 1024);
                xn = a2;
                xl = b2;
                let (nnd, _) = p.release_never_drawn_textures();
                xn += nnd;
                let _ = ruffle_common::swf_store::evict_orphan_stores();
                let _ = ruffle_common::swf_store::repurge_raw();
                // 0.1.25：删掉低可用兜底里的 force_full_gc —— 0.1.24 实测 avail<250 是常态，这条
                // 每 8s 跑一次；而 低可用整堆 GC 1559502→1548482 只回收 1 万对象（<1%），白扫 1.5M。
                // 默认 pacing 下增量 GC 一直在收，不需要这里再整堆。
            }
            let (objs, _) = p.gc_stats();
            // 0.1.29：每 30 秒（需要 Player 锁）打一次 已unload库数 + 域盘点 Top8
            if now.duration_since(last_diag) >= Duration::from_secs(30) {
                last_diag = now;
                let un = p.unloaded_movie_count_now();
                let ds = p.domain_stats(8);
                let dparts: Vec<String> = ds.iter().map(|(n, cls, chars, rel)| {
                    format!("{} 类{} 角色{}{}", n, cls, chars, if *rel { " 释放" } else { "" })
                }).collect();
                log::info!("SXDffle iOS embed: 域盘点 unloaded库={} · Top8: {}", un, dparts.join(" · "));
            }
            if en + pn + tn + wn + xn + cold_n > 0 || did_fallback {
                log::info!(
                    "SXDffle iOS embed: 内存维护 逐出窗口 {}部/{}MB · 摘库 {}部/{}MB · 纹理淘汰 {}张（仍持 {} 张，预算 {}MB）· 冷淘汰({}) {}张 仍持 {} 张 · 低可用兜底(窗口 {}部/{}MB · 纹理 {}张 仍持 {} 张) · GC {} 对象 · RSS {}MB 可用 {}MB",
                    en, eb / (1024 * 1024), pn, pb / (1024 * 1024), tn, tleft, tex_budget / (1024 * 1024),
                    cold_kind, cold_n, cold_left,
                    wn, wb / (1024 * 1024), xn, xl, objs, rss_mb(), avail
                );
            }
        }

        // 0.1.11：渲染线程自己的 mimalloc 堆 —— mi_collect 只回收调用线程的堆，
        // 必须在渲染线程里调（独立监视线程/主线程调用都到不了这里的页）。
        if now.duration_since(last_mi_collect) >= Duration::from_secs(15) && stop_at.is_none() {
            last_mi_collect = now;
            let before = rss_mb();
            unsafe {
                libmimalloc_sys::mi_collect(true);
            }
            let after = rss_mb();
            if before != after {
                log::info!("SXDffle iOS embed: 渲染线程 mi_collect(true) RSS {} → {}MB", before, after);
            }
        }

        // 0.1.8：内存采样移到独立监视线程（sxdffle-mon），这里不再打印。

        // 6c. 睡到下一帧，或被新消息唤醒
        let timeout = if stop_at.is_some() {
            Duration::from_millis(30)
        } else {
            next_frame
                .saturating_duration_since(Instant::now())
                .max(Duration::from_millis(1))
        };

        match rx.recv_timeout(timeout) {
            Ok(msg) => {
                if !handle_msg(
                    msg,
                    &player,
                    &mut render_paused,
                    &mut zoom,
                    &mut view_w,
                    &mut view_h,
                    &mut pending_stage,
                    &mut stop_at,
                    scale_factor,
                ) {
                    break;
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }

    // 7. 收尾
    mon_stop.store(true, Ordering::Relaxed);
    if let Some(h) = mon_handle {
        let _ = h.join();
    }
    let count_before = Arc::strong_count(&player);
    log::info!("SXDffle iOS embed: 渲染循环结束，开始释放 player（引用计数={}）", count_before);
    drop(player);
    log::info!("SXDffle iOS embed: player 已释放");
    Ok(())
}

// ---------------------------------------------------------------------------
// 消息处理
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn handle_msg(
    msg: EmbedMsg,
    player: &Arc<Mutex<Player>>,
    render_paused: &mut bool,
    zoom: &mut f64,
    view_w: &mut u32,
    view_h: &mut u32,
    pending_stage: &mut Option<(u32, u32)>,
    stop_at: &mut Option<Instant>,
    scale_factor: impl Fn(f64) -> f64,
) -> bool {
    match msg {
        EmbedMsg::Stop => {
            log::info!("SXDffle iOS embed: 收到停止指令，进入收尾等待");
            player.lock().unwrap().set_is_playing(false);
            *stop_at = Some(Instant::now());
        }
        EmbedMsg::Task(task) => {
            // 不持锁：future 内部会自行 lock Player
            task.run();
        }
        EmbedMsg::Touch { phase, x, y } => {
            let event = match phase {
                PHASE_DOWN => PlayerEvent::MouseDown {
                    x,
                    y,
                    button: MouseButton::Left,
                    index: None,
                },
                PHASE_MOVE => PlayerEvent::MouseMove { x, y },
                _ => PlayerEvent::MouseUp {
                    x,
                    y,
                    button: MouseButton::Left,
                },
            };
            player.lock().unwrap().handle_event(event);
        }
        EmbedMsg::Scroll { dy } => {
            player
                .lock()
                .unwrap()
                .handle_event(PlayerEvent::MouseWheel {
                    delta: MouseWheelDelta::Pixels(dy),
                });
        }
        EmbedMsg::Key { down, tag } => {
            log::debug!("SXDffle iOS embed: Key {} down={}", tag, down);
        }
        EmbedMsg::Resize { width, height } => {
            let (w, h) = (width.max(1), height.max(1));
            if w == *view_w && h == *view_h {
                return true;
            }
            *view_w = w;
            *view_h = h;
            log::info!("SXDffle iOS embed: 尺寸变更 {}x{}", w, h);
            player
                .lock()
                .unwrap()
                .set_viewport_dimensions(ViewportDimensions {
                    width: w,
                    height: h,
                    scale_factor: scale_factor(*zoom),
                });
        }
        EmbedMsg::SetZoom(z) => {
            let z = z.clamp(0.4, 4.0);
            if (z - *zoom).abs() < f64::EPSILON {
                return true;
            }
            *zoom = z;
            log::info!("SXDffle iOS embed: 缩放 -> {:.2}x", z);
            player
                .lock()
                .unwrap()
                .set_viewport_dimensions(ViewportDimensions {
                    width: *view_w,
                    height: *view_h,
                    scale_factor: scale_factor(z),
                });
        }
        EmbedMsg::SetStageSize(w, h) => {
            *pending_stage = if w == 0 || h == 0 {
                Some((0, 0))
            } else {
                Some((w, h))
            };
        }
        EmbedMsg::SetRenderPaused(paused) => {
            *render_paused = paused;
            log::info!("SXDffle iOS embed: 渲染暂停 = {}", paused);
        }
        EmbedMsg::TrimMemory => {
            let rss0 = rss_mb();
            let mut p = player.lock().unwrap();
            let (before, _) = p.gc_stats();
            // 0.1.31：Android 0.261218 —— TrimMemory 只 force_gc()（把已有债务跑掉），不整堆
            p.force_gc();
            let after = p.gc_stats().0;
            let swept = p.sweep_dead_movies();
            drop(p);
            // 0.1.2：把 mimalloc 手里完全空闲的页立刻还给系统（Android GPU 线同款）
            unsafe { libmimalloc_sys::mi_collect(true) };
            let rss1 = rss_mb();
            log::info!(
                "SXDffle iOS embed: 内存紧张回收 GC {} → {} 个对象 · 摘库 {:?} · RSS {} → {}MB · 可用 {}MB",
                before, after, swept, rss0, rss1, avail_mb()
            );
        }
        EmbedMsg::ExternalCallSync { name, args, reply } => {
            let values = parse_external_args(&args);
            let mut p = player.lock().unwrap();
            let result = p.call_internal_interface(&name, values);
            let json = serde_json::to_string(&external_to_json(&result))
                .unwrap_or_else(|_| "null".to_string());
            let _ = reply.send(json);
        }
        EmbedMsg::ExternalCall { name, args } => {
            let values = parse_external_args(&args);
            let mut p = player.lock().unwrap();
            let _ = p.call_internal_interface(&name, values);
            log::info!("SXDffle iOS embed: JS 调用回调 {}", name);
        }
    }
    true
}

/// 覆盖舞台尺寸并重建矩阵（set_movie_size 后必须 build_matrices）。
fn apply_stage_size(player: &Arc<Mutex<Player>>, w: u32, h: u32) {
    if w == 0 || h == 0 {
        return;
    }
    let mut p = match player.lock() {
        Ok(g) => g,
        Err(_) => return,
    };
    p.mutate_with_update_context(|ctx| {
        let stage = ctx.stage;
        stage.set_movie_size(w, h);
        stage.build_matrices(ctx);
    });
    log::info!("SXDffle iOS embed: 舞台尺寸 -> {}x{}", w, h);
}

// recreate_surface 预留给以后「切前后台重建 drawable」使用
#[allow(dead_code)]
fn _keep_recreate_used() {
    let _ = recreate_surface as fn(&mut WgpuRenderBackend<SwapChainTarget>, *mut c_void, u32, u32) -> Result<(), String>;
}
