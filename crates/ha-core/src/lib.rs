//! ha-core —— 外部大脑内核。
//!
//! 分层：
//!   mem      进程附着 / RPM / 读写原语
//!   locator  纯结构性定位 GUObjectArray（CloseDisregardForGC 锚点 + 结构指纹）
//!   fname    FName::ToString 定位 + FNamePool 解码
//!   objects  GUObjectArray 遍历 / FName 名池
//!   call     ProcessEvent 识别 / UFunction 元信息
//!   engine   把上面四件事组合成「一次附着，全部就绪」
//!   bucket   按 ClassPrivate 分桶 + SuperStruct is_a 派生判定
//!   animal   动物实体抽取与四道过滤
//!   player   玩家定位（Controller ⇄ Pawn 互指校验）
//!
//! 全部零外部数据依赖：不读 jmap、不读 offsets.json、不依赖 UE4SS。

pub mod animal;
pub mod bucket;
pub mod call;
pub mod cluster;
pub mod config;
pub mod engine;
pub mod filter;
pub mod fname;
pub mod guard;
pub mod icons;
pub mod ipc;
pub mod ledger;
pub mod loading;
pub mod locator;
pub mod mapdata;
pub mod marker;
pub mod mem;
pub mod objects;
pub mod phase;
pub mod player;
pub mod props;
pub mod rpc;
pub mod safety;
pub mod semantic;
pub mod session;
pub mod species;
pub mod subspecies;
pub mod verify;

/// 游戏主可执行文件名（模块名同此）
pub const GAME_EXE: &str = "WOTH2-Win64-Shipping.exe";

pub use bucket::ClassBuckets;
pub use engine::Engine;
pub use mem::{MemoryReader, Module, Process};
pub use player::Player;
pub use objects::{FNamePool, ObjectArray};
pub use safety::{Breaker, Policy};
