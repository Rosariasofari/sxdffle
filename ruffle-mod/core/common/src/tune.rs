//! SXDffle 0.261160：可运行时调节的底层旋钮。
//!
//! ## 为什么要有这个
//!
//! 内存回收这条链上现在有近三十个阈值 —— 摘库 idle 的四档、逐出触发水位、
//! 兜底失效轮数、mimalloc 强制归还水位、GC 债务、保留头部长度……
//! 它们全是硬编码常量，每调一次都要重新编译、打包、装机、打一场战报。
//! 一轮实验二十分钟，而内存问题恰好是「多因子」的：改一个数，另外三个的
//! 合理值也跟着变。
//!
//! 这里把全部旋钮收进一张表，值存在原子变量里，改完**下一轮采样就生效**，
//! 不用重启。配合菜单里的「底层调试」窗口，就能在现场做多因子扫描。
//!
//! ## 设计约束
//!
//! - **只放 i32**：这些参数都是秒 / MB / 次数 / 百分比，不需要浮点。
//! - **表在 `ruffle-common`**：`swf_store` 也要读 `KEEP_HEAD`，
//!   而它是引擎侧 crate，不能反过来依赖宿主。
//! - **读要便宜**：`get()` 是线性查表（28 项），调用点在 15 秒级 /
//!   每部电影一次的量级上，一次比较循环完全够用。

use std::sync::OnceLock;
use std::sync::atomic::{AtomicI32, Ordering};

/// 一个旋钮的静态描述。
pub struct TuneDef {
    /// 稳定标识（JNI / 日志里用，改动会破坏已保存的配置）。
    pub id: &'static str,
    /// 分组（调试窗口里用来分节）。
    pub group: &'static str,
    /// 显示名。
    pub label: &'static str,
    /// 单位后缀（"s" / "MB" / "次" / ""）。
    pub unit: &'static str,
    pub min: i32,
    pub max: i32,
    /// SeekBar 的最小步进。
    pub step: i32,
    pub default: i32,
    /// 点击名字时弹出的详细说明。**不能含 `\t` 和 `\n`**。
    pub desc: &'static str,
}

const G_SWEEP: &str = "摘库";
const G_EVICT: &str = "逐出";
const G_GC: &str = "GC / 分配器";
const G_LIMIT: &str = "执行预算";
const G_PERF: &str = "性能";
const G_IO: &str = "窗口 / 采样";

/// 全部旋钮。顺序即调试窗口里的显示顺序。
pub static DEFS: &[TuneDef] = &[
    // ------------------------------------------------------------------ 摘库
    TuneDef {
        id: "perf.orphan.leaf",
        group: G_PERF,
        label: "跳过空叶子孤儿",
        unit: "",
        min: 0,
        max: 1,
        step: 1,
        default: 1,
        desc: "0.261244：**默认打开**。实测主城 2,025 个孤儿里 1,297 个是空叶子，跳过它们省 enter 段 3~5ms/帧，语义等价。\n\n对「不播放 + 没有父节点 + 没有子对象」的孤儿 MovieClip 直接跳过 enter_frame。\n\n背景：实测主城有 1608 个孤儿，只有 6 个在 playing，但孤儿遍历占 enter 段 5ms（占总工作 12%）。这些空叶子进去以后什么都不做（不跑时间轴、没有子对象可遍历、没有 tag 可执行），只是白走一趟。\n\n默认 0 = 关（行为与原来完全一致）。\n打开后若出现「某些静态 UI 不刷新/不消失」，说明有依赖 enter_frame 副作用的 clip 被误跳过，改回 0 即可。",
    },
    TuneDef {
        id: "render.min.interval",
        group: G_PERF,
        label: "渲染最小间隔",
        unit: "ms",
        min: 0,
        max: 100,
        step: 1,
        default: 0,
        desc: "两次 render 之间至少隔多少毫秒。0 = 没有闸门，每个逻辑帧都渲染。\n\n原来硬编码 33ms，依据是「每渲染一帧多占 0.2~0.3MB」。0.261195 的日志否证了这条：连续 2,175 帧 / 136 秒，RSS 2900 -> 2896MB（净 -4MB）。而闸门的代价是可测的：逻辑在 24fps 准点跑（run_frame 1.4 次/帧 x 16.3fps = 22.8），渲染却只有 16.3fps —— 每 1.4 个逻辑帧才拿到一次渲染机会，剩下的时间在 sleep 里。\n\n默认 0。若发现「手指一直动时帧率反而掉」，说明输入事件在触发额外渲染，调成 16（上限 60fps）即可。调回 33 = 旧行为，用来做 A/B 对照。",
    },
    TuneDef {
        id: "sweep.quiet",
        group: G_SWEEP,
        label: "全场静止判定",
        unit: "s",
        min: 1,
        max: 120,
        step: 1,
        default: 20,
        desc: "多久没有任何 MovieClip 推进时间轴，就算「全场静止」。\n\n命中后摘库 idle 会切到最快那档（静止时的摘库 idle），用来在退回宗门/切场景时快速回收。\n\n调小：回宗门后更早开始回收，但战报里卡顿一下也可能被误判成静止。\n调大：更保守，回收要等更久。",
    },
    // ------------------------------------------------------------------ 域销毁
    TuneDef {
        id: "gc.domain.destroy",
        group: G_PERF,
        label: "销毁已 unload 的域",
        unit: "",
        min: 0,
        max: 1,
        step: 1,
        default: 0,
        desc: "0.261252：总纲 ④-2。对「游戏已 unload 且角色表已释放」的电影，把它的\nApplicationDomain 从库里摘掉 —— 域里的类定义、静态变量随之失去根，\n下一轮整堆 GC 就能收走。\n\n这是 Flash `Loader.unloadAndStop` 的原生语义，Ruffle 上游一直只打标记不销毁。\n\n默认 0 = 关：在没有「懒重建」兜底之前，摘域后若游戏回头要那个类会拿到 null。\n先用 251 的「域盘点 TOP5」量清楚每个域挂了多少类，再决定是否打开。",
    },
    TuneDef {
        id: "sweep.tier.4200",
        group: G_SWEEP,
        label: "摘库档位 1 阈值",
        unit: "MB",
        min: 2000,
        max: 6000,
        step: 50,
        default: 3400,
        desc: "RSS 超过这个值，摘库用最激进的那档 idle（第 1 档）。\n\n三档阈值从高到低判断：≥档位1 → idle1，≥档位2 → idle2，≥档位3 → idle3，否则用低内存那档。\n\n手机上 4.6GB 已经离 LMK 很近了，所以最高档配最短 idle。",
    },
    TuneDef {
        id: "sweep.idle.4200",
        group: G_SWEEP,
        label: "摘库 idle 1（最高压）",
        unit: "s",
        min: 0,
        max: 300,
        step: 1,
        default: 15,
        desc: "RSS ≥ 档位1 时，一部电影多久没推进时间轴就可以摘库。\n\n摘库 = 清空角色表 / 字体 / 纹理引用，**不可逆**：游戏后面再要这些角色就得重新加载 SWF。\n\n调 0 = 立刻摘（极其危险，正在播的也会被摘）。\n建议下限 10 秒：低于这个值容易摘到「刚暂停一下」的动画，随后 `PlaceObject: expected Graphic` 刷屏。",
    },
    TuneDef {
        id: "sweep.tier.3500",
        group: G_SWEEP,
        label: "摘库档位 2 阈值",
        unit: "MB",
        min: 1500,
        max: 6000,
        step: 50,
        default: 2900,
        desc: "第二档的 RSS 门槛。超过它、又没到档位 1 时，用「摘库 idle 2」。",
    },
    TuneDef {
        id: "sweep.idle.3500",
        group: G_SWEEP,
        label: "摘库 idle 2",
        unit: "s",
        min: 0,
        max: 300,
        step: 1,
        default: 30,
        desc: "RSS 在 [档位2, 档位1) 区间时使用的摘库冷却。\n\n0.261160 的崩溃就是这一档出事：当时判据用的是「最后一次渲染」而不是「最后一次推进时间轴」，把 visible=false 但仍在跑 Place 的 clip 判成了「不看了」。",
    },
    TuneDef {
        id: "sweep.tier.3000",
        group: G_SWEEP,
        label: "摘库档位 3 阈值",
        unit: "MB",
        min: 1000,
        max: 6000,
        step: 50,
        default: 2300,
        desc: "第三档的 RSS 门槛。\n\n0.261158 之前没有这一档，3423MB 落在「3500 以下」直接走了 180 秒那档，结果一部都摘不掉 —— 这是「压不下 3G」的直接原因之一。",
    },
    TuneDef {
        id: "sweep.idle.3000",
        group: G_SWEEP,
        label: "摘库 idle 3",
        unit: "s",
        min: 0,
        max: 300,
        step: 1,
        default: 30,
        desc: "RSS 在 [档位3, 档位2) 区间时使用的摘库冷却。\n\n这一段是「常态高水位」最常落的地方。把它调到 20~30 秒能明显加快回落，代价是游戏切回旧场景时要重新加载。",
    },
    TuneDef {
        id: "sweep.idle.quiet",
        group: G_SWEEP,
        label: "摘库 idle（静止时）",
        unit: "s",
        min: 0,
        max: 300,
        step: 1,
        default: 20,
        desc: "全场静止（见「全场静止判定」）时使用的摘库冷却。\n\n这一档优先级最高，不看 RSS —— 没有动画在播，摘了几乎不会影响画面。",
    },
    TuneDef {
        id: "sweep.idle.base",
        group: G_SWEEP,
        label: "摘库 idle（低内存）",
        unit: "s",
        min: 0,
        max: 900,
        step: 5,
        default: 180,
        desc: "RSS 低于档位 3 时使用的摘库冷却，也是最保守的一档。\n\n内存已经不高时没必要激进回收，留着库能让场景切换更快。",
    },
    TuneDef {
        id: "sweep.per.round",
        group: G_SWEEP,
        label: "每轮最多摘库",
        unit: "部",
        min: 1,
        max: 500,
        step: 1,
        default: 80,
        desc: "单轮（约 15 秒）最多摘多少部，防止一次摘空。\n\n摘库后会立刻跑一次完整 GC，而 190 万对象的 mark/sweep 要卡 1 秒 —— 所以这个数也是「一次卡多久」的上限。\n\n80 部 ≈ 349 部库分 5 轮、75 秒内摘完。调到 500 会一次性全摘，卡顿和崩溃风险都大幅上升。",
    },
    TuneDef {
        id: "sweep.unload.cool",
        group: G_SWEEP,
        label: "unload 后冷却",
        unit: "s",
        min: 0,
        max: 300,
        step: 1,
        default: 10,
        desc: "游戏明确调过 Loader.unload() 之后，还要等多久才摘库。\n\n这是最强的「不要了」信号 —— 游戏自己说的。所以这条路径不看 RSS、也不看时间轴，只要冷却到了、时间轴也停了就摘。\n\n0 = 立刻摘（游戏可能马上又 load 回来，会抖动）。",
    },
    // ------------------------------------------------------------------ 逐出
    TuneDef {
        id: "evict.floor",
        group: G_EVICT,
        label: "逐出触发水位",
        unit: "MB",
        min: 1500,
        max: 6000,
        step: 50,
        default: 2000,
        desc: "RSS 低于这个值就完全不逐出。\n\n逐出只丢「解压后的窗口页」，库表、角色、纹理全留着，下次读 tag 会从压缩字节重放（实测每次约 1ms）。所以这条线可以压得很低，代价是重放变多。\n\n调到 2000 以下：几乎全程都在逐出，重放次数会暴涨。",
    },
    TuneDef {
        id: "evict.tier.4000",
        group: G_EVICT,
        label: "逐出档位 1 阈值",
        unit: "MB",
        min: 2000,
        max: 6000,
        step: 50,
        default: 3000,
        desc: "RSS 超过它就切到「逐出 idle 1」（默认 1 秒）。\n\n逐出的三档和摘库的三档是**独立**的：逐出便宜（可重放），所以阈值更低、idle 更短。",
    },
    TuneDef {
        id: "evict.idle.4000",
        group: G_EVICT,
        label: "逐出 idle 1",
        unit: "s",
        min: 0,
        max: 60,
        step: 1,
        default: 1,
        desc: "最高压档的逐出冷却。0 = 每轮都逐（15 秒一次）。\n\n1 秒意味着「上一轮之后没读过字节」就丢。真正在播的电影每帧都读 Place/ShowFrame，不会被误伤。",
    },
    TuneDef {
        id: "evict.tier.3600",
        group: G_EVICT,
        label: "逐出档位 2 阈值",
        unit: "MB",
        min: 1500,
        max: 6000,
        step: 50,
        default: 2600,
        desc: "第二档逐出的 RSS 门槛。",
    },
    TuneDef {
        id: "evict.idle.3600",
        group: G_EVICT,
        label: "逐出 idle 2",
        unit: "s",
        min: 0,
        max: 60,
        step: 1,
        default: 3,
        desc: "RSS 在 [档位2, 档位1) 区间时的逐出冷却。",
    },
    TuneDef {
        id: "evict.idle.low",
        group: G_EVICT,
        label: "逐出 idle 3（低内存）",
        unit: "s",
        min: 0,
        max: 120,
        step: 1,
        default: 6,
        desc: "RSS 在 [逐出触发水位, 档位2) 区间时的逐出冷却。\n\n这是最常生效的一档，调小会立刻增加重放次数。",
    },
    TuneDef {
        id: "evict.idle.preload",
        group: G_EVICT,
        label: "preload 中的逐出 idle",
        unit: "s",
        min: 0,
        max: 60,
        step: 1,
        default: 3,
        desc: "正在 preload 时，最高压档改用这个值而不是 1 秒。\n\npreload 是分帧跑的（chunk_limit），帧边界上可能几百毫秒不读字节。1 秒会把「刚解压到一半」的窗口逐掉，下一帧重放 → 加载变慢。\n\n0.261075 的「卡 96%」就是这类过度逐出造成的。",
    },
    TuneDef {
        id: "evict.stall",
        group: G_EVICT,
        label: "兜底全逐出触发轮数",
        unit: "轮",
        min: 1,
        max: 40,
        step: 1,
        default: 4,
        desc: "连续多少轮「一个字节都没逐出去」，就认为 idle 判据失效，强制执行一次全量逐出（除根 SWF 外全部丢窗口）。\n\n这是最后一道闸：0.261158 就是靠它在 20:41 之后把卡住的 380MB 窗口拿回来的。\n\n1 = 每轮都兜底（等于忽略 idle 判据）。10 = 很保守。",
    },
    TuneDef {
        id: "evict.fallback.rss",
        group: G_EVICT,
        label: "兜底全逐出水位",
        unit: "MB",
        min: 1500,
        max: 6000,
        step: 50,
        default: 2400,
        desc: "只有 RSS 高于这个值才允许触发兜底全逐出。\n\n低于它说明内存已经不紧张，没必要为了逐出而逐出。",
    },
    TuneDef {
        id: "evict.big.mb",
        group: G_EVICT,
        label: "大额逐出判定",
        unit: "MB",
        min: 1,
        max: 2000,
        step: 10,
        default: 100,
        desc: "单轮逐出超过这个量，就顺手跑一次完整 GC + mimalloc 归还。\n\n刚丢掉 100MB 以上窗口，说明有一大批电影冷下来了，它们的 MovieClip 很可能也快死了 —— 这时候 GC 收益最大。\n\n调小：GC 更频繁，卡顿增加。调大：省 CPU，但内存回落慢。",
    },
    TuneDef {
        id: "evict.orphan.rss",
        group: G_EVICT,
        label: "孤儿窗口清扫水位",
        unit: "MB",
        min: 1000,
        max: 6000,
        step: 50,
        default: 2400,
        desc: "超过这个 RSS 才去清扫「孤儿窗口」。\n\n孤儿 = 已经从库表摘掉、但 MovieClip 还挂在显示列表上的那批 SwfStore。`evict_resident_data` 遍历的是库表，够不着它们，只能靠全局注册表扫。",
    },
    // ------------------------------------------------------------------ GC
    TuneDef {
        id: "gc.debt.full",
        group: G_GC,
        label: "完整 GC 债务",
        unit: "",
        min: 100_000,
        max: 50_000_000,
        step: 100_000,
        default: 10_000_000,
        desc: "摘库后那次「完整 mark/sweep」要一次性注入多少分配债务。\n\ngc-arena 是增量 GC：`collect_debt()` 按债务推进，债务为 0 就停。注入一个大数等于「这一轮必须跑完」。\n\n1000 万 ≈ 190 万对象跑一整轮（约 1 秒）。调大没有意义（一轮就跑完了），调小会导致收不干净。",
    },
    TuneDef {
        id: "gc.debt.slice",
        group: G_GC,
        label: "分次 GC 债务",
        unit: "",
        min: 100_000,
        max: 20_000_000,
        step: 100_000,
        default: 2_500_000,
        desc: "每轮（15 秒）做的那一小口 GC 用的债务，默认是完整 GC 的 1/4。\n\n实测每轮能减 3~8 万个白色对象，四次凑一轮。卡顿从 1 秒摊到 250ms。\n\n调到 0 附近：几乎不回收，对象数只涨不跌。",
    },
    TuneDef {
        id: "mi.collect.rss",
        group: G_GC,
        label: "mimalloc 归还水位",
        unit: "MB",
        min: 1500,
        max: 6000,
        step: 50,
        default: 2000,
        desc: "RSS 超过它才调 `mi_collect(true)`（锁住所有线程堆、遍历一遍、把完全空闲的页还给内核）。\n\n会阻塞渲染线程几十到几百毫秒，所以不能每轮都跑。\n\n0.261158 之前是 3600 —— 而稳态正好卡在 3322，等于**一次都没跑过**。",
    },
    TuneDef {
        id: "render.policy",
        group: G_PERF,
        label: "渲染策略",
        unit: "0/1",
        min: 0,
        max: 1,
        step: 1,
        default: 0,
        desc: "0 = 按 needs_render 渲染（当前行为：主城 59fps，其中约 60% 是重复帧）。\n\n1 = **只在新逻辑帧渲染**：每个逻辑帧渲一次（主城 24fps、战报 ~17fps）。\n\n为什么 0 会跑到 59fps：Ruffle 在派发 timer / 鼠标 / 键盘事件时都会置 needs_render，而神仙道挂了 ~100Hz 的定时器，于是「逻辑 24fps」被渲染成 59fps，多出来的 35 帧内容完全一样。\n\n策略 1 把渲染侧 CPU 砍到约 40%，代价是鼠标悬停这类「非逻辑帧触发」的重绘最多延后 100ms（有心跳兜底）。\n\n不确定就先留在 0，用真机对比手感再切。",
    },
    TuneDef {
        id: "cleanup.now",
        group: G_GC,
        label: "立即清理一次",
        unit: "",
        min: 0,
        max: 1,
        step: 1,
        default: 0,
        desc: "置 1 后，下一轮采样（≤15 秒）会依次执行四步并逐步打 RSS：丢全部解压窗口 → 摘空闲 10 秒以上的库 → 全量 GC → mimalloc purge，跑完自动归 0。\n\n用途：战报结束后回答「这 1.1GB 里有多少是真能回收的」。每一步前面都打了 RSS，谁有效一眼能看出来。\n\n注意：摘库会让游戏后面再要角色时重新加载（可能卡一下），只在手动排查时用。",
    },
    TuneDef {
        id: "gc.force.rss",
        group: G_GC,
        label: "自动完整 GC 水位",
        unit: "MB",
        min: 0,
        max: 6000,
        step: 100,
        default: 2300,
        desc: "RSS 超过它、且当前是**轻场景**（每帧工作 < 25ms，即主城 59fps 那种）时，自动跑一次「分次完整 GC」（约 1/4 的量）。收得动就 20 秒后再来一轮，直到 RSS 落到水位以下；某一轮回收不到 0.5% 就退避 5 分钟。\n\n为什么需要它：战报的 BitmapData 在回主城后已经不可达，但普通 collect_debt 的债务额度到不了那个深度，GPU 纹理就一直挂在 kgsl 里 —— 实测回主城后 RSS 停在 2,725MB 四分半不动（kgsl 736MB，战前 89MB），而手动跑 force_full_gc 能让 kgsl 掉到 420MB。\n\n0 = 关闭（回到 0.261199 的行为）。",
    },
    TuneDef {
        id: "mi.cooldown",
        group: G_GC,
        label: "归还冷却基数",
        unit: "s",
        min: 1,
        max: 120,
        step: 1,
        default: 8,
        desc: "`mi_collect` 的退避基数：连续空转 n 次后，间隔 = 基数 << min(n, 2)，即 8→16→32 秒封顶。\n\n「空转」= 削下来不到 64MB。真的削得动就会重置回 0，不会退避。\n\n调大：空转时更省 CPU。调小：更积极，但可能反复做无用功。",
    },
    // ------------------------------------------------------------------ 执行预算
    TuneDef {
        id: "avm2.ops.tick",
        group: G_LIMIT,
        label: "AVM2 每帧操作数",
        unit: "",
        min: 200,
        max: 200_000,
        step: 200,
        default: 2_000,
        desc: "每帧允许 AVM2 执行多少条指令后才检查一次时间预算。\n\n这是「一帧跑多久脚本」的上限之一。调大：脚本跑得更久、帧率可能下降，但复杂逻辑不容易被截断。调小：帧时间更稳，但重脚本可能分多帧才跑完。\n\n默认 2000 + 16ms 是 Ruffle 上游值。",
    },
    TuneDef {
        id: "avm2.ms.tick",
        group: G_LIMIT,
        label: "AVM2 执行时间上限",
        unit: "ms",
        min: 1,
        max: 5000,
        step: 1,
        default: 1000,
        desc: "一个脚本连续执行超过这个时间，就会被引擎强制终止（报 `A script in this movie has taken too long to execute and has been terminated.`）。\n\n**0.261173 起默认从 16ms 改成 1000ms。** 16ms 是桌面 60fps 的帧预算，放到手机上等于「只要这一帧已经超过 16ms，下一个检查点就把正在跑的脚本杀掉」。神仙道脚本轻，很少踩到；4399 那些重脚本游戏（造梦西游、爆枪英雄）一进去就被杀，直接卡在加载。\n\n调小：能更快掐死死循环，但会误杀正常的大循环。调大：兼容性最好，代价是真死循环要多等一会儿。",
    },
    TuneDef {
        id: "preload.ops",
        group: G_LIMIT,
        label: "preload 每块操作数",
        unit: "",
        min: 500,
        max: 500_000,
        step: 500,
        default: 10_000,
        desc: "preload（分帧解析 SWF tag）每跑多少条操作检查一次时间。\n\n调大：单帧解析更多 tag，加载更快但更容易卡帧。调小：加载更平滑但耗时更长。\n\n这个是「进战报卡 96%」那类问题的直接旋钮。",
    },
    TuneDef {
        id: "preload.ms",
        group: G_LIMIT,
        label: "preload 每块时间",
        unit: "ms",
        min: 1,
        max: 100,
        step: 1,
        default: 1,
        desc: "preload 每块最多花多少毫秒。\n\n1ms 意味着「每帧只解析一点点」，加载慢但几乎不卡。调到 8~16ms 会明显加快加载，代价是加载期间掉帧。",
    },
    // ------------------------------------------------------------------ 窗口 / 采样
    TuneDef {
        id: "log.mem.secs",
        group: G_IO,
        label: "内存采样间隔",
        unit: "s",
        min: 1,
        max: 60,
        step: 1,
        default: 2,
        desc: "轻量内存采样（只读 RSS + GC 堆，不解析 smaps）的间隔。\n\n这是最便宜的一条探针，调小到 1 秒也不会明显影响帧率。\n\n注意它和「内存日志间隔」不是一回事：那个是完整诊断，这个是粗采样。",
    },
    TuneDef {
        id: "log.mem.delta",
        group: G_IO,
        label: "内存采样触发变化",
        unit: "MB",
        min: 1,
        max: 500,
        step: 1,
        default: 30,
        desc: "RSS 相比上次采样变化超过这个值才打日志。\n\n调小：能看到更细的台阶，但日志量暴涨。调大：只记录大跳变。\n\n战报加载期 RSS 每秒涨几十 MB，30 够用；稳态下几乎不会触发。",
    },
    TuneDef {
        id: "log.slow.ms",
        group: G_IO,
        label: "慢帧看门狗阈值",
        unit: "ms",
        min: 50,
        max: 5000,
        step: 50,
        default: 800,
        desc: "单帧超过这个耗时，就打印完整的「慢帧现场」（阶段、tag、slab、GC 对象数……）。\n\n这是排查「加载卡 96%」的主要工具。调小会刷屏，调大会漏掉 300~500ms 的中等卡顿。",
    },
    TuneDef {
        id: "log.long.ms",
        group: G_IO,
        label: "长帧告警阈值",
        unit: "ms",
        min: 30,
        max: 1000,
        step: 10,
        default: 120,
        desc: "tick + render 合计超过这个值就打一条「长帧」。\n\n比慢帧轻，用来抓「伙伴出手 / 伤害数字 / 换字体」这类瞬间卡。\n\n调小到 60 会看到很多，调大到 300 只看得到真正的硬卡。",
    },
    TuneDef {
        id: "tex.evict.mb",
        group: G_IO,
        label: "纹理撤下阈值",
        unit: "MB",
        min: 0,
        max: 4096,
        step: 50,
        default: 500,
        desc: "GPU 位图纹理总量超过这个值，才开始撤「闲置静态图」的显存。0 = 关闭。\\n\\n**默认 500MB**：实测 350MB 太激进（撤得多、重传也多，峰值 4554MB），500MB 更稳（峰值 4187MB，稳态工作集 3250MB）。\\n\\n撤下去的只是 GPU 那一份，SWF 里的压缩字节还在，下次画到会重新解码上传（几毫秒）。阈值越低，切换场景时越可能看到一次性重传的卡顿。",
    },
    TuneDef {
        id: "tex.idle.secs",
        group: G_IO,
        label: "纹理闲置判据",
        unit: "s",
        min: 5,
        max: 3600,
        step: 5,
        default: 90,
        desc: "一张静态图多久没被取用，就算「冷」，可以撤显存。\\n\\n调小：显存压得更低，但来回切场景时会有更多重新上传。\\n调大：更稳，显存回收更慢。\\n\\n每 15 秒扫一次，所以实际生效粒度是 15 秒。",
    },
    TuneDef {
        id: "sweep.enable",
        group: G_SWEEP,
        label: "摘库总开关",
        unit: "",
        min: 0,
        max: 1,
        step: 1,
        default: 0,
        desc: "1 = 允许「摘除闲置电影库」（把某个 SWF 的角色表、字体、JPEG 表清空，保留 avm2_domain）。\\n0 = 只逐出字节（可重放，绝对安全），不动角色表。\\n\\n**0.261171 起默认改成 0**：168/169 连续两版「退出战报后演武场不弹」，而这两个版本唯一会改变游戏行为的东西就是它 —— 角色表清空后，游戏再想从那个库 new 一个界面，拿到的是 null，**不报错、不崩溃，界面就是不出现**。\\n\\n代价是内存：SWF 解析那 519MB 会回来一部分。先用 0 换回功能，确认之后再设计安全的摘库（只摘游戏明确 unload 过的，并且记下 URL）。",
    },
    TuneDef {
        id: "loader.img404",
        group: G_LIMIT,
        label: "图片 404 兜底",
        unit: "",
        min: 0,
        max: 1,
        step: 1,
        default: 1,
        desc: "服务器缺图时（HTTP 404）用一张 1×1 透明 PNG 顶上，让 Loader 正常 COMPLETE。\\n\\n168 实测：`YanLingHuanXiang.png` 服务端 404，游戏每 15 秒重试一次，一直重试到 r=88；资源管理器认为场景没加载完，于是**退出战报后演武场不弹、进城镇的请求永远不发**。\\n\\n1 = 打开（默认）。只有同一张图连续失败达到「404 重试次数」才替换，不会影响游戏用 404 做存在性探测。\\n0 = 关闭，和上游一致（会卡死）。",
    },
    TuneDef {
        id: "loader.img404.tries",
        group: G_LIMIT,
        label: "404 兜底触发次数",
        unit: "次",
        min: 1,
        max: 100,
        step: 1,
        default: 3,
        desc: "同一张图片连续 404 多少次之后才用透明图顶上。\\n\\n调小：更快恢复流程，但可能误伤「探测型」404。\\n调大：更保守，代价是卡得更久。\\n\\n游戏的自动重试间隔约 15 秒，默认 3 次 ≈ 45 秒后恢复。",
    },
    TuneDef {
        id: "weak.listeners",
        group: G_GC,
        label: "尊重 useWeakReference",
        unit: "",
        min: 0,
        max: 1,
        step: 1,
        default: 0,
        desc: "0 = 所有监听器都按强引用处理（上游行为，兼容性最好）。\n1 = 真正按 AS3 的 useWeakReference 降级成弱引用。\n\n实测 0.261166：游戏注册 17 万次监听，其中 9%（1.5 万次）传了 true。打开后这 1.5 万个闭包会被 GC 回收 —— 结果**退出战报后演武场不弹、按钮点不动**。\n\n结论：这个游戏的 UI 逻辑依赖「引擎错误地强持有」这个 bug。默认必须是 0，打开只会把游戏弄坏。",
    },
    TuneDef {
        id: "bmp.max.side",
        group: G_IO,
        label: "静态图降采样长边",
        unit: "px",
        min: 64,
        max: 2048,
        step: 32,
        default: 384,
        desc: "SWF 里的静态位图（位图 tag）解码时，长边超过这个值就按整数倍抽样缩小。\n\n只处理 SWF 静态图，**不碰** AS3 `new BitmapData()` 创建的位图 —— 后者的尺寸是脚本逻辑的一部分。\n\n实测战报 6149 张纹理占 3.2GB 显存，降到 384 后只剩 426MB（省 1681MB）。\n\n调到 256：再省约 40%，但人物立绘会明显糊。\n调到 512：画质更好，代价是多占 200~300MB。",
    },
    TuneDef {
        id: "diag.big.n",
        group: G_IO,
        label: "大块 TOP 条数",
        unit: "条",
        min: 3,
        max: 40,
        step: 1,
        default: 14,
        desc: "「大块 TOP」那行列出多少种 (尺寸, 标签) 组合。\n\n64K 以上的分配只有一两千次，但合计 1GB 以上。尺寸重复度能直接指认来源：\n如果某个尺寸（比如 2048KB×1130）出现几百次，那就是同一类结构在批量申请。\n\n条数不影响统计成本（本来就要遍历），只影响日志长度。",
    },
    TuneDef {
        id: "diag.mi.every",
        group: G_IO,
        label: "mimalloc 账目频率",
        unit: "次",
        min: 1,
        max: 40,
        step: 1,
        default: 4,
        desc: "每 N 次详细采样（默认 15 秒一次）打一次 mimalloc 内部账目。\n\n账目包含 pages / abandoned / purged / committed，是判断「碎片到底有多少」的唯一依据。\n\n默认 4 次 = 60 秒一条。调到 1 会每 15 秒刷 20 行。",
    },
    TuneDef {
        id: "diag.top.n",
        group: G_IO,
        label: "映射排行条数",
        unit: "条",
        min: 3,
        max: 20,
        step: 1,
        default: 8,
        desc: "「映射 TOP」那行列出多少条映射。\n\n读的是 /proc/self/smaps，几千行，解析一次 30~120ms。条数本身不影响解析成本（整份都要读），只影响日志长度。\n\n排查新的大块内存时调到 15 能看到更多。",
    },
    TuneDef {
        id: "keep.head.kb",
        group: G_IO,
        label: "逐出时保留头部",
        unit: "KB",
        min: 0,
        max: 1024,
        step: 4,
        default: 64,
        desc: "每部电影的窗口逐出后，头部保留多少字节不丢。\n\nSWF 开头的 64KB 通常是角色定义（Shape/Bitmap/Font），播放时反复被查表命中，保住它们能让多数「只读前面」的访问零重放。\n\n调到 0：最省内存（每部电影少 64KB × 659 部 ≈ 42MB），但重放次数会明显上涨。\n调到 256KB：重放几乎归零，但每部多占 192KB。",
    },
    TuneDef {
        id: "io.repurge",
        group: G_IO,
        label: "raw 映射再丢间隔",
        unit: "s",
        min: 5,
        max: 300,
        step: 5,
        default: 20,
        desc: "落盘的 raw 文件是 mmap 只读的，重放时内核会把页调回 RSS 并一直留着。\n\n这个参数控制多久再 `madvise(DONTNEED)` 一次。\n\n实测 651 次重放会让单个 33MB 的 swfraw 整份驻留，把 purge 省下的 216MB 吃回去 —— 所以这个值不能太大。代价只有缺页。",
    },
    TuneDef {
        id: "log.interval",
        group: G_IO,
        label: "内存日志间隔",
        unit: "s",
        min: 5,
        max: 120,
        step: 1,
        default: 15,
        desc: "「运行中 RSS」那一行多久打一次，同时也是**整个回收循环的节拍**。\n\n这一整块要遍历 GC 对象做分类、读 /proc/self/smaps 解析几千行映射 —— 单次 30~120ms。\n\n调小能看到更细的曲线，但每 N 帧就有一帧被诊断吃掉。调到 5 秒在 8fps 下会明显掉帧。",
    },
];

static VALUES: OnceLock<Vec<AtomicI32>> = OnceLock::new();

fn values() -> &'static Vec<AtomicI32> {
    VALUES.get_or_init(|| DEFS.iter().map(|d| AtomicI32::new(d.default)).collect())
}

fn index_of(id: &str) -> Option<usize> {
    DEFS.iter().position(|d| d.id == id)
}

/// 读一个旋钮。未知 id 返回 0（调用方都按"0 = 不做"解释）。
#[inline]
pub fn get(id: &str) -> i32 {
    match index_of(id) {
        Some(i) => values()[i].load(Ordering::Relaxed),
        None => 0,
    }
}

/// 不带默认值的读（未知 id 用 `fallback`）。
#[inline]
pub fn get_or(id: &str, fallback: i32) -> i32 {
    match index_of(id) {
        Some(i) => values()[i].load(Ordering::Relaxed),
        None => fallback,
    }
}

/// 写一个旋钮，自动夹到 `[min, max]`。返回写入后的值；未知 id 返回 `None`。
pub fn set(id: &str, value: i32) -> Option<i32> {
    let i = index_of(id)?;
    let d = &DEFS[i];
    let v = value.clamp(d.min, d.max);
    values()[i].store(v, Ordering::Relaxed);
    Some(v)
}

/// 恢复单个旋钮的默认值。
pub fn reset(id: &str) -> Option<i32> {
    set(id, DEFS.iter().find(|d| d.id == id)?.default)
}

/// 全部恢复默认。
pub fn reset_all() {
    for (i, d) in DEFS.iter().enumerate() {
        values()[i].store(d.default, Ordering::Relaxed);
    }
}

/// 导出成一行一条，字段用 `\t` 分隔：
/// `id \t group \t label \t value \t min \t max \t step \t unit \t desc`
///
/// 用文本而不是 JSON，是为了 Kotlin 侧不用引 JSON 库。
/// `desc` 里的换行已写成 `\n` 字面量（两个字符），解析方自行替换。
pub fn export() -> String {
    let v = values();
    let mut out = String::with_capacity(DEFS.len() * 320);
    for (i, d) in DEFS.iter().enumerate() {
        out.push_str(d.id);
        out.push('\t');
        out.push_str(d.group);
        out.push('\t');
        out.push_str(d.label);
        out.push('\t');
        out.push_str(&v[i].load(Ordering::Relaxed).to_string());
        out.push('\t');
        out.push_str(&d.min.to_string());
        out.push('\t');
        out.push_str(&d.max.to_string());
        out.push('\t');
        out.push_str(&d.step.to_string());
        out.push('\t');
        out.push_str(d.unit);
        out.push('\t');
        // desc 里可能含真实换行（源码里写的是 \n 转义），这里替换成分隔符
        for ch in d.desc.chars() {
            match ch {
                '\n' => out.push('\u{1}'),
                '\t' => out.push(' '),
                c => out.push(c),
            }
        }
        out.push('\n');
    }
    out
}

// ---- 命名常量：调用点用这些，避免手打字符串打错 ----

pub const PERF_ORPHAN_LEAF: &str = "perf.orphan.leaf";
/// 0.261196：渲染闸门（两次 render 的最小间隔，毫秒）。**0 = 每个逻辑帧都渲染。**
pub const RENDER_MIN_INTERVAL: &str = "render.min.interval";
/// 0.261204：渲染策略（0=needs_render 驱动，1=只在新逻辑帧渲染）。
pub const RENDER_POLICY: &str = "render.policy";
/// 0.261198：手动清理一次（置 1 触发，跑完自动归 0）。
pub const CLEANUP_NOW: &str = "cleanup.now";
/// 0.261200：RSS 超过它就自动跑分次完整 GC（0 = 关）。
pub const GC_FORCE_RSS: &str = "gc.force.rss";
pub const SWEEP_QUIET: &str = "sweep.quiet";
pub const SWEEP_TIER_4200: &str = "sweep.tier.4200";
pub const SWEEP_TIER_3500: &str = "sweep.tier.3500";
pub const SWEEP_TIER_3000: &str = "sweep.tier.3000";
pub const SWEEP_IDLE_QUIET: &str = "sweep.idle.quiet";
pub const SWEEP_IDLE_4200: &str = "sweep.idle.4200";
pub const SWEEP_IDLE_3500: &str = "sweep.idle.3500";
pub const SWEEP_IDLE_3000: &str = "sweep.idle.3000";
pub const SWEEP_IDLE_BASE: &str = "sweep.idle.base";
pub const SWEEP_PER_ROUND: &str = "sweep.per.round";
pub const SWEEP_UNLOAD_COOL: &str = "sweep.unload.cool";
pub const EVICT_FLOOR: &str = "evict.floor";
pub const EVICT_TIER_4000: &str = "evict.tier.4000";
pub const EVICT_TIER_3600: &str = "evict.tier.3600";
pub const EVICT_IDLE_4000: &str = "evict.idle.4000";
pub const EVICT_IDLE_3600: &str = "evict.idle.3600";
pub const EVICT_IDLE_LOW: &str = "evict.idle.low";
pub const EVICT_IDLE_PRELOAD: &str = "evict.idle.preload";
pub const EVICT_STALL: &str = "evict.stall";
pub const EVICT_FALLBACK_RSS: &str = "evict.fallback.rss";
pub const EVICT_BIG_MB: &str = "evict.big.mb";
pub const EVICT_ORPHAN_RSS: &str = "evict.orphan.rss";
pub const GC_DEBT_FULL: &str = "gc.debt.full";
pub const GC_DEBT_SLICE: &str = "gc.debt.slice";
pub const MI_COLLECT_RSS: &str = "mi.collect.rss";
pub const MI_COOLDOWN: &str = "mi.cooldown";
pub const KEEP_HEAD_KB: &str = "keep.head.kb";
pub const IO_REPURGE: &str = "io.repurge";
pub const LOG_INTERVAL: &str = "log.interval";
pub const AVM2_OPS_TICK: &str = "avm2.ops.tick";
pub const AVM2_MS_TICK: &str = "avm2.ms.tick";
pub const PRELOAD_OPS: &str = "preload.ops";
pub const PRELOAD_MS: &str = "preload.ms";
pub const LOG_MEM_SECS: &str = "log.mem.secs";
pub const LOG_MEM_DELTA: &str = "log.mem.delta";
pub const LOG_SLOW_MS: &str = "log.slow.ms";
pub const LOG_LONG_MS: &str = "log.long.ms";
pub const DIAG_TOP_N: &str = "diag.top.n";
pub const DIAG_BIG_N: &str = "diag.big.n";
pub const BMP_MAX_SIDE: &str = "bmp.max.side";
pub const WEAK_LISTENERS: &str = "weak.listeners";
pub const SWEEP_ENABLE: &str = "sweep.enable";

/// 0.261252：总纲 ④-2 —— 是否把「已 unload 且已释放」的电影的域摘掉。
pub const GC_DOMAIN_DESTROY: &str = "gc.domain.destroy";
pub const TEX_EVICT_MB: &str = "tex.evict.mb";
pub const TEX_IDLE_SECS: &str = "tex.idle.secs";
pub const IMG_404: &str = "loader.img404";
pub const IMG_404_TRIES: &str = "loader.img404.tries";
pub const DIAG_MI_EVERY: &str = "diag.mi.every";

/// 保留头部字节数（给 `swf_store` 用）。
#[inline]
pub fn keep_head() -> usize {
    (get(KEEP_HEAD_KB).max(0) as usize) * 1024
}
