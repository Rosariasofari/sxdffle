// Remove this when we decide on how to handle multithreaded rendering (especially on wasm)
#![allow(clippy::arc_with_non_send_sync)]

use crate::backend::ActiveFrame;
use crate::bitmaps::BitmapSamplers;
use crate::buffer_pool::{BufferPool, PoolEntry};
use crate::mesh::BitmapBinds;
use crate::pipelines::Pipelines;
use crate::target::{RenderTarget, SwapChainTarget};
use crate::utils::{
    BufferDimensions, capture_image, create_buffer_with_data, format_list, get_backend_names,
};
use bytemuck::{Pod, Zeroable};
use descriptors::Descriptors;
use enum_map::Enum;
use ruffle_render::backend::RawTexture;
use ruffle_render::bitmap::{BitmapHandle, BitmapHandleImpl, PixelRegion, SyncHandle};
use ruffle_render::shape_utils::GradientType;
use ruffle_render::tessellator::{Gradient as TessGradient, Vertex as TessVertex};
use std::any::Any;
use std::cell::{Cell, OnceCell};
use std::sync::Arc;
use swf::GradientSpread;
pub use wgpu;
pub use wgpu_profiler;

type Error = Box<dyn std::error::Error>;

#[macro_use]
pub mod utils;

mod bitmaps;
mod context3d;
mod globals;
mod pipelines;
mod pixel_bender;
pub mod target;

pub mod backend;
mod blend;
mod buffer_builder;
mod buffer_pool;
#[cfg(feature = "clap")]
pub mod clap;
pub mod descriptors;
mod dynamic_transforms;
mod filters;
mod layouts;
mod mesh;
mod shaders;
mod surface;

impl BitmapHandleImpl for Texture {}

/// 纹理被引用（用于绘制/取样）的累计次数。
///
/// 配合帧数就能算出「每帧平均引用多少个纹理」，和存活的纹理总数一比，
/// 就能判断是否存在大量「冷纹理」—— 那才是可以安全淘汰的部分。
static TEX_REF_COUNT: AtomicUsize = AtomicUsize::new(0);

/// 累计纹理引用次数。
pub fn texture_ref_count() -> usize {
    TEX_REF_COUNT.load(Ordering::Relaxed)
}

pub fn as_texture(handle: &BitmapHandle) -> &Texture {
    TEX_REF_COUNT.fetch_add(1, Ordering::Relaxed);
    <dyn Any>::downcast_ref(&*handle.0).unwrap()
}

pub fn raw_texture_as_texture(handle: &dyn RawTexture) -> &wgpu::Texture {
    <dyn Any>::downcast_ref(handle).unwrap()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Enum)]
pub enum MaskState {
    NoMask,
    DrawMaskStencil,
    DrawMaskedContent,
    ClearMaskStencil,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Pod, Zeroable)]
pub struct Transforms {
    world_matrix: [[f32; 4]; 4],
    mult_color: [f32; 4],
    add_color: [f32; 4],
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Pod, Zeroable)]
struct PosVertex {
    position: [f32; 2],
}

impl From<TessVertex> for PosVertex {
    fn from(vertex: TessVertex) -> Self {
        Self {
            position: [vertex.x, vertex.y],
        }
    }
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Pod, Zeroable)]
struct PosUvVertex {
    position: [f32; 2],
    uv: [f32; 3],
}

impl PosUvVertex {
    pub fn new(x: f32, y: f32, u: f32, v: f32, t: f32) -> Self {
        let position = [x, y];
        let uv = [u, v, t];
        Self { position, uv }
    }

    pub fn from_tessellator(vertex: TessVertex, texture_matrix: &[[f32; 3]; 3]) -> Self {
        let position = [vertex.x, vertex.y];
        let uv = Self::transform_uv(texture_matrix, vertex.x, vertex.y);
        Self { position, uv }
    }

    fn transform_uv(matrix: &[[f32; 3]; 3], x: f32, y: f32) -> [f32; 3] {
        [
            matrix[0][0] * x + matrix[1][0] * y + matrix[2][0],
            matrix[0][1] * x + matrix[1][1] * y + matrix[2][1],
            1.0,
        ]
    }
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Pod, Zeroable)]
struct PosColorVertex {
    position: [f32; 2],
    color: [f32; 4],
}

impl From<TessVertex> for PosColorVertex {
    fn from(vertex: TessVertex) -> Self {
        Self {
            position: [vertex.x, vertex.y],
            color: [
                f32::from(vertex.color.r) / 255.0,
                f32::from(vertex.color.g) / 255.0,
                f32::from(vertex.color.b) / 255.0,
                f32::from(vertex.color.a) / 255.0,
            ],
        }
    }
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Pod, Zeroable)]
struct GradientUniforms {
    focal_point: f32,
    interpolation: i32,
    shape: i32,
    repeat: i32,
}

impl From<TessGradient> for GradientUniforms {
    fn from(gradient: TessGradient) -> Self {
        Self {
            focal_point: gradient.focal_point.to_f32().clamp(-0.98, 0.98),
            interpolation: (gradient.interpolation == swf::GradientInterpolation::LinearRgb) as i32,
            shape: match gradient.gradient_type {
                GradientType::Linear => 1,
                GradientType::Radial => 2,
                GradientType::Focal => 3,
            },
            repeat: match gradient.repeat_mode {
                GradientSpread::Pad => 1,
                GradientSpread::Reflect => 2,
                GradientSpread::Repeat => 3,
            },
        }
    }
}

#[derive(Debug)]
pub enum QueueSyncHandle {
    AlreadyCopied {
        index: Option<wgpu::SubmissionIndex>,
        buffer: PoolEntry<wgpu::Buffer, BufferDimensions>,
        copy_dimensions: BufferDimensions,
        descriptors: Arc<Descriptors>,
    },
    NotCopied {
        handle: BitmapHandle,
        copy_area: PixelRegion,
        descriptors: Arc<Descriptors>,
        pool: Arc<BufferPool<wgpu::Buffer, BufferDimensions>>,
    },
}

impl SyncHandle for QueueSyncHandle {}

impl QueueSyncHandle {
    pub fn capture<R, F: FnOnce(&[u8], u32) -> R>(
        self,
        with_rgba: F,
        frame: &mut ActiveFrame,
    ) -> R {
        match self {
            QueueSyncHandle::AlreadyCopied {
                index,
                buffer,
                copy_dimensions,
                descriptors,
            } => capture_image(
                &descriptors.device,
                &buffer,
                &copy_dimensions,
                index,
                with_rgba,
            ),
            QueueSyncHandle::NotCopied {
                handle,
                copy_area,
                descriptors,
                pool,
            } => {
                let texture = as_texture(&handle);

                let buffer_dimensions = BufferDimensions::new(
                    copy_area.width() as usize,
                    copy_area.height() as usize,
                    texture.texture.format(),
                );

                let buffer = pool.take(&descriptors, buffer_dimensions.clone());
                frame.command_encoder.copy_texture_to_buffer(
                    wgpu::TexelCopyTextureInfo {
                        texture: &texture.texture,
                        mip_level: 0,
                        origin: wgpu::Origin3d {
                            x: copy_area.x_min,
                            y: copy_area.y_min,
                            z: 0,
                        },
                        aspect: wgpu::TextureAspect::All,
                    },
                    wgpu::TexelCopyBufferInfo {
                        buffer: &buffer,
                        layout: wgpu::TexelCopyBufferLayout {
                            offset: 0,
                            bytes_per_row: Some(buffer_dimensions.padded_bytes_per_row),
                            rows_per_image: None,
                        },
                    },
                    wgpu::Extent3d {
                        width: copy_area.width(),
                        height: copy_area.height(),
                        depth_or_array_layers: 1,
                    },
                );
                let index = frame.submit_direct(&descriptors);

                let image = capture_image(
                    &descriptors.device,
                    &buffer,
                    &buffer_dimensions,
                    Some(index),
                    with_rgba,
                );

                // After we've read pixels from a texture enough times, we'll store this buffer so that
                // future reads will be faster (it'll copy as part of the draw process instead)
                texture
                    .copy_count
                    .set(texture.copy_count.get().saturating_add(1));

                image
            }
        }
    }
}

// ---- SXDffle: GPU 资源字节统计 ----
//
// 真机证明内存大头在 /dev/kgsl-3d0（Adreno 显存）。要定位具体是谁，
// 必须把「位图纹理」和「Shape 网格缓冲」分开计量。
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

static GPU_TEX_BYTES: AtomicUsize = AtomicUsize::new(0);
static GPU_TEX_COUNT: AtomicUsize = AtomicUsize::new(0);

/// 返回 (位图纹理总字节, 位图纹理个数)。
pub use crate::mesh::mesh_gpu_stats;

// SXDffle 0.261179：离屏纹理池的回收统计。
static POOL_LIVE: AtomicUsize = AtomicUsize::new(0);
static POOL_LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);
static POOL_TRIMMED_POOLS: AtomicUsize = AtomicUsize::new(0);
static POOL_TRIMMED_BYTES: AtomicUsize = AtomicUsize::new(0);

/// 池子当前估算占用字节。
pub fn texture_pool_live_bytes() -> usize {
    POOL_LIVE_BYTES.load(Ordering::Relaxed)
}

/// `(当前桶数, 累计撤掉桶数, 累计撤掉估算字节)`。
pub fn texture_pool_stats() -> (usize, usize, usize) {
    (
        POOL_LIVE.load(Ordering::Relaxed),
        POOL_TRIMMED_POOLS.load(Ordering::Relaxed),
        POOL_TRIMMED_BYTES.load(Ordering::Relaxed),
    )
}

pub(crate) fn note_pool_trim(live: usize, live_bytes: u64, pools: u64, bytes: u64) {
    POOL_LIVE.store(live, Ordering::Relaxed);
    POOL_LIVE_BYTES.store(live_bytes as usize, Ordering::Relaxed);
    if pools > 0 {
        POOL_TRIMMED_POOLS.fetch_add(pools as usize, Ordering::Relaxed);
        POOL_TRIMMED_BYTES.fetch_add(bytes as usize, Ordering::Relaxed);
    }
}

// SXDffle 0.261182：**渲染四段计时**。
//
// 之前只看得到 CPU 侧：`帧阶段/帧 共 16ms`，对应 62fps。
// 但宿主按「已渲染帧数 / 墙钟时间」算出的是 **18fps（55ms/帧）** ——
// 中间那 39ms 完全在黑箱里。
//
// 四段拆开就能指认：
//   acquire  —— `get_current_texture()`，等 swapchain 有空位（vsync/合成器背压）
//   record   —— 录制命令（生成 draw call、写 upload buffer）
//   submit   —— `queue.submit()`，CPU 提交命令
//   present  —— `queue.present()`，交给合成器
//
// 经验判据：
//   acquire + present 大  → 等垂直同步 / GPU 没画完，**加多少 CPU 优化都没用**
//   record 大             → draw call 太多（Ruffle 的批处理不够）
//   submit 大             → 驱动在同步拷贝
pub static RENDER_PHASE_US: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

#[inline]
pub fn note_render_phase(i: usize, us: u64) {
    if i < 4 {
        RENDER_PHASE_US[i].fetch_add(us, Ordering::Relaxed);
    }
}

// SXDffle 0.261196：**画布尺寸 + MSAA 采样数**（Renderer 构造时写一次，宿主随时读）。
//
// 这是 03b「410MB = 4x MSAA 离屏 RT」和 06 台账 A4 唯一缺的输入 ——
// sample_count 从进场到现在一次都没被打印过，所以那条反推一直是「未验」。
// 主 target 的真实尺寸同样没打过：日志里只有 ANativeWindow 的 1080x2320，
// 而渲染目标可能按 stage 比例另建。三个数落下来，后面「MSAA 值多少内存」才有地基。
//
// 放在这里而不是直接打日志：本 crate 没有 `log` 依赖，
// 由宿主（sxdffle/src/embed.rs）在采样行里读 `target_info()` 输出。
static TARGET_INFO: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

#[inline]
pub fn note_target_info(width: u32, height: u32, sample_count: u32) {
    TARGET_INFO[0].store(width as u64, Ordering::Relaxed);
    TARGET_INFO[1].store(height as u64, Ordering::Relaxed);
    TARGET_INFO[2].store(sample_count as u64, Ordering::Relaxed);
}

/// `(宽, 高, sample_count)`；未初始化时全 0。
pub fn target_info() -> (u32, u32, u32) {
    (
        TARGET_INFO[0].load(Ordering::Relaxed) as u32,
        TARGET_INFO[1].load(Ordering::Relaxed) as u32,
        TARGET_INFO[2].load(Ordering::Relaxed) as u32,
    )
}

/// 累计微秒 `(acquire, record, submit, present)`。
pub fn render_phases_us() -> [u64; 4] {
    [
        RENDER_PHASE_US[0].load(Ordering::Relaxed),
        RENDER_PHASE_US[1].load(Ordering::Relaxed),
        RENDER_PHASE_US[2].load(Ordering::Relaxed),
        RENDER_PHASE_US[3].load(Ordering::Relaxed),
    ]
}

// SXDffle 0.261184：**每帧 draw call 数**。
//
// 这是「18fps 里那 39ms 在哪」最直接的判据。
// Ruffle 的 wgpu 后端每个 sprite 一次 draw（`draw_indexed(0..n, 0, i..i+1)`），
// 有 instancing 的机制但没有合并实例。若每帧 1000 次，按 Android GLES
// 单次 10~25µs 算就是 10~25ms —— 正好是缺口的量级。
pub static DRAW_CALLS: AtomicUsize = AtomicUsize::new(0);

#[inline]
pub fn note_draw_call() {
    DRAW_CALLS.fetch_add(1, Ordering::Relaxed);
}

pub fn draw_call_count() -> usize {
    DRAW_CALLS.load(Ordering::Relaxed)
}


// =======================================================================
// 0.261372：**位图纹理复用池（thread_local）** —— 治 churn / 治闪退。
//
// 369 真机：45 分钟纹理累计删除 **185,309 张**（存活仅 1,766），
// 同期 kgsl 从 120MB 单调涨到 **3348MB**、RSS 到 5.6GB 后 SIGSEGV。
// 机制：每张 AS3 BitmapData / cacheAsBitmap 缓存都建一张 GPU 纹理，销毁时
// GL 驱动不立即归还显存 → 滞留累积。
//
// `BitmapHandle` 不是 Send/Sync（trait 只要求 Any + Debug），所以池子只能是
// thread_local；我们的 GC 与渲染都在 sxdffle-embed 线程，满足这个前提。
// =======================================================================
const POOL_CAP_BYTES: usize = 96 * 1024 * 1024;

/// 0.261373：记住渲染线程 id —— 只有它创建纹理，也就只有它的 TLS 池有意义。
/// 其它线程（例如 GC 线程）归还的句柄直接丢弃：放进别的线程 TLS 里永远不会被取用，
/// 那等于换了个地方泄漏。
static POOL_THREAD: std::sync::Mutex<Option<std::thread::ThreadId>> = std::sync::Mutex::new(None);

/// 由后端在创建时登记渲染线程。
pub fn set_pool_thread(tid: std::thread::ThreadId) {
    if let Ok(mut g) = POOL_THREAD.lock() {
        *g = Some(tid);
    }
}

fn on_pool_thread() -> bool {
    POOL_THREAD
        .lock()
        .ok()
        .and_then(|g| *g)
        .map(|tid| tid == std::thread::current().id())
        .unwrap_or(false)
}

thread_local! {
    static POOL: std::cell::RefCell<Vec<(u32, u32, BitmapHandle)>> = const { std::cell::RefCell::new(Vec::new()) };
    static POOL_BYTES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static POOL_HITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static POOL_RETURNS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// 0.261375：全局镜像计数。
///
/// 池本身是 thread_local，但日志是在 **mem 监控线程**里打的 ——
/// 直接读 TLS 永远是 0（374 的「命中0 归还0」就是这么来的，池子可能一直在工作）。
/// 每次取用/归还顺手更新一份原子计数，日志读这份。
static POOL_HITS_G: AtomicUsize = AtomicUsize::new(0);
static POOL_RETURNS_G: AtomicUsize = AtomicUsize::new(0);
static POOL_BYTES_G: AtomicUsize = AtomicUsize::new(0);

/// `(命中次数, 归还次数, 池当前字节)`。
pub fn bitmap_pool_stats() -> (usize, usize, usize) {
    (
        POOL_HITS_G.load(Ordering::Relaxed),
        POOL_RETURNS_G.load(Ordering::Relaxed),
        POOL_BYTES_G.load(Ordering::Relaxed),
    )
}

/// 从池里取一张同尺寸纹理。
pub fn take_pooled_handle(width: u32, height: u32) -> Option<BitmapHandle> {
    POOL.with(|pool| {
        let mut pool = pool.borrow_mut();
        if let Some(pos) = pool.iter().position(|(w, h, _)| *w == width && *h == height) {
            let (w, h, handle) = pool.swap_remove(pos);
            POOL_BYTES.with(|c| c.set(c.get().saturating_sub((w as usize) * (h as usize) * 4)));
            POOL_HITS.with(|c| c.set(c.get() + 1));
            POOL_HITS_G.fetch_add(1, Ordering::Relaxed);
            POOL_BYTES_G.fetch_sub((w as usize) * (h as usize) * 4, Ordering::Relaxed);
            Some(handle)
        } else {
            None
        }
    })
}

/// 归还一张位图纹理（池满则交给驱动）。
pub fn return_pooled_handle(width: u32, height: u32, handle: BitmapHandle) {
    if !on_pool_thread() {
        drop(handle);
        return;
    }
    let bytes = (width as usize) * (height as usize) * 4;
    POOL.with(|pool| {
        let mut pool = pool.borrow_mut();
        let cur = POOL_BYTES.with(|c| c.get());
        if cur + bytes <= POOL_CAP_BYTES && pool.len() < 512 {
            pool.push((width, height, handle));
            POOL_BYTES.with(|c| c.set(cur + bytes));
            POOL_RETURNS.with(|c| c.set(c.get() + 1));
            POOL_RETURNS_G.fetch_add(1, Ordering::Relaxed);
            POOL_BYTES_G.fetch_add(bytes, Ordering::Relaxed);
        }
    });
}


// =======================================================================
// 0.261378：**GPU 非位图分配的累计计量**。
//
// 377 日志：kgsl 1,384MB，而位图账本只有 316+44MB —— 缺约 1GB 不明。
// 位图之外的 GPU 消费者只有三类：离屏纹理池（渲染目标）、顶点/索引缓冲、
// 以及 wgpu 内部的 staging。这里先把前两类的**累计创建量**记下来，
// 下一份日志就能判断那 1GB 是「持有」还是「churn」。
// =======================================================================
static POOL_TEX_ALLOC_BYTES: AtomicUsize = AtomicUsize::new(0);
static POOL_TEX_ALLOC_N: AtomicUsize = AtomicUsize::new(0);
static GPU_BUF_ALLOC_BYTES: AtomicUsize = AtomicUsize::new(0);
static GPU_BUF_ALLOC_N: AtomicUsize = AtomicUsize::new(0);


/// 0.261382：**离屏纹理尺寸直方图**。
///
/// 381 日志：29 分钟里离屏纹理累计创建 **36,771 张 / 12.3GB**（战斗时约 1GB/分钟），
/// 这是当前最大的 GPU churn 源，但不知道是「尺寸各不相同导致池命中不了」，
/// 还是「同一尺寸反复建」 —— 两者修法完全不同。
static OFFSCREEN_SIZE_HIST: std::sync::Mutex<Vec<((u32, u32), usize, usize)>> =
    std::sync::Mutex::new(Vec::new());

pub(crate) fn note_offscreen_size_pub(w: u32, h: u32, sample_count: u32) {
    let bytes = (w as usize) * (h as usize) * 4 * (sample_count.max(1) as usize);
    note_offscreen_size(w, h, bytes);
}

fn note_offscreen_size(w: u32, h: u32, bytes: usize) {
    if let Ok(mut v) = OFFSCREEN_SIZE_HIST.lock() {
        if let Some(e) = v.iter_mut().find(|(k, _, _)| *k == (w, h)) {
            e.1 += 1;
            e.2 += bytes;
        } else if v.len() < 512 {
            v.push(((w, h), 1, bytes));
        }
    }
}

/// `(去重尺寸数, 前 5 大尺寸 (宽,高,张数,MB))`。
pub fn offscreen_size_hist() -> (usize, Vec<(u32, u32, usize, usize)>) {
    let v = OFFSCREEN_SIZE_HIST.lock().map(|g| g.clone()).unwrap_or_default();
    let mut top: Vec<(u32, u32, usize, usize)> = v
        .iter()
        .map(|((w, h), n, b)| (*w, *h, *n, b / (1024 * 1024)))
        .collect();
    top.sort_by(|a, b| b.3.cmp(&a.3));
    top.truncate(5);
    (v.len(), top)
}
pub(crate) fn note_pool_texture_alloc(bytes: usize) {
    if bytes > 0 {
        POOL_TEX_ALLOC_BYTES.fetch_add(bytes, Ordering::Relaxed);
        POOL_TEX_ALLOC_N.fetch_add(1, Ordering::Relaxed);
    }
}

pub(crate) fn note_gpu_buffer_alloc(bytes: usize) {
    if bytes > 0 {
        GPU_BUF_ALLOC_BYTES.fetch_add(bytes, Ordering::Relaxed);
        GPU_BUF_ALLOC_N.fetch_add(1, Ordering::Relaxed);
    }
}

/// `(离屏纹理累计字节, 张数, 缓冲累计字节, 个)`。
pub fn gpu_aux_alloc_stats() -> (usize, usize, usize, usize) {
    (
        POOL_TEX_ALLOC_BYTES.load(Ordering::Relaxed),
        POOL_TEX_ALLOC_N.load(Ordering::Relaxed),
        GPU_BUF_ALLOC_BYTES.load(Ordering::Relaxed),
        GPU_BUF_ALLOC_N.load(Ordering::Relaxed),
    )
}
pub fn texture_gpu_stats() -> (usize, usize) {
    (
        GPU_TEX_BYTES.load(Ordering::Relaxed),
        GPU_TEX_COUNT.load(Ordering::Relaxed),
    )
}

/// 0.261369：**纹理分配/释放的累计计数与字节**。
///
/// 368 数据疑点：战报里 kgsl 480→1132→1489，而位图账本 590→288 反向下降。
/// 若「累计建/删」远大于存活数，说明 kgsl 高是**驱动对释放纹理的滞留**（churn），
/// 而不是我们真的还持有那么多 —— 那策略应该是减少创建/销毁，而不是继续压账本。
static GPU_TEX_ALLOC_N: AtomicUsize = AtomicUsize::new(0);
static GPU_TEX_ALLOC_BYTES: AtomicUsize = AtomicUsize::new(0);
static GPU_TEX_FREE_N: AtomicUsize = AtomicUsize::new(0);
static GPU_TEX_FREE_BYTES: AtomicUsize = AtomicUsize::new(0);

/// `(累计建张数, 累计建字节, 累计删张数, 累计删字节)`。
pub fn texture_churn_stats() -> (usize, usize, usize, usize) {
    (
        GPU_TEX_ALLOC_N.load(Ordering::Relaxed),
        GPU_TEX_ALLOC_BYTES.load(Ordering::Relaxed),
        GPU_TEX_FREE_N.load(Ordering::Relaxed),
        GPU_TEX_FREE_BYTES.load(Ordering::Relaxed),
    )
}

pub(crate) fn note_texture_alloc(bytes: usize) {
    if bytes > 0 {
        GPU_TEX_BYTES.fetch_add(bytes, Ordering::Relaxed);
        GPU_TEX_COUNT.fetch_add(1, Ordering::Relaxed);
        GPU_TEX_ALLOC_N.fetch_add(1, Ordering::Relaxed);
        GPU_TEX_ALLOC_BYTES.fetch_add(bytes, Ordering::Relaxed);
    }
}

pub(crate) fn note_texture_free(bytes: usize) {
    if bytes > 0 {
        GPU_TEX_BYTES.fetch_sub(bytes, Ordering::Relaxed);
        GPU_TEX_COUNT.fetch_sub(1, Ordering::Relaxed);
        GPU_TEX_FREE_N.fetch_add(1, Ordering::Relaxed);
        GPU_TEX_FREE_BYTES.fetch_add(bytes, Ordering::Relaxed);
    }
}

/// 至少被绘制过一次的纹理数量（冷热判断用）。
static TEX_USED_COUNT: AtomicUsize = AtomicUsize::new(0);

/// 返回「曾被绘制过」的纹理数量。
pub fn texture_used_count() -> usize {
    TEX_USED_COUNT.load(Ordering::Relaxed)
}

static TEX_BUCKETS: [AtomicUsize; 6] = [
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
];

/// 位图纹理尺寸分布：≤32 / ≤64 / ≤128 / ≤256 / ≤512 / >512（按长边）。
///
/// 用来判断显存放大是否来自「大量小纹理」—— 小纹理在 GPU 上有固定粒度的
/// 对齐与元数据开销，数量一多，实际占用会远超像素字节。
pub fn texture_size_histogram() -> [usize; 6] {
    [
        TEX_BUCKETS[0].load(Ordering::Relaxed),
        TEX_BUCKETS[1].load(Ordering::Relaxed),
        TEX_BUCKETS[2].load(Ordering::Relaxed),
        TEX_BUCKETS[3].load(Ordering::Relaxed),
        TEX_BUCKETS[4].load(Ordering::Relaxed),
        TEX_BUCKETS[5].load(Ordering::Relaxed),
    ]
}

/// 记录一张纹理的尺寸档位（创建时调用一次）。
pub(crate) fn note_texture_size(max_side: u32) {
    let idx = match max_side {
        0..=32 => 0,
        33..=64 => 1,
        65..=128 => 2,
        129..=256 => 3,
        257..=512 => 4,
        _ => 5,
    };
    TEX_BUCKETS[idx].fetch_add(1, Ordering::Relaxed);
}

#[derive(Debug)]
pub struct Texture {
    pub(crate) texture: wgpu::Texture,
    repeating_linear: OnceCell<BitmapBinds>,
    repeating_nearest: OnceCell<BitmapBinds>,
    clamped_linear: OnceCell<BitmapBinds>,
    clamped_nearest: OnceCell<BitmapBinds>,
    copy_count: Cell<u8>,
    /// 纹理字节数（宽 × 高 × 4），用于 GPU 内存统计
    pub(crate) gpu_bytes: usize,
    /// 是否至少被绘制过一次。
    ///
    /// 只有在真正参与绘制时才会创建 bind group（且之后被 OnceCell 缓存），
    /// 所以这个标记等价于「这张纹理进过画面」。
    /// 存活但从未被画过的纹理 = 冷纹理，是唯一可以安全淘汰的部分。
    pub(crate) used: Cell<bool>,
}

impl Drop for Texture {
    fn drop(&mut self) {
        note_texture_free(self.gpu_bytes);
        // used 计数也要随纹理销毁一起回退，否则会累加成"曾被绘制 39912 / 存活 6123"
        if self.used.get() {
            TEX_USED_COUNT.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

impl Texture {
    pub fn bind_group(
        &self,
        repeating: bool,
        smoothed: bool,
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        handle: BitmapHandle,
        samplers: &BitmapSamplers,
    ) -> &BitmapBinds {
        let bind = match (repeating, smoothed) {
            (true, true) => &self.repeating_linear,
            (true, false) => &self.repeating_nearest,
            (false, true) => &self.clamped_linear,
            (false, false) => &self.clamped_nearest,
        };
        bind.get_or_init(|| {
            if !self.used.get() {
                self.used.set(true);
                TEX_USED_COUNT.fetch_add(1, Ordering::Relaxed);
            }
            BitmapBinds::new(
                device,
                layout,
                samplers.get_sampler(repeating, smoothed),
                self.texture.create_view(&Default::default()),
                create_debug_label!("Bitmap {:?} bind group (smoothed: {})", handle.0, smoothed),
            )
        })
    }
}

/// 0.261377：这张位图纹理是否至少被绘制过一次（用于优先撤「从未画」的纹理）。
pub fn handle_used(handle: &BitmapHandle) -> bool {
    let any: &dyn std::any::Any = &*handle.0;
    match any.downcast_ref::<Texture>() {
        Some(tex) => tex.used.get(),
        None => true,
    }
}
// ---------------------------------------------------------------------------
// SXDffle iOS：每帧绘制统计（判断 Metal 命令缓冲堆积）
// ---------------------------------------------------------------------------
use std::sync::atomic::Ordering as SxdOrdering;

static SXD_CHUNKS: AtomicU64 = AtomicU64::new(0);
static SXD_CACHE_ENTRIES: AtomicU64 = AtomicU64::new(0);
static SXD_OFFSCREENS: AtomicU64 = AtomicU64::new(0);
static SXD_FRAMES: AtomicU64 = AtomicU64::new(0);

pub fn note_chunks(n: u64) {
    SXD_CHUNKS.fetch_add(n, SxdOrdering::Relaxed);
}

pub fn note_cache_entry() {
    SXD_CACHE_ENTRIES.fetch_add(1, SxdOrdering::Relaxed);
}

pub fn note_offscreen() {
    SXD_OFFSCREENS.fetch_add(1, SxdOrdering::Relaxed);
}

pub fn note_frame() {
    SXD_FRAMES.fetch_add(1, SxdOrdering::Relaxed);
}

/// 返回累计 (chunks, cache entries, offscreen 调用, frames)。
pub fn draw_stats() -> (u64, u64, u64, u64) {
    (
        SXD_CHUNKS.load(SxdOrdering::Relaxed),
        SXD_CACHE_ENTRIES.load(SxdOrdering::Relaxed),
        SXD_OFFSCREENS.load(SxdOrdering::Relaxed),
        SXD_FRAMES.load(SxdOrdering::Relaxed),
    )
}
