//! 相位观测 —— 只读，不调任何游戏函数，用来把「菜单 / 地图 / 加载 / 快速旅行 / 换图」
//! 拆成可以分别验证的几个量。
//!
//! ## 为什么要有这一层
//!
//! worker 现在只有两套判据：`UWorld` 指针（`worker.rs:255-293`）和加载屏 widget
//! （`loading.rs`），其余场景共用同一个 `settle_until` 定时器。两个已知缺口：
//!
//! 1. **同图快速旅行**不换 `UWorld` 指针，第一套判据看不见；加载屏也不一定出现。
//! 2. 所有场景共用一个定时器：菜单期间本可以继续只读采集，却被一起停掉；
//!    而真正的对象换血窗口又未必停够。
//!
//! ## 字段从哪来（全部实机核过，2026-11-19）
//!
//! 没有任何一条偏移是写死的，全部沿 `SuperStruct` 链按**名字**现场解析
//! （`props::read_fields`，和 `loading.rs` 读 `UWidget::Visibility` 同一套机制）。
//! 下面这些链路是当天用 `hunterassist fields` 在运行中的游戏上逐条确认的：
//!
//! ```text
//! World                       +0x30  PersistentLevel
//!                             +0x90  StreamingLevels        (TArray)
//!                             +0x120 MakingVisibleLevels    (TArray)
//!                             +0x130 MakingInvisibleLevels  (TArray)
//!                             +0x1B0 GameState
//! Level                       +0x2B8 WorldSettings          → NrgWorldSettings
//! WorldSettings(基类)          +0x4A8 PauserPlayerState      ≠ 0 ⇒ 引擎级暂停
//!                             +0x3E0 TimeDilation
//! AGameStateBase              +0x310 ElapsedTime            (int，秒，随游戏时间走)
//! PlayerController            +0x8C0 m_UiWorldSystem        → BP_UiManager_WS_C
//! BP_UiManager_WS_C           +0x98  m_UiDisplayWidget      → WBP_UiDisplay_Game_C
//! WBP_UiDisplay_C(基类)        +0x618 m_orderOpenUiScreens   (TArray<UObject*>)
//! WBP_UiElement_C(基类)        +0x499 m_isOpened
//! ```
//!
//! **反例（当日实测，避免以后又被"引擎常识"带偏）**：`UWorld` 的属性链里
//! **没有** `WorldSettings`、`TimeSeconds`、`RealTimeSeconds` —— 这三者在 UE 5.8
//! 不是 UPROPERTY。世界设置要从 `PersistentLevel → WorldSettings` 拿；
//! "游戏时间有没有在走"要用 `GameState::ElapsedTime` 替代。
//!
//! ## 判据都是启发式
//!
//! `classify` 每条规则都返回命中的证据，判错了能直接看出是哪条被什么数值触发。
//! 传送判据用**速度**而非绝对距离（`TRAVEL_SPEED_MPS`），阈值仍是占位值，
//! 需要按实测日志再定。

use std::collections::HashMap;
use std::time::Instant;

use crate::mem::MemoryReader;
use crate::objects::{OFF_CLASS, OFF_NAME, OFF_SUPER};
use crate::props;
use crate::session::Session;

/// 位移兜底判据的地板值（米）。
///
/// 传送/转场**不靠位移推断** —— 游戏自己记着状态：
///
/// 1. `GA_LocalAbility_GameplayFastTravel_Base_C::bIsActive`
///    —— 快速旅行是 GAS 能力，激活时这个 bool 为真（实测空闲为 0）；
///    同类的 `TeleportTarget` 非空 = 已经选好目的地；
/// 2. `APlayerController::SeamlessTravelCount` vs `LastCompletedSeamlessTravelCount`
///    —— 不相等 = 引擎正在做无缝传送（实测空闲时两者都是 0）；
/// 3. `UWorld::MakingVisibleLevels / MakingInvisibleLevels` 非空
///    —— 关卡流正在批量换血（只作证据：跑图跨格也会出现）。
///
/// 为什么**不用**距离或速度当主判据：帐篷能把快速旅行压到 200 m 以内（距离分不开），
/// 速度则受技能/载具影响（速度分不开），两边都会失准。
/// 位移只保留下面两个常量，用于上述状态全都读不到时的兜底。
///
/// **反例记录**：`BP_LoadingHandle_C::m_deferral` 看着像"世界转场"，实测正常跑图时
/// 也有 3 条非空，原因是 `BP_GameSystem_Loader => BP_AudioAssetHandle_C_...` 这类
/// **资产加载**。所以它只能当诊断信息，不能当传送判据。
pub const TRAVEL_MIN_M: f64 = 25.0;

/// 兜底用的速度阈值（米/秒）。实测正常奔跑上限 ≈16 m/s（4 m / 250 ms）。
/// 只在 `SeamlessTravelCount` 解析不出来时启用，正常构建走不到这里。
pub const TRAVEL_SPEED_MPS: f64 = 50.0;

/// 沿 SuperStruct 最多走几层
const SUPER_MAX: usize = 16;

/// 一次最多解几个"打开着的界面"（异常值兜底）
const MAX_SCREENS: usize = 16;

/// 常开界面：这些不是"菜单"，而是游戏一直在的层。
///
/// 实测（2026-11-19）：正常跑图时 `m_orderOpenUiScreens` 里就有
/// `WBP_UiScreen_Game_Hud_C`。把它当成"界面开着"会让判定恒为真，
/// 所以按名字排除 —— 这是**唯一的例外表**，别往里加"看起来像界面"的东西，
/// 只放确实常开的。
const ALWAYS_ON_HINTS: [&str; 2] = ["Hud", "Fade"];

/// 这个界面是不是常开的那种（HUD / 淡入淡出遮罩）
fn always_on(name: &str) -> bool {
    ALWAYS_ON_HINTS.iter().any(|h| name.contains(h))
}

/// 相位
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// 首轮没有对照，或世界读不到
    Unknown,
    Playing,
    /// 引擎级暂停（`PauserPlayerState` 非空，或游戏时间停住）
    Paused,
    /// 某个界面（非地图）开着
    Menu,
    /// 地图界面开着
    MapOpen,
    /// 玩家不在场且加载屏在屏
    Loading,
    /// 同一世界内位置大幅跳变（快速旅行/传送）
    Traveling,
    /// `UWorld` 或 `PersistentLevel` 换了（换图/读档）
    MapChanged,
}

impl Phase {
    pub fn label(self) -> &'static str {
        match self {
            Phase::Unknown => "未知",
            Phase::Playing => "正常",
            Phase::Paused => "暂停",
            Phase::Menu => "菜单",
            Phase::MapOpen => "地图界面",
            Phase::Loading => "加载",
            Phase::Traveling => "快速旅行",
            Phase::MapChanged => "换图",
        }
    }
}

/// 一轮观测。所有量都是"能读就 Some，读不到就 None"，不当错误处理。
#[derive(Debug, Clone)]
pub struct Obs {
    pub at: Instant,
    pub world: Option<usize>,
    pub world_name: String,
    pub world_class: Option<usize>,
    pub persistent: Option<usize>,
    /// 世界身份变化：`Some(旧指针)` = 本轮换了世界。
    ///
    /// 由 `Probe` 维护的**粘滞**状态算出，不是拿上一轮直接比 —— 加载/主菜单期间
    /// 世界读不到（`world == None`），如果只比相邻两轮，加载前后的换图会被整段跳过。
    /// 实测日志里正是这样漏掉了一次 Map01 → Map02。
    pub world_changed_from: Option<usize>,
    /// `PersistentLevel` 变化（世界指针没变时才算换图）
    pub persistent_changed_from: Option<usize>,
    /// 玩家 pawn 换了：`Some(旧 pawn)` = 本轮玩家换了人形对象。
    ///
    /// 实测（2026-11-19）：同图快速旅行会**重建 pawn** —— 旧 pawn 0x…DDCAB800
    /// 留在原地、新 pawn 0x…DE7D3800 出现在 1.3 km 外。世界指针不变、
    /// `bIsActive` 全程 0x00、无缝计数不动，唯一变的就是这个。
    pub pawn_changed_from: Option<usize>,
    pub settings: Option<usize>,
    /// `PauserPlayerState`：`Some(0)` = 没暂停，`Some(非0)` = 暂停
    pub pauser: Option<usize>,
    pub time_dilation: Option<f32>,
    /// `GameState::ElapsedTime`（秒），随游戏时间走；暂停/卡死时不动
    pub elapsed_s: Option<i32>,
    /// `Levels` 元素个数
    pub levels: Option<i32>,
    /// `StreamingLevels` 元素个数
    pub streaming: Option<i32>,
    /// `MakingVisibleLevels` / `MakingInvisibleLevels` 元素个数（流式加载正在换血的量）
    pub making_visible: Option<i32>,
    pub making_invisible: Option<i32>,
    /// `APlayerController::SeamlessTravelCount`：与本轮 `seamless_done` 不等 = 正在传送
    pub seamless: Option<u16>,
    pub seamless_done: Option<u16>,
    /// 正在进行的世界转场原因（`BP_LoadingHandle_C` 上 `m_deferral` 非空时的
    /// `m_deferralReason`）。**注意**：实测正常跑图也有值（资产加载），
    /// 只作诊断，不作判据。
    pub transitions: Vec<String>,
    /// 加载句柄实例数（诊断用：0 说明这个类都没扫到，不能当作"没有转场"）
    pub handles: usize,
    /// 快速旅行能力是否已激活（`GA_...FastTravel_Base_C::bIsActive`）
    pub travel_active: bool,
    /// `bIsActive` 那一字节的**原始值**。
    ///
    /// `BoolProperty` 可能是位域（多个 bool 共用一个字节），解析拿不到 ByteMask，
    /// 所以除了布尔结果，把原字节也记下来 —— 标定"哪一位才是它"时只能靠这个。
    pub travel_raw: Option<u8>,
    /// 快速旅行目的地是否已选（`TeleportTarget` 非空）
    pub travel_target: Option<usize>,
    /// 快速旅行能力实例数（诊断用）
    pub travel_instances: usize,
    /// 当前打开着的界面类名（`m_orderOpenUiScreens` 里每个对象的类名）
    pub open_screens: Vec<String>,
    pub loading_inst: usize,
    pub loading_on_screen: usize,
    pub pawn: Option<usize>,
    pub loc: Option<[f64; 3]>,
    pub animals: usize,
    pub missing: Vec<&'static str>,
}

impl Obs {
    fn empty() -> Obs {
        Obs {
            at: Instant::now(),
            world: None,
            world_name: String::new(),
            world_class: None,
            persistent: None,
            world_changed_from: None,
            persistent_changed_from: None,
            pawn_changed_from: None,
            settings: None,
            pauser: None,
            time_dilation: None,
            elapsed_s: None,
            levels: None,
            streaming: None,
            making_visible: None,
            making_invisible: None,
            seamless: None,
            seamless_done: None,
            transitions: Vec::new(),
            handles: 0,
            travel_active: false,
            travel_raw: None,
            travel_target: None,
            travel_instances: 0,
            open_screens: Vec::new(),
            loading_inst: 0,
            loading_on_screen: 0,
            pawn: None,
            loc: None,
            animals: 0,
            missing: Vec::new(),
        }
    }

    /// 多行明细：单次采样、或 watch 里相位变化时打印
    pub fn detail(&self) -> String {
        let mut o = String::new();
        o.push_str(&format!(
            "  世界        {}\n",
            match self.world {
                Some(w) => format!("0x{w:X} ({})", dash(&self.world_name)),
                None => "读不到（玩家未定位 / 主菜单 / 加载中）".into(),
            }
        ));
        o.push_str(&format!(
            "  Persistent  {}\n",
            hex_opt(self.persistent)
        ));
        o.push_str(&format!(
            "  关卡流式    Levels {} · Streaming {} · 正在可见 {} / 正在不可见 {}\n",
            n_opt(self.levels),
            n_opt(self.streaming),
            n_opt(self.making_visible),
            n_opt(self.making_invisible)
        ));
        o.push_str(&format!(
            "  传送状态    快速旅行能力 {}/{} 激活（bIsActive 原值 {}）· 目的地 {} · 无缝计数 {} / 已完成 {} · 加载句柄 {} 个\n",
            if self.travel_active { "有" } else { "无" },
            self.travel_instances,
            match self.travel_raw {
                Some(v) => format!("0x{v:02X}"),
                None => "未解析".into(),
            },
            match self.travel_target {
                Some(t) => format!("0x{t:X}"),
                None => "未选".into(),
            },
            match self.seamless {
                Some(v) => v.to_string(),
                None => "未解析".into(),
            },
            match self.seamless_done {
                Some(v) => v.to_string(),
                None => "未解析".into(),
            },
            self.handles
        ));
        o.push_str(&format!(
            "  加载句柄     {}\n",
            if self.transitions.is_empty() {
                "无待等依赖".to_string()
            } else {
                format!("{}（资产加载，非传送）", self.transitions.join(" · "))
            }
        ));
        o.push_str(&format!("  Settings    {}\n", hex_opt(self.settings)));
        o.push_str(&format!(
            "  Pauser      {}\n",
            match self.pauser {
                Some(0) => "0（未暂停）".into(),
                Some(p) => format!("0x{p:X}（引擎级暂停）"),
                None => "未解析".into(),
            }
        ));
        o.push_str(&format!(
            "  游戏时间    {}\n",
            match self.elapsed_s {
                Some(t) => format!("ElapsedTime {t} s · TimeDilation {}", f_opt(self.time_dilation)),
                None => format!("未解析 · TimeDilation {}", f_opt(self.time_dilation)),
            }
        ));
        o.push_str(&format!(
            "  玩家        {}\n",
            match (self.pawn, self.loc) {
                (Some(p), Some(l)) => format!(
                    "pawn 0x{p:X} · ({:.0}, {:.0}, {:.0})",
                    l[0], l[1], l[2]
                ),
                (Some(p), None) => format!("pawn 0x{p:X} · 坐标读不到"),
                _ => "未定位（不在世界里）".into(),
            }
        ));
        o.push_str(&format!(
            "  活体        {}\n",
            self.animals
        ));
        o.push_str(&format!(
            "  加载屏      {} 个实例 · 在屏 {}\n",
            self.loading_inst, self.loading_on_screen
        ));
        if self.open_screens.is_empty() {
            o.push_str("  打开界面    （无）\n");
        } else {
            o.push_str(&format!("  打开界面    {}\n", self.open_screens.join(" · ")));
        }
        o.push_str(&format!(
            "  未解析      {}\n",
            if self.missing.is_empty() {
                "（全部解析成功）".into()
            } else {
                self.missing.join(", ")
            }
        ));
        o
    }

    /// 单行摘要（watch 每轮一行）。`gap_m` = 相对上一轮的位置位移（米）。
    pub fn compact(&self, phase: Phase, gap_m: Option<f64>) -> String {
        let pos = match (self.loc, gap_m) {
            (Some(l), Some(g)) => format!("({:.0},{:.0}) Δ{:.0}m", l[0], l[1], g),
            (Some(l), None) => format!("({:.0},{:.0})", l[0], l[1]),
            _ => "—".into(),
        };
        let screens = if self.open_screens.is_empty() {
            "无".to_string()
        } else {
            self.open_screens.join("+")
        };
        format!(
            "{:<6} 世界 {} 时间 {} 位置 {} 活体 {:>3} 界面[{}] 流式 {} 加载屏 {}",
            phase.label(),
            match self.world {
                Some(w) => format!("0x{w:X}/{}", dash(&self.world_name)),
                None => "—".into(),
            },
            match self.elapsed_s {
                Some(t) => format!("{t}s"),
                None => "—".into(),
            },
            pos,
            self.animals,
            screens,
            match (self.making_visible, self.making_invisible) {
                (Some(a), Some(b)) => format!("{a}/{b}"),
                _ => "—".into(),
            },
            self.loading_on_screen
        )
    }
}

/// 字段的读取方式：偏移 + 解释类型，全部来自属性链现场解析
#[derive(Clone, Copy, Debug)]
struct Fld {
    off: usize,
    ty: Ty,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Ty {
    Ptr,
    F64,
    F32,
    I32,
    U16,
    U8,
    Str,
}

/// 把 `FProperty` 的类型名翻译成读取方式。
///
/// 认不出来的类型一律 `None` —— 宁可报"未解析"，也不按字节大小猜
/// （8 字节既可能是指针也可能是 double，猜错会得出相反的结论）。
fn ty_of(f: &props::Field) -> Option<Ty> {
    match f.type_name.as_str() {
        "ObjectProperty" | "ClassProperty" | "WeakObjectProperty" | "SoftObjectProperty"
        | "LazyObjectProperty" | "InterfaceProperty" => Some(Ty::Ptr),
        "DoubleProperty" => Some(Ty::F64),
        "FloatProperty" => Some(Ty::F32),
        "IntProperty" => Some(Ty::I32),
        "UInt16Property" => Some(Ty::U16),
        "BoolProperty" | "ByteProperty" | "EnumProperty" => Some(Ty::U8),
        "StrProperty" => Some(Ty::Str),
        _ => None,
    }
}

/// 观测器：字段解析结果缓存下来，世界/类变化后重新解析。
pub struct Probe {
    world_class: Option<usize>,
    f_persistent: Option<Fld>,
    f_levels: Option<usize>,
    f_streaming: Option<usize>,
    f_making_visible: Option<usize>,
    f_making_invisible: Option<usize>,
    f_game_state: Option<Fld>,

    /// `ULevel::WorldSettings`（世界设置不在 UWorld 上，实测）
    f_level_settings: Option<Fld>,
    settings_class: Option<usize>,
    f_pauser: Option<Fld>,
    f_dilation: Option<Fld>,

    /// `AGameStateBase::ElapsedTime`
    game_state_class: Option<usize>,
    f_elapsed: Option<Fld>,

    /// UI 链：Controller → UiManager → UiDisplay → m_orderOpenUiScreens
    f_pc_uimgr: Option<Fld>,
    ui_mgr_class: Option<usize>,
    f_mgr_display: Option<Fld>,
    display_class: Option<usize>,
    f_screens: Option<usize>,

    /// PC 上的无缝传送计数（引擎字段，与玩家速度/技能无关）
    pc_class: Option<usize>,
    f_seamless: Option<Fld>,
    f_seamless_done: Option<Fld>,

    /// 加载句柄：`BP_LoadingHandle_C` 的实例上 `m_deferral` / `m_deferralReason`
    handle_class: Option<usize>,
    f_deferral: Option<Fld>,
    f_reason: Option<Fld>,
    handle_scan_at: Option<Instant>,

    /// 快速旅行能力：`GA_...FastTravel_Base_C` 的 `bIsActive` / `TeleportTarget`
    travel_class: Option<usize>,
    f_travel_active: Option<Fld>,
    f_travel_target: Option<Fld>,
    travel_scan_at: Option<Instant>,

    /// 类 → 名字（解界面类名用，避免每轮反查分桶）
    class_names: HashMap<usize, String>,

    /// 上一次**成功读到**的世界指针（粘滞）。加载期间读不到也不清空，
    /// 这样"加载前 Map01 → 加载后 Map02"能被认出来。
    last_world: Option<usize>,
    last_persistent: Option<usize>,

    /// 位置基准：(pawn, RootComponent)。
    ///
    /// 为什么要自己记一个：`Session::refresh` 每轮都重跑 `player::locate()`
    /// （`session.rs:94`），只要场上有多于一个候选 pawn，它返回的就会在候选之间跳。
    /// 实测（2026-11-19 日志）：175 秒里出现了 **14 个不同的 pawn 地址**，
    /// 位置在三个相距 1~8 km 的坐标簇之间来回跳，被判成 4 次"快速旅行"。
    /// 这里锁定第一次选中的 pawn，只要它还活着就一直用它，位置序列才是连续的。
    sticky: Option<(usize, usize)>,

    pub loading: crate::loading::Gate,
}

impl Default for Probe {
    fn default() -> Self {
        Self::new()
    }
}

impl Probe {
    pub fn new() -> Probe {
        Probe {
            world_class: None,
            f_persistent: None,
            f_levels: None,
            f_streaming: None,
            f_making_visible: None,
            f_making_invisible: None,
            f_game_state: None,
            f_level_settings: None,
            settings_class: None,
            f_pauser: None,
            f_dilation: None,
            game_state_class: None,
            f_elapsed: None,
            f_pc_uimgr: None,
            ui_mgr_class: None,
            f_mgr_display: None,
            display_class: None,
            f_screens: None,
            pc_class: None,
            f_seamless: None,
            f_seamless_done: None,
            handle_class: None,
            f_deferral: None,
            f_reason: None,
            handle_scan_at: None,
            travel_class: None,
            f_travel_active: None,
            f_travel_target: None,
            travel_scan_at: None,
            class_names: HashMap::new(),
            last_world: None,
            last_persistent: None,
            sticky: None,
            loading: crate::loading::Gate::new(),
        }
    }

    /// 采一轮。全程只读，不产生任何游戏线程调用。
    pub fn read(&mut self, s: &mut Session) -> Obs {
        let mut o = Obs::empty();
        o.animals = s.animals.len();

        let proc0 = s.engine.proc.clone();

        // 位置：优先沿用上一轮那个 pawn，但**必须校验它还挂着** ——
        // Controller 里的 pawn 指针要仍指向它。
        //
        // 教训（2026-11-19 实测）：只校验"类指针可读"远远不够。玩家快速旅行后，
        // 旧 pawn 对象还留在内存里、类指针照样可读，于是这里一直返回旧坐标：
        // 15 分钟里位置一格没动，一次真实传送被完全错过（当时 `probe` 用
        // `Session::locate` 读到的已经是 1.3 km 外的新位置）。
        if let Some((p, root)) = self.sticky {
            let still_mounted = s
                .player
                .as_ref()
                .and_then(|pl| proc0.read_ptr(pl.controller + pl.pawn_offset))
                .map(|v| v == p)
                .unwrap_or(false);
            if still_mounted {
                if let Some(l) =
                    crate::player::read_vec3(&*proc0, root + crate::player::OFF_RELATIVE_LOCATION)
                {
                    o.pawn = Some(p);
                    o.loc = Some(l);
                }
            }
        }
        if o.loc.is_none() {
            if let Some(pl) = s.player.as_ref() {
                if let Some(l) = pl.loc {
                    // 旧 pawn 不再挂在 Controller 上、而新的有值 → 玩家换了对象
                    if let Some((old, _)) = self.sticky {
                        if old != pl.pawn {
                            o.pawn_changed_from = Some(old);
                        }
                    }
                    o.pawn = Some(pl.pawn);
                    o.loc = Some(l);
                    self.sticky = proc0
                        .read_ptr(pl.pawn + crate::player::OFF_ROOT_COMPONENT)
                        .filter(|&r| r >= 0x10000)
                        .map(|r| (pl.pawn, r));
                }
            }
        }

        // 加载屏：复用 loading.rs 的判定（同一张 widget、同一套 Visibility 读法）
        let probe = self.loading.probe(s);
        o.loading_inst = probe.instances;
        o.loading_on_screen = probe.on_screen;

        // 界面：从 PlayerController 摸到 UI 管理器
        if let Some(controller) = s.player.as_ref().map(|p| p.controller) {
            o.open_screens = self.open_screens(s, controller);
        }

        let Some(world) = crate::mapdata::world_addr(s) else {
            o.missing.push("UWorld（玩家未定位）");
            return o;
        };
        o.world = Some(world);
        o.world_name = s
            .engine
            .proc
            .read_u32(world + OFF_NAME)
            .and_then(|i| s.names.decode(i))
            .unwrap_or_default();

        let proc = s.engine.proc.clone();
        let world_class = proc.read_ptr(world + OFF_CLASS).unwrap_or(0);
        if world_class < 0x10000 {
            o.missing.push("UWorld::ClassPrivate");
            return o;
        }
        o.world_class = Some(world_class);

        if self.world_class != Some(world_class) {
            self.world_class = Some(world_class);
            self.f_persistent = field(s, world_class, "PersistentLevel");
            self.f_levels = field_off(s, world_class, "Levels");
            self.f_streaming = field_off(s, world_class, "StreamingLevels");
            self.f_making_visible = field_off(s, world_class, "MakingVisibleLevels");
            self.f_making_invisible = field_off(s, world_class, "MakingInvisibleLevels");
            self.f_game_state = field(s, world_class, "GameState");
            self.f_level_settings = None; // 依赖 PersistentLevel，下面按 Level 类重解析
            self.settings_class = None;
            self.f_pauser = None;
            self.f_dilation = None;
            self.class_names.clear();
        }

        o.persistent = self.f_persistent.and_then(|f| read_obj(&*proc, world, f));

        // 世界身份：和上一次**成功读到**的值比。读不到（加载/主菜单）时保留旧值，
        // 否则加载前后的换图会被漏掉 —— 实测日志里漏过一次 Map01 → Map02。
        if let Some(old) = self.last_world {
            if old != world {
                o.world_changed_from = Some(old);
                // 换了世界，`PersistentLevel` 必然也换；不重置的话下一轮会再报一次"换图"
                self.last_persistent = None;
            }
        }
        self.last_world = Some(world);

        if let Some(p) = o.persistent {
            if let Some(old) = self.last_persistent {
                if old != p {
                    o.persistent_changed_from = Some(old);
                }
            }
            self.last_persistent = Some(p);
        }

        o.levels = self.f_levels.and_then(|off| array_count(&*proc, world, off));
        o.streaming = self.f_streaming.and_then(|off| array_count(&*proc, world, off));
        o.making_visible = self
            .f_making_visible
            .and_then(|off| array_count(&*proc, world, off));
        o.making_invisible = self
            .f_making_invisible
            .and_then(|off| array_count(&*proc, world, off));
        let game_state = self.f_game_state.and_then(|f| read_obj(&*proc, world, f));

        for (f, name) in [
            (self.f_persistent, "PersistentLevel"),
            (self.f_game_state, "GameState"),
        ] {
            if f.is_none() {
                o.missing.push(name);
            }
        }
        for (off, name) in [
            (self.f_levels, "Levels"),
            (self.f_streaming, "StreamingLevels"),
            (self.f_making_visible, "MakingVisibleLevels"),
            (self.f_making_invisible, "MakingInvisibleLevels"),
        ] {
            if off.is_none() {
                o.missing.push(name);
            }
        }

        // 世界设置：PersistentLevel → WorldSettings（实测 UWorld 上没有这个字段）
        if let Some(level) = o.persistent {
            let level_class = proc.read_ptr(level + OFF_CLASS).unwrap_or(0);
            if level_class >= 0x10000 {
                if self.f_level_settings.is_none() {
                    self.f_level_settings = field(s, level_class, "WorldSettings");
                }
                o.settings = self.f_level_settings.and_then(|f| read_obj(&*proc, level, f));
            }
        }
        if self.f_level_settings.is_none() {
            o.missing.push("Level::WorldSettings");
        }

        if let Some(ws) = o.settings {
            let ws_class = proc.read_ptr(ws + OFF_CLASS).unwrap_or(0);
            if ws_class >= 0x10000 {
                if self.settings_class != Some(ws_class) {
                    self.settings_class = Some(ws_class);
                    self.f_pauser = field(s, ws_class, "PauserPlayerState");
                    self.f_dilation = field(s, ws_class, "TimeDilation");
                }
                o.pauser = self.f_pauser.and_then(|f| read_ptr(&*proc, ws, f));
                o.time_dilation = self.f_dilation.and_then(|f| read_f32(&*proc, ws, f));
            }
            if self.f_pauser.is_none() {
                o.missing.push("PauserPlayerState");
            }
        }

        // 游戏时间：GameState::ElapsedTime
        if let Some(gs) = game_state {
            let gs_class = proc.read_ptr(gs + OFF_CLASS).unwrap_or(0);
            if gs_class >= 0x10000 {
                if self.game_state_class != Some(gs_class) {
                    self.game_state_class = Some(gs_class);
                    self.f_elapsed = field(s, gs_class, "ElapsedTime");
                }
                o.elapsed_s = self.f_elapsed.and_then(|f| read_i32(&*proc, gs, f));
            }
            if self.f_elapsed.is_none() {
                o.missing.push("GameState::ElapsedTime");
            }
        }

        // 引擎级传送计数（APlayerController）
        if let Some(c) = s.player.as_ref().map(|p| p.controller) {
            let pc_class = proc.read_ptr(c + OFF_CLASS).unwrap_or(0);
            if pc_class >= 0x10000 {
                if self.pc_class != Some(pc_class) {
                    self.pc_class = Some(pc_class);
                    self.f_seamless = field(s, pc_class, "SeamlessTravelCount");
                    self.f_seamless_done = field(s, pc_class, "LastCompletedSeamlessTravelCount");
                }
                o.seamless = self.f_seamless.and_then(|f| read_u16(&*proc, c, f));
                o.seamless_done = self.f_seamless_done.and_then(|f| read_u16(&*proc, c, f));
            }
        }
        if self.f_seamless.is_none() {
            o.missing.push("SeamlessTravelCount");
        }

        // 加载句柄上的"世界转场"状态
        self.read_transitions(s, &mut o);

        // 快速旅行能力（GAS）
        self.read_travel(s, &mut o);

        o
    }

    /// 快速旅行能力是否激活。
    ///
    /// 这是**游戏自己的状态**，与玩家位移、速度、技能全都无关：
    /// 快速旅行是一个 GameplayAbility，激活期间 `bIsActive` 为真；
    /// 选中目的地后 `TeleportTarget` 非空。实测空闲时两者都是空/0。
    fn read_travel(&mut self, s: &mut Session, o: &mut Obs) {
        let proc = s.engine.proc.clone();
        if self.travel_class.is_none()
            || self
                .travel_scan_at
                .map(|t| t.elapsed().as_secs() >= 10)
                .unwrap_or(true)
        {
            self.travel_scan_at = Some(Instant::now());
            // 先按精确类名找，找不到就退一步找名字里带 GameplayFastTravel 的类
            self.travel_class = s
                .buckets
                .class_name
                .iter()
                .find(|(_, n)| n.as_str() == "GA_LocalAbility_GameplayFastTravel_Base_C")
                .or_else(|| {
                    s.buckets
                        .class_name
                        .iter()
                        .find(|(_, n)| n.contains("GameplayFastTravel"))
                })
                .map(|(c, _)| *c);
            if let Some(cls) = self.travel_class {
                self.f_travel_active = field(s, cls, "bIsActive");
                self.f_travel_target = field(s, cls, "TeleportTarget");
            }
        }
        let Some(cls) = self.travel_class else {
            o.missing.push("GameplayFastTravel(bIsActive)");
            return;
        };
        let Some(list) = s.buckets.by_class.get(&cls).cloned() else {
            return;
        };
        for &(_, addr) in &list {
            let name = proc
                .read_u32(addr + OFF_NAME)
                .and_then(|i| s.names.decode(i))
                .unwrap_or_default();
            if name.starts_with("Default__") {
                continue;
            }
            o.travel_instances += 1;
            if let Some(v) = self.f_travel_active.and_then(|f| read_u8(&*proc, addr, f)) {
                o.travel_raw = Some(o.travel_raw.map_or(v, |old| old.max(v)));
                if v != 0 {
                    o.travel_active = true;
                }
            }
            if o.travel_target.is_none() {
                if let Some(t) = self.f_travel_target.and_then(|f| read_ptr(&*proc, addr, f)) {
                    if t >= 0x10000 {
                        o.travel_target = Some(t);
                    }
                }
            }
        }
        if self.f_travel_active.is_none() {
            o.missing.push("GameplayFastTravel::bIsActive");
        }
    }

    /// 扫一遍 `BP_LoadingHandle_C` 的实例，收集"正在等转场依赖"的原因。
    ///
    /// 这个类有几十个实例（每个被加载的资产一个句柄），稳态下 `m_deferral` 全是空；
    /// 只有真的在做世界转场时才会有非空值，`m_deferralReason` 直接写明原因。
    fn read_transitions(&mut self, s: &mut Session, o: &mut Obs) {
        let proc = s.engine.proc.clone();
        if self.handle_class.is_none()
            || self
                .handle_scan_at
                .map(|t| t.elapsed().as_secs() >= 10)
                .unwrap_or(true)
        {
            self.handle_scan_at = Some(Instant::now());
            self.handle_class = s
                .buckets
                .class_name
                .iter()
                .find(|(_, n)| n.as_str() == "BP_LoadingHandle_C")
                .map(|(c, _)| *c);
            if let Some(cls) = self.handle_class {
                if self.f_deferral.is_none() {
                    self.f_deferral = field(s, cls, "m_deferral");
                    self.f_reason = field(s, cls, "m_deferralReason");
                }
            }
        }
        let Some(cls) = self.handle_class else {
            return;
        };
        let Some(list) = s.buckets.by_class.get(&cls).cloned() else {
            return;
        };
        let Some(f_def) = self.f_deferral else {
            return;
        };

        for &(_, addr) in &list {
            let name = proc
                .read_u32(addr + OFF_NAME)
                .and_then(|i| s.names.decode(i))
                .unwrap_or_default();
            if name.starts_with("Default__") {
                continue;
            }
            o.handles += 1;
            let def = read_ptr(&*proc, addr, f_def).unwrap_or(0);
            if def < 0x10000 {
                continue;
            }
            let reason = self
                .f_reason
                .and_then(|f| read_fstring(&*proc, addr, f))
                .unwrap_or_else(|| format!("deferral 0x{def:X}"));
            if !o.transitions.contains(&reason) {
                o.transitions.push(reason);
            }
        }
        if self.f_reason.is_none() {
            o.missing.push("LoadingHandle::m_deferralReason");
        }
    }

    /// 读 `m_orderOpenUiScreens`，把每个对象的类名解出来。
    ///
    /// 这条是"哪个界面开着"的**游戏自己维护的状态**，比读 `Visibility` 精确：
    /// 残留 widget 的 `Visibility` 会骗人（`loading.rs:29-30` 记录过），
    /// 但这张数组只装真正打开着的界面。
    fn open_screens(&mut self, s: &mut Session, controller: usize) -> Vec<String> {
        let proc = s.engine.proc.clone();
        let pc_class = proc.read_ptr(controller + OFF_CLASS).unwrap_or(0);
        if pc_class < 0x10000 {
            return Vec::new();
        }
        if self.f_pc_uimgr.is_none() {
            self.f_pc_uimgr = field(s, pc_class, "m_UiWorldSystem");
            if self.f_pc_uimgr.is_none() {
                return Vec::new();
            }
        }
        let Some(mgr) = self.f_pc_uimgr.and_then(|f| read_obj(&*proc, controller, f)) else {
            return Vec::new();
        };

        let mgr_class = proc.read_ptr(mgr + OFF_CLASS).unwrap_or(0);
        if mgr_class >= 0x10000 && self.ui_mgr_class != Some(mgr_class) {
            self.ui_mgr_class = Some(mgr_class);
            self.f_mgr_display = field(s, mgr_class, "m_UiDisplayWidget");
            self.f_screens = None;
        }
        let Some(display) = self.f_mgr_display.and_then(|f| read_obj(&*proc, mgr, f)) else {
            return Vec::new();
        };

        let display_class = proc.read_ptr(display + OFF_CLASS).unwrap_or(0);
        if display_class >= 0x10000 && self.display_class != Some(display_class) {
            self.display_class = Some(display_class);
            self.f_screens = field_off(s, display_class, "m_orderOpenUiScreens");
        }
        let Some(off) = self.f_screens else {
            return Vec::new();
        };

        let Some((data, num)) = array_ptr(&*proc, display, off) else {
            return Vec::new();
        };
        let n = (num.max(0) as usize).min(MAX_SCREENS);

        let mut out = Vec::new();
        let mut names = std::mem::take(&mut self.class_names);
        for i in 0..n {
            let Some(obj) = proc.read_ptr(data + i * 8) else {
                continue;
            };
            if obj < 0x10000 {
                continue;
            }
            let cls = proc.read_ptr(obj + OFF_CLASS).unwrap_or(0);
            if cls < 0x10000 {
                continue;
            }
            let name = if let Some(n) = names.get(&cls) {
                n.clone()
            } else {
                let n = proc
                    .read_u32(cls + OFF_NAME)
                    .and_then(|i| s.names.decode(i))
                    .unwrap_or_default();
                names.insert(cls, n.clone());
                n
            };
            if !name.is_empty() {
                out.push(name);
            }
        }
        self.class_names = names;
        out
    }
}

/// 沿 `SuperStruct` 找字段，找不到返回 `None`（不猜偏移）。
fn field(s: &mut Session, cls: usize, want: &str) -> Option<Fld> {
    find_field(s, cls, want).and_then(|f| {
        if f.offset <= 0 {
            return None;
        }
        ty_of(&f).map(|ty| Fld {
            off: f.offset as usize,
            ty,
        })
    })
}

/// 只要偏移、不管类型 —— 给 `TArray` 这种"类型翻译表里没有、但布局固定"的字段用
fn field_off(s: &mut Session, cls: usize, want: &str) -> Option<usize> {
    find_field(s, cls, want)
        .filter(|f| f.offset > 0)
        .map(|f| f.offset as usize)
}

fn find_field(s: &mut Session, cls: usize, want: &str) -> Option<props::Field> {
    let proc = s.engine.proc.clone();
    let mut cur = cls;
    let mut seen = std::collections::HashSet::new();
    for _ in 0..SUPER_MAX {
        if cur == 0 || !seen.insert(cur) {
            break;
        }
        if let Some(chain) = props::read_fields(&*proc, cur, &mut s.names) {
            if let Some(f) = chain.fields.iter().find(|f| f.name == want) {
                return Some(f.clone());
            }
        }
        match proc.read_ptr(cur + OFF_SUPER) {
            Some(next) if next != 0 && next != cur => cur = next,
            _ => break,
        }
    }
    None
}

/// 读指针字段。**不过滤 0**：`PauserPlayerState = 0` 是"没暂停"这个有效结论，
/// 必须和"字段没解析出来"区分开。
fn read_ptr(proc: &impl MemoryReader, base: usize, f: Fld) -> Option<usize> {
    if f.ty != Ty::Ptr {
        return None;
    }
    proc.read_ptr(base + f.off)
}

/// 非空对象指针（PersistentLevel / WorldSettings / GameState）
fn read_obj(proc: &impl MemoryReader, base: usize, f: Fld) -> Option<usize> {
    read_ptr(proc, base, f).filter(|&v| v > 0x10000)
}

fn read_i32(proc: &impl MemoryReader, base: usize, f: Fld) -> Option<i32> {
    if f.ty != Ty::I32 {
        return None;
    }
    proc.read_i32(base + f.off)
}

fn read_f32(proc: &impl MemoryReader, base: usize, f: Fld) -> Option<f32> {
    match f.ty {
        Ty::F32 => proc
            .read(base + f.off, 4)
            .and_then(|b| b.try_into().ok())
            .map(f32::from_le_bytes),
        Ty::F64 => proc
            .read(base + f.off, 8)
            .and_then(|b| b.try_into().ok())
            .map(|b| f64::from_le_bytes(b) as f32),
        _ => None,
    }
}

fn read_u16(proc: &impl MemoryReader, base: usize, f: Fld) -> Option<u16> {
    if f.ty != Ty::U16 {
        return None;
    }
    proc.read(base + f.off, 2)
        .and_then(|b| b.try_into().ok())
        .map(u16::from_le_bytes)
}

/// 读 1 字节标志。
///
/// `BoolProperty` 可能是位域（多个 bool 共用一个字节），这里**不做位掩码**：
/// 拿不到 `FBoolProperty` 的 ByteMask 就把整字节是否为 0 当判据。
/// 所以调用方必须能接受"同字节还有别的 bool"这种误判风险 —— 实测该字段
/// 空闲时整字节为 0，见 `phase` 的日志记录。
fn read_u8(proc: &impl MemoryReader, base: usize, f: Fld) -> Option<u8> {
    if f.ty != Ty::U8 {
        return None;
    }
    proc.read(base + f.off, 1).map(|b| b[0])
}

/// 读 `FString`（`StrProperty`）：`TCHAR*`(8) + `ArrayNum`(i32) + `ArrayMax`(i32)。
///
/// `ArrayNum` 含结尾的 `\0`，所以字符数是 `num - 1`。长度上限是防御性的：
/// 野指针读出来的 `num` 可能是个天文数字，不能照着它分配。
fn read_fstring(proc: &impl MemoryReader, base: usize, f: Fld) -> Option<String> {
    if f.ty != Ty::Str {
        return None;
    }
    let data = proc.read_ptr(base + f.off)?;
    let num = proc.read_i32(base + f.off + 8)?;
    if data < 0x10000 || num <= 0 || num > 512 {
        return None;
    }
    let bytes = proc.read(data, (num as usize) * 2)?;
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    let s: String = String::from_utf16_lossy(&units);
    let s = s.trim_end_matches('\0').trim().to_string();
    (!s.is_empty()).then_some(s)
}

/// `TArray`：(数据指针, 元素个数)
fn array_ptr(proc: &impl MemoryReader, base: usize, off: usize) -> Option<(usize, i32)> {
    let data = proc.read_ptr(base + off)?;
    let num = proc.read_i32(base + off + 8)?;
    Some((data, num))
}

/// 只取个数（`data` 为空时返回 0）
fn array_count(proc: &impl MemoryReader, base: usize, off: usize) -> Option<i32> {
    let (data, num) = array_ptr(proc, base, off)?;
    if data < 0x10000 {
        return Some(0);
    }
    Some(num.clamp(0, 100_000))
}

/// 把一轮观测归类。纯函数，好测、可复现。
///
/// 返回 `(相位, 证据)`：证据要原样打进日志 —— 判错了要能一眼看出是哪条规则、
/// 被什么数值触发的。
pub fn classify(prev: &Obs, cur: &Obs) -> (Phase, Vec<String>) {
    let span = cur.at.duration_since(prev.at).as_secs_f64();
    let mut ev: Vec<String> = Vec::new();

    // 1) 世界身份 —— 换图/读档最硬的凭据。用 `Probe` 的粘滞判定，
    //    所以"加载期间读不到世界"不会把换图这一段吃掉。
    if let Some(old) = cur.world_changed_from {
        ev.push(format!(
            "UWorld 0x{old:X} → 0x{:X}（{}）",
            cur.world.unwrap_or(0),
            dash(&cur.world_name)
        ));
        return (Phase::MapChanged, ev);
    }
    if let Some(old) = cur.persistent_changed_from {
        ev.push(format!(
            "PersistentLevel 0x{old:X} → 0x{:X}（世界指针未变）",
            cur.persistent.unwrap_or(0)
        ));
        return (Phase::MapChanged, ev);
    }

    // 2) 游戏自己说"正在快速旅行" —— 与位移、速度、技能都无关。
    //    快速旅行是 GAS 能力，激活期间 `bIsActive` 为真。
    if cur.travel_active {
        ev.push(format!(
            "快速旅行能力 bIsActive（实例 {} 个，目的地 {}）",
            cur.travel_instances,
            match cur.travel_target {
                Some(t) => format!("0x{t:X}"),
                None => "未选".to_string(),
            }
        ));
        return (Phase::Traveling, ev);
    }

    // 2b) 引擎级无缝传送计数器：两个值不相等 = 传送进行中；
    //     上一轮到现在变过 = 传送刚完成。这是 `APlayerController` 上的引擎字段。
    if let (Some(a), Some(b)) = (cur.seamless, cur.seamless_done) {
        let moved = a != b;
        let changed = prev.seamless.is_some() && prev.seamless != cur.seamless;
        if moved || changed {
            ev.push(format!(
                "SeamlessTravelCount {a} / 已完成 {b}（上一轮 {:?}）",
                prev.seamless
            ));
            return (Phase::Traveling, ev);
        }
    }

    // 3) 玩家 pawn 被换掉 = 同图快速旅行/传送。
    //
    //    实测依据（2026-11-19）：帐篷/营地快速旅行会重建 pawn，世界指针不变、
    //    `bIsActive` 不动、无缝计数不动 —— 只有这个会变。
    //    死亡重生也会换 pawn，所以"死亡界面开着"时不算。
    if let Some(old) = cur.pawn_changed_from {
        let death = cur.open_screens.iter().any(|n| n.contains("Death"));
        if !death {
            ev.push(format!(
                "玩家 pawn 0x{old:X} → 0x{:X}（世界指针未变）",
                cur.pawn.unwrap_or(0)
            ));
            return (Phase::Traveling, ev);
        }
    }

    // 4) 加载：加载屏在屏 **且** 玩家不在场。
    //    只判屏幕会误判（`docs/02:475` 记录过：这张 widget 正常跑图也常驻），
    //    所以必须加"玩家不在场" —— 和 `worker.rs:569-574` 同一套逻辑。
    if cur.loading_on_screen > 0 && cur.pawn.is_none() {
        ev.push(format!(
            "加载屏在屏 {} 个，玩家不在场，活体 {}",
            cur.loading_on_screen, cur.animals
        ));
        return (Phase::Loading, ev);
    }

    // 3) 界面：地图单独一类，其余界面算"菜单"。
    //    **必须排在暂停之前** —— 实测（2026-11-19 日志）打开地图时游戏会
    //    `SetPause`，`PauserPlayerState` 非 0；若先判暂停，整段地图界面
    //    都会被报成"暂停"，用户就分不出这两件事了。
    //    HUD / 遮罩一直在数组里（实测），先剔掉，否则永远判成菜单。
    let modal: Vec<&String> = cur
        .open_screens
        .iter()
        .filter(|n| !always_on(n))
        .collect();
    if let Some(screen) = modal.iter().find(|n| n.contains("HuntingMap")) {
        ev.push(format!("打开着 {screen}"));
        return (Phase::MapOpen, ev);
    }
    if !modal.is_empty() {
        ev.push(format!(
            "打开着 {}",
            modal
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(" · ")
        ));
        return (Phase::Menu, ev);
    }

    // 4) 引擎级暂停：没有界面却暂停 = 真的暂停（或 UI 之外的暂停源）
    if let Some(p) = cur.pauser.filter(|&p| p > 0x10000) {
        ev.push(format!("PauserPlayerState = 0x{p:X}，且没有打开的界面"));
        return (Phase::Paused, ev);
    }

    // 5) 游戏时间停住：`ElapsedTime` 是整数秒，跨度 ≥1 s 才判
    if span >= 1.0 {
        if let (Some(a), Some(b)) = (prev.elapsed_s, cur.elapsed_s) {
            if a == b {
                ev.push(format!(
                    "ElapsedTime 停在 {b} s（墙钟已过 {span:.1} s），Pauser 为空"
                ));
                return (Phase::Paused, ev);
            }
        }
    }

    // 6) 位移兜底：**只在引擎计数读不到时**才用。
    //
    //    正常构建里 `SeamlessTravelCount` 一定在属性链上（实测有），
    //    所以这段基本不会执行；留着是为了属性链变了以后不至于完全没有判据。
    //    判据是速度不是距离：帐篷能把快速旅行压到 200 m 以内，距离分不开；
    //    但速度会受技能影响，所以只能当兜底。
    if cur.seamless.is_none() && span > 0.0 {
        if let (Some(a), Some(b)) = (prev.loc, cur.loc) {
            if prev.pawn.is_some() && prev.pawn == cur.pawn {
                let d = dist(a, b);
                let dt = span.max(0.05);
                let speed = d / dt;
                if d >= TRAVEL_MIN_M && speed >= TRAVEL_SPEED_MPS {
                    ev.push(format!(
                        "位置跳变 {d:.0} m / {span:.2} s（{speed:.0} m/s），同一个 pawn、世界指针未变（引擎计数不可用，按位移兜底）"
                    ));
                    return (Phase::Traveling, ev);
                }
            }
        }
    }

    (Phase::Playing, ev)
}

fn dash(s: &str) -> &str {
    if s.is_empty() {
        "?"
    } else {
        s
    }
}

fn hex_opt(v: Option<usize>) -> String {
    match v {
        Some(x) => format!("0x{x:X}"),
        None => "未解析".into(),
    }
}

fn n_opt(v: Option<i32>) -> String {
    match v {
        Some(x) => x.to_string(),
        None => "未解析".into(),
    }
}

fn f_opt(v: Option<f32>) -> String {
    match v {
        Some(x) => format!("{x:.2}"),
        None => "未解析".into(),
    }
}

fn dist(a: [f64; 3], b: [f64; 3]) -> f64 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt() / 100.0
}

/// 两轮之间的位置位移（米）。给日志显示和阈值标定用。
pub fn gap_m(prev: &Obs, cur: &Obs) -> Option<f64> {
    match (prev.loc, cur.loc) {
        (Some(a), Some(b)) => Some(dist(a, b)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// 一轮"正常跑图"
    fn obs() -> Obs {
        let mut o = Obs::empty();
        o.world = Some(0x1000_0000);
        o.world_name = "Map02".into();
        o.persistent = Some(0x1100_0000);
        o.elapsed_s = Some(100);
        o.pawn = Some(0x2000_0000);
        o.loc = Some([0.0, 0.0, 0.0]);
        o.animals = 40;
        o
    }

    /// 下一轮：墙钟与游戏时间各走 1 秒
    fn next(o: &Obs) -> Obs {
        let mut n = o.clone();
        n.at = o.at + Duration::from_secs(1);
        n.elapsed_s = o.elapsed_s.map(|v| v + 1);
        n
    }

    /// 下一轮：指定间隔（秒）。`ElapsedTime` 是整数秒，按间隔整秒推进，
    /// 否则长间隔会被"游戏时间没动"那条判据误判成暂停。
    fn next_dt(o: &Obs, secs: f64) -> Obs {
        let mut n = o.clone();
        n.at = o.at + Duration::from_secs_f64(secs);
        n.elapsed_s = o.elapsed_s.map(|v| v + secs.floor() as i32);
        n
    }

    #[test]
    fn steady_state_is_playing() {
        let a = obs();
        let b = next(&a);
        assert_eq!(classify(&a, &b).0, Phase::Playing);
    }

    #[test]
    fn world_pointer_change_is_map_changed() {
        let a = obs();
        let mut b = next(&a);
        b.world = Some(0x3000_0000);
        b.world_name = "Map05".into();
        b.world_changed_from = Some(0x1000_0000);
        assert_eq!(classify(&a, &b).0, Phase::MapChanged);
    }

    #[test]
    fn world_change_after_loading_gap_is_map_changed() {
        // 实测漏判过的形态：加载期间 world 读不到，恢复后已经是新世界。
        // 粘滞判定必须仍能报出来（这里 prev.world = None）。
        let mut a = obs();
        a.world = None;
        a.persistent = None;
        a.pawn = None;
        a.loc = None;
        a.loading_on_screen = 1;
        a.animals = 0;
        let mut b = obs();
        b.at = a.at + Duration::from_secs(1);
        b.world = Some(0x3000_0000);
        b.world_name = "Map02".into();
        b.world_changed_from = Some(0x1000_0000);
        assert_eq!(classify(&a, &b).0, Phase::MapChanged);
    }

    #[test]
    fn persistent_level_change_is_map_changed() {
        let a = obs();
        let mut b = next(&a);
        b.persistent = Some(0x1200_0000);
        b.persistent_changed_from = Some(0x1100_0000);
        assert_eq!(classify(&a, &b).0, Phase::MapChanged);
    }

    #[test]
    fn loading_screen_without_player_is_loading() {
        let a = obs();
        let mut b = next(&a);
        b.loading_on_screen = 1;
        b.pawn = None;
        b.loc = None;
        b.animals = 0;
        assert_eq!(classify(&a, &b).0, Phase::Loading);
    }

    #[test]
    fn loading_screen_with_player_is_not_loading() {
        // 残留 widget：屏可见但玩家在场 → 不能判加载
        let a = obs();
        let mut b = next(&a);
        b.loading_on_screen = 1;
        assert_eq!(classify(&a, &b).0, Phase::Playing);
    }

    #[test]
    fn pauser_pointer_is_paused() {
        let a = obs();
        let mut b = next(&a);
        b.pauser = Some(0x4000_0000);
        assert_eq!(classify(&a, &b).0, Phase::Paused);
    }

    #[test]
    fn map_open_with_engine_pause_is_still_map_open() {
        // 实测（2026-11-19）：打开地图时游戏会 SetPause，PauserPlayerState 非 0。
        // 界面判据必须排在暂停之前，否则地图界面会被报成"暂停"。
        let a = obs();
        let mut b = next(&a);
        b.pauser = Some(0x4000_0000);
        b.open_screens = vec!["WBP_UiScreen_HuntingMap_C".into()];
        assert_eq!(classify(&a, &b).0, Phase::MapOpen);
    }

    #[test]
    fn nexus_screen_is_menu_even_without_pause() {
        // 实测：ESC 菜单是 WBP_UiScreen_Nexus_C，且这一段 PauserPlayerState 为 0
        let a = obs();
        let mut b = next(&a);
        b.pauser = Some(0);
        b.open_screens = vec!["WBP_UiScreen_Nexus_C".into()];
        assert_eq!(classify(&a, &b).0, Phase::Menu);
    }

    #[test]
    fn frozen_elapsed_time_is_paused() {
        let a = obs();
        let mut b = next(&a);
        b.elapsed_s = a.elapsed_s; // 游戏时间不动
        assert_eq!(classify(&a, &b).0, Phase::Paused);
    }

    #[test]
    fn map_screen_is_map_open() {
        let a = obs();
        let mut b = next(&a);
        b.open_screens = vec!["WBP_UiScreen_HuntingMap_C".into()];
        assert_eq!(classify(&a, &b).0, Phase::MapOpen);
    }

    #[test]
    fn settings_screen_is_menu() {
        let a = obs();
        let mut b = next(&a);
        b.open_screens = vec!["WBP_UiScreen_Game_Settings_C".into()];
        assert_eq!(classify(&a, &b).0, Phase::Menu);
    }

    #[test]
    fn hud_only_is_playing() {
        // HUD 一直在 m_orderOpenUiScreens 里（实测），不能算菜单
        let a = obs();
        let mut b = next(&a);
        b.open_screens = vec!["WBP_UiScreen_Game_Hud_C".into()];
        assert_eq!(classify(&a, &b).0, Phase::Playing);
    }

    #[test]
    fn hud_plus_map_is_map_open() {
        let a = obs();
        let mut b = next(&a);
        b.open_screens = vec![
            "WBP_UiScreen_Game_Hud_C".into(),
            "WBP_UiScreen_HuntingMap_C".into(),
        ];
        assert_eq!(classify(&a, &b).0, Phase::MapOpen);
    }

    #[test]
    fn big_position_jump_is_traveling() {
        let a = obs();
        let mut b = next_dt(&a, 0.25);
        b.loc = Some([50_000.0, 0.0, 0.0]); // 500 m / 0.25 s
        assert_eq!(classify(&a, &b).0, Phase::Traveling);
    }

    #[test]
    fn short_tent_travel_is_still_traveling() {
        // 帐篷可以把快速旅行压到 200 m 以内：距离小但速度极高，必须认出来。
        // 这条就是"不能用绝对距离当阈值"的直接反例。
        let a = obs();
        let mut b = next_dt(&a, 0.25);
        b.loc = Some([20_000.0, 0.0, 0.0]); // 200 m / 0.25 s = 800 m/s
        assert_eq!(classify(&a, &b).0, Phase::Traveling);
    }

    #[test]
    fn normal_running_is_not_traveling() {
        // 实测上限：250 ms 内约 4 m（≈16 m/s）
        let a = obs();
        let mut b = next_dt(&a, 0.25);
        b.loc = Some([400.0, 0.0, 0.0]); // 4 m
        assert_eq!(classify(&a, &b).0, Phase::Playing);
    }

    #[test]
    fn long_slow_move_is_not_traveling() {
        // 采样间隔被拉长（卡顿/断点）时不能靠速度误判：200 m 走 10 秒 = 20 m/s
        let a = obs();
        let mut b = next_dt(&a, 10.0);
        b.loc = Some([20_000.0, 0.0, 0.0]);
        assert_eq!(classify(&a, &b).0, Phase::Playing);
    }

    #[test]
    fn tiny_teleport_under_floor_is_ignored() {
        // 10 m 哪怕瞬间完成，对 400 m 追踪半径也无关紧要
        let a = obs();
        let mut b = next_dt(&a, 0.05);
        b.loc = Some([1_000.0, 0.0, 0.0]); // 10 m / 0.05 s = 200 m/s
        assert_eq!(classify(&a, &b).0, Phase::Playing);
    }

    #[test]
    fn transition_reason_is_not_travel() {
        // 实测教训：`BP_LoadingHandle_C::m_deferral` 在正常跑图时也有值
        //（`BP_GameSystem_Loader => BP_AudioAssetHandle_C_...` 是资产加载），
        // 所以它不能当传送判据。
        let a = obs();
        let mut b = next(&a);
        b.handles = 30;
        b.transitions = vec!["BP_GameSystem_Loader => BP_AudioAssetHandle_C_1".into()];
        assert_eq!(classify(&a, &b).0, Phase::Playing);
    }

    #[test]
    fn active_fast_travel_ability_is_traveling() {
        // 游戏状态判据：快速旅行能力激活，与位移/速度/技能无关
        let a = obs();
        let mut b = next(&a);
        b.travel_active = true;
        b.travel_instances = 2;
        b.travel_target = Some(0x6000_0000);
        assert_eq!(classify(&a, &b).0, Phase::Traveling);
    }

    #[test]
    fn inactive_fast_travel_ability_is_playing() {
        let a = obs();
        let mut b = next(&a);
        b.travel_instances = 2;
        b.travel_target = None;
        assert_eq!(classify(&a, &b).0, Phase::Playing);
    }

    #[test]
    fn seamless_counter_mismatch_is_traveling() {
        // 引擎计数器：SeamlessTravelCount 1 / 已完成 0 = 传送进行中
        let a = obs();
        let mut b = next(&a);
        b.seamless = Some(1);
        b.seamless_done = Some(0);
        assert_eq!(classify(&a, &b).0, Phase::Traveling);
    }

    #[test]
    fn seamless_counter_bump_is_traveling_once() {
        // 传送刚完成：两个值相等，但上一轮到这一轮变过
        let mut a = obs();
        a.seamless = Some(0);
        a.seamless_done = Some(0);
        let mut b = next(&a);
        b.seamless = Some(1);
        b.seamless_done = Some(1);
        assert_eq!(classify(&a, &b).0, Phase::Traveling);
        // 下一轮不再报
        let c = next(&b);
        assert_eq!(classify(&b, &c).0, Phase::Playing);
    }

    #[test]
    fn seamless_available_disables_speed_fallback() {
        // 引擎计数可用时，哪怕位置真跳了也不该靠速度判断 —— 由前两条负责
        let mut a = obs();
        a.seamless = Some(3);
        a.seamless_done = Some(3);
        let mut b = next_dt(&a, 0.25);
        b.seamless = Some(3);
        b.seamless_done = Some(3);
        b.loc = Some([50_000.0, 0.0, 0.0]); // 500 m / 0.25 s
        assert_eq!(classify(&a, &b).0, Phase::Playing);
    }

    #[test]
    fn pawn_replace_is_traveling() {
        // 实测形态：同图快速旅行重建 pawn，世界指针不变、bIsActive 不动
        let a = obs();
        let mut b = next(&a);
        b.pawn = Some(0x5000_0000);
        b.pawn_changed_from = Some(0x2000_0000);
        b.loc = Some([-69_263.0, 143_277.0, 0.0]);
        assert_eq!(classify(&a, &b).0, Phase::Traveling);
    }

    #[test]
    fn pawn_replace_with_death_screen_is_not_traveling() {
        // 死亡重生也会换 pawn，但那是"死亡界面"，不是传送
        let a = obs();
        let mut b = next(&a);
        b.pawn = Some(0x5000_0000);
        b.pawn_changed_from = Some(0x2000_0000);
        b.open_screens = vec!["WBP_UiScreen_Death_C".into()];
        assert_ne!(classify(&a, &b).0, Phase::Traveling);
    }

    #[test]
    fn pawn_switch_is_not_traveling() {
        // 实测误报的形态：`player::locate` 换了一个候选 pawn，坐标差 8 km。
        // 基准变了不等于玩家飞了，必须按"正常"处理。
        let a = obs();
        let mut b = next(&a);
        b.pawn = Some(0x5000_0000);
        b.loc = Some([-145_179.0, 391_219.0, 0.0]);
        assert_eq!(classify(&a, &b).0, Phase::Playing);
    }

    #[test]
    fn small_movement_is_not_traveling() {
        let a = obs();
        let mut b = next(&a);
        b.loc = Some([2_000.0, 0.0, 0.0]); // 20 m
        assert_eq!(classify(&a, &b).0, Phase::Playing);
    }

    #[test]
    fn everything_unresolved_is_playing_not_paused() {
        // 字段全都没解析出来时，不能拿 None 去推"暂停"
        let a = Obs::empty();
        let b = next(&a);
        assert_eq!(classify(&a, &b).0, Phase::Playing);
    }
}
