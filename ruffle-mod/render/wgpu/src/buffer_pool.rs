use crate::descriptors::Descriptors;
use crate::globals::Globals;
use fnv::FnvHashMap;
use std::fmt::{Debug, Formatter};
use std::ops::Deref;
use std::sync::{Arc, Mutex, Weak};


/// 0.261411：**让被淘汰的纹理显式 destroy()**。
///
/// 407/409 实测：kgsl 跟随「累计建」而非「存活」—— 建了 2.9GB、删了 2.7GB，
/// 存活只有 193MB，而 kgsl 峰值 1.3~1.6GB。说明只 `drop` 纹理时，Vulkan/Mali
/// 驱动把释放推迟到不确定的时刻（等 poll/查询/设备空闲）。
///
/// `wgpu::Texture::destroy()` 是显式的「我不再用了，尽快收回」，比等 drop 更及时。
/// 这里包一层，凡是池子淘汰/桶被 trim/进程回收时都走 destroy。
pub struct PooledGpuTexture(pub wgpu::Texture, pub wgpu::TextureView);

impl std::fmt::Debug for PooledGpuTexture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("PooledGpuTexture").field(&self.0).finish()
    }
}

impl Drop for PooledGpuTexture {
    fn drop(&mut self) {
        self.0.destroy();
    }
}
type PoolInner<T> = Mutex<Vec<T>>;
type Constructor<Type, Description> = Box<dyn Fn(&Descriptors, &Description) -> Type>;

// SXDffle 0.261179：**离屏纹理池必须能回收**。
//
// 177 的战后数据：`kgsl 730MB`，而位图纹理统计只有 `217MB` —— 差 500MB。
// 差额就在这个池子里：它按 `(尺寸, 用途, 格式, 采样数)` 分桶，每个桶最多留 4 份，
// 而**桶本身永远不会被删除**。页游每个面板/滤镜/画布都是不同尺寸，
// 一张 7774×1215 的 4x MSAA 渲染目标就是 ~150MB，留一份就够呛。
//
// 现在给每个桶记一个「最后一次使用」的序号，闲置超过阈值的整桶丢掉。
// 桶里的 `PoolEntry` 持的是 `Weak`，丢掉桶之后借出的那份会自然析构。
#[derive(Debug)]
pub struct TexturePool {
    pools: FnvHashMap<
        TextureKey,
        (u64, BufferPool<PooledGpuTexture, AlwaysCompatible>),
    >,
    globals_cache: FnvHashMap<GlobalsKey, Arc<Globals>>,
    tick: u64,
    /// 累计因为闲置而撤掉的纹理估算字节（日志用）。
    trimmed_bytes: u64,
    trimmed_pools: u64,
}

impl Default for TexturePool {
    fn default() -> Self {
        Self {
            pools: Default::default(),
            globals_cache: Default::default(),
            tick: 0,
            trimmed_bytes: 0,
            trimmed_pools: 0,
        }
    }
}

impl TexturePool {
    pub fn new() -> Self {
        Default::default()
    }

    pub fn get_texture(
        &mut self,
        descriptors: &Descriptors,
        size: wgpu::Extent3d,
        usage: wgpu::TextureUsages,
        format: wgpu::TextureFormat,
        sample_count: u32,
    ) -> PoolEntry<PooledGpuTexture, AlwaysCompatible> {
        let key = TextureKey {
            size,
            usage,
            format,
            sample_count,
        };
        self.tick = self.tick.wrapping_add(1);
        let now = self.tick;
        let pool = self.pools.entry(key).or_insert_with(|| {
            let label = if cfg!(feature = "render_debug_labels") {
                use std::sync::atomic::{AtomicU32, Ordering};
                static ID_COUNT: AtomicU32 = AtomicU32::new(0);
                let id = ID_COUNT.fetch_add(1, Ordering::Relaxed);
                create_debug_label!("Pooled texture {}", id)
            } else {
                None
            };
            let pool = BufferPool::new(Box::new(move |descriptors, _description| {
                crate::note_pool_texture_alloc(
                    (size.width as usize)
                        * (size.height as usize)
                        * 4
                        * (sample_count.max(1) as usize),
                );
                crate::note_offscreen_size_pub(size.width, size.height, sample_count);
                let texture = descriptors.device.create_texture(&wgpu::TextureDescriptor {
                    label: label.as_deref(),
                    size,
                    mip_level_count: 1,
                    sample_count,
                    dimension: wgpu::TextureDimension::D2,
                    format,
                    view_formats: &[format],
                    usage,
                });
                let view = texture.create_view(&Default::default());
                PooledGpuTexture(texture, view)
            }));
            (0u64, pool)
        });
        let (last, inner) = pool;
        *last = now;
        inner.take(descriptors, AlwaysCompatible)
    }

    /// SXDffle 0.261179：清掉闲置超过 `max_idle` 次取用的纹理桶。
    ///
    /// 返回 `(撤掉的桶数, 估算释放字节)`。估算按 RGBA8 × 采样数算，
    /// 只用于日志；真实数字看 `/dev/kgsl-3d0`。
    pub fn trim(&mut self, max_idle: u64) -> (u64, u64) {
        let now = self.tick;
        let mut bytes = 0u64;
        let mut n = 0u64;
        self.pools.retain(|k, (last, _)| {
            if now.saturating_sub(*last) > max_idle {
                bytes += pool_bucket_bytes(&k.size, k.sample_count);
                n += 1;
                false
            } else {
                true
            }
        });
        // 0.261406：**按字节上限再砍一轮**（LRU 优先）。
        //
        // 战斗峰值：离屏池里同时留着 1600x900×12 张（164MB）+ 1250x650×12 张（111MB）
        // + 一堆小尺寸，而 kgsl 峰值 2,018MB、账本只有 376MB —— 池子本身就是大头之一。
        // 闲置超时（trim(240)）对「每帧都在用但只需要 1~2 张」的全屏尺寸完全无效，
        // 所以这里再加一条与场景无关的硬上限：总估算字节超过 CAP 就按 LRU 撤桶。
        const CAP_BYTES: u64 = 96 * 1024 * 1024;
        let mut total: u64 = self
            .pools
            .iter()
            .map(|(k, _)| pool_bucket_bytes(&k.size, k.sample_count))
            .sum();
        if total > CAP_BYTES {
            let mut order: Vec<(u64, TextureKey)> = self
                .pools
                .iter()
                .map(|(k, (last, _))| (*last, *k))
                .collect();
            order.sort_by_key(|(last, _)| *last);
            for (_, key) in order {
                if total <= CAP_BYTES {
                    break;
                }
                if let Some((_last, _pool)) = self.pools.remove(&key) {
                    let b = pool_bucket_bytes(&key.size, key.sample_count);
                    total = total.saturating_sub(b);
                    bytes += b;
                    n += 1;
                }
            }
        }
        self.trimmed_bytes += bytes;
        self.trimmed_pools += n;
        crate::note_pool_trim(self.pools.len(), self.estimated_bytes(), n, bytes);
        (n, bytes)
    }

    /// 当前池子估算占用字节（按 RGBA8 × 采样数）。
    pub fn estimated_bytes(&self) -> u64 {
        self.pools
            .iter()
            .map(|(k, _)| pool_bucket_bytes(&k.size, k.sample_count))
            .sum()
    }

    /// 当前桶数与累计撤掉的估算字节。
    pub fn trim_stats(&self) -> (usize, u64, u64) {
        (self.pools.len(), self.trimmed_pools, self.trimmed_bytes)
    }

    pub fn get_globals(
        &mut self,
        descriptors: &Descriptors,
        viewport_width: u32,
        viewport_height: u32,
    ) -> Arc<Globals> {
        self.globals_cache
            .entry(GlobalsKey {
                viewport_width,
                viewport_height,
            })
            .or_insert_with(|| {
                Arc::new(Globals::new(
                    &descriptors.device,
                    &descriptors.bind_layouts.globals,
                    viewport_width,
                    viewport_height,
                ))
            })
            .clone()
    }
}

#[derive(Copy, Clone, Debug, Hash, Eq, PartialEq)]
struct TextureKey {
    size: wgpu::Extent3d,
    usage: wgpu::TextureUsages,
    format: wgpu::TextureFormat,
    sample_count: u32,
}

#[derive(Copy, Clone, Debug, Hash, Eq, PartialEq)]
struct GlobalsKey {
    viewport_width: u32,
    viewport_height: u32,
}

pub trait BufferDescription: Clone + Debug {
    type Cost: Ord;

    /// If the potential buffer represented by this description (`self`)
    /// fits another existing buffer and its description (`other`),
    /// return the cost to use that buffer instead of making a new one.
    ///
    /// Cost is an arbitrary unit, but lower is better.
    /// None means that the other buffer cannot be used in place of this one.
    fn cost_to_use(&self, other: &Self) -> Option<Self::Cost>;
}

#[derive(Clone, Debug)]
pub struct AlwaysCompatible;

impl BufferDescription for AlwaysCompatible {
    type Cost = ();

    fn cost_to_use(&self, _other: &Self) -> Option<()> {
        Some(())
    }
}

pub struct BufferPool<Type, Description: BufferDescription> {
    available: Arc<PoolInner<(Type, Description)>>,
    constructor: Constructor<Type, Description>,
}

impl<Type, Description: BufferDescription> Debug for BufferPool<Type, Description> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BufferPool").finish()
    }
}

impl<Type, Description: BufferDescription> BufferPool<Type, Description> {
    pub fn new(constructor: Constructor<Type, Description>) -> Self {
        Self {
            available: Arc::new(Mutex::new(vec![])),
            constructor,
        }
    }

    pub fn take(
        &self,
        descriptors: &Descriptors,
        description: Description,
    ) -> PoolEntry<Type, Description> {
        let mut guard = self
            .available
            .lock()
            .expect("Should not be able to lock recursively");
        let mut best: Option<(Description::Cost, usize)> = None;
        for i in 0..guard.len() {
            if let Some(cost) = description.cost_to_use(&guard[i].1) {
                if let Some(best) = &mut best {
                    if best.0 > cost {
                        *best = (cost, i);
                    }
                } else if best.is_none() {
                    best = Some((cost, i));
                }
            }
        }

        let (item, used_description) = if let Some((_, best)) = best {
            guard.swap_remove(best)
        } else {
            let item = (self.constructor)(descriptors, &description);
            (item, description)
        };
        PoolEntry {
            item: Some(item),
            description: used_description,
            pool: Arc::downgrade(&self.available),
        }
    }
}

pub struct PoolEntry<Type, Description: BufferDescription> {
    item: Option<Type>,
    description: Description,
    pool: Weak<PoolInner<(Type, Description)>>,
}

impl<Type, Description: BufferDescription> Debug for PoolEntry<Type, Description>
where
    Type: Debug,
{
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("PoolEntry").field(&self.item).finish()
    }
}

impl<Type, Description: BufferDescription> Drop for PoolEntry<Type, Description> {
    fn drop(&mut self) {
        if let Some(item) = self.item.take()
            && let Some(pool) = self.pool.upgrade()
        {
            let mut guard = pool.lock().expect("Should not be able to lock recursively");
            // SXDffle：池子上限。
            //
            // 原来只 push 不 trim：页游每个面板/特效都是不同尺寸的离屏目标，
            // 每个 key 都留一份，kgsl 里能白躺 200MB 以上（实测 1380MB 映射 vs
            // 1159MB 纹理统计）。留 4 份足够复用，多出来的直接丢给驱动回收。
            const MAX_POOLED: usize = 4;
            if guard.len() < MAX_POOLED {
                guard.push((item, self.description.clone()));
            }
        }
    }
}

impl<Type, Description: BufferDescription> Deref for PoolEntry<Type, Description> {
    type Target = Type;

    fn deref(&self) -> &Self::Target {
        self.item.as_ref().expect("Item should exist until dropped")
    }
}

/// 估算一个离屏纹理池桶的字节数（RGBA8 × 采样数）。
fn pool_bucket_bytes(size: &wgpu::Extent3d, sample_count: u32) -> u64 {
    (size.width as u64) * (size.height as u64) * 4 * (sample_count.max(1) as u64)
}