//! 界面数据模型。
//!
//! 数据源：从游戏进程只读采集的真实数据（collector::snapshot）。
//! 读不到数据时返回空列表，不显示任何非真实的动物。
//! 本文件是纯数据层，不含任何 UI 渲染代码。

use crate::collector;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Gender {
    Male,
    Female,
}

impl Gender {
    pub fn symbol(self) -> &'static str {
        match self {
            Gender::Male => "♂",
            Gender::Female => "♀",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Young,
    Adult,
    Old,
}

impl Stage {
    pub fn label(self) -> &'static str {
        match self {
            Stage::Young => "幼年",
            Stage::Adult => "成年",
            Stage::Old => "老年",
        }
    }
}

#[derive(Clone)]
pub struct Species {
    pub name: String,
    pub icon: &'static str,
    pub count: u32,
}

#[derive(Clone, Copy)]
pub struct Animal {
    /// 跨帧稳定身份（刷新时用来保留勾选/标记状态），不显示
    pub id: i64,
    pub species: usize,
    pub gender: Gender,
    pub age: u32,
    /// 亚种寿命上限；0 = 未读到
    pub max_age: u32,
    /// 健康度 = 体质水平 fitness（0..100，一位小数）
    pub fitness: f32,
    pub stage: Stage,
    pub trophies: u8,
    pub distance: u32,
    pub marked: bool,
    pub checked: bool,
}

/// 官方动物本地化表（游戏导出 AnimalsRelease.json），只加载一次。
fn animal_localization() -> Option<&'static serde_json::Value> {
    use std::sync::OnceLock;
    static TABLE: OnceLock<Option<serde_json::Value>> = OnceLock::new();
    TABLE
        .get_or_init(|| {
            let mut paths = Vec::new();
            if let Ok(exe) = std::env::current_exe() {
                if let Some(dir) = exe.parent() {
                    paths.push(dir.join("language").join("animals_zh-Hans.json"));
                }
            }
            if let Ok(dir) = std::env::current_dir() {
                paths.push(dir.join("language").join("animals_zh-Hans.json"));
            }
            paths
                .into_iter()
                .find_map(|p| std::fs::read_to_string(p).ok())
                .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        })
        .as_ref()
}

/// 按物种键（拉丁名）查官方中文名；未命中返回拉丁名本身。
fn animal_name(key: &str) -> String {
    let upper = key.to_uppercase();
    if let Some(table) = animal_localization() {
        if let Some(st) = table.get("ST_Animals") {
            // 亚种优先（游戏里都是具体亚种）
            for prefix in ["KEY_ANIMALS_SUBSPECIES_", "KEY_ANIMALS_SPECIES_"] {
                let full = format!("{}{}_NAME", prefix, upper);
                if let Some(name) = st.get(&full).and_then(serde_json::Value::as_str) {
                    return name.to_string();
                }
            }
        }
    }
    key.to_string()
}

/// 从蓝图类名提取物种键：`BP_Hippopotamus..._F_C` → `Hippopotamus...`（去 BP_/_性别/_C）。
fn species_key(class_name: &str) -> String {
    let mut s = class_name;
    if let Some(rest) = s.strip_prefix("BP_") {
        s = rest;
    }
    if let Some(rest) = s.strip_suffix("_C") {
        s = rest;
    }
    for suffix in ["_M", "_F", "_U"] {
        if let Some(rest) = s.strip_suffix(suffix) {
            s = rest;
            break;
        }
    }
    s.to_string()
}

/// 物流用图标：按拉丁片段匹配已有贴图，未匹配给通用占位。
fn icon_for(class_name: &str) -> &'static str {
    const ICONS: &[(&str, &str)] = &[
        ("OdocoileusVirginianus", "animals/species_OdocoileusVirginianusBorealis.png"),
        ("OdocoileusHemionus", "animals/species_OdocoileusHemionusHemionus.png"),
        ("UrsusArctos", "animals/species_UrsusArctosHorribilis.png"),
        ("CanisLupus", "animals/species_CanisLupusOccidentalis.png"),
        ("Vulpes", "animals/species_CanisLupusOccidentalis.png"),
        ("Meleagris", "animals/species_MeleagrisGallopavoSilvestris.png"),
        ("SusScrofa", "animals/species_SusScrofaScrofa.png"),
        ("Lepus", "animals/species_LepusAmericanusAmericanus.png"),
        ("Lagopus", "animals/species_LagopusLeucura.png"),
    ];
    for &(latin, icon) in ICONS {
        if class_name.contains(latin) {
            return icon;
        }
    }
    "animals/species_OdocoileusVirginianusBorealis.png"
}

fn stage_from_age(age: u32, max_age: u32) -> Stage {
    if max_age == 0 {
        if age <= 3 {
            Stage::Young
        } else if age >= 25 {
            Stage::Old
        } else {
            Stage::Adult
        }
    } else if age * 5 <= max_age {
        Stage::Young
    } else if age * 4 >= max_age * 3 {
        Stage::Old
    } else {
        Stage::Adult
    }
}

/// 年龄列文本：读到寿命上限时显示 `age/max`，否则只显示年龄。
pub fn fmt_age(age: u32, max_age: u32) -> String {
    if max_age > 0 {
        format!("{age}/{max_age}")
    } else {
        age.to_string()
    }
}

/// 健康度 = 动物的 fitness（体质水平），与受伤/血量无关。
/// 共享内存 fitness 0..1 → 0..100（保留一位小数）；读不到（-1）给 0。
fn fitness_value(fitness: f32) -> f32 {
    if (0.0..=1.0).contains(&fitness) {
        // 保留一位小数（fitness 是 0..1，乘 100 后截断到 0.1）
        (fitness * 1000.0).round() / 10.0
    } else {
        0.0
    }
}

/// 从快照构建物种表 + 动物列表。None = 无有效采集数据（调用方显示空列表）。
fn from_snapshot() -> Option<(Vec<Species>, Vec<Animal>)> {
    let snap = collector::snapshot();
    if !snap.ready || snap.animals.is_empty() {
        return None;
    }

    // 按物种键聚合，得到稳定索引。
    let mut keys: Vec<String> = Vec::new();
    let mut counts: Vec<u32> = Vec::new();
    let mut icons: Vec<&'static str> = Vec::new();
    let mut names: Vec<String> = Vec::new();
    for row in &snap.animals {
        // 默认排除玩家猎犬（它不是狩猎目标）
        if row.class_name.contains("Foxhound") {
            continue;
        }
        let key = species_key(&row.class_name);
        match keys.iter().position(|k| k == &key) {
            Some(i) => counts[i] += 1,
            None => {
                names.push(animal_name(&key));
                icons.push(icon_for(&row.class_name));
                keys.push(key);
                counts.push(1);
            }
        }
    }

    let species: Vec<Species> = names
        .into_iter()
        .zip(counts.iter().copied())
        .zip(icons.iter().copied())
        .map(|((name, count), icon)| Species { name, icon, count })
        .collect();

    let mut animals = Vec::with_capacity(snap.animals.len());
    for row in &snap.animals {
        if row.class_name.contains("Foxhound") {
            continue;
        }
        let key = species_key(&row.class_name);
        let species_ix = keys.iter().position(|k| k == &key).unwrap_or(0);
        let gender = match row.gender {
            1 => Gender::Male,
            2 => Gender::Female,
            // 未知（猎犬/幼崽）默认雄：界面只支持雌雄两态
            _ => Gender::Male,
        };
        animals.push(Animal {
            id: row.id,
            species: species_ix,
            gender,
            age: row.age,
            max_age: row.max_age,
            fitness: fitness_value(row.fitness),
            stage: stage_from_age(row.age, row.max_age),
            // 星级来自执行器调游戏的 `GetTrophyRating`；未注入/未问到为 0
            trophies: row.stars,
            distance: row.distance.max(0.0) as u32,
            marked: row.marked,
            checked: false,
        });
    }
    Some((species, animals))
}

pub fn species() -> Vec<Species> {
    from_snapshot().map(|(s, _)| s).unwrap_or_default()
}

pub fn animals() -> Vec<Animal> {
    from_snapshot().map(|(_, a)| a).unwrap_or_default()
}
