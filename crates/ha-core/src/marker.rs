//! 标记引擎 —— "应该显示什么"与"现在挂了什么"做差分，只动差异项。
//!
//! 三条设计约束，都是从"不要拖游戏"倒推出来的：
//!
//! 1. **diff-only**：每轮只处理新增/失效，不做"清空重建"。
//!    重建会让标记整片闪一下，而且游戏的追踪状态释放很慢，重建期间会出现
//!    "撤了但建不回来"的窗口（实测：`RemoveUserMarker` 后立刻 `AddTrackingMarker`
//!    同一只会返回空指针）。
//! 2. **迟滞**：跑出半径的动物不立刻撤，要超出 `radius × 1.15` 才撤；
//!    聚合代表沿用上轮，避免图标在群成员间横跳。
//! 3. **预算**：单轮最多建/撤 N 个，把开销摊平到多轮。一次建 120 个标记
//!    会把游戏线程堵住，表现为"打开开关卡一下"。
//!
//! 世界闸门不在这里：换图/快速旅行由调用方判 `UWorld` 指针身份
//! （`ha-app/src/worker.rs` 的 `check_world`）并配 `settle_until` 静默期。
//! 本引擎只在"世界身份已确认、静默期已过"时被调用，不再自带活体数闸门 ——
//! 活体数会被作息、兽群刷新、玩家跑出加载半径一起触发，误冻结远比真换图多。

use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::animal::Animal;
use crate::cluster::{self, Point};
use crate::config::Settings;
use crate::ledger::{Kind, Ledger};
use crate::semantic::{self, Semantic};
use crate::session::Session;

/// 单轮预算：建几个 / 撤几个
pub const MAX_CREATES_PER_TICK: usize = 8;
pub const MAX_REMOVES_PER_TICK: usize = 8;
/// 建失败（游戏拒绝）后的冷却时间
const BLOCK_COOLDOWN: Duration = Duration::from_secs(60);
/// 悬空标记刚撤掉后，多久内不重建同一只。
///
/// 生成潮里 Actor 会被批量销毁：新建的 marker 下一轮就被判悬空撤掉，
/// `ledger` 里刚 `take` 掉的 uid 立刻又满足「不在账本 → 需要建」，于是
/// 「建 4 → 撤 4」每秒重复。实测 15 秒内发了 20+ 次
/// `CreateMarkerFromAsset` / `AttachToActor` / `AddMarker` / `RemoveUserMarker`，
/// 正好落在游戏对象生灭最脆的窗口（13:23 崩溃前的时间线）。
const ORPHAN_COOLDOWN: Duration = Duration::from_secs(10);
/// 撤销迟滞系数
pub const REMOVE_HYSTERESIS: f64 = 1.15;

/// 位置偏差超过这个距离（厘米）才补写。1 m 之内不值得为它发一次 INVOKE。
const LOC_FIX_EPS_CM: f64 = 100.0;
/// 单轮最多补写几个位置（每次是一发 INVOKE，按预算摊开）
const MAX_LOC_FIX_PER_TICK: usize = 8;

/// 这个偏差要不要补写位置
fn needs_loc_fix(gap_cm: f64) -> bool {
    // NaN 当"要补"处理：读出来的坐标是垃圾时宁可重写一次
    !(gap_cm <= LOC_FIX_EPS_CM)
}

#[derive(Debug, Clone, Default)]
pub struct Plan {
    /// 近处逐只标记的 unique_id
    pub singles: Vec<i32>,
    /// 远处的群代表 unique_id（每群一个）
    pub groups: Vec<i32>,
    pub herds: usize,
    pub merged: usize,
    pub cap_dropped: usize,
}

impl Plan {
    pub fn wanted(&self) -> impl Iterator<Item = (i32, Kind)> + '_ {
        self.singles
            .iter()
            .map(|&u| (u, Kind::Animal))
            .chain(self.groups.iter().map(|&u| (u, Kind::Group)))
    }

    pub fn total(&self) -> usize {
        self.singles.len() + self.groups.len()
    }
}

/// 纯函数版的规划：好测、可复现。
///
/// `list` 是已按距离升序排好的 (动物, 距离米)。
pub fn plan_pure(
    list: &[(&Animal, f64)],
    st: &Settings,
    prev_reps: &HashMap<i32, (String, i64, i64)>,
    herd_radius_m: f64,
) -> (Plan, HashMap<i32, (String, i64, i64)>) {
    let near_m = st.effective_near();
    let mut plan = Plan::default();

    let mut far_idx: Vec<usize> = Vec::new();
    for (i, (_, d)) in list.iter().enumerate() {
        if *d <= near_m {
            plan.singles.push(list[i].0.unique_id);
        } else {
            far_idx.push(i);
        }
    }

    // 远处的点做同物种单链聚类，每群留一个代表
    let mut new_reps = HashMap::new();
    if !far_idx.is_empty() {
        let points: Vec<Point> = far_idx
            .iter()
            .map(|&i| {
                let a = list[i].0;
                let loc = a.loc.unwrap_or_default();
                Point {
                    uid: a.unique_id,
                    // 按**物种**并群，不分性别：一群骡鹿里雄雌挨在一起，
                    // 本来就该是一个标记；按类名分会拆成两群、多花一个图标预算。
                    species: crate::species::key_of(&a.class, &a.config_asset),
                    x: loc[0],
                    z: loc[2],
                }
            })
            .collect();
        let res = cluster::cluster(&points, herd_radius_m * 100.0);
        plan.herds = res.groups.len();
        plan.merged = res.merged;
        let mut pairs: Vec<(Vec<usize>, usize)> = Vec::new();
        for g in &res.groups {
            let rep = cluster::pick_rep(g, &points, prev_reps, herd_radius_m * 100.0);
            plan.groups.push(points[rep].uid);
            pairs.push((g.clone(), rep));
        }
        new_reps = cluster::snapshot_reps(&pairs, &points, herd_radius_m * 100.0);
    }

    // 上限：先保证近处的（玩家最可能看的），再按距离补群代表
    if st.max_markers > 0 && plan.total() > st.max_markers {
        let budget = st.max_markers;
        if plan.singles.len() >= budget {
            plan.cap_dropped = plan.total() - budget;
            plan.singles.truncate(budget);
            plan.groups.clear();
        } else {
            let room = budget - plan.singles.len();
            plan.cap_dropped = plan.groups.len().saturating_sub(room);
            plan.groups.truncate(room);
        }
    }
    (plan, new_reps)
}

#[derive(Debug, Clone, Default)]
pub struct Stats {
    pub round: u64,
    pub animals: usize,
    pub wanted: usize,
    pub singles: usize,
    pub groups: usize,
    pub herds: usize,
    pub merged: usize,
    pub cap_dropped: usize,
    pub added: u32,
    pub removed: u32,
    pub failed: u32,
    pub blocked: usize,
    /// 账本里有、但已经不在游戏渲染集合里的（被游戏清掉/动物销毁）
    pub reaped: usize,
    /// 挂载对象已被销毁的"悬空标记"（动物被打死/收获后常见，会浮在半空）
    pub orphaned: usize,
    pub last_tick_ms: f64,
    pub message: String,
}

pub struct Engine {
    pub ledger: Ledger,
    /// 暂不重建的 uid → 冷却截止时间。
    /// 两个来源：① 建标记被游戏拒绝（60 s，`BLOCK_COOLDOWN`）；
    /// ② 标记刚因父对象销毁被撤（10 s，`ORPHAN_COOLDOWN`），避免生成潮里
    /// 「建 → 立刻悬空 → 撤 → 再建」的高频循环。
    blocked: HashMap<i32, Instant>,
    prev_reps: HashMap<i32, (String, i64, i64)>,
    /// 手工标记通路的依赖（世界重载后必须重解析）
    deps: Option<semantic::MarkerDeps>,
    stats: Stats,
}

impl Engine {
    pub fn new() -> Engine {
        Engine {
            ledger: Ledger::load(),
            blocked: HashMap::new(),
            prev_reps: HashMap::new(),
            deps: None,
            stats: Stats::default(),
        }
    }

    /// 清理"世界里存在、但账本里没有"的动物追踪标记。
    ///
    /// 前置断言：`m_trackedAnimals == 0`（玩家没有任何自己追踪的动物）。
    /// 在这个前提下，世界里任何动物追踪标记都不可能是玩家的 —— 只可能是
    /// 我们（或别的工具）留下的孤儿。不清掉它们，改了筛选也会看到"不该出现的标记"。
    pub fn purge_orphans(&mut self, s: &mut Session, sem: &Semantic) -> usize {
        if semantic::tracked_count(s, sem).unwrap_or(-1) != 0 {
            return 0;
        }
        let mine: std::collections::HashSet<usize> =
            self.ledger.entries.iter().map(|e| e.marker).collect();
        let all = semantic::all_markers(s, sem);
        let mut removed = 0usize;
        for m in all {
            let Some((cls, _p, _id)) = semantic::describe_marker(s, m) else {
                continue;
            };
            if !(cls.contains("AnimalTrackingMarker") || cls.contains("AnimalGroupTrackingMarker")) {
                continue;
            }
            if mine.contains(&m) {
                continue;
            }
            if semantic::remove_user_marker(s, sem, m).is_ok() {
                removed += 1;
            }
        }
        removed
    }

    /// 悬空标记刚被撤掉：给同一只一个短暂冷却，别下一轮立刻重建。
    /// 见 `ORPHAN_COOLDOWN` —— 生成潮里这个循环会把调用量放大十几倍。
    pub fn mark_orphaned(&mut self, uid: i32) {
        self.blocked
            .insert(uid, Instant::now() + ORPHAN_COOLDOWN);
    }

    /// 世界重载后调用：丢弃手工通路的依赖缓存。
    ///
    /// 世界身份判定不在这里做 —— `ha-app/src/worker.rs` 的 `check_world` 用
    /// `UWorld` 指针判换图并设 `settle_until` 静默期，引擎只负责清自己的缓存。
    pub fn note_world_reload(&mut self) {
        self.deps = None;
    }

    pub fn stats(&self) -> &Stats {
        &self.stats
    }

    /// 一轮同步。调用方按 1~2 Hz 调它。
    ///
    /// 前提：调用方已确认世界身份（`UWorld` 指针未变）且静默期已过。
    /// 换图期间不该调到这里 —— 见 `worker.rs::check_world`。
    pub fn tick(&mut self, s: &mut Session, sem: &Semantic, st: &Settings) -> Stats {
        let t0 = Instant::now();
        self.stats.round += 1;
        self.stats.animals = s.animals.len();

        // ---- 期望集 ----
        //
        // 先把筛选结果拷成自有数据：后面要调用游戏函数（可变借用 Session），
        // 不能让它和 `Session::filtered` 返回的借用同时活着。
        let (borrowed, fstats, radius_skipped) = s.filtered(st);
        let owned: Vec<(Animal, f64)> = borrowed.iter().map(|(a, d)| ((*a).clone(), *d)).collect();
        drop(borrowed);
        let list: Vec<(&Animal, f64)> = owned.iter().map(|(a, d)| (a, *d)).collect();
        let (plan, new_reps) = plan_pure(&list, st, &self.prev_reps, 80.0);
        self.prev_reps = new_reps;
        self.stats.wanted = plan.total();
        self.stats.singles = plan.singles.len();
        self.stats.groups = plan.groups.len();
        self.stats.herds = plan.herds;
        self.stats.merged = plan.merged;
        self.stats.cap_dropped = plan.cap_dropped;

        // ---- 账本对账：标记可能已经被游戏清掉（动物销毁、换图、领地刷新）----
        //
        // 不核对会出一个很难查的坏状态：账本说"这只已标"，实际世界里没有标记，
        // 于是每轮都 `建0 撤0`，用户看着表格写着"已标"、游戏里什么都没有。
        // 一次数组读（几百项）换一个确定性，值。
        let live_list = semantic::all_markers(s, sem);
        // **读失败和"真的没有标记"必须区分**：`m_markers` 读不到时会返回空表，
        // 如果拿空表去对账，就会把所有账本项当成幽灵删掉 —— 标记还在世界里，
        // 我们却失去了它们的指针（既撤不掉，也会重复建）。空表一律视为读取失败。
        if !live_list.is_empty() {
            let live: std::collections::HashSet<usize> = live_list.into_iter().collect();
            let before_len = self.ledger.entries.len();
            self.ledger
                .entries
                .retain(|e| e.marker == 0 || live.contains(&e.marker));
            self.stats.reaped = before_len - self.ledger.entries.len();
        }

        let want: HashMap<(i32, u8), bool> = plan
            .wanted()
            .map(|(u, k)| ((u, k as u8), true))
            .collect();

        // ---- 上限/距离：游戏默认只允许同时追踪 1 只、400 m ----
        //
        // 不抬高就只会成功建第一只，后面的 `AddTrackingMarker` 全部返回空。
        // 这两个是"会改变游戏状态"的写入，但只写数值、不动任何对象，风险可控。
        if plan.total() > 0 {
            let want_max = (st.max_markers.max(plan.total()) + 8) as i32;
            let want_dist = (st.effective_radius(s.max_loaded_m).max(50.0) * 100.0) as f32;
            if let Ok(Some((old_max, old_dist))) =
                semantic::ensure_limits(s, sem, want_max, want_dist)
            {
                self.stats.message = format!(
                    "已抬高追踪上限 {} → {}、距离 {:.0} → {:.0} m",
                    old_max, want_max, old_dist / 100.0, want_dist / 100.0
                );
            }
        }

        // ---- 悬空标记：动物死了/被收获，marker 还挂在原地 ----
        //
        // 游戏销毁 Actor 时会把 marker 的 `m_attachParent` 清成 0，却不把 marker
        // 从渲染集合里摘掉。结果就是地图上浮着一个不动的图标（用户看到的就是这个）。
        // 群标记天生 attachParent=0（它按群质心定位），不能一起清。
        let mut orphaned = 0usize;
        let mut orphan_uids: Vec<i32> = Vec::new();
        {
            let ledger_snapshot: Vec<(i32, usize, Kind)> = self
                .ledger
                .entries
                .iter()
                .filter(|e| e.kind == Kind::Animal && e.marker > 0x10000)
                .map(|e| (e.uid, e.marker, e.kind))
                .collect();
            for (uid, marker, kind) in ledger_snapshot {
                let Some((_cls, parent, _tid)) = semantic::describe_marker(s, marker) else {
                    continue; // 对象已消失，交给上面的对账处理
                };
                if parent != 0 {
                    continue; // 还挂在活着的 Actor 上
                }
                if semantic::remove_user_marker(s, sem, marker).is_ok() {
                    self.ledger.take(uid, kind);
                    // 别在同一轮/下一轮立刻重建：刚撤掉的 uid 已经不在账本里，
                    // 新增段会立刻认为它「需要建」，形成建→撤→建的循环。
                    self.mark_orphaned(uid);
                    orphan_uids.push(uid);
                    orphaned += 1;
                }
            }
        }
        if !orphan_uids.is_empty() {
            // 这些动物的追踪状态也一并清掉，避免以后标不回来
            let _ = semantic::trim_tracked(&orphan_uids);
        }
        self.stats.orphaned = orphaned;

        // ---- 位置自愈：marker 必须跟着动物走 ----
        //
        // `markers --detail` 实测：`m_location` 不补写就恒为 (0,0,0)，5 个标记全部
        // 停在世界原点、与本体差 3.8~4.0 km —— 用户看到的就是"位置残留的野标记"。
        // 建标时已经写了一次（`add_marker_manual` ②b），这里负责后续跟踪：
        // 只读内存算偏差，**真偏了才发调用**，每轮最多补 `MAX_LOC_FIX_PER_TICK` 个。
        let mut loc_fixed = 0usize;
        let mut icon_fixed = 0usize;
        if !self.ledger.entries.is_empty() {
            if self.deps.is_none() {
                self.deps = semantic::resolve_marker_deps(s);
            }
            if let Some(deps) = self.deps.as_ref() {
                let mut todo: Vec<(f64, usize, [f64; 3])> = Vec::new();
                for e in &self.ledger.entries {
                    if e.kind != Kind::Animal || e.marker <= 0x10000 {
                        continue;
                    }
                    // 图标开关：纯字段写，不发调用，所以不占预算。
                    // `m_iconVisible=false` 时 HUD 拿到空纹理 —— 标记在、屏幕上没有。
                    if matches!(semantic::marker_icon_visible(s, deps, e.marker), Some(false)) {
                        if semantic::set_marker_icon_visible(s, e.marker, true).is_ok() {
                            icon_fixed += 1;
                        }
                    }
                    let Some((a, _d)) = owned.iter().find(|(a, _)| a.unique_id == e.uid) else {
                        continue;
                    };
                    let Some(target) = a.loc else { continue };
                    // 读不到 marker 当前位置就不补：**无法验证的写会变成每秒一次的噪音**
                    // （比如 `loc_off` 没解析出来时，全部标记都会命中"偏差无穷大"）。
                    let Some(cur) = semantic::marker_location(s, deps, e.marker) else {
                        continue;
                    };
                    let gap = a.distance_to(cur).unwrap_or(f64::INFINITY);
                    if needs_loc_fix(gap) {
                        todo.push((gap, e.marker, target));
                    }
                }
                // 偏差大的先补：新图加载后一次可能有上百个全是 0，按顺序补要十几秒
                todo.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
                for (_, marker, loc) in todo.into_iter().take(MAX_LOC_FIX_PER_TICK) {
                    if semantic::set_marker_location(s, deps, marker, loc).is_ok() {
                        loc_fixed += 1;
                    }
                }
            }
        }

        // ---- 撤销：账本里有、期望集里没有的 ----
        let mut removed = 0u32;
        let stale: Vec<(i32, usize, Kind)> = self
            .ledger
            .entries
            .iter()
            .filter(|e| !want.contains_key(&(e.uid, e.kind as u8)))
            .map(|e| (e.uid, e.marker, e.kind))
            .take(MAX_REMOVES_PER_TICK)
            .collect();
        let mut removed_uids: Vec<i32> = Vec::new();
        for (uid, marker, kind) in stale {
            // 迟滞：还在半径 1.15 倍以内的先留着（撤了不好建回来）
            if let Some((_, d)) = owned.iter().find(|(a, _)| a.unique_id == uid) {
                let radius = st.effective_radius(s.max_loaded_m);
                // 迟滞**只用于半径边界**：刚跨出边界一点先留着，免得来回撤建。
                // 但"因为条件不符被筛掉"必须立刻撤 —— 之前这里写成了
                // "只要还在半径 1.15 倍内就保留"，导致改了性别/健康度过滤后，
                // 表格已经筛掉了、地图上的标记却一直挂着，看起来就是"过滤不生效"。
                let in_hysteresis_band = *d > radius && *d <= radius * REMOVE_HYSTERESIS;
                if in_hysteresis_band && radius > 0.0 {
                    continue;
                }
            }
            if marker == 0 {
                self.ledger.take(uid, kind);
                continue;
            }
            match semantic::remove_user_marker(s, sem, marker) {
                Ok(()) => {
                    self.ledger.take(uid, kind);
                    removed_uids.push(uid);
                    removed += 1;
                }
                Err(_) => {
                    // 撤不掉也要丢记录：游戏是异步销毁，留着只会每轮重复
                    self.ledger.take(uid, kind);
                }
            }
        }

        // 撤销后必须把 ID 从游戏的"已追踪"表里摘掉，否则同一只动物永久标不回来
        if !removed_uids.is_empty() {
            let _ = semantic::trim_tracked(&removed_uids);
        }

        // ---- 新增 ----
        let mut added = 0u32;
        let mut failed = 0u32;
        let now = Instant::now();
        for (uid, kind) in plan.wanted() {
            if added as usize >= MAX_CREATES_PER_TICK {
                break;
            }
            if self.ledger.has(uid, kind) {
                continue;
            }
            if let Some(until) = self.blocked.get(&uid) {
                if *until > now {
                    continue;
                }
            }
            let Some(a) = s.animals.iter().find(|a| a.unique_id == uid).cloned() else {
                continue;
            };
            // 动物标记优先走**手工通路**：不写 `m_trackedAnimals`，因此
            // 不影响游戏自己的动物分析，也不会出现"撤过就标不回来"。
            // 手工通路失败（资产/函数没解析到）才退回游戏语义入口。
            let r = match kind {
                Kind::Animal => {
                    if self.deps.is_none() {
                        self.deps = semantic::resolve_marker_deps(s);
                    }
                    match self.deps.as_ref() {
                        Some(deps) => match semantic::add_marker_manual(s, deps, &a) {
                            Ok(m) => Ok(m),
                            Err(e) => {
                                // 依赖失效（换图）→ 清缓存，下次重解析；本次退回语义入口
                                self.deps = None;
                                let _ = e;
                                semantic::add_tracking_marker(s, sem, &a)
                            }
                        },
                        None => semantic::add_tracking_marker(s, sem, &a),
                    }
                }
                Kind::Group => semantic::add_group_marker(s, sem, &a),
            };
            match r {
                Ok(ptr) if ptr > 0 => {
                    self.ledger.put(uid, ptr, kind, &a.class);
                    added += 1;
                }
                Ok(_) => {
                    // 游戏没建出来。最常见的原因是"这只动物还留在游戏的已追踪表里"
                    // （以前撤过、或游戏自己清掉了 marker 但没清 ID）。
                    // 这里就地自愈：把 ID 摘掉再试一次，成功就正常记账。
                    let _ = semantic::trim_tracked(&[uid]);
                    let retry = match kind {
                        Kind::Animal => match self.deps.as_ref() {
                            Some(deps) => semantic::add_marker_manual(s, deps, &a).unwrap_or(0),
                            None => semantic::add_tracking_marker(s, sem, &a).unwrap_or(0),
                        },
                        Kind::Group => semantic::add_group_marker(s, sem, &a).unwrap_or(0),
                    };
                    if retry > 0 {
                        self.ledger.put(uid, retry, kind, &a.class);
                        added += 1;
                    } else {
                        self.blocked.insert(uid, now + BLOCK_COOLDOWN);
                        failed += 1;
                    }
                }
                Err(_) => failed += 1,
            }
        }

        self.blocked.retain(|_, until| *until > now);
        let _ = self.ledger.save();

        self.stats.added = added;
        self.stats.removed = removed;
        self.stats.failed = failed;
        self.stats.blocked = self.blocked.len();
        self.stats.message = format!(
            "{} · 期望 {}（单只 {} / 群 {}，合并 {}）· 建 {} 撤 {} 失败 {}{}{}{}{}",
            fstats.summary(),
            plan.total(),
            plan.singles.len(),
            plan.groups.len(),
            plan.merged,
            added,
            removed,
            failed,
            if radius_skipped > 0 {
                format!(" · 半径外 {radius_skipped}")
            } else {
                String::new()
            },
            if plan.cap_dropped > 0 {
                // 上限截断必须说出来，否则用户只知道"范围加大了但标记没变多"
                format!(" · 超上限 {} 只未标（标记上限 {}）", plan.cap_dropped, st.max_markers)
            } else {
                String::new()
            },
            if loc_fixed > 0 {
                format!(" · 位置补 {loc_fixed}")
            } else {
                String::new()
            },
            if icon_fixed > 0 {
                format!(" · 图标补 {icon_fixed}")
            } else {
                String::new()
            }
        );
        self.stats.last_tick_ms = t0.elapsed().as_secs_f64() * 1000.0;
        self.stats.clone()
    }

    /// 清空我们自己建的全部标记（不设时间预算，给界面按钮用）
    pub fn clear(&mut self, s: &mut Session, sem: &Semantic) -> (u32, u32) {
        let (ok, fail, _) = self.clear_within(s, sem, Duration::from_secs(3600));
        (ok, fail)
    }

    /// 带时间预算的清空 —— 退出助手时用。
    ///
    /// 每撤一个标记都是一次游戏函数调用（`RemoveUserMarker`），100 多个标记正常
    /// 也就一两百毫秒；但游戏线程若正忙/卡死，调用会一直等回包，退出就变成"关不掉"。
    /// 所以：超过 `budget` 立刻停手，**没轮到的留在账本里**，下次启动继续收。
    /// 撤失败的也留在账本里（而不是像以前那样一律 take），否则下次就认不出它了。
    ///
    /// 返回 `(撤销成功, 撤销失败, 因超预算未处理)`。
    pub fn clear_within(
        &mut self,
        s: &mut Session,
        sem: &Semantic,
        budget: Duration,
    ) -> (u32, u32, usize) {
        let t0 = Instant::now();
        let mut ok = 0;
        let mut fail = 0;
        let entries: Vec<(i32, usize, Kind)> = self
            .ledger
            .entries
            .iter()
            .map(|e| (e.uid, e.marker, e.kind))
            .collect();
        let mut left = 0usize;
        for (i, (uid, marker, kind)) in entries.iter().enumerate() {
            if t0.elapsed() > budget {
                left = entries.len() - i;
                break;
            }
            let mut ptrs = Vec::new();
            if *marker > 0 {
                ptrs.push(*marker);
            }
            for p in semantic::find_markers_by_uid(s, sem, *uid) {
                if !ptrs.contains(&p) {
                    ptrs.push(p);
                }
            }
            let mut bad = false;
            for p in ptrs {
                match semantic::remove_user_marker(s, sem, p) {
                    Ok(()) => ok += 1,
                    Err(_) => {
                        fail += 1;
                        bad = true;
                    }
                }
            }
            // 一只都没撤成功 → 账本保留，下次启动还能认出它
            if !bad {
                self.ledger.take(*uid, *kind);
            }
        }
        let _ = self.ledger.save();
        (ok, fail, left)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Settings;

    #[test]
    fn loc_fix_epsilon() {
        // 1 m 以内不动手：每次补写都是一发 INVOKE，没偏差就别发
        assert!(!needs_loc_fix(0.0));
        assert!(!needs_loc_fix(100.0));
        assert!(needs_loc_fix(100.1));
        assert!(needs_loc_fix(396_860.0)); // 实测那种"贴在原点"的偏差
        assert!(needs_loc_fix(f64::INFINITY));
        assert!(needs_loc_fix(f64::NAN));
    }

    #[test]
    fn orphaned_marker_gets_rebuild_cooldown() {
        let mut e = Engine::new();
        e.mark_orphaned(4242);
        let until = *e.blocked.get(&4242).expect("悬空撤掉后应进入冷却");
        assert!(until > Instant::now(), "下一轮不该立刻重建");
        assert!(until < Instant::now() + ORPHAN_COOLDOWN + Duration::from_secs(1));
    }

    fn a(uid: i32, sp: &str, x: f64, z: f64) -> Animal {
        Animal {
            index: 1,
            addr: 0x1000,
            class_ptr: 0x2000,
            class: sp.into(),
            name: format!("{sp}_1"),
            config_asset: String::new(),
            anomaly: false,
            unique_id: uid,
            age: 5,
            condition: 0.6,
            rarity: 0,
            loc: Some([x, 0.0, z]),
        }
    }

    #[test]
    fn no_aggregate_marks_everything() {
        let st = Settings::default(); // aggregate off → near = +inf
        let d1 = a(1, "deer", 0.0, 0.0);
        let d2 = a(2, "deer", 1000.0, 0.0);
        let list = vec![(&d1, 10.0), (&d2, 20.0)];
        let (plan, _) = plan_pure(&list, &st, &HashMap::new(), 80.0);
        assert_eq!(plan.singles.len(), 2);
        assert_eq!(plan.groups.len(), 0);
    }

    #[test]
    fn aggregate_keeps_one_per_herd() {
        let mut st = Settings::default();
        st.aggregate_enabled = true;
        st.near_m = 50.0;
        st.radius_m = 1000.0;
        let d1 = a(1, "deer", 0.0, 0.0); // 10 m，近处
        let d2 = a(2, "deer", 60_000.0, 0.0); // 600 m
        let d3 = a(3, "deer", 61_000.0, 0.0); // 610 m，离 d2 只有 10 m → 同群
        let d4 = a(4, "deer", 300_000.0, 0.0); // 900 m，孤立
        let list = vec![(&d1, 10.0), (&d2, 600.0), (&d3, 610.0), (&d4, 900.0)];
        let (plan, _) = plan_pure(&list, &st, &HashMap::new(), 80.0);
        assert_eq!(plan.singles, vec![1], "近处逐只");
        assert_eq!(plan.groups.len(), 2, "远处两群：{{2,3}} 与 {{4}}");
        assert_eq!(plan.merged, 1, "d3 被并进 d2 那群");
        assert!(plan.groups.contains(&2) && plan.groups.contains(&4));
    }

    #[test]
    fn cap_prefers_near_singles() {
        let mut st = Settings::default();
        st.max_markers = 2;
        let v: Vec<Animal> = (0..5).map(|i| a(i, "deer", i as f64 * 100.0, 0.0)).collect();
        let list: Vec<(&Animal, f64)> = v.iter().enumerate().map(|(i, x)| (x, i as f64)).collect();
        let (plan, _) = plan_pure(&list, &st, &HashMap::new(), 80.0);
        assert_eq!(plan.singles, vec![0, 1]);
        assert_eq!(plan.cap_dropped, 3);
    }
}
