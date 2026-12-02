//! 玩家定位 —— 从 PlayerController 反推 Pawn，再用**反向指针**自证。
//!
//! 为什么不用固定偏移：`APlayerController::Pawn` 的偏移随版本变化，
//! 旧项目里那套常量在当前版本对不上。这里改用结构关系推导：
//!
//!   1. 找到 `Pawn` 基类（对象表里天然存在，无需外部数据）
//!   2. 找到 PlayerController 的实例（优先 WOTH2 自己的蓝图类）
//!   3. 在 Controller 前 0x1000 字节里找"指向 Pawn 派生类实例"的指针
//!   4. **互指校验**：真正的 PlayerController ⇄ Pawn 是双向的
//!      （APawn::Controller 指回 Controller），单边命中不算数
//!   5. 取 RootComponent 的 RelativeLocation（root 的相对坐标 = 世界坐标）
//!
//! 互指校验是关键：AI 控制的 Pawn 也可能被 Controller 指着，但它的
//! `Pawn::Controller` 指向的是 AIController，不会指回玩家 Controller。
//! 这一步把"猜偏移"变成"验关系"。

use crate::bucket::ClassBuckets;
use crate::mem::MemoryReader;
use crate::objects::{FNamePool, ObjectArray, OFF_CLASS, OFF_NAME};

/// AActor::RootComponent
pub const OFF_ROOT_COMPONENT: usize = 0x1B8;
/// USceneComponent::RelativeLocation（FVector，double×3）
pub const OFF_RELATIVE_LOCATION: usize = 0x148;

/// 在 Controller / Pawn 头部扫描指针的窗口
const SCAN_SPAN: usize = 0x1000;
const MAX_DEPTH: usize = 64;

#[derive(Debug, Clone)]
pub struct Player {
    pub controller: usize,
    pub controller_index: u32,
    pub controller_class: String,
    pub pawn: usize,
    pub pawn_index: u32,
    pub pawn_class_ptr: usize,
    pub pawn_class: String,
    /// `Pawn` 指针在 Controller 内的偏移（本次实测得出，仅作日志参考）
    pub pawn_offset: usize,
    pub loc: Option<[f64; 3]>,
}

impl Player {
    pub fn position(&self) -> Option<[f64; 3]> {
        self.loc
    }

    pub fn distance_to(&self, p: [f64; 3]) -> Option<f64> {
        let l = self.loc?;
        Some(
            ((l[0] - p[0]).powi(2) + (l[1] - p[1]).powi(2) + (l[2] - p[2]).powi(2)).sqrt(),
        )
    }
}

/// 定位玩家。全程只读，失败返回 None（不 panic、不影响游戏）。
pub fn locate<R: MemoryReader, N: MemoryReader>(
    reader: &R,
    names: &mut FNamePool<N>,
    buckets: &ClassBuckets,
) -> Option<Player> {
    let pawn_class = buckets
        .find_class("Pawn")
        .into_iter()
        .max_by_key(|&c| buckets.instances_of(c))?;

    // Controller 候选类：先试 WOTH2 自己的蓝图类，再退化到引擎基类
    let mut controller_classes: Vec<usize> = Vec::new();
    for name in [
        "BP_Woth2PlayerController_Game_C",
        "Woth2PlayerController",
        "PlayerController",
    ] {
        controller_classes.extend(buckets.find_class(name));
    }
    if controller_classes.is_empty() {
        if let Some(base) = buckets.find_class("PlayerController").into_iter().next() {
            controller_classes = buckets.derived_classes(reader, base).into_iter().collect();
        }
    }
    controller_classes.sort_unstable();
    controller_classes.dedup();

    let mut best: Option<(i32, Player)> = None;

    for cls in controller_classes {
        let Some(list) = buckets.by_class.get(&cls) else {
            continue;
        };
        let controller_class = buckets.class_name.get(&cls).cloned().unwrap_or_default();

        for &(index, controller) in list {
            // 跳过 CDO / 原型
            if is_default_object(reader, names, controller) {
                continue;
            }

            let Some(block) = reader.read(controller, SCAN_SPAN) else {
                continue;
            };

            for off in (0..SCAN_SPAN).step_by(8) {
                let p = u64::from_le_bytes(block[off..off + 8].try_into().ok()?) as usize;
                // 用户态指针下限，过滤掉整数/浮点字段
                if p < 0x10000 {
                    continue;
                }
                let Some(pcls) = reader.read_ptr(p + OFF_CLASS) else {
                    continue;
                };
                if pcls == 0 || !ClassBuckets::is_a(reader, pcls, pawn_class, MAX_DEPTH) {
                    continue;
                }
                let root = reader.read_ptr(p + OFF_ROOT_COMPONENT).unwrap_or(0);
                if root == 0 {
                    continue;
                }
                let loc = read_vec3(reader, root + OFF_RELATIVE_LOCATION);
                let back = has_pointer_to(reader, p, controller);

                // 互指 +100，坐标可读 +50：单边命中也能用，但排在后面
                let mut score = 0;
                if back {
                    score += 100;
                }
                if loc.is_some() {
                    score += 50;
                }
                if score == 0 {
                    continue;
                }
                if best.as_ref().map(|(s, _)| score > *s).unwrap_or(true) {
                    let pawn_class_name = reader
                        .read_u32(pcls + OFF_NAME)
                        .and_then(|c| names.decode(c))
                        .unwrap_or_default();
                    best = Some((
                        score,
                        Player {
                            controller,
                            controller_index: index,
                            controller_class: controller_class.clone(),
                            pawn: p,
                            pawn_index: index_of(reader, buckets, pawn_class, p).unwrap_or(u32::MAX),
                            pawn_class_ptr: pcls,
                            pawn_class: pawn_class_name,
                            pawn_offset: off,
                            loc,
                        },
                    ));
                }
            }
        }
    }

    best.map(|(_, p)| p)
}

/// 快速复验：不重新扫描，只确认「同一下标还是同一个 Pawn」并重读坐标。
///
/// 稳态下玩家每轮只需 4 次读（下标→对象、类指针、Root、坐标），
/// 扫描 0x1000 字节的重活只在首次或换图后做一次。
pub fn reverify<R: MemoryReader>(
    reader: &R,
    arr: &ObjectArray,
    p: &Player,
) -> Option<[f64; 3]> {
    let obj = arr.object_at(reader, p.pawn_index)?;
    if obj != p.pawn {
        return None;
    }
    let cls = reader.read_ptr(obj + OFF_CLASS)?;
    if cls != p.pawn_class_ptr {
        return None;
    }
    let root = reader.read_ptr(obj + OFF_ROOT_COMPONENT)?;
    if root == 0 {
        return None;
    }
    read_vec3(reader, root + OFF_RELATIVE_LOCATION)
}

fn is_default_object<R: MemoryReader, N: MemoryReader>(
    reader: &R,
    names: &mut FNamePool<N>,
    obj: usize,
) -> bool {
    reader
        .read_u32(obj + OFF_NAME)
        .and_then(|c| names.decode(c))
        .map(|n| n.starts_with("Default__"))
        .unwrap_or(true)
}

/// 在 `from` 的前 SCAN_SPAN 字节里找有没有指向 `target` 的指针
fn has_pointer_to<R: MemoryReader>(reader: &R, from: usize, target: usize) -> bool {
    let Some(block) = reader.read(from, SCAN_SPAN) else {
        return false;
    };
    (0..SCAN_SPAN).step_by(8).any(|off| {
        u64::from_le_bytes(block[off..off + 8].try_into().unwrap_or([0; 8])) as usize == target
    })
}

/// 在 Pawn 派生类里反查对象下标（只扫派生类，不是全表）
fn index_of<R: MemoryReader>(
    reader: &R,
    buckets: &ClassBuckets,
    pawn_class: usize,
    obj: usize,
) -> Option<u32> {
    for derived in buckets.derived_classes(reader, pawn_class) {
        if let Some(list) = buckets.by_class.get(&derived) {
            if let Some(&(index, _)) = list.iter().find(|&&(_, o)| o == obj) {
                return Some(index);
            }
        }
    }
    None
}

pub fn read_vec3<R: MemoryReader>(reader: &R, addr: usize) -> Option<[f64; 3]> {
    let d = reader.read(addr, 24)?;
    let v = [
        f64::from_le_bytes(d[0..8].try_into().ok()?),
        f64::from_le_bytes(d[8..16].try_into().ok()?),
        f64::from_le_bytes(d[16..24].try_into().ok()?),
    ];
    // 过滤明显非坐标的垃圾值（NaN / 天文数字）
    if v.iter().any(|x| !x.is_finite() || x.abs() > 1e9) {
        return None;
    }
    Some(v)
}
