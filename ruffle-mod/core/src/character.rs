
use crate::backend::audio::SoundHandle;
use crate::binary_data::BinaryData;
use crate::display_object::{
    Avm1Button, Avm2Button, BitmapClass, EditText, Graphic, MorphShape, MovieClip, Text, Video,
};
use crate::font::Font;
use gc_arena::barrier::unlock;
use gc_arena::lock::Lock;
use gc_arena::{Collect, Gc, Mutation};
use ruffle_render::backend::RenderBackend;
use ruffle_render::bitmap::{Bitmap as RenderBitmap, BitmapHandle, BitmapSize};
use ruffle_render::error::Error as RenderError;
use swf::DefineBitsLossless;

#[derive(Copy, Clone, Collect, Debug)]
#[collect(no_drop)]
pub enum Character<'gc> {
    EditText(EditText<'gc>),
    Graphic(Graphic<'gc>),
    MovieClip(MovieClip<'gc>),
    Bitmap(Gc<'gc, BitmapCharacter<'gc>>),
    Avm1Button(Avm1Button<'gc>),
    Avm2Button(Avm2Button<'gc>),
    Font(Font<'gc>),
    MorphShape(MorphShape<'gc>),
    Text(Text<'gc>),
    Sound(#[collect(require_static)] SoundHandle),
    Video(Video<'gc>),
    BinaryData(Gc<'gc, BinaryData>),
}

#[derive(Collect, Debug)]
#[collect(no_drop)]
pub struct BitmapCharacter<'gc> {
    #[collect(require_static)]
    compressed: CompressedBitmap,
    /// A lazily constructed GPU handle, used when performing fills with this bitmap.
    ///
    /// SXDffle 0.261174：**从 `OnceCell` 改成 `RefCell<Option>`**。
    ///
    /// 上游这里写着 `// FIXME - do we ever want to release this handle, to avoid
    /// taking up GPU memory?` —— 答案是要。神仙道一局加载 715 部电影，
    /// 6668 张静态图全部上传并常驻，实测 kgsl 到 1.2GB，其中静态图 769MB。
    /// 这些图里绝大多数十几分钟没画过一次，却一直占着显存。
    ///
    /// 改成 `Option` 之后可以「撤下来」：`compressed` 还在，
    /// 下次真要画的时候 `bitmap_handle()` 会重新解码 + 上传。
    #[collect(require_static)]
    handle: std::cell::RefCell<Option<BitmapHandle>>,
    /// 最后一次被取用（渲染 / 命中）的进程内秒数。0 = 从没用过。
    #[collect(require_static)]
    last_used: std::cell::Cell<u32>,
    /// 当前这条 GPU 纹理占多少字节（撤下时用来同步减账）。
    #[collect(require_static)]
    tex_bytes: std::cell::Cell<usize>,
    /// 0.261374：当前纹理的宽高（归还复用池时要用它做键）。
    #[collect(require_static)]
    tex_dims: std::cell::Cell<(u32, u32)>,
    /// The bitmap class set by `SymbolClass` - this is used when we instantaite
    /// a `Bitmap` displayobject.
    avm2_class: Lock<BitmapClass<'gc>>,
}

impl<'gc> BitmapCharacter<'gc> {
    pub fn new(compressed: CompressedBitmap) -> Self {
        Self {
            compressed,
            handle: std::cell::RefCell::new(None),
            last_used: std::cell::Cell::new(0),
            tex_bytes: std::cell::Cell::new(0),
            tex_dims: std::cell::Cell::new((0, 0)),
            avm2_class: Lock::new(BitmapClass::NoSubclass),
        }
    }

    pub fn compressed(&self) -> &CompressedBitmap {
        &self.compressed
    }

    pub fn avm2_class(&self) -> BitmapClass<'gc> {
        self.avm2_class.get()
    }

    pub fn set_avm2_class(this: Gc<'gc, Self>, bitmap_class: BitmapClass<'gc>, mc: &Mutation<'gc>) {
        unlock!(Gc::write(mc, this), Self, avm2_class).set(bitmap_class);
    }

    pub fn bitmap_handle(
        &self,
        backend: &mut dyn RenderBackend,
    ) -> Result<BitmapHandle, RenderError> {
        self.last_used
            .set(crate::tag_utils::SwfMovieData::now_secs());
        if let Some(handle) = self.handle.borrow().as_ref() {
            return Ok(handle.clone());
        }
        // SXDffle：解码+上传期间的分配记到「位图解码」
        let _sxd_tag = crate::alloc_tag::Guard::new(2);
        let decoded = self.compressed.decode()?;
        // 0.1.15：iOS 专用 —— 超大静态美术（解码后 ≥1MiB，如上古秘境地图的 256 张
        // 598x573 瓦片 + 24 张 1623x845 大图 ≈ 488MB GPU 纹理）在上传前做 2x 盒式降采样。
        // 实测打开该地图需要 ≈488MB，超过 iPad 9 进程上限（1.8GB）与我们的余量（≈450MB）→
        // 0.1.13 的 zlib「out of memory」= Rust Vec 分配失败（read_to_end 的 io::Error），
        // 0.1.14 直接 Rust OOM abort。UV 已按逻辑尺寸归一化，缩纹理不改几何/AS 尺寸。
        // Android 线按「不降采样」目标关闭此路径；iOS 由 feature ios_art_cap 单独启用。
        #[cfg(feature = "ios_art_cap")]
        let decoded = {
            let (w, h) = (decoded.width(), decoded.height());
            let longest = w.max(h);
            if decoded.data().len() >= 1024 * 1024 && longest > 8 {
                crate::bitmap::bitmap_data::downsample_static_bitmap(decoded, longest / 2 + 1)
            } else {
                decoded
            }
        };
        // 0.261357：**删除最后一处降采样**（目标要求不降采样）。
        // 之前这里把静态美术降到 320 以内再上 GPU，日志显示累计「省下 2236MB」，
        // 但代价是画面糊。像素可弃 + 纹理预算 LRU 已经接管了显存压力，
        // 不再需要用画质换内存。
        // 记账：这条纹理占多少字节。撤下时按同一个数减回去。
        let tex_bytes = decoded.data().len();
        self.tex_bytes.set(tex_bytes);
        self.tex_dims.set((decoded.width(), decoded.height()));
        crate::bitmap::bitmap_data::note_art_texture_alloc(tex_bytes);
        let new_handle = backend.register_bitmap(decoded)?;
        *self.handle.borrow_mut() = Some(new_handle.clone());
        Ok(new_handle)
    }

    /// SXDffle 0.261174：如果这张静态图已经 `idle` 秒没被取用，就把 GPU 纹理撤下来。
    ///
    /// 返回撤下来的字节数（按解码后尺寸估算由调用方负责，这里只报「撤了一张」）。
    /// `compressed` 原样保留，下次渲染会重新解码上传 —— 代价是一次几毫秒的解码。
    pub fn release_texture_if_idle(&self, now: u32, idle: u32) -> bool {
        let last = self.last_used.get();
        if last == 0 {
            // 从没被画过：给它一个起点，别一上来就撤（可能是刚加载还没上屏）
            self.last_used.set(now);
            return false;
        }
        if now.saturating_sub(last) < idle {
            return false;
        }
        let mut g = self.handle.borrow_mut();
        if let Some(handle) = g.take() {
            // 0.261374：撤纹理也走复用池（369/372 的 churn 大头是「撤下→再上传」）。
            let (w, h) = self.tex_dims.get();
            ruffle_render::pool::return_bitmap_handle(w, h, handle);
            crate::bitmap::bitmap_data::note_art_texture_free(self.tex_bytes.replace(0));
            true
        } else {
            false
        }
    }

    /// 0.261362：当前这条纹理占的字节（没纹理时为 0）。
    pub fn texture_bytes(&self) -> usize {
        if self.handle.borrow().is_some() {
            self.tex_bytes.get()
        } else {
            0
        }
    }

    /// 0.261362：最后一次被绘制的时间（秒）。
    pub fn last_used_secs(&self) -> u32 {
        self.last_used.get()
    }

    /// 0.261377：借出当前纹理句柄（不标记使用）。
    pub fn peek_texture(&self) -> Option<BitmapHandle> {
        self.handle.borrow().clone()
    }

    /// 当前是否持有 GPU 纹理。
    pub fn has_texture(&self) -> bool {
        self.handle.borrow().is_some()
    }

    /// SXDffle 0.261222：**无条件撤下这张纹理**（不看 idle）。
    ///
    /// 用途：整部电影已经判冷（时间轴停了 / 字节没人读），它名下的静态图
    /// 不管各自最后一次被画是什么时候，都不会再出现了。逐张判 idle 太保守 ——
    /// 实测撤下的 2,000~3,000 张里，很多是「几分钟前画过一次」的残留。
    ///
    /// 安全性与 `release_texture_if_idle` 完全相同：`compressed` 还在，
    /// 下次画到会重新解码上传（几毫秒）。
    pub fn release_texture(&self) -> bool {
        let mut g = self.handle.borrow_mut();
        if let Some(handle) = g.take() {
            // 0.261374：同上，走复用池而不是直接丢弃。
            let (w, h) = self.tex_dims.get();
            ruffle_render::pool::return_bitmap_handle(w, h, handle);
            crate::bitmap::bitmap_data::note_art_texture_free(self.tex_bytes.replace(0));
            true
        } else {
            false
        }
    }
}

// ---------------------------------------------------------------------------
// SXDffle 0.261177：静态图的压缩字节不再复制到堆
//
// 过去 `define_bits_lossless` 走 `Cow::Owned(data.into_owned())`，
// `define_bits_jpeg_2/3/4` 走 `to_owned()` —— 每个 DefineBits* tag
// 都会把 tag 里的字节**再复制一份到堆上**。
//
// 一局 967 部 SWF、9334 张静态图，这份副本合计几百 MB，而且只要库活着就永不释放。
// 但字节本来就在 `SwfStore` 里（落盘 mmap 的窗口化解压区）：
// 存一个 `SwfSlice` 就够，解码时按需读，页面交给内核 / `madvise` 回收。
//
// 这不是「延迟加载」，是**去掉重复**：同一份字节过去在堆和映射区各有一份。
// ---------------------------------------------------------------------------

/// 位图压缩字节的来源：要么自己拥有，要么引用 SWF 存储里的一段。
#[derive(Clone)]
pub enum BitmapBytes {
    Owned(Vec<u8>),
    Slice(crate::tag_utils::SwfSlice),
}

impl BitmapBytes {
    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        match self {
            Self::Owned(v) => v,
            Self::Slice(s) => s.data(),
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        match self {
            Self::Owned(v) => v.len(),
            Self::Slice(s) => s.len(),
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 真正需要独占时才复制（例如给 JPEG 拼表）。
    pub fn into_owned(self) -> Vec<u8> {
        match self {
            Self::Owned(v) => v,
            Self::Slice(s) => s.data().to_vec(),
        }
    }
}

impl std::fmt::Debug for BitmapBytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Owned(_) => write!(f, "Owned({}B)", self.len()),
            Self::Slice(_) => write!(f, "Slice({}B)", self.len()),
        }
    }
}

/// 从「整部电影的切片」里截一段给位图用。
///
/// 跨不出映射区（指针不在范围内）时退回拷贝 —— 宁可多占几百 KB，也不能解不出图。
pub fn bitmap_bytes_from(whole: &crate::tag_utils::SwfSlice, data: &[u8]) -> BitmapBytes {
    if data.is_empty() {
        return BitmapBytes::Owned(Vec::new());
    }
    let s = whole.to_unbounded_subslice(data);
    if s.len() == data.len() {
        BitmapBytes::Slice(s)
    } else {
        BitmapBytes::Owned(data.to_vec())
    }
}

/// `DefineBitsLossless` 里除了 data 之外的全部字段。
#[derive(Clone, Debug)]
pub struct LosslessBitmap {
    pub version: u8,
    pub id: u16,
    pub format: swf::BitmapFormat,
    pub width: u16,
    pub height: u16,
    pub data: BitmapBytes,
}

/// Holds a bitmap from an SWF tag, plus the decoded width/height.
/// We avoid decompressing the image until it's actually needed - some pathological SWFS
/// like 'House' have thousands of highly-compressed (mostly empty) bitmaps, which can
/// take over 10GB of ram if we decompress them all during preloading.
#[derive(Clone, Debug)]
pub enum CompressedBitmap {
    Jpeg {
        data: BitmapBytes,
        alpha: Option<BitmapBytes>,
        width: u32,
        height: u32,
    },
    Lossless(LosslessBitmap),
}

impl CompressedBitmap {
    pub fn size(&self) -> BitmapSize {
        match self {
            CompressedBitmap::Jpeg { width, height, .. } => BitmapSize {
                width: *width,
                height: *height,
            },
            CompressedBitmap::Lossless(l) => BitmapSize {
                width: l.width.into(),
                height: l.height.into(),
            },
        }
    }

    /// 压缩字节合计（用于归因：这部分到底占多少）。
    pub fn data_len(&self) -> usize {
        match self {
            CompressedBitmap::Jpeg { data, alpha, .. } => {
                data.len() + alpha.as_ref().map_or(0, |a| a.len())
            }
            CompressedBitmap::Lossless(l) => l.data.len(),
        }
    }

    pub fn decode(&self) -> Result<RenderBitmap<'static>, RenderError> {
        match self {
            CompressedBitmap::Jpeg {
                data,
                alpha,
                width: _,
                height: _,
            } => ruffle_render::utils::decode_define_bits_jpeg(
                data.as_slice(),
                alpha.as_ref().map(|a| a.as_slice()),
            ),
            CompressedBitmap::Lossless(l) => {
                let dbl = DefineBitsLossless {
                    version: l.version,
                    id: l.id,
                    format: l.format,
                    width: l.width,
                    height: l.height,
                    data: std::borrow::Cow::Borrowed(l.data.as_slice()),
                };
                ruffle_render::utils::decode_define_bits_lossless(&dbl)
            }
        }
    }
}
