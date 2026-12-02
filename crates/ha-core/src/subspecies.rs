//! 亚种数据资产 `UAnimalSubspeciesDataAsset` —— 只为一件事：**寿命上限**。
//!
//! ## 为什么要它
//!
//! 表格里的"年龄 12 年"没有分母，看的人没法判断这是青壮年还是老兽。游戏在
//! 亚种资产上就写着 `m_maxAge`（现场从属性链读出 `uint8 @+0x80`；CXX dump 里的
//! `0x88` 是旧版本，别照抄），拿到它就能显示"12/19 年"——和游戏动物卡片上的
//! 「年龄 3/5」是同一个分母。参考实现 WOTH2AnimalMap 的 `Mature 14-19y` 用的也是它
//! （`floor(ageYears)` .. `floor(maxAge)`）。
//!
//! ## 为什么不用调游戏函数
//!
//! UE4SS 那边是 `animal:GetSubspeciesConfigAsset()` 拿指针。我们不必：
//! 亚种资产是常驻的 data asset，直接在我们的对象表里按类名找出来就行 ——
//! 全图只有三十来个，扫一遍没有任何游戏线程调用，也不会增加崩溃面。
//!
//! 注意**真实的 32 个资产挂在 BP 子类 `BP_AnimalSubspecies_DataAsset_C` 上**，
//! 原生类只有一个 CDO。而 `m_maxAge` 定义在原生父类，BP 子类自己的
//! `ChildProperties` 里看不到它 —— 所以既要认子类，也要沿 `SuperStruct` 链取偏移。

use crate::mem::MemoryReader;
use crate::objects::OFF_NAME;
use crate::props;
use crate::session::Session;

/// 一个亚种资产
#[derive(Debug, Clone)]
pub struct Subspecies {
    pub addr: usize,
    /// `DA_AnimalSubspecies_CervusCanadensisNelsoni`
    pub asset: String,
    /// `m_maxAge`；0 = 读不到（不当作"寿命 0 年"）
    pub max_age: u8,
    /// 资产名里那截物种代码（小写），用于和动物配对
    pub code: String,
}

impl Subspecies {
    /// 资产名 → 物种代码：去掉 `DA_AnimalSubspecies_` 前缀。
    fn code_of(asset: &str) -> String {
        let tail = asset.rsplit('_').next().unwrap_or(asset);
        tail.to_ascii_lowercase()
    }
}

/// 类名是不是亚种资产：原生 `AnimalSubspeciesDataAsset`，或承载真实例的
/// BP 子类 `BP_AnimalSubspecies_DataAsset_C`。
///
/// **之前的 bug**：只按类名**精确**找 `AnimalSubspeciesDataAsset`，结果只找到
/// 一个 CDO（`Default__…`，被跳过）—— 现场 32 个资产全挂在 BP 子类上，
/// 于是 `scan()` 返回 0 个，界面所有动物都只有 `3年`、没有 `3/5年`。
fn is_subspecies_class(name: &str) -> bool {
    // `BP_AnimalSubspecies_DataAsset_C` 与 `AnimalSubspeciesDataAsset` 去掉下划线、
    // 统一小写后只差一个 `_C` 后缀，这样比写死两个字符串更耐改名
    let flat: String = name
        .chars()
        .filter(|c| *c != '_')
        .collect::<String>()
        .to_ascii_lowercase();
    flat == "animalsubspeciesdataasset" || flat.ends_with("animalsubspeciesdataassetc")
}

/// 沿 `SuperStruct` 链找 `m_maxAge` 的偏移。
///
/// BP 子类的 `ChildProperties` 只列自己新加的字段，继承来的**看不到** ——
/// 现场 `BP_AnimalSubspecies_DataAsset_C` 的 29 个字段里就没有 `m_maxAge`，
/// 但字段老老实实待在原生父类的布局里（实测 +0x80，CXX dump 里的 0x88 是旧版本）。
/// 所以必须一层层往上走，而不是只看类自己。
fn max_age_offset(
    proc: &impl MemoryReader,
    cls: usize,
    names: &mut crate::objects::FNamePool<std::sync::Arc<crate::mem::Process>>,
) -> Option<usize> {
    let mut cur = cls;
    for _ in 0..8 {
        if cur == 0 {
            break;
        }
        if let Some(chain) = props::read_fields(proc, cur, names) {
            if let Some(f) = chain.fields.iter().find(|f| f.name == "m_maxAge") {
                if f.offset > 0 {
                    return Some(f.offset as usize);
                }
            }
        }
        cur = proc.read_u64(cur + crate::objects::OFF_SUPER)? as usize;
    }
    None
}

/// 扫出当前世界里所有亚种资产。找不到就返回空 —— 上层退化成"不显示上限"。
pub fn scan(s: &mut Session) -> Vec<Subspecies> {
    let proc = s.engine.proc.clone();

    // 原生类 + BP 子类都算（真实例在子类上）
    let mut classes: Vec<usize> = s
        .buckets
        .class_name
        .iter()
        .filter(|(_, n)| is_subspecies_class(n))
        .map(|(c, _)| *c)
        .collect();
    if classes.is_empty() {
        return Vec::new();
    }
    classes.sort_unstable();

    // `m_maxAge` 的偏移：从类（或其父类）自带的属性链读，不写死
    let mut off = None;
    for &cls in &classes {
        if let Some(o) = max_age_offset(&*proc, cls, &mut s.names) {
            off = Some(o);
            break;
        }
    }
    let Some(off) = off else { return Vec::new() };

    let mut out = Vec::new();
    for &cls in &classes {
        let Some(list) = s.buckets.by_class.get(&cls).cloned() else {
            continue;
        };
        for (_, addr) in list {
            let Some(name) = proc
                .read_u32(addr + OFF_NAME)
                .and_then(|n| s.names.decode(n))
            else {
                continue;
            };
            if name.starts_with("Default__") {
                continue;
            }
            let max_age = proc.read(addr + off, 1).map(|v| v[0]).unwrap_or(0);
            out.push(Subspecies {
                addr,
                code: Subspecies::code_of(&name),
                asset: name,
                max_age,
            });
        }
    }
    out
}

/// 从动物类名里抠出物种代码（`BP_LepusAmericanusAmericanus_U_C` → `lepusamericanusamericanus`）。
///
/// 取最长的那一段：类名里可能带 `Big`/`Deer`/`Animal` 这类分类段，
/// 而物种代码永远是拉丁双名（≥10 字符），最长段一定是它。
fn token_of_class(class: &str) -> Option<String> {
    class
        .trim_end_matches("_C")
        .split('_')
        .filter(|seg| seg.len() >= 8)
        .max_by_key(|seg| seg.len())
        .map(|seg| seg.to_ascii_lowercase())
}

/// 动物 → 亚种资产的配对打分。
///
/// 资产名里的代码总是"拉丁双名 + 可选亚种名"（`OdocoileusHemionusHemionus`），
/// 而动物类名 / 我们的拉丁表可能只写到前两段（`Odocoileus hemionus`），
/// 也可能多一个字母（`Lagopus leucurus` vs 资产 `LagopusLeucura`）。所以：
/// 完全相等 > 互为前缀 > 互相包含 > 只看公共前缀，公共前缀不足 8 个字符就判不中。
fn score(code: &str, tok: &str) -> usize {
    let cp = code
        .chars()
        .zip(tok.chars())
        .take_while(|(a, b)| a == b)
        .count();
    if code == tok {
        1000 + cp
    } else if code.starts_with(tok) || tok.starts_with(code) {
        500 + cp
    } else if code.contains(tok) || tok.contains(code) {
        300 + cp
    } else {
        cp
    }
}

/// 给一只动物配一个亚种资产。
///
/// 先按类名里的物种代码，再退到调用方给的拉丁名。配不上就 `None` ——
/// 宁可少一列信息，也不猜错物种的寿命。
pub fn match_for<'a>(
    list: &'a [Subspecies],
    class: &str,
    latin: Option<&str>,
) -> Option<&'a Subspecies> {
    let mut tokens: Vec<String> = Vec::new();
    if let Some(t) = token_of_class(class) {
        tokens.push(t);
    }
    if let Some(l) = latin {
        let t: String = l
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .collect::<String>()
            .to_ascii_lowercase();
        if t.len() >= 8 {
            tokens.push(t);
        }
    }

    let mut best: Option<(&Subspecies, usize)> = None;
    for tok in &tokens {
        for cand in list {
            let s = score(&cand.code, tok);
            if s < 8 {
                continue;
            }
            if best.map(|(_, bs)| s > bs).unwrap_or(true) {
                best = Some((cand, s));
            }
        }
        // 类名已经能精确配对，就不必再看拉丁名
        if best.map(|(_, s)| s >= 1000).unwrap_or(false) {
            break;
        }
    }
    best.map(|(c, _)| c)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake(asset: &str, max_age: u8) -> Subspecies {
        Subspecies {
            addr: 0,
            code: Subspecies::code_of(asset),
            asset: asset.to_string(),
            max_age,
        }
    }

    fn list() -> Vec<Subspecies> {
        vec![
            fake("DA_AnimalSubspecies_CervusCanadensisNelsoni", 19),
            fake("DA_AnimalSubspecies_LepusAmericanusAmericanus", 4),
            fake("DA_AnimalSubspecies_OdocoileusHemionusHemionus", 12),
            fake("DA_AnimalSubspecies_OdocoileusVirginianusBorealis", 11),
            fake("DA_AnimalSubspecies_LagopusLeucura", 6),
            fake("DA_AnimalSubspecies_AlcesAlcesAndersoni", 20),
            fake("DA_AnimalSubspecies_SusScrofaScrofa", 9),
        ]
    }

    #[test]
    fn class_code_pairs_with_subspecies_asset() {
        let l = list();
        let m = |c: &str| match_for(&l, c, None).map(|x| x.max_age);
        // 雄雌同键；类名里带分类段也照样能配
        assert_eq!(m("BP_CervusCanadensisNelsoni_M_C"), Some(19));
        assert_eq!(m("BP_Big_Deer_OdocoileusHemionus_M_C"), Some(12));
        assert_eq!(m("BP_LepusAmericanusAmericanus_U_C"), Some(4));
        assert_eq!(m("BP_SusScrofaScrofa_F_C"), Some(9));
    }

    #[test]
    fn latin_name_is_the_fallback() {
        let l = list();
        // 类名只有俗称（ptarmigan），靠拉丁名兜底；资产是 Leucura、拉丁写 Leucurus
        assert_eq!(
            match_for(&l, "BP_Ptarmigan_F_C", Some("Lagopus leucurus")).map(|x| x.max_age),
            Some(6)
        );
        // 白尾鹿 / 骡鹿 同属不同种，绝不能配错
        assert_eq!(
            match_for(&l, "BP_Deer_M_C", Some("Odocoileus virginianus")).map(|x| x.max_age),
            Some(11)
        );
        assert_eq!(
            match_for(&l, "BP_Deer_M_C", Some("Odocoileus hemionus")).map(|x| x.max_age),
            Some(12)
        );
    }

    #[test]
    fn unknown_species_stays_unknown() {
        let l = list();
        assert!(match_for(&l, "BP_Foxhound_M_C", Some("Canis lupus familiaris")).is_none());
        assert!(match_for(&l, "", None).is_none());
    }

    #[test]
    fn assets_live_on_the_blueprint_subclass() {
        // 现场：真实例全在 BP 子类上，原生类只有一个 CDO。
        // 早期只精确匹配原生类名，scan() 于是返回 0 个，所有动物都只显示 `3年`。
        assert!(is_subspecies_class("AnimalSubspeciesDataAsset"));
        assert!(is_subspecies_class("BP_AnimalSubspecies_DataAsset_C"));
        assert!(is_subspecies_class("Default__BP_AnimalSubspecies_DataAsset_C"));
        // 别把 UI / 群组这些"名字里也有 Subspecies"的类算进来
        assert!(!is_subspecies_class("WBP_Subspecies_State_C"));
        assert!(!is_subspecies_class("WBP_Subspecies_State_Segment_C"));
        assert!(!is_subspecies_class("BP_HerdAnimalSubspecies_C"));
        assert!(!is_subspecies_class("AsyncLoadSubspeciesConfigs"));
    }
}
