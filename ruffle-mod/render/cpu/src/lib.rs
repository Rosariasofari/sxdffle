//! SXDffle CPU（软件）渲染后端 —— 去掉 GPU 路径的 fork。
//!
//! 0.261439：**支持离屏纹理与位图缓存（CAB）** —— 这是文字/文本域能显示的关键。
//! ruffle 的文字先渲染进一张离屏位图（cache entry），主画布再用 RenderBitmap 把它画出来；
//! 之前只实现主画布路径，所以位图有、文字没有。

use fnv::FnvHashMap;
use ruffle_render::backend::{
    BitmapCacheEntry, Context3D, Context3DProfile, PixelBenderOutput, PixelBenderTarget,
    RenderBackend, ShapeHandle, ShapeHandleImpl, ViewportDimensions,
};
use ruffle_render::bitmap::{
    Bitmap, BitmapFormat, BitmapHandle, BitmapHandleImpl, BitmapSource, PixelRegion, RgbaBufRead,
    SyncHandle,
};
use ruffle_render::commands::{Command, CommandList};
use ruffle_render::error::Error;
use ruffle_render::matrix::Matrix;
use ruffle_render::pixel_bender::{PixelBenderShader, PixelBenderShaderHandle};
use ruffle_render::pixel_bender_support::PixelBenderShaderArgument;
use ruffle_render::quality::StageQuality;
use ruffle_render::shape_utils::DistilledShape;
use ruffle_render::tessellator::{DrawType, Mesh, ShapeTessellator};
use ruffle_render::transform::Transform;
use std::any::Any;
use std::borrow::Cow;
use std::sync::Mutex;
use std::sync::Arc;
use swf::{Color, ColorTransform};
use vello_cpu::color::{AlphaColor, PremulRgba8, Srgb};
use vello_cpu::kurbo::{Affine, BezPath, Rect};
use vello_cpu::peniko::{ImageQuality, ImageSampler};
use vello_cpu::{Image, ImageSource, Pixmap, RenderContext, Resources};

/// 位图句柄：持有 CPU 像素。用 `Mutex<Arc<Pixmap>>` 是为了让离屏渲染（文字缓存）
/// 能在同一句柄上换掉整张像素，而主画布绘制时只短暂加锁克隆 Arc。
/// 0.261463: CPU 后端位图内存账目（相当于 GPU 线的「纹理归属」）。
pub static CPU_TEX_BYTES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
pub static CPU_TEX_COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn tex_bytes(p: &Pixmap) -> usize {
    p.width() as usize * p.height() as usize * 4
}

pub struct CpuBitmapHandle {
    pixmap: Mutex<Arc<Pixmap>>,
}

impl std::fmt::Debug for CpuBitmapHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let pm = self.pixmap.lock().ok();
        f.debug_struct("CpuBitmapHandle")
            .field("w", &pm.as_ref().map(|p| p.width()))
            .field("h", &pm.as_ref().map(|p| p.height()))
            .finish()
    }
}

impl BitmapHandleImpl for CpuBitmapHandle {}

impl Drop for CpuBitmapHandle {
    fn drop(&mut self) {
        if let Ok(g) = self.pixmap.lock() {
            CPU_TEX_BYTES.fetch_sub(tex_bytes(&g), std::sync::atomic::Ordering::Relaxed);
            CPU_TEX_COUNT.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

fn handle_of(handle: &BitmapHandle) -> Option<&CpuBitmapHandle> {
    let any: &dyn Any = &*handle.0;
    any.downcast_ref::<CpuBitmapHandle>()
}

fn handle_pixmap(handle: &BitmapHandle) -> Option<Arc<Pixmap>> {
    let h = handle_of(handle)?;
    let g = h.pixmap.lock().ok()?;
    Some(g.clone())
}

/// 把 ruffle 的位图数据转成 vello 的 Pixmap（premultiplied RGBA8）。
fn bitmap_to_pixmap(bitmap: &Bitmap<'_>) -> Option<Arc<Pixmap>> {
    let w = u16::try_from(bitmap.width()).ok()?;
    let h = u16::try_from(bitmap.height()).ok()?;
    if w == 0 || h == 0 {
        return None;
    }
    let data = bitmap.data();
    let mut pixmap = Pixmap::new(w, h);
    {
        let out = pixmap.data_mut();
        match bitmap.format() {
            BitmapFormat::Rgba => {
                for (dst, px) in out.iter_mut().zip(data.chunks_exact(4)) {
                    *dst = PremulRgba8 { r: px[0], g: px[1], b: px[2], a: px[3] };
                }
            }
            BitmapFormat::Rgb => {
                for (dst, px) in out.iter_mut().zip(data.chunks_exact(3)) {
                    *dst = PremulRgba8 { r: px[0], g: px[1], b: px[2], a: 255 };
                }
            }
            _ => return None,
        }
    }
    Some(Arc::new(pixmap))
}

fn to_affine(m: &Matrix) -> Affine {
    Affine::new([
        m.a as f64, m.b as f64, m.c as f64, m.d as f64, m.tx.to_pixels(), m.ty.to_pixels(),
    ])
}

/// 0.261445: 应用 Flash 的 ColorTransform（乘 + 加，逐通道）。
///
/// 之前完全忽略它：被染色的形状（很多 UI 底板/高亮）都以原始白色画出来，
/// 看起来就是一块块白方块。
fn apply_ct(color: Color, ct: &swf::ColorTransform) -> Color {
    let m = ct.mult_rgba_normalized();
    let a = ct.add_rgba_normalized();
    let f = |c: u8, i: usize| -> u8 {
        (((c as f32 / 255.0) * m[i] + a[i]) * 255.0).clamp(0.0, 255.0) as u8
    };
    Color { r: f(color.r, 0), g: f(color.g, 1), b: f(color.b, 2), a: f(color.a, 3) }
}

/// 0.261459: Flash 混合模式 → vello 混合模式。
///
/// 之前完全忽略混合模式（只画内容），乘模式的黑/白层就被当成普通不透明层画出来，
/// 主城里那块黑色矩形就是这么来的。
fn map_blend(mode: swf::BlendMode) -> vello_cpu::peniko::BlendMode {
    use swf::BlendMode as S;
    use vello_cpu::peniko::{BlendMode as V, Compose, Mix};
    let src_over = Compose::SrcOver;
    match mode {
        S::Normal | S::Layer => V::new(Mix::Normal, src_over),
        S::Multiply => V::new(Mix::Multiply, src_over),
        S::Screen => V::new(Mix::Screen, src_over),
        S::Lighten => V::new(Mix::Lighten, src_over),
        S::Darken => V::new(Mix::Darken, src_over),
        S::Difference => V::new(Mix::Difference, src_over),
        S::Overlay => V::new(Mix::Overlay, src_over),
        S::HardLight => V::new(Mix::HardLight, src_over),
        S::Add => V::new(Mix::Normal, Compose::Plus),
        _ => V::new(Mix::Normal, src_over),
    }
}

fn to_color(color: Color) -> AlphaColor<Srgb> {
    AlphaColor::new([
        color.r as f32 / 255.0,
        color.g as f32 / 255.0,
        color.b as f32 / 255.0,
        color.a as f32 / 255.0,
    ])
}

/// 形状句柄：注册时三角化，绘制时按颜色合并成路径。
pub struct CpuShapeHandle {
    pub mesh: Mesh,
    pub pixmaps: FnvHashMap<u16, Arc<Pixmap>>,
}

impl std::fmt::Debug for CpuShapeHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CpuShapeHandle").field("draws", &self.mesh.draws.len()).finish()
    }
}

impl ShapeHandleImpl for CpuShapeHandle {}

/// 离屏渲染完成句柄（CPU 后端是同步完成的，占位即可）。
#[derive(Debug)]
pub struct CpuSyncHandle;
impl SyncHandle for CpuSyncHandle {}

/// 0.261458: 形状里「位图填充」的绘制次数 / 拿不到位图的次数。
/// 黑块（面板背景缺失）就是后者造成的。
pub static SHAPE_BITMAP_DRAWS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
pub static SHAPE_BITMAP_MISSING: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

#[derive(Default)]
pub struct DrawStats {
    pub bitmap: u32,
    pub bitmap_missing: u32,
    pub shape: u32,
    pub rect: u32,
    pub white_rect: u32,
    pub blend: u32,
    pub alpha_mask: u32,
    pub mask_depth: u32,
    pub white_in_mask: u32,
    pub black_rect: u32,
    pub black_samples: Vec<String>,
    pub lines: u32,
    pub stage3d: u32,
    pub shader_blend: u32,
    pub cab: u32,
    pub build_ms: f32,
    pub render_ms: f32,
    pub samples: Vec<String>,
}

pub struct CpuRenderBackend {
    width: u32,
    height: u32,
    frame: Pixmap,
    quality: StageQuality,
    /// 0.261455: 复用 RenderContext/Resources —— 每帧新建会频繁起停多线程 dispatch，
    /// 触发 vello_cpu 的 MaybePresent 竞态 panic。
    ctx: Option<RenderContext>,
    res: Option<Resources>,
    /// 离屏（CAB/文字）用的上下文，按尺寸缓存复用。
    off_ctx: Option<(u16, u16, RenderContext, Resources)>,
    /// 0.261456: 离屏渲染复用同一个 ctx（尺寸变化用 reset_and_resize），
    /// 避免每帧为每个 CAB 新建 dispatcher（那是 panic 的来源）。
    off_pair: Option<(RenderContext, Resources)>,
    last_build_ms: f32,
    last_render_ms: f32,
}

impl CpuRenderBackend {
    pub fn new(width: u32, height: u32) -> Self {
        let w = u16::try_from(width).unwrap_or(1600);
        let h = u16::try_from(height).unwrap_or(900);
        Self {
            width: w as u32,
            height: h as u32,
            frame: Pixmap::new(w, h),
            quality: StageQuality::High,
            ctx: Some(RenderContext::new(w, h)),
            res: Some(Resources::new()),
            off_ctx: None,
            off_pair: None,
            last_build_ms: 0.0,
            last_render_ms: 0.0,
        }
    }

    /// 当前帧的 RGBA 缓冲（premultiplied），供宿主拷到窗口。
    pub fn frame_data(&self) -> &[PremulRgba8] {
        self.frame.data()
    }

    pub fn frame_size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn sample_quality(&self) -> ImageQuality {
        if matches!(self.quality, StageQuality::Low | StageQuality::Medium) {
            ImageQuality::Low
        } else {
            ImageQuality::Medium
        }
    }

    /// 0.261441: 支持 PixelRegion（字形图集）。
    ///
    /// 字体渲染有两种：字形形状（RenderShape）和字形图集（RenderBitmap + region）。
    /// 之前忽略 region，整张图集被当成一张大图画出去，文字就完全不对/不出现。
    fn draw_bitmap(
        &self,
        ctx: &mut RenderContext,
        bitmap: &BitmapHandle,
        transform: &Transform,
        region: &PixelRegion,
    ) {
        let Some(pixmap) = handle_pixmap(bitmap) else { return };
        let (tw, th) = (pixmap.width() as u32, pixmap.height() as u32);
        let x0 = region.x_min.min(tw) as f64;
        let y0 = region.y_min.min(th) as f64;
        let x1 = region.x_max.min(tw) as f64;
        let y1 = region.y_max.min(th) as f64;
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        let paint: Image = Image {
            image: ImageSource::Pixmap(pixmap),
            sampler: ImageSampler {
                x_extend: vello_cpu::peniko::Extend::Pad,
                y_extend: vello_cpu::peniko::Extend::Pad,
                quality: self.sample_quality(),
                alpha: 1.0,
            },
        };
        ctx.set_paint(paint);
        ctx.set_transform(to_affine(&transform.matrix));
        // 采样偏移：让局部坐标 (x0,y0) 对应图像像素 (0,0)。
        ctx.set_paint_transform(Affine::translate((-x0, -y0)));
        ctx.fill_rect(&Rect::new(x0, y0, x1, y1));
        ctx.reset_paint_transform();
        ctx.reset_transform();
    }

    /// 0.261485：线条绘制。
    ///
    /// ruffle 的 DrawLine / DrawLineRect 只给一个“单位方框”的矩阵：
    ///   · DrawLine     = 单位方框上边（(0,0)→(1,0)）画一条 1px 线
    ///   · DrawLineRect = 单位方框的四条边（线框）
    /// 之前直接丢弃，所有描边类 UI（细边框、分隔线、选中框）都缺。
    fn draw_line(&self, ctx: &mut RenderContext, color: Color, matrix: &Matrix, rect: bool) {
        let m = to_affine(matrix);
        let c = apply_ct(color, &ColorTransform::IDENTITY);
        if c.a == 0 {
            return;
        }
        ctx.set_paint(to_color(c));
        ctx.set_stroke(vello_cpu::kurbo::Stroke::new(1.0));
        let mut path = BezPath::new();
        if rect {
            let pts = [(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0), (0.0, 0.0)];
            for (i, (x, y)) in pts.iter().enumerate() {
                let pt = m * vello_cpu::kurbo::Point::new(*x, *y);
                if i == 0 {
                    path.move_to((pt.x, pt.y));
                } else {
                    path.line_to((pt.x, pt.y));
                }
            }
        } else {
            let a = m * vello_cpu::kurbo::Point::new(0.0, 0.0);
            let b = m * vello_cpu::kurbo::Point::new(1.0, 0.0);
            path.move_to((a.x, a.y));
            path.line_to((b.x, b.y));
        }
        ctx.stroke_path(&path);
    }

    fn draw_rect(&self, ctx: &mut RenderContext, color: Color, matrix: &Matrix, ct: &swf::ColorTransform) {
        // 0.261439: vello 的 fill_rect 按设备坐标解释，不跟随当前变换。
        // 所以先把单位矩形四角变换到目标空间，再用路径填充。
        let m = to_affine(matrix);
        let pts = [(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)];
        let mut path = BezPath::new();
        for (idx, (x, y)) in pts.iter().enumerate() {
            let pt = m * vello_cpu::kurbo::Point::new(*x, *y);
            if idx == 0 {
                path.move_to((pt.x, pt.y));
            } else {
                path.line_to((pt.x, pt.y));
            }
        }
        path.close_path();
        ctx.set_paint(to_color(apply_ct(color, ct)));
        ctx.fill_path(&path);
    }

    /// 三角网格光栅化：同色三角形合并成一条 BezPath 再一次填充。
    fn draw_shape(&self, ctx: &mut RenderContext, shape: &ShapeHandle, transform: &Transform) {
        let ct = &transform.color_transform;
        let any: &dyn Any = &*shape.0;
        let Some(h) = any.downcast_ref::<CpuShapeHandle>() else { return };
        ctx.set_transform(to_affine(&transform.matrix));
        for draw in &h.mesh.draws {
            if let DrawType::Bitmap(bitmap) = &draw.draw_type {
                SHAPE_BITMAP_DRAWS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let Some(pixmap) = h.pixmaps.get(&bitmap.bitmap_id).cloned() else {
                    SHAPE_BITMAP_MISSING.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    continue;
                };
                let mut path = BezPath::new();
                for tri in draw.indices.chunks_exact(3) {
                    let (Some(a), Some(b), Some(c)) = (
                        draw.vertices.get(tri[0] as usize),
                        draw.vertices.get(tri[1] as usize),
                        draw.vertices.get(tri[2] as usize),
                    ) else { continue };
                    path.move_to((a.x as f64, a.y as f64));
                    path.line_to((b.x as f64, b.y as f64));
                    path.line_to((c.x as f64, c.y as f64));
                    path.close_path();
                }
                let quality = if bitmap.is_smoothed { ImageQuality::Medium } else { ImageQuality::Low };
                // 0.261482：位图填充的矩阵修正。
                //
                // ruffle 的 Bitmap.matrix 是 **3x3**，由 swf_bitmap_to_gl_matrix 生成：
                //   形状像素坐标 → 归一化 UV（已经除以 bitmap 宽高、并把 SWF 的 twips 乘过 20）
                // 而 vello 的 image paint 是按 **像素** 采样的，
                // 所以 paint_transform 要再乘一个 (w,h) 缩放：
                //   pixel = (w,h) ∘ matrix3(uv)
                // 之前按 2x3 像素矩阵去用，等于完全错的映射 → 采样到图集白边（地图整片白）。
                let mm = &bitmap.matrix;
                let to_uv = Affine::new([
                    mm[0][0] as f64,
                    mm[1][0] as f64,
                    mm[0][1] as f64,
                    mm[1][1] as f64,
                    mm[0][2] as f64,
                    mm[1][2] as f64,
                ]);
                let px_w = pixmap.width() as f64;
                let px_h = pixmap.height() as f64;
                let pad = vello_cpu::peniko::Extend::Pad;
                let rep = vello_cpu::peniko::Extend::Repeat;
                let (ex, ey) = if bitmap.is_repeating { (rep, rep) } else { (pad, pad) };
                ctx.set_paint(Image {
                    image: ImageSource::Pixmap(pixmap),
                    sampler: ImageSampler {
                        x_extend: ex,
                        y_extend: ey,
                        quality,
                        alpha: 1.0,
                    },
                });
                ctx.set_paint_transform(Affine::scale_non_uniform(px_w, px_h) * to_uv);
                ctx.fill_path(&path);
                ctx.reset_paint_transform();
                continue;
            }
            // 0.261484：渐变填充（架构级补齐）。
            //
            // ruffle 的 DrawType::Gradient 带一个 3x3 矩阵，把形状空间映射到**归一化渐变空间**
            // （0..1，线性渐变沿 x 轴，中心在 0.5）。之前把它当纯色平均色画，所有渐变 UI 颜色都会偏。
            if let DrawType::Gradient { matrix, gradient } = &draw.draw_type {
                let Some(g) = h.mesh.gradients.get(*gradient) else { continue };
                if g.records.len() < 2 {
                    continue;
                }
                let mut stops = vello_cpu::peniko::ColorStops::new();
                for rec in &g.records {
                    stops.push(vello_cpu::peniko::ColorStop {
                        offset: rec.ratio as f32 / 255.0,
                        color: to_color(rec.color).into(),
                    });
                }
                let ext = match g.repeat_mode {
                    swf::GradientSpread::Pad => vello_cpu::peniko::Extend::Pad,
                    swf::GradientSpread::Repeat => vello_cpu::peniko::Extend::Repeat,
                    swf::GradientSpread::Reflect => vello_cpu::peniko::Extend::Reflect,
                };
                let mut grad = match g.gradient_type {
                    ruffle_render::shape_utils::GradientType::Linear => {
                        vello_cpu::peniko::Gradient::new_linear((0.0f32, 0.5f32), (1.0f32, 0.5f32))
                    }
                    _ => vello_cpu::peniko::Gradient::new_radial((0.5f32, 0.5f32), 0.5f32),
                };
                grad.stops = stops;
                grad.extend = ext;
                let mut path = BezPath::new();
                for tri in draw.indices.chunks_exact(3) {
                    let (Some(a), Some(b), Some(c)) = (
                        draw.vertices.get(tri[0] as usize),
                        draw.vertices.get(tri[1] as usize),
                        draw.vertices.get(tri[2] as usize),
                    ) else { continue };
                    path.move_to((a.x as f64, a.y as f64));
                    path.line_to((b.x as f64, b.y as f64));
                    path.line_to((c.x as f64, c.y as f64));
                    path.close_path();
                }
                ctx.set_paint(grad);
                let grad_aff = Affine::new([
                    matrix[0][0] as f64,
                    matrix[1][0] as f64,
                    matrix[0][1] as f64,
                    matrix[1][1] as f64,
                    matrix[0][2] as f64,
                    matrix[1][2] as f64,
                ]);
                // 实验：vello 的渐变画笔用的是「渐变空间→局部空间」，和图片画笔相反，
                // 所以这里取逆矩阵。
                ctx.set_paint_transform(grad_aff.inverse());
                ctx.fill_path(&path);
                ctx.reset_paint_transform();
                continue;
            }
            let mut groups: FnvHashMap<(u8, u8, u8, u8), BezPath> = FnvHashMap::default();
            for tri in draw.indices.chunks_exact(3) {
                let (Some(a), Some(b), Some(c)) = (
                    draw.vertices.get(tri[0] as usize),
                    draw.vertices.get(tri[1] as usize),
                    draw.vertices.get(tri[2] as usize),
                ) else { continue };
                let avg = |get: fn(&swf::Color) -> u8| {
                    ((get(&a.color) as u16 + get(&b.color) as u16 + get(&c.color) as u16) / 3) as u8
                };
                let raw = Color { r: avg(|c| c.r), g: avg(|c| c.g), b: avg(|c| c.b), a: avg(|c| c.a) };
                let c2 = apply_ct(raw, ct);
                let key = (c2.r, c2.g, c2.b, c2.a);
                let path = groups.entry(key).or_default();
                path.move_to((a.x as f64, a.y as f64));
                path.line_to((b.x as f64, b.y as f64));
                path.line_to((c.x as f64, c.y as f64));
                path.close_path();
            }
            for ((r, g, b, a), path) in groups {
                ctx.set_paint(to_color(Color { r, g, b, a }));
                ctx.fill_path(&path);
            }
        }
        ctx.reset_transform();
    }

    /// 0.261446: 诊断统计 —— 定位「白色方块」到底是缺位图、blend 还是裁剪。
    fn scan_commands(&self, ctx: &CommandList, s: &mut DrawStats) {
        for command in ctx.commands.iter() {
            match command {
                Command::RenderBitmap { bitmap, .. } => {
                    s.bitmap += 1;
                    if handle_pixmap(bitmap).is_none() {
                        s.bitmap_missing += 1;
                    }
                }
                Command::RenderShape { .. } => s.shape += 1,
                Command::DrawRect { color, matrix } => {
                    s.rect += 1;
                    if color.r <= 16 && color.g <= 16 && color.b <= 16 && color.a >= 128 {
                        s.black_rect += 1;
                        if s.black_samples.len() < 4 && s.mask_depth == 0 {
                            let m = matrix;
                            s.black_samples.push(format!(
                                "({:.0},{:.0} {:.0}x{:.0} a{})",
                                m.tx.to_pixels(), m.ty.to_pixels(), m.a, m.d, color.a
                            ));
                        }
                    }
                    if color.r >= 240 && color.g >= 240 && color.b >= 240 && color.a >= 200 {
                        s.white_rect += 1;
                        if s.mask_depth > 0 {
                            s.white_in_mask += 1;
                        } else {
                            let m = matrix;
                            let x = m.tx.to_pixels();
                            let y = m.ty.to_pixels();
                            if s.samples.len() < 6 {
                                s.samples.push(format!("({:.0},{:.0} {:.0}x{:.0})", x, y, m.a * 1.0, m.d * 1.0));
                            }
                        }
                    }
                }
                Command::DrawLine { .. } | Command::DrawLineRect { .. } => s.lines += 1,
                Command::RenderStage3D { .. } => s.stage3d += 1,
                Command::PushMask => s.mask_depth += 1,
                Command::PopMask => s.mask_depth = s.mask_depth.saturating_sub(1),
                Command::Blend(list, mode) => {
                    if matches!(mode, ruffle_render::commands::RenderBlendMode::Shader(_)) {
                        s.shader_blend += 1;
                    }
                    s.blend += 1;
                    self.scan_commands(list, s);
                }
                Command::RenderAlphaMask { maskee_commands, mask_commands } => {
                    s.alpha_mask += 1;
                    self.scan_commands(maskee_commands, s);
                    self.scan_commands(mask_commands, s);
                }
                _ => {}
            }
        }
    }
    fn run_commands(&self, ctx: &mut RenderContext, commands: &CommandList) {
        self.run_commands_inner(ctx, commands, true)
    }

    /// 0.261465: 离屏（CAB）渲染时不做遮罩裁剪 —— CAB 内容已经是自身坐标系，
    /// 再按遮罩裁剪会把整张图裁空（聊天面板整块变黑就是这么来的）。
    fn run_commands_no_clip(&self, ctx: &mut RenderContext, commands: &CommandList) {
        self.run_commands_inner(ctx, commands, false)
    }

    fn run_commands_inner(&self, ctx: &mut RenderContext, commands: &CommandList, do_clip: bool) {
        // 0.261462: 恢复 scrollRect 的矩形裁剪。
        //
        // 0.1 的 vello 在 clip_path + 多线程下会 panic，所以之前只能「丢弃遮罩矩形」；
        // 升到 0.4 后已稳定（0 panic / 983 帧），这里重新开启：
        // PushMask → 收集 → ActivateMask：若全是 DrawRect，就 push_clip_path（零分配、不整屏合成）。
        let cpu_rect_clip = do_clip;
        let mut collecting: Option<Vec<Command>> = None;
        let mut clip_depth: usize = 0;
        // 0.261471: DeactivateMask → PopMask 之间的绘制要整体丢弃 —— 那是 Flash 的
        // 模板缓冲复位段（scrollRect 重画白矩形 / Stencil 遮罩画遮罩形状本身）。
        // 之前只丢白矩形，形状遮罩（黑色实心块）就漏进画面，主城聊天面板的黑块就是它。
        let mut skip_after_mask: usize = 0;
        // 0.261452: 遮罩用「丢弃遮罩几何」的近似策略。
        //
        // 已知事实（真机统计）：每帧 18~22 条 DrawRect(WHITE) 全部位于 PushMask…PopMask 之间，
        // 它们是 scrollRect 的裁剪矩形 + DeactivateMask 后的复位矩形。
        // clip_path/clip_layer 两条路都不行：clip_path 在多线程 dispatch 上 panic，
        // clip_layer 要整屏合成（72ms/帧）。
        //
        // 所以现在：遮罩指令一律不画（它们本来就不该出现在画面上），内容照常画（暂不裁剪）。
        // 这样白块消失、性能回到 ~20ms；后续再按矩形做几何裁剪。
        for command in commands.commands.iter() {
            if cpu_rect_clip {
                if let Some(buf) = collecting.as_mut() {
                    match command {
                        Command::ActivateMask => {
                            let mut path = BezPath::new();
                            let mut rect_only = true;
                            for c in buf.iter() {
                                if let Command::DrawRect { matrix, .. } = c {
                                    let m = to_affine(matrix);
                                    let pts = [(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)];
                                    for (idx, (x, y)) in pts.iter().enumerate() {
                                        let pt = m * vello_cpu::kurbo::Point::new(*x, *y);
                                        if idx == 0 {
                                            path.move_to((pt.x, pt.y));
                                        } else {
                                            path.line_to((pt.x, pt.y));
                                        }
                                    }
                                    path.close_path();
                                } else {
                                    rect_only = false;
                                    break;
                                }
                            }
                            if rect_only && !path.is_empty() {
                                ctx.push_clip_path(&path);
                                clip_depth += 1;
                            }
                            collecting = None;
                            continue;
                        }
                        Command::PushMask | Command::PopMask => continue,
                        other => {
                            buf.push(other.clone());
                            continue;
                        }
                    }
                }
            }
            if skip_after_mask > 0 {
                match command {
                    Command::PopMask => {
                        skip_after_mask -= 1;
                        continue;
                    }
                    Command::DrawRect { .. }
                    | Command::RenderShape { .. }
                    | Command::RenderBitmap { .. }
                    | Command::RenderAlphaMask { .. }
                    | Command::Blend(..) => continue,
                    _ => {}
                }
            }
            match command {
                Command::DrawRect { color, matrix } => {
                    // 纯白矩形 = 遮罩几何，丢掉。
                    if color.r >= 240 && color.g >= 240 && color.b >= 240 && color.a >= 200 {
                        continue;
                    }
                    self.draw_rect(ctx, *color, matrix, &ColorTransform::IDENTITY)
                }
                Command::RenderBitmap { bitmap, transform, region, .. } => {
                    self.draw_bitmap(ctx, bitmap, transform, region)
                }
                Command::RenderShape { shape, transform } => self.draw_shape(ctx, shape, transform),
                Command::Blend(list, mode) => {
                    // 0.261459: 用 vello 的 blend layer 真正实现混合模式。
                    let vmode = match mode {
                        ruffle_render::commands::RenderBlendMode::Builtin(m) => map_blend(*m),
                        _ => vello_cpu::peniko::BlendMode::new(
                            vello_cpu::peniko::Mix::Normal,
                            vello_cpu::peniko::Compose::SrcOver,
                        ),
                    };
                    ctx.push_blend_layer(vmode);
                    self.run_commands(ctx, list);
                    ctx.pop_layer();
                }
                Command::DrawLine { color, matrix } => {
                    self.draw_line(ctx, *color, matrix, false)
                }
                Command::DrawLineRect { color, matrix } => {
                    self.draw_line(ctx, *color, matrix, true)
                }
                Command::RenderStage3D { .. } => {}
                Command::RenderAlphaMask { maskee_commands, mask_commands } => {
                    self.draw_alpha_mask(ctx, maskee_commands, mask_commands);
                }
                Command::PushMask => {
                    if cpu_rect_clip {
                        collecting = Some(Vec::new());
                    }
                }
                Command::ActivateMask => {}
                Command::DeactivateMask => {
                    if clip_depth > 0 {
                        ctx.pop_clip();
                        clip_depth -= 1;
                    }
                    skip_after_mask += 1;
                }
                Command::PopMask => {}
            }
        }
    }

    /// 0.261480: 覆盖率地图 —— 把画布切成 16x9，标出哪些格子完全没有绘制命令。
    /// 用来发现「整块区域根本没内容」（黑块/缺 UI）的地方。
    fn coverage_map(&self, commands: &CommandList) -> String {
        let mut boxes: Vec<(f64, f64, f64, f64)> = Vec::new();
        self.collect_boxes(commands, &mut boxes, 0);
        let cols = 16;
        let rows = 9;
        let cw = self.width as f64 / cols as f64;
        let ch = self.height as f64 / rows as f64;
        let mut out = String::with_capacity((cols + 1) * rows);
        for r in 0..rows {
            for c in 0..cols {
                let cx = (c as f64 + 0.5) * cw;
                let cy = (r as f64 + 0.5) * ch;
                let hit = boxes
                    .iter()
                    .any(|(x0, y0, x1, y1)| cx >= *x0 && cx <= *x1 && cy >= *y0 && cy <= *y1);
                out.push(if hit { '#' } else { '.' });
            }
            out.push(' ');
        }
        out
    }

    fn collect_boxes(
        &self,
        commands: &CommandList,
        out: &mut Vec<(f64, f64, f64, f64)>,
        depth: u32,
    ) {
        if depth > 6 {
            return;
        }
        for command in commands.commands.iter() {
            match command {
                Command::RenderShape { shape, transform } => {
                    let any: &dyn Any = &*shape.0;
                    if let Some(h) = any.downcast_ref::<CpuShapeHandle>() {
                        let m = to_affine(&transform.matrix);
                        let mut x0 = f64::INFINITY;
                        let mut y0 = f64::INFINITY;
                        let mut x1 = f64::NEG_INFINITY;
                        let mut y1 = f64::NEG_INFINITY;
                        for draw in &h.mesh.draws {
                            for v in &draw.vertices {
                                let pt = m * vello_cpu::kurbo::Point::new(v.x as f64, v.y as f64);
                                x0 = x0.min(pt.x);
                                y0 = y0.min(pt.y);
                                x1 = x1.max(pt.x);
                                y1 = y1.max(pt.y);
                            }
                        }
                        if x0.is_finite() {
                            out.push((x0, y0, x1, y1));
                        }
                    }
                }
                Command::RenderBitmap { transform, region, .. } => {
                    let m = to_affine(&transform.matrix);
                    let w = region.x_max.saturating_sub(region.x_min) as f64;
                    let h = region.y_max.saturating_sub(region.y_min) as f64;
                    let mut x0 = f64::INFINITY;
                    let mut y0 = f64::INFINITY;
                    let mut x1 = f64::NEG_INFINITY;
                    let mut y1 = f64::NEG_INFINITY;
                    for (x, y) in [(0.0, 0.0), (w, 0.0), (w, h), (0.0, h)] {
                        let pt = m * vello_cpu::kurbo::Point::new(x, y);
                        x0 = x0.min(pt.x);
                        y0 = y0.min(pt.y);
                        x1 = x1.max(pt.x);
                        y1 = y1.max(pt.y);
                    }
                    out.push((x0, y0, x1, y1));
                }
                Command::DrawRect { matrix, .. } => {
                    let m = to_affine(matrix);
                    let a = m * vello_cpu::kurbo::Point::new(0.0, 0.0);
                    let b = m * vello_cpu::kurbo::Point::new(1.0, 1.0);
                    out.push((a.x.min(b.x), a.y.min(b.y), a.x.max(b.x), a.y.max(b.y)));
                }
                Command::Blend(list, _) => self.collect_boxes(list, out, depth + 1),
                Command::RenderAlphaMask { maskee_commands, .. } => {
                    self.collect_boxes(maskee_commands, out, depth + 1)
                }
                _ => {}
            }
        }
    }

    /// 0.261466: 探测某个设备像素被哪些命令覆盖（用于定位黑块里到底画了什么）。
    fn probe_point(&self, commands: &CommandList, px: f64, py: f64, out: &mut Vec<String>, depth: u32) {
        if out.len() >= 12 {
            return;
        }
        for command in commands.commands.iter() {
            let mut one = CommandList::new();
            one.commands.push(command.clone());
            let mut b = None;
            self.commands_bounds(&one, &mut b);
            let hit = matches!(b, Some((x0, y0, x1, y1)) if px >= x0 && px <= x1 && py >= y0 && py <= y1);
            if hit {
                let tag = match command {
                    Command::RenderBitmap { region, .. } => format!("bitmap {}x{}", region.x_max - region.x_min, region.y_max - region.y_min),
                    Command::RenderShape { shape, transform } => {
                        let any: &dyn Any = &*shape.0;
                        if let Some(h) = any.downcast_ref::<CpuShapeHandle>() {
                            let mut bm = 0usize;
                            let mut solid = 0usize;
                            let mut first = String::new();
                            for d in &h.mesh.draws {
                                match &d.draw_type {
                                    DrawType::Bitmap(_) => bm += 1,
                                    _ => {
                                        solid += 1;
                                        if first.is_empty() {
                                            if let Some(v) = d.vertices.first() {
                                                first = format!(
                                                    "#{:02X}{:02X}{:02X}{:02X}",
                                                    v.color.a, v.color.r, v.color.g, v.color.b
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                            let ct = &transform.color_transform;
                            let m = ct.mult_rgba_normalized();
                            let a = ct.add_rgba_normalized();
                            format!(
                                "shape[bm{} solid{} {} ct a{:.2}+{:.2} r{:.2}]",
                                bm, solid, first, m[3], a[3], m[0]
                            )
                        } else {
                            "shape?".to_string()
                        }
                    }
                    Command::DrawRect { color, .. } => format!("rect #{:02X}{:02X}{:02X}{:02X}", color.a, color.r, color.g, color.b),
                    Command::Blend(_, _) => "blend".to_string(),
                    Command::RenderAlphaMask { .. } => "alphaMask".to_string(),
                    other => format!("{:?}", std::mem::discriminant(other)),
                };
                out.push(format!("{}{}", "  ".repeat(depth as usize), tag));
            }
            match command {
                Command::Blend(list, _) | Command::RenderAlphaMask { maskee_commands: list, .. } => {
                    self.probe_point(list, px, py, out, depth + 1)
                }
                _ => {}
            }
        }
    }
    /// 0.261460: 计算一组命令在设备空间的包围盒（用于把 AlphaMask 限制在小区域内栅格化）。
    fn commands_bounds(&self, commands: &CommandList, acc: &mut Option<(f64, f64, f64, f64)>) {
        fn add(acc: &mut Option<(f64, f64, f64, f64)>, x0: f64, y0: f64, x1: f64, y1: f64) {
            *acc = Some(match *acc {
                None => (x0, y0, x1, y1),
                Some((ax0, ay0, ax1, ay1)) => (ax0.min(x0), ay0.min(y0), ax1.max(x1), ay1.max(y1)),
            });
        }
        for command in commands.commands.iter() {
            match command {
                Command::RenderShape { shape, transform } => {
                    let any: &dyn Any = &*shape.0;
                    if let Some(h) = any.downcast_ref::<CpuShapeHandle>() {
                        let m = to_affine(&transform.matrix);
                        for draw in &h.mesh.draws {
                            for v in &draw.vertices {
                                let pt = m * vello_cpu::kurbo::Point::new(v.x as f64, v.y as f64);
                                add(acc, pt.x, pt.y, pt.x, pt.y);
                            }
                        }
                    }
                }
                Command::RenderBitmap { transform, region, .. } => {
                    let m = to_affine(&transform.matrix);
                    let w = region.x_max.saturating_sub(region.x_min) as f64;
                    let h = region.y_max.saturating_sub(region.y_min) as f64;
                    let mut x0 = f64::INFINITY;
                    let mut y0 = f64::INFINITY;
                    let mut x1 = f64::NEG_INFINITY;
                    let mut y1 = f64::NEG_INFINITY;
                    for (x, y) in [(0.0, 0.0), (w, 0.0), (w, h), (0.0, h)] {
                        let pt = m * vello_cpu::kurbo::Point::new(x, y);
                        x0 = x0.min(pt.x);
                        y0 = y0.min(pt.y);
                        x1 = x1.max(pt.x);
                        y1 = y1.max(pt.y);
                    }
                    add(acc, x0, y0, x1, y1);
                }
                Command::DrawRect { matrix, .. } => {
                    let m = to_affine(matrix);
                    let a = m * vello_cpu::kurbo::Point::new(0.0, 0.0);
                    let b = m * vello_cpu::kurbo::Point::new(1.0, 1.0);
                    add(acc, a.x.min(b.x), a.y.min(b.y), a.x.max(b.x), a.y.max(b.y));
                }
                Command::Blend(list, _) => self.commands_bounds(list, acc),
                Command::RenderAlphaMask { maskee_commands, .. } => {
                    self.commands_bounds(maskee_commands, acc)
                }
                _ => {}
            }
        }
    }

    /// 0.261460: 正确的 AlphaMask —— 只在 maskee 的包围盒内栅格化并乘 alpha。
    fn draw_alpha_mask(&self, ctx: &mut RenderContext, maskee: &CommandList, mask: &CommandList) {
        let mut acc = None;
        self.commands_bounds(maskee, &mut acc);
        let mut macc = None;
        self.commands_bounds(mask, &mut macc);
        let (Some((x0, y0, x1, y1)), Some(_)) = (acc, macc) else {
            self.run_commands(ctx, maskee);
            return;
        };
        let vw = self.width as f64;
        let vh = self.height as f64;
        let bx0 = x0.floor().max(0.0);
        let by0 = y0.floor().max(0.0);
        let bx1 = x1.ceil().min(vw);
        let by1 = y1.ceil().min(vh);
        if bx1 <= bx0 || by1 <= by0 {
            return;
        }
        let bw = (bx1 - bx0) as u16;
        let bh = (by1 - by0) as u16;
        let translate = Affine::translate((-bx0, -by0));
        let mut content = Pixmap::new(bw, bh);
        {
            let mut c = RenderContext::new(bw, bh);
            let mut r = Resources::new();
            c.set_transform(translate);
            self.run_commands(&mut c, maskee);
            c.flush();
            c.render(&mut content, &mut r);
        }
        let mut m = Pixmap::new(bw, bh);
        {
            let mut c = RenderContext::new(bw, bh);
            let mut r = Resources::new();
            c.set_transform(translate);
            self.run_commands(&mut c, mask);
            c.flush();
            c.render(&mut m, &mut r);
        }
        {
            let cd = content.data_mut();
            let md = m.data();
            for (dst, src) in cd.iter_mut().zip(md.iter()) {
                let ma = src.a as u32;
                if ma == 0 {
                    *dst = PremulRgba8 { r: 0, g: 0, b: 0, a: 0 };
                    continue;
                }
                let f = |c: u8| ((c as u32 * ma) / 255) as u8;
                dst.r = f(dst.r);
                dst.g = f(dst.g);
                dst.b = f(dst.b);
                dst.a = ((dst.a as u32 * ma) / 255) as u8;
            }
        }
        let paint: Image = Image {
            image: ImageSource::Pixmap(Arc::new(content)),
            sampler: ImageSampler {
                x_extend: vello_cpu::peniko::Extend::Pad,
                y_extend: vello_cpu::peniko::Extend::Pad,
                quality: self.sample_quality(),
                alpha: 1.0,
            },
        };
        ctx.set_paint(paint);
        ctx.set_transform(Affine::translate((bx0, by0)));
        ctx.fill_rect(&Rect::new(0.0, 0.0, bw as f64, bh as f64));
        ctx.reset_transform();
    }

    fn render_mask(&self, commands: &CommandList) -> vello_cpu::Mask {
        let (w, h) = (self.width as u16, self.height as u16);
        let mut pix = Pixmap::new(w, h);
        let mut ctx = RenderContext::new(w, h);
        let mut res = Resources::new();
        self.run_commands(&mut ctx, commands);
        ctx.flush();
        ctx.render(&mut pix, &mut res);
        vello_cpu::Mask::new_alpha(&pix)
    }

    /// 把遮罩图形栅格化成一张 alpha 位图，交给 vello 做 mask 层。

    /// 把一组命令渲染进给定尺寸的离屏位图（文字缓存 / CAB 用）。
    fn render_offscreen_into(
        &mut self,
        target: &mut Pixmap,
        clear: Option<Color>,
        commands: &CommandList,
    ) {
        let (w, h) = (target.width(), target.height());
        let (mut ctx, mut res) = self
            .off_pair
            .take()
            .unwrap_or_else(|| (RenderContext::new(w, h), Resources::new()));
        ctx.reset_and_resize(w, h);
        if let Some(c) = clear {
            ctx.set_paint(to_color(c));
            ctx.fill_rect(&Rect::new(0.0, 0.0, w as f64, h as f64));
        }
        self.run_commands_no_clip(&mut ctx, commands);
        ctx.flush();
        ctx.render(target, &mut res);
        self.off_pair = Some((ctx, res));
    }

}

impl RenderBackend for CpuRenderBackend {
    fn viewport_dimensions(&self) -> ViewportDimensions {
        ViewportDimensions { width: self.width, height: self.height, scale_factor: 1.0 }
    }

    fn set_viewport_dimensions(&mut self, dimensions: ViewportDimensions) {
        let w = u16::try_from(dimensions.width).unwrap_or(1600);
        let h = u16::try_from(dimensions.height).unwrap_or(900);
        self.width = w as u32;
        self.height = h as u32;
        self.frame = Pixmap::new(w, h);
        self.ctx = Some(RenderContext::new(w, h));
        self.res = Some(Resources::new());
        self.off_ctx = None;
    }

    fn register_shape(&mut self, shape: DistilledShape, bitmap_source: &dyn BitmapSource) -> ShapeHandle {
        let mut tess = ShapeTessellator::new();
        let mesh = tess.tessellate_shape(shape, bitmap_source);
        let mut ids: Vec<u16> = Vec::new();
        for draw in &mesh.draws {
            if let DrawType::Bitmap(bitmap) = &draw.draw_type {
                if !ids.contains(&bitmap.bitmap_id) {
                    ids.push(bitmap.bitmap_id);
                }
            }
        }
        let mut pixmaps = FnvHashMap::default();
        for id in ids {
            if let Some(handle) = bitmap_source.bitmap_handle(id, self) {
                if let Some(pm) = handle_pixmap(&handle) {
                    pixmaps.insert(id, pm);
                }
            }
        }
        ShapeHandle(Arc::new(CpuShapeHandle { mesh, pixmaps }))
    }

    fn is_offscreen_supported(&self) -> bool {
        true
    }

    fn render_offscreen(
        &mut self,
        handle: BitmapHandle,
        commands: CommandList,
        _quality: StageQuality,
        _bounds: PixelRegion,
    ) -> Option<Box<dyn SyncHandle>> {
        let h = handle_of(&handle)?;
        let (w, hh) = {
            let g = h.pixmap.lock().ok()?;
            (g.width(), g.height())
        };
        let mut target = Pixmap::new(w, hh);
        self.render_offscreen_into(&mut target, None, &commands);
        if let Ok(mut g) = h.pixmap.lock() {
            *g = Arc::new(target);
        }
        Some(Box::new(CpuSyncHandle))
    }

    fn submit_frame(&mut self, clear: swf::Color, commands: CommandList, cache_entries: Vec<BitmapCacheEntry>) {
        // 0.261446: 每 60 帧打一次绘制统计（前 5 帧也打）。
        {
            static FRAMES: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let n = FRAMES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if n < 5 || n % 60 == 0 {
                let mut s = DrawStats::default();
                s.build_ms = self.last_build_ms;
                s.render_ms = self.last_render_ms;
                self.scan_commands(&commands, &mut s);
                tracing::info!(
                    "CPU 绘制统计: 位图 {}（缺 {}） · 形状 {} · 矩形 {}（白 {}） · blend {} · alphaMask {}",
                    s.bitmap, s.bitmap_missing, s.shape, s.rect, s.white_rect, s.blend, s.alpha_mask
                );
                tracing::info!(
                    "CPU 白矩形: 遮罩内 {} · 遮罩外样本 {:?}",
                    s.white_in_mask, s.samples
                );
                tracing::info!("CPU 黑矩形: 数量 {} · 样本 {:?}", s.black_rect, s.black_samples);

                tracing::info!("CPU 覆盖图: {}", self.coverage_map(&commands));

                tracing::info!(
                    "CPU 未实现: 线 {} · Stage3D {} · 像素着色混合 {}（CAB {}）",
                    s.lines,
                    s.stage3d,
                    s.shader_blend,
                    s.cab
                );
                {
                    // 0.261469: 多点探针 —— 把聊天面板区域扫一遍，看是哪块没内容。
                    // 0.261481: 改成整个舞台的 3x3 撒点（舞台 1250x650），
                    // 用来看「大片白/大片空」的区域到底被哪条命令盖住。
                    let pts = [
                        (200.0, 120.0),
                        (625.0, 120.0),
                        (1050.0, 120.0),
                        (200.0, 325.0),
                        (625.0, 325.0),
                        (1050.0, 325.0),
                        (200.0, 560.0),
                        (625.0, 560.0),
                        (1050.0, 560.0),
                    ];
                    let mut line = String::new();
                    for (x, y) in pts {
                        let mut hits = Vec::new();
                        self.probe_point(&commands, x, y, &mut hits, 0);
                        line.push_str(&format!(
                            "({:.0},{:.0})={} ",
                            x,
                            y,
                            if hits.is_empty() {
                                "空".to_string()
                            } else {
                                hits.join("+")
                            }
                        ));
                    }
                    tracing::info!("CPU 探针: {}", line);
                }
                let bytes = CPU_TEX_BYTES.load(std::sync::atomic::Ordering::Relaxed);
                let count = CPU_TEX_COUNT.load(std::sync::atomic::Ordering::Relaxed);
                tracing::info!(
                    "CPU 位图账目: {} 张 / {}MB · 阶段 录制 {}ms 栅格 {}ms",
                    count,
                    bytes / (1024 * 1024),
                    s.build_ms,
                    s.render_ms
                );
                tracing::info!(
                    "CPU 形状位图: 绘制 {} · 缺位图 {}",
                    SHAPE_BITMAP_DRAWS.swap(0, std::sync::atomic::Ordering::Relaxed),
                    SHAPE_BITMAP_MISSING.swap(0, std::sync::atomic::Ordering::Relaxed)
                );
            }
        }
        // 0.261439：先处理位图缓存（文字/文本域）—— 每项渲染进自己的离屏位图，
        // 主画布后面用 RenderBitmap 引用它。
        // 0.261465: CAB（离屏缓存）统计 —— 聊天面板黑块怀疑是 CAB 只有清屏色。
        if !cache_entries.is_empty() {
            static CAB_TICK: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let n = CAB_TICK.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if n % 60 == 0 {
                let first = &cache_entries[0];
                let (w, h) = handle_pixmap(&first.handle)
                    .map(|p| (p.width(), p.height()))
                    .unwrap_or((0, 0));
                tracing::info!(
                    "CPU CAB: {} 个 · 首个 {}x{} clear #{:02X}{:02X}{:02X}{:02X} · 命令 {}",
                    cache_entries.len(),
                    w,
                    h,
                    first.clear.a,
                    first.clear.r,
                    first.clear.g,
                    first.clear.b,
                    first.commands.commands.len()
                );
            }
        }
        for entry in cache_entries {
            let Some(h) = handle_of(&entry.handle) else { continue };
            let (w, hh) = {
                let Ok(g) = h.pixmap.lock() else { continue };
                (g.width(), g.height())
            };
            if w == 0 || hh == 0 {
                continue;
            }
            let mut target = Pixmap::new(w, hh);
            self.render_offscreen_into(&mut target, Some(entry.clear), &entry.commands);
            if let Ok(mut g) = h.pixmap.lock() {
                *g = Arc::new(target);
            }
        }

        // 0.261454: 空场景不再走 vello 渲染 —— 多线程 dispatch 在空场景/空行时会
        // "Tried to access MaybePresent before initialization"（vello_cpu bug），
        // 直接用清屏色填充即可。
        if commands.commands.is_empty() {
            let c = apply_ct(clear, &ColorTransform::IDENTITY);
            let a = c.a as u32;
            let r = (c.r as u32 * a / 255) as u8;
            let g = (c.g as u32 * a / 255) as u8;
            let b = (c.b as u32 * a / 255) as u8;
            let px = PremulRgba8 { r, g, b, a: c.a };
            for slot in self.frame.data_mut() {
                *slot = px;
            }
            return;
        }

        let t_build = std::time::Instant::now();
        let (w, hh) = (self.width as u16, self.height as u16);
        let _ = (w, hh);
        let mut ctx = self.ctx.take().unwrap_or_else(|| RenderContext::new(self.width as u16, self.height as u16));
        let mut res = self.res.take().unwrap_or_else(Resources::new);
        ctx.reset();
        ctx.set_paint(to_color(Color::from_rgba(clear.to_rgba())));
        ctx.fill_rect(&Rect::new(0.0, 0.0, self.width as f64, self.height as f64));
        self.run_commands(&mut ctx, &commands);
        ctx.flush();
        let build_ms = t_build.elapsed().as_secs_f32() * 1000.0;
        let t_render = std::time::Instant::now();
        ctx.render(&mut self.frame, &mut res);
        let render_ms = t_render.elapsed().as_secs_f32() * 1000.0;
        self.last_build_ms = build_ms;
        self.last_render_ms = render_ms;
        self.ctx = Some(ctx);
        self.res = Some(res);
    }

    fn create_empty_texture(
        &mut self,
        width: std::num::NonZeroU32,
        height: std::num::NonZeroU32,
    ) -> Result<BitmapHandle, Error> {
        let w = u16::try_from(width.get()).map_err(|_| Error::TooLarge)?;
        let h = u16::try_from(height.get()).map_err(|_| Error::TooLarge)?;
        let pixmap = Arc::new(Pixmap::new(w, h));
        CPU_TEX_BYTES.fetch_add(tex_bytes(&pixmap), std::sync::atomic::Ordering::Relaxed);
        CPU_TEX_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(BitmapHandle(Arc::new(CpuBitmapHandle { pixmap: Mutex::new(pixmap) })))
    }

    fn register_bitmap(&mut self, bitmap: Bitmap<'_>) -> Result<BitmapHandle, Error> {
        let pixmap = bitmap_to_pixmap(&bitmap).ok_or(Error::UnknownType)?;
        CPU_TEX_BYTES.fetch_add(tex_bytes(&pixmap), std::sync::atomic::Ordering::Relaxed);
        CPU_TEX_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(BitmapHandle(Arc::new(CpuBitmapHandle { pixmap: Mutex::new(pixmap) })))
    }

    fn update_texture(
        &mut self,
        handle: &BitmapHandle,
        bitmap: Bitmap<'_>,
        region_shim: PixelRegion,
    ) -> Result<(), Error> {
        // 0.261441: 按 region 把新像素拷贝进现有纹理（字形图集就是靠这个逐字上传的）。
        let src = bitmap_to_pixmap(&bitmap).ok_or(Error::UnknownType)?;
        let Some(h) = handle_of(handle) else {
            return Ok(());
        };
        let Ok(mut guard) = h.pixmap.lock() else {
            return Ok(());
        };
        let (dw, dh) = (guard.width() as u32, guard.height() as u32);
        let x0 = region_shim.x_min.min(dw);
        let y0 = region_shim.y_min.min(dh);
        let w = (region_shim.x_max.saturating_sub(region_shim.x_min)).min(dw - x0);
        let hh = (region_shim.y_max.saturating_sub(region_shim.y_min)).min(dh - y0);
        if w == 0 || hh == 0 {
            return Ok(());
        }
        let target = Arc::make_mut(&mut guard);
        let src_px = src.data();
        let dst_px = target.data_mut();
        let sw = src.width() as usize;
        for y in 0..hh as usize {
            let src_row = &src_px[y * sw..y * sw + w as usize];
            let dst_off = (y0 as usize + y) * dw as usize + x0 as usize;
            dst_px[dst_off..dst_off + w as usize].copy_from_slice(src_row);
        }
        Ok(())
    }

    fn create_context3d(&mut self, _profile: Context3DProfile) -> Result<Box<dyn Context3D>, Error> {
        Err(Error::UnknownType)
    }

    fn debug_info(&self) -> Cow<'static, str> {
        format!("CPU backend (vello_cpu) {}x{}", self.width, self.height).into()
    }

    fn name(&self) -> &'static str {
        "cpu-vello"
    }

    fn set_quality(&mut self, quality: StageQuality) {
        self.quality = quality;
    }

    fn compile_pixelbender_shader(&mut self, _shader: PixelBenderShader) -> Result<PixelBenderShaderHandle, Error> {
        Err(Error::UnknownType)
    }

    fn run_pixelbender_shader(
        &mut self,
        _handle: PixelBenderShaderHandle,
        _arguments: &[PixelBenderShaderArgument],
        _target: &PixelBenderTarget,
    ) -> Result<PixelBenderOutput, Error> {
        Err(Error::UnknownType)
    }

    fn resolve_sync_handle(&mut self, _handle: Box<dyn SyncHandle>, _with_rgba: RgbaBufRead) -> Result<(), Error> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ruffle_render::bitmap::{Bitmap, BitmapFormat};

    #[test]
    fn draws_rect() {
        let mut backend = CpuRenderBackend::new(16, 16);
        let mut cl = CommandList::new();
        cl.commands.push(Command::DrawRect {
            color: swf::Color::from_rgba(0xFF00FF00),
            matrix: Matrix::scale(16.0, 16.0),
        });
        backend.submit_frame(swf::Color::from_rgba(0xFF000000), cl, vec![]);
        let px = backend.frame_data()[8 * 16 + 8];
        assert!(px.g > 200, "expected green pixel, got {:?}", px);
    }

    #[test]
    fn draws_bitmap() {
        let mut backend = CpuRenderBackend::new(8, 8);
        let data = vec![255u8, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255];
        let bitmap = Bitmap::new(2, 2, BitmapFormat::Rgba, data);
        let handle = backend.register_bitmap(bitmap).expect("register");
        let mut cl = CommandList::new();
        cl.commands.push(Command::RenderBitmap {
            bitmap: handle,
            transform: Transform { matrix: Matrix::scale(4.0, 4.0), ..Default::default() },
            smoothing: false,
            pixel_snapping: ruffle_render::bitmap::PixelSnapping::Never,
            region: PixelRegion { x_min: 0, y_min: 0, x_max: 2, y_max: 2 },
        });
        backend.submit_frame(swf::Color::from_rgba(0xFF000000), cl, vec![]);
        let px = backend.frame_data()[4 * 8 + 4];
        assert!(px.r > 200, "expected red pixel, got {:?}", px);
    }

    #[test]
    fn cache_entry_then_bitmap() {
        // 模拟文字：先渲染进离屏纹理（cache entry），主画布再把它当位图画出来。
        let mut backend = CpuRenderBackend::new(8, 8);
        let handle = backend
            .create_empty_texture(std::num::NonZeroU32::new(4).unwrap(), std::num::NonZeroU32::new(4).unwrap())
            .expect("texture");
        let mut cab = CommandList::new();
        cab.commands.push(Command::DrawRect {
            color: swf::Color::from_rgba(0xFF0000FF),
            matrix: Matrix::scale(4.0, 4.0),
        });
        let mut main = CommandList::new();
        main.commands.push(Command::RenderBitmap {
            bitmap: handle.clone(),
            transform: Transform { matrix: Matrix::scale(2.0, 2.0), ..Default::default() },
            smoothing: false,
            pixel_snapping: ruffle_render::bitmap::PixelSnapping::Never,
            region: PixelRegion { x_min: 0, y_min: 0, x_max: 4, y_max: 4 },
        });
        let entry = BitmapCacheEntry {
            handle,
            commands: cab,
            clear: swf::Color::from_rgba(0x00000000),
            filters: vec![],
        };
        backend.submit_frame(swf::Color::from_rgba(0xFF000000), main, vec![entry]);
        let px = backend.frame_data()[2 * 8 + 2];
        assert!(px.b > 200, "expected blue pixel, got {:?}", px);
    }

    #[test]
    fn shape_bitmap_fill_maps_uv_matrix() {
        // 0.261483 架构级回归：位图填充的形状必须按 3x3 UV 矩阵正确采样。
        // 4x4 图：左两列红、右两列蓝；四边形 0..4，矩阵 x/4、y/4。
        let mut backend = CpuRenderBackend::new(4, 4);
        let mut data = Vec::new();
        for _y in 0..4 {
            for x in 0..4 {
                if x < 2 {
                    data.extend_from_slice(&[255, 0, 0, 255]);
                } else {
                    data.extend_from_slice(&[0, 0, 255, 255]);
                }
            }
        }
        let handle = backend
            .register_bitmap(Bitmap::new(4, 4, BitmapFormat::Rgba, data))
            .expect("bitmap");
        let pixmap = handle_pixmap(&handle).expect("pixmap");
        let mut pixmaps = FnvHashMap::default();
        pixmaps.insert(1u16, pixmap);
        let verts = vec![
            ruffle_render::tessellator::Vertex { x: 0.0, y: 0.0, color: swf::Color::WHITE },
            ruffle_render::tessellator::Vertex { x: 4.0, y: 0.0, color: swf::Color::WHITE },
            ruffle_render::tessellator::Vertex { x: 4.0, y: 4.0, color: swf::Color::WHITE },
            ruffle_render::tessellator::Vertex { x: 0.0, y: 4.0, color: swf::Color::WHITE },
        ];
        let draw = ruffle_render::tessellator::Draw {
            draw_type: DrawType::Bitmap(ruffle_render::tessellator::Bitmap {
                matrix: [[0.25, 0.0, 0.0], [0.0, 0.25, 0.0], [0.0, 0.0, 1.0]],
                bitmap_id: 1,
                is_smoothed: false,
                is_repeating: false,
            }),
            vertices: verts,
            indices: vec![0, 1, 2, 0, 2, 3],
            mask_index_count: 0,
        };
        let mesh = ruffle_render::tessellator::Mesh { draws: vec![draw], gradients: vec![] };
        let shape = ShapeHandle(Arc::new(CpuShapeHandle { mesh, pixmaps }));
        let mut cl = CommandList::new();
        cl.commands.push(Command::RenderShape {
            shape,
            transform: Transform::default(),
        });
        backend.submit_frame(swf::Color::from_rgba(0x00000000), cl, vec![]);
        let px = backend.frame_data();
        assert!(px[1 * 4 + 1].r > 200, "left should be red, got {:?}", px[5]);
        assert!(px[1 * 4 + 2].b > 200, "right should be blue, got {:?}", px[6]);
    }
    #[test]
    fn shape_gradient_fill_linear() {
        // 0.261484 架构级回归：线性渐变从左红到右蓝。
        let mut backend = CpuRenderBackend::new(4, 4);
        let verts = vec![
            ruffle_render::tessellator::Vertex { x: 0.0, y: 0.0, color: swf::Color::WHITE },
            ruffle_render::tessellator::Vertex { x: 4.0, y: 0.0, color: swf::Color::WHITE },
            ruffle_render::tessellator::Vertex { x: 4.0, y: 4.0, color: swf::Color::WHITE },
            ruffle_render::tessellator::Vertex { x: 0.0, y: 4.0, color: swf::Color::WHITE },
        ];
        let records = vec![
            swf::GradientRecord {
                ratio: 0,
                color: swf::Color::from_rgba(0xFF0000FF),
            },
            swf::GradientRecord {
                ratio: 255,
                color: swf::Color::from_rgba(0xFFFF0000),
            },
        ];
        let draw = ruffle_render::tessellator::Draw {
            draw_type: DrawType::Gradient {
                matrix: [[0.25, 0.0, 0.0], [0.0, 0.25, 0.0], [0.0, 0.0, 1.0]],
                gradient: 0,
            },
            vertices: verts,
            indices: vec![0, 1, 2, 0, 2, 3],
            mask_index_count: 0,
        };
        let mesh = ruffle_render::tessellator::Mesh {
            draws: vec![draw],
            gradients: vec![ruffle_render::tessellator::Gradient {
                gradient_type: ruffle_render::shape_utils::GradientType::Linear,
                repeat_mode: swf::GradientSpread::Pad,
                focal_point: swf::Fixed8::ZERO,
                interpolation: swf::GradientInterpolation::Rgb,
                records,
            }],
        };
        let shape = ShapeHandle(Arc::new(CpuShapeHandle { mesh, pixmaps: FnvHashMap::default() }));
        let mut cl = CommandList::new();
        cl.commands.push(Command::RenderShape { shape, transform: Transform::default() });
        backend.submit_frame(swf::Color::from_rgba(0x00000000), cl, vec![]);
        let px = backend.frame_data();
        assert!(px[1 * 4 + 0].b > 150, "left should be blue-ish, got {:?}", px[4]);
        assert!(px[1 * 4 + 3].r > 150, "right should be red, got {:?}", px[7]);
    }
    #[test]
    fn draw_line_rect_strokes_border() {
        // 0.261485：DrawLineRect 应描出单位方框的四条边（1px）。
        let mut backend = CpuRenderBackend::new(8, 8);
        let mut cl = CommandList::new();
        cl.commands.push(Command::DrawLineRect {
            color: swf::Color::from_rgba(0xFFFFFFFF),
            matrix: Matrix::scale(8.0, 8.0),
        });
        backend.submit_frame(swf::Color::from_rgba(0xFF000000), cl, vec![]);
        let px = backend.frame_data();
        let at = |x: usize, y: usize| px[y * 8 + x];
        // 1px 的描边压在边界上，会有一半覆盖率（抗锯齿），100 以上即算画出。
        assert!(at(4, 0).r > 100, "top border should be drawn, got {:?}", at(4, 0));
        assert!(at(0, 4).r > 100, "left border should be drawn, got {:?}", at(0, 4));
        assert!(at(4, 4).r < 80, "center should stay black, got {:?}", at(4, 4));
    }
    #[test]
    fn clear_probe() {
        let mut b = CpuRenderBackend::new(4, 4);
        b.submit_frame(swf::Color::from_rgba(0xFF0000FF), CommandList::new(), vec![]);
        println!("px0={:?} px15={:?}", b.frame_data()[0], b.frame_data()[15]);
    }

    #[test]
    fn raw_vello_probe() {
        use vello_cpu::color::AlphaColor;
        use vello_cpu::kurbo::Rect;
        use vello_cpu::{Pixmap, RenderContext, Resources};
        let mut ctx = RenderContext::new(4, 4);
        let mut res = Resources::new();
        let mut pix = Pixmap::new(4, 4);
        ctx.set_paint(AlphaColor::<vello_cpu::color::Srgb>::new([0.0f32, 0.0, 1.0, 1.0]));
        ctx.fill_rect(&Rect::new(0.0, 0.0, 4.0, 4.0));
        ctx.flush();
        ctx.render(&mut pix, &mut res);
        println!("RAW px0={:?}", pix.data()[0]);
    }

    #[test]
    fn reset_probe() {
        use vello_cpu::color::AlphaColor;
        use vello_cpu::kurbo::Rect;
        use vello_cpu::{Pixmap, RenderContext, Resources};
        let mut ctx = RenderContext::new(4, 4);
        let mut res = Resources::new();
        let mut pix = Pixmap::new(4, 4);
        ctx.reset();
        ctx.set_paint(AlphaColor::<vello_cpu::color::Srgb>::new([0.0f32, 0.0, 1.0, 1.0]));
        ctx.fill_rect(&Rect::new(0.0, 0.0, 4.0, 4.0));
        ctx.flush();
        ctx.render(&mut pix, &mut res);
        println!("RESET px0={:?}", pix.data()[0]);
        // 用我们的 to_color
        let c = to_color(swf::Color::from_rgba(0xFF0000FF));
        let mut ctx2 = RenderContext::new(4, 4);
        let mut pix2 = Pixmap::new(4, 4);
        ctx2.set_paint(c);
        ctx2.fill_rect(&Rect::new(0.0, 0.0, 4.0, 4.0));
        ctx2.flush();
        ctx2.render(&mut pix2, &mut res);
        println!("TOCOLOR px0={:?}", pix2.data()[0]);
    }
}
