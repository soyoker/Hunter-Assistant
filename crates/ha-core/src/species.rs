//! 物种名 —— 把内存里的类名换成游戏里的动物名。
//!
//! 类名是引擎产物（`BP_OdocoileusHemionusHemionus_M_C`），直接摆到界面上
//! 既看不出物种、也读不懂，还因为带 `_M` / `_F` 把同一物种劈成两行。
//! 这里做两件事：
//!
//! 1. **归一化出物种键**：剥掉 `BP_` / `_C` / 性别段 / 毛色段，同一物种的
//!    雄、雌、未成年得到同一个键。左栏聚合、筛选勾选、种群聚合都用这个键——
//!    勾掉"骡鹿"就是雄雌都不显示，而不是只勾掉其中一半。
//! 2. **查表给出游戏里的动物名**（中文，附拉丁名/英文名供悬浮提示）。
//!
//! 表里没有的新物种**不编名字**：显示格式化后的拉丁名（`Lynx canadensis`），
//! 一眼能看出是"表里还没有"而不是"读错了"。新增物种在 `TABLE` 里加一行即可。
//!
//! 名字表按 1.0 + Update 2 的物种清单整理（洛伦西亚 / 基里马亚两个保护区），
//! 学名与发行方公布的一致；亚种（第三段）不参与区分，都归到同一个物种。

/// 一个物种的对外信息。
pub struct Info {
    /// 稳定键（写进 config.ini，改名不影响已保存的勾选）
    pub key: &'static str,
    /// 游戏内中文名
    pub zh: &'static str,
    /// 英文名（悬浮提示用）
    pub en: &'static str,
    /// 学名
    pub latin: &'static str,
    /// 匹配骨架：小写、只留字母，按**前缀**匹配清洗后的类名
    aliases: &'static [&'static str],
}

macro_rules! species_table {
    ($( $key:literal, $zh:literal, $en:literal, $latin:literal, [$($al:literal),*] ; )*) => {
        pub const TABLE: &[Info] = &[
            $( Info {
                key: $key,
                zh: $zh,
                en: $en,
                latin: $latin,
                aliases: &[$($al),*],
            }, )*
        ];
    };
}

species_table! {
    // ---- 洛伦西亚（北美）----
    "mallard",          "绿头鸭",     "Mallard",              "Anas platyrhynchos",         ["anasplatyrhynchos", "mallard"];
    "yellow_billed_duck", "黄嘴鸭",   "Yellow-billed duck",   "Anas undulata",              ["anasundulata", "yellowbilledduck"];
    "mule_deer",        "骡鹿",       "Mule deer",            "Odocoileus hemionus",        ["odocoileushemionus", "muledeer"];
    "white_tailed_deer", "白尾鹿",    "White-tailed deer",    "Odocoileus virginianus",     ["odocoileusvirginianus", "whitetaileddeer"];
    "elk",              "马鹿",       "Rocky Mountain elk",   "Cervus canadensis",          ["cervuscanadensis", "cervuselaphus", "rockymountainelk", "elk"];
    "moose",            "驼鹿",       "Western moose",        "Alces americanus",           ["alcesamericanus", "alcesalces", "westernmoose", "moose"];
    "wood_bison",       "森林野牛",   "Wood bison",           "Bison bison athabascae",     ["bisonbison", "woodbison", "bison"];
    "pronghorn",        "叉角羚",     "Pronghorn",            "Antilocapra americana",      ["antilocapraamericana", "pronghorn"];
    "wild_boar",        "野猪",       "Wild boar",            "Sus scrofa",                 ["susscrofa", "wildboar"];
    "grizzly_bear",     "灰熊",       "Grizzly bear",         "Ursus arctos horribilis",    ["ursusarctos", "grizzlybear", "grizzly"];
    "dall_sheep",       "白大角羊",   "Dall sheep",           "Ovis dalli",                 ["ovisdalli", "dallsheep"];
    "wild_turkey",      "野火鸡",     "Eastern wild turkey",  "Meleagris gallopavo",        ["meleagrisgallopavo", "wildturkey", "turkey"];
    "grey_wolf",        "灰狼",       "Northwestern grey wolf", "Canis lupus",              ["canislupus", "greywolf", "graywolf", "wolf"];
    "wolverine",        "狼獾",       "American wolverine",   "Gulo gulo",                  ["gulogulo", "wolverine"];
    // 游戏中文界面叫「白靴兔」（Snowshoe hare），不是直译的"雪鞋兔"
    "snowshoe_hare",    "白靴兔",     "Snowshoe hare",        "Lepus americanus",           ["lepusamericanus", "snowshoehare", "hare"];
    "ptarmigan",        "白尾雷鸟",   "White-tailed ptarmigan", "Lagopus leucurus",         ["lagopusleucurus", "lagopus", "ptarmigan"];
    "foxhound",         "猎狐犬",     "Foxhound",             "Canis lupus familiaris",     ["foxhound", "huntingdog"];

    // ---- 基里马亚（非洲）----
    "kudu",             "大捻角羚",   "Greater kudu",         "Tragelaphus strepsiceros",   ["tragelaphusstrepsiceros", "greaterkudu", "kudu"];
    "wildebeest",       "蓝角马",     "Blue wildebeest",      "Connochaetes taurinus",      ["connochaetestaurinus", "bluewildebeest", "wildebeest"];
    "nile_crocodile",   "尼罗鳄",     "Nile crocodile",       "Crocodylus niloticus",       ["crocodylusniloticus", "nilecrocodile", "ethiopiancrocodile", "crocodile"];
    "spotted_hyena",    "斑鬣狗",     "Spotted hyena",        "Crocuta crocuta",            ["crocutacrocuta", "spottedhyena", "hyena"];
    "blesbok",          "白脸牛羚",   "Blesbok",              "Damaliscus pygargus",        ["damaliscuspygargus", "blesbok", "bontebok"];
    "mountain_zebra",   "山斑马",     "Cape mountain zebra",  "Equus zebra",                ["equuszebra", "mountainzebra", "zebra"];
    "hippopotamus",     "河马",       "Common hippopotamus",  "Hippopotamus amphibius",     ["hippopotamusamphibius", "hippopotamus", "hippo"];
    "honey_badger",     "蜜獾",       "Cape honey badger",    "Mellivora capensis",         ["mellivoracapensis", "honeybadger", "ratel", "badger"];
    "lion",             "狮",         "Southern lion",        "Panthera leo melanochaita",  ["pantheraleo", "southernlion", "lion"];
    "ostrich",          "鸵鸟",       "South African ostrich", "Struthio camelus",          ["struthiocamelus", "ostrich"];
    "cape_buffalo",     "非洲水牛",   "Cape buffalo",         "Syncerus caffer",            ["synceruscaffer", "capebuffalo", "africanbuffalo", "buffalo"];
    "warthog",          "疣猪",       "Southern common warthog", "Phacochoerus africanus",  ["phacochoerus", "warthog"];
    "impala",           "黑斑羚",     "Southern impala",      "Aepyceros melampus",         ["aepycerosmelampus", "impala"];
}

/// 解析结果：界面直接可用的四个字段（键 / 中文名 / 拉丁名 / 英文名）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Named {
    pub key: String,
    pub name: String,
    pub latin: String,
    pub en: String,
}

/// 类名或资产名里需要剥掉的词：引擎前缀、性别段、毛色段。
/// 逐段判断（而不是字符串前后缀匹配），这样 `BP_X_M_C` 与
/// `DA_AnimalConfig_X_M_Albino` 走同一套规则，不会漏掉哪个变体。
fn is_noise(tok: &str) -> bool {
    matches!(
        tok.to_ascii_lowercase().as_str(),
        "" | "bp"
            | "c"
            | "da"
            | "animalconfig"
            | "m"
            | "f"
            | "u"
            | "male"
            | "female"
            | "unknown"
            | "albino"
            | "melanistic"
            | "melanisitc"
            | "leucistic"
            | "leucisitc"
            | "piebald"
    )
}

/// `BP_OdocoileusHemionusHemionus_M_C` → `OdocoileusHemionusHemionus`
/// `DA_AnimalConfig_AnasUndulataUndulata_F_Albino` → `AnasUndulataUndulata`
pub fn taxa(class_or_asset: &str) -> String {
    let mut out = String::with_capacity(class_or_asset.len());
    for tok in class_or_asset.split('_') {
        if !is_noise(tok) {
            out.push_str(tok);
        }
    }
    out
}

fn normalize(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// 查表：**最长前缀命中**。
/// 必须取最长，否则 `AnasUndulata` 会被同属的 `AnasPlatyrhynchos` 抢先。
pub fn find(class_or_asset: &str) -> Option<&'static Info> {
    let n = normalize(&taxa(class_or_asset));
    if n.is_empty() {
        return None;
    }
    let mut best: Option<(&'static Info, usize)> = None;
    for info in TABLE {
        for al in info.aliases {
            if n.starts_with(al) {
                let better = match best {
                    Some((_, len)) => al.len() > len,
                    None => true,
                };
                if better {
                    best = Some((info, al.len()));
                }
            }
        }
    }
    best.map(|(i, _)| i)
}

/// 拉丁名兜底：`OdocoileusHemionusHemionus` → `Odocoileus hemionus hemionus`
fn prettify(taxa: &str) -> String {
    let mut out = String::with_capacity(taxa.len() + 4);
    for (i, ch) in taxa.chars().enumerate() {
        if ch.is_ascii_uppercase() && i > 0 {
            out.push(' ');
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(ch);
        }
    }
    out
}

/// 物种键（不分性别）。
///
/// 先认识的就用表里的 `key`（`mule_deer`），配置里好看也好改；
/// 不认识的退回归一化拉丁名（`lynxcanadensis`），至少还能稳定聚合。
///
/// 传入的若已经是表里的键，原样返回 —— 读配置时不必区分"类名"还是"键"。
pub fn key_of(class: &str, config_asset: &str) -> String {
    if TABLE.iter().any(|i| i.key == class) {
        return class.to_string();
    }
    let hit = find(class).or_else(|| {
        if config_asset.is_empty() {
            None
        } else {
            find(config_asset)
        }
    });
    match hit {
        Some(i) => i.key.to_string(),
        None => normalize(&taxa(class)),
    }
}

/// 游戏内名称（中文）。表里没有 → 格式化后的拉丁名。
pub fn name_of(class: &str, config_asset: &str) -> String {
    resolve(class, config_asset).name
}

/// 一次解析出键 / 中文名 / 拉丁名 / 英文名。
pub fn resolve(class: &str, config_asset: &str) -> Named {
    let hit = find(class).or_else(|| {
        if config_asset.is_empty() {
            None
        } else {
            find(config_asset)
        }
    });
    match hit {
        Some(i) => Named {
            key: i.key.to_string(),
            name: i.zh.to_string(),
            latin: i.latin.to_string(),
            en: i.en.to_string(),
        },
        None => {
            let taxa = taxa(class);
            let pretty = if taxa.is_empty() {
                "未知物种".to_string()
            } else {
                prettify(&taxa)
            };
            Named {
                key: normalize(&taxa),
                name: pretty.clone(),
                latin: pretty,
                en: String::new(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn male_and_female_share_one_key() {
        let m = key_of("BP_DamaliscusPygargusPhillipsi_M_C", "DA_AnimalConfig_DamaliscusPygargusPhillipsi_M");
        let f = key_of("BP_DamaliscusPygargusPhillipsi_F_C", "DA_AnimalConfig_DamaliscusPygargusPhillipsi_F");
        assert_eq!(m, "blesbok");
        assert_eq!(m, f, "同一物种的雄雌必须归到同一个键");
    }

    #[test]
    fn names_are_chinese_not_class_names() {
        assert_eq!(name_of("BP_AnasPlatyrhynchos_F_C", ""), "绿头鸭");
        assert_eq!(name_of("BP_OdocoileusHemionusHemionus_M_C", ""), "骡鹿");
        assert_eq!(name_of("BP_PantheraLeoMelanochaita_F_C", ""), "狮");
        assert_eq!(name_of("BP_LepusAmericanus_M_C", ""), "白靴兔");
    }

    #[test]
    fn same_genus_does_not_cross_match() {
        // 两个鸭同属 Anas，必须靠种加词区分
        assert_eq!(name_of("BP_AnasUndulataUndulata_F_C", ""), "黄嘴鸭");
        assert_eq!(name_of("BP_AnasPlatyrhynchos_M_C", ""), "绿头鸭");
    }

    #[test]
    fn unknown_species_falls_back_to_latin() {
        let n = resolve("BP_LynxCanadensis_M_C", "");
        assert_eq!(n.key, "lynxcanadensis");
        assert_eq!(n.name, "Lynx canadensis", "不认识就显示拉丁名，不编中文名");
        assert!(n.en.is_empty());
    }

    #[test]
    fn asset_name_is_a_usable_fallback() {
        // 类名一时认不出，配置资产名还能认出来
        let k = key_of("BP_Whatever_C", "DA_AnimalConfig_GuloGuloLuscus_M");
        assert_eq!(k, "wolverine");
    }

    #[test]
    fn canonical_key_passes_through() {
        assert_eq!(key_of("mule_deer", ""), "mule_deer");
    }

    #[test]
    fn coat_suffix_does_not_change_species() {
        assert_eq!(
            name_of("BP_CervusCanadensis_M_C", "DA_AnimalConfig_CervusCanadensis_M_Albino"),
            "马鹿"
        );
        assert_eq!(
            key_of("BP_CervusCanadensis_M_C", "DA_AnimalConfig_CervusCanadensis_M_Albino"),
            "elk"
        );
    }
}
