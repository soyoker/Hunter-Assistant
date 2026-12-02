//! 动物实体抽取 —— 偏移全部由现场分布验证得出，均为编译期常量。
//!
//! 布局（WOTH2 UE5.8，AnimalCharacter 及其蓝图派生类，2026-11-16 现场校准）：
//!   uniqueId          +0x5BC  i32        游戏自己的经济 ID，**跨帧唯一，身份锚**
//!   variant(?)        +0x5C4  i32        1..15 的持久小整数，**语义未明，勿当身份/物种**
//!   condition(0..1)   +0x5C8  f32        183/183 样本落在 (0,1]，验证通过
//!   RootComponent     +0x1B8  AActor → RelativeLocation +0x148 (FVector, double×3)
//!
//! 关于 +0x5C4 的三次实测（结论：不是物种、不是个体 id、不是区域）：
//!   a) 同一对象间隔 1s 两次采样：值不变（坐标变了 87/180）→ 持久属性，不是行为状态；
//!   b) 按值分组看类：Anas_F/Anas_M/Cervus/Odocoileus/Lepus/Lagopus 共用一个值
//!      → 与类无关，不是物种 id；
//!   c) 按值分组的组内平均距离 95643cm，随机置换基准 52091cm（300 次）
//!      → 组内反而比随机更分散（0.54x），不是刷新区/群落。
//!   **物种的真实来源是类名本身**（BP_AnasPlatyrhynchos_F_C = 绿头鸭雌），不需要这个字段。
//!
//! 身份锚用 `+0x5BC m_animalUniqueId`（游戏自己的经济 ID）：
//!   - 实测 427694→1974、427740→1973、427868→1537，与 UserMarkerSystem 的
//!     `m_trackedAnimals` 里记录的值完全一致，是游戏内部认个体的依据；
//!   - 反例：427694 与 427740 是两只不同的雪鞋兔，`+0x5C4` **都等于 3**
//!     —— 同物种内根本不唯一，拿它做校验会让写操作落到错误动物身上。
//!   GUObjectArray 下标会被引擎复用，因此下标只是"这一帧的定位手段"，
//!   真正判断"还是不是同一只"必须靠 uniqueId。
//!
//! 注意：旧项目记录的是 `features @+0x5CC {age+0, fitness+4}`，
//! 但在当前游戏版本上 0x5CC 变成了疑似指针的数据（高位固定 0x00007F00），
//! 而 0x5C8 才是那个 0..1 的连续量。这里以实测分布为准，不照抄旧常量。
//! age / rarity 在当前版本未定位到可信偏移，先不展示 —— 宁可缺字段，不要假数据。
//!
//! 四道过滤（顺序即代价顺序：先廉价后昂贵）：
//!   1. 类必须在 AnimalCharacter 派生集合内（由 bucketed is_a 得出，零额外读）
//!   2. 对象名不得以 `Default__` 开头（CDO / 原型）
//!   3. condition > 0.0001 且 RootComponent 可读（有 RootComponent 才是世界里真存在的 Actor）
//! 说明：不按 +0x5C4 过滤。实测有 5 个"半初始化"实例在两种失败态之间来回，
//! 有时该字段为 0、有时 condition 为 0，第 3 道过滤已经能稳定拦住它们。

use std::collections::HashSet;

use crate::bucket::ClassBuckets;
use crate::mem::MemoryReader;
use crate::objects::FNamePool;

/// 游戏自己的经济 ID（`m_animalUniqueId`），**跨帧唯一，身份校验用它**
pub const OFF_UNIQUE_ID: usize = 0x5BC;
/// `m_animalFeaturesInitializationData` 结构体基址。
/// 内部成员（实测反射确认，见 `AnimalFeaturesData`）：Age / fitness / RandomSeed / rarity
pub const OFF_VARIANT: usize = 0x5C4;
/// 0..1 的连续量 = 结构体成员 `fitness`（体况），用于「数据是否就绪」判断
pub const OFF_CONDITION: usize = 0x5C8;
/// 结构体成员 `RandomSeed`（UInt32）
pub const OFF_RANDOM_SEED: usize = 0x5CC;
/// 结构体成员 `rarity`（EnumProperty, 1 字节）：
/// 0=Regular 1=Superior 2=Mythical 3=NonTypical（据 UI 样式资产反推）
pub const OFF_RARITY: usize = 0x5D0;
/// `m_animalConfigAssetId` —— FPrimaryAssetId，名字 FName 在 +0x8
pub const OFF_CONFIG_ASSET: usize = 0x3D8;
pub const OFF_ROOT_COMPONENT: usize = 0x1B8;
pub const OFF_RELATIVE_LOCATION: usize = 0x148;

/// 动物字段偏移的**运行时解析结果**。
///
/// 上面那几个 `OFF_*` 是硬编码常量：游戏内容更新（换版本、改蓝图）就可能失效，
/// 而失效的表现是**静默读错数据**——比如 uniqueId 读到别的字段，于是校验永远通过，
/// 写操作落到错误的动物身上。这是最坏的一类失效。
///
/// 所以改成「反射优先」：启动时按字段名从 UStruct 链上重新解析一遍，
/// 与硬编码不一致就告警并采用反射值。反射失败（字段被改名）才退回硬编码 + 告警。
///
/// 注意 `m_animalFeaturesInitializationData` 是个 StructProperty，
/// variant 与 condition 都在它内部（+0 / +4），所以反射只能定位到结构体基址，
/// 内部两个偏移仍是常量——但**结构体布局比顶层字段稳定得多**，
/// 而且这样至少能跟上结构体在类里搬家。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AnimalOffsets {
    pub unique_id: usize,
    /// `m_animalFeaturesInitializationData` 结构体基址
    pub features: usize,
    /// 结构体成员 `Age`（IntProperty）—— 旧版代码误称 variant
    pub age: usize,
    /// 结构体成员 `fitness`（FloatProperty, 0..1）—— 旧版代码称 condition
    pub condition: usize,
    /// 结构体成员 `RandomSeed`（UInt32Property）
    pub random_seed: usize,
    /// 结构体成员 `rarity`（EnumProperty, 1 字节）
    pub rarity: usize,
    /// `m_animalConfigAssetId`（FPrimaryAssetId：类型 FName + 名字 FName）
    /// —— 名字部分就是「用的哪套 AnimalConfig」，异色个体在此区别开
    pub config_asset: usize,
    pub root_component: usize,
    pub relative_location: usize,
}

impl AnimalOffsets {
    /// 硬编码兜底值，与上面 `OFF_*` 一致
    pub const DEFAULT: AnimalOffsets = AnimalOffsets {
        unique_id: OFF_UNIQUE_ID,
        features: OFF_VARIANT,
        age: OFF_VARIANT,
        condition: OFF_CONDITION,
        random_seed: OFF_RANDOM_SEED,
        rarity: OFF_RARITY,
        config_asset: OFF_CONFIG_ASSET,
        root_component: OFF_ROOT_COMPONENT,
        relative_location: OFF_RELATIVE_LOCATION,
    };
}

// 用 RwLock 而不是 OnceLock：`RelativeLocation` 的反射需要一只**活着的样本对象**
// 才能沿着「动物 → RootComponent → 它自己的类」两跳解析，而样本只可能来自
// 采集结果，采集本身又需要偏移 —— 于是它必然比另外三个字段晚一步解析。
// OnceLock 只允许装一次，装不下这个"分两批到货"的过程。
static RESOLVED_OFFSETS: std::sync::RwLock<Option<AnimalOffsets>> = std::sync::RwLock::new(None);

/// 安装/覆盖反射解析出的偏移
pub fn install_offsets(o: AnimalOffsets) {
    let mut g = match RESOLVED_OFFSETS.write() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    *g = Some(o);
}

/// 在已安装结果上打补丁（用于晚一步解析出来的字段）；未安装则等价于 install
pub fn patch_offsets(f: impl FnOnce(&mut AnimalOffsets)) {
    let mut g = match RESOLVED_OFFSETS.write() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    let mut o = g.unwrap_or(AnimalOffsets::DEFAULT);
    f(&mut o);
    *g = Some(o);
}

/// 当前生效的偏移：已安装则用反射值，否则硬编码兜底
#[inline]
pub fn offsets() -> AnimalOffsets {
    match RESOLVED_OFFSETS.read() {
        Ok(g) => g.unwrap_or(AnimalOffsets::DEFAULT),
        Err(e) => e.into_inner().unwrap_or(AnimalOffsets::DEFAULT),
    }
}

/// 是否已经做过反射解析（避免每轮重复花几百毫秒重解析）
#[inline]
pub fn offsets_resolved() -> bool {
    match RESOLVED_OFFSETS.read() {
        Ok(g) => g.is_some(),
        Err(e) => e.into_inner().is_some(),
    }
}

/// `RelativeLocation` 的第二跳是否已经尝试过。
/// 单独一个标记是必要的：它可能**解析失败**（样本恰好没 RootComponent），
/// 若拿 `offsets()` 判断就会每轮重试，白白多花几百毫秒。
static RELATIVE_TRIED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 启动自检的原始消息。保留它是因为「偏移等于硬编码」有两种截然不同的来路：
/// 反射成功且正好一致（健康），或反射失败退回硬编码（危险）。
/// 只看数字分不出这两者，必须把消息本身摊给人看。
static RESOLVE_NOTES: std::sync::RwLock<Vec<String>> = std::sync::RwLock::new(Vec::new());

pub fn set_resolve_notes(v: Vec<String>) {
    let mut g = match RESOLVE_NOTES.write() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    *g = v;
}

pub fn push_resolve_note(s: String) {
    let mut g = match RESOLVE_NOTES.write() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    g.push(s);
}

pub fn resolve_notes() -> Vec<String> {
    match RESOLVE_NOTES.read() {
        Ok(g) => g.clone(),
        Err(e) => e.into_inner().clone(),
    }
}

#[inline]
pub fn relative_location_resolved() -> bool {
    RELATIVE_TRIED.load(std::sync::atomic::Ordering::Relaxed)
}

#[inline]
pub fn mark_relative_attempted() {
    RELATIVE_TRIED.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// 按字段名从 UStruct 链上重新解析偏移（**反射优先**）。
///
/// 只解析两个游戏蓝图层字段：`m_animalUniqueId` 与
/// `m_animalFeaturesInitializationData`（variant/condition 的宿主结构体）。
/// `RootComponent` / `RelativeLocation` 是 UE 引擎自身的布局，不随游戏内容更新变化，
/// 保持硬编码即可——对它们做反射只是多花时间、多一个失败点。
///
/// 返回 (解析结果, 自检消息)。每条消息都以给人看为目的：
/// `✓` 表示与硬编码一致，`!` 表示硬编码已过时（已自动改用反射值）或解析失败（退回硬编码）。
pub fn resolve_offsets(
    proc: &std::sync::Arc<crate::mem::Process>,
    names: &mut crate::objects::FNamePool<std::sync::Arc<crate::mem::Process>>,
    base_class: usize,
) -> (AnimalOffsets, Vec<String>) {
    let mut notes: Vec<String> = Vec::new();
    let mut uid: Option<usize> = None;
    let mut features: Option<usize> = None;
    // 保存 features 那个字段本身（地址 + 字段链布局），用于下一层反射
    let mut features_field: Option<(crate::props::Field, crate::props::FieldLayout)> = None;
    let mut root: Option<usize> = None;
    let mut cfg: Option<usize> = None;

    let mut cur = base_class;
    let mut depth = 0;
    while cur != 0 && depth < 16 {
        depth += 1;
        if let Some(chain) = crate::props::read_fields(proc, cur, names) {
            for f in &chain.fields {
                // 偏移为负说明是错误解析（字段链异常），当作没找到
                if f.offset <= 0 {
                    continue;
                }
                if uid.is_none() && f.name == "m_animalUniqueId" {
                    uid = Some(f.offset as usize);
                }
                if f.name == "m_animalFeaturesInitializationData" {
                    if features.is_none() {
                        features = Some(f.offset as usize);
                    }
                    if features_field.is_none() {
                        features_field = Some((f.clone(), chain.layout));
                    }
                }
                // `RootComponent` 不带 `m_` 前缀，是 AActor 上的 UPROPERTY。
                // 它虽然属于引擎布局、跨内容更新不变，但**跨引擎大版本会搬**，
                // 而反射它只需要在同一条链上多看一眼 —— 成本为零，没有理由不反射。
                if root.is_none() && f.name == "RootComponent" {
                    root = Some(f.offset as usize);
                }
                // `m_animalConfigAssetId`（FPrimaryAssetId）的名字段决定这只动物
                // 用的是常规配置还是 Albino / Melanistic / Leucistic 等异色配置。
                // 这是判定异色个体的唯一可靠落点 —— 亚种资产上的
                // `m_geneticAnomalySettings` 在这张图上全是 0，不能当判据。
                if cfg.is_none() && f.name == "m_animalConfigAssetId" {
                    cfg = Some(f.offset as usize);
                }
            }
        }
        if uid.is_some() && features.is_some() && root.is_some() && cfg.is_some() {
            break;
        }
        cur = proc
            .read_ptr(cur + crate::objects::OFF_SUPER)
            .unwrap_or(0);
    }

    // 下钻 `m_animalFeaturesInitializationData`：它引用的 `AnimalFeaturesData`
    // 是个 UScriptStruct，成员 **全部是 UPROPERTY**，所以结构体内部的偏移同样能反射，
    // 不必写死 +0/+4/+8/+12。这一层是旧的「2 个残留常量」的真正来源 ——
    // 之前只停在顶层字段，没往下看一层，就误判成"结构体内部不可反射"。
    let mut age: Option<usize> = None;
    let mut fitness: Option<usize> = None;
    let mut seed: Option<usize> = None;
    let mut rarity: Option<usize> = None;
    if let Some((f, layout)) = features_field {
        if let Some((_saddr, sname, chain)) =
            crate::props::struct_members(proc, &f, layout, names)
        {
            for m in &chain.fields {
                if m.offset < 0 {
                    continue;
                }
                match m.name.as_str() {
                    "Age" => age = Some(m.offset as usize),
                    "fitness" => fitness = Some(m.offset as usize),
                    "RandomSeed" => seed = Some(m.offset as usize),
                    "rarity" => rarity = Some(m.offset as usize),
                    _ => {}
                }
            }
            notes.push(format!(
                "features 结构体 `{sname}`：{} 个成员已反射（Age/fitness/RandomSeed/rarity）",
                chain.fields.len()
            ));
        } else {
            notes.push(
                "! features 结构体成员反射失败（成员可能不是 UPROPERTY）→ 内部偏移退回 +0/+4/+8/+C"
                    .to_string(),
            );
        }
    }

    let mut out = AnimalOffsets::DEFAULT;

    match uid {
        Some(v) => {
            out.unique_id = v;
            if v == AnimalOffsets::DEFAULT.unique_id {
                notes.push(format!("uniqueId 0x{v:X}（与硬编码一致）"));
            } else {
                notes.push(format!(
                    "! uniqueId 反射为 0x{v:X}，硬编码 0x{:X} 已过时 → 采用反射值",
                    AnimalOffsets::DEFAULT.unique_id
                ));
            }
        }
        None => notes.push(format!(
            "! 反射未找到 m_animalUniqueId（字段被改名？）→ 退回硬编码 0x{:X}",
            AnimalOffsets::DEFAULT.unique_id
        )),
    }

    match features {
        Some(v) => {
            out.features = v;
            // 反射拿到的是**结构体内部相对偏移**，要叠加基址才是对象内的绝对偏移。
            // 直接当绝对偏移用会让 Age 指向 +0（类指针），这是最坏的一类错法。
            out.age = v + age.unwrap_or(0);
            out.condition = v + fitness.unwrap_or(0x4);
            out.random_seed = v + seed.unwrap_or(0x8);
            out.rarity = v + rarity.unwrap_or(0xC);
            if v == AnimalOffsets::DEFAULT.features {
                notes.push(format!(
                    "features 0x{v:X}（与硬编码一致）→ Age@0x{:X} / fitness@0x{:X} / seed@0x{:X} / rarity@0x{:X}",
                    out.age, out.condition, out.random_seed, out.rarity
                ));
            } else {
                notes.push(format!(
                    "! features 反射为 0x{v:X}（硬编码 0x{:X} 已过时）→ Age@0x{:X} / fitness@0x{:X} / seed@0x{:X} / rarity@0x{:X}",
                    AnimalOffsets::DEFAULT.features,
                    out.age,
                    out.condition,
                    out.random_seed,
                    out.rarity
                ));
            }
        }
        None => notes.push(format!(
            "! 反射未找到 m_animalFeaturesInitializationData → 退回硬编码 Age 0x{:X} / fitness 0x{:X}",
            AnimalOffsets::DEFAULT.age,
            AnimalOffsets::DEFAULT.condition
        )),
    }

    match root {
        Some(v) => {
            out.root_component = v;
            if v == AnimalOffsets::DEFAULT.root_component {
                notes.push(format!("rootComponent 0x{v:X}（与硬编码一致）"));
            } else {
                notes.push(format!(
                    "! rootComponent 反射为 0x{v:X}，硬编码 0x{:X} 已过时 → 采用反射值",
                    AnimalOffsets::DEFAULT.root_component
                ));
            }
        }
        None => notes.push(format!(
            "! 反射未找到 RootComponent → 退回硬编码 0x{:X}",
            AnimalOffsets::DEFAULT.root_component
        )),
    }

    match cfg {
        Some(v) => {
            out.config_asset = v;
            if v == AnimalOffsets::DEFAULT.config_asset {
                notes.push(format!("animalConfigAssetId 0x{v:X}（与硬编码一致）"));
            } else {
                notes.push(format!(
                    "! animalConfigAssetId 反射为 0x{v:X}，硬编码 0x{:X} 已过时 → 采用反射值",
                    AnimalOffsets::DEFAULT.config_asset
                ));
            }
        }
        None => notes.push(format!(
            "! 反射未找到 m_animalConfigAssetId → 退回硬编码 0x{:X}（异色判定会失效）",
            AnimalOffsets::DEFAULT.config_asset
        )),
    }

    (out, notes)
}

/// `RelativeLocation` 的第二跳反射：它不在 AnimalCharacter 的类链上，而在
/// `RootComponent` 那个组件的类链上（`USceneComponent`）。所以要拿一只**活着的**
/// 样本对象，读它的 RootComponent 指针，再取那个组件的类，重走一遍字段链。
///
/// 这也是它无法和另外三个字段一起解析的原因：样本只能来自采集结果，
/// 而采集又依赖偏移 —— 顺序上必然晚一步，故用 [`patch_offsets`] 补写。
pub fn resolve_relative_location(
    proc: &std::sync::Arc<crate::mem::Process>,
    names: &mut crate::objects::FNamePool<std::sync::Arc<crate::mem::Process>>,
    sample_animal: usize,
    root_offset: usize,
) -> Option<(usize, String)> {
    let root = proc.read_ptr(sample_animal + root_offset)?;
    if root == 0 {
        return None;
    }
    let cls = proc.read_ptr(root + crate::objects::OFF_CLASS)?;
    if cls == 0 {
        return None;
    }
    let mut cur = cls;
    let mut depth = 0;
    while cur != 0 && depth < 12 {
        depth += 1;
        if let Some(chain) = crate::props::read_fields(proc, cur, names) {
            for f in &chain.fields {
                if f.offset > 0 && f.name == "RelativeLocation" {
                    let v = f.offset as usize;
                    let note = if v == AnimalOffsets::DEFAULT.relative_location {
                        format!("relativeLocation 0x{v:X}（与硬编码一致）")
                    } else {
                        format!(
                            "! relativeLocation 反射为 0x{v:X}，硬编码 0x{:X} 已过时 → 采用反射值",
                            AnimalOffsets::DEFAULT.relative_location
                        )
                    };
                    return Some((v, note));
                }
            }
        }
        cur = proc.read_ptr(cur + crate::objects::OFF_SUPER).unwrap_or(0);
    }
    None
}

#[derive(Debug, Clone)]
pub struct Animal {
    /// GUObjectArray 全局下标 —— 仅用于本帧定位，引擎会复用，不足以做身份
    pub index: u32,
    pub addr: usize,
    /// 类对象地址 —— 进程内校验时用来断言"还是同一类"，不参与业务逻辑
    pub class_ptr: usize,
    pub class: String,
    pub name: String,
    /// `m_animalConfigAssetId` 的**名字部分**（FPrimaryAssetId 的 Name 字段）。
    /// 形如 `DA_AnimalConfig_<物种>_<性别>[_Albino|_Melanistic|_Leucistic|_Piebald]`。
    /// 异色个体与常规个体的唯一可靠差别就在这里；空串表示读不到。
    pub config_asset: String,
    /// 该配置资产名是否是异色变体（Albino / Melanistic / Leucistic / Piebald）
    pub anomaly: bool,
    /// +0x5BC 游戏经济 ID —— **跨帧唯一身份**，写操作前必须校验它
    pub unique_id: i32,
    /// 结构体成员 `Age`（年）—— 仅用于展示与筛选，不参与身份判断
    pub age: i32,
    /// 结构体成员 `fitness`（0..1 体况），用于过滤未初始化实例
    pub condition: f32,
    /// 结构体成员 `rarity`：0=Regular 1=Superior 2=Mythical 3=NonTypical
    pub rarity: u8,
    pub loc: Option<[f64; 3]>,
}

impl Animal {
    pub fn distance_to(&self, p: [f64; 3]) -> Option<f64> {
        let l = self.loc?;
        let d = [l[0] - p[0], l[1] - p[1], l[2] - p[2]];
        Some((d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt())
    }
}

#[derive(Debug, Default)]
pub struct CollectReport {
    pub base_class: usize,
    pub base_class_name: String,
    pub derived: Vec<(String, usize)>,
    pub scanned_instances: usize,
    pub dropped_default: usize,
    pub dropped_not_ready: usize,
    pub dropped_unreadable: usize,
    /// 被丢掉的样本，便于回答「丢的到底是什么」：(原因, 类名, 对象名)
    pub dropped_samples: Vec<(&'static str, String, String)>,
    pub animals: Vec<Animal>,
    pub elapsed_ms: f64,
}

/// 抽取动物。base_class 为 AnimalCharacter 类对象地址。
pub fn collect(
    proc: &impl MemoryReader,
    names: &mut FNamePool<impl MemoryReader>,
    buckets: &mut ClassBuckets,
    base_class: usize,
) -> CollectReport {
    let t0 = std::time::Instant::now();
    let mut report = CollectReport {
        base_class,
        base_class_name: buckets
            .class_name
            .get(&base_class)
            .cloned()
            .unwrap_or_default(),
        ..Default::default()
    };

    // 派生集合带缓存：稳态下这一句零读，只有出现新类时才重算
    let derived: HashSet<usize> = buckets.derived_classes_cached(proc, base_class);
    report.derived = buckets.derived_names(&derived);

    for &cls in &derived {
        let Some(list) = buckets.by_class.get(&cls) else {
            continue;
        };
        let class_name = buckets
            .class_name
            .get(&cls)
            .cloned()
            .unwrap_or_else(|| "?".into());

        for &(index, obj) in list {
            report.scanned_instances += 1;

            // 过滤 2：Default__ 原型
            let obj_name = proc
                .read_u32(obj + crate::objects::OFF_NAME)
                .and_then(|c| names.decode(c))
                .unwrap_or_default();
            if obj_name.starts_with("Default__") {
                report.dropped_default += 1;
                if report.dropped_samples.len() < 32 {
                    report
                        .dropped_samples
                        .push(("原型", class_name.clone(), obj_name.clone()));
                }
                continue;
            }

            // 过滤 3：状态量 + RootComponent（features 结构体不参与过滤，见文件头说明）
            let offs = offsets();
            let condition = match proc.read_f32(obj + offs.condition) {
                Some(v) => v,
                None => {
                    report.dropped_unreadable += 1;
                    if report.dropped_samples.len() < 32 {
                        report
                            .dropped_samples
                            .push(("读失败", class_name.clone(), obj_name.clone()));
                    }
                    continue;
                }
            };
            let root = proc.read_ptr(obj + offs.root_component).unwrap_or(0);
            let loc = if root != 0 {
                read_vec3(proc, root + offs.relative_location)
            } else {
                None
            };
            if condition <= 0.0001 || root == 0 {
                report.dropped_not_ready += 1;
                if report.dropped_samples.len() < 32 {
                    let why = if root == 0 { "未就绪(root=0)" } else { "未就绪(cond=0)" };
                    report.dropped_samples.push((
                        why,
                        class_name.clone(),
                        format!("{} cond={:.3}", obj_name, condition),
                    ));
                }
                continue;
            }

            report.animals.push(Animal {
                index,
                addr: obj,
                class_ptr: cls,
                class: class_name.clone(),
                name: obj_name,
                // `m_animalConfigAssetId` 是 FPrimaryAssetId = { 类型 FName, 名字 FName }；
                // 名字段在 +0x8，其第一个 u32 是 FName 比较索引，拿去名字池解码。
                config_asset: {
                    let idx = proc
                        .read_u32(obj + offs.config_asset + 8)
                        .unwrap_or(0);
                    if idx == 0 {
                        String::new()
                    } else {
                        names.decode(idx).unwrap_or_default()
                    }
                },
                anomaly: {
                    let idx = proc
                        .read_u32(obj + offs.config_asset + 8)
                        .unwrap_or(0);
                    idx != 0 && names.decode(idx).map_or(false, |s| is_anomaly_name(&s))
                },
                unique_id: proc.read_i32(obj + offs.unique_id).unwrap_or(i32::MIN),
                age: proc.read_i32(obj + offs.age).unwrap_or(i32::MIN),
                condition,
                // EnumProperty size=1，从 +0xC 读 4 字节取最低位即可（小端）
                rarity: proc.read_u32(obj + offs.rarity).unwrap_or(0) as u8,
                loc,
            });
        }
    }

    report.animals.sort_by_key(|a| a.index);
    report.elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    report
}

/// 判断一个 `DA_AnimalConfig_*` 资产名是否指向异色个体。
///
/// 资产命名见 `classes Odocoileus` 的实测输出：
/// `..._M` / `..._F` 为常规，`..._M_Albino` / `..._F_Leucisitc` 等为异色。
/// 注意游戏自己把 Leucistic 拼成了 `Leucisitc`（少一个 t）——用
/// 前缀匹配而不是全词相等，是唯一稳的写法。
pub fn is_anomaly_name(name: &str) -> bool {
    ["_Albino", "_Melanis", "_Leucis", "_Piebald", "_Melanistic", "_Leucistic"]
        .iter()
        .any(|k| name.contains(k))
}

/// 短名：`DA_AnimalConfig_OdocoileusHemionusHemionus_M_Albino` → `Albino`
pub fn coat_short_name(config_asset: &str) -> String {
    let keys: [(&str, &str); 4] = [
        ("Melanis", "Melanistic"),
        ("Leucis", "Leucistic"),
        ("Piebald", "Piebald"),
        ("Albino", "Albino"),
    ];
    for (k, v) in keys {
        if config_asset.contains(k) {
            return v.to_string();
        }
    }
    "Regular".to_string()
}

/// 体况（`fitness`，0..1）→ 百分比，**保留一位小数、向下截断**。
///
/// 两个理由，都是照着游戏自己的动物卡片来的：
///
/// 1. **截断而不是四舍五入**。游戏卡片上是 `53.29% → 53.2%`（参考实现 v0.7.3
///    的注释也这么写），四舍五入会和它对不上。
/// 2. **一位小数而不是整数**。`{:.0}` 会把 99.6% 显示成 100%，而 100% 正好是
///    过滤上限和"满体况"的判断边界 —— 差 0.4 个点就变成两个结论。
///
/// `+1e-4` 修的是浮点下溢：游戏里 53.3 可能存成 0.53299999，直接 `floor` 会掉成 53.2。
pub fn condition_pct(value: f32) -> f64 {
    ((value as f64) * 1000.0 + 1e-4).floor() / 10.0
}

/// 体况的显示文本，如 `53.2%`。给界面和 CLI 共用，避免两处各写一种舍入。
pub fn fmt_condition(value: f32) -> String {
    format!("{:.1}%", condition_pct(value))
}

/// 年龄 / 该亚种寿命上限：`5/10年`。没读到上限时只写 `5年`。
///
/// 不加空格、分母为 0 不显示 `5/0年` —— 界面里这一列很窄，
/// `5/10年` 一眼能读，`5/0年` 只会让人以为读错了。
pub fn fmt_age(age: i32, max_age: u8) -> String {
    if max_age > 0 {
        format!("{age}/{max_age}年")
    } else {
        format!("{age}年")
    }
}

fn read_vec3(proc: &impl MemoryReader, addr: usize) -> Option<[f64; 3]> {
    let d = proc.read(addr, 24)?;
    let x = f64::from_le_bytes(d[0..8].try_into().ok()?);
    let y = f64::from_le_bytes(d[8..16].try_into().ok()?);
    let z = f64::from_le_bytes(d[16..24].try_into().ok()?);
    // 合理性：NaN / 超大坐标一律视为无效
    if !x.is_finite() || !y.is_finite() || !z.is_finite() {
        return None;
    }
    if x.abs() > 1.0e7 || y.abs() > 1.0e7 || z.abs() > 1.0e7 {
        return None;
    }
    Some([x, y, z])
}

/// 在分桶结果里找出名为 `name` 的类。
///
/// 同名可能有多个（原生类 / 蓝图生成类 / CDO 归属类），按实例数降序取第一个：
/// 实例多的那个才是真正被世界使用的类。
pub fn find_base_class(buckets: &ClassBuckets, name: &str) -> Option<usize> {
    let mut candidates = buckets.find_class(name);
    candidates.sort_by_key(|&c| std::cmp::Reverse(buckets.instances_of(c)));
    candidates.first().copied()
}

#[cfg(test)]
mod pct_tests {
    use super::*;

    #[test]
    fn truncates_like_the_game_card() {
        // 游戏卡片：53.29% 显示 53.2%（截断，不是四舍五入到 53.3）
        assert_eq!(fmt_condition(0.5329), "53.2%");
        assert_eq!(fmt_condition(0.53295), "53.2%");
        // 整数值不能被浮点下溢吃掉一位
        assert_eq!(fmt_condition(0.533), "53.3%");
        assert_eq!(fmt_condition(0.5), "50.0%");
        // 99.6% 不再被舍成 100%
        assert_eq!(fmt_condition(0.996), "99.6%");
        assert_eq!(fmt_condition(1.0), "100.0%");
    }

    #[test]
    fn age_shows_as_fraction_of_lifespan() {
        assert_eq!(fmt_age(5, 10), "5/10年");
        assert_eq!(fmt_age(12, 19), "12/19年");
        // 没读到亚种寿命：只写年龄，不写 "/0年"
        assert_eq!(fmt_age(5, 0), "5年");
    }

    #[test]
    fn never_rounds_up_past_the_real_value() {
        // 任何输入都不应该显示得比真实值更大（除了固定一位小数的表示误差）
        for i in 1..=1000u32 {
            let v = i as f32 / 1000.0;
            let shown: f64 = fmt_condition(v).trim_end_matches('%').parse().unwrap();
            assert!(shown <= (v as f64) * 100.0 + 1e-3, "{v} → {shown}");
        }
    }
}
