//! 会话 —— CLI 与 UI 共用的唯一入口。
//!
//! 一次 `refresh()` 完成：增量分桶 → 派生类 → 偏移自推（首次）→ 玩家定位 → 动物抽取 → 字段校验。
//! 上层（CLI / egui）只跟 `Session` 打交道，不直接碰 `Engine`，避免两边逻辑分叉。
//!
//! 铁律：**只读**。这里没有任何写内存或调用游戏函数的能力；
//! 需要写的东西在 `marker` / `semantic` 里，单独走 IPC 且受开关约束。

use std::sync::Arc;
use std::time::Instant;

use std::collections::HashMap;

use crate::animal::{self, Animal, CollectReport};
use crate::bucket::ClassBuckets;
use crate::config::Settings;
use crate::engine::Engine;
use crate::filter::{self, Enrich, FilterStats};
use crate::mem::Process;
use crate::objects::FNamePool;
use crate::player::{self, Player};
use crate::verify::{self, FieldHealth};

pub struct Session {
    pub engine: Engine,
    pub names: FNamePool<Arc<Process>>,
    pub buckets: ClassBuckets,
    pub base_class: Option<usize>,
    pub animals: Vec<Animal>,
    pub player: Option<Player>,
    pub health: FieldHealth,
    /// 语义补充信息（年龄类 / 星级 / 品质），键为 `unique_id`。
    /// 只能由游戏自己的函数给出，读内存读不出来；未取到的动物不在表里。
    pub enrich: HashMap<i32, Enrich>,
    /// 本轮采集的完整统计（剔除原因、耗时）
    pub report: Option<CollectReport>,
    /// 字段自推的自检消息（给人看，说清是"反射成功"还是"失败退回"）
    pub notes: Vec<String>,
    /// 本轮扫描总耗时（毫秒）
    pub scan_ms: f64,
    /// 已加载动物的最远距离（米）—— 范围滑杆的上限由实测决定
    pub max_loaded_m: f64,
    pub rounds: u64,
}

impl Session {
    /// 附着 + 完成首轮采集。失败只返回 Err，不 panic、不碰游戏。
    pub fn attach() -> Result<Session, String> {
        let engine = Engine::attach()?;
        let names = engine.names().ok_or("FNamePool 不可用")?;
        let mut s = Session {
            engine,
            names,
            buckets: ClassBuckets::new(),
            base_class: None,
            animals: Vec::new(),
            player: None,
            health: verify::check(&[]),
            enrich: HashMap::new(),
            report: None,
            notes: Vec::new(),
            scan_ms: 0.0,
            max_loaded_m: 0.0,
            rounds: 0,
        };
        s.refresh()?;
        Ok(s)
    }

    /// 一轮采集。幂等、可反复调用（增量缓存会把稳态压到 10 ms 量级）。
    pub fn refresh(&mut self) -> Result<(), String> {
        let t0 = Instant::now();
        let proc = self.engine.proc.clone();
        self.buckets.update(&*proc, &mut self.names, &self.engine.objects);

        if self.base_class.is_none() {
            self.base_class =
                animal::find_base_class(&self.buckets, "AnimalCharacter").or_else(|| {
                    animal::find_base_class(&self.buckets, "AnimalCharacterNoFur")
                });
        }

        // 偏移自推只在首次做（几百毫秒），之后靠运行时表
        if !animal::offsets_resolved() {
            if let Some(base) = self.base_class {
                let (offs, notes) = animal::resolve_offsets(&proc, &mut self.names, base);
                animal::install_offsets(offs);
                self.notes.extend(notes);
            }
        } else if self.notes.is_empty() {
            self.notes = animal::resolve_notes();
        }

        self.player = player::locate(&*proc, &mut self.names, &self.buckets);

        let Some(base) = self.base_class else {
            self.animals.clear();
            self.health = verify::check(&[]);
            self.scan_ms = t0.elapsed().as_secs_f64() * 1000.0;
            return Err("对象表里找不到 AnimalCharacter（世界还在加载？）".into());
        };

        let mut report = animal::collect(&*proc, &mut self.names, &mut self.buckets, base);

        // RelativeLocation 的第二跳反射需要一只活样本，只能在采集之后做（一次）
        if !animal::relative_location_resolved() {
            animal::mark_relative_attempted();
            if let Some(sample) = report.animals.first() {
                if let Some((off, note)) =
                    animal::resolve_relative_location(&proc, &mut self.names, sample.addr, animal::offsets().root_component)
                {
                    animal::patch_offsets(|o| o.relative_location = off);
                    self.notes.push(note);
                }
            }
        }

        self.health = verify::check(&report.animals);

        // 最远加载距离：用玩家位置算 3D 距离（没有玩家就用 0）
        self.max_loaded_m = match self.player.as_ref().and_then(|p| p.loc) {
            Some(p) => report
                .animals
                .iter()
                .filter_map(|a| a.distance_to(p))
                .fold(0.0f64, f64::max)
                / 100.0,
            None => 0.0,
        };

        // **搬**而不是 clone：早先这里复制一份、`report` 里又留一份，
        // 全图动物（每只带 3~4 个 String）于是在内存里存了两份，
        // 而且每秒重建 4 次。`Vec::append` 只挪指针，容量还能跨轮复用。
        self.animals.clear();
        self.animals.append(&mut report.animals);
        // 世界重载后 unique_id 会整批换掉，语义缓存必须同步收缩，否则越攒越大
        if !self.enrich.is_empty() {
            let alive: std::collections::HashSet<i32> =
                self.animals.iter().map(|a| a.unique_id).collect();
            self.enrich.retain(|id, _| alive.contains(id));
        }
        self.report = Some(report);
        self.rounds += 1;
        self.scan_ms = t0.elapsed().as_secs_f64() * 1000.0;
        Ok(())
    }

    /// 当前生效的字段偏移（给人看的表格）
    pub fn offsets(&self) -> animal::AnimalOffsets {
        animal::offsets()
    }

    /// 按设置筛出"应该显示的动物"，返回 (动物, 距离米, 过滤统计)。纯计算，无副作用。
    ///
    /// 半径先筛、条件后筛：这样"因为太远"和"因为不符合条件"是两笔清晰的账，
    /// UI 上可以分别告诉用户"远了多少只""条件筛掉多少只"。
    pub fn filtered(&self, s: &Settings) -> (Vec<(&Animal, f64)>, FilterStats, usize) {
        let player = self.player.as_ref().and_then(|p| p.loc);
        let radius = s.effective_radius(self.max_loaded_m);
        let mut out: Vec<(&Animal, f64)> = Vec::new();
        let mut stats = FilterStats::default();
        let mut radius_skipped = 0usize;

        for a in &self.animals {
            let dist_m = match (player, a.loc) {
                (Some(p), Some(_)) => a.distance_to(p).unwrap_or(f64::INFINITY) / 100.0,
                _ => 0.0,
            };
            if dist_m > radius {
                radius_skipped += 1;
                continue;
            }
            let e = self.enrich.get(&a.unique_id);
            if filter::passes_with(a, s, &self.health, e, &mut stats) {
                out.push((a, dist_m));
            }
        }
        out.sort_by(|x, y| x.1.partial_cmp(&y.1).unwrap_or(std::cmp::Ordering::Equal));
        (out, stats, radius_skipped)
    }

    /// 供 CLI 显示的物种清单：(游戏内动物名, 数量)，按数量降序。
    ///
    /// 按物种键聚合，所以同一物种的雄雌合在一行 —— 命令行与界面看到的是同一份口径。
    pub fn species_summary(&self) -> Vec<(String, usize)> {
        let mut names: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        let mut counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        for a in &self.animals {
            let n = crate::species::resolve(&a.class, &a.config_asset);
            *counts.entry(n.key.clone()).or_insert(0) += 1;
            names.entry(n.key).or_insert(n.name);
        }
        let mut v: Vec<(String, usize)> = counts
            .into_iter()
            .map(|(k, n)| (names.remove(&k).unwrap_or(k), n))
            .collect();
        v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        v
    }
}
