//! SXDffle —— iOS 设备字体后端（iPadOS 设备字体链）
//! =====================================================================
//! 为什么需要这个模块？
//!
//! 中文页游（如《神仙道》）为了压缩 SWF 体积，文本大量使用 **设备字体**
//! （device font），即只写字体名（"Arial" 等），实际字形由运行环境提供。
//!
//! Ruffle 的字体解析分两路：
//!   1. SWF 内嵌字体（DefineFont*）—— 字形在 SWF 里，直接渲染，不依赖系统；
//!   2. 设备字体 —— 由 `UiBackend::load_device_font` 从系统查找并注册。
//!
//! 上游 `ruffle-android` **没有实现 `UiBackend`**，因此走的是
//! `NullUiBackend` 的空实现（`load_device_font` 什么都不做），
//! 结果日志里出现：
//!
//!     WARN ruffle_core::library: Unknown device font "Arial"
//!     WARN ruffle_core::library: Unknown device font "Arimo"
//!
//! 字体查找失败后回退到 Ruffle 的 `default_font`（内置拉丁字体，不含 CJK 字形），
//! 于是中文就渲染成方块/空白 —— 这正是真机上看到"有些文字不显示或显示错误"的原因。
//!
//! 本模块用 `fontdb`（纯 Rust 字体库，桌面版同款）加载 Android 系统字体目录，
//! 让设备字体查询能命中真实字体（含 Noto Sans CJK 等中文字体）。
//! 并在找不到请求字体时主动回退到系统中文字体，保证中文可读。
//! =====================================================================

use ruffle_core::backend::ui::{
    DialogResultFuture, FileFilter, FontDefinition, FullscreenError, LanguageIdentifier,
    MouseCursor, MultiDialogResultFuture, NullUiBackend, UiBackend,
};
use ruffle_core::font::{FontFileData, FontQuery};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Arc, Mutex, OnceLock};
use url::Url;

/// Android 系统字体所在目录（不同 ROM 可能有额外目录）
const SYSTEM_FONT_DIRS: &[&str] = &[
    "/System/Library/Fonts",
    "/System/Library/Fonts/Core",
    "/System/Library/Fonts/CoreAddition",
    "/System/Library/Fonts/LanguageSupport",
    "/System/Library/Fonts/Supplemental",
    "/Library/Fonts",
];

/// 中文/日文回退候选（按优先级）。
///
/// 这些是 Android 上常见的 CJK 字体家族名；游戏请求某个不存在的字体名时，
/// 会依次尝试它们，避免中文落到不含 CJK 的拉丁字体上。
const CJK_FALLBACKS: &[&str] = &[
    "PingFang SC",
    "PingFang HK",
    "PingFang TC",
    "Hiragino Sans GB",
    "Hiragino Sans",
    "Heiti SC",
    "STHeiti",
    "Songti SC",
    "STSong",
    "Hiragino Mincho ProN",
    "Arial Unicode MS",
];

/// 0.1.2：系统目录扫描不一定能拿到 CJK 字体（iPadOS 18 上实测全部回退到了 Helvetica），
/// 这里对常见路径做显式尝试并打日志，便于下次在设备日志里定位。
const EXTRA_FONT_FILES: &[&str] = &[
    "/System/Library/Fonts/PingFang.ttc",
    "/System/Library/Fonts/Supplemental/PingFang.ttc",
    "/System/Library/Fonts/LanguageSupport/PingFang.ttc",
    "/System/Library/Fonts/Core/PingFang.ttc",
    "/System/Library/Fonts/LanguageSupport/Hiragino Sans GB.ttc",
    "/System/Library/Fonts/Supplemental/Songti.ttc",
    "/System/Library/Fonts/Hiragino Sans GB.ttc",
    "/System/Library/Fonts/Supplemental/Heiti.ttc",
];

/// 0.1.5：设备字体探针 —— 判断字体文件里的字形是否真的有轮廓。
/// 没有轮廓的字形在 Ruffle 里会退化成“空白占位”，表现就是文字不显示。
struct OutlineProbe {
    ops: u32,
}

impl ttf_parser::OutlineBuilder for OutlineProbe {
    fn move_to(&mut self, _x: f32, _y: f32) {
        self.ops += 1;
    }
    fn line_to(&mut self, _x: f32, _y: f32) {
        self.ops += 1;
    }
    fn quad_to(&mut self, _x1: f32, _y1: f32, _x: f32, _y: f32) {
        self.ops += 1;
    }
    fn curve_to(&mut self, _x1: f32, _y1: f32, _x2: f32, _y2: f32, _x: f32, _y: f32) {
        self.ops += 1;
    }
    fn close(&mut self) {}
}

fn probe_font(name: &str, bytes: &[u8], index: u32) {
    match ttf_parser::Face::parse(bytes, index) {
        Ok(face) => {
            let mut info = String::new();
            for ch in ['A', '中', '神', '仙'] {
                let gid = face.glyph_index(ch);
                let mut probe = OutlineProbe { ops: 0 };
                let has_outline = match gid {
                    Some(g) => face.outline_glyph(g, &mut probe).is_some(),
                    None => false,
                };
                info.push_str(&format!(
                    " '{}'=gid{:?} 轮廓{} 指令{}",
                    ch,
                    gid.map(|g| g.0),
                    if has_outline { "有" } else { "无" },
                    probe.ops
                ));
            }
            log::info!(
                "SXDffle 字体探针 \"{}\" index={} 字形数={} upem={} 可变={} :{}",
                name,
                index,
                face.number_of_glyphs(),
                face.units_per_em(),
                face.is_variable(),
                info
            );
        }
        Err(e) => log::warn!(
            "SXDffle 字体探针 \"{}\" index={} ttf 解析失败: {:?}",
            name, index, e
        ),
    }
}

pub struct IosUiBackend {
    /// 复用 NullUiBackend 的其余行为，只覆盖字体相关方法
    inner: NullUiBackend,
    fonts: Rc<fontdb::Database>,
}

impl IosUiBackend {
    pub fn new(storage_dir: &str) -> Self {
        let mut fonts = fontdb::Database::new();
        let mut loaded_dirs = 0usize;

        for dir in SYSTEM_FONT_DIRS {
            if std::path::Path::new(dir).is_dir() {
                let before = fonts.len();
                fonts.load_fonts_dir(dir);
                loaded_dirs += 1;
                log::info!("SXDffle 字体目录 {}：+{} 个面", dir, fonts.len() - before);
            } else {
                log::info!("SXDffle 字体目录 {}：不存在", dir);
            }
        }
        for file in EXTRA_FONT_FILES {
            if std::path::Path::new(file).is_file() {
                let before = fonts.len();
                match fonts.load_font_file(file) {
                    Ok(()) => log::info!("SXDffle 字体文件 {}：+{} 个面", file, fonts.len() - before),
                    Err(e) => log::warn!("SXDffle 字体文件 {}：读取失败 {}", file, e),
                }
            }
        }

        // 0.1.5：iPad 上 Apple 按需下载的用户字体（如完整 PingFang.ttc）优先加载
        // —— CoreText 有时指向 CorePrivate/PingFangUI.ttc（UI 变体），其轮廓不可用。
        {
            let base = "/var/mobile/Library/UserFonts/FontAssets";
            let mut files: Vec<std::path::PathBuf> = Vec::new();
            if let Ok(rd) = std::fs::read_dir(base) {
                for e in rd.flatten() {
                    let p = e.path();
                    if p.is_dir() {
                        if let Ok(rd2) = std::fs::read_dir(&p) {
                            for e2 in rd2.flatten() {
                                files.push(e2.path());
                            }
                        }
                    } else {
                        files.push(p);
                    }
                }
            }
            files.sort();
            for f in files {
                let ext = f
                    .extension()
                    .and_then(|s| s.to_str())
                    .map(|s| s.to_lowercase())
                    .unwrap_or_default();
                if !matches!(ext.as_str(), "ttc" | "ttf" | "otf") {
                    continue;
                }
                let before = fonts.len();
                match fonts.load_font_file(&f) {
                    Ok(()) => log::info!("SXDffle 用户字体 {}：+{} 个面", f.display(), fonts.len() - before),
                    Err(e) => log::warn!("SXDffle 用户字体 {}：读取失败 {}", f.display(), e),
                }
            }
        }

        // 0.1.3/0.1.8：Swift 侧用 CoreText 解析出的系统字体路径（Documents/fonts.txt）
        // 以及缓存过的用户字体路径（Documents/sxd_font_paths.txt）。
        // 0.1.8：加载顺序调整 —— 先加载 UserFonts 里的完整 PingFang（有轮廓），
        // PingFangUI.ttc 与 HiraginoKakuKothic 等推迟，只有在没有可用中文字体面时才加载。
        if let Some(docs) = std::path::Path::new(storage_dir).parent() {
            let mut paths: Vec<String> = Vec::new();
            let known = docs.join("sxd_font_paths.txt");
            if let Ok(text) = std::fs::read_to_string(&known) {
                for line in text.lines() {
                    let l = line.trim();
                    if !l.is_empty() {
                        paths.push(l.to_string());
                    }
                }
            }
            let list = docs.join("fonts.txt");
            if let Ok(text) = std::fs::read_to_string(&list) {
                for line in text.lines() {
                    let line = line.trim();
                    if line.is_empty() || line.starts_with('#') {
                        continue;
                    }
                    let path = line.rsplit('\t').next().unwrap_or(line).trim();
                    if !paths.iter().any(|p| p == path) {
                        paths.push(path.to_string());
                    }
                }
            }
            let mut user_found: Vec<String> = Vec::new();
            let mut deferred: Vec<String> = Vec::new();
            for path in &paths {
                if path.contains("PingFangUI.ttc")
                    || path.contains("HiraginoKakuGothic")
                    || path.contains("HiraginoMincho")
                {
                    deferred.push(path.clone());
                    continue;
                }
                if path.contains("/UserFonts/") && !user_found.contains(path) {
                    user_found.push(path.clone());
                }
                if !std::path::Path::new(path).is_file() {
                    log::warn!("SXDffle 字体 路径不存在：{}", path);
                    continue;
                }
                let before = fonts.len();
                match fonts.load_font_file(path) {
                    Ok(()) => log::info!("SXDffle 字体 {}：+{} 个面", path, fonts.len() - before),
                    Err(e) => log::warn!("SXDffle 字体 {}：读取失败 {}", path, e),
                }
            }
            // 没有可用中文字体面时，再把推迟的字体文件加载回来兜底
            let mut has_cjk = false;
            for face in fonts.faces() {
                let cjk_like = face.families.iter().any(|(f, _)| {
                    let l = f.to_lowercase();
                    l.contains("pingfang")
                        || l.contains("hiragino")
                        || l.contains("heiti")
                        || l.contains("songti")
                        || l.contains("cjk")
                });
                if cjk_like && Self::outline_ok(Some(face)) {
                    has_cjk = true;
                    break;
                }
            }
            if !has_cjk {
                for path in &deferred {
                    if !std::path::Path::new(path).is_file() {
                        continue;
                    }
                    let before = fonts.len();
                    match fonts.load_font_file(path) {
                        Ok(()) => log::info!("SXDffle 字体(兜底) {}：+{} 个面", path, fonts.len() - before),
                        Err(e) => log::warn!("SXDffle 字体(兜底) {}：读取失败 {}", path, e),
                    }
                }
            } else if !deferred.is_empty() {
                log::info!("SXDffle 字体：已有可画中文的字体面，跳过 {}", deferred.join(", "));
            }
            // 记住 UserFonts 路径，下次 CoreText 指向 PingFangUI 时也能用上完整字体
            if !user_found.is_empty() {
                let _ = std::fs::write(&known, user_found.join("\n"));
            }
        }

        let mut cjk: Vec<String> = Vec::new();
        for face in fonts.faces() {
            for (family, _) in &face.families {
                let lower = family.to_lowercase();
                if (lower.contains("pingfang")
                    || lower.contains("heiti")
                    || lower.contains("songti")
                    || lower.contains("hiragino")
                    || lower.contains("cjk")
                    || lower.contains("source han")
                    || lower.contains("noto sans sc"))
                    && !cjk.contains(family)
                {
                    cjk.push(family.clone());
                }
            }
        }
        log::info!(
            "SXDffle 字体库就绪：扫描 {loaded_dirs} 个目录，载入 {} 个字体面；CJK 家族 {:?}",
            fonts.len(),
            cjk
        );

        Self {
            inner: NullUiBackend::new(),
            fonts: Rc::new(fonts),
        }
    }

    /// 在字体库中按「家族名（不区分大小写）」查找
    fn find_family(&self, lowercase_name: &str) -> Option<String> {
        self.fonts.faces().find_map(|face| {
            face.families
                .iter()
                .find(|(family, _)| family.to_lowercase() == lowercase_name)
                .map(|(family, _)| family.clone())
        })
    }

    /// 回退到系统中文字体，保证中文能显示
    fn query_cjk_fallback(&self, weight: fontdb::Weight, style: fontdb::Style) -> Option<fontdb::ID> {
        for family in CJK_FALLBACKS {
            let query = fontdb::Query {
                families: &[fontdb::Family::Name(family)],
                weight,
                style,
                ..Default::default()
            };
            if let Some(id) = self.fonts.query(&query) {
                return Some(id);
            }
        }
        None
    }

    /// 0.1.7：这个字体面是否有真实字形轮廓（拿“中”或“A”试画一次）。
    fn outline_ok(face: Option<&fontdb::FaceInfo>) -> bool {
        let Some(face) = face else {
            return false;
        };
        let Some(bytes) = Self::face_bytes(face) else {
            return false;
        };
        let Ok(tt) = ttf_parser::Face::parse(bytes.as_ref().as_ref(), face.index) else {
            return false;
        };
        let Some(gid) = tt.glyph_index('中').or_else(|| tt.glyph_index('A')) else {
            return false;
        };
        let mut probe = OutlineProbe { ops: 0 };
        tt.outline_glyph(gid, &mut probe).is_some()
    }

    /// 0.1.7/0.1.8：按回退链找一个真的有轮廓的中文字体面。
    /// 0.1.8：按“家族优先级”（PingFang SC → … → Hiragino Sans）逐族扫全部已加载面，
    /// 不再只取 fontdb query 的第一个面 —— PingFangUI.ttc 的同名面没有轮廓，
    /// 而 UserFonts 里完整 PingFang.ttc 的同名面有轮廓，需要能挑到后者。
    fn pick_usable_face(
        &self,
        weight: fontdb::Weight,
        style: fontdb::Style,
    ) -> Option<fontdb::ID> {
        let _ = (weight, style);
        for family in CJK_FALLBACKS {
            for face in self.fonts.faces() {
                if face
                    .families
                    .iter()
                    .any(|(f, _)| f.eq_ignore_ascii_case(family))
                    && Self::outline_ok(Some(face))
                {
                    return Some(face.id);
                }
            }
        }
        for face in self.fonts.faces() {
            let cjk_like = face.families.iter().any(|(f, _)| {
                let l = f.to_lowercase();
                l.contains("pingfang")
                    || l.contains("hiragino")
                    || l.contains("heiti")
                    || l.contains("songti")
            });
            if cjk_like && Self::outline_ok(Some(face)) {
                return Some(face.id);
            }
        }
        None
    }

    /// 取出字体字节数据（进程级共享）。
    ///
    /// 中文字体是 19MB 级别的文件，而一个页游会依次请求 Arial、宋体、黑体、
    /// Courier New 等好几个家族 —— 如果每次都 `fs::read` 一份再交给引擎，
    /// 单个会话就要装 100MB 以上；平台一切换（新会话）内存直接翻倍。
    ///
    /// `FontFileData` 内部本来就是 `Arc<dyn AsRef<[u8]> + Send + Sync>`，所以这里按路径缓存
    /// 一份 `Arc<Vec<u8>>` 共享给所有会话，整个进程只占一份。
    fn face_bytes(face: &fontdb::FaceInfo) -> Option<Arc<dyn AsRef<[u8]> + Send + Sync>> {
        fn cache() -> &'static Mutex<HashMap<String, Arc<dyn AsRef<[u8]> + Send + Sync>>> {
            static CACHE: OnceLock<Mutex<HashMap<String, Arc<dyn AsRef<[u8]> + Send + Sync>>>> = OnceLock::new();
            CACHE.get_or_init(|| Mutex::new(HashMap::new()))
        }

        // key 用路径（Binary 字体没有路径，用名字兜底）
        let (key, inline) = match &face.source {
            fontdb::Source::File(path) => (path.to_string_lossy().into_owned(), None),
            fontdb::Source::Binary(data) => (
                format!("mem:{}", face.post_script_name),
                Some(data.as_ref().as_ref().to_vec()),
            ),
            fontdb::Source::SharedFile(path, data) => (
                path.to_string_lossy().into_owned(),
                Some(data.as_ref().as_ref().to_vec()),
            ),
        };

        let mut guard = cache().lock().ok()?;
        if let Some(hit) = guard.get(&key) {
            return Some(hit.clone());
        }
        // 0.1.12：文件字体用只读 mmap（干净 file-backed 页，Jetsam 的 phys_footprint 不计）；
        // 原先 std::fs::read 把整份 PingFang.ttc（78MB）变成常驻匿名脏页。
        if inline.is_none() {
            if let Some(shared) = Self::mmap_font_file(&key) {
                log::info!("SXDffle 字体字节 {}：mmap 只读映射 {} 字节", key, shared.as_ref().as_ref().len());
                guard.insert(key, shared.clone());
                return Some(shared);
            }
        }
        let bytes = match inline {
            Some(b) => b,
            None => std::fs::read(&key).ok()?,
        };
        let len = bytes.len();
        let shared: Arc<dyn AsRef<[u8]> + Send + Sync> = Arc::new(bytes);
        log::info!("SXDffle 字体字节 {}：堆读取 {} 字节", key, len);
        guard.insert(key, shared.clone());
        Some(shared)
    }

    #[cfg(unix)]
    fn mmap_font_file(path: &str) -> Option<Arc<dyn AsRef<[u8]> + Send + Sync>> {
        use std::os::unix::io::AsRawFd;
        let f = std::fs::File::open(path).ok()?;
        let len = f.metadata().ok()?.len() as usize;
        if len == 0 {
            return None;
        }
        unsafe {
            let p = libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_PRIVATE,
                f.as_raw_fd(),
                0,
            );
            if p == libc::MAP_FAILED {
                return None;
            }
            Some(Arc::new(MmapBytes { ptr: p as *mut u8, len }))
        }
    }

    #[cfg(not(unix))]
    fn mmap_font_file(_path: &str) -> Option<Arc<dyn AsRef<[u8]> + Send + Sync>> {
        None
    }
}

/// 0.1.12：文件字体的只读 mmap 视图（AsRef<[u8]>，Drop 时 munmap）。
struct MmapBytes {
    ptr: *mut u8,
    len: usize,
}
unsafe impl Send for MmapBytes {}
unsafe impl Sync for MmapBytes {}
impl AsRef<[u8]> for MmapBytes {
    fn as_ref(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}
impl Drop for MmapBytes {
    fn drop(&mut self) {
        #[cfg(unix)]
        unsafe {
            libc::munmap(self.ptr as *mut libc::c_void, self.len);
        }
    }
}

impl UiBackend for IosUiBackend {
    fn mouse_visible(&self) -> bool {
        self.inner.mouse_visible()
    }

    fn set_mouse_visible(&mut self, visible: bool) {
        self.inner.set_mouse_visible(visible)
    }

    fn set_mouse_cursor(&mut self, cursor: MouseCursor) {
        self.inner.set_mouse_cursor(cursor)
    }

    fn clipboard_content(&mut self) -> String {
        self.inner.clipboard_content()
    }

    fn set_clipboard_content(&mut self, content: String) {
        self.inner.set_clipboard_content(content)
    }

    fn set_fullscreen(&mut self, is_full: bool) -> Result<(), FullscreenError> {
        self.inner.set_fullscreen(is_full)
    }

    fn display_root_movie_download_failed_message(&self, invalid_swf: bool, fetch_error: String) {
        self.inner
            .display_root_movie_download_failed_message(invalid_swf, fetch_error)
    }

    fn message(&self, message: &str) {
        self.inner.message(message)
    }

    fn display_unsupported_video(&self, url: Url) {
        self.inner.display_unsupported_video(url)
    }

    fn open_virtual_keyboard(&self) {
        self.inner.open_virtual_keyboard()
    }

    fn close_virtual_keyboard(&self) {
        self.inner.close_virtual_keyboard()
    }

    fn language(&self) -> LanguageIdentifier {
        self.inner.language()
    }

    fn display_file_open_dialog(&mut self, filters: Vec<FileFilter>) -> Option<DialogResultFuture> {
        self.inner.display_file_open_dialog(filters)
    }

    fn display_file_open_dialog_multiple(
        &mut self,
        filters: Vec<FileFilter>,
    ) -> Option<MultiDialogResultFuture> {
        self.inner.display_file_open_dialog_multiple(filters)
    }

    fn close_file_dialog(&mut self) {
        self.inner.close_file_dialog()
    }

    fn display_file_save_dialog(
        &mut self,
        file_name: String,
        domain: String,
    ) -> Option<DialogResultFuture> {
        self.inner.display_file_save_dialog(file_name, domain)
    }

    // ================= 核心：设备字体加载 =================
    fn load_device_font(&self, query: &FontQuery, register: &mut dyn FnMut(FontDefinition)) {
        let weight = if query.is_bold {
            fontdb::Weight::BOLD
        } else {
            fontdb::Weight::NORMAL
        };
        let style = if query.is_italic {
            fontdb::Style::Italic
        } else {
            fontdb::Style::Normal
        };

        // 1) 先按请求的字体名查找（fontdb 的 query 区分大小写，
        //    因此先不区分大小写地解析出规范家族名，再查询）
        let id = self
            .find_family(query.lowercase_name.as_str())
            .and_then(|family| {
                self.fonts.query(&fontdb::Query {
                    families: &[fontdb::Family::Name(&family)],
                    weight,
                    style,
                    ..Default::default()
                })
            })
            // 2) 找不到就回退到系统中文字体 —— 否则中文会渲染成方块
            .or_else(|| self.query_cjk_fallback(weight, style));

        let Some(id) = id else {
            log::warn!(
                "SXDffle: 未找到设备字体 \"{}\"（粗体={}, 斜体={}）",
                query.name,
                query.is_bold,
                query.is_italic
            );
            return;
        };

        // 0.1.7：确认选中的字体面能给出真实字形轮廓（PingFangUI.ttc 这类 UI 变体可能没有）；
        // 没有轮廓的字体会被 Ruffle 当成空白占位 —— 表现就是“文字不显示”。
        let mut id = id;
        if !Self::outline_ok(self.fonts.face(id)) {
            if let Some(alt) = self.pick_usable_face(weight, style) {
                let old_name = self
                    .fonts
                    .face(id)
                    .map(|f| f.post_script_name.clone())
                    .unwrap_or_default();
                let new_name = self
                    .fonts
                    .face(alt)
                    .map(|f| f.post_script_name.clone())
                    .unwrap_or_default();
                log::warn!(
                    "SXDffle 设备字体 \"{}\" 的原选定面 \"{}\" 无字形轮廓 → 改用 \"{}\"",
                    query.name, old_name, new_name
                );
                id = alt;
            }
        }

        let Some(face) = self.fonts.face(id) else {
            return;
        };

        let Some(bytes) = Self::face_bytes(face) else {
            log::warn!("SXDffle: 无法读取字体数据 {}", face.post_script_name);
            return;
        };

        probe_font(&face.post_script_name, bytes.as_ref().as_ref(), face.index);
        log::info!(
            "SXDffle 设备字体 \"{}\" → \"{}\"（{} 字节, 粗体={}, 斜体={}）",
            query.name,
            face.post_script_name,
            bytes.as_ref().as_ref().len(),
            query.is_bold,
            query.is_italic
        );

        register(FontDefinition::FontFile {
            name: query.name.clone(),
            is_bold: query.is_bold,
            is_italic: query.is_italic,
            data: FontFileData::new_shared(bytes.clone()),
            index: face.index,
        });
    }

    /// SXDffle：不做字形排序。
    ///
    /// 上游桌面版在 Unix 上借助 fontconfig 做"候选字体排序"（用于把
    /// 缺失字形的字符分配到其它字体上）。iOS 无 fontconfig，
    /// 返回空列表即可；中文覆盖由上面的 CJK 回退保证。
    fn sort_device_fonts(
        &self,
        _query: &FontQuery,
        _register: &mut dyn FnMut(FontDefinition),
    ) -> Vec<FontQuery> {
        Vec::new()
    }
}

impl Default for IosUiBackend {
    fn default() -> Self {
        Self::new("")
    }
}
