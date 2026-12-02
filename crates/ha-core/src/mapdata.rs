//! 当前地图的**完整**物种清单 —— 不依赖"动物有没有被加载"。
//!
//! ## 为什么需要它
//!
//! 左栏原来按 `s.animals`（已加载的个体）聚合，于是列表长度随流式加载变化：
//! 刚换图时只有身边三四种，跑一段才慢慢长齐。用户对着游戏地图一比就觉得
//! "物种数量对不上"——数字本身没错，错的是**口径**：那是"加载了多少种"，
//! 不是"这张图有哪些种"。
//!
//! ## 数据从哪来
//!
//! 游戏按地图维护一份兽群管理对象 `BP_HerdManagement_<地图>_WS_C`，里面有
//! `mEcosystems`（地图 → 生态区）。每个生态区实例上挂着 `mHerdAnimalSubspecies`
//! （生态区 → 亚种），键就是 `Animals.Subspecies.<拉丁名>` 的 FGameplayTag。
//! 把整张图的生态区并起来，就是这张图的物种清单。
//!
//! 全程只读对象内存，不调任何游戏函数，换图时清零重扫即可。
//!
//! ## 为什么不用现成的 TMap 解析
//!
//! 引擎的 TSet/TMap 在内存里是"稀疏数组 + 稠密元素"，元素间距 = `sizeof(TPair)
//! + 8`。这里两个表都是 `FName → 对象指针`，元素 0x18 字节；但为了不把某个
//! 版本的间距写死，读的时候会在几个候选间距里按"键能解出预期前缀"投票选一个。

use std::collections::BTreeMap;

use crate::mem::MemoryReader;
use crate::objects::OFF_NAME;
use crate::props;
use crate::session::Session;

/// TPair<FName, UObject*> 的候选间距（含 8 字节哈希簿记）
const PAIR_STRIDES: [usize; 3] = [0x18, 0x20, 0x10];
/// 单张表最多读多少项（异常值兜底，避免野指针扫穿内存）
const MAX_ENTRIES: i32 = 512;
const SUPER_MAX: usize = 8;

/// 本图的一个物种（键 / 中文名 / 拉丁名 / 英文名）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpeciesEntry {
    pub key: String,
    pub name: String,
    pub latin: String,
    pub en: String,
}

#[derive(Debug, Clone, Default)]
pub struct MapData {
    /// 世界对象名（`Map02`）
    pub map_name: String,
    /// 本图的物种（已去重、按物种键排序）
    pub species: Vec<SpeciesEntry>,
    /// 一句话说明，进日志用
    pub note: String,
}

/// 扫当前地图的物种清单。找不到就返回空列表（上层退化成"只显示已加载的"）。
pub fn scan(s: &mut Session) -> MapData {
    let proc = s.engine.proc.clone();
    let map = map_name(s);
    let mut out = MapData {
        map_name: map.clone(),
        ..Default::default()
    };
    if map.is_empty() {
        out.note = "世界名拿不到（玩家未定位？）".into();
        return out;
    }

    // 1. 这张图的兽群管理对象
    let want = format!("BP_HerdManagement_{map}_WS_C");
    let class = s
        .buckets
        .class_name
        .iter()
        .find(|(_, n)| n.as_str() == want)
        .or_else(|| {
            s.buckets
                .class_name
                .iter()
                .find(|(_, n)| n.as_str() == "BP_HerdManagement_WS_C")
        })
        .map(|(c, _)| *c);
    let Some(class) = class else {
        out.note = format!("没有兽群管理类（{want}）");
        return out;
    };
    let Some(mgmt) = first_instance(s, class) else {
        out.note = format!("{want} 只有 CDO，这张图还没初始化");
        return out;
    };

    // 2. 生态区表：FName(生态区 tag) → 生态区实例
    let mut tags = BTreeMap::new();
    if let Some(off) = field_offset(s, class, "mEcosystems") {
        for (tag, ptr) in read_tag_map(s, mgmt, off, "HerdManagement.") {
            if !tag.contains(&map) {
                continue; // 别的图的生态区（Hub 之类）
            }
            // 3. 生态区 → 亚种
            if ptr < 0x10000 {
                continue;
            }
            let ec = ptr;
            let ecls = proc.read_ptr(ec + crate::objects::OFF_CLASS).unwrap_or(0);
            if ecls == 0 {
                continue;
            }
            if let Some(soff) = field_offset(s, ecls, "mHerdAnimalSubspecies") {
                for (sub, _) in read_tag_map(s, ec, soff, "Animals.Subspecies.") {
                    let code = sub.rsplit('.').next().unwrap_or(&sub).to_string();
                    let n = crate::species::resolve(&code, "");
                    tags.insert(
                        n.key.clone(),
                        SpeciesEntry { key: n.key, name: n.name, latin: n.latin, en: n.en },
                    );
                }
            }
        }
    }

    // 4. 兜底：本图自带的"亚种 → 数据"表（只有少数几个，但聊胜于无）
    if tags.is_empty() {
        if let Some(off) = field_offset(s, class, "mAnimalSubspeciesMapData") {
            for (sub, _) in read_tag_map(s, mgmt, off, "Animals.Subspecies.") {
                let code = sub.rsplit('.').next().unwrap_or(&sub).to_string();
                let n = crate::species::resolve(&code, "");
                tags.insert(
                    n.key.clone(),
                    SpeciesEntry { key: n.key, name: n.name, latin: n.latin, en: n.en },
                );
            }
        }
    }

    out.species = tags.into_values().collect();
    out.note = if out.species.is_empty() {
        "兽群管理对象里没读到物种标签".into()
    } else {
        format!("{} {} 种物种", map, out.species.len())
    };
    out
}

/// 当前世界对象名（`Map02`）。玩家 pawn → PersistentLevel → World → 包。
/// 当前世界的 `UWorld` 对象地址（`pawn → Outer → PersistentLevel → Outer → World`）。
///
/// 这是判断「换图 / 快速旅行 / 读档」最硬的凭据：世界级子系统、全部动物、
/// 全部 marker 都挂在它下面，换世界必然换这个指针。
///
/// 为什么不用"活体数骤降一半"当判据：那个信号会被作息、兽群刷新、玩家跑出加载半径
/// 一起触发，实测出现过连续几十轮"世界正在卸载，本轮不写"，标记就停更了。
/// 反过来，读不到世界时**必须放行**（返回 `None`）而不是当成"世界变了"——
/// 参考实现 AnimalMap 的 v2.3 就是这么修的：一刀切拒绝会让整张图什么都不画。
pub fn world_addr(s: &Session) -> Option<usize> {
    let p = s.player.as_ref()?;
    if p.pawn < 0x10000 {
        return None;
    }
    let level = s.engine.proc.read_ptr(p.pawn + 0x20)?;
    if level < 0x10000 {
        return None;
    }
    let world = s.engine.proc.read_ptr(level + 0x20)?;
    (world > 0x10000).then_some(world)
}

/// 当前地图名（World 对象名，`Map02` 这种）。
pub fn map_name(s: &mut Session) -> String {
    let Some(world) = world_addr(s) else {
        return String::new();
    };
    // World 的名字有两种：对象名（Map02）或类名（World）。取到对象名即可
    s.engine
        .proc
        .read_u32(world + OFF_NAME)
        .and_then(|i| s.names.decode(i))
        .unwrap_or_default()
}

/// 找一个类第一个"真实例"（跳过 `Default__`）。
fn first_instance(s: &mut Session, class: usize) -> Option<usize> {
    let proc = s.engine.proc.clone();
    let list = s.buckets.by_class.get(&class)?.clone();
    for (_, addr) in list {
        let name = proc
            .read_u32(addr + OFF_NAME)
            .and_then(|i| s.names.decode(i))
            .unwrap_or_default();
        if !name.starts_with("Default__") {
            return Some(addr);
        }
    }
    None
}

/// 字段偏移：属性可能定义在父类上（BP 子类的属性链里只有自己新加的），
/// 所以沿 `SuperStruct` 往上找 —— 和 `m_maxAge` 踩过的坑是同一个。
fn field_offset(s: &mut Session, class: usize, want: &str) -> Option<usize> {
    let proc = s.engine.proc.clone();
    let mut cur = class;
    for _ in 0..SUPER_MAX {
        if cur == 0 {
            break;
        }
        if let Some(chain) = props::read_fields(&*proc, cur, &mut s.names) {
            if let Some(f) = chain.fields.iter().find(|f| f.name == want) {
                if f.offset > 0 {
                    return Some(f.offset as usize);
                }
            }
        }
        cur = proc.read_ptr(cur + crate::objects::OFF_SUPER).unwrap_or(0);
    }
    None
}

/// 读一张 `FName → 对象指针` 的表，返回 (tag, 指针)。
///
/// 元素间距按"键解出来是不是预期前缀"投票：取命中率最高且全中的那个，
/// 一个都不中就当这张表结构不认识，返回空 —— 不猜着往下读。
fn read_tag_map(
    s: &mut Session,
    obj: usize,
    off: usize,
    prefix: &str,
) -> Vec<(String, usize)> {
    let proc = s.engine.proc.clone();
    let base = obj + off;
    let data = proc.read_ptr(base).unwrap_or(0);
    let num = proc.read_i32(base + 8).unwrap_or(0).clamp(0, MAX_ENTRIES) as usize;
    if data < 0x10000 || num == 0 {
        return Vec::new();
    }

    let mut best: Vec<(String, usize)> = Vec::new();
    for stride in PAIR_STRIDES {
        let mut got = Vec::with_capacity(num);
        let mut bad = 0usize;
        for i in 0..num {
            let e = data + i * stride;
            let key = proc.read_u32(e).unwrap_or(0);
            let val = proc.read_ptr(e + 8).unwrap_or(0);
            match s.names.decode(key) {
                Some(name) if name.starts_with(prefix) && val > 0x10000 => {
                    got.push((name, val));
                }
                _ => bad += 1,
            }
        }
        if got.len() == num {
            return got;
        }
        if got.len() > best.len() && bad < num {
            best = got;
        }
    }
    best
}

#[cfg(test)]
mod tests {

    #[test]
    fn subspecies_tag_maps_to_species() {
        // 生态区表里的键是完整 tag，物种表按拉丁名匹配，先取末段
        let tag = "Animals.Subspecies.PantheraLeoMelanochaita";
        let code = tag.rsplit('.').next().unwrap();
        assert_eq!(crate::species::name_of(code, ""), "狮");
        assert_eq!(crate::species::key_of(code, ""), "lion");
    }

    #[test]
    fn unknown_subspecies_still_gets_a_name() {
        let code = "LynxCanadensisCanadensis";
        // 表里没有：不许瞎猜中文名，退回拉丁名
        assert_eq!(crate::species::name_of(code, ""), "Lynx canadensis canadensis");
    }
}
