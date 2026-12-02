//! 只读采集层。
//!
//! 职责：附着游戏进程，用 `ReadProcessMemory` 直读对象表、动物字段与亚种寿命，
//! 生成 UI 用的快照。**不调用游戏函数、不写游戏内存**。
//! 需要问游戏（星级）或写游戏（标记）的调度在 `controller.rs`。

use ha_core::{
    filter::Enrich,
    session::Session,
    subspecies::{self, Subspecies},
};
use std::{
    collections::HashMap,
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

/// 动物明细记录。
#[allow(dead_code)]
#[derive(Clone, Debug)]
pub struct AnimalDetails {
    pub id: i64,
    pub class_name: String,
    pub object_name: String,
    /// 1 = 雄性，2 = 雌性，0 = 未知
    pub gender: u32,
    pub age: u32,
    /// 亚种寿命上限；0 = 未读到
    pub max_age: u32,
    /// 体况 0..1
    pub fitness: f32,
    /// 稀有度：0 Regular 1 Superior 2 Mythical 3 NonTypical
    pub rarity: u8,
    /// 奖杯星级 1..=5；0 = 还没问到
    pub stars: u8,
    pub distance: f32,
    /// 是否已被本工具标记（由 controller 的标记账本提供）
    pub marked: bool,
    /// 所属完整兽群的公母数量；0.0/0.0 = 游戏未提供（仍未问到或无群）
    pub group_male: f32,
    pub group_female: f32,
    pub x: f64,
    pub y: f64,
    pub z: f64,
}

#[allow(dead_code)]
#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub animals: Vec<AnimalDetails>,
    pub ready: bool,
    pub error: Option<String>,
    pub scan_ms: f64,
    /// 进程内执行器是否在线（星级/标记依赖它）
    pub agent_online: bool,
}

/// 只读采集状态机。
pub(crate) struct Collector {
    session: Option<Session>,
    subspecies: Vec<Subspecies>,
    last_attach: Instant,
    error: Option<String>,
    /// 每次成功附着 +1，controller 据此重建语义入口与缓存
    generation: u64,
}

impl Collector {
    pub(crate) fn new() -> Self {
        Self {
            session: None,
            subspecies: Vec::new(),
            last_attach: Instant::now() - Duration::from_secs(600),
            error: None,
            generation: 0,
        }
    }

    pub(crate) fn has_session(&self) -> bool {
        self.session.is_some()
    }

    /// 未附着且距上次尝试超过 2 秒时重附着，避免失败时反复刷错误。
    pub(crate) fn attach_if_due(&mut self) {
        if self.session.is_none() && self.last_attach.elapsed() > Duration::from_secs(2) {
            self.last_attach = Instant::now();
            match Session::attach() {
                Ok(mut session) => {
                    self.subspecies = subspecies::scan(&mut session);
                    self.session = Some(session);
                    self.generation += 1;
                    self.error = None;
                    eprintln!("[collector] 已附着游戏进程");
                }
                Err(e) => {
                    eprintln!("[collector] 附着失败: {e}");
                    self.error = Some(e);
                }
            }
        }
    }

    /// 一轮只读采集。
    pub(crate) fn refresh(&mut self) -> Result<(), String> {
        match self.session.as_mut() {
            Some(session) => session.refresh(),
            None => Err("尚未附着游戏进程".into()),
        }
    }

    pub(crate) fn session(&self) -> Option<&Session> {
        self.session.as_ref()
    }

    pub(crate) fn session_mut(&mut self) -> Option<&mut Session> {
        self.session.as_mut()
    }

    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    pub(crate) fn error(&self) -> Option<String> {
        self.error.clone()
    }

    pub(crate) fn set_error(&mut self, error: Option<String>) {
        self.error = error;
    }

    /// 亚种资产（寿命上限的分母）只扫一次，换图失败时下一轮重试。
    pub(crate) fn ensure_subspecies(&mut self) {
        if !self.subspecies.is_empty() {
            return;
        }
        if let Some(session) = self.session.as_mut() {
            self.subspecies = subspecies::scan(session);
        }
    }

    /// 由采集结果生成界面行。星级来自 `Session::enrich`，标记状态由调用方传入，
    /// 群体公母数来自 controller 的 group_cache。
    pub(crate) fn rows(
        &self,
        marked: &HashMap<i32, usize>,
        groups: &HashMap<i32, (ha_core::semantic::GroupCounts, std::time::Instant)>,
    ) -> Vec<AnimalDetails> {
        let Some(session) = self.session.as_ref() else {
            return Vec::new();
        };
        let player = session.player.as_ref().and_then(|p| p.loc);
        let mut animals = Vec::with_capacity(session.animals.len());
        for animal in &session.animals {
            let loc = animal.loc.unwrap_or([0.0; 3]);
            let distance = match (player, animal.loc) {
                (Some(p), Some(_)) => animal.distance_to(p).unwrap_or(f64::INFINITY) / 100.0,
                _ => 0.0,
            };
            let max_age = subspecies::match_for(&self.subspecies, &animal.class, None)
                .map(|s| s.max_age as u32)
                .unwrap_or(0);
            let stars = session
                .enrich
                .get(&animal.unique_id)
                .and_then(|e: &Enrich| e.stars.value().copied())
                .unwrap_or(0);
            animals.push(AnimalDetails {
                id: animal.unique_id as i64,
                class_name: animal.class.clone(),
                object_name: animal.name.clone(),
                gender: gender_from_class(&animal.class),
                age: animal.age.max(0) as u32,
                max_age,
                fitness: animal.condition,
                rarity: animal.rarity,
                stars,
                distance: distance as f32,
                marked: marked.contains_key(&animal.unique_id),
                group_male: groups.get(&animal.unique_id).map(|(g, _)| g.male).unwrap_or(0.0),
                group_female: groups.get(&animal.unique_id).map(|(g, _)| g.female).unwrap_or(0.0),
                x: loc[0],
                y: loc[1],
                z: loc[2],
            });
        }
        animals
    }
}

fn gender_from_class(class: &str) -> u32 {
    let name = class.trim_end_matches("_C");
    if name.ends_with("_M") {
        1
    } else if name.ends_with("_F") {
        2
    } else {
        0
    }
}

static SNAPSHOT: OnceLock<Mutex<Snapshot>> = OnceLock::new();
static INTERVAL_MS: AtomicU32 = AtomicU32::new(1000);

fn snapshot_slot() -> &'static Mutex<Snapshot> {
    SNAPSHOT.get_or_init(|| Mutex::new(Snapshot::default()))
}

/// 发布一轮快照；本轮无数据但上一份有效时，沿用上一份以免界面瞬间清空。
pub(crate) fn publish(snapshot: Snapshot) {
    let mut slot = snapshot_slot().lock().unwrap_or_else(|e| e.into_inner());
    if snapshot.animals.is_empty() && !slot.animals.is_empty() {
        slot.error = snapshot.error;
        slot.agent_online = snapshot.agent_online;
    } else {
        *slot = snapshot;
    }
}

pub fn snapshot() -> Snapshot {
    snapshot_slot()
        .lock()
        .map(|guard| guard.clone())
        .unwrap_or_default()
}

pub fn connected() -> bool {
    snapshot().ready
}

pub fn read_interval_ms() -> u32 {
    INTERVAL_MS.load(Ordering::Relaxed)
}

pub fn write_interval_ms(ms: u32) {
    INTERVAL_MS.store(ms.clamp(100, 60_000), Ordering::Relaxed);
}
