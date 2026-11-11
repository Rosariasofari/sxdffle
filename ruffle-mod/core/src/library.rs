use crate::avm1::{PropertyMap as Avm1PropertyMap, PropertyMap};
use crate::avm2::{Class as Avm2Class, Domain as Avm2Domain};
use crate::backend::audio::SoundHandle;
use crate::character::Character;

use crate::display_object::{Bitmap, Graphic, MorphShape, Text};
use crate::font::{Font, FontDescriptor, FontLike, FontQuery, FontType};
use crate::prelude::*;
use crate::string::AvmString;
use crate::tag_utils::{SwfMovie, SwfMovieData};
use gc_arena::{Collect, Mutation};
use ruffle_render::backend::RenderBackend;
use ruffle_render::bitmap::BitmapHandle;
use ruffle_render::utils::remove_invalid_jpeg_data;
use ruffle_wstr::{WStr, WString};

use crate::backend::ui::{FontDefinition, UiBackend};
use crate::font::DefaultFont;
use fnv::{FnvHashMap, FnvHashSet};
use std::collections::HashMap;

#[derive(Clone, Collect)]
#[collect(no_drop)]
struct MovieSymbol<'gc>(SwfMovie<'gc>, CharacterId);

/// The mappings between class objects and library characters defined by
/// `SymbolClass`.
#[derive(Collect)]
#[collect(no_drop)]
pub struct Avm2ClassRegistry<'gc> {
    /// A list of AVM2 class objects and the character IDs they are expected to
    /// instantiate.
    class_map: HashMap<Avm2Class<'gc>, MovieSymbol<'gc>>,
}

impl Default for Avm2ClassRegistry<'_> {
    fn default() -> Self {
        Self::new()
    }
}

impl<'gc> Avm2ClassRegistry<'gc> {
    pub fn new() -> Self {
        Self {
            class_map: HashMap::new(),
        }
    }

    /// Retrieve the library symbol for a given AVM2 class object.
    ///
    /// A value of `None` indicates that this AVM2 class is not associated with
    /// a library symbol.
    ///
    /// SXDffle：这里必须走弱引用升级 —— SymbolClass 注册表是全局的，
    /// 一旦强引用 `SwfMovie`，任何有 SymbolClass 的 SWF 都会永远活着，
    /// `MovieLibraries::sweep` 的判据就永远不成立。
    pub fn class_symbol(&self, class_def: Avm2Class<'gc>) -> Option<(SwfMovie<'gc>, CharacterId)> {
        match self.class_map.get(&class_def) {
            Some(MovieSymbol(movie, symbol)) => Some((*movie, *symbol)),
            None => None,
        }
    }

    /// Associate an AVM2 class definition with a given library symbol.
    pub fn set_class_symbol(
        &mut self,
        class_def: Avm2Class<'gc>,
        movie: SwfMovie<'gc>,
        symbol: CharacterId,
    ) {
        if let Some(old) = self.class_map.get(&class_def) {
            if SwfMovie::ptr_eq(&movie, &old.0) && symbol != old.1 {
                tracing::warn!(
                    "Tried to overwrite class {:?} id={:?} with symbol id={:?} from same movie",
                    class_def,
                    old.1,
                    symbol,
                );
            }
            return;
        }
        self.class_map.insert(class_def, MovieSymbol(movie, symbol));
    }
}

/// Symbol library for a single given SWF.
#[derive(Collect)]
#[collect(no_drop)]
pub struct MovieLibrary<'gc> {
    swf: SwfMovie<'gc>,
    characters: HashMap<CharacterId, Character<'gc>>,
    export_characters: Avm1PropertyMap<'gc, CharacterId>,
    imported_assets: HashMap<AvmString<'gc>, CharacterId>,
    jpeg_tables: Option<Vec<u8>>,
    fonts: FontMap<'gc>,
    avm2_domain: Option<Avm2Domain<'gc>>,
    /// SXDffle 0.261161：角色表是否已经被回收。
    ///
    /// 摘库不再把整个 `MovieLibrary` 从表里删掉，而是**清空内容、保留骨架**。
    /// 原因：`MovieLibrary::avm2_domain()` 是 `unwrap()`，而 `library_for_movie_mut`
    /// 在表里找不到时会新建一个 `avm2_domain = None` 的空库 ——
    /// 0.261160 就是用 `last_render` 判据摘了 70 部库，随后游戏重新 preload，
    /// 走到 `DoAbc` 取 domain 时直接 panic（`library.rs:346`）。
    ///
    /// 保留骨架后 domain 一直在，角色表和纹理照样能放掉。
    released: bool,
    /// 0.261239：**最后一次被实例化/查角色**（进程内秒数）。
    ///
    /// 238 的实测暴露了问题：`Library 回收 300 个` 之后出现 5,042 条
    /// `Tried to instantiate a non-registered character ID 5272` —— 说明游戏
    /// 还在从那些「已 unload」的库里实例化角色。
    /// 这个时间戳让摘库多一条硬条件：**最近 N 秒还被要过角色的库不摘**。
    last_char_use: std::cell::Cell<u32>,
    /// 0.261376：**静态位图按 character 共享解码结果**（Flash 语义）。
    ///
    /// 现状（`instantiate_display_object` 里）是每个实例都 `decode()` 一次 +
    /// `Bitmap::new` 新建 BitmapData —— 同一张图被 N 个实例用到就占 N 份像素 +
    /// N 张 GPU 纹理。374 日志：SWF 静态图 606 个/114MB 纹理，其中大量重复。
    ///
    /// 用普通 `HashMap` 字段（`&mut self` 就能改）；gc-arena 的 `RefCell<T>`
    /// 要求 `T: 'static`，装不了 GC 指针，所以不能用内部可变性容器。
    bitmap_cache: HashMap<CharacterId, crate::bitmap::bitmap_data::BitmapData<'gc>>,
}

impl<'gc> MovieLibrary<'gc> {
    pub fn new(swf: SwfMovie<'gc>) -> Self {
        Self {
            swf,
            characters: HashMap::new(),
            imported_assets: HashMap::new(),
            export_characters: Avm1PropertyMap::new(),
            jpeg_tables: None,
            fonts: Default::default(),
            avm2_domain: None,
            released: false,
            last_char_use: std::cell::Cell::new(0),
            bitmap_cache: HashMap::new(),
        }
    }

    /// 0.261239：记一次「角色被要过」。
    #[inline]
    fn touch(&self) {
        self.last_char_use
            .set(SwfMovieData::now_secs().max(1));
    }

    /// 0.261239：最近 `secs` 秒内是否被要过角色。
    pub fn used_within(&self, now: u32, secs: u32) -> bool {
        let t = self.last_char_use.get();
        t != 0 && now.saturating_sub(t) < secs
    }

    /// 0.261240：最后一次被要角色的时刻（0 = 从没被要过）。
    pub fn last_char_use_secs(&self) -> u32 {
        self.last_char_use.get()
    }

    /// SXDffle：库里是否存在「时间轴角色」（DefineSprite 解析出来的 MovieClip）。
    ///
    /// 纯图集/纯形状的 SWF 在 preload 完成后永远不需要再读字节
    /// （位图已解码、形状已解析成结构），这类电影的字节可以安全丢弃。
    /// 含 DefineSprite 的则不行：`stop()` 在某帧的 clip 之后仍可能被 `play()` 唤醒，
    /// 那一刻要从字节里读 Place 标签 —— 读到空就会丢子对象甚至崩。
    pub fn has_timeline_characters(&self) -> bool {
        self.characters
            .values()
            .any(|c| matches!(c, Character::MovieClip(_)))
    }

    /// Registers a character; returns `true` if successful, or `false` if a character with
    /// the given ID already exists.
    pub fn register_character(&mut self, id: CharacterId, character: Character<'gc>) -> bool {
        use std::collections::hash_map::Entry;
        match self.characters.entry(id) {
            Entry::Vacant(e) => {
                if let Character::Font(font) = character {
                    self.fonts.register(font);
                }
                e.insert(character);
                true
            }
            Entry::Occupied(_) => {
                tracing::error!("Character ID collision: Tried to register ID {} twice", id);
                false
            }
        }
    }

    /// Registers an export name for a given character ID.
    /// This character will then be instantiable from AVM1.
    pub fn register_export(&mut self, id: CharacterId, export_name: AvmString<'gc>) {
        let character_exists = self.contains_character(id);
        debug_assert!(character_exists);
        if !character_exists {
            tracing::error!(
                "Tried to register export '{export_name}' for a non-existent character {id}"
            );
            return;
        }

        self.export_characters.insert(export_name, id, false);
    }

    pub fn register_font_name(&mut self, character_id: u16, font_name: &str) {
        let Some(Character::Font(font)) = self.character_by_id(character_id) else {
            return;
        };

        let descriptor = FontDescriptor::from_parts(
            font_name,
            font.descriptor().bold(),
            font.descriptor().italic(),
        );
        self.fonts.register_with_descriptor(font, &descriptor);
    }

    pub fn characters(&self) -> &HashMap<CharacterId, Character<'gc>> {
        &self.characters
    }

    pub fn export_characters(&self) -> &PropertyMap<'gc, CharacterId> {
        &self.export_characters
    }

    pub fn contains_character(&self, id: CharacterId) -> bool {
        self.characters.contains_key(&id)
    }

    pub fn character_by_id(&self, id: CharacterId) -> Option<Character<'gc>> {
        self.characters.get(&id).copied()
    }

    pub fn character_by_export_name(&self, name: &WStr) -> Option<(CharacterId, Character<'gc>)> {
        if let Some(id) = self.export_characters.get(name, false)
            && let Some(character) = self.characters.get(id)
        {
            return Some((*id, *character));
        }
        None
    }

    pub fn character_id_by_import_name(&self, name: &WStr) -> Option<CharacterId> {
        self.imported_assets.get(name).copied()
    }

    pub fn register_import(&mut self, name: AvmString<'gc>, id: CharacterId) {
        self.imported_assets.insert(name, id);
    }

    /// Instantiates the library item with the given character ID into a display object.
    /// The object must then be post-instantiated before being used.
    pub fn instantiate_by_id(
        &mut self,
        id: CharacterId,
        mc: &Mutation<'gc>,
    ) -> Option<DisplayObject<'gc>> {
        if let Some(&character) = self.characters.get(&id) {
            self.touch();
            self.instantiate_display_object(id, character, mc)
        } else {
            crate::loader_stats::note_missing_character();
            tracing::error!("Tried to instantiate a non-registered character ID {id}");
            None
        }
    }

    /// Instantiates the library item with the given export name into a display object.
    /// The object must then be post-instantiated before being used.
    pub fn instantiate_by_export_name(
        &mut self,
        export_name: &WStr,
        mc: &Mutation<'gc>,
    ) -> Option<DisplayObject<'gc>> {
        if let Some((id, character)) = self.character_by_export_name(export_name) {
            self.instantiate_display_object(id, character, mc)
        } else {
            tracing::error!("Tried to instantiate a non-registered character {export_name}");
            None
        }
    }

    /// Instantiates the given character into a display object.
    /// The object must then be post-instantiated before being used.
    fn instantiate_display_object(
        &mut self,
        id: CharacterId,
        character: Character<'gc>,
        mc: &Mutation<'gc>,
    ) -> Option<DisplayObject<'gc>> {
        match character {
            Character::Bitmap(bitmap) => {
                let avm2_class = bitmap.avm2_class();
                // 0.261376：**同一 character 只解码一次，实例共享同一份 BitmapData**。
                //
                // 只有「没有 AVM2 类」的位图才共享：带 SymbolClass 的位图会走 AVM2 构造，
                // 脚本能通过 `Bitmap.bitmapData` 改像素，共享会破坏语义。
                let shareable = matches!(
                    avm2_class,
                    crate::display_object::BitmapClass::NoSubclass
                );
                let cached = if shareable {
                    self.bitmap_cache.get(&id).copied()
                } else {
                    None
                };
                let (bitmap_data, is_new) = match cached {
                    Some(bd) => (bd, false),
                    None => {
                        let decoded = bitmap.compressed().decode().unwrap();
                        let fresh = Bitmap::new(mc, id, decoded, self.swf);
                        (fresh.bitmap_data(), true)
                    }
                };
                if is_new {
                    crate::bitmap::bitmap_data::note_bitmap_instantiated();
                    bitmap_data.set_source(mc, self.swf, id);
                    if shareable {
                        self.bitmap_cache.insert(id, bitmap_data);
                    }
                }
                let bitmap = Bitmap::new_with_bitmap_data(mc, id, bitmap_data, true, self.swf);
                bitmap.set_avm2_bitmapdata_class(mc, avm2_class);
                Some(bitmap.instantiate(mc).into())
            }
            Character::EditText(edit_text) => Some(edit_text.instantiate(mc).into()),
            Character::Graphic(graphic) => Some(graphic.instantiate(mc).into()),
            Character::MorphShape(morph_shape) => Some(morph_shape.instantiate(mc).into()),
            Character::MovieClip(movie_clip) => Some(movie_clip.instantiate(mc).into()),
            Character::Avm1Button(button) => Some(button.instantiate(mc).into()),
            Character::Avm2Button(button) => Some(button.instantiate(mc).into()),
            Character::Text(text) => Some(text.instantiate(mc).into()),
            Character::Video(video) => Some(video.instantiate(mc).into()),
            _ => {
                // Cannot instantiate non-display object
                None
            }
        }
    }

    pub fn get_font(&self, id: CharacterId) -> Option<Font<'gc>> {
        if let Some(&Character::Font(font)) = self.characters.get(&id) {
            Some(font)
        } else {
            None
        }
    }

    pub fn embedded_fonts(&self) -> Vec<Font<'gc>> {
        self.fonts.all()
    }

    /// Returns the `Graphic` with the given character ID.
    /// Returns `None` if the ID does not exist or is not a `Graphic`.
    pub fn get_graphic(&self, id: CharacterId) -> Option<Graphic<'gc>> {
        if let Some(&Character::Graphic(graphic)) = self.characters.get(&id) {
            Some(graphic)
        } else {
            None
        }
    }

    /// Returns the `MorphShape` with the given character ID.
    /// Returns `None` if the ID does not exist or is not a `MorphShape`.
    pub fn get_morph_shape(&self, id: CharacterId) -> Option<MorphShape<'gc>> {
        if let Some(&Character::MorphShape(morph_shape)) = self.characters.get(&id) {
            Some(morph_shape)
        } else {
            None
        }
    }

    pub fn get_sound(&self, id: CharacterId) -> Option<SoundHandle> {
        if let Some(Character::Sound(sound)) = self.characters.get(&id) {
            Some(*sound)
        } else {
            None
        }
    }

    /// Returns the `Text` with the given character ID.
    /// Returns `None` if the ID does not exist or is not a `Text`.
    pub fn get_text(&self, id: CharacterId) -> Option<Text<'gc>> {
        if let Some(&Character::Text(text)) = self.characters.get(&id) {
            Some(text)
        } else {
            None
        }
    }

    pub fn set_jpeg_tables(&mut self, data: &[u8]) {
        if self.jpeg_tables.is_some() {
            // SWF spec says there should only be one JPEGTables tag.
            // TODO: What is the behavior when there are multiples?
            tracing::warn!("SWF contains multiple JPEGTables tags");
            return;
        }
        // Some SWFs have a JPEGTables tag with 0 length; ignore these.
        // (Does this happen when there is only a single DefineBits tag?)
        self.jpeg_tables = if data.is_empty() {
            None
        } else {
            Some(remove_invalid_jpeg_data(data).to_vec())
        }
    }

    pub fn jpeg_tables(&self) -> Option<&[u8]> {
        self.jpeg_tables.as_ref().map(|data| &data[..])
    }

    /// SXDffle 0.261161：清空角色表 / 字体 / JPEG 表，保留 `swf` 与 `avm2_domain`。
    ///
    /// 返回清掉的角色数（日志用）。重复调用是幂等的。
    pub fn release_contents(&mut self) -> usize {
        if self.released {
            return 0;
        }
        self.released = true;
        let n = self.characters.len();
        self.characters.clear();
        // 0.261376：摘库时同步丢弃共享解码缓存，否则像素跟着库常驻。
        self.bitmap_cache.clear();
        self.bitmap_cache.shrink_to_fit();
        self.characters.shrink_to_fit();
        self.export_characters = Avm1PropertyMap::new();
        self.imported_assets.clear();
        self.fonts = Default::default();
        self.jpeg_tables = None;
        n
    }

    /// 角色表是否已经回收。
    #[inline]
    pub fn is_released(&self) -> bool {
        self.released
    }

    pub fn set_avm2_domain(&mut self, avm2_domain: Avm2Domain<'gc>) {
        self.avm2_domain = Some(avm2_domain);
    }

    /// Get the AVM2 domain this movie runs under.
    ///
    /// Note that the presence of an AVM2 domain does *not* indicate that this
    /// movie provides AVM2 code. For example, a movie may have been loaded by
    /// AVM2 code into a particular domain, even though it turned out to be
    /// an AVM1 movie, and thus this domain is unused.
    pub fn avm2_domain(&self) -> Avm2Domain<'gc> {
        self.avm2_domain.unwrap()
    }

    pub fn try_avm2_domain(&self) -> Option<Avm2Domain<'gc>> {
        self.avm2_domain
    }
}

pub struct MovieLibrarySource<'a, 'gc> {
    pub library: &'a MovieLibrary<'gc>,
}

impl ruffle_render::bitmap::BitmapSource for MovieLibrarySource<'_, '_> {
    fn bitmap_size(&self, id: u16) -> Option<ruffle_render::bitmap::BitmapSize> {
        if let Some(Character::Bitmap(bitmap)) = self.library.characters.get(&id) {
            Some(bitmap.compressed().size())
        } else {
            None
        }
    }

    fn bitmap_handle(&self, id: u16, backend: &mut dyn RenderBackend) -> Option<BitmapHandle> {
        let Some(Character::Bitmap(bitmap)) = self.library.characters.get(&id) else {
            return None;
        };

        match bitmap.bitmap_handle(backend) {
            Ok(handle) => Some(handle),
            Err(e) => {
                tracing::error!("Failed to register bitmap character {id}: {e}");
                None
            }
        }
    }
}

#[derive(Collect)]
#[collect(no_drop)]
struct MovieLibraries<'gc>(HashMap<SwfMovie<'gc>, MovieLibrary<'gc>>);

impl<'gc> MovieLibraries<'gc> {
    fn new() -> Self {
        Self(HashMap::new())
    }

    fn get(&self, movie: SwfMovie<'gc>) -> Option<&MovieLibrary<'gc>> {
        self.0.get(&movie)
    }

    fn get_or_insert_mut(&mut self, movie: SwfMovie<'gc>) -> &mut MovieLibrary<'gc> {
        self.0
            .entry(movie)
            .or_insert_with(|| MovieLibrary::new(movie))
    }

    fn known_movies(&self) -> Vec<SwfMovie<'gc>> {
        self.0.keys().copied().collect()
    }

    fn resident_stats(&self) -> (usize, usize) {
        self.0
            .iter()
            .fold((0, 0), |(n, b), (movie, _)| (n + 1, b + movie.data_len()))
    }

    /// 目前不可用：库与角色之间是自环（库→MovieClip→SwfMovie），
    /// 电影永远不会被判死。保留接口给后续的存储模型重写。
    fn sweep(&mut self) -> (usize, usize) {
        (0, 0)
    }
}

/// Symbol library for multiple movies.
#[derive(Collect)]
#[collect(no_drop)]
pub struct Library<'gc> {
    /// All the movie libraries.
    movie_libraries: MovieLibraries<'gc>,

    /// A cache of seen device fonts.
    // TODO: Descriptors shouldn't be stored in fonts. Fonts should be a list that we iterate and ask "do you match". A font can have zero or many names.
    device_fonts: FontMap<'gc>,

    /// "Global" embedded fonts, registered through AVM2 `Font.registerFont`.
    /// These should be checked before any Movie-specific library's own fonts.
    global_fonts: FontMap<'gc>,

    /// A set of which fonts we've asked from the backend already, to help with negative caching.
    /// If we've asked for a specific font, record it here and don't ask again.
    font_lookup_cache: FnvHashSet<FontQuery>,

    /// Cached font sort queries.
    font_sort_cache: FnvHashMap<FontQuery, Vec<Font<'gc>>>,

    /// The implementation names of each default font.
    default_font_names: FnvHashMap<DefaultFont, Vec<String>>,

    /// The cached list of implementations per default font.
    default_font_cache: FnvHashMap<(DefaultFont, bool, bool), Vec<Font<'gc>>>,

    /// A list of the symbols associated with specific AVM2 constructor
    /// prototypes.
    avm2_class_registry: Avm2ClassRegistry<'gc>,
}

/// SXDffle 0.261171：最近一次摘掉的库文件名（最多 6 个），只用于日志。
static LAST_PRUNED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// 取最近一次摘库的文件名。
pub fn last_pruned_urls() -> Vec<String> {
    LAST_PRUNED
        .lock()
        .map(|v| v.clone())
        .unwrap_or_default()
}

impl<'gc> Library<'gc> {
    pub fn empty() -> Self {
        Self {
            movie_libraries: MovieLibraries::new(),
            device_fonts: Default::default(),
            global_fonts: Default::default(),
            font_lookup_cache: Default::default(),
            font_sort_cache: Default::default(),
            default_font_names: Default::default(),
            default_font_cache: Default::default(),
            avm2_class_registry: Default::default(),
        }
    }

    pub fn library_for_movie(&self, movie: SwfMovie<'gc>) -> Option<&MovieLibrary<'gc>> {
        // 刷新「最近使用」：只要有代码来查这个库，就说明这部电影还活着，
        // 不能回收它的解压字节。
        movie.touch(SwfMovieData::now_secs());
        self.movie_libraries.get(movie)
    }

    pub fn library_for_movie_mut(&mut self, movie: SwfMovie<'gc>) -> &mut MovieLibrary<'gc> {
        movie.touch(SwfMovieData::now_secs());
        self.movie_libraries.get_or_insert_mut(movie)
    }

    /// SXDffle：回收「已解析完 + 长时间没被查表」的电影解压字节。
    ///
    /// 战报会加载 900 多部电影、解压后近 900MB，而同一时刻只有几部在播。
    /// 这些字节挂在 `movie_libraries` 的键上，GC 碰不到、`mi_collect` 也削不动，
    /// 是「退回宗门内存不降」的直接原因。
    ///
    /// 安全性由三处保证：
    /// 1. 只有 `loaded`（整片 preload 完成）才动 —— 没解析完的绝对不能丢；
    /// 2. 只有 `Arc::strong_count == 1` 才动 —— 有 SwfSlice（preload/视频）在用时自动放回；
    /// 3. 已经 preload 过的电影再进 preload 会因 `len()==0` 直接返回完成，不会重读。
    ///
    /// 返回 (电影数, 释放字节)。
    pub fn release_cold_movie_data(
        &self,
        idle_secs: u32,
        exclude: Option<SwfMovie<'gc>>,
    ) -> (usize, usize) {
        let now = SwfMovieData::now_secs();
        let mut n = 0usize;
        let mut bytes = 0usize;
        for movie in self.movie_libraries.known_movies() {
            if let Some(ex) = exclude
                && SwfMovie::ptr_eq(&movie, &ex)
            {
                continue;
            }
            // SXDffle：只回收「没有时间轴角色」的电影 —— 这类电影的字节
            // 在 preload 完成后确实再也用不到，不依赖任何时间启发式。
            // 含 DefineSprite 的一律跳过（0.261111 的战斗崩溃就是这类电影
            // 被回收后又被 play() 唤醒）。
            let pure_assets = self
                .movie_libraries
                .get(movie)
                .map(|lib| !lib.has_timeline_characters())
                .unwrap_or(false);
            if !pure_assets {
                continue;
            }
            let freed = movie.try_release_data(now, idle_secs);
            if freed > 0 {
                n += 1;
                bytes += freed;
            }
        }
        (n, bytes)
    }

    /// SXDffle 0.261126：闲置电影的**整条库**回收。
    ///
    /// 0.261125 实测：战报加载 398 部电影、解压字节 718MB，退回宗门后
    /// 「SWF解析」仍占 1113MB，是稳态 3.9GB 里唯一的大项。
    /// `release_cold_movie_data` 只敢碰「无时间轴角色」的纯资源 SWF，
    /// 而 342 部单位动作电影全都带 DefineSprite，一个都碰不到。
    ///
    /// 这里换个判据：`try_release_data` 能把字节放掉，说明这部电影
    /// **已经整片 preload 完、且 last_active / last_used 都超过了 idle 秒**。
    /// 那种状态下它的帧标签不会再被读，角色表也只是白占内存 ——
    /// 于是整条 `MovieLibrary` 摘掉，Shape / BitmapHandle(GPU 纹理) 一起进 GC。
    ///
    /// 代价：被摘掉的电影如果之后又被 play()，动画会缺帧（不崩，越界读返回空切片）。
    /// 所以 idle 取 180 秒，并且外部有开关可以随时关掉。
    pub fn sweep_idle_movies(
        &mut self,
        idle_secs: u32,
        exclude: Option<SwfMovie<'gc>>,
        enabled: bool,
    ) -> (usize, usize) {
        if !enabled || idle_secs == 0 {
            return (0, 0);
        }
        let now = SwfMovieData::now_secs();
        let movies = self.movie_libraries.known_movies();
        let mut n = 0usize;
        let mut bytes = 0usize;
        // SXDffle 0.261171：记录被摘的库文件名（最多 6 个）。
        let mut pruned_urls: Vec<String> = Vec::new();
        // SXDffle 0.261158：单轮限流。
        //
        // 放宽 `is_loaded` 之后，候选从个位数变成 349 部。一次全摘有两个风险：
        // 一是 `force_full_gc` 要在 190 万对象上跑完整 mark/sweep，卡顿叠加；
        // 二是如果某类库游戏后面还要 `getDefinition`，一次性全丢会让问题
        // 从「偶发缺帧」直接变成「必崩」。80 部/轮 ≈ 15 秒消化一批，
        // 既能在一分钟内回落，又能把风险摊开。
        // 0.261320：单轮上限固定（去掉旋钮）。判定可回收后要在 5 秒内收完，
        // 所以一轮放大到 1024 部，不再分批消化。
        let max_per_sweep = 1024usize;
        for movie in movies {
            if n >= max_per_sweep {
                break;
            }
            if let Some(ex) = exclude
                && SwfMovie::ptr_eq(&movie, &ex)
            {
                continue;
            }
            // SXDffle 0.261161：已经清空过的表项不再计入候选。
            // 表项现在会一直留着（为了保住 `avm2_domain`），不跳过的话
            // `摘库候选` 会随着时间无限膨胀，日志失去意义。
            if self
                .movie_libraries
                .get(movie)
                .map(|l| l.is_released())
                .unwrap_or(false)
            {
                continue;
            }
            crate::loader_stats::note_sweep_candidate();
            // SXDffle 0.261158：把「为什么没摘」记下来。
            // 349 部一直不动时，这行数据能区分「游戏真的还在用」和「判据失灵」。
            if !movie.is_loaded() {
                crate::loader_stats::note_sweep_skip(true);
                continue;
            }
            // SXDffle 0.261148：判据用 `idle_for`，不再看「这次释放了多少字节」。
            // 字节可能早已被 `evict_resident_data` 逐出，再逐出就是 0 ——
            // 用返回值判断会让摘库永远不触发。
            if !movie.idle_for(now, idle_secs) {
                crate::loader_stats::note_sweep_skip(false);
                continue;
            }
            // 顺手把剩下的窗口也放掉（可能已经是 0）。
            bytes += movie.evict_data();
            // SXDffle 0.261161：清空内容而不是 `remove` 表项。
            // 表项留着 → `avm2_domain` 不会变成 None → 不会 panic。
            if let Some(lib) = self.movie_libraries.0.get_mut(&movie) {
                if lib.is_released() {
                    continue;
                }
                lib.release_contents();
            }
            // SXDffle 0.261156：之前这个计数器从没被调用过，
            // 日志里 `Library 回收` 长期是 0，看起来像「一个都没回收」。
            crate::loader_stats::note_library_pruned();
            n += 1;
            // SXDffle 0.261171：把被摘的库 URL 记下来。
            //
            // 之前只打数量 ——「摘了 80 部」根本没法判断摘到的是不是下一幕要用的。
            // 有了 URL，一看就知道「哦，战报场景刚被我们清空了，难怪结算界面出不来」。
            if pruned_urls.len() < 6 {
                let u = movie.url();
                let short = u.rsplit('/').next().unwrap_or(u).to_string();
                pruned_urls.push(short);
            }
        }
        if !pruned_urls.is_empty() {
            if let Ok(mut g) = LAST_PRUNED.lock() {
                *g = pruned_urls;
            }
        }
        (n, bytes)
    }

    /// SXDffle 0.261145：内存压力下的**只逐出字节**路径。
    ///
    /// 与 `sweep_idle_movies` 的区别：
    /// - 不动库表，角色/纹理都留着，只是把解压窗口还给系统；
    /// - 判据只看 `last_active`（时间轴有没有推进），不看 `last_used`：
    ///   库查表只返回角色，并不代表马上要读 tag 字节；
    /// - 丢掉的字节下次真被读时会从压缩字节重放，所以不会缺帧。
    ///
    /// 返回 (电影数, 释放字节)。
    pub fn evict_resident_data(
        &self,
        idle_secs: u32,
        exclude: Option<SwfMovie<'gc>>,
    ) -> (usize, usize) {
        let now = SwfMovieData::now_secs();
        let mut n = 0usize;
        let mut bytes = 0usize;
        for movie in self.movie_libraries.known_movies() {
            if let Some(ex) = exclude
                && SwfMovie::ptr_eq(&movie, &ex)
            {
                continue;
            }
            if !movie.is_loaded() {
                continue;
            }
            // SXDffle 0.261158：这里原来取两者**较大值**（= 两个都冷了才逐出），
            // 结果是一条死锁：`last_store_use` 由 `slice()` 刷新，游戏每几秒
            // 只要碰一次这 349 部里的任意 tag，整批就重新变「热」，
            // 实测 `逐出` 计数在 20:41:52 之后 468 次一动不动、
            // `SWF 数据常驻` 卡在 349 部 / 348MB，`[anon rw-p]` 一直 380MB。
            //
            // 改成取**较小值**（任一冷即逐出）。安全性来自一个事实：
            // 真正在播的电影每帧都要读 Place/ShowFrame 标签，`last_store_use`
            // 会跟着时间轴一起刷新，两个值不会分离。所以「时间轴停了」或者
            // 「字节没人读」任一条成立，就说明这部此刻不产出画面。
            let la = movie.last_active_secs();
            let lu = movie.last_store_use_secs();
            let last = match (la, lu) {
                (0, x) => x,
                (x, 0) => x,
                (a, b) => a.min(b),
            };
            if now.saturating_sub(last) < idle_secs {
                continue;
            }
            let freed = movie.evict_data();
            if freed > 0 {
                n += 1;
                bytes += freed;
            }
        }
        (n, bytes)
    }

    /// SXDffle 0.261158：兜底全量逐出。
    ///
    /// 上面那条按 idle 走的路径依赖「时间戳能反映真实使用」，一旦游戏里存在
    /// 定期扫全部 domain 的代码（每次扫都会刷新所有 `last_store_use`），
    /// 判据就永远不成立。这条路径不看时间戳：除根 SWF 外，**所有**解压窗口
    /// 全部丢掉，虚拟地址不变，下次读从压缩字节重放。
    ///
    /// 只在「连续多轮逐出为 0 且 RSS 仍高」时触发，代价是多几次重放。
    /// 真正在播的电影会立刻把刚读过的窗口重新解压回来，所以不会缺帧 ——
    /// `evict()` 只是把物理页丢掉，`slice()` 走 `ensure()` 会自动补。
    pub fn evict_all_windows(&self, exclude: Option<SwfMovie<'gc>>) -> (usize, usize) {
        let mut n = 0usize;
        let mut bytes = 0usize;
        for movie in self.movie_libraries.known_movies() {
            if let Some(ex) = exclude
                && SwfMovie::ptr_eq(&movie, &ex)
            {
                continue;
            }
            if !movie.is_loaded() {
                continue;
            }
            let freed = movie.evict_data();
            if freed > 0 {
                n += 1;
                bytes += freed;
            }
        }
        (n, bytes)
    }

    /// SXDffle 0.261157：库里有多少部是「游戏已经 unload 过」的。
    ///
    /// 这个数字直接回答「还有多少该摘没摘」：如果它是 200 而库总数 284，
    /// 说明判据还是没放开；如果它是 0，说明剩下的库游戏确实还在用。
    pub fn unloaded_movie_count(&self) -> usize {
        self.movie_libraries
            .known_movies()
            .iter()
            .filter(|m| m.is_unloaded())
            .count()
    }

    /// SXDffle：统计还有多少部电影的解压字节仍在内存里。
    pub fn resident_movie_data(&self) -> (usize, usize) {
        let mut n = 0usize;
        let mut bytes = 0usize;
        for movie in self.movie_libraries.known_movies() {
            if !movie.is_data_released() {
                n += 1;
                bytes += movie.resident_len();
            }
        }
        (n, bytes)
    }

    /// SXDffle 0.261174：**撤掉长时间没画的静态图 GPU 纹理**。
    ///
    /// 返回 `(撤下张数, 还剩几张)`。
    ///
    /// 只动 `Character::Bitmap`（SWF 里的静态图）——
    /// 它们的 `compressed` 原始数据还在，下次画的时候会重新解码上传。
    /// 脚本 `new BitmapData()` 的位图不在这里，那些由游戏自己管（CPU 像素是逻辑数据）。
    pub fn release_stale_textures(&self, now: u32, idle: u32) -> (usize, usize) {
        let mut freed = 0usize;
        let mut left = 0usize;
        for lib in self.movie_libraries.0.values() {
            for c in lib.characters.values() {
                if let Character::Bitmap(b) = c {
                    if b.release_texture_if_idle(now, idle) {
                        freed += 1;
                    } else if b.has_texture() {
                        left += 1;
                    }
                }
            }
        }
        (freed, left)
    }

    /// 0.261362：**按预算做 LRU 淘汰**（Flash 渲染器的做法）。
    ///
    /// 361 真机日志：删掉降采样后 GPU 纹理（kgsl）从 298MB 涨到 **2198MB**，
    /// 整机 RSS 4.8GB —— 因为原来的淘汰只看「闲置 ≥5 秒」，
    /// 战报里几千张图每帧都在被画，一张都不满足条件。
    ///
    /// 这里改成按总字节预算：超过预算就按「最后一次绘制时间」从最冷的开始撤，
    /// 撤到预算的 80% 为止（留滞后，避免每秒反复撤/传）。
    /// 安全性不变：`compressed` 还在，下次画到重新解码上传。
    pub fn release_textures_over_budget(&self, budget_bytes: usize) -> (usize, usize) {
        let mut items: Vec<(u32, usize, CharacterId)> = Vec::new();
        let mut total = 0usize;
        for lib in self.movie_libraries.0.values() {
            for (id, c) in lib.characters.iter() {
                if let Character::Bitmap(b) = c {
                    let bytes = b.texture_bytes();
                    if bytes > 0 {
                        total += bytes;
                        items.push((b.last_used_secs(), bytes, *id));
                    }
                }
            }
        }
        if total <= budget_bytes {
            return (0, items.len());
        }
        let target = budget_bytes / 5 * 4;
        items.sort_by_key(|x| x.0);
        let mut freed = 0usize;
        let mut now = total;
        let mut left = items.len();
        for (_t, _bytes, id) in items {
            if now <= target {
                break;
            }
            for lib in self.movie_libraries.0.values() {
                if let Some(Character::Bitmap(b)) = lib.characters.get(&id) {
                    let bytes = b.texture_bytes();
                    if bytes > 0 && b.release_texture() {
                        now = now.saturating_sub(bytes);
                        freed += 1;
                        left = left.saturating_sub(1);
                    }
                    break;
                }
            }
        }
        (freed, left)
    }
    /// 0.261377：**撤下从未被绘制过的静态图纹理**。
    ///
    /// 376 日志：GPU 存活 4,314 张纹理里 **2,981 张从未被画过**（69%）。
    /// 这些是「解码并上传了，但一次都没进画面」的纹理 —— 完全不产生渲染收益，
    /// 却占着显存。原来的淘汰只看「闲置 ≥5 秒」，对它们反而要等。
    ///
    /// 安全性：`compressed` 还在，下次真画到时重新解码上传。
    pub fn release_never_drawn_textures(&self) -> (usize, usize) {
        let mut freed = 0usize;
        let mut left = 0usize;
        for lib in self.movie_libraries.0.values() {
            for c in lib.characters.values() {
                if let Character::Bitmap(b) = c {
                    let Some(handle) = b.peek_texture() else {
                        continue;
                    };
                    if ruffle_render::pool::handle_used(&handle) {
                        left += 1;
                    } else if b.release_texture() {
                        freed += 1;
                    }
                }
            }
        }
        (freed, left)
    }

    /// SXDffle 0.261222：**撤下「整部电影已冷」的静态图纹理**。
    ///
    /// 与 `release_stale_textures` 的区别：那条按「每张图各自的 idle」判，
    /// 而战报里 3,000+ 张图彼此交织，总有几张「几分钟前画过一次」，
    /// 于是整批永远撤不干净（实测仍持有 400~600 张）。
    ///
    /// 这条按「这部电影本身冷不冷」判：时间轴停了 / 字节没人读 → 整部冷，
    /// 名下所有静态图纹理一次撤光。安全性不变：`compressed` 还在，
    /// 下次画到重新解码上传。
    ///
    /// 返回 `(撤下张数, 仍持有张数)`。
    pub fn release_cold_movie_textures(&self, movie_idle: u32) -> (usize, usize) {
        let now = SwfMovieData::now_secs();
        let mut freed = 0usize;
        let mut left = 0usize;
        for movie in self.movie_libraries.known_movies() {
            let Some(lib) = self.movie_libraries.get(movie) else {
                continue;
            };
            let la = movie.last_active_secs();
            let lu = movie.last_store_use_secs();
            let last = match (la, lu) {
                (0, x) => x,
                (x, 0) => x,
                (a, b) => a.min(b),
            };
            let cold = last > 0 && now.saturating_sub(last) >= movie_idle;
            for c in lib.characters.values() {
                if let Character::Bitmap(b) = c {
                    if cold {
                        if b.release_texture() {
                            freed += 1;
                        }
                    } else if b.has_texture() {
                        left += 1;
                    }
                }
            }
        }
        (freed, left)
    }

    /// SXDffle 0.261237：**回收「游戏已 unload」的整条库**。
    ///
    /// 这是本项目第一次真正按 Flash 语义回收：
    /// `Loader.unloadAndStop` 在 Flash 里会销毁该 Loader 的 ApplicationDomain，
    /// 而 Ruffle 过去只打了个 `mark_unloaded()` 标记 —— 实测一局打完
    /// `卸载 1618 次（其中有内容 296 次）` 而 **`Library 回收 0 个`**。
    ///
    /// 与 `sweep_idle_movies` 的区别在判据：
    ///   · 旧的按「idle 多久没动」猜 —— 猜错过（演武场不弹）；
    ///   · 这条按「**游戏自己说过不要了**」——`is_unloaded()` 是 unloadAndStop 留下的。
    ///
    /// 仍然限流（每轮最多 `max_per_round` 部），并且跳过根电影与调用方指定的电影。
    /// 返回 `(回收库数, 释放的解压字节)`。
    pub fn purge_unloaded_movies(&mut self, max_per_round: usize) -> (usize, usize) {
        let mut n = 0usize;
        let mut bytes = 0usize;
        for movie in self.movie_libraries.known_movies() {
            if n >= max_per_round.max(1) {
                break;
            }
            if !movie.is_unloaded() {
                continue;
            }
            // 0.261239：**最近 60 秒还被要过角色的库，不摘**。
            //
            // 238 摘了 300 部，然后出现 5,042 次 `non-registered character` ——
            // 游戏仍在从这些库实例化角色。这条硬条件把它挡回去：
            // 「unload 过」只说明 Loader 释放了，不代表游戏不再引用其中的符号。
            let now = SwfMovieData::now_secs();
            let recently_used = self
                .movie_libraries
                .get(movie)
                .map(|l| l.used_within(now, 60))
                .unwrap_or(false);
            if recently_used {
                continue;
            }
            if self
                .movie_libraries
                .get(movie)
                .map(|l| l.is_released())
                .unwrap_or(false)
            {
                continue;
            }
            bytes += movie.evict_data();
            if let Some(lib) = self.movie_libraries.0.get_mut(&movie) {
                if lib.is_released() {
                    continue;
                }
                lib.release_contents();
            }
            crate::loader_stats::note_library_pruned();
            n += 1;
        }
        (n, bytes)
    }

    /// SXDffle 0.261240：**回收「自 marker 之后一次都没被要过角色」的库**。
    ///
    /// 判据不再是「多久没用」（任意阈值都会误伤），而是**相对一个时间点**：
    /// 战报结束那一刻记下 `marker`，此后 10 秒内只要没被要过角色，就说明
    /// 「这一场结束后它确实没再参与」，可以安全摘掉。
    ///
    /// `max_per_call` 用来把回收摊平（每 200ms 摘一批），避免一次清空造成卡顿。
    /// 返回 `(摘掉的库数, 释放的解压字节)`。
    pub fn purge_untouched_since(&mut self, marker: u32, max_per_call: usize) -> (usize, usize) {
        if marker == 0 || max_per_call == 0 {
            return (0, 0);
        }
        let mut n = 0usize;
        let mut bytes = 0usize;
        for movie in self.movie_libraries.known_movies() {
            if n >= max_per_call {
                break;
            }
            let Some(lib) = self.movie_libraries.get(movie) else {
                continue;
            };
            if lib.is_released() {
                continue;
            }
            // 0.261243：**只摘「从没被实例化过」的库**。
            //
            // 241/242 实测：按 marker 摘（战后没再要过）能拿回 1000MB，
            // 但同一场出现 `角色缺失 144 → 698 次/15s` —— 游戏会在更晚的时候
            // 才去实例化那些「当时没要过」的符号。
            //
            // 换成更硬的判据：**这个库从加载到现在一次都没被实例化过**。
            // 这类是纯定义库（只给 getDefinitionByName 用）或没走到的分支，
            // 占的正是压缩字节（669MB→112MB 的主因），收益大、风险小得多。
            // 被实例化过一次的库，永远保留它的角色表。
            let _ = marker;
            if lib.last_char_use_secs() != 0 {
                continue;
            }
            bytes += movie.evict_data();
            if let Some(lib) = self.movie_libraries.0.get_mut(&movie) {
                if lib.is_released() {
                    continue;
                }
                lib.release_contents();
            }
            crate::loader_stats::note_library_pruned();
            n += 1;
        }
        (n, bytes)
    }

    /// SXDffle 0.261251：**域盘点**（总纲 ④-1，只观测不改行为）。
    ///
    /// 返回按「类定义数」降序的前 `top` 部：`(文件名, 类数, 角色数, 是否已释放)`。
    /// 目的：摸清战报到底在多少个域里挂了多少类 —— 这是 ④-2 域销毁的验收线。
    pub fn domain_stats(&self, top: usize) -> Vec<(String, usize, usize, bool)> {
        let mut v: Vec<(String, usize, usize, bool)> = Vec::new();
        for movie in self.movie_libraries.known_movies() {
            let Some(lib) = self.movie_libraries.get(movie) else {
                continue;
            };
            let classes = lib.avm2_domain.map(|d| d.class_count()).unwrap_or(0);
            let name = movie
                .url()
                .rsplit('/')
                .next()
                .unwrap_or("?")
                .to_string();
            v.push((name, classes, lib.characters.len(), lib.is_released()));
        }
        v.sort_by(|a, b| b.1.cmp(&a.1));
        v.truncate(top);
        v
    }

    /// SXDffle 0.261252：**摘掉已死域**（总纲 ④-2，默认关闭）。
    ///
    /// Flash 的 `Loader.unloadAndStop` 会销毁该 Loader 的 ApplicationDomain；
    /// Ruffle 上游只 `mark_unloaded()`。这条补上「销毁」：
    /// 对「已 unload + 角色表已释放」的电影，把 `avm2_domain` 置 None。
    /// 域一掉，它上面的类定义、静态变量就失去根，下一轮整堆 GC 能收走。
    ///
    /// **必须在有了「懒重建」之后才能打开**：否则游戏回头要那个类会拿到 null。
    /// 返回值 `(摘掉的域数, 这些域原本挂的类定义总数)`。
    pub fn destroy_dead_domains(&mut self, dry_run: bool) -> (usize, usize) {
        let mut n = 0usize;
        let mut classes = 0usize;
        for movie in self.movie_libraries.known_movies() {
            if !movie.is_unloaded() {
                continue;
            }
            let Some(lib) = self.movie_libraries.get(movie) else {
                continue;
            };
            if !lib.is_released() {
                continue;
            }
            let Some(domain) = lib.avm2_domain else {
                continue;
            };
            let c = domain.class_count();
            if c == 0 {
                continue;
            }
            classes += c;
            n += 1;
            if !dry_run
                && let Some(lib) = self.movie_libraries.0.get_mut(&movie)
            {
                lib.avm2_domain = None;
            }
        }
        (n, classes)
    }

    /// SXDffle 0.261177：库内容盘点。
    ///
    /// 返回 `(库数, 角色数, 位图数, 位图压缩字节, 字体数, 声音数, 影片剪辑数, 图形数)`。
    ///
    /// 「SWF解析」那一档（实测 511MB）一直是个黑盒：知道它大，不知道它由什么组成。
    /// 位图压缩字节现在是切片（不再复制），所以这里的数字就是「有多少字节挂在库里」。
    pub fn census(&self) -> (usize, usize, usize, usize, usize, usize, usize, usize) {
        let (mut libs, mut chars, mut bmps, mut bmp_b, mut fonts, mut sounds, mut clips, mut gfx) =
            (0usize, 0usize, 0usize, 0usize, 0usize, 0usize, 0usize, 0usize);
        for lib in self.movie_libraries.0.values() {
            libs += 1;
            for c in lib.characters.values() {
                chars += 1;
                match c {
                    Character::Bitmap(b) => {
                        bmps += 1;
                        bmp_b += b.compressed().data_len();
                    }
                    Character::Font(_) => fonts += 1,
                    Character::Sound(_) => sounds += 1,
                    Character::MovieClip(_) => clips += 1,
                    Character::Graphic(_) => gfx += 1,
                    _ => {}
                }
            }
        }
        (libs, chars, bmps, bmp_b, fonts, sounds, clips, gfx)
    }

    pub fn known_movies(&self) -> Vec<SwfMovie<'gc>> {
        self.movie_libraries.known_movies()
    }

    /// SXDffle：清扫电影已消亡的库表项。
    ///
    /// 「电影被 GC」等价于「没有任何 MovieClip / BitmapData / LoaderInfo 再引用它」，
    /// 此时它的角色表、Shape、BitmapHandle（GPU 纹理）、SWF 字节都可以一起释放。
    /// 页游会加载几百个特效 SWF，unload 之后靠这条路径真正把内存还回来。
    /// 返回 (回收库个数, 回收 SWF 字节)。
    pub fn sweep_dead_movies(&mut self) -> (usize, usize) {
        self.movie_libraries.sweep()
    }

    /// SXDffle：当前常驻的库数与 SWF 字节数（**只统计字节还在的**）。
    pub fn movie_resident_stats(&self) -> (usize, usize) {
        self.resident_movie_data()
    }

    /// Returns the default Font implementations behind the built in names (ie `_sans`)
    pub fn default_font(
        &mut self,
        name: DefaultFont,
        is_bold: bool,
        is_italic: bool,
        ui: &dyn UiBackend,
        renderer: &mut dyn RenderBackend,
        gc_context: &Mutation<'gc>,
    ) -> Vec<Font<'gc>> {
        // Can't use entry api here as we want to use self for `load_device_font`.
        // Cache the value as this will be looked up a lot, and font lookup by name can be expensive if lots of fonts exist.
        if let Some(cache) = self.default_font_cache.get(&(name, is_bold, is_italic)) {
            return cache.clone();
        }

        let mut result = vec![];
        // First try to find any exactly matching fonts.
        for name in self.default_font_names.entry(name).or_default().clone() {
            let query = FontQuery::new(FontType::Device, name, is_bold, is_italic);
            if let Some(font) = self.get_or_load_exact_device_font(&query, ui, renderer, gc_context)
            {
                result.push(font);
                break; // TODO: Return multiple fonts when it's needed.
            }
        }

        // Nothing found, try a compatible font.
        if result.is_empty() {
            for name in self.default_font_names.entry(name).or_default().clone() {
                let query = FontQuery::new(FontType::Device, name, is_bold, is_italic);
                if let Some(font) = self.device_fonts.find(&query) {
                    result.push(font);
                    break; // TODO: Return multiple fonts when it's needed.
                }
            }
        }

        self.default_font_cache
            .insert((name, is_bold, is_italic), result.clone());
        result
    }

    /// Returns the device font exactly matching the requested options.
    fn get_or_load_exact_device_font(
        &mut self,
        query: &FontQuery,
        ui: &dyn UiBackend,
        renderer: &mut dyn RenderBackend,
        gc_context: &Mutation<'gc>,
    ) -> Option<Font<'gc>> {
        // If we have the exact matching font already, use that
        // TODO: We should instead ask each font if it matches a given name. Partial matches are allowed, and fonts may have any amount of names.
        if let Some(font) = self.device_fonts.get(query) {
            return Some(font);
        }

        // We don't have this font already. Did we ask for it before?
        let new_request = self.font_lookup_cache.insert(query.clone());
        if new_request {
            // First time asking for this font, see if our backend can provide anything relevant
            ui.load_device_font(query, &mut |definition| {
                self.register_device_font(gc_context, renderer, definition)
            });

            // Check again. A backend may or may not have provided some new fonts,
            // and they may or may not be relevant to the one we're asking for.
            if let Some(font) = self.device_fonts.get(query) {
                return Some(font);
            }

            let name = &query.name;
            let is_bold = query.is_bold;
            let is_italic = query.is_italic;
            warn!("Unknown device font \"{name}\" (bold: {is_bold}, italic: {is_italic})");
        }

        None
    }

    /// Returns the device font compatible with the requested options.
    pub fn get_or_load_device_font(
        &mut self,
        name: &str,
        is_bold: bool,
        is_italic: bool,
        ui: &dyn UiBackend,
        renderer: &mut dyn RenderBackend,
        gc_context: &Mutation<'gc>,
    ) -> Option<Font<'gc>> {
        let query = FontQuery::new(FontType::Device, name.to_owned(), is_bold, is_italic);

        // Try to find an exactly matching font.
        if let Some(font) = self.get_or_load_exact_device_font(&query, ui, renderer, gc_context) {
            return Some(font);
        }

        // Fallback: Try to find an existing font to re-use instead of giving up.
        self.device_fonts.find(&query)
    }

    fn sort_device_fonts(
        &mut self,
        query: &FontQuery,
        ui: &dyn UiBackend,
        renderer: &mut dyn RenderBackend,
        gc_context: &Mutation<'gc>,
    ) -> Vec<Font<'gc>> {
        // First, ask the backend to sort the fonts for us.
        let fonts = ui.sort_device_fonts(query, &mut |definition| {
            self.register_device_font(gc_context, renderer, definition)
        });

        let fonts: Vec<Font<'gc>> = fonts
            .iter()
            .filter_map(|font_query| self.device_fonts.get(font_query))
            .collect();

        if !fonts.is_empty() {
            return fonts;
        }

        // When the backend failed (or doesn't support sorting fonts), fall back
        // to loading one font only without sorting.
        let font = self.get_or_load_device_font(
            &query.name,
            query.is_bold,
            query.is_italic,
            ui,
            renderer,
            gc_context,
        );
        font.map(|font| vec![font]).unwrap_or_default()
    }

    pub fn get_or_sort_device_fonts(
        &mut self,
        name: &str,
        is_bold: bool,
        is_italic: bool,
        ui: &dyn UiBackend,
        renderer: &mut dyn RenderBackend,
        gc_context: &Mutation<'gc>,
    ) -> Vec<Font<'gc>> {
        // TODO We should be able to return a &Vec here, but (1) the borrow
        //   checker is too strict and doesn't allow if branching, and
        //   (2) there's no way to insert a value and get a reference to
        //   it at the same time.
        let query = FontQuery::new(FontType::Device, name.to_owned(), is_bold, is_italic);
        if let Some(fonts) = self.font_sort_cache.get(&query) {
            return fonts.clone();
        }

        let fonts = self.sort_device_fonts(&query, ui, renderer, gc_context);
        self.font_sort_cache.insert(query, fonts.clone());
        fonts
    }

    pub fn set_default_font(&mut self, font: DefaultFont, names: Vec<String>) {
        self.default_font_names.insert(font, names);
        self.default_font_cache.clear();
    }

    pub fn register_device_font(
        &mut self,
        gc_context: &Mutation<'gc>,
        renderer: &mut dyn RenderBackend,
        definition: FontDefinition<'_>,
    ) {
        match definition {
            FontDefinition::SwfTag(tag, encoding) => {
                let font =
                    Font::from_swf_tag(gc_context, renderer, tag, encoding, FontType::Device);
                let name = font.descriptor().name().to_owned();
                let is_bold = font.descriptor().bold();
                let is_italic = font.descriptor().italic();
                tracing::debug!(
                    "Loaded new device font \"{name}\" (bold: {is_bold}, italic: {is_italic}) from swf tag"
                );
                self.device_fonts.register(font);
            }
            FontDefinition::FontFile {
                name,
                is_bold,
                is_italic,
                data,
                index,
            } => {
                let descriptor = FontDescriptor::from_parts(&name, is_bold, is_italic);
                if let Ok(font) =
                    Font::from_font_file(gc_context, descriptor, data, index, FontType::Device)
                {
                    let name = font.descriptor().name().to_owned();
                    tracing::debug!(
                        "Loaded new device font \"{name}\" (bold: {is_bold}, italic: {is_italic}) from file"
                    );
                    self.device_fonts.register(font);
                } else {
                    warn!("Failed to load device font from file");
                }
            }
            FontDefinition::ExternalRenderer {
                name,
                is_bold,
                is_italic,
                font_renderer,
            } => {
                let descriptor = FontDescriptor::from_parts(&name, is_bold, is_italic);
                let font = Font::from_renderer(gc_context, descriptor, font_renderer);
                tracing::debug!(
                    "Loaded new externally rendered font \"{name}\" (bold: {is_bold}, italic: {is_italic})"
                );
                self.device_fonts.register(font);
            }
        }
        self.default_font_cache.clear();
    }

    /// Find a font by its name and parameters.
    pub fn get_embedded_font_by_name(
        &self,
        name: &str,
        font_type: FontType,
        is_bold: bool,
        is_italic: bool,
        movie: Option<SwfMovie<'gc>>,
    ) -> Option<Font<'gc>> {
        let query = FontQuery::new(font_type, name.to_owned(), is_bold, is_italic);
        if let Some(font) = self.global_fonts.find(&query) {
            return Some(font);
        }
        if let Some(movie) = movie
            && let Some(library) = self.library_for_movie(movie)
        {
            if let Some((_, font)) = library.character_by_export_name(&WString::from_utf8(name)) {
                // Exporting a font seems to override font lookup completely.
                return if let Character::Font(font) = font {
                    Some(font)
                } else {
                    None
                };
            }
            if let Some(font) = library.fonts.find(&query) {
                return Some(font);
            }
        }
        None
    }

    pub fn global_fonts(&self) -> Vec<Font<'gc>> {
        self.global_fonts.all()
    }

    pub fn register_global_font(&mut self, font: Font<'gc>) {
        self.global_fonts.register(font);
    }

    /// Get the AVM2 class registry.
    pub fn avm2_class_registry(&self) -> &Avm2ClassRegistry<'gc> {
        &self.avm2_class_registry
    }

    /// Mutate the AVM2 class registry.
    pub fn avm2_class_registry_mut(&mut self) -> &mut Avm2ClassRegistry<'gc> {
        &mut self.avm2_class_registry
    }

    /// Evicts cached font resources that haven't been used, across all device
    /// fonts. Meant to be called once per rendered frame.
    pub fn sweep_font_caches(&self) {
        for font in self.device_fonts.iter_all() {
            font.sweep_caches();
        }
    }
}

#[derive(Collect, Default)]
#[collect(no_drop)]
struct FontMap<'gc>(FnvHashMap<FontQuery, Font<'gc>>);

impl<'gc> FontMap<'gc> {
    pub fn register(&mut self, font: Font<'gc>) {
        self.register_with_descriptor(font, font.descriptor());
    }

    pub fn register_with_descriptor(&mut self, font: Font<'gc>, descriptor: &FontDescriptor) {
        self.0
            .entry(FontQuery::from_descriptor(font.font_type(), descriptor))
            .or_insert(font);
    }

    pub fn get(&self, font_query: &FontQuery) -> Option<Font<'gc>> {
        self.0.get(font_query).copied()
    }

    pub fn find(&self, font_query: &FontQuery) -> Option<Font<'gc>> {
        // The order here is specific, and tested in `tests/swfs/fonts/embed_matching/fallback_preferences`

        // Exact match
        if let Some(font) = self.get(font_query) {
            return Some(font);
        }

        let is_italic = font_query.is_italic;
        let is_bold = font_query.is_bold;

        let mut fallback_query = font_query.clone();
        if is_italic ^ is_bold {
            // If one is set (but not both), then try upgrading to bold italic...
            fallback_query.is_bold = true;
            fallback_query.is_italic = true;
            if let Some(font) = self.get(&fallback_query) {
                return Some(font);
            }

            // and then downgrading to regular
            fallback_query.is_bold = false;
            fallback_query.is_italic = false;
            if let Some(font) = self.get(&fallback_query) {
                return Some(font);
            }

            // and then finally whichever one we don't have set
            fallback_query.is_bold = !is_bold;
            fallback_query.is_italic = !is_italic;
            if let Some(font) = self.get(&fallback_query) {
                return Some(font);
            }
        } else {
            // We don't have an exact match and we were either looking for regular or bold-italic

            if is_italic && is_bold {
                // Do we have regular? (unless we already looked for it)
                fallback_query.is_bold = false;
                fallback_query.is_italic = false;
                if let Some(font) = self.get(&fallback_query) {
                    return Some(font);
                }
            }

            // Do we have bold?
            fallback_query.is_bold = true;
            fallback_query.is_italic = false;
            if let Some(font) = self.get(&fallback_query) {
                return Some(font);
            }

            // Do we have italic?
            fallback_query.is_bold = false;
            fallback_query.is_italic = true;
            if let Some(font) = self.get(&fallback_query) {
                return Some(font);
            }

            if !is_bold && !is_italic {
                // Do we have bold italic? (unless we already looked for it)
                fallback_query.is_bold = true;
                fallback_query.is_italic = true;
                if let Some(font) = self.get(&fallback_query) {
                    return Some(font);
                }
            }
        }

        None
    }

    pub fn all(&self) -> Vec<Font<'gc>> {
        self.0.values().copied().collect()
    }

    pub fn iter_all(&self) -> impl Iterator<Item = Font<'gc>> {
        self.0.values().copied()
    }
}
