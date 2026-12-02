//! 字段可信度校验 —— 本项目与三个参考项目最大的差别。
//!
//! 参考项目在偏移失配时的表现是「静默读错数据」：反射失败退回硬编码，
//! 硬编码过期就按错误偏移解释内存，UI 上照样显示一个像模像样的数字。
//! 这是最坏的一类失效——用户看到 8 岁的成年鹿，其实是把 `RandomSeed` 当成了 `Age`。
//!
//! 这里改成**分布校验**：每轮采集后，对每个字段做一组"物理上必须成立"的检查。
//! 不过关就把字段标为不可用，UI 显示「—」，筛选器也不使用它。
//!
//! 判据全部是"如果偏移错了，几乎必然不成立"的类型：
//!   · unique_id 在一批样本里必须基本互不相同（读错字段会大量重复）
//!   · Age 必须在 0..=40 年（读成指针高位会得到天文数字）
//!   · fitness 必须在 (0, 1] 之间（读成 i32 会是 1e-38 或巨大值）
//!   · rarity 必须 <=3（枚举只有 4 个值）
//!   · 坐标必须有限且在合理世界范围内
//!
//! 只有 `Ok` 才允许参与筛选与显示；`Suspect` / `Unknown` 一律当作"没有这一列"。

use crate::animal::Animal;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// 通过：可以显示、可以筛选
    Ok,
    /// 可疑：偏移可能已漂移，禁止参与判断
    Suspect,
    /// 无样本：本图还没加载任何动物，无法判断（同样禁止参与判断）
    Unknown,
}

impl Status {
    pub fn usable(self) -> bool {
        matches!(self, Status::Ok)
    }

    pub fn label(self) -> &'static str {
        match self {
            Status::Ok => "可信",
            Status::Suspect => "可疑",
            Status::Unknown => "无样本",
        }
    }
}

#[derive(Debug, Clone)]
pub struct FieldCheck {
    pub field: &'static str,
    pub status: Status,
    pub detail: String,
}

#[derive(Debug, Clone, Default)]
pub struct FieldHealth {
    pub checks: Vec<FieldCheck>,
    pub sampled: usize,
}

impl FieldHealth {
    /// 字段是否可用于显示与筛选
    pub fn usable(&self, field: &str) -> bool {
        self.checks
            .iter()
            .find(|c| c.field == field)
            .map(|c| c.status.usable())
            .unwrap_or(false)
    }

    pub fn get(&self, field: &str) -> Option<&FieldCheck> {
        self.checks.iter().find(|c| c.field == field)
    }

    pub fn any_suspect(&self) -> bool {
        self.checks.iter().any(|c| c.status == Status::Suspect)
    }

    /// 一行摘要，给 CLI / 日志用
    pub fn summary(&self) -> String {
        let bad: Vec<String> = self
            .checks
            .iter()
            .filter(|c| c.status == Status::Suspect)
            .map(|c| format!("{}（{}）", c.field, c.detail))
            .collect();
        if self.sampled == 0 {
            return "无样本，无法校验字段".into();
        }
        if bad.is_empty() {
            format!("{} 个样本 · 全部字段通过校验", self.sampled)
        } else {
            format!("{} 个样本 · {} 个字段可疑：{}", self.sampled, bad.len(), bad.join("；"))
        }
    }
}

/// 对一批动物做字段校验。`n == 0` 时所有字段为 `Unknown`。
pub fn check(animals: &[Animal]) -> FieldHealth {
    let n = animals.len();
    let mut checks = Vec::with_capacity(6);
    if n == 0 {
        for field in ["unique_id", "age", "fitness", "rarity", "location", "species"] {
            checks.push(FieldCheck {
                field,
                status: Status::Unknown,
                detail: "本图尚未加载动物".into(),
            });
        }
        return FieldHealth { checks, sampled: 0 };
    }

    checks.push(check_unique_id(animals));
    checks.push(check_age(animals));
    checks.push(check_fitness(animals));
    checks.push(check_rarity(animals));
    checks.push(check_location(animals));
    checks.push(check_species(animals));

    FieldHealth { checks, sampled: n }
}

fn check_unique_id(a: &[Animal]) -> FieldCheck {
    let bad_sentinel = a.iter().filter(|x| x.unique_id == i32::MIN).count();
    let mut ids: Vec<i32> = a.iter().map(|x| x.unique_id).collect();
    ids.sort_unstable();
    let before = ids.len();
    ids.dedup();
    let dup = before - ids.len();
    // 样本里允许极少重复（同一只动物被两个类实例引用），超过 5% 一定是读错字段
    let ratio = dup as f64 / before as f64;
    if bad_sentinel > 0 {
        return FieldCheck {
            field: "unique_id",
            status: Status::Suspect,
            detail: format!("{bad_sentinel} 个样本读失败（偏移疑似漂移）"),
        };
    }
    if ratio > 0.05 {
        return FieldCheck {
            field: "unique_id",
            status: Status::Suspect,
            detail: format!("{} 个重复（{:.0}%），偏移疑似指向非唯一字段", dup, ratio * 100.0),
        };
    }
    FieldCheck {
        field: "unique_id",
        status: Status::Ok,
        detail: format!("{}/{before} 互异", ids.len()),
    }
}

fn check_age(a: &[Animal]) -> FieldCheck {
    let bad = a
        .iter()
        .filter(|x| x.age == i32::MIN || x.age < 0 || x.age > 40)
        .count();
    if bad * 4 > a.len() {
        // 超过 25% 越界 → 偏移错
        let sample = a.iter().map(|x| x.age).take(6).collect::<Vec<_>>();
        return FieldCheck {
            field: "age",
            status: Status::Suspect,
            detail: format!("{bad}/{} 越界（样本 {:?}）", a.len(), sample),
        };
    }
    let lo = a.iter().map(|x| x.age).min().unwrap_or(0);
    let hi = a.iter().map(|x| x.age).max().unwrap_or(0);
    FieldCheck {
        field: "age",
        status: Status::Ok,
        detail: format!("{lo}..{hi} 年，{bad} 个越界"),
    }
}

fn check_fitness(a: &[Animal]) -> FieldCheck {
    let ok = a
        .iter()
        .filter(|x| x.condition.is_finite() && x.condition > 0.0 && x.condition <= 1.001)
        .count();
    let ratio = ok as f64 / a.len() as f64;
    if ratio < 0.75 {
        let sample: Vec<String> = a.iter().take(5).map(|x| format!("{:.4}", x.condition)).collect();
        return FieldCheck {
            field: "fitness",
            status: Status::Suspect,
            detail: format!("仅 {:.0}% 落在 (0,1]（样本 {:?}）", ratio * 100.0, sample),
        };
    }
    let lo = a.iter().map(|x| x.condition).fold(f32::INFINITY, f32::min);
    let hi = a.iter().map(|x| x.condition).fold(f32::NEG_INFINITY, f32::max);
    FieldCheck {
        field: "fitness",
        status: Status::Ok,
        detail: format!("{:.0}%..{:.0}%", lo * 100.0, hi * 100.0),
    }
}

fn check_rarity(a: &[Animal]) -> FieldCheck {
    let bad = a.iter().filter(|x| x.rarity > 3).count();
    if bad * 4 > a.len() {
        return FieldCheck {
            field: "rarity",
            status: Status::Suspect,
            detail: format!("{bad}/{} 超出 0..=3", a.len()),
        };
    }
    let mut hist = [0usize; 4];
    for x in a {
        hist[(x.rarity as usize).min(3)] += 1;
    }
    FieldCheck {
        field: "rarity",
        status: Status::Ok,
        detail: format!("常规 {} / 优良 {} / 神话 {} / 非典型 {}", hist[0], hist[1], hist[2], hist[3]),
    }
}

fn check_location(a: &[Animal]) -> FieldCheck {
    let missing = a.iter().filter(|x| x.loc.is_none()).count();
    if missing * 4 > a.len() {
        return FieldCheck {
            field: "location",
            status: Status::Suspect,
            detail: format!("{missing}/{} 读不到坐标", a.len()),
        };
    }
    let far = a
        .iter()
        .filter_map(|x| x.loc)
        .map(|l| l[0].abs().max(l[1].abs()).max(l[2].abs()))
        .fold(0.0f64, f64::max);
    if !far.is_finite() || far > 1.0e7 {
        return FieldCheck {
            field: "location",
            status: Status::Suspect,
            detail: format!("坐标越界（最远分量 {far:.0} cm）"),
        };
    }
    FieldCheck {
        field: "location",
        status: Status::Ok,
        detail: format!("{}/{} 有坐标，最远分量 {:.0} cm", a.len() - missing, a.len(), far),
    }
}

fn check_species(a: &[Animal]) -> FieldCheck {
    let bad = a.iter().filter(|x| x.class.is_empty() || x.class == "?").count();
    if bad * 4 > a.len() {
        return FieldCheck {
            field: "species",
            status: Status::Suspect,
            detail: format!("{bad}/{} 类名为空", a.len()),
        };
    }
    // 物种数按物种键统计（雄雌算同一个物种），否则数字会是物种数的两倍
    let mut names: Vec<String> = a
        .iter()
        .map(|x| crate::species::key_of(&x.class, &x.config_asset))
        .collect();
    names.sort_unstable();
    names.dedup();
    FieldCheck {
        field: "species",
        status: Status::Ok,
        detail: format!("{} 个物种", names.len()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn animal(id: i32, age: i32, fit: f32, rar: u8, loc: Option<[f64; 3]>) -> Animal {
        Animal {
            index: 1,
            addr: 0x1000,
            class_ptr: 0x2000,
            class: "BP_Test_M_C".into(),
            name: "BP_Test_M_C_1".into(),
            config_asset: "DA_AnimalConfig_Test_M".into(),
            anomaly: false,
            unique_id: id,
            age,
            condition: fit,
            rarity: rar,
            loc,
        }
    }

    #[test]
    fn healthy_batch_passes() {
        let a: Vec<Animal> = (0..20)
            .map(|i| animal(1000 + i, 3 + (i % 5), 0.5, 0, Some([0.0, 0.0, 0.0])))
            .collect();
        let h = check(&a);
        assert!(h.usable("age"), "{}", h.summary());
        assert!(h.usable("fitness"), "{}", h.summary());
        assert!(h.usable("unique_id"), "{}", h.summary());
    }

    #[test]
    fn duplicate_ids_are_flagged() {
        // 偏移读错到"同物种内不唯一"的字段时的典型形态
        let a: Vec<Animal> = (0..20).map(|_| animal(7, 5, 0.5, 0, Some([0.0; 3]))).collect();
        let h = check(&a);
        assert!(!h.usable("unique_id"));
        assert_eq!(h.get("unique_id").unwrap().status, Status::Suspect);
    }

    #[test]
    fn fitness_off_scale_is_flagged() {
        // 把 i32 当 f32 读的典型结果：极大或极小
        let a: Vec<Animal> = (0..20)
            .map(|i| animal(1000 + i, 5, 123456.0, 0, Some([0.0; 3])))
            .collect();
        assert!(!check(&a).usable("fitness"));
    }

    #[test]
    fn age_out_of_range_is_flagged() {
        let a: Vec<Animal> = (0..20)
            .map(|i| animal(1000 + i, 987_654, 0.5, 0, Some([0.0; 3])))
            .collect();
        assert!(!check(&a).usable("age"));
    }

    #[test]
    fn empty_batch_is_unknown_not_ok() {
        let h = check(&[]);
        assert_eq!(h.get("age").unwrap().status, Status::Unknown);
        assert!(!h.usable("age"), "无样本时不允许当作可信");
    }
}
