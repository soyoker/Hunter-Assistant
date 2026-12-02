//! 配置与开关 —— **一切默认关闭**。
//!
//! 设计约束（来自需求）：默认情况下任何功能都不启用，打开对应开关才启用。
//! 所以这里所有 `bool` 字段的 `Default` 必须是 `false`，且
//! `enabled`（总闸）与 `allow_writes`（写闸）互相独立：
//!   总闸关 → 连定位都不做；总闸开但写闸关 → 只读观察，调用类功能全部不可用。
//!
//! 持久化：`%LOCALAPPDATA%\hunter-assistant\config.ini`，扁平 `key=value`。
//! 未知键直接忽略（向前兼容），缺失键取默认值（向后兼容）。

use std::collections::BTreeMap;
use std::path::PathBuf;

fn config_path() -> PathBuf {
    let base = std::env::var("LOCALAPPDATA").unwrap_or_else(|_| ".".into());
    PathBuf::from(base).join("hunter-assistant").join("config.ini")
}

/// 性别筛选：`_U_`（未定/未成年）单独一档，**不并进男/女**。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SexFilter {
    pub male: bool,
    pub female: bool,
    /// 只在这两项都放开时才保留 `_U_` 个体
    pub unknown: bool,
}

impl Default for SexFilter {
    fn default() -> Self {
        // 默认三档全开 = 不过滤
        Self { male: true, female: true, unknown: true }
    }
}

/// 毛色筛选
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum CoatFilter {
    /// 不限
    #[default]
    Any,
    /// 只要常规毛色
    Regular,
    /// 只要异色（Albino / Melanistic / Leucistic / Piebald）
    Anomaly,
    /// 指定毛色（`Albino` 等，比较时忽略大小写）
    Named(String),
}

impl CoatFilter {
    pub fn to_key(&self) -> String {
        match self {
            CoatFilter::Any => "any".into(),
            CoatFilter::Regular => "regular".into(),
            CoatFilter::Anomaly => "anomaly".into(),
            CoatFilter::Named(s) => format!("name:{s}"),
        }
    }

    pub fn from_key(s: &str) -> Self {
        match s {
            "regular" => CoatFilter::Regular,
            "anomaly" => CoatFilter::Anomaly,
            "any" | "" => CoatFilter::Any,
            other => match other.strip_prefix("name:") {
                Some(n) => CoatFilter::Named(n.to_string()),
                None => CoatFilter::Any,
            },
        }
    }
}

#[derive(Debug, Clone)]
pub struct Settings {
    // ---- 闸门（默认全关）----
    /// 总开关：关 = 不定位、不扫描、不挂钩子
    pub enabled: bool,
    /// 写权限：允许调用游戏函数 / 写两个 int 字段
    pub allow_writes: bool,

    // ---- 功能开关（默认全关）----
    /// 实时标记（近距单只）
    pub mark_enabled: bool,
    /// 种群聚合（远距只留一个物种标记）
    pub aggregate_enabled: bool,
    /// 检测到游戏里没有执行器时自动注入（仅在 enabled + allow_writes + mark_enabled 同时成立时生效）
    pub auto_inject: bool,
    /// 退出助手前把本工具建的标记撤掉（默认开）。
    /// 关掉 = 标记留在世界里（比如想先关助手、再按标记跑图）；
    /// 进程被强杀/崩溃时来不及做，剩下的由下次启动的账本清理兜底。
    pub clear_on_exit: bool,

    // ---- 范围 ----
    /// 显示半径（米）。0 = 不限（用实测最远加载距离）
    pub radius_m: f64,
    /// 聚合阈值（米）：此距离以外参与种群聚合。0 = 与 radius 相同（不聚合）
    pub near_m: f64,
    /// 标记数量上限（防掉帧的硬上限）
    pub max_markers: usize,

    // ---- 过滤条件 ----
    /// 物种白名单：**物种键**（`mule_deer`，不分性别）→ 是否显示。缺省视为显示。
    /// 键由 `species::key_of` 归一化，界面上的勾选、这里存的值、过滤器查的键
    /// 是同一套规则 —— 任何一处改了都会三处同步，不会出现"勾了没反应"。
    pub species_on: BTreeMap<String, bool>,
    pub sex: SexFilter,
    /// 年龄类白名单：类别 key（如 `Mature`）→ 是否显示。缺省视为显示。
    pub age_on: BTreeMap<String, bool>,
    /// 健康度区间（百分比 0..100）
    pub min_fitness: f64,
    pub max_fitness: f64,
    /// 稀有度：索引 0..=3（常规/优良/神话/非典型）
    pub rarity_on: [bool; 4],
    pub coat: CoatFilter,
    /// 奖杯星级下限（0 = 不限）
    pub min_stars: u8,
    /// 排除猎犬等同伴动物
    pub exclude_companions: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: false,
            allow_writes: false,
            mark_enabled: false,
            aggregate_enabled: false,
            auto_inject: true,
            clear_on_exit: true,
            radius_m: 400.0,
            near_m: 400.0,
            max_markers: 120,
            species_on: BTreeMap::new(),
            sex: SexFilter::default(),
            age_on: BTreeMap::new(),
            min_fitness: 0.0,
            max_fitness: 100.0,
            rarity_on: [true; 4],
            coat: CoatFilter::Any,
            min_stars: 0,
            exclude_companions: true,
        }
    }
}

impl Settings {
    pub fn path() -> PathBuf {
        config_path()
    }

    pub fn load() -> Settings {
        let Ok(text) = std::fs::read_to_string(config_path()) else {
            return Settings::default();
        };
        Settings::parse(&text)
    }

    /// 解析配置文本（与 `load` 同口，单独抽出来是为了能单测）
    pub fn parse(text: &str) -> Settings {
        let mut s = Settings::default();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            let (k, v) = (k.trim(), v.trim());
            match k {
                "enabled" => s.enabled = truthy(v),
                "allow_writes" => s.allow_writes = truthy(v),
                "mark_enabled" => s.mark_enabled = truthy(v),
                "aggregate_enabled" => s.aggregate_enabled = truthy(v),
                "auto_inject" => s.auto_inject = truthy(v),
                "clear_on_exit" => s.clear_on_exit = truthy(v),
                "radius_m" => s.radius_m = v.parse().unwrap_or(s.radius_m),
                "near_m" => s.near_m = v.parse().unwrap_or(s.near_m),
                "max_markers" => s.max_markers = v.parse().unwrap_or(s.max_markers),
                "sex_male" => s.sex.male = truthy(v),
                "sex_female" => s.sex.female = truthy(v),
                "sex_unknown" => s.sex.unknown = truthy(v),
                "min_fitness" => s.min_fitness = v.parse().unwrap_or(s.min_fitness),
                "max_fitness" => s.max_fitness = v.parse().unwrap_or(s.max_fitness),
                "coat" => s.coat = CoatFilter::from_key(v),
                "min_stars" => s.min_stars = v.parse().unwrap_or(s.min_stars),
                "exclude_companions" => s.exclude_companions = truthy(v),
                "rarity" => {
                    // 形如 1110
                    for (i, ch) in v.chars().take(4).enumerate() {
                        s.rarity_on[i] = ch == '1';
                    }
                }
                _ => {
                    if let Some(name) = k.strip_prefix("species.") {
                        // 旧版这里存的是带性别的类名（`BP_X_M_C` / `X_M`），
                        // 归一化成物种键再收，老配置不会因为改名而失效
                        s.species_on
                            .insert(crate::species::key_of(name, ""), truthy(v));
                    } else if let Some(name) = k.strip_prefix("age.") {
                        // 旧版这里存的是中文显示名（幼年/成熟），而过滤查的是
                        // 游戏原生 key（Young/Adult/Mature）—— 归一化回去，
                        // 否则老配置里的勾选永远不生效
                        let key = crate::filter::age_class_key_from_label(name)
                            .unwrap_or(name)
                            .to_string();
                        s.age_on.insert(key, truthy(v));
                    }
                }
            }
        }
        s
    }

    pub fn save(&self) -> std::io::Result<()> {
        let p = config_path();
        if let Some(dir) = p.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut out = String::from("# 猎人之路 2 助手配置\n# 所有开关默认关闭；enabled 与 allow_writes 是两道独立闸门\n");
        out.push_str(&format!("enabled={}\n", self.enabled as u8));
        out.push_str(&format!("allow_writes={}\n", self.allow_writes as u8));
        out.push_str(&format!("mark_enabled={}\n", self.mark_enabled as u8));
        out.push_str(&format!("aggregate_enabled={}\n", self.aggregate_enabled as u8));
        out.push_str(&format!("auto_inject={}\n", self.auto_inject as u8));
        out.push_str(&format!("clear_on_exit={}\n", self.clear_on_exit as u8));
        out.push_str(&format!("radius_m={}\n", self.radius_m));
        out.push_str(&format!("near_m={}\n", self.near_m));
        out.push_str(&format!("max_markers={}\n", self.max_markers));
        out.push_str(&format!("sex_male={}\n", self.sex.male as u8));
        out.push_str(&format!("sex_female={}\n", self.sex.female as u8));
        out.push_str(&format!("sex_unknown={}\n", self.sex.unknown as u8));
        out.push_str(&format!("min_fitness={}\n", self.min_fitness));
        out.push_str(&format!("max_fitness={}\n", self.max_fitness));
        out.push_str(&format!("coat={}\n", self.coat.to_key()));
        out.push_str(&format!("min_stars={}\n", self.min_stars));
        out.push_str(&format!("exclude_companions={}\n", self.exclude_companions as u8));
        let r: String = self.rarity_on.iter().map(|b| if *b { '1' } else { '0' }).collect();
        out.push_str(&format!("rarity={r}\n"));
        for (k, v) in &self.species_on {
            out.push_str(&format!("species.{k}={}\n", *v as u8));
        }
        for (k, v) in &self.age_on {
            out.push_str(&format!("age.{k}={}\n", *v as u8));
        }
        std::fs::write(p, out)
    }

    /// 供 UI / 日志显示的一句话摘要（说清"现在是哪个档位"）
    pub fn describe(&self) -> String {
        let gate = match (self.enabled, self.allow_writes) {
            (false, _) => "总闸关闭",
            (true, false) => "只读",
            (true, true) => "可写",
        };
        let feat = match (self.mark_enabled, self.aggregate_enabled) {
            (false, false) => "功能未启用",
            (true, false) => "标记",
            (false, true) => "聚合",
            (true, true) => "标记+聚合",
        };
        format!("{gate} · {feat} · 半径 {:.0}m", self.radius_m)
    }

    /// 显示半径的生效值：0 表示"用实测最远距离"
    pub fn effective_radius(&self, max_loaded_m: f64) -> f64 {
        if self.radius_m <= 0.0 {
            max_loaded_m
        } else {
            self.radius_m
        }
    }

    /// 聚合阈值的生效值：未开聚合时返回 f64::INFINITY（全部单独标）
    pub fn effective_near(&self) -> f64 {
        if !self.aggregate_enabled {
            return f64::INFINITY;
        }
        if self.near_m <= 0.0 {
            return self.radius_m.max(0.0);
        }
        self.near_m
    }
}

fn truthy(v: &str) -> bool {
    matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_all_off() {
        let s = Settings::default();
        assert!(!s.enabled, "总闸必须默认关");
        assert!(!s.allow_writes, "写闸必须默认关");
        assert!(!s.mark_enabled, "标记必须默认关");
        assert!(!s.aggregate_enabled, "聚合必须默认关");
        assert!(s.auto_inject, "自动注入默认开：否则游戏重启后用户会以为工具坏了");
        assert!(s.clear_on_exit, "退出默认要把标记收掉：助手退了、图标还挂在地图上很费解");
        assert_eq!(s.radius_m, 400.0);
    }

    #[test]
    fn old_chinese_age_keys_are_migrated() {
        // 早期版本把中文显示名写进 `age.` —— 过滤查的是游戏原生 key，
        // 不迁移回来等于勾选从未生效
        let s = Settings::parse("age.成熟=0\nage.幼年=1\nage.Mature=0");
        assert_eq!(s.age_on.get("Mature"), Some(&false));
        assert_eq!(s.age_on.get("Young"), Some(&true));
        assert!(!s.age_on.contains_key("成熟"), "中文键必须被换掉，不能残留");
        // "老年"和"成熟"是同一档（游戏三档里的第三档 Mature），不能指向不存在的 Old
        let s2 = Settings::parse("age.老年=0\nage.成年=1");
        assert_eq!(s2.age_on.get("Mature"), Some(&false));
        assert_eq!(s2.age_on.get("Adult"), Some(&true));
        assert!(!s2.age_on.contains_key("Old"), "游戏里没有第四档 Old");
    }

    #[test]
    fn coat_roundtrip() {
        for c in [
            CoatFilter::Any,
            CoatFilter::Regular,
            CoatFilter::Anomaly,
            CoatFilter::Named("Albino".into()),
        ] {
            assert_eq!(CoatFilter::from_key(&c.to_key()), c);
        }
    }

    #[test]
    fn near_is_infinite_when_aggregate_off() {
        let s = Settings::default();
        assert!(s.effective_near().is_infinite());
    }

    #[test]
    fn old_species_keys_migrate_to_species_key() {
        // 旧配置写的是带性别的类名，读进来必须落到同一个物种键上
        let s = Settings::parse(
            "species.BP_OdocoileusHemionusHemionus_M_C=0\n\
             species.BP_OdocoileusHemionusHemionus_F_C=0\n\
             species.mule_deer=0\n",
        );
        assert_eq!(s.species_on.len(), 1, "三条旧键应合成一条物种键");
        assert_eq!(s.species_on.get("mule_deer"), Some(&false));
    }
}
