//! SXDffle CPU（软件）渲染后端 —— 去掉 GPU 路径的 fork。
//!
//! 动机（真机数据）：wgpu 主线战斗峰值 4.2~4.7GB，其中 /dev/kgsl-3d0 1.45~1.72GB
//! 是驱动侧滞留，应用层无法强制回收；而纹理实际存活只有 130MB。
//! Flash 走 CPU 光栅化（CefFlashBrowser 插件 572MB），没有这块。
//!
//! 本后端用 vello_cpu 把 CommandList 光栅化到 CPU 缓冲，再交给窗口显示。
//! M1 阶段先打通「能画出正确画面」，Shape 网格 / 遮罩 / 滤镜逐步补。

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
use std::any::Any;use std::borrow::Cow;
use std::sync::Arc;
use swf::Color;
use vello_cpu::color::{AlphaColor, PremulRgba8, Srgb};
use vello_cpu::peniko::{ImageQuality, ImageSampler};
use vello_cpu::kurbo::{Affine, BezPath, Rect};
use vello_cpu::{Image, ImageSource, Pixmap, RenderContext, Resources};

/// 位图句柄：直接持有解码后的 CPU 像素（不再上传 GPU）。
pub struct CpuBitmapHandle {
    pixmap: Arc<Pixmap>,
}

impl std::fmt::Debug for CpuBitmapHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CpuBitmapHandle")
            .field("w", &self.pixmap.width())
            .field("h", &self.pixmap.height())
            .finish()
    }
}

impl BitmapHandleImpl for CpuBitmapHandle {}

/// 形状句柄：M1 阶段只保存原始网格，光栅化在 M1.1 实现。
pub struct CpuShapeHandle {
    pub mesh: Mesh,
    /// draw 里引用的位图（字形图集 / 图案填充），注册形状时一次性解析成 CPU 像素。
    pub pixmaps: FnvHashMap<u16, Arc<Pixmap>>,
}

impl std::fmt::Debug for CpuShapeHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CpuShapeHandle")
            .field("draws", &self.mesh.draws.len())
            .finish()
    }
}

impl ShapeHandleImpl for CpuShapeHandle {}

fn handle_pixmap(handle: &BitmapHandle) -> Option<Arc<Pixmap>> {
    let any: &dyn Any = &*handle.0;
    any.downcast_ref::<CpuBitmapHandle>().map(|h| h.pixmap.clone())
}

/// 把 ruffle 的位图数据转成 vello 的 Pixmap（premultiplied RGBA8）。
fn bitmap_to_pixmap(bitmap: &Bitmap<'_>) -> Option<Arc<Pixmap>> {
    let w = u16::try_from(bitmap.width()).ok()?;
    let h = u16::try_from(bitmap.height()).ok()?;
    if w == 0 || h == 0 {
        return None;
    }
    let data = bitmap.data();
    let mut pixels = Vec::with_capacity(w as usize * h as usize);
    match bitmap.format() {
        BitmapFormat::Rgba => {
            for px in data.chunks_exact(4) {
                pixels.push(PremulRgba8 { r: px[0], g: px[1], b: px[2], a: px[3] });
            }
        }
        BitmapFormat::Rgb => {
            for px in data.chunks_exact(3) {
                pixels.push(PremulRgba8 { r: px[0], g: px[1], b: px[2], a: 255 });
            }
        }
        _ => return None,
    }
    Some(Arc::new(Pixmap::from_parts(pixels, w, h)))
}

fn to_affine(m: &Matrix) -> Affine {
    Affine::new([
        m.a as f64,
        m.b as f64,
        m.c as f64,
        m.d as f64,
        m.tx.to_pixels(),
        m.ty.to_pixels(),
    ])
}

fn to_color(color: Color) -> AlphaColor<Srgb> {
    AlphaColor::new([
        color.r as f32 / 255.0,
        color.g as f32 / 255.0,
        color.b as f32 / 255.0,
        color.a as f32 / 255.0,
    ])
}

pub struct CpuRenderBackend {
    width: u32,
    height: u32,
    frame: Pixmap,
    ctx: RenderContext,
    res: Resources,
    bitmaps: FnvHashMap<usize, Arc<Pixmap>>,
    quality: StageQuality,
}

impl CpuRenderBackend {
    pub fn new(width: u32, height: u32) -> Self {
        let w = u16::try_from(width).unwrap_or(1600);
        let h = u16::try_from(height).unwrap_or(900);
        Self {
            width: w as u32,
            height: h as u32,
            frame: Pixmap::new(w, h),
            ctx: RenderContext::new(w, h),
            res: Resources::new(),
            bitmaps: FnvHashMap::default(),
            quality: StageQuality::High,
        }
    }

    /// 当前帧的 RGBA 缓冲（premultiplied），供宿主拷到窗口。
    pub fn frame_data(&self) -> &[PremulRgba8] {
        self.frame.data()
    }

    pub fn frame_size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn draw_bitmap(&mut self, bitmap: &BitmapHandle, transform: &Transform) {
        let Some(pixmap) = handle_pixmap(bitmap) else {
            return;
        };
        let w = pixmap.width() as f64;
        let h = pixmap.height() as f64;
        let quality = if matches!(self.quality, StageQuality::Low | StageQuality::Medium) {
            ImageQuality::Low
        } else {
            ImageQuality::Medium
        };
        let paint: Image = Image {
            image: ImageSource::Pixmap(pixmap),
            sampler: ImageSampler {
                x_extend: vello_cpu::peniko::Extend::Pad,
                y_extend: vello_cpu::peniko::Extend::Pad,
                quality,
                alpha: 1.0,
            },
        };
        self.ctx.set_paint(paint);
        self.ctx.set_transform(to_affine(&transform.matrix));
        self.ctx.fill_rect(&Rect::new(0.0, 0.0, w, h));
        self.ctx.reset_transform();
    }

    fn draw_rect(&mut self, color: Color, matrix: &Matrix) {
        self.ctx.set_paint(to_color(color));
        self.ctx.set_transform(to_affine(matrix));
        self.ctx.fill_rect(&Rect::new(0.0, 0.0, 1.0, 1.0));
        self.ctx.reset_transform();
    }

    /// 0.261433：**三角网格光栅化**（M1.1）。
    ///
    /// ruffle 的形状在注册时已被 `ShapeTessellator` 三角化：每个顶点带颜色。
    /// vello_cpu 只会填路径，所以这里把同色三角形合并成一条 BezPath 再一次填充 ——
    /// 纯色 UI 形状（边框/文字/按钮底）通常只有 1~3 种颜色，合并后开销很小。
    /// 渐变draw按三角形平均色近似（M1.1 够用，M1.3 再上真渐变）。
    fn draw_shape(&mut self, shape: &ShapeHandle, transform: &Transform) {
        let any: &dyn Any = &*shape.0;
        let Some(h) = any.downcast_ref::<CpuShapeHandle>() else {
            return;
        };
        self.ctx.set_transform(to_affine(&transform.matrix));
        for draw in &h.mesh.draws {
            let _ = &draw.draw_type;
            if let DrawType::Bitmap(bitmap) = &draw.draw_type {
                // 0.261434：位图填充（字形图集 / 图案）。同一位图的所有三角形合并成一条路径，
                // 一次填充 —— 文字通常由几十个三角形组成，逐个填会慢很多。
                let Some(pixmap) = h.pixmaps.get(&bitmap.bitmap_id).cloned() else {
                    continue;
                };
                let mut path = BezPath::new();
                for tri in draw.indices.chunks_exact(3) {
                    let (Some(a), Some(b), Some(c)) = (
                        draw.vertices.get(tri[0] as usize),
                        draw.vertices.get(tri[1] as usize),
                        draw.vertices.get(tri[2] as usize),
                    ) else {
                        continue;
                    };
                    path.move_to((a.x as f64, a.y as f64));
                    path.line_to((b.x as f64, b.y as f64));
                    path.line_to((c.x as f64, c.y as f64));
                    path.close_path();
                }
                let quality = if bitmap.is_smoothed { ImageQuality::Medium } else { ImageQuality::Low };
                self.ctx.set_paint(Image {
                    image: ImageSource::Pixmap(pixmap),
                    sampler: ImageSampler {
                        x_extend: vello_cpu::peniko::Extend::Pad,
                        y_extend: vello_cpu::peniko::Extend::Pad,
                        quality,
                        alpha: 1.0,
                    },
                });
                let m = &bitmap.matrix;
                self.ctx.set_paint_transform(Affine::new([
                    m[0][0] as f64,
                    m[0][1] as f64,
                    m[1][0] as f64,
                    m[1][1] as f64,
                    m[0][2] as f64,
                    m[1][2] as f64,
                ]));
                self.ctx.fill_path(&path);
                self.ctx.reset_paint_transform();
                continue;
            }
            let mut groups: FnvHashMap<(u8, u8, u8, u8), BezPath> = FnvHashMap::default();
            for tri in draw.indices.chunks_exact(3) {
                let (Some(a), Some(b), Some(c)) = (
                    draw.vertices.get(tri[0] as usize),
                    draw.vertices.get(tri[1] as usize),
                    draw.vertices.get(tri[2] as usize),
                ) else {
                    continue;
                };
                // 三角形平均色（分数 alpha 也参与平均）
                let avg = |get: fn(&swf::Color) -> u8| {
                    ((get(&a.color) as u16 + get(&b.color) as u16 + get(&c.color) as u16) / 3) as u8
                };
                let key = (
                    avg(|c| c.r),
                    avg(|c| c.g),
                    avg(|c| c.b),
                    avg(|c| c.a),
                );
                let path = groups.entry(key).or_default();
                path.move_to((a.x as f64, a.y as f64));
                path.line_to((b.x as f64, b.y as f64));
                path.line_to((c.x as f64, c.y as f64));
                path.close_path();
            }
            for ((r, g, b, a), path) in groups {
                self.ctx.set_paint(to_color(Color { r, g, b, a }));
                self.ctx.fill_path(&path);
            }
        }
        self.ctx.reset_transform();
    }
    fn run_commands(&mut self, commands: &CommandList) {
        for command in commands.commands.iter() {
            match command {
                Command::DrawRect { color, matrix } => self.draw_rect(*color, matrix),
                Command::RenderBitmap { bitmap, transform, .. } => self.draw_bitmap(bitmap, transform),
                Command::Blend(list, _mode) => {
                    self.ctx.push_opacity_layer(1.0);
                    self.run_commands(list);
                    self.ctx.pop_layer();
                }
                Command::RenderShape { shape, transform } => self.draw_shape(shape, transform),
                Command::DrawLine { .. } | Command::DrawLineRect { .. } => {}
                Command::RenderStage3D { .. } => {}
                Command::RenderAlphaMask { .. }
                | Command::PushMask
                | Command::ActivateMask
                | Command::DeactivateMask
                | Command::PopMask => {}
            }
        }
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
        self.ctx = RenderContext::new(w, h);
    }

    fn register_shape(&mut self, shape: DistilledShape, bitmap_source: &dyn BitmapSource) -> ShapeHandle {
        let mut tess = ShapeTessellator::new();
        let mesh = tess.tessellate_shape(shape, bitmap_source);
        // 0.261434：把 DrawType::Bitmap 引用的位图提前解析成 CPU 像素，
        // 否则字形图集/图案填充在绘制时拿不到（UI 文字缺失就是这个原因）。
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

    fn render_offscreen(
        &mut self,
        _handle: BitmapHandle,
        _commands: CommandList,
        _quality: StageQuality,
        _bounds: PixelRegion,
    ) -> Option<Box<dyn SyncHandle>> {
        None
    }

    fn submit_frame(&mut self, clear: swf::Color, commands: CommandList, _cache: Vec<BitmapCacheEntry>) {
        self.ctx.reset();
        let clear_color = Color::from_rgba(clear.to_rgba());
        self.ctx.set_paint(to_color(clear_color));
        let (w, h) = (self.width as f64, self.height as f64);
        self.ctx.fill_rect(&Rect::new(0.0, 0.0, w, h));
        self.run_commands(&commands);
        self.ctx.flush();
        let frame = &mut self.frame;
        let res = &mut self.res;
        self.ctx.render(frame, res);
    }

    fn create_empty_texture(
        &mut self,
        width: std::num::NonZeroU32,
        height: std::num::NonZeroU32,
    ) -> Result<BitmapHandle, Error> {
        let w = u16::try_from(width.get()).map_err(|_| Error::TooLarge)?;
        let h = u16::try_from(height.get()).map_err(|_| Error::TooLarge)?;
        let pixmap = Arc::new(Pixmap::new(w, h));
        self.bitmaps.insert(Arc::as_ptr(&pixmap) as usize, pixmap.clone());
        Ok(BitmapHandle(Arc::new(CpuBitmapHandle { pixmap })))
    }

    fn register_bitmap(&mut self, bitmap: Bitmap<'_>) -> Result<BitmapHandle, Error> {
        let pixmap = bitmap_to_pixmap(&bitmap).ok_or(Error::UnknownType)?;
        self.bitmaps.insert(Arc::as_ptr(&pixmap) as usize, pixmap.clone());
        Ok(BitmapHandle(Arc::new(CpuBitmapHandle { pixmap })))
    }

    fn update_texture(
        &mut self,
        handle: &BitmapHandle,
        bitmap: Bitmap<'_>,
        _region: PixelRegion,
    ) -> Result<(), Error> {
        let new = bitmap_to_pixmap(&bitmap).ok_or(Error::UnknownType)?;
        let any: &dyn Any = &*handle.0;
        if let Some(h) = any.downcast_ref::<CpuBitmapHandle>() {
            let ptr = Arc::as_ptr(&h.pixmap) as usize;
            self.bitmaps.insert(ptr, new);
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

    fn compile_pixelbender_shader(
        &mut self,
        _shader: PixelBenderShader,
    ) -> Result<PixelBenderShaderHandle, Error> {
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
    use ruffle_render::bitmap::Bitmap;

    fn rect_list() -> CommandList {
        let mut cl = CommandList::new();
        cl.commands.push(Command::DrawRect {
            color: swf::Color::from_rgba(0x00FF00FF),
            matrix: Matrix::scale(8.0, 8.0),
        });
        cl
    }

    #[test]
    fn draws_rect() {
        let mut backend = CpuRenderBackend::new(16, 16);
        let clear = swf::Color::from_rgba(0x000000FF);
        backend.submit_frame(clear, rect_list(), vec![]);
        let px = backend.frame_data()[4 * 4 + 4]; // 中心像素（避开边缘 AA）
        assert!(px.g > 200, "expected green pixel, got {:?}", px);
    }

    #[test]
    fn draws_bitmap() {
        let mut backend = CpuRenderBackend::new(8, 8);
        // 2x2 纯红位图（premultiplied RGBA）
        let data = vec![255u8, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255];
        let bitmap = Bitmap::new(2, 2, BitmapFormat::Rgba, data);
        let handle = backend.register_bitmap(bitmap).expect("register");
        let mut cl = CommandList::new();
        cl.commands.push(Command::RenderBitmap {
            bitmap: handle,
            transform: Transform {
                matrix: Matrix::scale(4.0, 4.0),
                ..Default::default()
            },
            smoothing: false,
            pixel_snapping: ruffle_render::bitmap::PixelSnapping::Never,
            region: PixelRegion {
                x_min: 0,
                y_min: 0,
                x_max: 2,
                y_max: 2,
            },
        });
        backend.submit_frame(swf::Color::from_rgba(0x000000FF), cl, vec![]);
        let px = backend.frame_data()[0];
        assert!(px.r > 200, "expected red pixel, got {:?}", px);
    }
}