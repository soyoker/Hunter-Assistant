//! 游戏交互调度层：执行器在线检测、按需注入、星级补全、标记下发。
//!
//! 只读字段的采集在 `collector.rs`；本文件只做"需要问游戏 / 写游戏"的部分。
//! 所有调用都受节流与退避约束，游戏线程不响应时整批静默，避免把卡顿拖长。

use crate::{
    agent,
    collector::{self, Collector, Snapshot},
};
use ha_core::{
    mapdata,
    rpc,
    semantic::{self, GroupCounts, MarkerDeps, Semantic},
};
use std::{
    collections::{HashMap, HashSet},
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

/// 有值后多久再问一次
const ENRICH_TTL: Duration = Duration::from_secs(60);
/// 游戏明确说"没有"（如雌兽无奖杯评级）后多久再问
const EMPTY_TTL: Duration = Duration::from_secs(180);
/// 没问到时多久重试
const RETRY_AFTER: Duration = Duration::from_secs(8);
/// 数据尚未初始化（fitness=0）的个体先让路
const NOT_READY_DELAY: Duration = Duration::from_secs(2);
/// 刚被扫到的个体先别问，它可能还在生成流程里
const NEW_ANIMAL_GRACE: Duration = Duration::from_secs(2);
/// 单轮最多问几只（每次提问 = 一次游戏线程调用）
const ENRICH_PER_TICK: usize = 2;
/// 游戏线程不响应后的静默基数
const COOL_BASE: Duration = Duration::from_secs(10);
/// 单轮最多处理几个标记请求
const MARKS_PER_TICK: usize = 8;
/// 「游戏线程不响应」的连续次数上限（退避用）
const STUCK_STREAK_MAX: u32 = 4;
/// 已标记动物从采集列表消失后，观察多久才回收它的标记。
/// 世界流送/加载抖动时动物会短暂读不到，一帧消失不代表真的没了。
const MARK_REAP_GRACE: Duration = Duration::from_secs(3);
/// 回收失败后的重试间隔。回收有自己的退避，不与星级补全共用冷却 ——
/// 拾取后游戏线程忙时，enrich 会把全局冷却拉到几十秒，回收不该跟着一起等。
const REAP_RETRY: Duration = Duration::from_secs(3);
/// 群体公母数缓存有效期。领地的公母数是游戏按群维护的，变化远慢于个体属性。
const GROUP_TTL: Duration = Duration::from_secs(30);
/// 每轮最多取几只动物的群体数据（每次 = 一次游戏线程 INVOKE）
const GROUP_PER_TICK: usize = 3;

pub(crate) struct Controller {
    collector: Collector,
    sem: Option<Semantic>,
    sem_generation: u64,
    /// 每只动物第一次被扫到的时间
    seen_at: HashMap<i32, Instant>,
    /// 星级补全的下次提问时间
    enrich_due: HashMap<i32, Instant>,
    /// 补全/写入的静默期截止
    cool_until: Instant,
    stuck_streak: u32,
    /// 本工具建过的标记：unique_id → marker 地址
    marked: HashMap<i32, usize>,
    /// 已标记动物首次"不在采集列表里"的时间。
    /// 死亡/拾取后动物会从列表消失，但 marker 对象不会自己从渲染集合里出去，
    /// 需要连续消失超过 MARK_REAP_GRACE 才回收，避开流送抖动。
    missing_since: HashMap<i32, Instant>,
    /// 手工标记通路的依赖（造 marker + 挂到动物 + 进渲染集合）。
    /// 不写游戏的追踪表，因此不受"同时只追踪 1 只"的上限约束。
    marker_deps: Option<MarkerDeps>,
    /// 待处理标记请求（来自界面）
    pending: Vec<(Vec<i64>, bool)>,
    last_inject: Instant,
    last_ping: Instant,
    agent_online: bool,
    /// 当前世界身份（换图/快速旅行会变）
    world: Option<usize>,
    /// 心跳：每 15 秒一行，日志停在哪就能判断进程是正常退出还是被强杀
    heartbeat: Instant,
    /// 回收专用冷却，与星级补全的 cool_until 独立
    reap_cool_until: Instant,
    /// 群体公母数缓存：unique_id → (数量, 到期时间)
    group_cache: HashMap<i32, (GroupCounts, Instant)>,
    /// 群体查询的下次到期时间
    group_due: HashMap<i32, Instant>,
    /// 检测到旧执行器（函数不在白名单）时置位，下轮强制重新注入新版 DLL
    force_reinject: bool,
}

impl Controller {
    fn new() -> Self {
        let past = Instant::now() - Duration::from_secs(600);
        Self {
            collector: Collector::new(),
            sem: None,
            sem_generation: 0,
            seen_at: HashMap::new(),
            enrich_due: HashMap::new(),
            cool_until: Instant::now(),
            stuck_streak: 0,
            marked: HashMap::new(),
            missing_since: HashMap::new(),
            marker_deps: None,
            pending: Vec::new(),
            last_inject: past,
            last_ping: past,
            agent_online: false,
            world: None,
            heartbeat: Instant::now(),
            reap_cool_until: Instant::now(),
            group_cache: HashMap::new(),
            group_due: HashMap::new(),
            force_reinject: false,
        }
    }

    /// 执行器在线判定 + 按需注入。注入本身不提权，失败只记录原因。
    fn maintain_agent(&mut self) {
        let now = Instant::now();
        if now.duration_since(self.last_ping) < Duration::from_secs(5) {
            return;
        }
        self.last_ping = now;
        if self.force_reinject {
            // 上次检测到旧执行器（新函数不在白名单）。DLL 无法卸载，
            // 必须注入带新文件名的那份，DllMain 才会跑并覆盖 pipe 文件。
            self.force_reinject = false;
            self.agent_online = false;
            self.last_inject = Instant::now() - Duration::from_secs(600);
            eprintln!("[agent] 检测到旧执行器，强制注入新版");
        } else if matches!(rpc::send("PING").as_deref(), Some("PONG")) {
            self.agent_online = true;
            return;
        }
        self.agent_online = false;
        if !self.collector.has_session() {
            return;
        }
        // 没在线：每 20 秒尝试注入一次（游戏没开或正换图时注定失败，不必刷屏）
        if now.duration_since(self.last_inject) < Duration::from_secs(20) {
            return;
        }
        self.last_inject = now;
        match agent::ensure_injected() {
            Ok(base) => {
                // 新 DLL 写了新管道名到 pipe 文件；丢弃旧连接，下一轮 PING 才会连到新版
                rpc::drop_connection();
                eprintln!("[agent] 已注入，模块基址 0x{base:X}，已丢弃旧管道连接");
            }
            Err(e) => eprintln!("[agent] 注入未完成: {e}"),
        }
    }

    /// 核对世界身份；返回 true 表示换图。
    fn check_world(&mut self) -> bool {
        let world = self
            .collector
            .session()
            .and_then(|s| mapdata::world_addr(s));
        let Some(world) = world else {
            return false;
        };
        if self.world == Some(world) {
            return false;
        }
        let changed = self.world.is_some();
        self.world = Some(world);
        eprintln!("[controller] 世界身份变更 0x{world:X}：重建语义层与标记账本");
        changed
    }

    /// 新会话 / 换图后重建语义入口并清空相关缓存。
    fn resolve_semantic(&mut self, quiet: bool) {
        let Some(session) = self.collector.session_mut() else {
            return;
        };
        self.sem = Some(Semantic::resolve(session));
        self.sem_generation = self.collector.generation();
        self.enrich_due.clear();
        self.seen_at.clear();
        self.marked.clear();
        self.missing_since.clear();
        self.group_cache.clear();
        self.group_due.clear();
        // 手工通路依赖指向的是本世界的 CDO / 函数 / 数据资产，换图后全部作废
        self.marker_deps = None;
        self.stuck_streak = 0;
        self.cool_until = if quiet {
            Instant::now() + Duration::from_secs(3)
        } else {
            Instant::now()
        };
    }

    /// 星级补全。只问 `GetTrophyRating` 一个函数：界面「星级」列的唯一来源。
    fn enrich(&mut self) {
        let sem = match self.sem.as_ref() {
            Some(sem) if sem.trophy_rating.is_some() && sem.trophies.is_some() => sem.clone(),
            _ => return,
        };
        let Some(session) = self.collector.session_mut() else {
            return;
        };
        let now = Instant::now();

        let mut todo: Vec<semantic::Target> = Vec::new();
        let mut defer: Vec<i32> = Vec::new();
        {
            let due = &self.enrich_due;
            let seen_at = &self.seen_at;
            let player = session.player.as_ref().and_then(|p| p.loc);
            let mut cand: Vec<(u8, Instant, f64, usize)> = session
                .animals
                .iter()
                .enumerate()
                .filter_map(|(i, a)| {
                    let at = due.get(&a.unique_id).copied();
                    let never = at.is_none();
                    if !never && at.unwrap() > now {
                        return None;
                    }
                    if seen_at
                        .get(&a.unique_id)
                        .map(|t| t.elapsed() < NEW_ANIMAL_GRACE)
                        .unwrap_or(false)
                    {
                        return None;
                    }
                    if never && a.condition <= 0.0001 {
                        defer.push(a.unique_id);
                        return None;
                    }
                    let d = player.and_then(|p| a.distance_to(p)).unwrap_or(f64::MAX);
                    Some((u8::from(!never), at.unwrap_or(now), d, i))
                })
                .collect();
            cand.sort_by(|x, y| {
                x.0.cmp(&y.0)
                    .then(x.1.cmp(&y.1))
                    .then(x.2.partial_cmp(&y.2).unwrap_or(std::cmp::Ordering::Equal))
            });
            for (_, _, _, i) in cand.into_iter().take(ENRICH_PER_TICK) {
                todo.push(semantic::Target::of(&session.animals[i]));
            }
        }
        for uid in defer {
            self.enrich_due.insert(uid, now + NOT_READY_DELAY);
        }
        if todo.is_empty() {
            return;
        }

        let mut processed = 0usize;
        let mut missing = 0usize;
        for target in todo {
            let uid = target.unique_id;
            let answer = semantic::trophy_rating(session, &sem, target);
            processed += 1;
            if answer.is_missing() {
                missing += 1;
                self.enrich_due.insert(uid, Instant::now() + RETRY_AFTER);
                continue;
            }
            let empty = answer.is_empty_answer();
            session.enrich.entry(uid).or_default().stars = answer;
            let wait = if empty { EMPTY_TTL } else { ENRICH_TTL };
            self.enrich_due.insert(uid, Instant::now() + wait);
        }

        if processed > 0 && missing == processed {
            // 整批都没问到 = 游戏线程此刻不响应（加载/菜单/卡顿）。
            // 继续问只是把一次卡顿拖成十几次，静默退避，同时停掉标记写入。
            self.stuck_streak = (self.stuck_streak + 1).min(STUCK_STREAK_MAX);
            let cool = COOL_BASE * self.stuck_streak;
            eprintln!("[agent] 语义调用无响应，静默 {} 秒", cool.as_secs());
            self.cool_until = Instant::now() + cool;
        } else if processed > 0 {
            self.stuck_streak = 0;
        }
    }

    /// 补全每只动物所属群体的公母数量（完整兽群，非当前可见个体）。
    /// 与星级补全分开节流：同一 TerritoryData 被多只动物共享，命中缓存就不发调用。
    fn enrich_groups(&mut self) {
        let Some(sem) = self.sem.clone() else {
            return;
        };
        if sem.animal_territory.is_none() {
            if !self.group_cache.is_empty() || self.group_due.is_empty() {
                eprintln!("[group] GetAnimalTerritoryData 未解析，群体数据不可用");
            }
            return;
        }
        let Some(session) = self.collector.session_mut() else {
            return;
        };
        let now = Instant::now();

        let mut todo: Vec<usize> = Vec::new();
        for (i, a) in session.animals.iter().enumerate() {
            if self.group_cache.contains_key(&a.unique_id) {
                continue;
            }
            if self.group_due.get(&a.unique_id).is_some_and(|t| *t > now) {
                continue;
            }
            todo.push(i);
            if todo.len() >= GROUP_PER_TICK {
                break;
            }
        }
        if todo.is_empty() {
            return;
        }

        let mut ok = 0usize;
        let mut first_err = String::new();
        for i in todo {
            let a = session.animals[i].clone();
            match semantic::animal_group_counts(session, &sem, &a) {
                Some(g) => {
                    if self.group_cache.len() < 6 {
                        eprintln!(
                            "[group] {} 群: 雄 {:.0} 雌 {:.0}（完整兽群）",
                            a.unique_id, g.male, g.female
                        );
                    }
                    self.group_cache.insert(a.unique_id, (g, now + GROUP_TTL));
                    self.group_due.remove(&a.unique_id);
                    ok += 1;
                }
                None => {
                    if first_err.is_empty() {
                        // 取一次原始回包：区分熔断/身份校验/参数不符/无响应
                        first_err = sem
                            .animal_territory
                            .and_then(|f| {
                                semantic::raw_call(
                                    &a,
                                    a.addr,
                                    &f,
                                    &format!("@0=obj:{:X} @8=u32:{}", a.addr, a.unique_id as u32),
                                )
                            })
                            .unwrap_or_else(|| "无回包".into());
                        // 旧执行器的白名单里没有新函数 → 下轮强制重新注入新版 DLL
                        if first_err.contains("不在白名单") {
                            self.force_reinject = true;
                        }
                        if first_err.len() > 120 {
                            first_err.truncate(120);
                        }
                    }
                    self.group_due.insert(a.unique_id, now + RETRY_AFTER);
                }
            }
        }
        if ok == 0 {
            eprintln!("[group] 本轮 {} 只查询失败（{}），{}s 后重试",
                GROUP_PER_TICK, first_err, RETRY_AFTER.as_secs());
        }
    }

    /// 处理界面来的标记请求。单轮限量，剩下的留到下一轮。
    fn apply_marks(&mut self) {
        if self.pending.is_empty() || Instant::now() < self.cool_until {
            return;
        }
        // 同图快速旅行 / 换图会换掉 world subsystem 对象，缓存的实例地址随之作废。
        // 不校验就把 ProcessEvent 打到已销毁对象上，表现为"标记建不上也不报错"。
        let stale = match (self.collector.session_mut(), self.sem.as_ref()) {
            (Some(s), Some(sem)) => !semantic::is_alive(s, sem),
            _ => false,
        };
        if stale {
            eprintln!("[mark] 语义层实例失效，重新解析并复位执行器");
            self.resolve_semantic(true);
            let _ = rpc::send("RESET");
            return;
        }
        let Some(sem) = self.sem.clone() else {
            return;
        };
        let Some(session) = self.collector.session_mut() else {
            return;
        };
        // 手工通路依赖按需解析；换图时 resolve_semantic 会清空，这里自然重建。
        if self.marker_deps.is_none() {
            self.marker_deps = semantic::resolve_marker_deps(session);
        }
        let mut budget = MARKS_PER_TICK;
        while budget > 0 {
            let Some((uids, want)) = self.pending.first() else {
                break;
            };
            let want = *want;
            let Some(pos) = uids
                .iter()
                .position(|id| self.marked.contains_key(&(*id as i32)) != want)
            else {
                // 这一批已经全部处于目标状态，出队
                self.pending.remove(0);
                continue;
            };
            let uid = self.pending[0].0.remove(pos) as i32;
            if self.pending[0].0.is_empty() {
                self.pending.remove(0);
            }
            budget -= 1;

            // 从本帧采集结果里取动物（下标/类/经济 ID），不缓存指针
            let Some(animal) = session.animals.iter().find(|a| a.unique_id == uid).cloned() else {
                continue;
            };
            if want {
                // 优先走手工通路：造一个 marker 挂到动物身上，完全不写游戏的追踪表
                // （AddTrackingMarker 会写 m_trackedAnimals 并受"同时只追踪 1 只"的上限约束）。
                // 依赖没解析到（换图/版本差异）才退回游戏语义入口。
                let result = match self.marker_deps.as_ref() {
                    Some(deps) => semantic::add_marker_manual(session, deps, &animal),
                    None => semantic::add_tracking_marker(session, &sem, &animal),
                };
                match result {
                    Ok(marker) if marker > 0x10000 => {
                        self.marked.insert(uid, marker);
                        eprintln!("[mark] {uid} 已标记 (marker 0x{marker:X})");
                    }
                    Ok(_) => {
                        // 手工通路没造出对象：清掉依赖缓存，下轮重解析并退回语义入口
                        self.marker_deps = None;
                        eprintln!("[mark] {uid} 标记未建出对象，下轮重试");
                    }
                    Err(e) => {
                        self.marker_deps = None;
                        eprintln!("[mark] {uid} 标记失败: {e}");
                    }
                }
            } else if let Some(marker) = self.marked.remove(&uid) {
                match semantic::remove_user_marker(session, &sem, marker) {
                    Ok(()) => {
                        // 不动追踪表：手工通路压根没写它。trim_tracked 是一次同步 RPC，
                        // 在撤销标记后多余的等待会占住主线程，让界面短暂点不动。
                        eprintln!("[mark] {uid} 已取消标记");
                    }
                    Err(e) => {
                        self.marked.insert(uid, marker);
                        eprintln!("[mark] {uid} 取消标记失败: {e}");
                    }
                }
            }
        }
    }

    /// 回收"持续不在采集列表里"的已标记动物：它多半已死亡/被拾取。
    ///
    /// 手工通路的 marker 是 `AttachToActor` 挂到动物上的；动物从对象表消失后，
    /// 游戏只把父指针清成 0，marker 对象仍留在 `m_markers` 里持续渲染，
    /// 于是图标就停在原地不动。这里主动把它摘掉并清账本。
    fn reap_marks(&mut self, uids: &[i32]) {
        let Some(session) = self.collector.session_mut() else {
            return;
        };
        let mut ok = 0usize;
        let mut fail = 0usize;
        let mut first_err = String::new();
        for &uid in uids {
            let Some(&marker) = self.marked.get(&uid) else {
                continue;
            };
            match semantic::remove_marker_native(session, marker) {
                Ok(()) => {
                    self.marked.remove(&uid);
                    self.missing_since.remove(&uid);
                    // 不动追踪表：手工通路压根没写它，玩家自己追踪的动物也不该被误清。
                    eprintln!("[mark] {uid} 已从采集列表消失，标记已回收");
                    ok += 1;
                }
                Err(e) => {
                    // 留账本、留观察时间，隔 REAP_RETRY 再试 —— 立即重试只会
                    // 持续打执行器，尤其在游戏线程不响应时。
                    if first_err.is_empty() {
                        first_err = e;
                    }
                    fail += 1;
                }
            }
        }
        if fail > 0 {
            eprintln!(
                "[mark] 回收 {fail} 只失败（{}），{REAP_RETRY:?} 后重试",
                first_err
            );
            self.reap_cool_until = Instant::now() + REAP_RETRY;
        }
        let _ = ok;
    }

    fn tick(&mut self) -> Snapshot {
        if self.heartbeat.elapsed() >= Duration::from_secs(15) {
            self.heartbeat = Instant::now();
            eprintln!(
                "[hb] 在线 已标记={} 待回收={}",
                self.marked.len(),
                self.missing_since.len()
            );
        }
        // 界面线程投递的标记请求先取过来（界面永不阻塞在采集线程上）
        if let Ok(mut queue) = pending_slot().lock() {
            if !queue.is_empty() {
                self.pending.append(&mut queue);
            }
        }
        self.maintain_agent();
        self.collector.attach_if_due();
        if !self.collector.has_session() {
            return Snapshot {
                error: self.collector.error(),
                agent_online: self.agent_online,
                ..Default::default()
            };
        }

        let scan_err = self.collector.refresh();
        let world_changed = self.check_world();
        if self.collector.generation() != self.sem_generation {
            self.resolve_semantic(false);
            let _ = rpc::send("RESET");
        } else if world_changed {
            self.resolve_semantic(true);
            let _ = rpc::send("RESET");
        }
        self.collector.ensure_subspecies();

        // 记录新个体的出现时间（宽限期内不提问），并清掉已消失的
        let now = Instant::now();
        let to_reap: Vec<i32>;
        {
            let session = self.collector.session().expect("session已确认");
            for animal in &session.animals {
                self.seen_at.entry(animal.unique_id).or_insert(now);
            }
            let live: HashSet<i32> = session.animals.iter().map(|a| a.unique_id).collect();
            self.seen_at.retain(|uid, _| live.contains(uid));

            // 标记回收对账：死亡/拾取的动物会从采集列表消失，但 marker 不会自己
            // 从渲染集合里退出。animals 为空说明这帧读取异常（菜单/加载/换图），
            // 不能拿空表判定"全没了"，否则会把所有标记误删。
            if !live.is_empty() {
                for uid in self.marked.keys() {
                    if live.contains(uid) {
                        if self.missing_since.remove(uid).is_some() {
                            eprintln!("[mark] {uid} 重新出现在采集列表，取消回收计时");
                        }
                    } else if !self.missing_since.contains_key(uid) {
                        eprintln!("[mark] {uid} 从采集列表消失，开始回收计时");
                        self.missing_since.insert(*uid, now);
                    }
                }
            }
        }
        self.missing_since.retain(|uid, _| self.marked.contains_key(uid));
        to_reap = self
            .missing_since
            .iter()
            .filter(|(_, since)| now.duration_since(**since) >= MARK_REAP_GRACE)
            .map(|(uid, _)| *uid)
            .collect();

        // 回收调度独立于星级补全的 cool_until：
        // 拾取动物后游戏线程常短暂不响应，enrich 会把它拉到几十秒；
        // 若回收跟着等，图标就迟迟不消失。回收走自己的 reap_cool_until。
        if self.agent_online && !to_reap.is_empty() && now >= self.reap_cool_until {
            // 回收前复位执行器熔断。RESET 是本地命令、不碰游戏线程，
            // 能清掉 enrich 连续 BUSY 累积的熔断，让本次回收调用真正发出去。
            let _ = rpc::send("RESET");
            self.reap_marks(&to_reap);
        }

        // 星级补全与建/撤标记仍受 cool_until 约束；有待回收项时暂停 enrich，
        // 免得它继续对无响应的游戏线程发调用、又把熔断打满，和回收互相拖死。
        if self.agent_online && now >= self.cool_until {
            if to_reap.is_empty() {
                self.enrich();
                self.enrich_groups();
            }
            self.apply_marks();
        }

        let animals = self.collector.rows(&self.marked, &self.group_cache);
        let ready = scan_err.is_ok() && !animals.is_empty();
        if let Err(e) = scan_err {
            self.collector.set_error(Some(e));
        } else if !animals.is_empty() {
            self.collector.set_error(None);
        }
        let scan_ms = self
            .collector
            .session()
            .map(|s| s.scan_ms)
            .unwrap_or_default();

        Snapshot {
            animals,
            ready,
            error: self.collector.error(),
            scan_ms,
            agent_online: self.agent_online,
        }
    }
}

static CONTROLLER: OnceLock<Mutex<Controller>> = OnceLock::new();
static PENDING: OnceLock<Mutex<Vec<(Vec<i64>, bool)>>> = OnceLock::new();

fn controller_slot() -> &'static Mutex<Controller> {
    CONTROLLER.get_or_init(|| Mutex::new(Controller::new()))
}

fn pending_slot() -> &'static Mutex<Vec<(Vec<i64>, bool)>> {
    PENDING.get_or_init(|| Mutex::new(Vec::new()))
}

/// 采集一轮。由后台定时调用；失败时保留上一份有效快照。
pub fn refresh() {
    let snapshot = {
        let mut guard = match controller_slot().lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        guard.tick()
    };
    collector::publish(snapshot);
}

/// 请求标记/取消标记（界面线程调用，立即返回；由下一轮采集执行）。
pub fn set_marked(ids: &[i64], marked: bool) {
    if ids.is_empty() {
        return;
    }
    let mut queue = match pending_slot().lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    queue.push((ids.to_vec(), marked));
}
