//! 过滤器 —— 纯函数，不碰内存、不碰 IPC，可以完整单测。
//!
//! 顺序刻意按"代价从低到高"排：字符串判断 → 数值区间 → 需要额外语义数据的（年龄类/星级）。
//! 这样 `why_not` 返回的"第一失败原因"既稳定又便宜，UI 的排除统计才有意义。
//!
//! 三条原则：
//! 1. **字段不可信就不参与判断**：`FieldHealth` 说 fitness 不可信，那健康度过滤整条静默失效，
//!    而不是拿错值去筛。
//! 2. **信息缺失按"不隐藏"处理，除非用户在收紧条件**：用户明确只选了"成年"，
//!    那成长期未知的个体就不该混进来（否则筛选形同虚设）；用户全选时则一律放行。
//! 3. 同伴动物（猎犬）默认排除 —— 它永远跟在脚边，挂标记就是一块甩不掉的图标。

use crate::animal::{is_anomaly_name, Animal};
use crate::config::{CoatFilter, Settings};
use crate::verify::FieldHealth;

/// 一次语义查询的三种结局。
///
/// 这个区分不是为了好看，而是为了两件实事：
///   * **重试节奏**：`Missing`（执行器不在 / 熔断 / 对象刚销毁）过几秒就该重问；
///     `Empty`（游戏明确答复"没有"）再问还是同一个答案，不能让它每 5 秒挤占补全预算
///     —— 那会把"新进视野的动物"顶到队尾，表现就是"有时有、有时没有"。
///   * **界面措辞**：`Empty` 要显示"无评级"，而不是和"还没取到"一样的一条 `—`，
///     否则用户看到的就是"这软件有时候没数据"。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer<T> {
    /// 还没问到：没执行器、被拒、对象已失效 —— 值可能一变就有，值得重试
    Missing,
    /// 问到了，游戏说这只动物没有这个值（如雌鹿不评奖杯）
    Empty,
    Value(T),
}

impl<T> Default for Answer<T> {
    fn default() -> Self {
        Answer::Missing
    }
}

impl<T> Answer<T> {
    pub fn is_missing(&self) -> bool {
        matches!(self, Answer::Missing)
    }

    /// 是否已经有明确答复（含"游戏说没有"）
    pub fn is_answered(&self) -> bool {
        !self.is_missing()
    }

    pub fn is_empty_answer(&self) -> bool {
        matches!(self, Answer::Empty)
    }

    /// 有值（区别于"游戏说没有"）
    pub fn has_value(&self) -> bool {
        matches!(self, Answer::Value(_))
    }

    pub fn value(&self) -> Option<&T> {
        match self {
            Answer::Value(v) => Some(v),
            _ => None,
        }
    }
}

impl<T: Copy> Answer<T> {
    pub fn copied(&self) -> Option<T> {
        match self {
            Answer::Value(v) => Some(*v),
            _ => None,
        }
    }
}

/// 每只动物的"语义补充"信息：只能由游戏自己的函数回答，读内存读不出来。
#[derive(Debug, Clone, Default)]
pub struct Enrich {
    /// 游戏给的年龄类 tag（末段，如 `Mature`）
    pub age_class: Answer<String>,
    /// 奖杯星级 1..=5（`TrophiesWorldSubsystem.GetTrophyRating`）
    pub stars: Answer<u8>,
    /// 奖杯品质 tag 末段（如 `NonTypical`）
    pub quality: Answer<String>,
    /// 该亚种的最大年龄（年）
    pub max_age: Option<u8>,
}

#[derive(Debug, Clone, Default)]
pub struct FilterStats {
    pub total: usize,
    pub passed: usize,
    pub by_pet: usize,
    pub by_species: usize,
    pub by_sex: usize,
    pub by_fitness: usize,
    pub by_age: usize,
    pub by_age_unknown: usize,
    pub by_rarity: usize,
    pub by_coat: usize,
    pub by_stars: usize,
    pub by_stars_unknown: usize,
    // 因为半径被排除的数量由 Session 统计，这里不含
}

impl FilterStats {
    pub fn summary(&self) -> String {
        if self.passed == self.total {
            return format!("{} 只全部通过", self.total);
        }
        let mut parts: Vec<String> = Vec::new();
        let mut add = |n: usize, why: &str| {
            if n > 0 {
                parts.push(format!("{why} {n}"));
            }
        };
        add(self.by_pet, "同伴");
        add(self.by_species, "物种");
        add(self.by_sex, "性别");
        add(self.by_fitness, "健康度");
        add(self.by_age, "成长期");
        add(self.by_age_unknown, "年龄未知");
        add(self.by_rarity, "稀有度");
        add(self.by_coat, "毛色");
        add(self.by_stars, "星级");
        add(self.by_stars_unknown, "星级未知");
        format!("{} / {} 通过（排除 {}）", self.passed, self.total, parts.join(" · "))
    }
}

/// 是否为同伴动物（猎犬）。判据用类名 + 配置资产名双拼，避免单点失效。
pub fn is_companion(a: &Animal) -> bool {
    const KEYS: [&str; 4] = ["Foxhound", "Companion", "BP_Dog", "_Dog_"];
    KEYS.iter().any(|k| a.class.contains(k) || a.config_asset.contains(k))
}

/// 性别：类名里 `_M_` / `_F_` 是权威；`_U_` 再退回**配置资产名**。
///
/// 为什么必须有这条回退：雪鞋兔用的是**单一类** `BP_LepusAmericanusAmericanus_U_C`，
/// 类名里根本没有性别段，而性别写在它的配置资产名里
/// （`DA_AnimalConfig_LepusAmericanusAmericanus_M` / `..._F`）——
/// 现场实测 29 只雪鞋兔全部落在这一类，只看类名就是 29 行"未定"。
///
/// 分词而不是子串匹配：`_M_` / `_Male` / 资产名末尾的 `_M`（后面没有下划线）
/// 是三种不同写法，只有按 `_` 切开逐段比才能一次覆盖。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sex {
    Male,
    Female,
    Unknown,
}

impl Sex {
    pub fn label(self) -> &'static str {
        match self {
            Sex::Male => "雄",
            Sex::Female => "雌",
            // 不写 "?"：那是"读错了"的表情，"未定"才说得清是游戏没给
            Sex::Unknown => "未定",
        }
    }
}

/// 按 `_` 切段找性别词。顺序固定（先雄后雌），同一字符串里两者都有时以雄为准。
fn sex_token(name: &str) -> Option<Sex> {
    for tok in name.split('_') {
        match tok.to_ascii_lowercase().as_str() {
            "m" | "male" | "buck" | "bull" | "rooster" | "cock" => return Some(Sex::Male),
            "f" | "female" | "doe" | "cow" | "hen" => return Some(Sex::Female),
            _ => {}
        }
    }
    None
}

pub fn sex_of(a: &Animal) -> Sex {
    sex_token(&a.class)
        .or_else(|| sex_token(&a.config_asset))
        .unwrap_or(Sex::Unknown)
}

pub fn rarity_label(r: u8) -> &'static str {
    match r {
        0 => "常规",
        1 => "优良",
        2 => "神话",
        _ => "非典型",
    }
}

/// 游戏只有三档成长期（实测全图 176 只、整段日志只有 3 种 tag 取值）：
/// `Young` / `Adult` / `Mature`，游戏中文界面对应 **幼年 / 成年 / 老年**。
/// 界面按这组顺序固定列出三档，不靠"先看到数据再长出来"。
pub const AGE_CLASSES: [&str; 3] = ["Young", "Adult", "Mature"];

/// 成长期 tag 末段 → 中文名（和游戏界面一致）。游戏若给出这三档之外的词，
/// 原样显示（不猜）。
pub fn age_class_label(key: &str) -> String {
    match age_class_rank(key) {
        0 => "幼年".into(),
        1 => "成年".into(),
        2 => "老年".into(),
        _ => age_class_key(key),
    }
}

pub fn age_class_key(tag: &str) -> String {
    tag.rsplit(['.', ':']).next().unwrap_or(tag).to_string()
}

/// 成长期的天然顺序（幼 → 老），只有 0/1/2 三档，认不出的排最后。
/// 第三档（`Mature`）就是游戏里的"老年"—— 早期这里多分了一档"成熟"、
/// 还把 `Old` 单列成第四档，与游戏实际的三档对不上。
pub fn age_class_rank(key: &str) -> u8 {
    let k = age_class_key(key).to_ascii_lowercase();
    if k.contains("baby")
        || k.contains("newborn")
        || k.contains("juvenile")
        || k.contains("young")
        || k.contains("child")
    {
        0
    } else if k.contains("adult") || k.contains("grown") {
        1
    } else if k.contains("mature")
        || k.contains("prime")
        || k.contains("old")
        || k.contains("senior")
        || k.contains("aged")
    {
        2
    } else {
        9
    }
}

/// 中文显示名 → 游戏原生 key。只用于**迁移旧配置**：早期界面把中文
/// （幼年/成熟）当成 `age.` 的键写进配置文件，而过滤时查的是游戏原生 key，
/// 两边对不上，等于勾选从未生效。读旧文件时用这里换回去。
/// `成熟` 和 `老年` 是同一档（第三档 `Mature`），都映射过去：早期叫"成熟"，
/// 游戏界面上叫"老年"，不能再指向游戏里并不存在的 `Old`。
pub fn age_class_key_from_label(label: &str) -> Option<&'static str> {
    match label {
        "幼年" => Some("Young"),
        "成年" => Some("Adult"),
        "成熟" | "老年" => Some("Mature"),
        _ => None,
    }
}

/// 毛色是否满足筛选。`is_anomaly_name` 用子串匹配（游戏把 Leucistic 拼成了 Leucisitc）。
fn coat_ok(a: &Animal, want: &CoatFilter) -> bool {
    let anomaly = a.anomaly || is_anomaly_name(&a.config_asset);
    match want {
        CoatFilter::Any => true,
        CoatFilter::Regular => !anomaly,
        CoatFilter::Anomaly => anomaly,
        CoatFilter::Named(name) => {
            let cur = crate::animal::coat_short_name(&a.config_asset).to_lowercase();
            cur == name.to_lowercase()
        }
    }
}

/// 判断某只动物是否通过筛选。`enrich` 缺失等价于"语义信息尚未取到"。
pub fn passes_with(
    a: &Animal,
    s: &Settings,
    health: &FieldHealth,
    enrich: Option<&Enrich>,
    stats: &mut FilterStats,
) -> bool {
    stats.total += 1;

    if s.exclude_companions && is_companion(a) {
        stats.by_pet += 1;
        return false;
    }

    // ---- 物种 ----
    // 按**物种键**判断（不分性别）：左栏一行是一个物种，勾掉就该雄雌都不显示。
    // 键由 `species::key_of` 归一化得出，与界面上的勾选键完全同一套规则。
    let species = crate::species::key_of(&a.class, &a.config_asset);
    if let Some(&on) = s.species_on.get(&species) {
        if !on {
            stats.by_species += 1;
            return false;
        }
    }

    // ---- 性别 ----
    let sex = sex_of(a);
    let sex_ok = match sex {
        Sex::Male => s.sex.male,
        Sex::Female => s.sex.female,
        Sex::Unknown => s.sex.unknown && s.sex.male && s.sex.female,
    };
    if !sex_ok {
        stats.by_sex += 1;
        return false;
    }

    // ---- 健康度（字段不可信就整条跳过，不拿错值筛）----
    if health.usable("fitness") {
        let pct = (a.condition as f64) * 100.0;
        if pct < s.min_fitness || pct > s.max_fitness {
            stats.by_fitness += 1;
            return false;
        }
    }

    // ---- 年龄类 ----
    if s.age_on.values().any(|v| !*v) {
        // `Empty`（游戏说没有年龄类）和 `Missing`（还没问到）一样按"未知"处理：
        // 用户既然收紧了条件，就不能把不知道的混进来。
        match enrich.and_then(|e| e.age_class.value()) {
            Some(tag) => {
                let key = age_class_key(tag);
                if let Some(&on) = s.age_on.get(&key) {
                    if !on {
                        stats.by_age += 1;
                        return false;
                    }
                }
            }
            None => {
                // 用户在收紧条件，年龄未知的个体不能混进来
                stats.by_age_unknown += 1;
                return false;
            }
        }
    }

    // ---- 稀有度 ----
    if health.usable("rarity") {
        let idx = (a.rarity as usize).min(3);
        if !s.rarity_on[idx] {
            stats.by_rarity += 1;
            return false;
        }
    }

    // ---- 毛色 ----
    if !coat_ok(a, &s.coat) {
        stats.by_coat += 1;
        return false;
    }

    // ---- 奖杯星级 ----
    if s.min_stars > 0 {
        match enrich.map(|e| e.stars).and_then(|a| a.copied()) {
            Some(st) if st >= s.min_stars => {}
            Some(_) => {
                stats.by_stars += 1;
                return false;
            }
            None => {
                stats.by_stars_unknown += 1;
                return false;
            }
        }
    }

    stats.passed += 1;
    true
}

/// 便捷版：不需要统计时用
pub fn passes(a: &Animal, s: &Settings, health: &FieldHealth, enrich: Option<&Enrich>) -> bool {
    let mut st = FilterStats::default();
    passes_with(a, s, health, enrich, &mut st)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::verify;

    fn a(class: &str, cfg: &str, fit: f32, rar: u8) -> Animal {
        Animal {
            index: 1,
            addr: 0x1000,
            class_ptr: 0x2000,
            class: class.into(),
            name: format!("{class}_1"),
            config_asset: cfg.into(),
            anomaly: is_anomaly_name(cfg),
            unique_id: 42,
            age: 5,
            condition: fit,
            rarity: rar,
            loc: Some([0.0, 0.0, 0.0]),
        }
    }

    fn healthy(animals: &[Animal]) -> FieldHealth {
        verify::check(animals)
    }

    #[test]
    fn default_settings_pass_everything_except_companions() {
        let s = Settings::default();
        let deer = a("BP_Odocoileus_M_C", "DA_AnimalConfig_X_M", 0.6, 0);
        let dog = a("BP_FoxhoundAmerican_C", "DA_AnimalConfig_Dog", 0.9, 0);
        let batch = [deer.clone(), dog.clone()];
        let h = healthy(&batch);
        assert!(passes(&deer, &s, &h, None));
        assert!(!passes(&dog, &s, &h, None), "同伴默认排除");
    }

    #[test]
    fn species_blacklist_hides() {
        let mut s = Settings::default();
        let deer = a("BP_Odocoileus_M_C", "DA_AnimalConfig_X_M", 0.6, 0);
        let h = healthy(std::slice::from_ref(&deer));
        s.species_on
            .insert(crate::species::key_of(&deer.class, &deer.config_asset), false);
        assert!(!passes(&deer, &s, &h, None));
    }

    #[test]
    fn species_blacklist_is_sex_agnostic() {
        // 界面上一个物种只有一行，勾掉它必须把雄雌一起藏起来
        let mut s = Settings::default();
        let male = a("BP_OdocoileusHemionusHemionus_M_C", "DA_AnimalConfig_X_M", 0.6, 0);
        let female = a("BP_OdocoileusHemionusHemionus_F_C", "DA_AnimalConfig_X_F", 0.6, 0);
        let h = healthy(&[male.clone(), female.clone()]);
        s.species_on.insert("mule_deer".into(), false);
        assert!(!passes(&male, &s, &h, None), "勾掉物种，雄性也该隐藏");
        assert!(!passes(&female, &s, &h, None), "勾掉物种，雌性也该隐藏");
    }

    #[test]
    fn unknown_sex_needs_both_sides() {
        let mut s = Settings::default();
        s.sex.male = true;
        s.sex.female = false;
        let u = a("BP_LepusAmericanus_U_C", "", 0.6, 0);
        let m = a("BP_LepusAmericanus_M_C", "", 0.6, 0);
        let h = healthy(&[u.clone(), m.clone()]);
        assert!(!passes(&u, &s, &h, None), "_U_ 在只选雄性时必须排除");
        assert!(passes(&m, &s, &h, None));
    }

    #[test]
    fn fitness_range_only_applies_when_field_is_trusted() {
        let mut s = Settings::default();
        s.min_fitness = 80.0;
        let low = a("BP_X_M_C", "", 0.2, 0);
        let good: Vec<Animal> = (0..20)
            .map(|i| Animal { unique_id: i, ..low.clone() })
            .collect();
        let h = healthy(&good);
        assert!(!passes(&low, &s, &h, None), "0.2 应被 80% 下限排除");

        // 字段不可信时，这条过滤整体失效（宁可不筛，也不拿错值筛）
        let bad_health = verify::check(&[]);
        assert!(!bad_health.usable("fitness"));
        assert!(passes(&low, &s, &bad_health, None));
    }

    #[test]
    fn coat_filters() {
        let albino = a("BP_X_M_C", "DA_AnimalConfig_X_M_Albino", 0.6, 0);
        let normal = a("BP_X_M_C", "DA_AnimalConfig_X_M", 0.6, 0);
        let h = healthy(&[albino.clone(), normal.clone()]);
        let mut s = Settings::default();

        s.coat = CoatFilter::Anomaly;
        assert!(passes(&albino, &s, &h, None));
        assert!(!passes(&normal, &s, &h, None));

        s.coat = CoatFilter::Regular;
        assert!(!passes(&albino, &s, &h, None));
        assert!(passes(&normal, &s, &h, None));
    }

    #[test]
    fn stars_filter_hides_unknown_only_when_active() {
        let deer = a("BP_X_M_C", "", 0.6, 0);
        let h = healthy(std::slice::from_ref(&deer));
        let mut s = Settings::default();

        assert!(passes(&deer, &s, &h, None), "未启用星级过滤时，未知星级不影响");

        s.min_stars = 4;
        assert!(!passes(&deer, &s, &h, None), "启用后未知星级应隐藏");
        let e = Enrich { stars: Answer::Value(5), ..Default::default() };
        assert!(passes(&deer, &s, &h, Some(&e)));
    }

    #[test]
    fn age_class_filter() {
        let deer = a("BP_X_M_C", "", 0.6, 0);
        let h = healthy(std::slice::from_ref(&deer));
        let mut s = Settings::default();
        s.age_on.insert("Mature".into(), false);
        s.age_on.insert("Young".into(), true);

        let mature = Enrich {
            age_class: Answer::Value("Animals.DevelopmentStage.Mature".into()),
            ..Default::default()
        };
        let young = Enrich {
            age_class: Answer::Value("Animals.DevelopmentStage.Young".into()),
            ..Default::default()
        };
        assert!(!passes(&deer, &s, &h, Some(&mature)));
        assert!(passes(&deer, &s, &h, Some(&young)));
        assert!(!passes(&deer, &s, &h, None), "未知年龄在有收紧条件时应隐藏");
    }

    #[test]
    fn sex_falls_back_to_config_asset() {
        // 雪鞋兔只有单一类 `_U_`，性别在配置资产名里 —— 这是现场 29 只全部"未定"的根因
        let male = a(
            "BP_LepusAmericanusAmericanus_U_C",
            "DA_AnimalConfig_LepusAmericanusAmericanus_M",
            0.6,
            0,
        );
        let female = a(
            "BP_LepusAmericanusAmericanus_U_C",
            "DA_AnimalConfig_LepusAmericanusAmericanus_F",
            0.6,
            0,
        );
        assert_eq!(sex_of(&male), Sex::Male);
        assert_eq!(sex_of(&female), Sex::Female);
        // 两边都没有性别段时才是真的未定
        let unknown = a("BP_FoxhoundAmerican_C", "DA_AnimalConfig_Dog", 0.6, 0);
        assert_eq!(sex_of(&unknown), Sex::Unknown);
        assert_eq!(Sex::Unknown.label(), "未定");
    }

    #[test]
    fn sex_reads_class_before_asset() {
        // 类名是权威：资产名万一漏了性别段，也不能把雄的说成未定
        let m = a("BP_Odocoileus_M_C", "DA_AnimalConfig_Odocoileus", 0.6, 0);
        assert_eq!(sex_of(&m), Sex::Male);
        // `_Male` 这种写法同样认得
        let m2 = a("BP_Odocoileus_Male_C", "", 0.6, 0);
        assert_eq!(sex_of(&m2), Sex::Male);
    }

    #[test]
    fn games_empty_answer_is_not_a_failure() {
        // 游戏明确说"没评级"要能和"还没问到"区分开：前者不必每 5 秒重问
        let empty: Answer<u8> = Answer::Empty;
        let missing: Answer<u8> = Answer::Missing;
        assert!(empty.is_answered() && empty.is_empty_answer());
        assert!(!missing.is_answered() && !missing.is_empty_answer());
        assert_eq!(empty.copied(), None);
        assert_eq!(Answer::Value(3u8).copied(), Some(3));
    }

    #[test]
    fn unrated_animal_is_hidden_only_when_stars_filter_is_on() {
        // 雌鹿没有奖杯评级：星级过滤关着时照常显示，打开后按"未知"排除
        let doe = a("BP_OdocoileusHemionusHemionus_F_C", "DA_AnimalConfig_Odocoileus_F", 0.7, 0);
        let h = healthy(std::slice::from_ref(&doe));
        let mut s = Settings::default();
        let e = Enrich { stars: Answer::Empty, ..Default::default() };
        assert!(passes(&doe, &s, &h, Some(&e)));
        s.min_stars = 1;
        assert!(!passes(&doe, &s, &h, Some(&e)));
    }

    #[test]
    fn age_label_mapping() {
        assert_eq!(age_class_label("Animals.DevelopmentStage.Young"), "幼年");
        assert_eq!(age_class_label("Animals.DevelopmentStage.Adult"), "成年");
        // 第三档是游戏界面上的"老年"，早期这里错写成"成熟"，还单列了一档 Old
        assert_eq!(age_class_label("Animals.DevelopmentStage.Mature"), "老年");
        assert_eq!(age_class_label("SomethingElse"), "SomethingElse");
    }

    #[test]
    fn age_class_has_exactly_three_stages() {
        // 现场实测：整段日志的 tag 只有 Young/Adult/Mature 三种取值
        assert_eq!(AGE_CLASSES.len(), 3);
        let mut ranks: Vec<u8> = AGE_CLASSES.iter().map(|k| age_class_rank(k)).collect();
        ranks.sort_unstable();
        assert_eq!(ranks, vec![0, 1, 2], "三档必须排成 幼 → 中 → 老");
        // 大小写、tag 前缀都不影响
        assert_eq!(age_class_rank("animals.developmentstage.mature"), 2);
        assert_eq!(age_class_rank("Young"), 0);
        // 认不出的词不猜：排最后，显示原名
        assert_eq!(age_class_rank("Weird"), 9);
        assert_eq!(age_class_label("Weird"), "Weird");
    }
}
