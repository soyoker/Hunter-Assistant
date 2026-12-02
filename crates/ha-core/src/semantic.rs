//! 语义层 —— 调游戏自己的入口，而不是自己拼游戏状态。
//!
//! 这是本项目与三个参考项目最本质的差别。参考项目做同一件事要：
//!   1. 自己 `CreateMarkerFromAsset` 造一个 marker
//!   2. 自己 `AttachToActor(动物)` 挂上去（**不能直接写 `m_attachParent`**，见下）
//!   3. 自己 `SETFIELD TrackedEconomyID` 写身份
//!   4. 自己 `AddMarker(marker, false)` 塞进渲染集合
//!   5. 出问题自己清理
//! 而游戏自己有 `UserMarkerSystem::AddTrackingMarker(animal)`，一步做完 1~4，
//! 而且它自己知道怎么在换图/卸载时收尾。
//!
//! 同理：
//!   · 年龄类 → `AnimalStaticDataFunctionLibrary::GetAnimalAgeCategoryFromAnimal`
//!   · 星级   → `TrophiesWorldSubsystem::GetTrophyRating(uniqueId)`
//!   · 品质   → `TrophiesWorldSubsystem::GetAnimalTrophyQualityFromAnimal`
//!   · 种群   → `UserMarkerSystem::AddGroupTrackingMarker(animalId)`（按群质心定位）
//!
//! 所有参数偏移都由 `props::read_fields` 现场从函数自带的参数表读出，
//! 不写死任何一个偏移；函数找不到/参数表读不出就**直接不可用**，
//! 而不是退回某个常量继续跑。

use std::time::Instant;

use crate::animal::Animal;
use crate::call::FunctionInfo;
use crate::filter::Answer;
use crate::mem::MemoryReader;
use crate::objects::{OFF_CLASS, OFF_NAME};
use crate::props;
use crate::rpc;
use crate::session::Session;

/// 一个已解析的函数：地址 + 参数尺寸 + 返回值偏移（全部现场读出来）
#[derive(Debug, Clone, Copy)]
pub struct FuncRef {
    pub addr: usize,
    pub parms_size: u16,
    /// 返回值在参数帧里的偏移（来自 `CPF_ReturnParm`）
    pub ret_off: usize,
    /// 返回值类型名（StructProperty / ByteProperty / IntProperty …）
    pub ret_type: &'static str,
}

/// 一个活对象实例（或 CDO）
#[derive(Debug, Clone)]
pub struct Inst {
    pub index: u32,
    pub class: usize,
    pub addr: usize,
    pub class_name: String,
    pub name: String,
}

#[derive(Debug, Default, Clone)]
pub struct Semantic {
    pub age_category: Option<FuncRef>,
    /// `GetAnimalAgeCategory(int32 Age, UAnimalSubspeciesDataAsset*)` —— 纯函数版，
    /// 只用于 `age_category` 返回空 tag 时的兜底
    pub age_category_plain: Option<FuncRef>,
    pub trophy_rating: Option<FuncRef>,
    pub trophy_quality: Option<FuncRef>,
    pub hunt_rating: Option<FuncRef>,
    /// `AnimalCommonBlueprintFunctionLibrary::GetAnimalTerritoryData(WorldContext, AnimalId) -> TerritoryData*`
    /// 静态函数：由动物经济 ID 反查它所属的领地数据（群体公母数就在那上面）。
    pub animal_territory: Option<FuncRef>,
    pub add_tracking: Option<FuncRef>,
    pub add_group: Option<FuncRef>,
    pub remove_user_marker: Option<FuncRef>,
    pub remove_marker: Option<FuncRef>,
    pub animal_lib: Option<Inst>,
    pub claim_lib: Option<Inst>,
    pub user_markers: Option<Inst>,
    pub trophies: Option<Inst>,
    pub markers_world: Option<Inst>,
    /// 解析过程的说明（哪条函数没找到、参数表读不出来）
    pub notes: Vec<String>,
}

impl Semantic {
    pub fn resolve(s: &mut Session) -> Semantic {
        let t0 = Instant::now();
        let mut sem = Semantic::default();

        sem.animal_lib = find_cdo(s, "AnimalStaticDataFunctionLibrary");
        sem.claim_lib = find_cdo(s, "AnimalClaimBlueprintFunctionLibrary");
        sem.user_markers = find_instance(s, "UserMarkerSystem");
        sem.trophies = find_instance(s, "TrophiesWorldSubsystem");
        // 标记子系统必须"HUD 正在用的那个"，不能随便挑一个 —— 见 `hud_marker_subsystem`。
        sem.markers_world = match hud_marker_subsystem(s) {
            Some(addr) => inst_at(s, addr),
            None => None,
        }
        .or_else(|| find_instance(s, "MarkersWorldSubsystem"));

        sem.age_category = find_func(s, "GetAnimalAgeCategoryFromAnimal", "AnimalStaticDataFunctionLibrary");
        sem.age_category_plain = find_func(s, "GetAnimalAgeCategory", "AnimalStaticDataFunctionLibrary");
        sem.trophy_rating = find_func(s, "GetTrophyRating", "TrophiesWorldSubsystem");
        sem.trophy_quality = find_func(s, "GetAnimalTrophyQualityFromAnimal", "TrophiesWorldSubsystem");
        sem.hunt_rating = find_func(s, "GetHuntRatingFromAnimal", "AnimalClaimBlueprintFunctionLibrary");
        sem.animal_territory = find_func(s, "GetAnimalTerritoryData", "AnimalCommonBlueprintFunctionLibrary");
        sem.add_tracking = find_func(s, "AddTrackingMarker", "UserMarkerSystem");
        sem.add_group = find_func(s, "AddGroupTrackingMarker", "UserMarkerSystem");
        sem.remove_user_marker = find_func(s, "RemoveUserMarker", "UserMarkerSystem");
        sem.remove_marker = find_func(s, "RemoveMarker", "MarkersWorldSubsystem");

        for (label, ok) in [
            ("成长期", sem.age_category.is_some() && sem.animal_lib.is_some()),
            ("奖杯星级", sem.trophy_rating.is_some() && sem.trophies.is_some()),
            ("奖杯品质", sem.trophy_quality.is_some() && sem.trophies.is_some()),
            ("单只标记", sem.add_tracking.is_some() && sem.user_markers.is_some()),
            ("种群标记", sem.add_group.is_some() && sem.user_markers.is_some()),
            ("撤销标记", sem.remove_user_marker.is_some() && sem.user_markers.is_some()),
        ] {
            if !ok {
                sem.notes.push(format!("{label}：不可用（函数或宿主实例未找到）"));
            }
        }
        sem.notes.push(format!("语义解析耗时 {:.0} ms", t0.elapsed().as_secs_f64() * 1000.0));
        sem
    }

    pub fn ready_for_markers(&self) -> bool {
        self.add_tracking.is_some() && self.user_markers.is_some()
    }

    pub fn summary(&self) -> String {
        let ck = |b: bool| if b { "✓" } else { "—" };
        format!(
            "成长期{} 星级{} 品质{} 单只{} 种群{} 撤销{}",
            ck(self.age_category.is_some() && self.animal_lib.is_some()),
            ck(self.trophy_rating.is_some() && self.trophies.is_some()),
            ck(self.trophy_quality.is_some() && self.trophies.is_some()),
            ck(self.add_tracking.is_some() && self.user_markers.is_some()),
            ck(self.add_group.is_some() && self.user_markers.is_some()),
            ck(self.remove_user_marker.is_some() && self.user_markers.is_some()),
        )
    }
}

// ---------------------------------------------------------------------------
// 解析
// ---------------------------------------------------------------------------

/// 在对象表里找一个类名为 `name` 的函数的 UFunction，且宿主类名包含 `owner_has`。
fn find_func(s: &mut Session, name: &str, owner_has: &str) -> Option<FuncRef> {
    let proc = s.engine.proc.clone();
    let func_cls = s
        .buckets
        .find_class("Function")
        .into_iter()
        .max_by_key(|&c| s.buckets.instances_of(c))?;

    let list = s.buckets.by_class.get(&func_cls)?.clone();
    for (_, obj) in list {
        let Some(obj_name) = proc.read_u32(obj + OFF_NAME).and_then(|c| s.names.decode(c)) else {
            continue;
        };
        if obj_name != name {
            continue;
        }
        // Outer = 函数所属类
        let Some(outer) = proc.read_ptr(obj + 0x20) else { continue };
        if outer == 0 {
            continue;
        }
        let Some(owner_name) = proc.read_u32(outer + OFF_NAME).and_then(|c| s.names.decode(c)) else {
            continue;
        };
        if !owner_name.contains(owner_has) {
            continue;
        }

        let info = FunctionInfo::read(&*proc, obj)?;
        // 蓝图脚本函数没有原生实现，进程内会被拒绝 —— 提前过滤，别让它进候选
        if info.native == 0 {
            continue;
        }

        // 返回值偏移：从函数自带的参数表里读，不猜
        let chain = props::read_fields(&*proc, obj, &mut s.names)?;
        let ret = chain.fields.iter().find(|f| f.is_return());
        let (ret_off, ret_type) = match ret {
            Some(f) => (f.offset.max(0) as usize, leak_type(&f.type_name)),
            None => (0, "None"),
        };

        return Some(FuncRef {
            addr: obj,
            parms_size: info.parms_size,
            ret_off,
            ret_type,
        });
    }
    None
}

/// 类型名是运行时字符串，这里只需要一个短标签给调用方分支用，泄漏一个静态串无所谓
/// （每进程最多几条，且只用于展示与分支）。
fn leak_type(s: &str) -> &'static str {
    match s {
        "StructProperty" => "StructProperty",
        "ByteProperty" => "ByteProperty",
        "EnumProperty" => "EnumProperty",
        "IntProperty" => "IntProperty",
        "BoolProperty" => "BoolProperty",
        "FloatProperty" => "FloatProperty",
        "ObjectProperty" => "ObjectProperty",
        _ => "Other",
    }
}

/// 找一个非 CDO 的活实例。类名按「精确名或其蓝图子类」匹配，优先实例多的类。
/// 按地址构造 `Inst`（诊断/HUD 判据用）
pub fn inst_at(s: &mut Session, addr: usize) -> Option<Inst> {
    if addr < 0x10000 {
        return None;
    }
    let proc = s.engine.proc.clone();
    let index = s.engine.objects.index_of(&*proc, addr)?;
    let class = proc.read_ptr(addr + OFF_CLASS)?;
    if class == 0 {
        return None;
    }
    let name = proc
        .read_u32(addr + OFF_NAME)
        .and_then(|c| s.names.decode(c))
        .unwrap_or_default();
    let class_name = s.buckets.class_name.get(&class).cloned().unwrap_or_default();
    Some(Inst { index, class, addr, class_name, name })
}

/// HUD 标记页正在用的那个 `MarkersWorldSubsystem`。
///
/// 现场教训（2026-11-18 05:10）：游戏里同时活着**两个** `BP_MarkersWorldSubsystem_C`
/// （211 项 / 429 项），也同时活着好几张标记页。以前按"随便挑第一个活实例"取，
/// 标记会进一个**已经关掉的那张页**所用的集合。后果极具迷惑性：对象建出来了、
/// `AttachToActor` 挂上了、`ContainsMarker` 返回真、`m_markers` 里数得到 ——
/// 但屏幕上永远没有图标。
///
/// 判据只能来自"**打开着的那张页**里的子系统指针是哪只"，字段偏移全部现场读。
/// 优先级：
///   1. `WBP_UiPage_UserMarkers_C` —— 动物/玩家标记的 `HUDMarker_Custom` widget
///      是它建的（`m_userMarkerWidgers`），这正是我们要画的东西；
///   2. `WBP_UiPage_HudMarkers_C` —— 只画 Opportunity / Placeable 那类。
pub fn hud_marker_subsystem(s: &mut Session) -> Option<usize> {
    for (cls_name, sys_field) in [
        ("WBP_UiPage_UserMarkers_C", "m_markersWorldSubsystem"),
        ("WBP_UiPage_HudMarkers_C", "m_MarkerSystem"),
    ] {
        if let Some(a) = page_marker_subsystem(s, cls_name, sys_field) {
            return Some(a);
        }
    }
    None
}

/// 在某个"页类"里找打开着的实例，返回它的子系统指针。
fn page_marker_subsystem(s: &mut Session, cls_name: &str, sys_field: &str) -> Option<usize> {
    let page_cls = s
        .buckets
        .class_name
        .iter()
        .find(|(_, n)| n.as_str() == cls_name)
        .map(|(c, _)| *c)?;
    let pages: Vec<usize> = s
        .buckets
        .by_class
        .get(&page_cls)
        .map(|v| v.iter().map(|&(_, a)| a).collect())
        .unwrap_or_default();
    if pages.is_empty() {
        return None;
    }
    let o_sys = find_field_deep(s, page_cls, sys_field)?;
    let o_pawn = find_field_deep(s, page_cls, "m_owningPawn");
    let o_open = find_field_deep(s, page_cls, "m_isOpened");
    let proc = s.engine.proc.clone();
    for addr in pages {
        let nm = proc
            .read_u32(addr + OFF_NAME)
            .and_then(|c| s.names.decode(c))
            .unwrap_or_default();
        if nm.starts_with("Default__") {
            continue;
        }
        if let Some(o) = o_open {
            let opened = proc.read(addr + o, 1).map(|b| b[0] != 0).unwrap_or(false);
            if !opened {
                continue;
            }
        }
        if let Some(o) = o_pawn {
            if proc.read_ptr(addr + o).unwrap_or(0) < 0x10000 {
                continue;
            }
        }
        let Some(sys) = proc.read_ptr(addr + o_sys).filter(|a| *a > 0x10000) else {
            continue;
        };
        // 校验：它确实是个标记子系统（字段偏移读错了会指到别的东西上）
        let ok = proc
            .read_ptr(sys + OFF_CLASS)
            .and_then(|c| proc.read_u32(c + OFF_NAME))
            .and_then(|i| s.names.decode(i))
            .map(|n| n.contains("MarkersWorldSubsystem"))
            .unwrap_or(false);
        if ok {
            return Some(sys);
        }
    }
    None
}

fn find_instance(s: &mut Session, class_name: &str) -> Option<Inst> {
    let bases = s.buckets.find_class(class_name);
    let mut best: Option<Inst> = None;
    for base in bases {
        let derived = s.buckets.derived_classes_cached(&*s.engine.proc, base);
        for cls in derived {
            let Some(list) = s.buckets.by_class.get(&cls) else { continue };
            for &(index, addr) in list {
                let Some(nm) = s
                    .engine
                    .proc
                    .read_u32(addr + OFF_NAME)
                    .and_then(|c| s.names.decode(c))
                else {
                    continue;
                };
                if nm.starts_with("Default__") {
                    continue;
                }
                let cls_name = s.buckets.class_name.get(&cls).cloned().unwrap_or_default();
                let inst = Inst { index, class: cls, addr, class_name: cls_name, name: nm };
                // 优先选"类名最具体"的那个（蓝图子类实例才是真的在跑的）
                let better = match &best {
                    None => true,
                    Some(b) => inst.class_name.len() > b.class_name.len(),
                };
                if better {
                    best = Some(inst);
                }
            }
        }
    }
    best
}

/// 找类的 CDO（`Default__X`）。静态函数库这类没有活实例，只能挂在 CDO 上。
fn find_cdo(s: &mut Session, class_name: &str) -> Option<Inst> {
    let mut bases = s.buckets.find_class(class_name);
    bases.sort_by_key(|&c| std::cmp::Reverse(s.buckets.instances_of(c)));
    let base = *bases.first()?;
    let cls_name = s.buckets.class_name.get(&base).cloned().unwrap_or_default();
    let list = s.buckets.by_class.get(&base)?;
    for &(index, addr) in list {
        let Some(nm) = s
            .engine
            .proc
            .read_u32(addr + OFF_NAME)
            .and_then(|c| s.names.decode(c))
        else {
            continue;
        };
        if nm.starts_with("Default__") {
            return Some(Inst { index, class: base, addr, class_name: cls_name, name: nm });
        }
    }
    None
}

// ---------------------------------------------------------------------------
// 调用
// ---------------------------------------------------------------------------

/// 一次语义调用真正需要的全部信息 —— 三个机器字，`Copy`。
///
/// 早先这些函数收 `&Animal`，于是补全队列为了绕开借用冲突，每轮把**全图动物
/// 各克隆一份**（每只带 3~4 个 `String`）：400 只 × 2 次/秒 = 每秒上千次分配，
/// 全是白烧的。这里只留 `INVOKE` 头部真正用到的三个字段。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Target {
    /// GUObjectArray 全局下标
    pub index: u32,
    /// 类对象地址（进程内身份校验的一环）
    pub class_ptr: usize,
    /// 游戏自己的经济 ID（身份锚）
    pub unique_id: i32,
}

impl Target {
    pub fn of(a: &Animal) -> Target {
        Target {
            index: a.index,
            class_ptr: a.class_ptr,
            unique_id: a.unique_id,
        }
    }
}

fn invoke_line(target: Target, receiver: usize, f: &FuncRef, fill: &str) -> String {
    format!(
        "INVOKE {} {:X} {} {:X} {:X} {} {}",
        target.index, target.class_ptr, target.unique_id, receiver, f.addr, f.parms_size, fill
    )
}

/// 一只动物所属"领地/群"的完整公母数量。
///
/// 数据来源是游戏自己的 `TerritoryData`（`m_totalMale` / `m_totalFemale`），
/// 代表**完整兽群**而非当前加载范围内的可见个体。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GroupCounts {
    pub male: f32,
    pub female: f32,
}

/// 经 `GetAnimalTerritoryData` 取动物所属领地，再直读 `m_totalMale/female`。
///
/// 与 `trophy_rating` 一样按 target 校验身份；返回地址只在当前帧有效，
/// 所以本函数当场读完字段就返回数值，绝不缓存指针。
pub fn animal_group_counts(
    s: &mut Session,
    sem: &Semantic,
    a: &Animal,
) -> Option<GroupCounts> {
    let f = sem.animal_territory?;
    // 静态 BlueprintCallable 的 WorldContextObject 不占参数帧（引擎隐式提供）。
    // 回包实测：offset 0 = 返回指针，offset 8 = AnimalId。ret_off 由参数表给出（应为 0）。
    let fill = format!("@8=u32:{}", a.unique_id as u32);
    let line = invoke_line(Target::of(a), a.addr, &f, &fill);
    let reply = rpc::send(&line)?;
    if !reply.starts_with("OK") {
        return None;
    }
    let buf = rpc::parse_ret(&reply)?;
    eprintln!(
        "[group:dbg] uid={} ret_type={} ret_off={} len={} bytes={:02X?}",
        a.unique_id, f.ret_type, f.ret_off, buf.len(),
        &buf[..buf.len().min(24)]
    );
    // 返回值是指针，按 f.ret_off 处读 8 字节
    let td = {
        let off = f.ret_off;
        if off + 8 > buf.len() {
            return None;
        }
        let mut b = [0u8; 8];
        b.copy_from_slice(&buf[off..off + 8]);
        usize::from_le_bytes(b)
    };
    if td < 0x10000 {
        return None;
    }
    let proc = &s.engine.proc;
    let male = proc.read_f32(td + 272)?; // m_totalMale
    let female = proc.read_f32(td + 268)?; // m_totalFemale
    Some(GroupCounts { male, female })
}

/// 诊断用：发一次 INVOKE，把**原始回包**原样交回。
///
/// 只给排查用途：`age_category` / `trophy_rating` 这些函数会把失败折成 `None`，
/// 而"为什么没有数据"恰恰藏在回包的错误码里（熔断 / 身份校验 / 参数不符）。
/// 正常链路不要用它 —— 多一次 IPC 就是多一次游戏线程调用。
pub fn raw_call(a: &Animal, receiver: usize, f: &FuncRef, fill: &str) -> Option<String> {
    rpc::send(&invoke_line(Target::of(a), receiver, f, fill))
}

/// 年龄类 tag（如 `Animal.DevelopmentStage.Mature`）。
///
/// 只读、无副作用。返回值区分"没问到"与"游戏说没有"：
/// 现场实测少数个体（绿头鸭/马鹿各有个别）游戏返回空 tag，
/// 这不是调用失败，不该让它进重试队列。
pub fn age_category(s: &mut Session, sem: &Semantic, t: Target) -> Answer<String> {
    let (Some(f), Some(lib)) = (sem.age_category, sem.animal_lib.as_ref()) else {
        return Answer::Missing;
    };
    let line = invoke_line(t, lib.addr, &f, "@0=target");
    let Some(reply) = rpc::send(&line) else {
        return Answer::Missing;
    };
    if !reply.starts_with("OK") {
        return Answer::Missing;
    }
    let Some(buf) = rpc::parse_ret(&reply) else {
        return Answer::Missing;
    };
    // FGameplayTag = { FName TagName } → 比较索引在返回值首 4 字节
    let Some(comp) = rpc::u32_at(&buf, f.ret_off) else {
        return Answer::Missing;
    };
    if comp == 0 {
        return Answer::Empty;
    }
    match s.names.decode(comp) {
        Some(tag) => Answer::Value(tag),
        None => Answer::Missing,
    }
}

/// 年龄段的**纯函数**兜底：`GetAnimalAgeCategory(int32 年龄年数, 亚种资产)`。
///
/// `...FromAnimal` 对"刚生成 / 数据还没填"的个体返回空 tag（现场实测：一次生成潮里
/// 31 只同时变空）。这个版本不吃动物实例，只吃整年年龄 + 亚种资产，正好能按动物
/// 自己的 `Age` 重算一次。只在主函数给空时用，所以正常情况下一次都不会调。
pub fn age_category_from_years(
    s: &mut Session,
    sem: &Semantic,
    t: Target,
    sub: usize,
    years: i32,
) -> Answer<String> {
    let (Some(f), Some(lib)) = (sem.age_category_plain, sem.animal_lib.as_ref()) else {
        return Answer::Missing;
    };
    if sub == 0 {
        return Answer::Missing;
    }
    // 参数帧：+0 int32 年龄年数，+8 亚种资产指针（8 字节对齐），返回值 FGameplayTag 在其后
    let fill = format!("@0=u32:{} @8=obj:{sub:X}", years.max(0) as u32);
    let line = invoke_line(t, lib.addr, &f, &fill);
    let Some(reply) = rpc::send(&line) else {
        return Answer::Missing;
    };
    if !reply.starts_with("OK") {
        return Answer::Missing;
    }
    let Some(buf) = rpc::parse_ret(&reply) else {
        return Answer::Missing;
    };
    let Some(comp) = rpc::u32_at(&buf, f.ret_off) else {
        return Answer::Missing;
    };
    if comp == 0 {
        return Answer::Empty;
    }
    match s.names.decode(comp) {
        Some(tag) => Answer::Value(tag),
        None => Answer::Missing,
    }
}

/// 奖杯星级 1..=5（活体可读）。
/// `0` 是游戏的"这只没有奖杯评级"（现场实测：雌性骡鹿全部为 0，且立刻重问仍是 0），
/// 属于**明确答复**，不是失败 —— 重试节奏要按这个区别对待。
pub fn trophy_rating(_s: &mut Session, sem: &Semantic, t: Target) -> Answer<u8> {
    let (Some(f), Some(sub)) = (sem.trophy_rating, sem.trophies.as_ref()) else {
        return Answer::Missing;
    };
    let line = invoke_line(t, sub.addr, &f, &format!("@0=u32:{}", t.unique_id as u32));
    let Some(reply) = rpc::send(&line) else {
        return Answer::Missing;
    };
    if !reply.starts_with("OK") {
        return Answer::Missing;
    }
    let Some(buf) = rpc::parse_ret(&reply) else {
        return Answer::Missing;
    };
    let Some(v) = rpc::u8_at(&buf, f.ret_off) else {
        return Answer::Missing;
    };
    match v {
        0 => Answer::Empty,
        // 5 以上说明我们读的位置/宽度已经不对了 —— 报"没问到"而不是编一个星级
        1..=5 => Answer::Value(v),
        _ => Answer::Missing,
    }
}

/// 奖杯品质 tag 末段（如 `NonTypical`）。空 tag = 游戏没给，与"没问到"分开。
pub fn trophy_quality(s: &mut Session, sem: &Semantic, t: Target) -> Answer<String> {
    let (Some(f), Some(sub)) = (sem.trophy_quality, sem.trophies.as_ref()) else {
        return Answer::Missing;
    };
    let line = invoke_line(t, sub.addr, &f, "@0=target");
    let Some(reply) = rpc::send(&line) else {
        return Answer::Missing;
    };
    if !reply.starts_with("OK") {
        return Answer::Missing;
    }
    let Some(buf) = rpc::parse_ret(&reply) else {
        return Answer::Missing;
    };
    let Some(comp) = rpc::u32_at(&buf, f.ret_off) else {
        return Answer::Missing;
    };
    if comp == 0 {
        return Answer::Empty;
    }
    match s.names.decode(comp) {
        Some(tag) => Answer::Value(tag),
        None => Answer::Missing,
    }
}

/// 建标记前的最后一次身份核对。
///
/// 扫描和写入之间隔着几次 IPC（几十毫秒），世界流送完全可能在这段时间里
/// 销毁这只动物。此时 `a.addr` 指向已释放/已复用内存，交给游戏函数等于让它解野指针。
/// 三重核对都是最便宜的原语：经济 ID（身份锚）、RootComponent、fitness。
pub fn check_alive(s: &Session, a: &Animal) -> Result<(), String> {
    let proc = &*s.engine.proc;
    let offs = crate::animal::offsets();
    let uid = proc
        .read_i32(a.addr + offs.unique_id)
        .ok_or("读经济 ID 失败（对象可能已释放）")?;
    if uid != a.unique_id {
        return Err(format!("对象已换人：现在 id={uid}，扫描时是 {}", a.unique_id));
    }
    let root = proc.read_ptr(a.addr + offs.root_component).unwrap_or(0);
    if root == 0 {
        return Err("RootComponent 已空（对象正在销毁）".into());
    }
    let fit = proc.read_f32(a.addr + offs.condition).unwrap_or(0.0);
    if fit <= 0.0001 {
        return Err("fitness 归零（对象正在销毁）".into());
    }
    Ok(())
}

/// 狩猎评分（0..100 的连续分数）—— 游戏对**活体**也会算这个值，
/// 比 1~5 星更有分辨率，用来排序/细筛比星级好用。
pub fn hunt_rating(_s: &mut Session, sem: &Semantic, a: &Animal) -> Option<i32> {
    let f = sem.hunt_rating?;
    let lib = sem.claim_lib.as_ref()?;
    let line = invoke_line(Target::of(a), lib.addr, &f, "@0=target");
    let reply = rpc::send(&line)?;
    if !reply.starts_with("OK") {
        return None;
    }
    let buf = rpc::parse_ret(&reply)?;
    let v = rpc::u32_at(&buf, f.ret_off)? as i32;
    if (0..=1000).contains(&v) {
        Some(v)
    } else {
        None
    }
}

/// 给一只动物建"游戏原生追踪标记"。**一次调用**，不写任何字段。
///
/// 返回值是游戏建出来的 marker 对象指针（`AddTrackingMarker` 的返回参数），
/// 我们自己记一份账本，撤销时只撤自己建的。
pub fn add_tracking_marker(s: &mut Session, sem: &Semantic, a: &Animal) -> Result<usize, String> {
    let f = sem.add_tracking.ok_or("AddTrackingMarker 未解析")?;
    let ums = sem.user_markers.as_ref().ok_or("UserMarkerSystem 实例未找到")?;
    check_alive(s, a)?;
    let line = invoke_line(Target::of(a), ums.addr, &f, "@0=target");
    let reply = rpc::send_ok(&line)?;
    let buf = rpc::parse_ret(&reply).ok_or("回包里没有参数帧")?;
    // 返回参数是 ObjectProperty（8 字节指针）
    let ptr = buf
        .get(f.ret_off..f.ret_off + 8)
        .and_then(|s| s.try_into().ok())
        .map(|b: [u8; 8]| u64::from_le_bytes(b) as usize)
        .unwrap_or(0);
    if ptr > 0x10000 {
        Ok(ptr)
    } else {
        // 建成功但没返回指针：按成功处理，只是账本里记不到具体对象
        Ok(0)
    }
}

/// 给"这只动物所在的种群"建一个群标记（位置由游戏自己算成群的质心）。
pub fn add_group_marker(s: &mut Session, sem: &Semantic, a: &Animal) -> Result<usize, String> {
    let f = sem.add_group.ok_or("AddGroupTrackingMarker 未解析")?;
    let ums = sem.user_markers.as_ref().ok_or("UserMarkerSystem 实例未找到")?;
    check_alive(s, a)?;
    let line = invoke_line(Target::of(a), ums.addr, &f, &format!("@0=u32:{}", a.unique_id as u32));
    let reply = rpc::send_ok(&line)?;
    let buf = rpc::parse_ret(&reply).unwrap_or_default();
    let ptr = buf
        .get(f.ret_off..f.ret_off + 8)
        .and_then(|s| s.try_into().ok())
        .map(|b: [u8; 8]| u64::from_le_bytes(b) as usize)
        .unwrap_or(0);
    Ok(if ptr > 0x10000 { ptr } else { 0 })
}

/// 当前世界里**所有**标记的数量（含玩家自己的、其他 mod 的）。
/// 用 `MarkersWorldSubsystem.m_markers` 数组长度做客观计数 —— 验证"建标记是否真的生效"
/// 时这是最硬的证据，比看截图可靠。
/// 沿 `SuperStruct` 链找字段偏移。
///
/// 只读"自己这一层"的 `ChildProperties` 是拿不到父类字段的 ——
/// `BP_MarkersWorldSubsystem_C` 上根本没有 `m_markers`，它在原生父类里。
/// 这类"找不到就当成空数组"的静默失败最难查，所以单独抽一个能走链的函数。
pub fn find_field_deep(s: &mut Session, mut class: usize, name: &str) -> Option<usize> {
    let proc = s.engine.proc.clone();
    let mut depth = 0;
    while class != 0 && depth < 16 {
        depth += 1;
        if let Some(chain) = props::read_fields(&*proc, class, &mut s.names) {
            if let Some(f) = chain.fields.iter().find(|f| f.name == name) {
                if f.offset >= 0 {
                    return Some(f.offset as usize);
                }
            }
        }
        class = proc.read_ptr(class + crate::objects::OFF_SUPER).unwrap_or(0);
    }
    None
}

/// 描述一个 marker 对象：类名、挂载的 Actor、记录的经济 ID。
/// 这是"游戏真的把它挂在我要的那只动物身上"的唯一硬证据。
pub fn describe_marker(s: &mut Session, marker: usize) -> Option<(String, usize, i32)> {
    let proc = s.engine.proc.clone();
    let cls = proc.read_ptr(marker + OFF_CLASS)?;
    if cls == 0 {
        return None;
    }
    let cls_name = proc
        .read_u32(cls + OFF_NAME)
        .and_then(|c| s.names.decode(c))
        .unwrap_or_default();
    let parent = find_field_deep(s, cls, "m_attachParent")
        .and_then(|off| proc.read_ptr(marker + off))
        .unwrap_or(0);
    let uid = find_field_deep(s, cls, "TrackedEconomyID")
        .and_then(|off| proc.read_i32(marker + off))
        .unwrap_or(i32::MIN);
    Some((cls_name, parent, uid))
}

/// 世界里所有标记对象的指针（读 `m_markers` 数组）。
pub fn all_markers(s: &mut Session, sem: &Semantic) -> Vec<usize> {
    let Some(inst) = sem.markers_world.as_ref() else {
        return Vec::new();
    };
    let cls = inst.class;
    let proc = s.engine.proc.clone();
    let Some(off) = find_field_deep(s, cls, "m_markers") else {
        return Vec::new();
    };
    let base = inst.addr + off;
    let data = proc.read_ptr(base).unwrap_or(0);
    let num = proc.read_i32(base + 8).unwrap_or(0);
    if data == 0 || num <= 0 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(num.clamp(0, 4096) as usize);
    for i in 0..num.clamp(0, 4096) as usize {
        if let Some(p) = proc.read_ptr(data + i * 8) {
            if p > 0x10000 {
                out.push(p);
            }
        }
    }
    out
}

/// 按经济 ID 反查"挂着这只动物的标记"。
///
/// 这是账本的兜底：指针可能已失效（换图/重启/前面进程崩了），
/// 但只要标记还在渲染集合里，`TrackedEconomyID` 就还写着那只动物的 ID。
pub fn find_markers_by_uid(s: &mut Session, sem: &Semantic, uid: i32) -> Vec<usize> {
    let mut out = Vec::new();
    for m in all_markers(s, sem) {
        if let Some((_cls, _parent, tid)) = describe_marker(s, m) {
            if tid == uid {
                out.push(m);
            }
        }
    }
    out
}

/// 当前世界里**所有**标记的数量（含玩家自己的、其他 mod 的）。
pub fn marker_count(s: &mut Session, sem: &Semantic) -> Option<usize> {
    let inst = sem.markers_world.as_ref()?;
    let cls = inst.class;
    let proc = s.engine.proc.clone();
    let off = find_field_deep(s, cls, "m_markers")?;
    let base = inst.addr + off;
    let num = proc.read_i32(base + 8)?;
    Some(num.max(0) as usize)
}

/// 语义层缓存的实例是否还活着。
///
/// 世界重载（快速旅行、换图、读档）会重建所有 world subsystem 对象，
/// 我们缓存的地址全部作废。不校验就会出现："标记建不上、也不报错，
/// 因为调用打在了已销毁的对象上，被身份校验挡下来了"。
pub fn is_alive(s: &mut Session, sem: &Semantic) -> bool {
    let proc = s.engine.proc.clone();
    let check = |inst: Option<&Inst>| -> bool {
        match inst {
            None => true, // 本来就没解析到，不算失效
            Some(i) => {
                let Some(idx) = s.engine.objects.index_of(&*proc, i.addr) else {
                    return false;
                };
                let _ = idx;
                let cls = proc.read_ptr(i.addr + OFF_CLASS).unwrap_or(0);
                cls == i.class
            }
        }
    };
    check(sem.user_markers.as_ref()) && check(sem.markers_world.as_ref()) && check(sem.trophies.as_ref())
}

/// 当前"玩家自己追踪的动物"数量
pub fn tracked_count(s: &mut Session, sem: &Semantic) -> Option<i32> {
    let inst = sem.user_markers.as_ref()?;
    let off = find_field_deep(s, inst.class, "m_trackedAnimals")?;
    s.engine.proc.read_i32(inst.addr + off + 8)
}

/// 读/写「同时追踪上限」与「追踪距离」这两个 int/float 字段。
///
/// 游戏默认只允许同时追踪 **1** 只、距离 **400 m**；不改这两个值，
/// 第二只起 `AddTrackingMarker` 会直接返回空（不报错、不抛异常，只是不建）。
/// 这是最容易误判成"功能坏了"的地方，所以单独抽出来。
pub fn read_limits(s: &mut Session, sem: &Semantic) -> Option<(i32, f32)> {
    let ums = sem.user_markers.as_ref()?;
    let addr = ums.addr;
    let cls = ums.class;
    let proc = s.engine.proc.clone();
    let off_max = find_field_deep(s, cls, "m_maximumAnimalTrackingMarkersCount")?;
    let off_dist = find_field_deep(s, cls, "m_animalTrackingDistance")?;
    let max = proc.read_i32(addr + off_max)?;
    let dist = proc.read_f32(addr + off_dist)?;
    Some((max, dist))
}

/// 确保上限与距离够用。返回 (改前上限, 改前距离)；没变则返回 None。
pub fn ensure_limits(
    s: &mut Session,
    sem: &Semantic,
    want_max: i32,
    want_distance_cm: f32,
) -> Result<Option<(i32, f32)>, String> {
    let ums = sem.user_markers.as_ref().ok_or("UserMarkerSystem 实例未找到")?;
    let (idx, cls, addr) = (ums.index, ums.class, ums.addr);
    let before = read_limits(s, sem).ok_or("读不到追踪上限字段")?;

    let need_max = before.0 < want_max;
    // 距离允许留 5% 余量，避免边界抖动导致反复写
    let need_dist = before.1 + 1.0 < want_distance_cm;

    if need_max {
        rpc::send_ok(&format!(
            "SETFIELD {idx} {cls:X} {} m_maximumAnimalTrackingMarkersCount int {want_max}",
            i32::MIN
        ))?;
    }
    if need_dist {
        rpc::send_ok(&format!(
            "SETFIELD {idx} {cls:X} {} m_animalTrackingDistance float {}",
            i32::MIN,
            want_distance_cm.round() as i64
        ))?;
    }
    let _ = addr;
    if need_max || need_dist {
        Ok(Some(before))
    } else {
        Ok(None)
    }
}

/// 从游戏的"已追踪 ID"表里摘掉这些 ID（撤销之后必须做，否则同一只标不回来）。
pub fn trim_tracked(uids: &[i32]) -> Result<String, String> {
    if uids.is_empty() {
        return Ok(String::new());
    }
    let list = uids
        .iter()
        .map(|v| v.to_string())
        .collect::<Vec<_>>()
        .join(",");
    rpc::send_ok(&format!("TRIMTRACKED {list}"))
}

/// 撤销一个由 `AddTrackingMarker` 建的标记（需要 marker 指针）。
pub fn remove_user_marker(s: &mut Session, sem: &Semantic, marker: usize) -> Result<(), String> {
    let f = sem.remove_user_marker.ok_or("RemoveUserMarker 未解析")?;
    let ums = sem.user_markers.as_ref().ok_or("UserMarkerSystem 实例未找到")?;
    // 这里的 target 是 marker 自己：索引现场从对象表反查
    let Some(idx) = s.engine.objects.index_of(&*s.engine.proc, marker) else {
        return Ok(()); // 对象已经不在表里 = 已经被销毁，按成功处理
    };
    let cls = s.engine.proc.read_ptr(marker + OFF_CLASS).unwrap_or(0);
    if cls == 0 {
        return Ok(());
    }
    let line = format!(
        "INVOKE {idx} {cls:X} {} {:X} {:X} {} @0=target",
        i32::MIN,
        ums.addr,
        f.addr,
        f.parms_size
    );
    rpc::send_ok(&line)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// 手工标记通路（不碰 m_trackedAnimals）
// ---------------------------------------------------------------------------

/// 手工建标记所需的全部依赖
#[derive(Debug, Clone)]
pub struct MarkerDeps {
    pub cdo_idx: u32,
    pub cdo_cls: usize,
    pub cdo: usize,
    /// `DA_AnimalTrackingMarker` 数据资产对象
    pub asset: usize,
    pub create: FuncRef,
    /// `UCommonMarker::AttachToActor(AActor*)` —— **必须**走它，不能自己写 `m_attachParent`。
    ///
    /// 现场教训（2026-11-18 01:16 崩溃）：直接 `SETFIELD m_attachParent` 只是把字段改了，
    /// 游戏内部并没有登记"这个 marker 挂在这个 Actor 上"。Actor 被销毁时，游戏会循着
    /// 自己的登记表把 marker 的父指针清成 0；没登记的 marker 就被漏掉，父指针永久悬空。
    /// 之后游戏每帧做一次 `IsValid(父指针)`（读 `[ptr+0xC]` 拿 InternalIndex 再查
    /// GUObjectArray），读到已经释放的页就整进程崩 —— 五次崩溃全是这一条。
    pub attach: FuncRef,
    pub add: FuncRef,
    /// `MarkersWorldSubsystem::SetMarkerReplicates(marker, false)` ——
    /// 不调它，marker 会按"要复制给其他玩家"登记，本地渲染集合里等于半成品
    /// （对象在、`m_location` 一直是 0、地图上不画）。参考实现每建一个都调。
    pub set_replicates: Option<FuncRef>,
    /// `CommonMarker::SetLocation(FVector)` —— 把 marker 摆到世界坐标上。
    ///
    /// 不调它，`m_location` 永远是 `(0,0,0)`。`AttachToActor` 只登记父子关系，
    /// **不写位置**：现场对照过，游戏自己建的领地标记 `m_location` 是真实坐标，
    /// 我们建的追踪标记全 0，而 HUD 的 `Update Position` 会拿这个位置投影到屏幕 ——
    /// 0 就投影到世界原点，图标落在视野外，看起来就是"一个标记都没有"。
    pub set_location: Option<FuncRef>,
    /// `CommonMarker.m_location` 的字段偏移（读回位置，用于"位置为 0 就补写"的自愈）
    pub loc_off: Option<usize>,
    /// `BP_CommonMarker_C.m_iconVisible` 的字段偏移。
    ///
    /// 这是 HUD 图标真正的**显示开关**：`false` 时 `Has Hud Icon` 返回假，
    /// `WBP_UiElement_HUDMarker_Custom` 拿到的是空图，屏幕上看不到任何东西。
    /// 新建的 marker 这个字段默认是 `false`，只有游戏自己的距离更新逻辑才会把它
    /// 置真 —— 走手工通路建的标记没有人去置，所以必须自己写。
    pub icon_off: Option<usize>,
}

/// 解析手工通路依赖。
///
/// 为什么需要这条通路：`AddTrackingMarker` 会把动物登记进 `m_trackedAnimals`
/// （`docs/02` §8.1 实测：原生版 +1、手工通路 0）。当初是为了避开这条链
/// **可能**干扰动物分析才改走手工；"写表 → 分析出错"只有强相关、没做过 AB
/// 对照，属于推断不是定论（见 `docs/04-放开BP函数-方案.md` §5.1）。
/// 手工通路只做"造一个 marker + 挂到动物身上 + 塞进渲染集合"，
/// **完全不写追踪状态**——这正是 UE4SS 版 AnimalMap 用了很久的做法。
pub fn resolve_marker_deps(s: &mut Session) -> Option<MarkerDeps> {
    let cdo = find_cdo(s, "CommonMarker")?;
    let asset = find_asset(s, "DA_AnimalTrackingMarker")?;
    let create = find_func(s, "CreateMarkerFromAsset", "CommonMarker")?;
    let attach = find_func(s, "AttachToActor", "CommonMarker")?;
    let add = find_func(s, "AddMarker", "MarkersWorldSubsystem")?;
    let set_replicates = find_func(s, "SetMarkerReplicates", "MarkersWorldSubsystem");
    let set_location = find_func(s, "SetLocation", "CommonMarker");
    let loc_off = find_field_deep(s, cdo.class, "m_location");
    // `m_iconVisible` 不在原生 `UCommonMarker` 上，它是蓝图类 `BP_CommonMarker_C`
    // 自己加的字段 —— 用 CDO 的类去找会漏（属性链只往上走，不往下）。
    let icon_cls = s
        .buckets
        .class_name
        .iter()
        .find(|(_, n)| n.as_str() == "BP_CommonMarker_C")
        .map(|(c, _)| *c)
        .unwrap_or(cdo.class);
    // 优先蓝图类；万一这一版把字段挪回原生类，再退回 CDO 的类。
    // 不能只写第二个 `find_field_deep`：那会把上面的结果直接丢掉（曾因此
    // 让 `marker_icon_visible()` 恒为 None，tick 里的图标自愈永远不触发）。
    let icon_off = find_field_deep(s, icon_cls, "m_iconVisible")
        .or_else(|| find_field_deep(s, cdo.class, "m_iconVisible"));
    Some(MarkerDeps {
        cdo_idx: cdo.index,
        cdo_cls: cdo.class,
        cdo: cdo.addr,
        asset,
        create,
        attach,
        add,
        set_replicates,
        set_location,
        loc_off,
        icon_off,
    })
}

/// 找 `DA_*` 标记数据资产对象（名字里带目标串即可）
fn find_asset(s: &mut Session, need: &str) -> Option<usize> {
    let proc = s.engine.proc.clone();
    let mut found = None;
    for (&cls, list) in s.buckets.by_class.iter() {
        let cname = s.buckets.class_name.get(&cls).cloned().unwrap_or_default();
        if !cname.contains("Marker_DA") && !cname.contains("MarkerDA") {
            continue;
        }
        for &(_, obj) in list {
            if let Some(nm) = proc.read_u32(obj + OFF_NAME).and_then(|c| s.names.decode(c)) {
                if nm.contains(need) {
                    found = Some(obj);
                    break;
                }
            }
        }
        if found.is_some() {
            break;
        }
    }
    found
}

/// 手工建一个动物追踪标记，返回 marker 指针。
///
/// 步骤与 AnimalMap 一致：
///   ① CreateMarkerFromAsset(资产, 本地 PlayerController)  → 新 marker
///   ② AttachToActor(动物)                （**引擎/游戏自己的接口**，会登记父子关系）
///   ③ SETFIELD TrackedEconomyID = 经济 ID （地图/罗盘上显示哪只）
///   ④ AddMarker(marker, replicated=false) （进渲染集合；replicated=true 会破坏分析）
pub fn add_marker_manual(
    s: &mut Session,
    deps: &MarkerDeps,
    a: &Animal,
) -> Result<usize, String> {
    let pc = s
        .player
        .as_ref()
        .map(|p| p.controller)
        .ok_or("玩家未定位（换图/加载中）")?;

    check_alive(s, a)?;

    // ① 造 marker
    let line = format!(
        "INVOKE {} {:X} {} {:X} {:X} {} @0=obj:{:X} @8=obj:{:X}",
        deps.cdo_idx,
        deps.cdo_cls,
        i32::MIN,
        deps.cdo,
        deps.create.addr,
        deps.create.parms_size,
        deps.asset,
        pc
    );
    let reply = rpc::send_ok(&line)?;
    let buf = rpc::parse_ret(&reply).ok_or("CreateMarkerFromAsset 没有返回参数帧")?;
    let marker = buf
        .get(deps.create.ret_off..deps.create.ret_off + 8)
        .and_then(|s| s.try_into().ok())
        .map(|b: [u8; 8]| u64::from_le_bytes(b) as usize)
        .filter(|m| *m > 0x10000)
        .ok_or_else(|| format!("没拿到 marker 对象：{reply}"))?;

    let midx = s
        .engine
        .objects
        .index_of(&*s.engine.proc, marker)
        .ok_or("新 marker 不在对象表")?;
    let mcls = s.engine.proc.read_ptr(marker + OFF_CLASS).unwrap_or(0);
    if mcls == 0 {
        return Err("新 marker 类指针为空".into());
    }

    // ② 挂到动物。**必须调游戏的 AttachToActor**，不能自己写 `m_attachParent`：
    //    只有走过这个函数，游戏才会把 marker 登记进 Actor 的子标记表，Actor 被销毁时
    //    才会顺手把父指针清成 0。绕过它写字段，父指针就会永久悬空，游戏下一帧做
    //    `IsValid(父指针)` 时读已释放的页 —— 这正是 01:16 那次崩溃。
    if a.addr == 0 {
        return Err("动物地址为空".into());
    }
    // 接收者就是 marker 自己（等价于 Lua 的 `m:AttachToActor(actor)`）
    let line = format!(
        "INVOKE {midx} {mcls:X} {} {:X} {:X} {} @0=obj:{:X}",
        i32::MIN,
        marker,
        deps.attach.addr,
        deps.attach.parms_size,
        a.addr
    );
    if let Err(e) = rpc::send_ok(&line) {
        // 挂不上就把刚造的 marker 收掉，别留一个没人管的孤儿在渲染集合里
        let _ = remove_marker_native(s, marker);
        return Err(format!("AttachToActor 失败：{e}"));
    }

    // ②b 位置由 AttachToActor 负责，不要再调 SetLocation。
    //
    // 2026-11-30 实机对照：写 SetLocation 后图标全部叠在玩家脚下；去掉后
    // 图标正确跟随动物。原因是 HUD 世界标记按 Actor 的世界变换投影，而
    // SetLocation 只改 m_location 逻辑字段，跨进程调用反而干扰了投影。
    // UE4SS 的 WOTH2AnimalMap mod 也只靠 AttachToActor，从不写 SetLocation。
    // 保留 set_marker_location / marker_location 供诊断，但建标链路不再调用。
    let _ = a.loc;

    // ③ 经济 ID
    let line = format!(
        "SETFIELD {midx} {mcls:X} {} TrackedEconomyID int {}",
        i32::MIN,
        a.unique_id
    );
    rpc::send_ok(&line)?;

    // ④ 进渲染集合（replicated 必须 false）
    let mws = sem_instance_addr(s)?;

    // ④a **先点亮图标再入集合**：`m_iconVisible=false` 时 `Get Hud Icon` 返回空纹理，
    //     建出来的 widget 是个看不见的空框 —— 实测（2026-11-19）就是"一个标记都没有"。
    //     这是纯字段写（SETFIELD），不走 ProcessEvent，成本可以忽略。
    let _ = set_marker_icon_visible(s, marker, true);

    let line = format!(
        "INVOKE {midx} {mcls:X} {} {:X} {:X} {} @0=target @8=bool:0",
        i32::MIN,
        mws,
        deps.add.addr,
        deps.add.parms_size
    );
    rpc::send_ok(&line)?;

    // ⑤ 标记为"只在本机"。
    //
    // 参考实现建完就调 `ws:SetMarkerReplicates(m, false)`（注释：local to this player）。
    // 不调它，marker 会按"要复制给其他玩家"登记，本地 HUD 不认。
    // 失败不当致命错误：标记已经建好、也挂上了，只是显示问题，不该因此撤掉。
    if let Some(sr) = deps.set_replicates {
        let line = format!(
            "INVOKE {midx} {mcls:X} {} {:X} {:X} {} @0=target @8=bool:0",
            i32::MIN,
            mws,
            sr.addr,
            sr.parms_size
        );
        let _ = rpc::send_ok(&line);
    }
    Ok(marker)
}

/// 把 marker 摆到给定世界坐标（厘米）。
///
/// `CommonMarker::SetLocation(FVector)` 是游戏自己的接口；参数是 24 字节内联结构体，
/// 执行器用 `@0=vec:x,y,z` 填（见 `ipc::FillValue::Vec3`）。
pub fn set_marker_location(
    s: &mut Session,
    deps: &MarkerDeps,
    marker: usize,
    loc: [f64; 3],
) -> Result<(), String> {
    let sl = deps.set_location.ok_or("SetLocation 未解析")?;
    if marker < 0x10000 {
        return Err("marker 地址无效".into());
    }
    let idx = s
        .engine
        .objects
        .index_of(&*s.engine.proc, marker)
        .ok_or("marker 不在对象表")?;
    let cls = s.engine.proc.read_ptr(marker + OFF_CLASS).unwrap_or(0);
    if cls == 0 {
        return Err("marker 类指针为空".into());
    }
    rpc::send_ok(&format!(
        "INVOKE {idx} {cls:X} {} {:X} {:X} {} @0=vec:{},{},{}",
        i32::MIN, marker, sl.addr, sl.parms_size, loc[0], loc[1], loc[2]
    ))?;
    Ok(())
}

/// 打开 marker 的 HUD 图标。
///
/// `BP_CommonMarker_C.m_iconVisible` 是 `false` 时，`Get Hud Icon` 给空纹理，
/// `WBP_UiElement_HUDMarker_Custom` 就是个透明空框 —— 现象正是"标记都在，屏幕上一个都没有"。
/// 游戏自己建的标记由距离更新逻辑把它置真；手工通路没人管，必须自己写。
///
/// 这只是写一个 bool 字段（不走 ProcessEvent、不进游戏线程队列），所以每轮校对成本极低。
pub fn set_marker_icon_visible(s: &mut Session, marker: usize, visible: bool) -> Result<(), String> {
    if marker < 0x10000 {
        return Err("marker 地址无效".into());
    }
    let idx = s
        .engine
        .objects
        .index_of(&*s.engine.proc, marker)
        .ok_or("marker 不在对象表")?;
    let cls = s.engine.proc.read_ptr(marker + OFF_CLASS).unwrap_or(0);
    if cls == 0 {
        return Err("marker 类指针为空".into());
    }
    rpc::send_ok(&format!(
        "SETFIELD {idx} {cls:X} {} m_iconVisible bool {}",
        i32::MIN,
        visible as u8
    ))?;
    Ok(())
}

/// 读 marker 的 `m_iconVisible`。偏移解析不出来时返回 `None`（不猜）。
pub fn marker_icon_visible(s: &Session, deps: &MarkerDeps, marker: usize) -> Option<bool> {
    let off = deps.icon_off?;
    if marker < 0x10000 {
        return None;
    }
    s.engine.proc.read(marker + off, 1).map(|b| b[0] != 0)
}

/// 读 marker 当前的 `m_location`（厘米）。读不到就返回 `None`，不做猜测。
pub fn marker_location(s: &Session, deps: &MarkerDeps, marker: usize) -> Option<[f64; 3]> {
    let off = deps.loc_off?;
    if marker < 0x10000 {
        return None;
    }
    let b = s.engine.proc.read(marker + off, 24)?;
    let mut xyz = [0f64; 3];
    for (i, slot) in xyz.iter_mut().enumerate() {
        let raw: [u8; 8] = b[i * 8..i * 8 + 8].try_into().ok()?;
        *slot = f64::from_bits(u64::from_le_bytes(raw));
    }
    Some(xyz)
}

/// 把 marker 从渲染集合里摘掉（`MarkersWorldSubsystem::RemoveMarker`）。
///
/// 两条用途：
///   ① 刚造出来但没挂上时的收尾；
///   ② 动物死亡/被拾取后回收它的标记（此时动物已从采集列表消失，
///      但 marker 对象还留在 `m_markers` 里，图标会一直挂在原地）。
/// 与 `remove_user_marker` 的区别是不碰 `UserMarkerSystem` 的追踪状态 ——
/// 手工通路建的标记本来就没写追踪表，不需要走那条链。
pub fn remove_marker_native(s: &mut Session, marker: usize) -> Result<(), String> {
    let Some(f) = find_func(s, "RemoveMarker", "MarkersWorldSubsystem") else {
        return Err("RemoveMarker 未解析".into());
    };
    let ws = sem_instance_addr(s)?;
    let idx = s
        .engine
        .objects
        .index_of(&*s.engine.proc, marker)
        .ok_or("marker 不在对象表")?;
    let cls = s.engine.proc.read_ptr(marker + OFF_CLASS).unwrap_or(0);
    if cls == 0 {
        return Ok(());
    }
    rpc::send_ok(&format!(
        "INVOKE {idx} {cls:X} {} {:X} {:X} {} @0=target",
        i32::MIN,
        ws,
        f.addr,
        f.parms_size
    ))?;
    Ok(())
}

/// 取 MarkersWorldSubsystem 实例地址（手工通路的接收者）
fn sem_instance_addr(s: &mut Session) -> Result<usize, String> {
    // 首选 HUD 标记页正在用的那个：标记只有进它的 `m_markers`，屏幕上才会出图标。
    if let Some(a) = hud_marker_subsystem(s) {
        return Ok(a);
    }
    // 由调用方保证已解析；这里只从对象表找一个活实例
    let base = s
        .buckets
        .find_class("MarkersWorldSubsystem")
        .into_iter()
        .next()
        .ok_or("找不到 MarkersWorldSubsystem")?;
    let mut cands: Vec<usize> = s
        .buckets
        .derived_classes_cached(&*s.engine.proc, base)
        .into_iter()
        .collect();
    cands.sort_unstable();
    for cls in cands {
        if let Some(list) = s.buckets.by_class.get(&cls) {
            for &(_, obj) in list {
                let nm = s
                    .engine
                    .proc
                    .read_u32(obj + OFF_NAME)
                    .and_then(|c| s.names.decode(c))
                    .unwrap_or_default();
                if !nm.starts_with("Default__") {
                    return Ok(obj);
                }
            }
        }
    }
    Err("找不到 MarkersWorldSubsystem 活实例".into())
}
